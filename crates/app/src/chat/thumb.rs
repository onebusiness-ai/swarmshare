//! Small previews of pictures posted in chats, made by the sender.

use std::{io::Cursor, path::Path};

use swarmshare_proto::chat::{MAX_THUMBNAIL, Thumbnail};

/// Pictures larger than this aren't opened for a preview.
const MAX_SOURCE: u64 = 64 * 1024 * 1024;
const PICTURES: [&str; 7] = ["jpg", "jpeg", "png", "gif", "webp", "bmp", "jfif"];

pub fn is_picture(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| PICTURES.contains(&e.to_ascii_lowercase().as_str()))
}

/// A JPEG of at most [`MAX_THUMBNAIL`] bytes, for a picture file; None for anything else.
pub fn make(path: &Path) -> Option<Thumbnail> {
    let name = path.file_name()?.to_str()?;
    if !is_picture(name) || std::fs::metadata(path).ok()?.len() > MAX_SOURCE {
        return None;
    }
    let img = image::ImageReader::open(path)
        .ok()?
        .with_guessed_format()
        .ok()?
        .decode()
        .ok()?;
    for (side, quality) in [(360, 75), (280, 60), (200, 50), (140, 40)] {
        let small = img.thumbnail(side, side).to_rgb8();
        let mut jpeg = Vec::new();
        let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, quality);
        if small.write_with_encoder(encoder).is_err() {
            return None;
        }
        if jpeg.len() <= MAX_THUMBNAIL {
            return Some(Thumbnail {
                width: u16::try_from(small.width()).ok()?,
                height: u16::try_from(small.height()).ok()?,
                jpeg,
            });
        }
    }
    None
}

/// Decodes a received preview (untrusted: bounded by its checked size).
pub fn decode(t: &Thumbnail) -> Option<(usize, usize, Vec<u8>)> {
    let mut reader = image::ImageReader::new(Cursor::new(&t.jpeg));
    reader.set_format(image::ImageFormat::Jpeg);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(1024);
    limits.max_image_height = Some(1024);
    limits.max_alloc = Some(8 * 1024 * 1024);
    reader.limits(limits);
    let img = reader.decode().ok()?.to_rgba8();
    Some((img.width() as usize, img.height() as usize, img.into_raw()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pictures_get_a_small_preview() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("photo.png");
        let img = image::RgbImage::from_fn(1600, 1200, |x, y| {
            image::Rgb([(x % 256) as u8, (y % 256) as u8, ((x * y) % 256) as u8])
        });
        img.save(&path).unwrap();
        let t = make(&path).unwrap();
        assert!(t.jpeg.len() <= MAX_THUMBNAIL);
        assert_eq!((t.width, t.height), (360, 270));
        let (w, h, rgba) = decode(&t).unwrap();
        assert_eq!((w, h, rgba.len()), (360, 270, 360 * 270 * 4));

        let text = dir.path().join("notes.txt");
        std::fs::write(&text, "hi").unwrap();
        assert!(make(&text).is_none());
        // Named like a picture, but isn't one.
        let fake = dir.path().join("fake.jpg");
        std::fs::write(&fake, "not a picture").unwrap();
        assert!(make(&fake).is_none());
    }
}
