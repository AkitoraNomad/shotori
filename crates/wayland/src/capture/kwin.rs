//! KDE KWin native screen capture via `org.kde.KWin.ScreenShot2`.
//!
//! KWin does not implement `zwlr-screencopy-manager-v1` or
//! `ext-image-copy-capture-v1`. When Shotori is authorized (via
//! `X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2` in its desktop
//! entry, or `KWIN_SCREENSHOT_NO_PERMISSION_CHECKS=1` during development),
//! `CaptureScreen` streams raw per-output native-resolution pixels over a pipe
//! with zero PNG encode/decode overhead.

use std::collections::HashMap;
use std::io::Read as _;
use std::os::fd::{AsFd as _, OwnedFd};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use wayland_client::protocol::wl_shm;
use zbus::{Connection, OwnedFd as ZbusOwnedFd, OwnedVariant, Variant};

use super::shm::convert_to_rgba;
use super::{Capture, OutputIdentity, Transform};

const KWIN_DEST: &str = "org.kde.KWin.ScreenShot2";
const SCREENSHOT2_PATH: &str = "/org/kde/KWin/ScreenShot2";
const SCREENSHOT2_IFACE: &str = "org.kde.KWin.ScreenShot2";

/// Per-output pipe read deadline matching the Wayland screencopy timeout.
const PIPE_TIMEOUT: Duration = Duration::from_secs(10);

/// Why KWin `ScreenShot2` could not produce frames.
#[derive(Debug)]
pub(super) enum KwinError {
    /// Session bus or KWin `ScreenShot2` service is absent (not KDE, or older KWin).
    Unavailable,
    /// KWin refused access (`NoAuthorized`: missing desktop-file restriction key).
    NotAuthorized,
    /// Transport, pipe, or pixel-conversion error after KWin accepted the call.
    Failed(anyhow::Error),
}

pub(super) struct OutputSpec {
    pub name: String,
    pub identity: OutputIdentity,
    pub logical_pos: (i32, i32),
    pub logical_size: Option<(i32, i32)>,
    pub scale: f32,
    pub transform: Transform,
}

#[derive(Debug, PartialEq, Eq)]
struct FrameMeta {
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
}

/// Capture every named output via `org.kde.KWin.ScreenShot2.CaptureScreen`.
pub(super) fn capture_outputs(outputs: &[OutputSpec]) -> Result<Vec<Capture>, KwinError> {
    if outputs.is_empty() || outputs.iter().all(|o| o.identity != OutputIdentity::Native) {
        return Err(KwinError::Unavailable);
    }
    zbus::block_on(async {
        let conn = Connection::session()
            .await
            .map_err(|_| KwinError::Unavailable)?;

        let mut caps = Vec::with_capacity(outputs.len());
        for output in outputs {
            if output.identity != OutputIdentity::Native {
                continue;
            }
            match capture_screen(&conn, &output.name).await {
                Ok((width, height, rgba)) => {
                    // KWin renders CaptureScreen already upright in the output's
                    // displayed orientation; do not apply pixels::rotate_rgba again.
                    caps.push(Capture {
                        output_name: output.name.clone(),
                        identity: output.identity,
                        logical_pos: output.logical_pos,
                        logical_size: output.logical_size,
                        scale: output.scale,
                        transform: output.transform,
                        width,
                        height,
                        rgba,
                    });
                }
                Err(err @ (KwinError::Unavailable | KwinError::NotAuthorized))
                    if caps.is_empty() =>
                {
                    return Err(err);
                }
                Err(KwinError::Failed(err)) => {
                    eprintln!(
                        "[shotori] kwin ScreenShot2 capture of {} failed: {err:#}, skipping",
                        output.name
                    );
                }
                Err(KwinError::Unavailable | KwinError::NotAuthorized) => {
                    eprintln!(
                        "[shotori] kwin ScreenShot2 lost access on {}, skipping",
                        output.name
                    );
                }
            }
        }

        if caps.is_empty() {
            Err(KwinError::Failed(anyhow::anyhow!(
                "KWin ScreenShot2 returned no usable frames"
            )))
        } else {
            Ok(caps)
        }
    })
}

async fn capture_screen(
    conn: &Connection,
    output_name: &str,
) -> Result<(u32, u32, Vec<u8>), KwinError> {
    let (mut pipe_reader, pipe_writer) = std::io::pipe()
        .context("creating ScreenShot2 pixel pipe")
        .map_err(KwinError::Failed)?;

    // Drain the pipe concurrently: KWin may write tens of megabytes (4K raw
    // pixels) before returning the D-Bus reply, which would deadlock on the
    // 64 KiB kernel pipe buffer if we waited for the reply first.
    let reader = std::thread::Builder::new()
        .name("kwin-screenshot2-pipe".into())
        .spawn(move || read_pipe_bounded(&mut pipe_reader, PIPE_TIMEOUT))
        .context("spawning ScreenShot2 pipe reader")
        .map_err(KwinError::Failed)?;

    let reply = {
        let mut options: HashMap<&str, Variant<'_>> = HashMap::with_capacity(2);
        options.insert("include-cursor", Variant::from(false));
        options.insert("native-resolution", Variant::from(true));
        let write_fd = ZbusOwnedFd::from(OwnedFd::from(pipe_writer));
        // `write_fd` drops at the end of this block so our local write end
        // closes as soon as the call finishes (or fails), guaranteeing EOF.
        conn.call_method(
            Some(KWIN_DEST),
            SCREENSHOT2_PATH,
            Some(SCREENSHOT2_IFACE),
            "CaptureScreen",
            &(output_name, options, write_fd),
        )
        .await
    };

    let reply = match reply {
        Ok(reply) => reply,
        Err(err) => {
            drop(reader.join());
            return Err(classify_dbus_error(err));
        }
    };

    let map: HashMap<String, OwnedVariant> = match reply.body().deserialize() {
        Ok(map) => map,
        Err(err) => {
            drop(reader.join());
            return Err(KwinError::Failed(
                anyhow::Error::from(err).context("decoding ScreenShot2 metadata"),
            ));
        }
    };

    let raw = reader
        .join()
        .map_err(|_| KwinError::Failed(anyhow::anyhow!("ScreenShot2 pipe reader panicked")))?
        .context("reading ScreenShot2 pixels")
        .map_err(KwinError::Failed)?;

    let meta = parse_metadata(&map).map_err(KwinError::Failed)?;
    let (w, h, stride) = (
        i32::try_from(meta.width).context("ScreenShot2 width overflow"),
        i32::try_from(meta.height).context("ScreenShot2 height overflow"),
        i32::try_from(meta.stride).context("ScreenShot2 stride overflow"),
    );
    let (w, h, stride) = (
        w.map_err(KwinError::Failed)?,
        h.map_err(KwinError::Failed)?,
        stride.map_err(KwinError::Failed)?,
    );
    let rgba = convert_to_rgba(&raw, meta.format, w, h, stride, false);
    if rgba.is_empty() {
        return Err(KwinError::Failed(anyhow::anyhow!(
            "ScreenShot2 returned malformed pixels ({}x{} stride {} {:?}, {} bytes)",
            meta.width,
            meta.height,
            meta.stride,
            meta.format,
            raw.len()
        )));
    }
    Ok((meta.width, meta.height, rgba))
}

fn classify_dbus_error(err: zbus::Error) -> KwinError {
    if let zbus::Error::MethodError(ref name, ref detail, _) = err {
        let name_str = name.as_str();
        if name_str.contains("NoAuthorized") {
            return KwinError::NotAuthorized;
        }
        if matches!(
            name_str,
            "org.freedesktop.DBus.Error.ServiceUnknown"
                | "org.freedesktop.DBus.Error.NameHasNoOwner"
                | "org.freedesktop.DBus.Error.UnknownObject"
                | "org.freedesktop.DBus.Error.UnknownInterface"
                | "org.freedesktop.DBus.Error.UnknownMethod"
        ) {
            return KwinError::Unavailable;
        }
        if detail
            .as_deref()
            .is_some_and(|d| d.to_ascii_lowercase().contains("not authorized"))
        {
            return KwinError::NotAuthorized;
        }
    }
    KwinError::Failed(anyhow::Error::from(err).context("calling org.kde.KWin.ScreenShot2"))
}

/// Map Qt6 `QImage::Format` integer ordinals (from `QtGui/qimage.h`) to the
/// equivalent little-endian `wl_shm::Format` byte layouts supported by
/// [`convert_to_rgba`].
///
/// Desktop captures are opaque; premultiplied alpha formats carry RGB values
/// already composited over an opaque background, so treating them as opaque
/// 8-bit layouts preserves exact colors.
fn qimage_format_to_shm(qimage_format: u32) -> Option<wl_shm::Format> {
    match qimage_format {
        // Format_RGB32 (4), Format_ARGB32 (5), Format_ARGB32_Premultiplied (6):
        // little-endian memory order [B, G, R, X/A].
        4 => Some(wl_shm::Format::Xrgb8888),
        5 | 6 => Some(wl_shm::Format::Argb8888),
        // Format_RGB888 (13): packed 24-bit [R, G, B], matching wl_shm Bgr888 on LE.
        13 => Some(wl_shm::Format::Bgr888),
        // Format_RGBX8888 (16), Format_RGBA8888 (17), Format_RGBA8888_Premultiplied (18):
        // byte-order [R, G, B, X/A], matching wl_shm Xbgr8888/Abgr8888 on LE.
        16 => Some(wl_shm::Format::Xbgr8888),
        17 | 18 => Some(wl_shm::Format::Abgr8888),
        // Format_BGR888 (29): packed 24-bit [B, G, R], matching wl_shm Rgb888 on LE.
        29 => Some(wl_shm::Format::Rgb888),
        _ => None,
    }
}

fn read_u32(map: &HashMap<String, OwnedVariant>, key: &str) -> anyhow::Result<u32> {
    let val = map
        .get(key)
        .with_context(|| format!("ScreenShot2 response missing '{key}'"))?;
    if let Ok(v) = u32::try_from(val) {
        return Ok(v);
    }
    if let Ok(v) = i32::try_from(val)
        && v >= 0
    {
        return Ok(v as u32);
    }
    if let Ok(v) = u64::try_from(val)
        && let Ok(u) = u32::try_from(v)
    {
        return Ok(u);
    }
    anyhow::bail!("ScreenShot2 '{key}' has unsupported integer type")
}

fn parse_metadata(map: &HashMap<String, OwnedVariant>) -> anyhow::Result<FrameMeta> {
    if let Some(kind) = map.get("type") {
        let kind: &str = kind
            .downcast_ref()
            .context("ScreenShot2 'type' is not a string")?;
        anyhow::ensure!(
            kind == "raw",
            "unsupported ScreenShot2 payload type: {kind:?}"
        );
    }
    let width = read_u32(map, "width")?;
    let height = read_u32(map, "height")?;
    let stride = read_u32(map, "stride")?;
    let qfmt = read_u32(map, "format")?;
    anyhow::ensure!(
        width > 0
            && height > 0
            && width <= super::MAX_IMAGE_DIMENSION
            && height <= super::MAX_IMAGE_DIMENSION,
        "invalid ScreenShot2 dimensions {width}x{height}"
    );
    let format =
        qimage_format_to_shm(qfmt).with_context(|| format!("unsupported QImage::Format {qfmt}"))?;
    Ok(FrameMeta {
        width,
        height,
        stride,
        format,
    })
}

fn read_pipe_bounded(
    pipe: &mut std::io::PipeReader,
    timeout: Duration,
) -> std::io::Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 64 * 1024];
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "KWin ScreenShot2 pipe timed out",
            ));
        }
        let ts = rustix::event::Timespec {
            tv_sec: remaining.as_secs() as _,
            tv_nsec: remaining.subsec_nanos() as _,
        };
        let fd = pipe.as_fd();
        let mut fds = [rustix::event::PollFd::new(
            &fd,
            rustix::event::PollFlags::IN,
        )];
        match rustix::event::poll(&mut fds, Some(&ts)) {
            Ok(0) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "KWin ScreenShot2 pipe timed out",
                ));
            }
            Ok(_) => {}
            Err(rustix::io::Errno::INTR) => continue,
            Err(err) => return Err(std::io::Error::from(err)),
        }
        match pipe.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                let next = bytes.len().saturating_add(n) as u64;
                if next > super::MAX_DECODED_BYTES {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "KWin ScreenShot2 payload exceeds decoded pixel budget",
                    ));
                }
                bytes.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn qimage_formats_map_to_expected_little_endian_shm_layouts() {
        assert_eq!(qimage_format_to_shm(4), Some(wl_shm::Format::Xrgb8888));
        assert_eq!(qimage_format_to_shm(5), Some(wl_shm::Format::Argb8888));
        assert_eq!(qimage_format_to_shm(6), Some(wl_shm::Format::Argb8888));
        assert_eq!(qimage_format_to_shm(13), Some(wl_shm::Format::Bgr888));
        assert_eq!(qimage_format_to_shm(16), Some(wl_shm::Format::Xbgr8888));
        assert_eq!(qimage_format_to_shm(17), Some(wl_shm::Format::Abgr8888));
        assert_eq!(qimage_format_to_shm(18), Some(wl_shm::Format::Abgr8888));
        assert_eq!(qimage_format_to_shm(29), Some(wl_shm::Format::Rgb888));
        // Invalid / 10-bit / float formats must fail soft rather than scrambling channels.
        assert_eq!(qimage_format_to_shm(0), None);
        assert_eq!(qimage_format_to_shm(19), None);
        assert_eq!(qimage_format_to_shm(31), None);
    }

    #[test]
    fn parse_metadata_accepts_raw_u32_and_i32_and_rejects_bad_payloads() -> anyhow::Result<()> {
        let mut map = HashMap::new();
        map.insert("type".into(), OwnedVariant::try_from(Variant::from("raw"))?);
        map.insert("width".into(), OwnedVariant::from(1920u32));
        map.insert("height".into(), OwnedVariant::from(1080i32));
        map.insert("stride".into(), OwnedVariant::from(7680u32));
        map.insert("format".into(), OwnedVariant::from(6u32));
        assert_eq!(
            parse_metadata(&map)?,
            FrameMeta {
                width: 1920,
                height: 1080,
                stride: 7680,
                format: wl_shm::Format::Argb8888,
            }
        );

        let mut bad_type = map.clone();
        bad_type.insert("type".into(), OwnedVariant::try_from(Variant::from("png"))?);
        assert!(parse_metadata(&bad_type).is_err());

        let mut bad_fmt = map.clone();
        bad_fmt.insert("format".into(), OwnedVariant::from(99u32));
        assert!(parse_metadata(&bad_fmt).is_err());

        let mut zero_dim = map;
        zero_dim.insert("width".into(), OwnedVariant::from(0u32));
        assert!(parse_metadata(&zero_dim).is_err());
        Ok(())
    }

    #[test]
    fn read_pipe_bounded_reads_to_eof_and_times_out_when_stalled() {
        let (mut reader, mut writer) = std::io::pipe().unwrap();
        let writer_thread = std::thread::spawn(move || {
            writer.write_all(&[1, 2, 3, 4]).unwrap();
        });
        let got = read_pipe_bounded(&mut reader, Duration::from_secs(2)).unwrap();
        writer_thread.join().unwrap();
        assert_eq!(got, vec![1, 2, 3, 4]);

        let (mut stalled_reader, _keep_open) = std::io::pipe().unwrap();
        let err = read_pipe_bounded(&mut stalled_reader, Duration::from_millis(25)).unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
    }

    #[test]
    fn classify_dbus_error_distinguishes_unauthorized_from_missing_service() {
        let mk = |name: &'static str, detail: Option<&str>| -> zbus::Error {
            let err_name = zbus::names::OwnedErrorName::try_from(name).unwrap();
            let msg = zbus::message::Message::method_call("/", "Ping")
                .build(&())
                .unwrap();
            zbus::Error::MethodError(err_name, detail.map(str::to_owned), msg)
        };
        assert!(matches!(
            classify_dbus_error(mk("org.kde.KWin.ScreenShot2.Error.NoAuthorized", None)),
            KwinError::NotAuthorized
        ));
        assert!(matches!(
            classify_dbus_error(mk("org.freedesktop.DBus.Error.ServiceUnknown", None)),
            KwinError::Unavailable
        ));
        assert!(matches!(
            classify_dbus_error(mk(
                "org.kde.KWin.ScreenShot2.Error.Generic",
                Some("The process is not authorized to take a screenshot")
            )),
            KwinError::NotAuthorized
        ));
        assert!(matches!(
            classify_dbus_error(mk("org.kde.KWin.ScreenShot2.Error.Failed", Some("boom"))),
            KwinError::Failed(_)
        ));
    }
}
