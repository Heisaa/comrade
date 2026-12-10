//! Images in messages, drawn with whatever the terminal supports: kitty's
//! or iTerm2's image protocols, sixels, or coloured half blocks.
//!
//! An image takes rows of its own in the messages, as many as the size
//! Teams showed it at needs (or its own size, once it's here when Teams
//! didn't say), at most [`MAX_ROWS`] and as wide as the messages. Only
//! images on screen are downloaded, by the core into the image cache, and
//! each is decoded and encoded for the terminal off the UI thread, for the
//! cells it's drawn in.

use std::collections::HashMap;
use std::path::PathBuf;

use comrade_core::api::{Api, Command};
use comrade_core::html::InlineImage;
use image::imageops::FilterType;
use ratatui::layout::Size;
use ratatui_image::picker::Picker;
use ratatui_image::sliced::SlicedProtocol;
use ratatui_image::{FontSize, Resize};
use tokio::sync::mpsc;

/// The tallest an image is drawn, in rows.
pub const MAX_ROWS: u16 = 20;
/// The most images kept encoded for the terminal (a large one in kitty's
/// protocol is a few megabytes); the longest unseen go first.
const KEEP: usize = 16;

/// The cells an image is drawn in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Want {
    /// This many, from the size Teams gave it.
    Exact(Size),
    /// Its own size, at most this many columns: Teams didn't say.
    Fit { max_cols: u16 },
}

impl Want {
    /// The columns it's drawn in: "[image]" until its size is known.
    pub fn cols(self) -> u16 {
        match self {
            Want::Exact(size) => size.width,
            Want::Fit { .. } => 7,
        }
    }
}

pub struct Images {
    picker: Picker,
    states: HashMap<String, State>,
    /// Images' own sizes in pixels, once they've been decoded.
    natural: HashMap<String, (u32, u32)>,
    /// Images on screen that haven't been asked for yet.
    wanted: Vec<String>,
    done_tx: mpsc::UnboundedSender<Encoded>,
    /// Counts draws, to let the longest unseen go.
    frame: u64,
    /// Bumped when an image's own size becomes known and changes how many
    /// rows it takes, so the messages are laid out again.
    pub layout: u64,
}

enum State {
    /// Asked the core for the file.
    Fetching {
        want: Want,
    },
    /// Being decoded and encoded.
    Encoding {
        want: Want,
    },
    Ready(Ready),
    Failed,
}

struct Ready {
    path: PathBuf,
    want: Want,
    protocol: SlicedProtocol,
    /// The frame it was last drawn in.
    seen: u64,
}

/// An image decoded and encoded for the terminal, or why it couldn't be.
pub struct Encoded {
    url: String,
    path: PathBuf,
    want: Want,
    result: Result<(SlicedProtocol, (u32, u32)), String>,
}

impl Images {
    /// With the terminal's protocol and font size; results come back on
    /// the receiver, for [`Images::encoded`].
    pub fn new(picker: Picker) -> (Self, mpsc::UnboundedReceiver<Encoded>) {
        let (done_tx, done_rx) = mpsc::unbounded_channel();
        let images = Self {
            picker,
            states: HashMap::new(),
            natural: HashMap::new(),
            wanted: Vec::new(),
            done_tx,
            frame: 0,
            layout: 0,
        };
        (images, done_rx)
    }

    /// The image couldn't be downloaded or decoded: it shows as "[image]".
    pub fn failed(&self, url: &str) -> bool {
        matches!(self.states.get(url), Some(State::Failed))
    }

    /// The cells an image takes in messages `max_cols` wide.
    pub fn want(&self, image: &InlineImage, max_cols: u16) -> Want {
        match image.size.or_else(|| self.natural.get(&image.url).copied()) {
            Some(size) => Want::Exact(fit(size, self.picker.font_size(), max_cols)),
            None => Want::Fit { max_cols },
        }
    }

    /// The image to draw in these cells, if it's ready; otherwise it's
    /// asked for (or encoded again for them).
    pub fn get(&mut self, url: &str, want: Want) -> Option<&SlicedProtocol> {
        match self.states.get_mut(url) {
            None => {
                self.states.insert(url.to_owned(), State::Fetching { want });
                self.wanted.push(url.to_owned());
                return None;
            }
            Some(State::Fetching { want: w } | State::Encoding { want: w, .. }) => {
                *w = want;
                return None;
            }
            Some(State::Failed) => return None,
            Some(State::Ready(ready)) if ready.want != want => {
                // Another size now (the window changed): encode it again.
                let path = ready.path.clone();
                self.encode(url.to_owned(), path, want);
                return None;
            }
            Some(State::Ready(_)) => {}
        }
        let Some(State::Ready(ready)) = self.states.get_mut(url) else {
            return None;
        };
        ready.seen = self.frame;
        Some(&ready.protocol)
    }

    /// Ask for the images that came on screen, and let the longest unseen
    /// go when there are too many.
    pub fn after_draw(&mut self, api: &Api) {
        self.frame += 1;
        for url in self.wanted.drain(..) {
            api.send(Command::FetchImage { url });
        }
        let mut ready: Vec<(u64, String)> = self
            .states
            .iter()
            .filter_map(|(url, state)| match state {
                State::Ready(r) => Some((r.seen, url.clone())),
                _ => None,
            })
            .collect();
        if ready.len() > KEEP {
            ready.sort();
            for (_, url) in &ready[..ready.len() - KEEP] {
                self.states.remove(url);
            }
        }
    }

    /// The core downloaded an image (or couldn't).
    pub fn fetched(&mut self, url: String, result: Result<PathBuf, String>) {
        let Some(State::Fetching { want }) = self.states.get(&url) else {
            return;
        };
        let want = *want;
        match result {
            Ok(path) => self.encode(url, path, want),
            Err(e) => {
                tracing::debug!("image {url}: {e}");
                self.states.insert(url, State::Failed);
                // One line, not the rows it would have taken.
                self.layout += 1;
            }
        }
    }

    /// An image is decoded and encoded (or couldn't be).
    pub fn encoded(&mut self, done: Encoded) {
        let Some(State::Encoding { want, .. }) = self.states.get(&done.url) else {
            return;
        };
        let want = *want;
        match done.result {
            Ok((protocol, natural)) => {
                if matches!(done.want, Want::Fit { .. })
                    && self.natural.insert(done.url.clone(), natural).is_none()
                {
                    // Now its rows are known.
                    self.layout += 1;
                }
                if want == done.want {
                    self.states.insert(
                        done.url,
                        State::Ready(Ready {
                            path: done.path,
                            want,
                            protocol,
                            seen: self.frame,
                        }),
                    );
                } else {
                    // Wanted at another size meanwhile.
                    self.encode(done.url, done.path, want);
                }
            }
            Err(e) => {
                tracing::debug!("image {}: {e}", done.url);
                self.states.insert(done.url, State::Failed);
                self.layout += 1;
            }
        }
    }

    /// An image file made ready for these cells at once, for tests.
    #[cfg(test)]
    pub fn ready_now(&mut self, url: &str, path: PathBuf, want: Want) {
        let (protocol, natural) = encode(&self.picker, &path, want).unwrap();
        if matches!(want, Want::Fit { .. }) {
            self.natural.insert(url.to_owned(), natural);
        }
        let seen = self.frame;
        self.states.insert(
            url.to_owned(),
            State::Ready(Ready {
                path,
                want,
                protocol,
                seen,
            }),
        );
    }

    /// Images asked for since the last draw, for tests.
    #[cfg(test)]
    pub fn wanted(&self) -> &[String] {
        &self.wanted
    }

    fn encode(&mut self, url: String, path: PathBuf, want: Want) {
        self.states.insert(url.clone(), State::Encoding { want });
        let (picker, done) = (self.picker.clone(), self.done_tx.clone());
        tokio::task::spawn_blocking(move || {
            let result = encode(&picker, &path, want);
            let _ = done.send(Encoded {
                url,
                path,
                want,
                result,
            });
        });
    }
}

/// Decode an image file and encode it for the terminal, for its cells.
fn encode(
    picker: &Picker,
    path: &std::path::Path,
    want: Want,
) -> Result<(SlicedProtocol, (u32, u32)), String> {
    let image = image::ImageReader::open(path)
        .and_then(|reader| reader.with_guessed_format())
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(|e| e.to_string())?;
    let natural = (image.width(), image.height());
    let size = match want {
        Want::Exact(size) => size,
        Want::Fit { max_cols } => fit(natural, picker.font_size(), max_cols),
    };
    let protocol = SlicedProtocol::new_with_resize(
        picker,
        image,
        size,
        Resize::Fit(Some(FilterType::Triangle)),
    )
    .map_err(|e| e.to_string())?;
    Ok((protocol, natural))
}

/// The cells for an image this many pixels big: as many as it covers, made
/// smaller to fit `max_cols` and [`MAX_ROWS`], never larger.
pub fn fit((width, height): (u32, u32), font: FontSize, max_cols: u16) -> Size {
    let (cell_w, cell_h) = (f64::from(font.width.max(1)), f64::from(font.height.max(1)));
    let (width, height) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let scale = (f64::from(max_cols.max(1)) * cell_w / width)
        .min(f64::from(MAX_ROWS) * cell_h / height)
        .min(1.0);
    let cells = |pixels: f64, cell: f64| (pixels * scale / cell).round().max(1.0) as u16;
    Size::new(
        cells(width, cell_w).min(max_cols.max(1)),
        cells(height, cell_h).min(MAX_ROWS),
    )
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A PNG this big in `dir`: red on the left, blue on the right.
    pub fn png(dir: &std::path::Path, width: u32, height: u32) -> PathBuf {
        let path = dir.join(format!("{width}x{height}.png"));
        image::RgbImage::from_fn(width, height, |x, _| {
            if x < width / 2 {
                image::Rgb([255, 0, 0])
            } else {
                image::Rgb([0, 0, 255])
            }
        })
        .save(&path)
        .unwrap();
        path
    }

    #[tokio::test]
    async fn unsized_images_get_their_rows_once_decoded() {
        let dir = tempfile::tempdir().unwrap();
        let (mut images, mut done) = Images::new(Picker::halfblocks());
        let url = "https://example.com/a.png";
        let inline = InlineImage {
            url: url.into(),
            size: None,
        };
        let want = images.want(&inline, 40);
        assert_eq!(want, Want::Fit { max_cols: 40 });
        assert!(images.get(url, want).is_none());
        assert_eq!(images.wanted(), [url]);

        images.fetched(url.into(), Ok(png(dir.path(), 100, 60)));
        images.encoded(done.recv().await.unwrap());
        assert_eq!(images.layout, 1);
        // Half blocks count 10×20 px cells: 100×60 px is 10×3.
        let want = images.want(&inline, 40);
        assert_eq!(want, Want::Exact(Size::new(10, 3)));
        // Laid out again at that size: encoded once more for it.
        assert!(images.get(url, want).is_none());
        images.encoded(done.recv().await.unwrap());
        let image = images.get(url, want).expect("ready");
        assert_eq!(image.size(), Size::new(10, 3));
        assert_eq!(images.layout, 1);
    }

    #[test]
    fn failed_images_stay_failed() {
        let (mut images, _done) = Images::new(Picker::halfblocks());
        let url = "https://example.com/gone.png";
        let want = Want::Exact(Size::new(4, 2));
        assert!(images.get(url, want).is_none());
        images.fetched(url.into(), Err("404".into()));
        assert!(images.failed(url));
        assert_eq!(images.layout, 1, "laid out again, in one line");
        images.wanted.clear();
        assert!(images.get(url, want).is_none());
        assert!(images.wanted().is_empty(), "not asked for again");
    }

    #[test]
    fn fits_the_messages_and_never_grows() {
        let font = FontSize::new(10, 20);
        // As Teams showed it: 480×300 px is 48×15 cells.
        assert_eq!(fit((480, 300), font, 100), Size::new(48, 15));
        // Narrower messages: scaled down, keeping its shape.
        assert_eq!(fit((480, 300), font, 24), Size::new(24, 8));
        // Tall: at most MAX_ROWS.
        assert_eq!(fit((200, 2000), font, 100), Size::new(4, MAX_ROWS));
        // Tiny: one cell at least.
        assert_eq!(fit((3, 3), font, 100), Size::new(1, 1));
    }
}
