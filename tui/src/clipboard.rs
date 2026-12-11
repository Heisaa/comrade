//! The clipboard: images read from it to send, with `wl-paste` on Wayland
//! or `xclip` on X, as PNG, JPEG or GIF (other images become PNG, and ones
//! too big for Teams JPEG); and text selected in the messages put on it,
//! with `wl-copy` or `xclip`, or by the terminal (OSC 52) where neither
//! can, as over SSH.

use std::io::Cursor;

use comrade_core::api::Picture;
use comrade_core::sync::MAX_PICTURE;
use image::{ImageFormat, ImageReader};

/// An image from the clipboard, or why there's none.
pub type Pasted = Result<Picture, String>;

/// The clipboard's image.
pub async fn image() -> Pasted {
    let tool = Tool::here()?;
    let types = tool.run(&tool.list_types()).await?;
    let types = String::from_utf8_lossy(&types);
    let Some(kind) = best_type(&types) else {
        return Err("The clipboard has no image.".into());
    };
    let bytes = tool.run(&tool.get(&kind)).await?;
    tokio::task::spawn_blocking(move || picture(bytes, &kind))
        .await
        .map_err(|e| e.to_string())?
}

/// What became of text to copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Copied {
    /// It's on the clipboard, and in the primary selection.
    Done,
    /// Nothing here could copy it (no Wayland or X, as over SSH; no
    /// wl-copy or xclip; or one that failed, as with a display left over in
    /// tmux): for the terminal to, with [`osc52`].
    ToTerminal(String),
}

/// Put `text` on the clipboard, and in the primary selection for a middle
/// click, with `wl-copy` on Wayland or `xclip` on X.
pub async fn copy(text: String) -> Copied {
    let Ok(tool) = Tool::here() else {
        return Copied::ToTerminal(text);
    };
    if let Err(e) = tool.put(&text, false).await {
        tracing::info!("copying through the terminal instead: {e}");
        return Copied::ToTerminal(text);
    }
    // The primary selection is a bonus; the clipboard has it already.
    let _ = tool.put(&text, true).await;
    Copied::Done
}

/// OSC 52: the terminal puts `text` on the clipboard. Most terminals do,
/// over SSH too; inside tmux it takes `set -g set-clipboard on`.
pub fn osc52(text: &str) -> String {
    use base64::Engine;
    let encoded = base64::engine::general_purpose::STANDARD.encode(text);
    format!("\x1b]52;c;{encoded}\x07")
}

/// The program that reads the clipboard here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tool {
    WlPaste,
    Xclip,
}

impl Tool {
    fn here() -> Result<Self, String> {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            Ok(Tool::WlPaste)
        } else if std::env::var_os("DISPLAY").is_some() {
            Ok(Tool::Xclip)
        } else {
            Err("There's no clipboard here: neither Wayland nor X is running.".into())
        }
    }

    fn program(self) -> &'static str {
        match self {
            Tool::WlPaste => "wl-paste",
            Tool::Xclip => "xclip",
        }
    }

    fn list_types(self) -> Vec<String> {
        let args: &[&str] = match self {
            Tool::WlPaste => &["--list-types"],
            Tool::Xclip => &["-selection", "clipboard", "-t", "TARGETS", "-o"],
        };
        args.iter().map(|a| a.to_string()).collect()
    }

    fn get(self, kind: &str) -> Vec<String> {
        let args: &[&str] = match self {
            Tool::WlPaste => &["--no-newline", "--type", kind],
            Tool::Xclip => &["-selection", "clipboard", "-t", kind, "-o"],
        };
        args.iter().map(|a| a.to_string()).collect()
    }

    /// Put `text` on the clipboard (or the primary selection) with
    /// wl-copy or xclip. Each stays behind in a process of its own to hold
    /// it, so there's nothing to wait for but the first one's exit.
    async fn put(self, text: &str, primary: bool) -> std::io::Result<()> {
        use std::process::Stdio;
        use tokio::io::AsyncWriteExt;
        let (program, args): (&str, &[&str]) = match (self, primary) {
            (Tool::WlPaste, false) => ("wl-copy", &[]),
            (Tool::WlPaste, true) => ("wl-copy", &["--primary"]),
            (Tool::Xclip, false) => ("xclip", &["-selection", "clipboard"]),
            (Tool::Xclip, true) => ("xclip", &["-selection", "primary"]),
        };
        let mut child = tokio::process::Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes()).await?;
        }
        let waited = tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
        let Ok(status) = waited else {
            return Err(std::io::Error::other(format!("{program} didn't answer")));
        };
        if status?.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!("{program} failed")))
        }
    }

    async fn run(self, args: &[String]) -> Result<Vec<u8>, String> {
        let program = self.program();
        let output = tokio::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .kill_on_drop(true)
            .output()
            .await
            .map_err(|e| match e.kind() {
                std::io::ErrorKind::NotFound => format!(
                    "Pasting an image needs {program} ({}).",
                    match self {
                        Tool::WlPaste => "the wl-clipboard package",
                        Tool::Xclip => "the xclip package",
                    }
                ),
                _ => format!("Couldn't run {program}: {e}"),
            })?;
        if output.status.success() {
            return Ok(output.stdout);
        }
        let said = String::from_utf8_lossy(&output.stderr);
        let said = said.trim();
        Err(if said.is_empty() || said.contains("Nothing is copied") {
            "The clipboard is empty.".into()
        } else {
            format!("Couldn't read the clipboard: {said}")
        })
    }
}

/// The clipboard type to take: PNG, JPEG or GIF as they are, else any
/// other image.
fn best_type(types: &str) -> Option<String> {
    let types: Vec<&str> = types.lines().map(str::trim).collect();
    ["image/png", "image/jpeg", "image/gif"]
        .into_iter()
        .find(|t| types.contains(t))
        .or_else(|| types.iter().copied().find(|t| t.starts_with("image/")))
        .map(str::to_owned)
}

/// `bytes` of `kind` as Teams takes them, with their size in pixels.
fn picture(bytes: Vec<u8>, kind: &str) -> Pasted {
    let unreadable = |e: image::ImageError| format!("The clipboard's image can't be read: {e}");
    let reader = || ImageReader::new(Cursor::new(&bytes[..])).with_guessed_format();
    let format = reader().ok().and_then(|r| r.format());
    let ready = matches!(
        format,
        Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Gif)
    );
    if ready && bytes.len() <= MAX_PICTURE {
        let size = reader()
            .map_err(|e| e.to_string())?
            .into_dimensions()
            .map_err(unreadable)?;
        return Ok(Picture {
            bytes,
            size: Some(size),
        });
    }
    if format.is_none() {
        return Err(format!("comrade can't send a {kind} image."));
    }
    let image = reader()
        .map_err(|e| e.to_string())?
        .decode()
        .map_err(unreadable)?;
    let size = (image.width(), image.height());
    let encode = |format| {
        let mut out = Cursor::new(Vec::new());
        match format {
            ImageFormat::Jpeg => image.to_rgb8().write_to(&mut out, format),
            _ => image.write_to(&mut out, format),
        }
        .map(|()| out.into_inner())
        .map_err(|e| format!("Couldn't convert the clipboard's image: {e}"))
    };
    // A screenshot as PNG, unless that's too big for Teams: then JPEG.
    let mut bytes = encode(ImageFormat::Png)?;
    if bytes.len() > MAX_PICTURE {
        bytes = encode(ImageFormat::Jpeg)?;
    }
    if bytes.len() > MAX_PICTURE {
        return Err(format!(
            "The image is {}; Teams takes at most 4 MB.",
            byte_size(bytes.len())
        ));
    }
    Ok(Picture {
        bytes,
        size: Some(size),
    })
}

/// "450 KB", "1.2 MB".
pub fn byte_size(bytes: usize) -> String {
    const MB: usize = 1024 * 1024;
    if bytes < MB {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{:.1} MB", bytes as f64 / MB as f64)
    }
}

/// "image 1920×1080, 450 KB".
pub fn describe(picture: &Picture) -> String {
    let size = byte_size(picture.bytes.len());
    match picture.size {
        Some((width, height)) => format!("image {width}×{height}, {size}"),
        None => format!("image, {size}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgba, RgbaImage};

    fn encoded(width: u32, height: u32, format: ImageFormat) -> Vec<u8> {
        let image = RgbaImage::from_pixel(width, height, Rgba([200, 30, 30, 255]));
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    #[test]
    fn takes_what_teams_takes() {
        assert_eq!(
            best_type("TARGETS\ntext/plain\nimage/bmp\nimage/png\n").as_deref(),
            Some("image/png")
        );
        assert_eq!(
            best_type("image/webp\nimage/bmp").as_deref(),
            Some("image/webp")
        );
        assert_eq!(best_type("text/plain\nUTF8_STRING"), None);
    }

    #[test]
    fn reads_the_size_and_converts_the_rest() {
        let png = encoded(3, 2, ImageFormat::Png);
        let pasted = picture(png.clone(), "image/png").unwrap();
        assert_eq!((pasted.bytes, pasted.size), (png, Some((3, 2))));

        let bmp = encoded(4, 5, ImageFormat::Bmp);
        let pasted = picture(bmp, "image/bmp").unwrap();
        assert!(pasted.bytes.starts_with(b"\x89PNG"), "made a PNG");
        assert_eq!(pasted.size, Some((4, 5)));

        let err = picture(b"not an image".to_vec(), "image/x-foo").unwrap_err();
        assert_eq!(err, "comrade can't send a image/x-foo image.");
    }

    #[test]
    fn the_terminal_copies_with_osc_52() {
        assert_eq!(osc52("hi\nthere"), "\x1b]52;c;aGkKdGhlcmU=\x07");
    }

    #[test]
    fn sizes() {
        assert_eq!(byte_size(1), "1 KB");
        assert_eq!(byte_size(450 * 1024), "450 KB");
        assert_eq!(byte_size(1024 * 1024 * 12 / 10), "1.2 MB");
        let picture = Picture {
            bytes: vec![0; 2048],
            size: Some((1920, 1080)),
        };
        assert_eq!(describe(&picture), "image 1920×1080, 2 KB");
    }
}
