//! What the GUI prototypes share, so that they differ only in how they draw.
//!
//! Every prototype shows the same window: the chat list on the left, and
//! the open chat's messages with a compose box below them. The data is a
//! copy of your comrade cache, or generated chats with `--demo`. The core
//! runs offline from that copy: nothing reaches Teams, and the compose box
//! doesn't send.
//!
//! A prototype calls [`Options::from_args`] first thing in `main`, then
//! [`Core::start`] with a callback for the core's events, and turns them
//! into [`chat_items`] and [`message_items`] to draw. The core opens the
//! most recent chat by itself and loads [`Options::messages`] of it, then
//! prints `comrade-proto: ready` on stderr, which `measure.sh` waits for.
//!
//! A prototype also calls [`frame_drawn`] for every frame it draws and
//! [`window_size`] with its window's size in physical pixels. On SIGUSR1 the
//! core prints both on stderr (see [`report`]), which is how `measure.sh`
//! counts frames without the program waking up to report by itself.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use comrade_core::api::{Api, ApiOptions, Command, Event};
use comrade_core::auth::{Auth, Endpoints, SecretStore};
use comrade_core::graph::{Graph, Urls};

pub mod demo;
mod view;

pub use comrade_core::api::{ChatMessages, Event as CoreEvent, Message};
pub use comrade_core::store::ChatSummary;
pub use view::*;

/// The window every prototype opens unless `--size` says otherwise, in
/// logical pixels.
pub const WINDOW: (u32, u32) = (1280, 800);
/// How often to move the autoscroll on.
pub const AUTOSCROLL_TICK: Duration = Duration::from_millis(16);

static LOCAL_OFFSET: OnceLock<time::UtcOffset> = OnceLock::new();

#[derive(Debug, Clone)]
pub struct Options {
    /// Generated chats instead of a copy of your cache.
    pub demo: bool,
    /// Scroll the open chat down and up by itself, for `measure.sh`.
    pub autoscroll: bool,
    /// Messages to load in the open chat.
    pub messages: usize,
    /// The window's size in logical pixels: [`WINDOW`], or `--size WxH`.
    pub window: (u32, u32),
}

impl Options {
    /// `--demo`, `--autoscroll`, `--messages N`, `--size WxH`. Call it
    /// first in `main`:
    /// it also reads the local time zone, which has to happen before any
    /// other thread starts.
    pub fn from_args() -> Self {
        let _ = LOCAL_OFFSET
            .set(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC));
        let mut options = Self {
            demo: false,
            autoscroll: false,
            messages: 500,
            window: WINDOW,
        };
        let mut args = std::env::args().skip(1);
        while let Some(arg) = args.next() {
            match arg.as_str() {
                "--demo" => options.demo = true,
                "--autoscroll" => options.autoscroll = true,
                "--messages" => {
                    options.messages = args
                        .next()
                        .and_then(|n| n.parse().ok())
                        .unwrap_or_else(|| usage("--messages needs a number"));
                }
                "--size" => {
                    options.window = args
                        .next()
                        .and_then(|size| {
                            let (w, h) = size.split_once('x')?;
                            Some((w.parse().ok()?, h.parse().ok()?))
                        })
                        .filter(|&(w, h)| w > 0 && h > 0)
                        .unwrap_or_else(|| usage("--size needs a size like 1440x900"));
                }
                "-h" | "--help" => usage(""),
                other => usage(&format!("unknown option {other}")),
            }
        }
        options
    }
}

fn usage(problem: &str) -> ! {
    if !problem.is_empty() {
        eprintln!("{problem}");
    }
    eprintln!(
        "usage: {} [--demo] [--autoscroll] [--messages N] [--size WxH]\n\n  \
         --demo        generated chats instead of a copy of your comrade cache\n  \
         --autoscroll  scroll the open chat down and up by itself\n  \
         --messages N  messages to load in the open chat (default 500)\n  \
         --size WxH    the window's size in logical pixels (default {}x{})",
        std::env::args()
            .next()
            .unwrap_or_else(|| "prototype".into()),
        WINDOW.0,
        WINDOW.1,
    );
    std::process::exit(if problem.is_empty() { 0 } else { 2 });
}

/// The core, running offline on a copy of the data.
pub struct Core {
    api: Arc<Api>,
    /// The chat on screen, which the core keeps loading up to the target.
    open: Arc<Mutex<String>>,
    runtime: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
}

impl Core {
    /// Copy the cache (or make the demo chats) and start the core.
    /// `on_event` gets every event, on one of the core's threads, so it has
    /// to hand them to the UI thread its toolkit's way.
    pub fn start(
        options: &Options,
        on_event: impl Fn(Event) + Send + 'static,
    ) -> Result<Self, String> {
        let started = Instant::now();
        let dir = scratch_dir().map_err(|e| format!("making a directory for the copy: {e}"))?;
        let database = dir.path().join("cache.sqlite3");
        let me = if options.demo {
            demo::fill(&database).map_err(|e| format!("making the demo chats: {e}"))?
        } else {
            copy_cache(&database)?
        };
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("comrade-core")
            .enable_all()
            .build()
            .map_err(|e| e.to_string())?;
        let (api, mut events) = {
            let _inside = runtime.enter();
            // Graph is a closed port: the catch-up sync fails at once and
            // everything comes from the copy.
            let offline = "http://127.0.0.1:9";
            let http = comrade_core::http_client().map_err(|e| e.to_string())?;
            let auth = Arc::new(Auth::new(
                http.clone(),
                Endpoints::under(offline),
                "prototype",
                SecretStore::file_only(&dir.path().join("refresh-token")),
            ));
            let graph = Graph::with_urls(http, auth, Urls::new(&format!("{offline}/v1.0")));
            let store = comrade_core::store::Store::open(&database).map_err(|e| e.to_string())?;
            Api::start(
                graph,
                store,
                ApiOptions {
                    user_id: me,
                    push: None,
                    images_dir: dir.path().join("images"),
                },
            )
        };
        // Closing the window drops the directory, but measure.sh stops
        // programs with a signal, which would leave the copy behind. It
        // also asks for the frame count with SIGUSR1.
        let path = dir.path().to_owned();
        runtime.spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut term), Ok(mut int), Ok(mut usr1)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::interrupt()),
                signal(SignalKind::user_defined1()),
            ) else {
                return;
            };
            loop {
                tokio::select! {
                    _ = term.recv() => break,
                    _ = int.recv() => break,
                    _ = usr1.recv() => eprintln!("comrade-proto: {}", report()),
                }
            }
            let _ = std::fs::remove_dir_all(&path);
            std::process::exit(0);
        });
        let api = Arc::new(api);
        let open = Arc::new(Mutex::new(String::new()));
        let target = options.messages;
        let (driver_api, driver_open) = (api.clone(), open.clone());
        runtime.spawn(async move {
            let mut ready = false;
            let mut loader = Loader::default();
            while let Some(event) = events.recv().await {
                match &event {
                    Event::Chats(chats) => {
                        let mut open = driver_open.lock().unwrap();
                        if open.is_empty()
                            && let Some(first) = chats.first()
                        {
                            *open = first.id.clone();
                            driver_api.send(Command::OpenChat {
                                chat_id: first.id.clone(),
                            });
                        }
                    }
                    Event::Messages(m) if *driver_open.lock().unwrap() == m.chat_id => {
                        match loader.next(m, target) {
                            Step::LoadOlder => driver_api.send(Command::LoadOlder {
                                chat_id: m.chat_id.clone(),
                            }),
                            Step::Wait => {}
                            Step::Done if !ready => {
                                ready = true;
                                eprintln!(
                                    "comrade-proto: ready, {} messages, {} ms after start",
                                    m.messages.len(),
                                    started.elapsed().as_millis()
                                );
                            }
                            Step::Done => {}
                        }
                    }
                    _ => {}
                }
                on_event(event);
            }
        });
        Ok(Self {
            api,
            open,
            runtime,
            _dir: dir,
        })
    }

    /// Show a chat; the core loads it up to the target too.
    pub fn open_chat(&self, chat_id: &str) {
        *self.open.lock().unwrap() = chat_id.to_owned();
        self.api.send(Command::OpenChat {
            chat_id: chat_id.to_owned(),
        });
    }

    /// The core's tokio runtime, for prototypes that want to spawn on it.
    pub fn runtime(&self) -> &tokio::runtime::Runtime {
        &self.runtime
    }
}

/// Loads the open chat up to the target, a page at a time.
#[derive(Debug, Default)]
struct Loader {
    chat_id: String,
    /// How many were loaded when we last asked for older ones.
    asked_at: Option<usize>,
    /// The core has said it's fetching since we asked: a later event with
    /// no more messages means the fetch failed or found nothing.
    fetched: bool,
}

#[derive(Debug, PartialEq, Eq)]
enum Step {
    LoadOlder,
    Wait,
    Done,
}

impl Loader {
    /// What to do after the core showed `m`.
    fn next(&mut self, m: &ChatMessages, target: usize) -> Step {
        self.step(
            &m.chat_id,
            m.messages.len(),
            m.at_start,
            m.loading_older,
            target,
        )
    }

    fn step(
        &mut self,
        chat_id: &str,
        loaded: usize,
        at_start: bool,
        loading_older: bool,
        target: usize,
    ) -> Step {
        if self.chat_id != chat_id {
            *self = Self {
                chat_id: chat_id.to_owned(),
                ..Self::default()
            };
        }
        if loaded >= target || at_start {
            return Step::Done;
        }
        if loading_older {
            self.fetched |= self.asked_at.is_some();
            return Step::Wait;
        }
        if self.asked_at == Some(loaded) {
            // The core repeats the list when other things change, so the
            // same count again isn't the answer yet, unless it fetched.
            return if self.fetched { Step::Done } else { Step::Wait };
        }
        self.asked_at = Some(loaded);
        self.fetched = false;
        Step::LoadOlder
    }
}

/// A private directory for this run's copy of the data, in
/// `$XDG_RUNTIME_DIR/comrade-proto/` (memory, only yours). Named after the
/// process, so that this also deletes what killed runs left.
fn scratch_dir() -> std::io::Result<tempfile::TempDir> {
    use std::fs::Permissions;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("comrade-proto");
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(&parent)?;
    // It may have been there already: this fails unless it's yours.
    std::fs::set_permissions(&parent, Permissions::from_mode(0o700))?;
    for entry in std::fs::read_dir(&parent)?.flatten() {
        let name = entry.file_name();
        let pid = name
            .to_str()
            .and_then(|n| n.strip_prefix("pid-")?.split('-').next());
        if let Some(pid) = pid
            && !Path::new("/proc").join(pid).exists()
        {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
    tempfile::Builder::new()
        .prefix(&format!("pid-{}-", std::process::id()))
        .permissions(Permissions::from_mode(0o700))
        .tempdir_in(&parent)
}

/// A consistent copy of your comrade cache, read without touching it.
/// Returns your user ID.
fn copy_cache(to: &Path) -> Result<String, String> {
    use rusqlite::{Connection, OpenFlags};
    let paths = comrade_core::paths::Paths::from_env().map_err(|e| e.to_string())?;
    let from = paths.database();
    if !from.exists() {
        return Err(format!(
            "there's no comrade cache at {}; run comrade first, or use --demo",
            from.display()
        ));
    }
    let conn = Connection::open_with_flags(&from, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("{}: {e}", from.display()))?;
    conn.execute("VACUUM INTO ?1", [to.to_string_lossy()])
        .map_err(|e| format!("copying {}: {e}", from.display()))?;
    comrade_core::store::kv_get(&conn, "me")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "the cache doesn't know who you are yet; run comrade once".to_owned())
}

static FRAMES: AtomicU64 = AtomicU64::new(0);
/// The window's size in physical pixels, width in the high half; 0 until
/// a prototype says.
static WINDOW_PX: AtomicU64 = AtomicU64::new(0);
/// The window's scale factor, as `f32` bits.
static SCALE: AtomicU32 = AtomicU32::new(0);

/// Count a frame the window drew. Call it once per frame, from wherever
/// the toolkit lets code see frames go by.
pub fn frame_drawn() {
    FRAMES.fetch_add(1, Ordering::Relaxed);
}

/// The window's size in physical pixels and its scale factor. Call it
/// whenever they may have changed; once a frame is fine.
pub fn window_size(width: u32, height: u32, scale: f32) {
    WINDOW_PX.store(
        u64::from(width) << 32 | u64::from(height),
        Ordering::Relaxed,
    );
    SCALE.store(scale.to_bits(), Ordering::Relaxed);
}

/// What SIGUSR1 prints after `comrade-proto: `: `frames 1234, window
/// 2560x1600 px, scale 2`, or `no window` from a program without one.
pub fn report() -> String {
    let size = WINDOW_PX.load(Ordering::Relaxed);
    if size == 0 {
        return "no window".into();
    }
    format!(
        "frames {}, window {}x{} px, scale {}",
        FRAMES.load(Ordering::Relaxed),
        size >> 32,
        size & 0xffff_ffff,
        f32::from_bits(SCALE.load(Ordering::Relaxed)),
    )
}

/// Where the autoscroll is at `elapsed`, from 0.0 (the oldest message
/// loaded) to 1.0 (the newest): from the bottom to the top and back every
/// eight seconds.
pub fn autoscroll_position(elapsed: Duration) -> f32 {
    let t = (elapsed.as_secs_f32() % 8.0) / 8.0;
    if t < 0.5 {
        1.0 - 2.0 * t
    } else {
        2.0 * t - 1.0
    }
}

fn local(ms: i64) -> time::OffsetDateTime {
    let offset = LOCAL_OFFSET.get().copied().unwrap_or(time::UtcOffset::UTC);
    time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH)
        .to_offset(offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn autoscroll_goes_down_and_up() {
        let at = |s: f32| autoscroll_position(Duration::from_secs_f32(s));
        assert_eq!(at(0.0), 1.0);
        assert_eq!(at(2.0), 0.5);
        assert_eq!(at(4.0), 0.0);
        assert_eq!(at(6.0), 0.5);
        assert!((at(8.0) - 1.0).abs() < 1e-6);
    }

    #[test]
    fn reports_frames_and_the_window() {
        assert_eq!(report(), "no window");
        window_size(2560, 1600, 2.0);
        frame_drawn();
        frame_drawn();
        assert_eq!(report(), "frames 2, window 2560x1600 px, scale 2");
        window_size(1920, 1200, 1.5);
        assert_eq!(report(), "frames 2, window 1920x1200 px, scale 1.5");
    }

    #[test]
    fn loads_until_the_target_or_the_start() {
        let mut loader = Loader::default();
        let mut step =
            |chat, loaded, at_start, loading| loader.step(chat, loaded, at_start, loading, 200);
        assert_eq!(step("a", 50, false, false), Step::LoadOlder);
        assert_eq!(step("a", 100, false, false), Step::LoadOlder);
        // The same list again, before the core got to the request.
        assert_eq!(step("a", 100, false, false), Step::Wait);
        assert_eq!(step("a", 150, false, false), Step::LoadOlder);
        // The cache ran out: the core fetches, which fails offline.
        assert_eq!(step("a", 150, false, true), Step::Wait);
        assert_eq!(step("a", 150, false, false), Step::Done);
        // Another chat starts over, and stops at the target or the start.
        assert_eq!(step("b", 50, false, false), Step::LoadOlder);
        assert_eq!(step("b", 200, false, false), Step::Done);
        assert_eq!(step("c", 30, true, false), Step::Done);
    }

    #[test]
    fn the_demo_chats_load_through_the_core() {
        let options = Options {
            demo: true,
            autoscroll: false,
            messages: 300,
            window: WINDOW,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let core = Core::start(&options, move |e| {
            let _ = tx.send(e);
        })
        .unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let (mut chats, mut messages) = (Vec::new(), Vec::new());
        while Instant::now() < deadline && (chats.is_empty() || messages.len() < 300) {
            match rx.recv_timeout(Duration::from_secs(1)) {
                Ok(Event::Chats(c)) => chats = c,
                Ok(Event::Messages(m)) => messages = m.messages,
                _ => {}
            }
        }
        assert_eq!(chats.len(), 60);
        assert_eq!(chats[0].title, "Release planning");
        assert_eq!(messages.len(), 300);
        let items = message_items(&messages);
        assert!(items.iter().any(|m| m.header.is_some()));
        assert!(
            items
                .iter()
                .flat_map(|m| m.paragraphs.iter().flatten())
                .any(|p| p.style.link.is_some())
        );
        assert!(
            items
                .iter()
                .flat_map(|m| m.paragraphs.iter().flatten())
                .any(|p| p.style.mention_you)
        );
        assert!(
            items
                .iter()
                .flat_map(|m| m.paragraphs.iter().flatten())
                .any(|p| p.style.code)
        );
        let list = chat_items(&chats);
        assert!(list.iter().any(|c| !c.unread.is_empty()));
        drop(core);
    }
}
