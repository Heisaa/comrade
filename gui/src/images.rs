//! Images in messages. The core downloads them into its cache; here they're
//! decoded and scaled down to the size they're shown at, off the UI
//! thread, and kept decoded only while there's room: the ones seen longest
//! ago are let go first, and decoded again if they come back on screen.
//!
//! And pictures you attach to a message: checked here, before they're sent.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use comrade_core::api::{Command, CommandSender, Picture};
use comrade_core::sync::MAX_PICTURE;
use gpui::{Context, RenderImage};
use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::imageops::FilterType;
use image::{AnimationDecoder, DynamicImage, Frame, ImageDecoder, ImageFormat, RgbaImage};

/// The largest an image is shown, in logical pixels.
pub const MAX_SIZE: (f32, f32) = (480.0, 360.0);
/// Decoded pixels kept for all images together, in bytes.
const BUDGET: usize = 64 << 20;
/// The most one animation may take decoded; a bigger one shows its first
/// frame only.
const MAX_ANIMATION: usize = 12 << 20;

/// What to draw for an image.
pub enum Look {
    /// Not here yet. `natural` is its own size, if it's been decoded before.
    Loading {
        natural: Option<(u32, u32)>,
    },
    Ready {
        image: Arc<RenderImage>,
        natural: (u32, u32),
    },
    Failed(String),
}

#[derive(Default)]
pub struct Images {
    sender: Option<CommandSender>,
    entries: HashMap<String, Entry>,
    /// Bytes of decoded pixels in `entries`.
    decoded: usize,
}

struct Entry {
    state: State,
    /// The image's own size, once it has been decoded.
    natural: Option<(u32, u32)>,
}

enum State {
    /// The core is downloading it.
    Fetching,
    OnDisk(PathBuf),
    Decoding(PathBuf),
    Ready {
        path: PathBuf,
        image: Arc<RenderImage>,
        bytes: usize,
        used: Instant,
    },
    Failed(String),
}

impl Images {
    /// Where to ask the core for images; until this is set, none load.
    pub fn connect(&mut self, sender: CommandSender) {
        self.sender = Some(sender);
    }

    /// The image at `url`, to fit within `fit` device pixels: asked for,
    /// or decoded, if it isn't ready yet.
    pub fn get(&mut self, url: &str, fit: (u32, u32), cx: &mut Context<Self>) -> Look {
        let Some(entry) = self.entries.get_mut(url) else {
            if let Some(sender) = &self.sender {
                sender.send(Command::FetchImage {
                    url: url.to_owned(),
                });
                self.entries.insert(
                    url.to_owned(),
                    Entry {
                        state: State::Fetching,
                        natural: None,
                    },
                );
            }
            return Look::Loading { natural: None };
        };
        let natural = entry.natural;
        match &mut entry.state {
            State::Fetching | State::Decoding(_) => Look::Loading { natural },
            State::OnDisk(path) => {
                let path = path.clone();
                entry.state = State::Decoding(path.clone());
                self.decode(url.to_owned(), path, fit, cx);
                Look::Loading { natural }
            }
            State::Ready { image, used, .. } => {
                *used = Instant::now();
                Look::Ready {
                    image: image.clone(),
                    natural: natural.unwrap_or_default(),
                }
            }
            State::Failed(why) => Look::Failed(why.clone()),
        }
    }

    /// The core's answer to [`Command::FetchImage`].
    pub fn fetched(
        &mut self,
        url: String,
        result: Result<PathBuf, String>,
        cx: &mut Context<Self>,
    ) {
        let Some(entry) = self.entries.get_mut(&url) else {
            return;
        };
        if !matches!(entry.state, State::Fetching) {
            return;
        }
        entry.state = match result {
            Ok(path) => State::OnDisk(path),
            Err(why) => State::Failed(why),
        };
        cx.notify();
    }

    /// Ask again for the images that failed, when they're next shown.
    pub fn retry(&mut self) {
        self.entries
            .retain(|_, entry| !matches!(entry.state, State::Failed(_)));
    }

    fn decode(&mut self, url: String, path: PathBuf, fit: (u32, u32), cx: &mut Context<Self>) {
        let decoding = cx
            .background_executor()
            .spawn(async move { decode(&path, fit) });
        cx.spawn(async move |this, cx| {
            let result = decoding.await;
            let _ = this.update(cx, |images, cx| images.decoded(url, result, cx));
        })
        .detach();
    }

    fn decoded(&mut self, url: String, result: Result<Decoded, String>, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get_mut(&url) else {
            return;
        };
        let State::Decoding(path) = &entry.state else {
            return;
        };
        match result {
            Ok(decoded) => {
                let bytes = decoded.bytes();
                entry.natural = Some(decoded.natural);
                entry.state = State::Ready {
                    path: path.clone(),
                    image: Arc::new(RenderImage::new(decoded.frames)),
                    bytes,
                    used: Instant::now(),
                };
                self.decoded += bytes;
                self.make_room(&url, cx);
            }
            Err(why) => entry.state = State::Failed(why),
        }
        cx.notify();
    }

    /// Let go of the images seen longest ago until the decoded ones fit in
    /// [`BUDGET`], but never `keep`.
    fn make_room(&mut self, keep: &str, cx: &mut Context<Self>) {
        while self.decoded > BUDGET {
            let oldest = self
                .entries
                .iter()
                .filter(|(url, _)| url.as_str() != keep)
                .filter_map(|(url, entry)| match &entry.state {
                    State::Ready { used, .. } => Some((*used, url.clone())),
                    _ => None,
                })
                .min();
            let Some((_, url)) = oldest else {
                break;
            };
            let entry = self.entries.get_mut(&url).expect("just found");
            let State::Ready {
                path, image, bytes, ..
            } = std::mem::replace(&mut entry.state, State::Fetching)
            else {
                unreachable!("only ready images are let go");
            };
            entry.state = State::OnDisk(path);
            self.decoded -= bytes;
            // Frees its place in the GPU's texture atlas too.
            cx.drop_image(image, None);
        }
    }
}

/// The size to show an image of `natural` size at, in logical pixels: as
/// it is, or scaled down to fit [`MAX_SIZE`].
pub fn shown_size(natural: (u32, u32)) -> (f32, f32) {
    let (width, height) = (natural.0.max(1) as f32, natural.1.max(1) as f32);
    let scale = (MAX_SIZE.0 / width).min(MAX_SIZE.1 / height).min(1.0);
    (width * scale, height * scale)
}

/// `natural` scaled down to fit in `fit`, keeping its shape; never up.
fn fit_within(natural: (u32, u32), fit: (u32, u32)) -> (u32, u32) {
    let (width, height) = (natural.0.max(1), natural.1.max(1));
    let scale = (fit.0.max(1) as f64 / width as f64)
        .min(fit.1.max(1) as f64 / height as f64)
        .min(1.0);
    (
        ((width as f64 * scale).round() as u32).max(1),
        ((height as f64 * scale).round() as u32).max(1),
    )
}

struct Decoded {
    /// BGRA, as GPUI draws them.
    frames: Vec<Frame>,
    natural: (u32, u32),
}

impl Decoded {
    fn bytes(&self) -> usize {
        self.frames.iter().map(|f| f.buffer().len()).sum()
    }
}

/// The image file at `path`, scaled down to fit in `fit` pixels. GIFs and
/// WebPs keep their animation if it isn't too big.
fn decode(path: &Path, fit: (u32, u32)) -> Result<Decoded, String> {
    let failed = |e: &dyn std::fmt::Display| format!("couldn't read the image: {e}");
    let bytes = std::fs::read(path).map_err(|e| failed(&e))?;
    let format = image::guess_format(&bytes).map_err(|e| failed(&e))?;
    let animated = match format {
        ImageFormat::Gif => {
            let decoder = GifDecoder::new(Cursor::new(&bytes)).map_err(|e| failed(&e))?;
            let natural = decoder.dimensions();
            Some((natural, animation(decoder, natural, fit)))
        }
        ImageFormat::WebP => {
            let decoder = WebPDecoder::new(Cursor::new(&bytes)).map_err(|e| failed(&e))?;
            let natural = decoder.dimensions();
            decoder
                .has_animation()
                .then(|| (natural, animation(decoder, natural, fit)))
        }
        _ => None,
    };
    if let Some((natural, Some(frames))) = animated {
        return Ok(Decoded { frames, natural });
    }
    // A still image, or the first frame of an animation that's too big.
    let mut decoder = image::ImageReader::with_format(Cursor::new(&bytes), format)
        .into_decoder()
        .map_err(|e| failed(&e))?;
    let orientation = decoder.orientation().map_err(|e| failed(&e))?;
    let mut image = DynamicImage::from_decoder(decoder).map_err(|e| failed(&e))?;
    image.apply_orientation(orientation);
    let natural = (image.width(), image.height());
    let (width, height) = fit_within(natural, fit);
    let image = if (width, height) == natural {
        image.into_rgba8()
    } else {
        image
            .resize_exact(width, height, FilterType::CatmullRom)
            .into_rgba8()
    };
    Ok(Decoded {
        frames: vec![Frame::new(bgra(image))],
        natural,
    })
}

/// Every frame, scaled to fit; `None` if they'd take more than
/// [`MAX_ANIMATION`] or can't be read.
fn animation<'a>(
    decoder: impl AnimationDecoder<'a>,
    natural: (u32, u32),
    fit: (u32, u32),
) -> Option<Vec<Frame>> {
    let (width, height) = fit_within(natural, fit);
    let most = (MAX_ANIMATION / (width as usize * height as usize * 4)).max(1);
    let mut frames = Vec::new();
    for frame in decoder.into_frames() {
        let frame = frame.ok()?;
        if frames.len() == most {
            return None;
        }
        let delay = frame.delay();
        let buffer = frame.into_buffer();
        let buffer = if buffer.dimensions() == (width, height) {
            buffer
        } else {
            image::imageops::resize(&buffer, width, height, FilterType::Triangle)
        };
        frames.push(Frame::from_parts(bgra(buffer), 0, 0, delay));
    }
    (frames.len() > 1).then_some(frames)
}

/// A picture to send with the next message, and its thumbnail.
#[derive(Clone)]
pub struct Attached {
    pub picture: Picture,
    pub thumbnail: Arc<gpui::Image>,
}

/// `bytes` as a picture to send: a PNG, JPEG or GIF no bigger than Teams
/// takes, or why not. `name` says which in the error: "photo.webp", "The
/// pasted image".
pub fn attach(bytes: Vec<u8>, name: &str) -> Result<Attached, String> {
    if bytes.len() > MAX_PICTURE {
        return Err(too_big(name, bytes.len() as u64));
    }
    let (format, thumbnail) = match image::guess_format(&bytes) {
        Ok(ImageFormat::Png) => (ImageFormat::Png, gpui::ImageFormat::Png),
        Ok(ImageFormat::Jpeg) => (ImageFormat::Jpeg, gpui::ImageFormat::Jpeg),
        Ok(ImageFormat::Gif) => (ImageFormat::Gif, gpui::ImageFormat::Gif),
        Ok(other) => {
            let kind = other
                .extensions_str()
                .first()
                .map_or_else(|| format!("{other:?}"), |e| e.to_ascii_uppercase());
            return Err(format!(
                "{name} is a {kind} image; Teams takes PNG, JPEG and GIF pictures."
            ));
        }
        Err(_) => {
            return Err(format!(
                "{name} isn't a picture; Teams takes PNG, JPEG and GIF pictures."
            ));
        }
    };
    let size = image::ImageReader::with_format(Cursor::new(&bytes), format)
        .into_dimensions()
        .map_err(|e| format!("{name} couldn't be read: {e}"))?;
    Ok(Attached {
        thumbnail: Arc::new(gpui::Image::from_bytes(thumbnail, bytes.clone())),
        picture: Picture {
            bytes,
            size: Some(size),
        },
    })
}

/// The picture in the file at `path`, as [`attach`] takes it.
pub fn attach_file(path: &Path) -> Result<Attached, String> {
    let name = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let couldnt = |e: std::io::Error| format!("Couldn't read {name}: {e}");
    let len = std::fs::metadata(path).map_err(couldnt)?.len();
    if len > MAX_PICTURE as u64 {
        return Err(too_big(&name, len));
    }
    attach(std::fs::read(path).map_err(couldnt)?, &name)
}

fn too_big(name: &str, len: u64) -> String {
    format!(
        "{name} is {:.1} MB; Teams takes pictures up to {} MB.",
        len as f64 / (1024.0 * 1024.0),
        MAX_PICTURE >> 20
    )
}

fn bgra(mut image: RgbaImage) -> RgbaImage {
    for pixel in image.as_chunks_mut::<4>().0 {
        pixel.swap(0, 2);
    }
    image
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_fit_without_growing() {
        assert_eq!(shown_size((250, 192)), (250.0, 192.0));
        assert_eq!(shown_size((1920, 1080)), (480.0, 270.0));
        assert_eq!(shown_size((400, 1600)), (90.0, 360.0));
        assert_eq!(fit_within((1920, 1080), (960, 720)), (960, 540));
        assert_eq!(fit_within((100, 50), (960, 720)), (100, 50));
        assert_eq!(fit_within((0, 0), (10, 10)), (1, 1));
    }

    #[test]
    fn decodes_scaled_down_in_bgra() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("red.png");
        let mut red = RgbaImage::new(800, 400);
        for pixel in red.pixels_mut() {
            *pixel = image::Rgba([255, 0, 0, 255]);
        }
        red.save(&path).unwrap();
        let decoded = decode(&path, (200, 200)).unwrap();
        assert_eq!(decoded.natural, (800, 400));
        assert_eq!(decoded.frames.len(), 1);
        let frame = decoded.frames[0].buffer();
        assert_eq!(frame.dimensions(), (200, 100));
        assert_eq!(frame.get_pixel(10, 10).0, [0, 0, 255, 255]);
        assert_eq!(decoded.bytes(), 200 * 100 * 4);
    }

    #[test]
    fn keeps_animations_that_fit() {
        use image::codecs::gif::GifEncoder;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("blink.gif");
        let frames = (0..4u8).map(|i| {
            let mut frame = RgbaImage::new(64, 64);
            for pixel in frame.pixels_mut() {
                *pixel = image::Rgba([i * 60, 0, 0, 255]);
            }
            Frame::from_parts(frame, 0, 0, image::Delay::from_numer_denom_ms(100, 1))
        });
        let mut file = std::fs::File::create(&path).unwrap();
        GifEncoder::new(&mut file).encode_frames(frames).unwrap();
        drop(file);
        let decoded = decode(&path, (32, 32)).unwrap();
        assert_eq!(decoded.natural, (64, 64));
        assert_eq!(decoded.frames.len(), 4);
        assert_eq!(decoded.frames[0].buffer().dimensions(), (32, 32));
    }

    #[test]
    fn says_why_it_cant_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not.png");
        std::fs::write(&path, b"not an image").unwrap();
        let why = decode(&path, (10, 10)).err().unwrap();
        assert!(why.starts_with("couldn't read"), "{why}");
        assert!(decode(&dir.path().join("gone.png"), (10, 10)).is_err());
    }

    fn encoded(format: ImageFormat, size: (u32, u32)) -> Vec<u8> {
        let mut bytes = Vec::new();
        image::DynamicImage::ImageRgb8(image::RgbImage::new(size.0, size.1))
            .write_to(&mut Cursor::new(&mut bytes), format)
            .unwrap();
        bytes
    }

    #[test]
    fn attaches_pictures_teams_takes() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg, ImageFormat::Gif] {
            let bytes = encoded(format, (30, 20));
            let attached = attach(bytes.clone(), "shot").unwrap();
            assert_eq!(attached.picture.size, Some((30, 20)), "{format:?}");
            assert_eq!(attached.picture.bytes, bytes);
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shot.png");
        std::fs::write(&path, encoded(ImageFormat::Png, (4, 3))).unwrap();
        assert_eq!(attach_file(&path).unwrap().picture.size, Some((4, 3)));
    }

    #[test]
    fn says_why_a_picture_cant_go() {
        let error = |bytes, name| attach(bytes, name).err().unwrap();
        assert_eq!(
            error(encoded(ImageFormat::Bmp, (2, 2)), "old.bmp"),
            "old.bmp is a BMP image; Teams takes PNG, JPEG and GIF pictures."
        );
        assert_eq!(
            error(b"%PDF-1.7".to_vec(), "The pasted image"),
            "The pasted image isn't a picture; Teams takes PNG, JPEG and GIF pictures."
        );
        let mut huge = encoded(ImageFormat::Png, (2, 2));
        huge.resize(MAX_PICTURE + 300_000, 0);
        assert_eq!(
            error(huge, "big.png"),
            "big.png is 4.3 MB; Teams takes pictures up to 4 MB."
        );
        // A file too big isn't read at all.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("big.png");
        std::fs::File::create(&path)
            .unwrap()
            .set_len(MAX_PICTURE as u64 + 1)
            .unwrap();
        assert!(
            attach_file(&path)
                .err()
                .unwrap()
                .starts_with("big.png is 4.0 MB")
        );
        let gone = attach_file(&dir.path().join("gone.png")).err().unwrap();
        assert!(gone.starts_with("Couldn't read gone.png"), "{gone}");
        // Cut short: the header says PNG, but there's no size.
        let cut = encoded(ImageFormat::Png, (2, 2))[..10].to_vec();
        assert!(error(cut, "cut.png").starts_with("cut.png couldn't be read"));
    }
}
