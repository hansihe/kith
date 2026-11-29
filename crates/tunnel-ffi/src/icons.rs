//! App icons on disk: a manifest's icon, decoded with bounds, scaled down
//! to at most [`MAX_STORED`] px and stored as PNG under
//! `<storage>/icons/<host>/`. Re-encoding drops anything but the pixels,
//! and the decoders are memory-safe Rust: the image comes from the server.
//!
//! Blocking: call from a blocking thread.

use std::fs;
use std::io::{self, Cursor, Write};
use std::path::Path;

use image::imageops::FilterType;
use image::{ImageFormat, ImageReader, Limits};
use sha2::{Digest, Sha256};

use crate::web_manifest::IconKind;

/// Larger sources are refused.
const MAX_SOURCE: u32 = 4096;
/// Stored icons are at most this many px per side.
pub const MAX_STORED: u32 = 256;

/// Icon files are ours: `<kind>-<hash>.png`.
pub fn is_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".png") else {
        return false;
    };
    let Some((kind, hash)) = stem.split_once('-') else {
        return false;
    };
    !kind.is_empty()
        && kind.bytes().all(|b| b.is_ascii_lowercase())
        && (1..=16).contains(&hash.len())
        && hash.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The file `kind`'s icon from `src` is stored as.
pub fn file_name(kind: IconKind, src: &str) -> String {
    let hash = Sha256::digest(src.as_bytes());
    let hex: String = hash[..4].iter().map(|b| format!("{b:02x}")).collect();
    format!("{}-{hex}.png", kind.purpose())
}

/// Decodes `bytes`, scales and stores them in `dir` as `kind`'s icon for
/// `src`. Returns the file name, or `None` if they aren't an image we
/// take (PNG, JPEG, WebP, GIF or ICO, at most [`MAX_SOURCE`] px a side).
pub fn store(dir: &Path, kind: IconKind, src: &str, bytes: &[u8]) -> io::Result<Option<String>> {
    let Some(png) = to_png(bytes) else {
        return Ok(None);
    };
    fs::create_dir_all(dir)?;
    let name = file_name(kind, src);
    let tmp = dir.join(format!(".{name}.tmp"));
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&png)?;
    file.sync_all()?;
    fs::rename(&tmp, dir.join(&name))?;
    Ok(Some(name))
}

/// The image in `bytes`, at most [`MAX_STORED`] px a side, as PNG.
fn to_png(bytes: &[u8]) -> Option<Vec<u8>> {
    let mut reader = ImageReader::new(Cursor::new(bytes))
        .with_guessed_format()
        .ok()?;
    if !matches!(
        reader.format(),
        Some(
            ImageFormat::Png
                | ImageFormat::Jpeg
                | ImageFormat::WebP
                | ImageFormat::Gif
                | ImageFormat::Ico
        )
    ) {
        return None;
    }
    let mut limits = Limits::default();
    limits.max_image_width = Some(MAX_SOURCE);
    limits.max_image_height = Some(MAX_SOURCE);
    limits.max_alloc = Some(128 << 20);
    reader.limits(limits);
    let image = reader.decode().ok()?;
    if image.width() == 0 || image.height() == 0 {
        return None;
    }
    let image = if image.width().max(image.height()) > MAX_STORED {
        image.resize(MAX_STORED, MAX_STORED, FilterType::Triangle)
    } else {
        image
    };
    let mut out = Cursor::new(Vec::new());
    image
        .into_rgba8()
        .write_to(&mut out, ImageFormat::Png)
        .ok()?;
    Some(out.into_inner())
}

/// Deletes the files in `dir` that aren't in `keep`.
pub fn prune(dir: &Path, keep: &[&str]) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !keep.iter().any(|k| entry.file_name() == **k) {
            fs::remove_file(entry.path()).ok();
        }
    }
}

#[cfg(test)]
mod tests {
    use image::{DynamicImage, RgbaImage};

    use super::*;

    fn encoded(w: u32, h: u32, format: ImageFormat) -> Vec<u8> {
        let image = DynamicImage::ImageRgba8(RgbaImage::from_pixel(w, h, [10, 20, 30, 255].into()));
        let image = if format == ImageFormat::Jpeg {
            DynamicImage::ImageRgb8(image.into_rgb8())
        } else {
            image
        };
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn stores_scaled_pngs() {
        let dir = tempfile::tempdir().unwrap();
        let name = store(
            dir.path(),
            IconKind::Any,
            "https://a.alt/i.png",
            &encoded(512, 256, ImageFormat::Png),
        )
        .unwrap()
        .unwrap();
        assert!(is_file_name(&name) && name.starts_with("any-"), "{name}");
        assert_eq!(name, file_name(IconKind::Any, "https://a.alt/i.png"));
        let stored = image::open(dir.path().join(&name)).unwrap();
        assert_eq!(
            (stored.width(), stored.height()),
            (MAX_STORED, MAX_STORED / 2)
        );

        // Small ones stay as they are; JPEG and GIF become PNG too.
        for format in [ImageFormat::Jpeg, ImageFormat::Gif] {
            let name = store(
                dir.path(),
                IconKind::Maskable,
                "m",
                &encoded(48, 48, format),
            )
            .unwrap()
            .unwrap();
            let stored = image::open(dir.path().join(&name)).unwrap();
            assert_eq!(stored.width(), 48);
        }

        // Not an image, an SVG, or too large.
        assert_eq!(
            store(dir.path(), IconKind::Any, "x", b"<svg/>").unwrap(),
            None
        );
        assert_eq!(
            store(dir.path(), IconKind::Any, "x", b"junk").unwrap(),
            None
        );
        let huge = encoded(MAX_SOURCE + 1, 1, ImageFormat::Png);
        assert_eq!(store(dir.path(), IconKind::Any, "x", &huge).unwrap(), None);

        prune(dir.path(), &[name.as_str()]);
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect();
        assert_eq!(left, vec![std::ffi::OsString::from(&name)]);
    }

    #[test]
    fn file_names() {
        for good in ["any-1a2b3c4d.png", "maskable-0.png"] {
            assert!(is_file_name(good), "{good}");
        }
        for bad in [
            "../../x",
            "any-1A.png",
            "any-.png",
            "-1a.png",
            "any-1a.jpg",
            "any-12345678901234567.png",
            "a/b-1.png",
        ] {
            assert!(!is_file_name(bad), "{bad}");
        }
    }
}
