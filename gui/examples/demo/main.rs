//! The window on generated chats, offline: nothing reaches Teams, so
//! sending and editing fail (and the message goes back in the compose box),
//! as do deleting and starting chats; and your own comrade setup, sign-in
//! and cache aren't touched.
//!
//!     cargo run -p comrade-gui --example demo

mod chats;
mod pictures;

use std::process::ExitCode;

fn main() -> ExitCode {
    let dir = match tempfile::tempdir() {
        Ok(dir) => dir,
        Err(e) => {
            eprintln!("demo: {e}");
            return ExitCode::FAILURE;
        }
    };
    let database = dir.path().join("cache.sqlite3");
    let me = match chats::fill(&database) {
        Ok(me) => me,
        Err(e) => {
            eprintln!("demo: making the chats: {e}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(e) = pictures::fill(&dir.path().join("images")) {
        eprintln!("demo: drawing the images: {e}");
        return ExitCode::FAILURE;
    }
    comrade_gui::run(comrade_gui::Source::Offline {
        database,
        me,
        scratch: dir.path().to_owned(),
    })
}
