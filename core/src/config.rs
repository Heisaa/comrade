//! Settings: `~/.config/comrade/config.toml`, with the two Entra IDs
//! overridable by environment variables.
//!
//! comrade asks for the IDs the first time it runs and writes the file, so
//! nobody has to type them as command-line options.

use std::path::Path;

use serde::Deserialize;

use crate::{Error, Result};

/// Overrides `client_id` in the config file.
pub const ENV_CLIENT_ID: &str = "COMRADE_CLIENT_ID";
/// Overrides `tenant_id` in the config file.
pub const ENV_TENANT_ID: &str = "COMRADE_TENANT_ID";

/// Ports Tailscale Funnel can publish on.
pub const FUNNEL_PORTS: [u16; 3] = [443, 8443, 10000];

const DEFAULT_LISTEN_PORT: u16 = 8787;
const DEFAULT_FUNNEL_PORT: u16 = 443;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// Application (client) ID of the Entra app registration.
    pub client_id: String,
    /// Directory (tenant) ID, or a verified domain such as `contoso.com`.
    pub tenant_id: String,
    /// Local port for the webhook listener that Funnel forwards to.
    pub listen_port: u16,
    /// Public HTTPS port for Funnel: 443, 8443 or 10000.
    pub funnel_port: u16,
    /// Desktop notifications for new messages.
    pub notifications: bool,
}

/// The file as written; every key optional so the IDs can come from the
/// environment instead.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct FileConfig {
    client_id: Option<String>,
    tenant_id: Option<String>,
    listen_port: Option<u16>,
    funnel_port: Option<u16>,
    notifications: Option<bool>,
}

impl Config {
    /// A config with default ports. Cleans up pasted input (spaces, quotes,
    /// braces) and checks it.
    pub fn new(client_id: &str, tenant_id: &str) -> Result<Self> {
        let config = Self {
            client_id: parse_client_id(client_id)?,
            tenant_id: parse_tenant_id(tenant_id)?,
            listen_port: DEFAULT_LISTEN_PORT,
            funnel_port: DEFAULT_FUNNEL_PORT,
            notifications: true,
        };
        config.check()?;
        Ok(config)
    }

    /// The config file plus environment overrides. `None` means comrade
    /// hasn't been set up: no IDs in the file or the environment.
    pub fn load(path: &Path) -> Result<Option<Self>> {
        let text = match std::fs::read_to_string(path) {
            Ok(text) => Some(text),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => return Err(e.into()),
        };
        Self::resolve(text.as_deref(), |name| std::env::var(name).ok()).map_err(|e| match e {
            Error::Config(msg) => Error::Config(format!("{}: {msg}", path.display())),
            other => other,
        })
    }

    /// [`Config::load`] without the file system and process environment.
    pub fn resolve(
        file: Option<&str>,
        env: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<Self>> {
        let file: FileConfig = match file {
            Some(text) => toml::from_str(text).map_err(|e| Error::Config(e.to_string()))?,
            None => FileConfig::default(),
        };
        let from_env = |name: &str| env(name).filter(|v| !v.trim().is_empty());
        let client_id = from_env(ENV_CLIENT_ID).or(file.client_id);
        let tenant_id = from_env(ENV_TENANT_ID).or(file.tenant_id);
        let (client_id, tenant_id) = match (client_id, tenant_id) {
            (None, None) => return Ok(None),
            (Some(c), Some(t)) => (c, t),
            (None, Some(_)) => {
                return Err(Error::Config(format!(
                    "client_id is missing; add it to the file or set {ENV_CLIENT_ID}"
                )));
            }
            (Some(_), None) => {
                return Err(Error::Config(format!(
                    "tenant_id is missing; add it to the file or set {ENV_TENANT_ID}"
                )));
            }
        };
        let config = Self {
            client_id: parse_client_id(&client_id)?,
            tenant_id: parse_tenant_id(&tenant_id)?,
            listen_port: file.listen_port.unwrap_or(DEFAULT_LISTEN_PORT),
            funnel_port: file.funnel_port.unwrap_or(DEFAULT_FUNNEL_PORT),
            notifications: file.notifications.unwrap_or(true),
        };
        config.check()?;
        Ok(Some(config))
    }

    /// Which of the IDs come from environment variables right now.
    pub fn env_overrides() -> Vec<&'static str> {
        [ENV_CLIENT_ID, ENV_TENANT_ID]
            .into_iter()
            .filter(|name| std::env::var(name).is_ok_and(|v| !v.trim().is_empty()))
            .collect()
    }

    pub fn to_toml(&self) -> String {
        format!(
            "# Entra app registration: App registrations → comrade → Overview.\n\
             # COMRADE_CLIENT_ID and COMRADE_TENANT_ID override these.\n\
             client_id = \"{}\"\n\
             tenant_id = \"{}\"\n\
             \n\
             # Webhook listener for Graph change notifications, and the public\n\
             # Tailscale Funnel port that forwards to it (443, 8443 or 10000).\n\
             listen_port = {}\n\
             funnel_port = {}\n\
             \n\
             # Desktop notifications for new messages in chats you're not looking at.\n\
             notifications = {}\n",
            self.client_id, self.tenant_id, self.listen_port, self.funnel_port, self.notifications
        )
    }

    /// Write the config file, readable only by you, replacing any old one.
    pub fn save(&self, path: &Path) -> Result<()> {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let tmp = path.with_extension("toml.tmp");
        let _ = std::fs::remove_file(&tmp);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)?;
        file.write_all(self.to_toml().as_bytes())?;
        file.sync_all()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    fn check(&self) -> Result<()> {
        if self.client_id.eq_ignore_ascii_case(&self.tenant_id) {
            return Err(Error::Config(
                "the client ID and tenant ID are the same; the Overview page shows two different IDs".into(),
            ));
        }
        if self.listen_port == 0 {
            return Err(Error::Config("listen_port can't be 0".into()));
        }
        if !FUNNEL_PORTS.contains(&self.funnel_port) {
            return Err(Error::Config(format!(
                "funnel_port must be 443, 8443 or 10000, not {}",
                self.funnel_port
            )));
        }
        Ok(())
    }
}

/// Check an Application (client) ID as typed or pasted.
pub fn parse_client_id(input: &str) -> Result<String> {
    let id = clean(input);
    if is_guid(id) {
        Ok(id.to_ascii_lowercase())
    } else {
        Err(Error::Config(format!(
            "{id:?} isn't an Application (client) ID. It looks like \
             0b8f2c9e-6a1d-4c3e-9f7a-2d5b8e1c4a70; copy it from the app registration's Overview page."
        )))
    }
}

/// Check a Directory (tenant) ID or domain as typed or pasted. The tenant
/// goes into the sign-in URL, so only a GUID or a domain name passes.
/// "common" and "organizations" don't work with a single-tenant app.
pub fn parse_tenant_id(input: &str) -> Result<String> {
    let id = clean(input);
    let is_domain = id.contains('.')
        && !id.starts_with('.')
        && !id.ends_with('.')
        && !id.contains("..")
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-');
    if is_guid(id) || is_domain {
        Ok(id.to_ascii_lowercase())
    } else {
        Err(Error::Config(format!(
            "{id:?} isn't a Directory (tenant) ID. Use the GUID from the app registration's \
             Overview page, or your organization's domain such as contoso.com."
        )))
    }
}

/// Strip what tends to come along when copying: spaces, quotes, braces.
fn clean(input: &str) -> &str {
    input.trim().trim_matches(|c: char| {
        matches!(c, '"' | '\'' | '{' | '}' | '<' | '>') || c.is_whitespace()
    })
}

fn is_guid(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 5
        && groups
            .iter()
            .zip([8, 4, 4, 4, 12])
            .all(|(g, n)| g.len() == n && g.bytes().all(|b| b.is_ascii_hexdigit()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "0b8f2c9e-6a1d-4c3e-9f7a-2d5b8e1c4a70";
    const TENANT: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47";

    fn no_env(_: &str) -> Option<String> {
        None
    }

    fn file(text: &str) -> Result<Option<Config>> {
        Config::resolve(Some(text), no_env)
    }

    #[test]
    fn not_set_up() {
        assert_eq!(Config::resolve(None, no_env).unwrap(), None);
        assert_eq!(file("listen_port = 9000\n").unwrap(), None);
    }

    #[test]
    fn minimal_file_gets_defaults() {
        let c = file(&format!(
            "client_id = \"{CLIENT}\"\ntenant_id = \"{TENANT}\"\n"
        ))
        .unwrap()
        .unwrap();
        assert_eq!(c.listen_port, 8787);
        assert_eq!(c.funnel_port, 443);
    }

    #[test]
    fn written_config_reads_back() {
        let c = Config::new(CLIENT, TENANT).unwrap();
        assert_eq!(file(&c.to_toml()).unwrap().unwrap(), c);
    }

    #[test]
    fn environment_alone() {
        let env = |name: &str| match name {
            ENV_CLIENT_ID => Some(CLIENT.to_owned()),
            ENV_TENANT_ID => Some("contoso.com".to_owned()),
            _ => None,
        };
        let c = Config::resolve(None, env).unwrap().unwrap();
        assert_eq!(
            (c.client_id.as_str(), c.tenant_id.as_str()),
            (CLIENT, "contoso.com")
        );
    }

    #[test]
    fn environment_overrides_file() {
        let env = |name: &str| (name == ENV_TENANT_ID).then(|| "fabrikam.com".to_owned());
        let text =
            format!("client_id = \"{CLIENT}\"\ntenant_id = \"{TENANT}\"\nfunnel_port = 8443\n");
        let c = Config::resolve(Some(&text), env).unwrap().unwrap();
        assert_eq!(c.client_id, CLIENT);
        assert_eq!(c.tenant_id, "fabrikam.com");
        assert_eq!(c.funnel_port, 8443, "ports still come from the file");

        // An empty variable doesn't count.
        let empty = |name: &str| (name == ENV_TENANT_ID).then(String::new);
        let c = Config::resolve(Some(&text), empty).unwrap().unwrap();
        assert_eq!(c.tenant_id, TENANT);
    }

    #[test]
    fn half_set_up_says_what_is_missing() {
        let err = file(&format!("client_id = \"{CLIENT}\"\n")).unwrap_err();
        assert!(err.to_string().contains("tenant_id is missing"), "{err}");
        assert!(err.to_string().contains(ENV_TENANT_ID));
    }

    #[test]
    fn pasted_input_is_cleaned() {
        assert_eq!(
            parse_client_id(&format!("  \"{CLIENT}\"\n")).unwrap(),
            CLIENT
        );
        assert_eq!(
            parse_client_id(&format!("{{{}}}", CLIENT.to_uppercase())).unwrap(),
            CLIENT
        );
        assert_eq!(
            parse_tenant_id(" Contoso.onmicrosoft.com ").unwrap(),
            "contoso.onmicrosoft.com"
        );
    }

    #[test]
    fn rejects_bad_values() {
        assert!(parse_client_id("not-a-guid").is_err());
        assert!(parse_client_id("").is_err());
        for bad in [
            "common",
            "organizations",
            "x/../y.com",
            ".com",
            "contoso.",
            "a..b",
            "a b.com",
        ] {
            assert!(parse_tenant_id(bad).is_err(), "{bad}");
        }
        assert!(Config::new(CLIENT, CLIENT).is_err(), "same ID twice");
        let ids = format!("client_id = \"{CLIENT}\"\ntenant_id = \"{TENANT}\"\n");
        assert!(file(&format!("{ids}funnel_port = 8080\n")).is_err());
        assert!(
            file(&format!("{ids}client_secret = \"x\"\n")).is_err(),
            "unknown keys are typos"
        );
    }

    #[test]
    fn save_replaces_and_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::new(CLIENT, TENANT).unwrap().save(&path).unwrap();
        Config::new(CLIENT, "contoso.com")
            .unwrap()
            .save(&path)
            .unwrap();
        let loaded = Config::resolve(Some(&std::fs::read_to_string(&path).unwrap()), no_env)
            .unwrap()
            .unwrap();
        assert_eq!(loaded.tenant_id, "contoso.com");
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
