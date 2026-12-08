//! The configured `background-image`: decoded off the UI thread at the
//! pane area's size in device pixels, held once for the window, and painted
//! by each terminal as its share.

use std::fs::{self, File};
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use gis_config::{Config, Rgb};
use gpui_kit::{
    AnyWindowHandle, App, BorrowAppContext, Bounds, Corners, DevicePixels, Global, Pixels,
    RenderImage, Size, Window,
};
use image::metadata::Orientation;
use image::{DynamicImage, Frame, ImageDecoder, ImageReader, Limits, imageops};

/// The most pixels a picture's header may name. *First value*: it covers
/// 6K wallpapers and 48 MP phone photos.
pub(crate) const MAX_PIXELS: u64 = 50_000_000;

/// The most a PNG decoder may allocate at once, its output included: 4
/// bytes for each of `MAX_PIXELS`. The JPEG decoder takes no such limit;
/// `MAX_PIXELS` bounds its output.
const MAX_ALLOC: u64 = MAX_PIXELS * 4;

/// The largest file read: the JPEG decoder reads the whole file into
/// memory before its header.
const MAX_FILE: u64 = MAX_ALLOC;

/// The most decodes a test may start, five times the 4 of criterion 5. A
/// decode that asks the next one never lets `run_until_parked` return, so
/// past this the test fails at once rather than hanging.
#[cfg(test)]
const TEST_DECODES: usize = 20;

/// The picture `path` names, cropped at its centre to the shape of `size`,
/// scaled to `size` and laid over `under` at `opacity`, as one opaque BGRA
/// frame. The error starts with the path and says why.
pub(crate) fn decode_cover(
    path: &Path,
    size: Size<DevicePixels>,
    opacity: f32,
    under: Rgb,
) -> Result<RenderImage, String> {
    decode(path, size, opacity, under).map_err(|why| format!("{}: {why}", path.display()))
}

fn decode(
    path: &Path,
    size: Size<DevicePixels>,
    opacity: f32,
    under: Rgb,
) -> Result<RenderImage, String> {
    let (width, height) = match (u32::try_from(size.width.0), u32::try_from(size.height.0)) {
        (Ok(width), Ok(height)) if width > 0 && height > 0 => (width, height),
        _ => {
            let (width, height) = (size.width.0, size.height.0);
            return Err(format!("cannot be shown at {width} by {height}"));
        }
    };
    // Opening a FIFO waits for a writer, so only a regular file is opened.
    // A symlink is followed: one to a file is read, one to a FIFO is not.
    if !fs::metadata(path).map_err(text)?.is_file() {
        return Err("is not a file".into());
    }
    let file = File::open(path).map_err(text)?;
    // Checked again on what was opened, in case the path changed meanwhile.
    let opened = file.metadata().map_err(text)?;
    if !opened.is_file() {
        return Err("is not a file".into());
    }
    if opened.len() > MAX_FILE {
        return Err(format!("is {} bytes, over {MAX_FILE}", opened.len()));
    }
    let mut reader = ImageReader::new(BufReader::new(file))
        .with_guessed_format()
        .map_err(text)?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(MAX_ALLOC);
    reader.limits(limits.clone());
    let mut decoder = reader.into_decoder().map_err(text)?;
    let (across, down) = decoder.dimensions();
    if u64::from(across) * u64::from(down) > MAX_PIXELS {
        return Err(format!("is {across} by {down}, over {MAX_PIXELS} pixels"));
    }
    if across == 0 || down == 0 {
        return Err("holds no pixels".into());
    }
    limits.reserve(decoder.total_bytes()).map_err(text)?;
    decoder.set_limits(limits).map_err(text)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    // The first frame of an animated file.
    let picture = DynamicImage::from_decoder(decoder).map_err(text)?;
    // Cropped and scaled in the file's own axes, then turned upright, so the
    // full-size picture is never turned.
    let (width, height) = if swaps_axes(orientation) {
        (height, width)
    } else {
        (width, height)
    };
    let (x, y, crop_width, crop_height) = centre(across, down, width, height);
    let mut small = match &picture {
        DynamicImage::ImageRgb8(picture) => DynamicImage::ImageRgb8(imageops::thumbnail(
            &*imageops::crop_imm(picture, x, y, crop_width, crop_height),
            width,
            height,
        )),
        DynamicImage::ImageRgba8(picture) => DynamicImage::ImageRgba8(imageops::thumbnail(
            &*imageops::crop_imm(picture, x, y, crop_width, crop_height),
            width,
            height,
        )),
        picture => DynamicImage::ImageRgba8(imageops::thumbnail(
            &*imageops::crop_imm(picture, x, y, crop_width, crop_height),
            width,
            height,
        )),
    };
    drop(picture);
    small.apply_orientation(orientation);
    let mut pixels = small.into_rgba8();
    let under = [under.2, under.1, under.0].map(f32::from);
    for pixel in pixels.pixels_mut() {
        let [r, g, b, a] = pixel.0;
        let shown = opacity * f32::from(a) / 255.;
        let mix = |colour: u8, under: f32| {
            (f32::from(colour) * shown + under * (1. - shown)).round() as u8
        };
        pixel.0 = [mix(b, under[0]), mix(g, under[1]), mix(r, under[2]), 255];
    }
    Ok(RenderImage::new(vec![Frame::new(pixels)]))
}

fn text(error: impl ToString) -> String {
    error.to_string()
}

fn swaps_axes(orientation: Orientation) -> bool {
    matches!(
        orientation,
        Orientation::Rotate90
            | Orientation::Rotate270
            | Orientation::Rotate90FlipH
            | Orientation::Rotate270FlipH
    )
}

/// The largest region of a `across` by `down` picture, centred, with the
/// shape of `width` by `height`: its left, top, width and height. All four
/// sizes are over 0.
fn centre(across: u32, down: u32, width: u32, height: u32) -> (u32, u32, u32, u32) {
    let (across, down, width, height) = (
        u64::from(across),
        u64::from(down),
        u64::from(width),
        u64::from(height),
    );
    let (crop_width, crop_height) = if across * height > down * width {
        ((down * width / height).max(1), down)
    } else {
        (across, (across * height / width).max(1))
    };
    let fit = |length: u64| u32::try_from(length).unwrap_or(u32::MAX);
    (
        fit((across - crop_width) / 2),
        fit((down - crop_height) / 2),
        fit(crop_width),
        fit(crop_height),
    )
}

/// The window's background picture, a GPUI global set by `RootView::new`
/// only when `background-image` names a picture shown at an opacity over 0.
/// It holds at most one picture, decoded at the pane area's last size; one
/// decode runs at a time, and a size asked meanwhile waits as one.
pub(crate) struct BackgroundImage {
    path: Arc<Path>,
    opacity: f32,
    under: Rgb,
    picture: Option<Arc<RenderImage>>,
    /// The pane area's bounds in this frame, the picture laid over them.
    area: Bounds<Pixels>,
    decode: Decode,
    decodes: usize,
    /// Each terminal's share painted this frame and the bounds the picture
    /// was laid over.
    #[cfg(test)]
    shares: Vec<(Bounds<Pixels>, Bounds<Pixels>)>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Decode {
    Idle,
    /// Decoding at `size`; `then` is the last other size asked meanwhile.
    Running {
        size: Size<DevicePixels>,
        then: Option<Size<DevicePixels>>,
    },
    /// The file could not be shown; it is not read again in this run.
    Failed,
}

impl Global for BackgroundImage {}

impl BackgroundImage {
    /// The picture `config` names, if it is shown at all: at opacity 0 it
    /// would paint the theme's `background` alone, so none is held.
    fn from_config(config: &Config) -> Option<BackgroundImage> {
        let path = config.background_image.as_deref()?;
        (config.background_image_opacity > 0.).then(|| BackgroundImage {
            path: path.into(),
            opacity: config.background_image_opacity,
            under: config.theme.background,
            picture: None,
            area: Bounds::default(),
            decode: Decode::Idle,
            decodes: 0,
            #[cfg(test)]
            shares: Vec::new(),
        })
    }

    /// Sets the global from `config`, or removes it when no picture is shown.
    pub(crate) fn install(config: &Config, cx: &mut App) {
        match BackgroundImage::from_config(config) {
            Some(background) => cx.set_global(background),
            None if cx.has_global::<BackgroundImage>() => {
                cx.remove_global::<BackgroundImage>();
            }
            None => {}
        }
    }

    /// Takes the pane area's `bounds` in prepaint, before any terminal
    /// paints, and asks a decode when the size in device pixels changed.
    pub(crate) fn lay_out(bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) {
        let size = bounds.size.to_device_pixels(window.scale_factor());
        let handle = window.window_handle();
        cx.update_global(|background: &mut BackgroundImage, cx| {
            background.area = bounds;
            #[cfg(test)]
            background.shares.clear();
            if size.width.0 <= 0 || size.height.0 <= 0 {
                return;
            }
            match &mut background.decode {
                Decode::Failed => {}
                Decode::Running {
                    size: running,
                    then,
                } => {
                    *then = (size != *running).then_some(size);
                }
                // Without the size check every decode that ends asks the
                // next one, forever.
                Decode::Idle => {
                    if background.picture.as_ref().map(|picture| picture.size(0)) != Some(size) {
                        background.start(size, handle, cx);
                    }
                }
            }
        });
    }

    fn start(&mut self, size: Size<DevicePixels>, window: AnyWindowHandle, cx: &mut App) {
        self.decode = Decode::Running { size, then: None };
        self.decodes += 1;
        #[cfg(test)]
        assert!(
            self.decodes <= TEST_DECODES,
            "{} decodes started, the last at {size:?}: each decode that ends asks the next",
            self.decodes
        );
        let (path, opacity, under) = (Arc::clone(&self.path), self.opacity, self.under);
        let decoding = cx
            .background_executor()
            .spawn(async move { decode_cover(&path, size, opacity, under) });
        cx.spawn(async move |cx| {
            let decoded = decoding.await;
            // A closed window takes no picture.
            let _ = window.update(cx, |_, window, cx| {
                BackgroundImage::decoded(decoded, window, cx);
            });
        })
        .detach();
    }

    /// Holds the picture a decode made, freeing the one before from the
    /// atlas, or on a failure reports it once and holds none for the run;
    /// then decodes at the size asked meanwhile, if any.
    fn decoded(decoded: Result<RenderImage, String>, window: &mut Window, cx: &mut App) {
        let handle = window.window_handle();
        cx.update_global(|background: &mut BackgroundImage, cx| {
            let old = match decoded {
                Ok(picture) => background.picture.replace(Arc::new(picture)),
                Err(why) => {
                    eprintln!("ghostinshell: background-image {why}");
                    background.decode = Decode::Failed;
                    background.picture.take()
                }
            };
            if let Some(old) = old {
                let _ = window.drop_image(old);
            }
            match background.decode {
                Decode::Running {
                    then: Some(next), ..
                } => background.start(next, handle, cx),
                Decode::Running { then: None, .. } => background.decode = Decode::Idle,
                Decode::Idle | Decode::Failed => {}
            }
        });
        window.refresh();
    }

    /// Paints the part of the picture inside `bounds`, a terminal's, with
    /// the picture laid over the whole pane area, so terminals side by side
    /// show one picture. False with no picture: the terminal then fills its
    /// bounds with the theme's `background` itself.
    pub(crate) fn paint_share(bounds: Bounds<Pixels>, window: &mut Window, cx: &mut App) -> bool {
        let Some((picture, area)) = cx.try_global::<BackgroundImage>().and_then(|background| {
            Some((Arc::clone(background.picture.as_ref()?), background.area))
        }) else {
            return false;
        };
        let painted = window
            .paint_image(bounds, area, Corners::default(), picture, 0, false)
            .is_ok();
        #[cfg(test)]
        if painted {
            cx.global_mut::<BackgroundImage>()
                .shares
                .push((bounds.intersect(&area), area));
        }
        painted
    }
}

#[cfg(test)]
impl BackgroundImage {
    pub(crate) fn picture(&self) -> Option<&Arc<RenderImage>> {
        self.picture.as_ref()
    }

    pub(crate) fn decodes(&self) -> usize {
        self.decodes
    }

    pub(crate) fn shares(&self) -> &[(Bounds<Pixels>, Bounds<Pixels>)] {
        &self.shares
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::mpsc;
    use std::thread;

    use gis_config::{Config, Rgb};
    use gpui_kit::{DevicePixels, RenderImage, Size, size};
    use image::{ImageBuffer, Rgb as Pixel, RgbImage};

    use super::{BackgroundImage, decode_cover};
    use crate::fake_daemon::DEADLINE;

    /// A new empty folder under the temporary folder, removed on drop.
    pub(crate) struct Folder(pub(crate) PathBuf);

    impl Folder {
        pub(crate) fn new(name: &str) -> Folder {
            let dir = std::env::temp_dir().join(format!("gis-ui-{name}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).unwrap();
            Folder(dir)
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const RED: Pixel<u8> = Pixel([255, 0, 0]);
    const GREEN: Pixel<u8> = Pixel([0, 255, 0]);
    const BLUE: Pixel<u8> = Pixel([0, 0, 255]);

    /// A 6 by 2 PNG, its thirds red, green and blue, written at `path`.
    pub(crate) fn thirds(path: &Path) {
        RgbImage::from_fn(6, 2, |x, _| [RED, GREEN, BLUE][x as usize / 2])
            .save(path)
            .unwrap();
    }

    fn device(width: i32, height: i32) -> Size<DevicePixels> {
        size(DevicePixels(width), DevicePixels(height))
    }

    /// Each pixel as BGRA bytes, row by row.
    fn bgra(picture: &RenderImage) -> Vec<[u8; 4]> {
        picture
            .as_bytes(0)
            .unwrap()
            .chunks(4)
            .map(|pixel| pixel.try_into().unwrap())
            .collect()
    }

    fn crc32(bytes: &[u8]) -> u32 {
        let mut crc = !0u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc = if crc & 1 == 1 {
                    (crc >> 1) ^ 0xEDB8_8320
                } else {
                    crc >> 1
                };
            }
        }
        !crc
    }

    fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
        let mut typed = kind.to_vec();
        typed.extend_from_slice(data);
        let mut chunk = u32::try_from(data.len()).unwrap().to_be_bytes().to_vec();
        chunk.extend_from_slice(&typed);
        chunk.extend_from_slice(&crc32(&typed).to_be_bytes());
        chunk
    }

    /// A PNG whose header says `width` by `height` at `depth` bits per
    /// channel, RGBA, and that holds no pixels.
    fn header_only(path: &Path, width: u32, height: u32, depth: u8) {
        let mut header = width.to_be_bytes().to_vec();
        header.extend_from_slice(&height.to_be_bytes());
        header.extend_from_slice(&[depth, 6, 0, 0, 0]);
        let mut png = b"\x89PNG\r\n\x1a\n".to_vec();
        png.extend(chunk(b"IHDR", &header));
        png.extend(chunk(b"IDAT", &[]));
        png.extend(chunk(b"IEND", &[]));
        fs::write(path, png).unwrap();
    }

    #[test]
    fn criterion_1_the_centre_is_cropped_and_scaled_to_the_size_asked() {
        let folder = Folder::new("bg-c1");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let picture = decode_cover(&path, device(2, 2), 1.0, Rgb::hex(0x141414)).unwrap();
        assert_eq!(picture.size(0), device(2, 2));
        assert_eq!(bgra(&picture), [[0, 255, 0, 255]; 4]);
    }

    #[test]
    fn criterion_2_opacity_lays_the_picture_over_the_background() {
        let folder = Folder::new("bg-c2");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        let picture = decode_cover(&path, device(2, 2), 0.5, Rgb::hex(0x141414)).unwrap();
        let halfway = [10., 137.5, 10.];
        for pixel in bgra(&picture) {
            for (channel, expected) in pixel[..3].iter().zip(halfway) {
                assert!(
                    (f32::from(*channel) - expected).abs() <= 1.,
                    "{pixel:?} is not halfway"
                );
            }
            assert_eq!(pixel[3], 255);
        }
    }

    #[test]
    fn criterion_3_each_unreadable_path_is_an_error_naming_it() {
        let folder = Folder::new("bg-c3");
        let text = folder.0.join("notes.txt");
        fs::write(&text, "not a picture\n").unwrap();
        let huge = folder.0.join("huge.png");
        header_only(&huge, 8000, 7000, 8);
        for path in [&folder.0.join("missing.png"), &folder.0, &text, &huge] {
            let error = decode_cover(path, device(2, 2), 1.0, Rgb::hex(0x141414))
                .err()
                .unwrap_or_else(|| panic!("{} decoded", path.display()));
            assert!(
                error.starts_with(&path.display().to_string()),
                "{error} names {}",
                path.display()
            );
        }
        let error = decode_cover(&huge, device(2, 2), 1.0, Rgb::hex(0x141414))
            .err()
            .unwrap();
        assert!(error.contains("8000 by 7000"), "{error}");
    }

    #[test]
    fn a_header_under_the_pixel_limit_cannot_make_the_decoder_allocate_past_it() {
        let folder = Folder::new("bg-alloc");
        let deep = folder.0.join("deep.png");
        // 49 million pixels at 8 bytes each: 392 MB, over the 200 MB the
        // decoder may hold, refused before any buffer is made.
        header_only(&deep, 7000, 7000, 16);
        let error = decode_cover(&deep, device(2, 2), 1.0, Rgb::hex(0x141414))
            .err()
            .unwrap();
        assert!(error.contains("Memory limit exceeded"), "{error}");
    }

    #[test]
    fn a_file_over_the_size_limit_is_refused_before_it_is_read() {
        let folder = Folder::new("bg-big");
        let big = folder.0.join("big.jpg");
        let file = fs::File::create(&big).unwrap();
        file.set_len(super::MAX_FILE + 1).unwrap();
        let error = decode_cover(&big, device(2, 2), 1.0, Rgb::hex(0))
            .err()
            .unwrap();
        assert!(error.contains("bytes, over"), "{error}");
    }

    #[test]
    fn a_fifo_is_refused_without_blocking_and_a_symlink_is_followed() {
        let folder = Folder::new("bg-fifo");
        let fifo = folder.0.join("fifo.png");
        assert!(
            Command::new("mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let picture = folder.0.join("thirds.png");
        thirds(&picture);
        let to_picture = folder.0.join("to-picture.png");
        let to_fifo = folder.0.join("to-fifo.png");
        std::os::unix::fs::symlink(&picture, &to_picture).unwrap();
        std::os::unix::fs::symlink(&fifo, &to_fifo).unwrap();
        let (tx, rx) = mpsc::channel();
        let (one, two) = (fifo.clone(), to_fifo.clone());
        thread::spawn(move || {
            let decode = |path: &Path| decode_cover(path, device(2, 2), 1.0, Rgb::hex(0)).err();
            tx.send((decode(&one), decode(&two))).unwrap();
        });
        let (fifo_error, link_error) = rx.recv_timeout(DEADLINE).expect("decoding a FIFO blocked");
        for error in [fifo_error, link_error] {
            assert!(error.unwrap().ends_with("is not a file"));
        }
        let shown = decode_cover(&to_picture, device(2, 2), 1.0, Rgb::hex(0)).unwrap();
        assert_eq!(bgra(&shown), [[0, 255, 0, 255]; 4]);
    }

    #[test]
    fn exif_orientation_turns_the_picture_upright() {
        let folder = Folder::new("bg-exif");
        let path = folder.0.join("turned.png");
        // Stored 4 by 6 with orientation 6: shown turned a quarter clockwise.
        // Its two middle columns are red, green and blue by thirds from the
        // top, its outer ones black. Cropped across the file's own width,
        // they are the 2 by 6 centre, shown with blue on the left.
        let stored: RgbImage = ImageBuffer::from_fn(4, 6, |x, y| match x {
            1 | 2 => [RED, GREEN, BLUE][y as usize / 2],
            _ => Pixel([0, 0, 0]),
        });
        let mut png = Vec::new();
        stored
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let exif = [
            b"MM\0*\0\0\0\x08\0\x01".as_slice(),
            b"\x01\x12\0\x03\0\0\0\x01\0\x06\0\0",
            b"\0\0\0\0",
        ]
        .concat();
        let after_header = 8 + 25;
        png.splice(after_header..after_header, chunk(b"eXIf", &exif));
        fs::write(&path, png).unwrap();
        let picture = decode_cover(&path, device(6, 2), 1.0, Rgb::hex(0)).unwrap();
        assert_eq!(picture.size(0), device(6, 2));
        let row: Vec<_> = bgra(&picture)[..6]
            .iter()
            .map(|pixel| pixel[..3].to_vec())
            .collect();
        let (blue, green, red) = (vec![255, 0, 0], vec![0, 255, 0], vec![0, 0, 255]);
        assert_eq!(
            row,
            [blue.clone(), blue, green.clone(), green, red.clone(), red]
        );
    }

    #[test]
    fn a_size_with_no_pixels_is_an_error_and_divides_nothing() {
        let folder = Folder::new("bg-zero");
        let path = folder.0.join("thirds.png");
        thirds(&path);
        for size in [device(0, 2), device(2, 0), device(-1, 2)] {
            let error = decode_cover(&path, size, 1.0, Rgb::hex(0)).err().unwrap();
            assert!(error.contains("cannot be shown"), "{error}");
        }
    }

    #[test]
    fn no_picture_is_held_without_a_path_or_at_opacity_0() {
        let mut config = Config::default();
        assert!(BackgroundImage::from_config(&config).is_none());
        config.background_image = Some(PathBuf::from("/w.png"));
        assert!(BackgroundImage::from_config(&config).is_some());
        config.background_image_opacity = 0.;
        assert!(BackgroundImage::from_config(&config).is_none());
    }
}
