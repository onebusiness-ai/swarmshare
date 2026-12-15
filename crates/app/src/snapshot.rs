//! Screen snapshots for chats: a picture of the screen that the user crops before sending.
//! Nothing leaves this device until the user sends the cropped part.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

/// A captured screen, RGBA.
pub struct Shot {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// Whether this build can take snapshots (recording the screen is macOS and Windows only).
pub fn supported() -> bool {
    cfg!(all(
        feature = "screen",
        any(target_os = "macos", target_os = "windows")
    )) || test_picture()
}

/// SWARMSHARE_DEV_TEST_SCREEN=1 (dev builds): a test picture instead of the real screen.
fn test_picture() -> bool {
    cfg!(feature = "dev-screenshot") && std::env::var_os("SWARMSHARE_DEV_TEST_SCREEN").is_some()
}

/// Captures the main screen.
pub fn capture() -> Result<Shot> {
    if test_picture() {
        let (width, height) = (1440, 900);
        let mut rgba = Vec::with_capacity(width * height * 4);
        for y in 0..height {
            for x in 0..width {
                let window = (300..1100).contains(&x) && (200..700).contains(&y);
                let (r, g, b) = if window {
                    if y < 240 {
                        (40, 44, 60)
                    } else {
                        (245, 246, 250)
                    }
                } else {
                    (
                        (x * 60 / width) as u8 + 20,
                        (y * 90 / height) as u8 + 60,
                        140,
                    )
                };
                rgba.extend_from_slice(&[r, g, b, 255]);
            }
        }
        return Ok(Shot {
            width,
            height,
            rgba,
        });
    }
    real_capture()
}

#[cfg(all(feature = "screen", any(target_os = "macos", target_os = "windows")))]
fn real_capture() -> Result<Shot> {
    let monitor = xcap::Monitor::all()
        .context("looking for screens")?
        .into_iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .context("no screen found")?;
    let img = monitor.capture_image().map_err(|e| {
        anyhow::anyhow!(
            "couldn't take a picture of the screen ({e}){}",
            if cfg!(target_os = "macos") {
                ". Allow SwarmShare in System Settings › Privacy & Security › Screen & System Audio Recording, then try again"
            } else {
                ""
            }
        )
    })?;
    let (width, height) = (img.width() as usize, img.height() as usize);
    let rgba = img.into_raw();
    ensure!(
        width > 0 && height > 0 && rgba.len() == width * height * 4,
        "the screen picture is empty"
    );
    Ok(Shot {
        width,
        height,
        rgba,
    })
}

#[cfg(not(all(feature = "screen", any(target_os = "macos", target_os = "windows"))))]
fn real_capture() -> Result<Shot> {
    anyhow::bail!("snapshots aren't available on this system yet")
}

/// Saves the part of `shot` inside `crop` (x, y, width, height in pixels) as a PNG in `dir`.
pub fn save_crop(shot: &Shot, crop: (usize, usize, usize, usize), dir: &Path) -> Result<PathBuf> {
    let (x, y, w, h) = crop;
    ensure!(w > 0 && h > 0, "nothing selected");
    ensure!(
        x + w <= shot.width && y + h <= shot.height,
        "the selection is outside the picture"
    );
    let mut out = Vec::with_capacity(w * h * 4);
    for row in y..y + h {
        let start = (row * shot.width + x) * 4;
        out.extend_from_slice(&shot.rgba[start..start + w * 4]);
    }
    let img = image::RgbaImage::from_raw(w as u32, h as u32, out).context("cropping")?;
    std::fs::create_dir_all(dir)?;
    let name = chrono::Local::now()
        .format("Snapshot %Y-%m-%d at %H.%M.%S.png")
        .to_string();
    let path = dir.join(name);
    img.save_with_format(&path, image::ImageFormat::Png)
        .context("saving the snapshot")?;
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_crop_is_saved_as_a_picture() {
        let shot = Shot {
            width: 4,
            height: 3,
            rgba: (0..48).collect(),
        };
        let dir = tempfile::tempdir().unwrap();
        let path = save_crop(&shot, (1, 1, 2, 2), dir.path()).unwrap();
        let img = image::open(&path).unwrap().to_rgba8();
        assert_eq!((img.width(), img.height()), (2, 2));
        // Row 1, column 1 of the original.
        assert_eq!(img.get_pixel(0, 0).0, [20, 21, 22, 23]);
        assert_eq!(img.get_pixel(1, 1).0, [40, 41, 42, 43]);
        assert!(save_crop(&shot, (3, 0, 2, 1), dir.path()).is_err());
        assert!(save_crop(&shot, (0, 0, 0, 1), dir.path()).is_err());
    }
}
