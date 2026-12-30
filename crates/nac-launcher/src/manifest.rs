//! Launcher-side app discovery wrapper and icon pre-decode validation.
//!
//! All folder layout, manifest parsing, locking, tidying, update, and revert rules live in
//! [`nac_apps`]. This module re-exports the public types needed by `nac-launcher` and adds the
//! PNG icon dimension guard used before decoding icons on the launcher page.

use std::path::Path;

pub use nac_apps::{
    AppId, AppKind, AppManifest, AppVersion, MAX_APP_ID_LEN, MAX_MANIFEST_BYTES, MAX_VERSION_LEN,
    Scan, find_backup, install_staged, read_bounded, revert_app,
};

/// Maximum byte size of an app's `icon.png` file before decoding.
pub const MAX_ICON_BYTES: u64 = 256 * 1024;

/// Maximum width or height (in pixels) of an app's `icon.png` before full decoding.
pub const MAX_ICON_DIMENSION: u32 = 512;

/// Scans `apps_dir` for live `.app` folders via [`nac_apps::scan_apps`], logging any skipped
/// folders or recovery issues to stderr.
pub fn scan_apps(apps_dir: &Path) -> Scan {
    nac_apps::scan_apps(apps_dir, &mut |args| {
        nac_app::runtime::log(format_args!("nac-launcher: {args}"));
    })
}

/// Reads an icon file and validates its byte size and PNG IHDR dimensions before full decoding.
///
/// Checking the 24-byte PNG header before handing bytes to a PNG decoder prevents a small
/// compressed decompression bomb (e.g. 20000×20000) from exhausting RAM on the head unit.
pub fn load_checked_icon_png(path: &Path) -> Result<Vec<u8>, String> {
    let bytes = read_bounded(path, MAX_ICON_BYTES)?;
    validate_png_dimensions(&bytes)?;
    Ok(bytes)
}

/// Checks the PNG signature and IHDR width/height against [`MAX_ICON_DIMENSION`].
pub fn validate_png_dimensions(bytes: &[u8]) -> Result<(u32, u32), String> {
    const PNG_SIG: [u8; 8] = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    if bytes.len() < 24 || bytes[..8] != PNG_SIG || &bytes[12..16] != b"IHDR" {
        return Err("not a valid PNG header".to_owned());
    }
    let width = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
    let height = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
    if width == 0 || height == 0 {
        return Err("PNG has zero dimension".to_owned());
    }
    if width > MAX_ICON_DIMENSION || height > MAX_ICON_DIMENSION {
        return Err(format!(
            "PNG dimensions {width}x{height} exceed {MAX_ICON_DIMENSION}x{MAX_ICON_DIMENSION}"
        ));
    }
    Ok((width, height))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_dimension_guard_rejects_oversized_icons() {
        let mut hdr = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        hdr.extend_from_slice(&13u32.to_be_bytes());
        hdr.extend_from_slice(b"IHDR");
        hdr.extend_from_slice(&96u32.to_be_bytes());
        hdr.extend_from_slice(&96u32.to_be_bytes());
        assert_eq!(validate_png_dimensions(&hdr), Ok((96, 96)));

        hdr[16..20].copy_from_slice(&4096u32.to_be_bytes());
        assert!(validate_png_dimensions(&hdr).is_err());
    }
}
