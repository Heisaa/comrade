//! Teams chat logic for comrade: sign-in, the Microsoft Graph client and the
//! local SQLite cache.
//!
//! Frontends talk only to this crate, through [`api::Api`]: they send
//! `Command`s and receive `Event`s.

pub mod api;
pub mod auth;
pub mod config;
pub mod graph;
pub mod html;
pub mod lock;
pub mod notify;
pub mod open;
pub mod paths;
pub mod presence;
pub mod push;
pub mod store;
pub mod sync;
pub mod system_event;
pub mod timestamp;

mod error;
mod random;
#[cfg(test)]
mod test_server;

pub use error::{Error, Result};

/// `User-Agent` for every HTTP request comrade makes.
pub const USER_AGENT: &str = concat!("comrade/", env!("CARGO_PKG_VERSION"));

/// The shared HTTP client for sign-in and Graph calls.
pub fn http_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30))
        .build()?)
}
