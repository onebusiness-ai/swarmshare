//! Capturing the screen, and turning pictures into H.264 and back.

// Linux only watches for now, so the sharing half is unused there.
#![cfg_attr(
    not(any(target_os = "macos", target_os = "windows")),
    allow(dead_code, unused_imports)
)]

use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use openh264::{
    OpenH264API,
    decoder::Decoder as H264Decoder,
    encoder::{
        Complexity, Encoder as H264Encoder, EncoderConfig, FrameRate, QpRange, RateControlMode,
        UsageType,
    },
    formats::{RgbaSliceU8, YUVBuffer, YUVSource},
};
use swarmshare_proto::screen::{MAX_FRAME_BYTES, MAX_SIDE};
use tokio::sync::mpsc;

/// Larger screens are scaled down to this, which keeps encoding fast enough.
const MAX_WIDTH: usize = 1600;
const MAX_HEIGHT: usize = 1200;
const FPS: u32 = 30;

/// One picture, as RGBA.
#[derive(Debug)]
pub struct Picture {
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

pub struct Encoded {
    pub key: bool,
    pub data: Vec<u8>,
}

/// Where the shared screen is on the desktop, in the units the mouse uses.
#[derive(Debug, Clone, Copy)]
pub struct Area {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Steers a running capture.
#[derive(Debug, Default)]
pub struct Switches {
    pub stop: AtomicBool,
    /// Don't encode anything for now.
    pub hold: AtomicBool,
    /// The next frame must be a key frame.
    pub key: AtomicBool,
}

/// Whether this build can share this computer's screen.
pub fn can_share() -> bool {
    #[cfg(target_os = "macos")]
    return mac::can_record();
    #[cfg(not(target_os = "macos"))]
    return cfg!(target_os = "windows") || cfg!(feature = "dev-screenshot");
}

/// Screen recording needs macOS 12.3, but SwarmShare must still open on older ones: the
/// recording framework is linked weakly (see build.rs) and functions are looked up by name.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, c_char, c_void};

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
        fn objc_getClass(name: *const c_char) -> *mut c_void;
    }

    /// RTLD_DEFAULT: anything this program has loaded.
    const ANYWHERE: *mut c_void = -2isize as *mut c_void;

    fn answer(name: &CStr) -> bool {
        // SAFETY: the two functions looked up here take nothing and return a bool.
        unsafe {
            let f = dlsym(ANYWHERE, name.as_ptr());
            !f.is_null() && std::mem::transmute::<*mut c_void, extern "C" fn() -> bool>(f)()
        }
    }

    pub fn can_record() -> bool {
        // SAFETY: looks a class up by name; null if it doesn't exist.
        !unsafe { objc_getClass(c"SCStream".as_ptr()) }.is_null()
    }

    pub fn ask() -> bool {
        answer(c"CGPreflightScreenCaptureAccess") || answer(c"CGRequestScreenCaptureAccess")
    }
}

// ---------- encoding ----------

struct Encoder {
    h264: H264Encoder,
    yuv: YUVBuffer,
    size: (usize, usize),
}

impl Encoder {
    fn new(size: (usize, usize)) -> Result<Self> {
        let threads = std::thread::available_parallelism().map_or(2, |n| n.get() / 2);
        let config = EncoderConfig::new()
            .usage_type(UsageType::CameraVideoRealTime)
            .complexity(Complexity::Low)
            .max_frame_rate(FrameRate::from_hz(FPS as f32))
            // Constant quality; the sharer sends fewer frames when the network is slow.
            .rate_control_mode(RateControlMode::Off)
            .qp(QpRange::new(20, 32))
            .skip_frames(false)
            .num_threads(threads.clamp(1, 4) as u16);
        Ok(Self {
            h264: H264Encoder::with_api_config(OpenH264API::from_source(), config)?,
            yuv: YUVBuffer::new(size.0, size.1),
            size,
        })
    }

    fn encode(&mut self, picture: &Picture, key: bool) -> Result<Vec<u8>> {
        self.yuv
            .read_rgba8(RgbaSliceU8::new(&picture.rgba, self.size));
        if key {
            self.h264.force_intra_frame();
        }
        Ok(self.h264.encode(&self.yuv)?.to_vec())
    }
}

pub struct Decoder(H264Decoder);

impl Decoder {
    pub fn new() -> Result<Self> {
        Ok(Self(H264Decoder::new()?))
    }

    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Picture>> {
        let Some(yuv) = self.0.decode(data)? else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        ensure!(
            (1..=MAX_SIDE).contains(&width) && (1..=MAX_SIDE).contains(&height),
            "the picture has an unreasonable size ({width}x{height})"
        );
        let mut rgba = vec![0; width * height * 4];
        yuv.write_rgba8(&mut rgba);
        Ok(Some(Picture {
            width,
            height,
            rgba,
        }))
    }
}

/// The size to send: even (H.264 needs that), within the limits, same shape.
fn target_size(width: usize, height: usize) -> (usize, usize) {
    let scale = (MAX_WIDTH as f64 / width as f64)
        .min(MAX_HEIGHT as f64 / height as f64)
        .min(1.0);
    let even = |v: usize| (((v as f64 * scale).round() as usize) & !1).max(16);
    (even(width), even(height))
}

/// Scales by averaging the source pixels each new pixel covers, which keeps text readable.
fn scale(src: &[u8], from: (usize, usize), to: (usize, usize)) -> Vec<u8> {
    if from == to {
        return src.to_vec();
    }
    let spans = |from: usize, to: usize| -> Vec<(usize, usize)> {
        (0..to)
            .map(|i| {
                let start = (i * from / to).min(from - 1);
                (start, ((i + 1) * from).div_ceil(to).clamp(start + 1, from))
            })
            .collect()
    };
    let (cols, rows) = (spans(from.0, to.0), spans(from.1, to.1));
    let mut out = Vec::with_capacity(to.0 * to.1 * 4);
    for &(y0, y1) in &rows {
        for &(x0, x1) in &cols {
            let mut sum = [0u32; 3];
            for y in y0..y1 {
                for px in src[(y * from.0 + x0) * 4..(y * from.0 + x1) * 4]
                    .as_chunks::<4>()
                    .0
                {
                    sum[0] += u32::from(px[0]);
                    sum[1] += u32::from(px[1]);
                    sum[2] += u32::from(px[2]);
                }
            }
            let n = ((y1 - y0) * (x1 - x0)) as u32;
            out.extend([
                (sum[0] / n) as u8,
                (sum[1] / n) as u8,
                (sum[2] / n) as u8,
                255,
            ]);
        }
    }
    out
}

// ---------- capturing ----------

/// Where pictures come from; `None` if the screen hasn't changed.
trait Source {
    fn next(&mut self, wait: Duration) -> Result<Option<Picture>>;
}

/// Starts capturing. Encoded frames arrive on `frames` until `switches.stop` is set or the
/// receiver goes away; an error is the last thing sent.
pub fn start(frames: mpsc::Sender<Result<Encoded>>, switches: Arc<Switches>) {
    std::thread::spawn(move || {
        if let Err(e) = open_source().and_then(|s| run(s, &frames, &switches)) {
            let _ = frames.blocking_send(Err(e));
        }
    });
}

/// Like [`start`], with test pictures. `made` counts the encoded frames.
#[cfg(test)]
pub fn start_pattern(
    frames: mpsc::Sender<Result<Encoded>>,
    switches: Arc<Switches>,
    made: Arc<std::sync::atomic::AtomicUsize>,
) {
    std::thread::spawn(move || {
        let (tx, mut rx) = mpsc::channel(1);
        std::thread::spawn(move || {
            run(Box::<pattern::Pattern>::default(), &tx, &switches).unwrap();
        });
        while let Some(f) = rx.blocking_recv() {
            made.fetch_add(1, Ordering::Relaxed);
            if frames.blocking_send(f).is_err() {
                return;
            }
        }
    });
}

fn run(
    mut source: Box<dyn Source>,
    frames: &mpsc::Sender<Result<Encoded>>,
    switches: &Switches,
) -> Result<()> {
    let mut encoder: Option<Encoder> = None;
    let mut latest: Option<Picture> = None;
    let mut changed = false;
    while !switches.stop.load(Ordering::Relaxed) && !frames.is_closed() {
        if let Some(p) = source.next(Duration::from_millis(30))? {
            latest = Some(p);
            changed = true;
        }
        let Some(picture) = &latest else { continue };
        if switches.hold.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(3));
            continue;
        }
        let mut key = switches.key.swap(false, Ordering::Relaxed);
        if !changed && !key {
            continue;
        }
        changed = false;
        let size = (picture.width, picture.height);
        if encoder.as_ref().is_none_or(|e| e.size != size) {
            encoder = Some(Encoder::new(size).context("starting the video encoder")?);
            key = true;
        }
        let data = encoder.as_mut().expect("just set").encode(picture, key)?;
        if data.is_empty() || data.len() > MAX_FRAME_BYTES as usize {
            switches.key.store(key, Ordering::Relaxed);
            continue;
        }
        if frames.blocking_send(Ok(Encoded { key, data })).is_err() {
            break;
        }
    }
    Ok(())
}

fn open_source() -> Result<Box<dyn Source>> {
    #[cfg(feature = "dev-screenshot")]
    if std::env::var_os("SWARMSHARE_DEV_TEST_SCREEN").is_some() {
        return Ok(Box::new(pattern::Pattern::default()));
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    return Ok(Box::new(real::Screen::open()?));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    anyhow::bail!("sharing a Linux screen isn't possible yet")
}

/// Whether macOS lets SwarmShare record the screen; asks the user if it doesn't.
pub fn allowed() -> bool {
    #[cfg(feature = "dev-screenshot")]
    if std::env::var_os("SWARMSHARE_DEV_TEST_SCREEN").is_some() {
        return true;
    }
    #[cfg(target_os = "macos")]
    return mac::can_record() && mac::ask();
    #[cfg(not(target_os = "macos"))]
    true
}

/// The shared screen's place on the desktop.
#[cfg(any(target_os = "macos", target_os = "windows"))]
pub fn area() -> Result<Area> {
    let m = real::primary()?;
    Ok(Area {
        x: m.x()?,
        y: m.y()?,
        width: m.width()?,
        height: m.height()?,
    })
}

#[cfg(any(target_os = "macos", target_os = "windows"))]
mod real {
    use std::time::Duration;

    use anyhow::{Context, Result, bail};
    use xcap::{Frame, FrameReceiver, Monitor, OutputSize, VideoRecorder, VideoRecorderOptions};

    use super::{FPS, Picture, Source, scale, target_size};

    pub fn primary() -> Result<Monitor> {
        Monitor::all()
            .context("looking for screens")?
            .into_iter()
            .find(|m| m.is_primary().unwrap_or(false))
            .context("no screen found")
    }

    pub struct Screen {
        recorder: VideoRecorder,
        frames: FrameReceiver,
    }

    impl Screen {
        pub fn open() -> Result<Self> {
            let options = VideoRecorderOptions::default()
                .fps(FPS)
                .output_size(OutputSize::Logical);
            let (recorder, frames) = primary()?
                .video_recorder_with_options(options)
                .context("recording the screen")?;
            recorder.start().context("recording the screen")?;
            Ok(Self { recorder, frames })
        }
    }

    impl Drop for Screen {
        fn drop(&mut self) {
            let _ = self.recorder.stop();
        }
    }

    impl Source for Screen {
        fn next(&mut self, wait: Duration) -> Result<Option<Picture>> {
            use std::sync::mpsc::RecvTimeoutError;
            let mut frame: Frame = match self.frames.recv_timeout(wait) {
                Ok(f) => f,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => bail!("the screen recording stopped"),
            };
            // Only the newest picture matters.
            while let Ok(f) = self.frames.try_recv() {
                frame = f;
            }
            let from = (frame.width as usize, frame.height as usize);
            if from.0 == 0 || from.1 == 0 || frame.raw.len() != from.0 * from.1 * 4 {
                return Ok(None);
            }
            let (width, height) = target_size(from.0, from.1);
            Ok(Some(Picture {
                width,
                height,
                rgba: scale(&frame.raw, from, (width, height)),
            }))
        }
    }
}

/// A moving test picture, so sessions can be tested without recording a real screen.
#[cfg(any(test, feature = "dev-screenshot"))]
mod pattern {
    use std::time::Duration;

    use anyhow::Result;

    use super::{Picture, Source};

    #[derive(Default)]
    pub struct Pattern(usize);

    impl Pattern {
        pub fn picture(step: usize) -> Picture {
            let (width, height) = (1280, 800);
            let mut rgba = vec![255; width * height * 4];
            for y in 0..height {
                for x in 0..width {
                    let i = (y * width + x) * 4;
                    let bar = (x + width - (step * 8) % width) % width < 80;
                    rgba[i] = if bar { 34 } else { (x * 255 / width) as u8 };
                    rgba[i + 1] = if bar { 211 } else { (y * 255 / height) as u8 };
                    rgba[i + 2] = if bar { 238 } else { 90 };
                }
            }
            Picture {
                width,
                height,
                rgba,
            }
        }
    }

    impl Source for Pattern {
        fn next(&mut self, wait: Duration) -> Result<Option<Picture>> {
            std::thread::sleep(wait);
            self.0 += 1;
            Ok(Some(Self::picture(self.0)))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_are_even_and_bounded() {
        assert_eq!(target_size(1280, 800), (1280, 800));
        assert_eq!(target_size(3584, 2240), (1600, 1000));
        assert_eq!(target_size(1080, 1920), (674, 1200));
        assert_eq!(target_size(1367, 769), (1366, 768));
        let (w, h) = target_size(7680, 100);
        assert!(w <= MAX_WIDTH && h >= 16 && w % 2 == 0 && h % 2 == 0);
    }

    #[test]
    fn scaling_averages_pixels() {
        let src: Vec<u8> = [0u8, 100, 200, 100]
            .iter()
            .flat_map(|v| [*v, *v, *v, 255])
            .collect();
        assert_eq!(scale(&src, (2, 2), (1, 1)), [100, 100, 100, 255]);
        assert_eq!(scale(&src, (2, 2), (2, 2)), src);
        for to in [(674, 1200), (16, 16), (30, 7)] {
            let out = scale(&vec![9; 100 * 90 * 4], (100, 90), to);
            assert_eq!(out.len(), to.0 * to.1 * 4);
        }
    }

    #[test]
    fn pictures_survive_encoding() {
        let mut enc = Encoder::new((1280, 800)).unwrap();
        let mut dec = Decoder::new().unwrap();
        let mut shown = 0;
        for step in 0..8 {
            let sent = pattern::Pattern::picture(step);
            let data = enc.encode(&sent, step == 0).unwrap();
            assert!(!data.is_empty());
            let Some(got) = dec.decode(&data).unwrap() else {
                continue;
            };
            shown += 1;
            assert_eq!((got.width, got.height), (1280, 800));
            let off: u64 = sent
                .rgba
                .iter()
                .zip(&got.rgba)
                .map(|(a, b)| u64::from(a.abs_diff(*b)))
                .sum();
            let average = off as f64 / sent.rgba.len() as f64;
            assert!(average < 6.0, "frame {step} is off by {average}");
        }
        assert_eq!(shown, 8);
    }

    #[test]
    fn garbage_is_not_a_picture() {
        let mut dec = Decoder::new().unwrap();
        for data in [
            &b"hello"[..],
            &[0, 0, 0, 1, 0x67, 255, 255, 255, 255],
            &[0; 64],
        ] {
            assert!(!matches!(dec.decode(data), Ok(Some(_))));
        }
    }

    /// Records the real screen for a few seconds; nothing is kept.
    /// `cargo test --release -p swarmshare real_screen -- --ignored --nocapture`
    #[test]
    #[ignore = "records the screen"]
    fn real_screen_speed() {
        let (tx, mut rx) = mpsc::channel(1);
        let switches = Arc::new(Switches::default());
        start(tx, switches.clone());
        let mut dec = Decoder::new().unwrap();
        let (mut frames, mut bytes, mut size) = (0, 0, (0, 0));
        let begin = std::time::Instant::now();
        while begin.elapsed() < Duration::from_secs(5) {
            let Ok(Ok(f)) = rx.try_recv() else {
                std::thread::sleep(Duration::from_millis(2));
                continue;
            };
            frames += 1;
            bytes += f.data.len();
            if let Ok(Some(p)) = dec.decode(&f.data) {
                size = (p.width, p.height);
            }
        }
        switches.stop.store(true, Ordering::Relaxed);
        println!("{frames} frames, {} KB, {size:?}", bytes / 1024);
        assert!(frames > 0);
    }
}
