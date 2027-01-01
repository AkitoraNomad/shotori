//! Fallback desktop capture via `org.freedesktop.portal.Screenshot`.
//!
//! Used on Wayland compositors that advertise neither
//! `ext-image-copy-capture-v1` nor `zwlr-screencopy-manager-v1` and where
//! direct `org.kde.KWin.ScreenShot2` is unavailable or unauthorized (for
//! example, local development runs on KDE Plasma 6 without a registered
//! desktop file, or portal-only desktops such as GNOME).

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs::File;
use std::io::Read as _;
use std::num::NonZeroUsize;
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use anyhow::Context as _;
use futures_lite::StreamExt as _;
use zbus::{Connection, MatchRule, MessageStream, OwnedObjectPath, OwnedVariant, Variant};

use super::{BackendError, Capture, OutputIdentity, Transform};

const PORTAL_DEST: &str = "org.freedesktop.portal.Desktop";
const PORTAL_PATH: &str = "/org/freedesktop/portal/desktop";
const SCREENSHOT_IFACE: &str = "org.freedesktop.portal.Screenshot";
const REQUEST_IFACE: &str = "org.freedesktop.portal.Request";

/// Generous wait ceiling in case the portal prompts the user for permission.
const PORTAL_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) struct PortalOutput {
    pub name: String,
    pub identity: OutputIdentity,
    pub logical_pos: (i32, i32),
    pub logical_size: Option<(i32, i32)>,
    pub fallback_logical_size: (i32, i32),
    pub scale: f32,
    pub transform: Transform,
}

/// Request a non-interactive desktop screenshot through the XDG portal, decode
/// the returned PNG within safety limits, and slice it back into per-output
/// [`Capture`] frames using the already-discovered Wayland output layout.
pub(super) fn capture_outputs(outputs: &[PortalOutput]) -> anyhow::Result<Vec<Capture>> {
    anyhow::ensure!(!outputs.is_empty(), "no outputs to map portal screenshot");
    let uri = request_portal_uri()?;
    let path = file_uri_to_path(&uri)
        .with_context(|| format!("invalid screenshot portal URI: {uri:?}"))?;
    let (img_w, img_h, rgba) = decode_png_rgba(&path)
        .with_context(|| format!("decoding portal screenshot {}", path.display()))?;
    slice_outputs(img_w, img_h, rgba, outputs)
}

fn request_portal_uri() -> anyhow::Result<String> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::Builder::new()
        .name("shotori-portal-wait".into())
        .spawn(move || {
            drop(tx.send(zbus::block_on(request_portal_response())));
        })
        .context("spawning portal signal waiter")?;

    let (response_code, results) = rx
        .recv_timeout(PORTAL_TIMEOUT)
        .map_err(|_| anyhow::anyhow!("screenshot portal timed out"))??;

    match response_code {
        0 => {
            let uri: &str = results
                .get("uri")
                .context("screenshot portal response missing 'uri'")?
                .downcast_ref()
                .context("screenshot portal 'uri' is not a string")?;
            Ok(uri.to_owned())
        }
        1 => Err(BackendError::PermissionDenied("screenshot portal").into()),
        other => anyhow::bail!("screenshot portal failed with response code {other}"),
    }
}

async fn request_portal_response() -> anyhow::Result<(u32, HashMap<String, OwnedVariant>)> {
    static TOKEN_SEQ: AtomicU64 = AtomicU64::new(0);
    let conn = Connection::session()
        .await
        .map_err(|_| BackendError::Unsupported(SCREENSHOT_IFACE))?;

    let seq = TOKEN_SEQ.fetch_add(1, Ordering::Relaxed);
    let token = format!("shotori_{}_{seq}", std::process::id());

    // Subscribe to Request::Response BEFORE invoking Screenshot so a fast
    // non-interactive portal reply cannot arrive before our signal listener.
    let rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .sender(PORTAL_DEST)
        .interface(REQUEST_IFACE)
        .member("Response")
        .build()
        .context("building portal match rule")?;
    let mut signals = MessageStream::for_match_rule(rule, &conn, NonZeroUsize::new(8))
        .await
        .context("subscribing to portal Request::Response")?;

    let mut options: HashMap<&str, Variant<'_>> = HashMap::with_capacity(3);
    options.insert("handle_token", Variant::from(token.as_str()));
    options.insert("interactive", Variant::from(false));
    options.insert("modal", Variant::from(false));

    let reply = conn
        .call_method(
            Some(PORTAL_DEST),
            PORTAL_PATH,
            Some(SCREENSHOT_IFACE),
            "Screenshot",
            &("", options),
        )
        .await
        .map_err(classify_portal_error)?;

    let handle_path: OwnedObjectPath = reply
        .body()
        .deserialize()
        .context("decoding portal request handle")?;

    while let Some(msg) = signals.next().await {
        let Ok(msg) = msg else {
            anyhow::bail!("D-Bus connection closed while waiting for screenshot portal");
        };
        if msg.header().path().map(|p| p.as_str()) != Some(handle_path.as_str()) {
            continue;
        }
        return msg
            .body()
            .deserialize::<(u32, HashMap<String, OwnedVariant>)>()
            .context("decoding portal Response payload");
    }
    anyhow::bail!("screenshot portal signal stream ended before response")
}

fn classify_portal_error(err: zbus::Error) -> anyhow::Error {
    if let zbus::Error::MethodError(ref name, _, _) = err
        && matches!(
            name.as_str(),
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
        )
    {
        return BackendError::Unsupported(SCREENSHOT_IFACE).into();
    }
    anyhow::Error::from(err).context("calling org.freedesktop.portal.Screenshot")
}

/// Convert a `file://` URI returned by the XDG portal into a local Unix path,
/// decoding percent-encoded raw bytes verbatim.
fn file_uri_to_path(uri: &str) -> anyhow::Result<PathBuf> {
    let rest = uri
        .strip_prefix("file://")
        .ok_or_else(|| anyhow::anyhow!("expected file:// URI"))?;
    let encoded_path = if let Some(after_host) = rest.strip_prefix("localhost/") {
        format!("/{after_host}")
    } else if rest.starts_with('/') {
        rest.to_owned()
    } else {
        anyhow::bail!("file:// URI has unsupported remote host");
    };
    let bytes = encoded_path.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            anyhow::ensure!(i + 2 < bytes.len(), "truncated percent escape in file URI");
            let hi = hex_nibble(bytes[i + 1])?;
            let lo = hex_nibble(bytes[i + 2])?;
            let byte = (hi << 4) | lo;
            anyhow::ensure!(byte != 0, "NUL byte in file URI");
            decoded.push(byte);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    Ok(PathBuf::from(OsString::from_vec(decoded)))
}

fn hex_nibble(b: u8) -> anyhow::Result<u8> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => anyhow::bail!("invalid hex digit in file URI"),
    }
}

/// Decode a local PNG file into tightly packed opaque RGBA8 while enforcing
/// Shotori's encoded and decoded byte ceilings before allocation.
fn decode_png_rgba(path: &Path) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let file = File::open(path)?;
    let meta = file.metadata()?;
    anyhow::ensure!(
        meta.is_file(),
        "portal screenshot path is not a regular file"
    );
    let mut encoded = Vec::new();
    let limit = platform::MAX_IMAGE_BYTES;
    file.take(limit + 1).read_to_end(&mut encoded)?;
    anyhow::ensure!(
        (encoded.len() as u64) <= limit,
        "portal screenshot exceeds 128 MiB limit"
    );
    decode_png_bytes(&encoded)
}

fn decode_png_bytes(encoded: &[u8]) -> anyhow::Result<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(encoded));
    decoder.set_transformations(
        png::Transformations::EXPAND | png::Transformations::STRIP_16 | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info()?;
    let info = reader.info();
    let (width, height) = (info.width, info.height);
    anyhow::ensure!(
        width > 0
            && height > 0
            && width <= super::MAX_IMAGE_DIMENSION
            && height <= super::MAX_IMAGE_DIMENSION,
        "invalid portal PNG dimensions {width}x{height}"
    );
    let rgba_bytes = u64::from(width)
        .checked_mul(u64::from(height))
        .and_then(|px| px.checked_mul(4))
        .context("portal PNG dimensions overflow")?;
    anyhow::ensure!(
        rgba_bytes <= super::MAX_DECODED_BYTES,
        "portal PNG exceeds 256 MiB decoded pixel budget"
    );
    let buf_size = reader
        .output_buffer_size()
        .context("portal PNG buffer size overflow")?;
    anyhow::ensure!(
        (buf_size as u64) <= super::MAX_DECODED_BYTES,
        "portal PNG output buffer exceeds decoded pixel budget"
    );
    let mut buf = vec![0u8; buf_size];
    let frame = reader.next_frame(&mut buf)?;
    let bytes = &buf[..frame.buffer_size()];
    anyhow::ensure!(
        frame.bit_depth == png::BitDepth::Eight,
        "unexpected portal PNG bit depth {:?}",
        frame.bit_depth
    );
    let mut rgba = match frame.color_type {
        png::ColorType::Rgba => bytes.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity(rgba_bytes as usize);
            for rgb in bytes.as_chunks::<3>().0 {
                out.extend_from_slice(&[rgb[0], rgb[1], rgb[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity(rgba_bytes as usize);
            for ga in bytes.as_chunks::<2>().0 {
                out.extend_from_slice(&[ga[0], ga[0], ga[0], 255]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity(rgba_bytes as usize);
            for &g in bytes {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        other => anyhow::bail!("unsupported portal PNG color type {other:?}"),
    };
    // Desktop captures are opaque; force alpha to 255 to match shm/Win32/macOS.
    for px in rgba.as_chunks_mut::<4>().0 {
        px[3] = 255;
    }
    anyhow::ensure!(
        pixels::frame_matches(&rgba, (width, height)),
        "decoded portal PNG byte count mismatch"
    );
    Ok((width, height, rgba))
}

/// Slice a single combined workspace screenshot back into one [`Capture`] per
/// output, rounding each edge independently to preserve multi-monitor bounds.
fn slice_outputs(
    img_w: u32,
    img_h: u32,
    rgba: Vec<u8>,
    outputs: &[PortalOutput],
) -> anyhow::Result<Vec<Capture>> {
    if outputs.len() == 1 {
        let o = &outputs[0];
        return Ok(vec![Capture {
            output_name: o.name.clone(),
            identity: o.identity,
            logical_pos: o.logical_pos,
            logical_size: o.logical_size,
            scale: o.scale,
            transform: o.transform,
            width: img_w,
            height: img_h,
            rgba,
        }]);
    }

    let mut min_x = i64::MAX;
    let mut min_y = i64::MAX;
    let mut max_x = i64::MIN;
    let mut max_y = i64::MIN;
    for o in outputs {
        let (lw, lh) = o.logical_size.unwrap_or(o.fallback_logical_size);
        let x0 = i64::from(o.logical_pos.0);
        let y0 = i64::from(o.logical_pos.1);
        min_x = min_x.min(x0);
        min_y = min_y.min(y0);
        max_x = max_x.max(x0 + i64::from(lw.max(1)));
        max_y = max_y.max(y0 + i64::from(lh.max(1)));
    }

    let desktop_w = (max_x - min_x).max(1) as f64;
    let desktop_h = (max_y - min_y).max(1) as f64;
    let scale_x = f64::from(img_w) / desktop_w;
    let scale_y = f64::from(img_h) / desktop_h;

    let mut caps = Vec::with_capacity(outputs.len());
    for o in outputs {
        let (lw, lh) = o.logical_size.unwrap_or(o.fallback_logical_size);
        let lx0 = (i64::from(o.logical_pos.0) - min_x) as f64;
        let ly0 = (i64::from(o.logical_pos.1) - min_y) as f64;
        let lx1 = lx0 + f64::from(lw.max(1));
        let ly1 = ly0 + f64::from(lh.max(1));

        let x0 = (lx0 * scale_x).round().clamp(0.0, f64::from(img_w)) as u32;
        let y0 = (ly0 * scale_y).round().clamp(0.0, f64::from(img_h)) as u32;
        let x1 = (lx1 * scale_x).round().clamp(0.0, f64::from(img_w)) as u32;
        let y1 = (ly1 * scale_y).round().clamp(0.0, f64::from(img_h)) as u32;
        if x1 <= x0 || y1 <= y0 {
            eprintln!(
                "[shotori] portal screenshot slice empty for {}, skipping",
                o.name
            );
            continue;
        }
        let w = x1 - x0;
        let h = y1 - y0;
        let mut slice = Vec::with_capacity((w as usize) * (h as usize) * 4);
        let src_stride = (img_w as usize) * 4;
        let row_start = (x0 as usize) * 4;
        let row_end = (x1 as usize) * 4;
        for row in y0..y1 {
            let base = (row as usize) * src_stride;
            slice.extend_from_slice(&rgba[base + row_start..base + row_end]);
        }
        caps.push(Capture {
            output_name: o.name.clone(),
            identity: o.identity,
            logical_pos: o.logical_pos,
            logical_size: o.logical_size,
            scale: o.scale,
            transform: o.transform,
            width: w,
            height: h,
            rgba: slice,
        });
    }

    anyhow::ensure!(
        !caps.is_empty(),
        "portal screenshot produced no usable output slices"
    );
    Ok(caps)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn encode_test_png(w: u32, h: u32, color: png::ColorType, data: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        {
            let mut enc = png::Encoder::new(&mut out, w, h);
            enc.set_color(color);
            enc.set_depth(png::BitDepth::Eight);
            let mut writer = enc.write_header().unwrap();
            writer.write_image_data(data).unwrap();
        }
        out
    }

    #[test]
    fn file_uri_to_path_decodes_local_and_percent_encoded_paths() {
        assert_eq!(
            file_uri_to_path("file:///tmp/shot%20%231%25.png").unwrap(),
            PathBuf::from("/tmp/shot #1%.png")
        );
        assert_eq!(
            file_uri_to_path("file://localhost/tmp/%E6%88%AA%E5%9B%BE.png").unwrap(),
            PathBuf::from("/tmp/截图.png")
        );
        assert!(file_uri_to_path("https://example.com/a.png").is_err());
        assert!(file_uri_to_path("file://remote-host/tmp/a.png").is_err());
        assert!(file_uri_to_path("file:///tmp/bad%2.png").is_err());
        assert!(file_uri_to_path("file:///tmp/bad%00.png").is_err());
    }

    #[test]
    fn decode_png_bytes_normalizes_rgb_and_rgba_to_opaque_rgba8() {
        let rgb = encode_test_png(2, 1, png::ColorType::Rgb, &[10, 20, 30, 40, 50, 60]);
        let (w, h, rgba) = decode_png_bytes(&rgb).unwrap();
        assert_eq!((w, h), (2, 1));
        assert_eq!(rgba, vec![10, 20, 30, 255, 40, 50, 60, 255]);

        let translucent = encode_test_png(1, 1, png::ColorType::Rgba, &[7, 8, 9, 128]);
        let (_, _, opaque) = decode_png_bytes(&translucent).unwrap();
        assert_eq!(opaque, vec![7, 8, 9, 255]);

        // Corrupt or truncated payloads must fail cleanly instead of panicking.
        assert!(decode_png_bytes(b"not a png").is_err());
        assert!(decode_png_bytes(&rgb[..rgb.len() / 2]).is_err());
    }

    #[test]
    fn slice_outputs_handles_negative_origins_and_mixed_layouts() {
        // Two 2x2 logical monitors side by side: left at (-2, 0), right at (0, 0),
        // captured at 2x density -> 8x4 combined RGBA image.
        let (img_w, img_h) = (8u32, 4u32);
        let mut combined = vec![0u8; (img_w * img_h * 4) as usize];
        for y in 0..img_h {
            for x in 0..img_w {
                let idx = ((y * img_w + x) * 4) as usize;
                combined[idx] = if x < 4 { 10 } else { 200 };
                combined[idx + 1] = y as u8;
                combined[idx + 2] = x as u8;
                combined[idx + 3] = 255;
            }
        }
        let outputs = vec![
            PortalOutput {
                name: "DP-1".into(),
                identity: OutputIdentity::Native,
                logical_pos: (-2, 0),
                logical_size: Some((2, 2)),
                fallback_logical_size: (2, 2),
                scale: 2.0,
                transform: Transform::Normal,
            },
            PortalOutput {
                name: "HDMI-A-1".into(),
                identity: OutputIdentity::Native,
                logical_pos: (0, 0),
                logical_size: Some((2, 2)),
                fallback_logical_size: (2, 2),
                scale: 2.0,
                transform: Transform::Normal,
            },
        ];

        let sliced = slice_outputs(img_w, img_h, combined, &outputs).unwrap();
        assert_eq!(sliced.len(), 2);
        assert_eq!((sliced[0].width, sliced[0].height), (4, 4));
        assert_eq!((sliced[1].width, sliced[1].height), (4, 4));
        // Left slice has R=10 everywhere; right slice has R=200 everywhere.
        assert!(
            sliced[0]
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == 10)
        );
        assert!(
            sliced[1]
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|px| px[0] == 200)
        );
    }
}
