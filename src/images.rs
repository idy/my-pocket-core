//! Page and cover pictures: JPEG and PNG decoded and scaled in Rust, since
//! raylib is built without JPEG support, and cached covers written as PNG.

use image::imageops::FilterType;
use std::path::Path;

/// RGBA pixels without row padding.
#[derive(Clone, Debug, PartialEq)]
pub struct Pixels {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// The size that fits `w`×`h` within `max`, never larger than it was.
pub fn fit_within(w: u32, h: u32, max: (u32, u32)) -> (u32, u32) {
    let scale = (max.0 as f64 / w.max(1) as f64).min(max.1 as f64 / h.max(1) as f64).min(1.0);
    (((w as f64 * scale).round() as u32).max(1), ((h as f64 * scale).round() as u32).max(1))
}

/// Loads a picture, scaled down to fit within `max`.
pub fn load(path: &Path, max: (u32, u32)) -> Result<Pixels, String> {
    let image = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let (w, h) = fit_within(image.width(), image.height(), max);
    let image =
        if (w, h) == (image.width(), image.height()) { image } else { image.resize_exact(w, h, FilterType::Triangle) };
    let rgba = image.into_rgba8();
    Ok(Pixels { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
}

/// Loads a picture cropped and scaled to fill `width`×`height` exactly.
pub fn load_cover(path: &Path, width: u32, height: u32) -> Result<Pixels, String> {
    let w = width.max(1);
    let h = height.max(1);
    let image = image::ImageReader::open(path)
        .map_err(|e| e.to_string())?
        .with_guessed_format()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let resized = if (image.width(), image.height()) == (w, h) {
        image
    } else {
        image.resize_to_fill(w, h, FilterType::Triangle)
    };
    let rgba = resized.into_rgba8();
    Ok(Pixels { width: rgba.width(), height: rgba.height(), rgba: rgba.into_raw() })
}

pub fn save_png(path: &Path, pixels: &Pixels) -> Result<(), String> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    }
    let tmp = path.with_extension("png.new");
    image::save_buffer_with_format(
        &tmp,
        &pixels.rgba,
        pixels.width,
        pixels.height,
        image::ExtendedColorType::Rgba8,
        image::ImageFormat::Png,
    )
    .map_err(|e| e.to_string())?;
    crate::replace_file(&tmp, path).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_and_round_trips() {
        assert_eq!(fit_within(1200, 900, (320, 240)), (320, 240));
        assert_eq!(fit_within(900, 1200, (320, 240)), (180, 240));
        assert_eq!(fit_within(100, 50, (320, 240)), (100, 50));
        let dir = std::env::temp_dir().join(format!("my-pocket-core-images-{}", std::process::id()));
        let big = Pixels { width: 40, height: 20, rgba: [10u8, 200, 30, 255].repeat(800) };
        save_png(&dir.join("a.png"), &big).unwrap();
        assert_eq!(load(&dir.join("a.png"), (100, 100)).unwrap(), big);
        let small = load(&dir.join("a.png"), (10, 10)).unwrap();
        assert_eq!((small.width, small.height), (10, 5));
        assert_eq!(&small.rgba[..4], &[10, 200, 30, 255]);
        let cover = load_cover(&dir.join("a.png"), 12, 12).unwrap();
        assert_eq!((cover.width, cover.height), (12, 12));
        let mut jpeg = Vec::new();
        image::RgbImage::from_pixel(16, 8, image::Rgb([200, 40, 40]))
            .write_to(&mut std::io::Cursor::new(&mut jpeg), image::ImageFormat::Jpeg)
            .unwrap();
        std::fs::write(dir.join("001.jpg"), jpeg).unwrap();
        let page = load(&dir.join("001.jpg"), (640, 480)).unwrap();
        assert_eq!((page.width, page.height), (16, 8));
        assert!(page.rgba[0] > 150 && page.rgba[1] < 90);
        assert!(load(&dir.join("missing.jpg"), (1, 1)).is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
