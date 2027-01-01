//! Match native connector names across capture and GTK connections.
//! Legacy wl_output geometry can report (0, 0) for every monitor (#63).
use super::{Capture, DesktopBackend, OutputIdentity, OutputInfo, kwin, portal, wayland};
use crate::wayland_wait;

pub struct Wayland;

impl DesktopBackend for Wayland {
    fn outputs(&self) -> anyhow::Result<Vec<OutputInfo>> {
        probe_outputs()
    }

    fn freeze(&self) -> anyhow::Result<Vec<Capture>> {
        capture_all_outputs()
    }
}

/// Convert each successful output independently after closing the connection.
fn capture_all_outputs() -> anyhow::Result<Vec<Capture>> {
    let (conn, mut queue, mut app) = discover()?;

    // ① Prefer standardized `ext-image-copy-capture-v1` (SHM) when advertised.
    if let (Some(source_mgr), Some(capture_mgr)) =
        (app.ext_source_mgr.take(), app.ext_capture_mgr.take())
    {
        let qh = queue.handle();
        for (i, output) in app.outputs.iter_mut().enumerate() {
            let source = source_mgr.create_source(&output.output, &qh, ());
            let session = capture_mgr.create_session(
                &source,
                wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::Options::empty(),
                &qh,
                i,
            );
            output.frame = Some(wayland::FrameState::for_ext(source, session));
        }
        wait_and_expire(&conn, &mut queue, &mut app, "ext-image-copy-capture")?;
        for output in &mut app.outputs {
            if let Some(frame) = &mut output.frame {
                frame.destroy_ext_proxies();
            }
        }
        drop(conn.flush());
        if app
            .outputs
            .iter()
            .any(|o| o.frame.as_ref().is_some_and(wayland::FrameState::is_ready))
            || app.manager.is_none()
        {
            drop(queue);
            drop(conn);
            return convert_wayland_outputs(app.outputs);
        }
        // Compositor advertised ext-image-copy-capture without usable SHM
        // formats (e.g. DMA-BUF only); retry via zwlr-screencopy on the same
        // connection.
        for output in &mut app.outputs {
            output.frame = None;
        }
    }

    // ② Classic wlroots / niri / sway / Hyprland `zwlr-screencopy-manager-v1`.
    if let Some(manager) = app.manager.take() {
        let qh = queue.handle();
        for (i, output) in app.outputs.iter_mut().enumerate() {
            manager.capture_output(0, &output.output, &qh, i);
            output.frame = Some(wayland::FrameState::default());
        }
        wait_and_expire(&conn, &mut queue, &mut app, "screencopy")?;
        drop(queue);
        drop(conn);
        return convert_wayland_outputs(app.outputs);
    }

    // No Wayland screencopy protocol was advertised (e.g. KDE Plasma / KWin or
    // GNOME). Close the Wayland probe connection and capture via D-Bus using
    // the already-discovered output layout.
    drop(queue);
    drop(conn);

    // ③ KDE KWin native `org.kde.KWin.ScreenShot2` (raw per-output pipe).
    let kwin_specs: Vec<kwin::OutputSpec> = app
        .outputs
        .iter()
        .enumerate()
        .map(|(idx, o)| {
            let (name, identity) = output_name(o.name.clone(), idx);
            kwin::OutputSpec {
                name,
                identity,
                logical_pos: o.logical_pos,
                logical_size: o.logical_size,
                scale: o.scale,
                transform: o.transform,
            }
        })
        .collect();
    match kwin::capture_outputs(&kwin_specs) {
        Ok(caps) => return Ok(caps),
        Err(kwin::KwinError::Unavailable) => {}
        Err(kwin::KwinError::NotAuthorized) => {
            eprintln!(
                "[shotori] KWin ScreenShot2 unauthorized; falling back to XDG Screenshot portal \
                 (install shotori.desktop for direct capture)"
            );
        }
        Err(kwin::KwinError::Failed(err)) => {
            eprintln!(
                "[shotori] KWin ScreenShot2 failed ({err:#}); falling back to XDG Screenshot portal"
            );
        }
    }

    // ④ XDG Desktop Portal `org.freedesktop.portal.Screenshot` fallback.
    let portal_specs: Vec<portal::PortalOutput> = app
        .outputs
        .iter()
        .enumerate()
        .map(|(idx, o)| {
            let (name, identity) = output_name(o.name.clone(), idx);
            let fallback_logical_size = fallback_logical_size(o);
            portal::PortalOutput {
                name,
                identity,
                logical_pos: o.logical_pos,
                logical_size: o.logical_size,
                fallback_logical_size,
                scale: o.scale,
                transform: o.transform,
            }
        })
        .collect();
    portal::capture_outputs(&portal_specs)
}

fn wait_and_expire(
    conn: &wayland_client::Connection,
    queue: &mut wayland_client::EventQueue<wayland::App>,
    app: &mut wayland::App,
    label: &str,
) -> anyhow::Result<()> {
    // Buffer announcements are part of the same deadline. An extra
    // blocking roundtrip here would bypass the frame timeout entirely.
    if !wayland_wait::dispatch_until(
        conn,
        queue,
        app,
        std::time::Duration::from_secs(10),
        wayland::App::all_frames_done,
    )? {
        for output in &mut app.outputs {
            if let Some(frame) = &mut output.frame
                && frame.expire()
            {
                eprintln!("[shotori] {label} timed out on {}", output.name);
            }
        }
    }
    Ok(())
}

fn convert_wayland_outputs(outputs: Vec<wayland::OutputState>) -> anyhow::Result<Vec<Capture>> {
    let mut caps = Vec::new();
    for (idx, o) in outputs.into_iter().enumerate() {
        let Some(frame) = o.frame else { continue };
        let transform = frame.pixel_transform(o.transform);
        let (w, h, rgba) = match frame.into_rgba() {
            Ok(pixels) => pixels,
            Err(err) => {
                eprintln!("[shotori] capture of {} failed: {err}, skipping", o.name);
                continue;
            }
        };
        let rgba = pixels::rotate_rgba(rgba, w, h, transform);
        let (rw, rh) = pixels::rotated_size(w, h, transform);
        let (output_name, identity) = output_name(o.name, idx);
        caps.push(Capture {
            output_name,
            identity,
            logical_pos: o.logical_pos,
            logical_size: o.logical_size,
            scale: o.scale,
            transform: o.transform,
            width: rw,
            height: rh,
            rgba,
        });
    }
    Ok(caps)
}

fn fallback_logical_size(o: &wayland::OutputState) -> (i32, i32) {
    let physical_size = o
        .mode_size
        .map(|(w, h)| pixels::rotated_size(w, h, o.transform))
        .unwrap_or((0, 0));
    let s = o.scale.max(1.);
    (
        (physical_size.0 as f32 / s).round().max(1.) as i32,
        (physical_size.1 as f32 / s).round().max(1.) as i32,
    )
}

/// Discovery needs no screen-recording capability. Capture reuses this
/// connection so a hotplug between two independent probes cannot mix layouts.
fn discover() -> anyhow::Result<(
    wayland_client::Connection,
    wayland_client::EventQueue<wayland::App>,
    wayland::App,
)> {
    use wayland::App;
    let conn = wayland_client::Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());

    let mut app = App::default();
    wayland_wait::roundtrip(&conn, &mut queue, &mut app)?; // globals in hand (including all wl_outputs)

    if app.outputs.is_empty() {
        anyhow::bail!("no wl_output available");
    }
    // Ask for each output's logical geometry (true scale + transform) via
    // zxdg_output_v1 — the events arrive during the next roundtrip below
    if let Some(xdg) = app.xdg_manager.as_ref() {
        for (i, o) in app.outputs.iter().enumerate() {
            xdg.get_xdg_output(&o.output, &qh, i);
        }
    }
    wayland_wait::roundtrip(&conn, &mut queue, &mut app)?; // each output's name/geometry/scale/logical-size in hand

    Ok((conn, queue, app))
}

/// Probe connected Wayland outputs (`wl_output` + `zxdg_output_v1`) without
/// copying pixels. Two Wayland roundtrips (~1–2 ms) and works even on
/// compositors that do not expose `zwlr-screencopy`.
fn probe_outputs() -> anyhow::Result<Vec<OutputInfo>> {
    let (_, _, app) = discover()?;
    Ok(app
        .outputs
        .into_iter()
        .enumerate()
        .map(|(idx, o)| {
            let physical_size = o
                .mode_size
                .map(|(w, h)| pixels::rotated_size(w, h, o.transform))
                .unwrap_or((0, 0));
            let logical_size = o.logical_size.unwrap_or_else(|| {
                let s = o.scale.max(1.);
                (
                    (physical_size.0 as f32 / s).round() as i32,
                    (physical_size.1 as f32 / s).round() as i32,
                )
            });
            let (name, identity) = output_name(o.name, idx);
            OutputInfo {
                identity,
                name,
                description: o.description,
                make: o.make,
                model: o.model,
                logical_pos: o.logical_pos,
                physical_size,
                logical_size,
                native_scale: o.scale.max(1.),
                transform: o.transform,
                refresh_mhz: o.refresh_mhz,
            }
        })
        .collect())
}

// Legacy compositors may omit connector names. Use the same temporary
// identity in both paths without assuming it survives a hotplug.
fn output_name(name: String, idx: usize) -> (String, OutputIdentity) {
    if name.is_empty() {
        (format!("output-{idx}"), OutputIdentity::SessionOnly)
    } else {
        (name, OutputIdentity::Native)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_labels_do_not_impersonate_native_connectors() {
        let (alias, identity) = output_name(String::new(), 0);
        assert_eq!(identity, OutputIdentity::SessionOnly);
        assert_eq!(output_name(alias, 1).1, OutputIdentity::Native);
    }
}
