//! Linux desktop acquisition and SHM normalization.
mod driver;
mod kwin;
mod portal;
/// Prefer wl_output v4, retaining the xdg name on older compositors.
pub fn record_name(current: &mut String, name: String, primary: bool) {
    if !name.is_empty() && (primary || current.is_empty()) {
        *current = name;
    }
}

mod shm;
mod wayland;

pub use driver::Wayland;
use platform::capture::{
    BackendError, Capture, DesktopBackend, OutputIdentity, OutputInfo, Transform,
};
pub(crate) use wayland::transform_from_wayland;

pub use shm::convert_xrgb;
pub use shm::{PreparedBuffer, ShmLayout};
pub(crate) use shm::{convert_to_rgba, shm_bytes_per_pixel};

pub const BACKEND: Wayland = Wayland;

/// Shared capture pixel ceilings matching `image_codec`'s 256 MiB / 80,000 px
/// limits so hostile or corrupted D-Bus / portal frames cannot exhaust memory.
pub(super) const MAX_IMAGE_DIMENSION: u32 = 80_000;
pub(super) const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

#[cfg(test)]
mod tests {
    #[test]
    fn xdg_name_survives_missing_core_name_in_either_order() {
        let mut name = String::new();
        super::record_name(&mut name, "fallback".into(), false);
        super::record_name(&mut name, String::new(), true);
        assert_eq!(name, "fallback");
        super::record_name(&mut name, "primary".into(), true);
        super::record_name(&mut name, "fallback".into(), false);
        assert_eq!(name, "primary");
    }
}
