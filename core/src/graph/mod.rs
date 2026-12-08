//! Microsoft Graph v1.0: URL builders, serde models and an HTTP client with
//! auth, 401 retry and 429 backoff. Hand-written rather than a generated SDK.

pub mod client;
pub mod ids;
pub mod models;
pub mod urls;

pub use client::Graph;
pub use urls::Urls;
