//! Opening what messages point to. Web pages and shared files go to your
//! browser. Images in messages live on Graph and need your sign-in, so
//! they're downloaded first (into a private cache) and opened in your image
//! viewer.

use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, SystemTime};

use sha2::{Digest, Sha256};

use crate::graph::Graph;
use crate::{Error, Result};

/// Largest image comrade downloads.
const MAX_IMAGE: usize = 64 << 20;
/// Downloaded images are deleted after this long.
const KEEP_IMAGES: Duration = Duration::from_secs(30 * 24 * 3600);

/// A link comrade will open or hand to the terminal: `http`, `https` or
/// `mailto`, written as printable ASCII (non-ASCII percent-encoded).
pub fn web_url(url: &str) -> Option<String> {
    let parsed = url::Url::parse(url.trim()).ok()?;
    if !matches!(parsed.scheme(), "http" | "https" | "mailto") {
        return None;
    }
    let url = String::from(parsed);
    url.bytes()
        .all(|b| (0x21..0x7f).contains(&b))
        .then_some(url)
}

/// The site a web link goes to, without `www.`; `None` for other links.
pub fn site(url: &str) -> Option<String> {
    let url = url::Url::parse(url.trim()).ok()?;
    if !matches!(url.scheme(), "http" | "https") {
        return None;
    }
    let host = url.host_str()?;
    Some(host.strip_prefix("www.").unwrap_or(host).to_owned())
}

/// What opening a URL comes down to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Opening {
    Browser(String),
    File(PathBuf),
}

/// Download `url` if it's an image on Graph; otherwise check it's a link
/// for the browser.
pub(crate) async fn prepare(graph: &Graph, images: &Path, url: &str) -> Result<Opening> {
    if graph.urls.is_hosted_content(url) {
        return Ok(Opening::File(download(graph, images, url).await?));
    }
    web_url(url)
        .map(Opening::Browser)
        .ok_or_else(|| Error::Open("comrade only opens web and email links".into()))
}

/// Start the browser or the image viewer.
#[cfg_attr(test, allow(dead_code))]
pub(crate) async fn launch(opening: Opening) -> Result<()> {
    match opening {
        Opening::Browser(url) => tokio::task::spawn_blocking(move || webbrowser::open(&url))
            .await
            .map_err(|e| Error::Open(e.to_string()))?
            .map_err(|e| Error::Open(format!("couldn't start a browser: {e}"))),
        Opening::File(path) => open_file(&path).await,
    }
}

/// `xdg-open`, without letting it write over the screen. It's given a few
/// seconds to fail; some setups keep it running as long as the viewer.
#[cfg_attr(test, allow(dead_code))]
async fn open_file(path: &Path) -> Result<()> {
    let mut child = tokio::process::Command::new("xdg-open")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Open(format!(
                    "opening it needs xdg-open (xdg-utils); it's saved as {}",
                    path.display()
                ))
            } else {
                e.into()
            }
        })?;
    match tokio::time::timeout(Duration::from_secs(3), child.wait()).await {
        Ok(Ok(status)) if status.success() => Ok(()),
        Ok(Ok(_)) => Err(Error::Open(format!(
            "xdg-open couldn't open {}",
            path.display()
        ))),
        Ok(Err(e)) => Err(e.into()),
        Err(_) => {
            tokio::spawn(async move {
                let _ = child.wait().await;
            });
            Ok(())
        }
    }
}

/// An image from a message, for showing it in the message: one on Graph,
/// downloaded with your sign-in, or a GIF from Giphy (Teams' GIF picker),
/// downloaded without it. Kept in `dir` like the images you open.
pub(crate) async fn fetch_image(graph: &Graph, dir: &Path, url: &str) -> Result<PathBuf> {
    if graph.urls.is_hosted_content(url) {
        download(graph, dir, url).await
    } else if is_giphy(url) {
        download_public(graph, dir, url).await
    } else {
        Err(Error::Open(
            "comrade only shows images from Teams and Giphy in messages".into(),
        ))
    }
}

/// An `https` address on giphy.com or one of its subdomains.
fn is_giphy(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.scheme() == "https"
            && url
                .host_str()
                .is_some_and(|host| host == "giphy.com" || host.ends_with(".giphy.com"))
    })
}

/// The file name, without its extension, that the image at `url` is
/// downloaded to.
pub fn cache_name(url: &str) -> String {
    Sha256::digest(url.as_bytes())[..10]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The image at `url` on Graph, downloaded into `dir` unless it already is.
async fn download(graph: &Graph, dir: &Path, url: &str) -> Result<PathBuf> {
    cache(dir, url, graph.get_bytes(url, MAX_IMAGE)).await
}

/// The image at `url` elsewhere, without your sign-in.
async fn download_public(graph: &Graph, dir: &Path, url: &str) -> Result<PathBuf> {
    cache(dir, url, graph.get_public_bytes(url, MAX_IMAGE)).await
}

/// The image `get` downloads, saved in `dir`; or the copy already there.
async fn cache(
    dir: &Path,
    url: &str,
    get: impl std::future::Future<Output = Result<Vec<u8>>>,
) -> Result<PathBuf> {
    let name = cache_name(url);
    let dir = dir.to_path_buf();
    let found = {
        let (dir, name) = (dir.clone(), name.clone());
        tokio::task::spawn_blocking(move || cached(&dir, &name))
            .await
            .map_err(|e| Error::Open(e.to_string()))?
    };
    if let Some(path) = found {
        return Ok(path);
    }
    let bytes = get.await?;
    let Some(extension) = image_extension(&bytes) else {
        return Err(Error::Open(
            "that isn't a PNG, JPEG, GIF, WebP or BMP image".into(),
        ));
    };
    tokio::task::spawn_blocking(move || save(&dir, &name, extension, &bytes))
        .await
        .map_err(|e| Error::Open(e.to_string()))?
}

/// `dir/name.*`, if it's there.
fn cached(dir: &Path, name: &str) -> Option<PathBuf> {
    std::fs::read_dir(dir).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        // Not a `.partial` left by a download that was cut short.
        let extension = path.extension()?;
        (path.file_stem()? == name && extension != "partial").then_some(path)
    })
}

fn save(dir: &Path, name: &str, extension: &str, bytes: &[u8]) -> Result<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    crate::paths::create_private_dir(dir)?;
    prune(dir);
    let path = dir.join(format!("{name}.{extension}"));
    let partial = dir.join(format!("{name}.partial"));
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&partial, &path)?;
    Ok(path)
}

/// Delete images downloaded more than [`KEEP_IMAGES`] ago.
fn prune(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let now = SystemTime::now();
    for entry in entries.flatten() {
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| now.duration_since(at).ok())
            .is_some_and(|age| age > KEEP_IMAGES);
        if old {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The file extension for an image, from its first bytes. Only formats an
/// image viewer opens, so a file from Graph can't be anything else.
fn image_extension(bytes: &[u8]) -> Option<&'static str> {
    match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("png"),
        [0xff, 0xd8, 0xff, ..] => Some("jpg"),
        [b'G', b'I', b'F', b'8', ..] => Some("gif"),
        [
            b'R',
            b'I',
            b'F',
            b'F',
            _,
            _,
            _,
            _,
            b'W',
            b'E',
            b'B',
            b'P',
            ..,
        ] => Some("webp"),
        [b'B', b'M', ..] => Some("bmp"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_server::{Reply, TestServer};

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n rest of the image";

    #[test]
    fn web_urls() {
        assert_eq!(
            web_url(" https://example.com/å b?q=ä#x ").as_deref(),
            Some("https://example.com/%C3%A5%20b?q=%C3%A4#x")
        );
        assert_eq!(
            web_url("mailto:robin@example.com").as_deref(),
            Some("mailto:robin@example.com")
        );
        assert_eq!(
            web_url("https://bücher.example/").as_deref(),
            Some("https://xn--bcher-kva.example/")
        );
        for bad in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "ms-teams://x",
            "steam://run/1",
            "/relative",
            "",
        ] {
            assert_eq!(web_url(bad), None, "{bad}");
        }
        // Escape characters can't reach the terminal.
        assert_eq!(
            web_url("https://example.com/\x1b]8;;x\x07y").as_deref(),
            Some("https://example.com/%1B]8;;x%07y")
        );
    }

    #[test]
    fn image_extensions() {
        assert_eq!(image_extension(PNG), Some("png"));
        assert_eq!(image_extension(b"\xff\xd8\xff\xe0...."), Some("jpg"));
        assert_eq!(image_extension(b"GIF89a..."), Some("gif"));
        assert_eq!(image_extension(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_extension(b"BM...."), Some("bmp"));
        assert_eq!(image_extension(b"<svg xmlns=..."), None);
        assert_eq!(image_extension(b"#!/bin/sh"), None);
        assert_eq!(image_extension(b""), None);
    }

    #[tokio::test]
    async fn graph_images_are_downloaded_once_and_others_go_to_the_browser() {
        let server = TestServer::start(|req| match req.path.as_str() {
            "/v1.0/chats/c/messages/1/hostedContents/a/$value" => Reply::bytes(200, PNG),
            "/v1.0/chats/c/messages/1/hostedContents/svg/$value" => {
                Reply::bytes(200, b"<svg onload=alert(1)>")
            }
            other => panic!("unexpected {other}"),
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let graph = crate::test_server::test_graph(&server, &dir).await;
        let images = dir.path().join("images");
        let url = server.url("/v1.0/chats/c/messages/1/hostedContents/a/$value");

        let Opening::File(path) = prepare(&graph, &images, &url).await.unwrap() else {
            panic!("not a file");
        };
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&images), 0o700);
        // Cached: no second request.
        let downloads = server.requests().len();
        assert_eq!(
            prepare(&graph, &images, &url).await.unwrap(),
            Opening::File(path)
        );
        assert_eq!(server.requests().len(), downloads);

        let svg = server.url("/v1.0/chats/c/messages/1/hostedContents/svg/$value");
        assert!(prepare(&graph, &images, &svg).await.is_err());
        let downloads = server.requests().len();

        // Not on Graph: the browser, and never with the token.
        assert_eq!(
            prepare(&graph, &images, "https://example.com/i.png")
                .await
                .unwrap(),
            Opening::Browser("https://example.com/i.png".into())
        );
        let elsewhere = format!(
            "http://127.0.0.2:{}/v1.0/chats/c/messages/1/hostedContents/a/$value",
            url::Url::parse(&url).unwrap().port().unwrap()
        );
        assert_eq!(
            prepare(&graph, &images, &elsewhere).await.unwrap(),
            Opening::Browser(elsewhere.clone())
        );
        assert!(
            prepare(&graph, &images, "file:///etc/passwd")
                .await
                .is_err()
        );
        assert_eq!(server.requests().len(), downloads);
    }

    #[test]
    fn shows_gifs_from_giphy_only() {
        assert!(is_giphy(
            "https://media0.giphy.com/media/x/giphy.gif?cid=1&ct=g"
        ));
        assert!(is_giphy("https://giphy.com/x.gif"));
        assert!(!is_giphy("http://media0.giphy.com/x.gif"));
        assert!(!is_giphy("https://giphy.com.example/x.gif"));
        assert!(!is_giphy("https://notgiphy.com/x.gif"));
    }
}
