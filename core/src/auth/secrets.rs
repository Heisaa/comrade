//! Where the refresh token lives: the Secret Service keyring when one is
//! running, otherwise a file only you can read. The access token is never
//! stored; it stays in memory.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use keyring_core::{CredentialStore, Entry};

use crate::{Error, Result};

const SERVICE: &str = "comrade";

#[derive(Clone)]
pub struct SecretStore {
    backend: Backend,
    /// Keyring user name: the tenant and client IDs, so a different app
    /// registration never picks up this token.
    account: String,
    file: PathBuf,
}

#[derive(Clone)]
enum Backend {
    Keyring(Arc<CredentialStore>),
    File,
}

impl std::fmt::Debug for SecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SecretStore")
            .field("backend", &self.describe())
            .finish()
    }
}

impl SecretStore {
    /// Use the Secret Service if it answers, otherwise `file`.
    pub async fn open(tenant_id: &str, client_id: &str, file: &Path) -> Self {
        let account = format!("{tenant_id}/{client_id}");
        let probe_account = account.clone();
        let keyring = tokio::task::spawn_blocking(move || -> Result<Arc<CredentialStore>> {
            let store: Arc<CredentialStore> = zbus_secret_service_keyring_store::Store::new()?;
            // A lookup proves the service answers; "no entry" is fine.
            match Entry::new_in_store(&store, SERVICE, &probe_account)?.get_password() {
                Ok(_) | Err(keyring_core::Error::NoEntry) => Ok(store),
                Err(e) => Err(e.into()),
            }
        })
        .await;
        let backend = match keyring {
            Ok(Ok(store)) => Backend::Keyring(store),
            Ok(Err(e)) => {
                tracing::info!("no Secret Service keyring ({e}); using {}", file.display());
                Backend::File
            }
            Err(e) => {
                tracing::warn!("keyring probe panicked: {e}");
                Backend::File
            }
        };
        Self {
            backend,
            account,
            file: file.to_path_buf(),
        }
    }

    /// Always the file; for tests and for `--no-keyring`.
    pub fn file_only(file: &Path) -> Self {
        Self {
            backend: Backend::File,
            account: String::new(),
            file: file.to_path_buf(),
        }
    }

    pub fn is_keyring(&self) -> bool {
        matches!(self.backend, Backend::Keyring(_))
    }

    pub fn describe(&self) -> String {
        match self.backend {
            Backend::Keyring(_) => "the system keyring (Secret Service)".into(),
            Backend::File => format!("{} (readable only by you)", self.file.display()),
        }
    }

    pub async fn load(&self) -> Result<Option<String>> {
        if let Backend::Keyring(store) = &self.backend {
            let (store, account) = (store.clone(), self.account.clone());
            let found = blocking(move || match entry(&store, &account)?.get_password() {
                Ok(token) => Ok(Some(token)),
                Err(keyring_core::Error::NoEntry) => Ok(None),
                Err(e) => Err(e.into()),
            })
            .await?;
            if found.is_some() {
                return Ok(found);
            }
            // Fall through: a token saved while no keyring was running.
        }
        read_file(&self.file)
    }

    /// Save a new refresh token. Entra rotates it on every refresh, so this
    /// runs each time.
    pub async fn save(&self, token: &str) -> Result<()> {
        match &self.backend {
            Backend::Keyring(store) => {
                let (store, account, token) =
                    (store.clone(), self.account.clone(), token.to_owned());
                blocking(move || Ok(entry(&store, &account)?.set_password(&token)?)).await?;
                remove_file(&self.file)
            }
            Backend::File => write_file(&self.file, token),
        }
    }

    pub async fn delete(&self) -> Result<()> {
        if let Backend::Keyring(store) = &self.backend {
            let (store, account) = (store.clone(), self.account.clone());
            blocking(move || match entry(&store, &account)?.delete_credential() {
                Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
                Err(e) => Err(e.into()),
            })
            .await?;
        }
        remove_file(&self.file)
    }
}

fn entry(store: &Arc<CredentialStore>, account: &str) -> keyring_core::Result<Entry> {
    let modifiers = HashMap::from([("label", "comrade refresh token")]);
    Entry::new_in_store_with_modifiers(store, SERVICE, account, &modifiers)
}

/// The Secret Service calls block, so keep them off the async workers.
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| Error::Io(std::io::Error::other(e)))?
}

fn read_file(path: &Path) -> Result<Option<String>> {
    match std::fs::read_to_string(path) {
        Ok(token) => {
            let token = token.trim();
            Ok((!token.is_empty()).then(|| token.to_owned()))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// Write via a temporary file and rename, so a crash never leaves half a
/// token behind.
fn write_file(path: &Path, token: &str) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let tmp = path.with_extension("tmp");
    let _ = std::fs::remove_file(&tmp);
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&tmp)?;
    file.write_all(token.as_bytes())?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e.into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[tokio::test]
    async fn file_store_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh-token");

        let first = SecretStore::file_only(&path);
        assert_eq!(first.load().await.unwrap(), None);
        first.save("rt-1").await.unwrap();
        first.save("rt-2").await.unwrap();
        drop(first);

        // A new process: a fresh store on the same path.
        let second = SecretStore::file_only(&path);
        assert_eq!(second.load().await.unwrap().as_deref(), Some("rt-2"));

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);

        second.delete().await.unwrap();
        assert_eq!(SecretStore::file_only(&path).load().await.unwrap(), None);
    }

    /// Needs a running Secret Service (GNOME Keyring, KeePassXC, KWallet):
    /// `cargo test -p comrade-core -- --ignored keyring`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "needs a Secret Service on the session bus"]
    async fn keyring_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("refresh-token");
        let (tenant, client) = ("comrade-test-tenant", "comrade-test-client");

        let first = SecretStore::open(tenant, client, &path).await;
        assert!(first.is_keyring(), "no Secret Service answered");
        first.save("rt-keyring").await.unwrap();
        drop(first);

        let second = SecretStore::open(tenant, client, &path).await;
        assert_eq!(second.load().await.unwrap().as_deref(), Some("rt-keyring"));
        second.delete().await.unwrap();
        assert!(!path.exists());
    }
}
