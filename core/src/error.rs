use std::path::PathBuf;

pub type Result<T, E = Error> = std::result::Result<T, E>;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{0}")]
    Config(String),

    #[error("another comrade is already running (lock held on {})", .0.display())]
    AlreadyRunning(PathBuf),

    /// No usable refresh token: the user has to sign in again. The text
    /// says why (no stored sign-in, expired, or Entra's AADSTS message).
    #[error("sign-in required: {0}")]
    AuthRequired(String),

    #[error("sign-in failed: {0}")]
    SignIn(String),

    #[error("Graph returned {status} {code}: {message}")]
    Graph {
        status: u16,
        code: String,
        message: String,
    },

    #[error("unexpected response from {what}: {source}")]
    Decode {
        what: String,
        source: serde_json::Error,
    },

    #[error("bad timestamp {0:?}")]
    Timestamp(String),

    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),

    #[error("database error: {0}")]
    Db(#[from] rusqlite::Error),

    #[error("keyring error: {0}")]
    Keyring(#[from] keyring_core::Error),

    /// Live updates can't run; the text says why and what to do.
    #[error("{0}")]
    Push(String),

    /// A link or image couldn't be opened; the text says why.
    #[error("{0}")]
    Open(String),

    /// Something comrade won't send, such as an image that's too large;
    /// the text says why.
    #[error("{0}")]
    Refused(String),

    #[error("the cache thread has stopped")]
    StoreClosed,

    #[error(transparent)]
    Io(#[from] std::io::Error),
}

impl Error {
    /// The Graph error code, if this came from Graph.
    pub fn graph_code(&self) -> Option<&str> {
        match self {
            Error::Graph { code, .. } => Some(code),
            _ => None,
        }
    }
}
