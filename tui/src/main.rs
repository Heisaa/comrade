//! `comrade`: the terminal client. With no command it opens the chat view;
//! the commands set it up, sign in and test things.

mod clipboard;
mod draw;
mod images;
mod keys;
mod view;
mod watch;

use std::io::{BufRead, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::{Arc, OnceLock};

use clap::{Parser, Subcommand};
use comrade_core::auth::{self, Auth, Endpoints, SecretStore, SignInMethod, SignInPrompt};
use comrade_core::config::{self, Config};
use comrade_core::graph::Graph;
use comrade_core::lock::InstanceLock;
use comrade_core::paths::Paths;
use comrade_core::{Error, Result};

#[derive(Parser)]
#[command(
    name = "comrade",
    version,
    about = "A small Microsoft Teams chat client"
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Set up comrade: asks for your app registration's two IDs
    Init,
    /// Sign in: in the browser, or with a device code over SSH
    Login {
        /// Use a device code even when a browser is available
        #[arg(long)]
        device_code: bool,
    },
    /// Forget the sign-in stored on this machine
    Logout,
    /// Check the setup: config, sign-in, consent and Graph access
    Check {
        /// Sign in with a device code if sign-in is needed
        #[arg(long)]
        device_code: bool,
    },
    /// Print new messages as they arrive (live updates through Tailscale Funnel)
    Watch,
}

/// This machine's UTC offset, for showing times.
static LOCAL_OFFSET: OnceLock<time::UtcOffset> = OnceLock::new();

fn main() -> ExitCode {
    // The offset can only be read safely while the process has one thread,
    // so before the async runtime starts.
    let _ =
        LOCAL_OFFSET.set(time::UtcOffset::current_local_offset().unwrap_or(time::UtcOffset::UTC));
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(e) => {
            eprintln!("comrade: {e}");
            return ExitCode::FAILURE;
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("comrade: {e}");
            if let Some(hint) = auth::hint(&e) {
                eprintln!("\n{hint}");
            }
            ExitCode::FAILURE
        }
    }
}

async fn run(cli: Cli) -> Result<()> {
    let paths = Paths::from_env()?;
    paths.create_dirs()?;
    init_logging(&paths);

    match cli.command {
        None if !std::io::stdout().is_terminal() => {
            println!(
                "The chat view needs a terminal. Other commands:\n\n  \
                 comrade check                    set up, sign in and test Graph access\n  \
                 comrade watch                    print new messages as they arrive\n  \
                 comrade init                     change the app registration IDs\n  \
                 comrade login [--device-code]    sign in again\n  \
                 comrade logout                   forget the sign-in"
            );
            Ok(())
        }
        None => {
            let app = App::open(&paths).await?;
            ensure_signed_in(&app).await?;
            view::run(app, &paths).await
        }
        Some(Command::Init) => init(&paths),
        Some(Command::Login { device_code }) => {
            let app = App::open(&paths).await?;
            sign_in(&app.auth, device_code).await?;
            println!(
                "Signed in. The sign-in is stored in {}.",
                app.auth.secrets().describe()
            );
            Ok(())
        }
        Some(Command::Logout) => {
            let app = App::open(&paths).await?;
            app.auth.sign_out().await?;
            println!("Signed out on this machine.");
            Ok(())
        }
        Some(Command::Check { device_code }) => check(&paths, device_code).await,
        Some(Command::Watch) => {
            let app = App::open(&paths).await?;
            ensure_signed_in(&app).await?;
            watch::run(app, &paths).await
        }
    }
}

/// Sign in first if the stored sign-in is gone or expired. Offline is fine:
/// the chat view works from the cache.
async fn ensure_signed_in(app: &App) -> Result<()> {
    match app.auth.access_token().await {
        Err(Error::AuthRequired(why)) => {
            eprintln!("Sign-in needed ({why}).");
            sign_in(&app.auth, false).await
        }
        _ => Ok(()),
    }
}

/// What every command that talks to Microsoft needs.
pub struct App {
    config: Config,
    auth: Arc<Auth>,
    graph: Graph,
    _lock: InstanceLock,
}

impl App {
    async fn open(paths: &Paths) -> Result<Self> {
        let config = match Config::load(&paths.config_file())? {
            Some(config) => config,
            None => setup(paths, "comrade isn't set up yet.\n")?,
        };
        let lock = InstanceLock::acquire(&paths.lock_file())?;
        let http = comrade_core::http_client()?;
        let secrets =
            SecretStore::open(&config.tenant_id, &config.client_id, &paths.token_file()).await;
        let auth = Arc::new(
            Auth::new(
                http.clone(),
                Endpoints::entra(&config.tenant_id),
                &config.client_id,
                secrets,
            )
            .with_presence(config.presence),
        );
        let graph = Graph::new(http, auth.clone());
        Ok(Self {
            config,
            auth,
            graph,
            _lock: lock,
        })
    }
}

fn init(paths: &Paths) -> Result<()> {
    let path = paths.config_file();
    if let Some(current) = Config::load(&path)? {
        println!(
            "comrade is set up with client ID {} and tenant {}.",
            current.client_id, current.tenant_id
        );
        if !ask_yes_no("Replace them?")? {
            return Ok(());
        }
    }
    setup(paths, "")?;
    let overrides = Config::env_overrides();
    if !overrides.is_empty() {
        println!(
            "Note: {} is set in your environment and takes precedence over the file.",
            overrides.join(" and ")
        );
    }
    println!("\nNext: comrade check");
    Ok(())
}

/// Ask for the IDs in the terminal and save them to the config file.
fn setup(paths: &Paths, intro: &str) -> Result<Config> {
    let path = paths.config_file();
    if !std::io::stdin().is_terminal() {
        return Err(Error::Config(format!(
            "not set up yet. Run `comrade init` in a terminal, set {} and {}, \
             or create {} with client_id and tenant_id.",
            config::ENV_CLIENT_ID,
            config::ENV_TENANT_ID,
            path.display()
        )));
    }
    if !intro.is_empty() {
        println!("{intro}");
    }
    let config = prompt_for_config(&mut std::io::stdin().lock(), &mut std::io::stdout())?;
    config.save_ids(&path)?;
    println!(
        "\nSaved to {}. Edit that file or run `comrade init` to change it.",
        path.display()
    );
    // With whatever else the file says.
    Ok(Config::load(&path)?.unwrap_or(config))
}

fn prompt_for_config(input: &mut impl BufRead, out: &mut impl Write) -> Result<Config> {
    writeln!(
        out,
        "comrade needs two IDs from your Entra app registration. You'll find both in the\n\
         Microsoft Entra admin center under App registrations → comrade → Overview.\n"
    )?;
    let client_id = ask(input, out, "Application (client) ID", |s| {
        config::parse_client_id(s)
    })?;
    let tenant_id = ask(
        input,
        out,
        "Directory (tenant) ID, or your organization's domain",
        |s| {
            let tenant = config::parse_tenant_id(s)?;
            if tenant == client_id {
                return Err(Error::Config(
                    "That's the client ID again; the tenant ID is the other one on the Overview page."
                        .into(),
                ));
            }
            Ok(tenant)
        },
    )?;
    Config::new(&client_id, &tenant_id)
}

/// Ask until `parse` accepts the answer. Ctrl+D cancels.
fn ask(
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    parse: impl Fn(&str) -> Result<String>,
) -> Result<String> {
    loop {
        write!(out, "{label}: ")?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Err(Error::Config("setup cancelled".into()));
        }
        if line.trim().is_empty() {
            continue;
        }
        match parse(&line) {
            Ok(value) => return Ok(value),
            Err(Error::Config(msg)) => writeln!(out, "  {msg}\n")?,
            Err(e) => return Err(e),
        }
    }
}

fn ask_yes_no(question: &str) -> Result<bool> {
    if !std::io::stdin().is_terminal() {
        return Ok(false);
    }
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

async fn sign_in(auth: &Auth, force_device_code: bool) -> Result<()> {
    let method = if force_device_code {
        SignInMethod::DeviceCode
    } else {
        SignInMethod::for_this_session()
    };
    auth.sign_in(method, |prompt| match prompt {
        SignInPrompt::Browser { url, opened: true } => {
            eprintln!("Opened your browser to sign in. If nothing appeared, open:\n\n  {url}\n");
        }
        SignInPrompt::Browser { url, opened: false } => {
            eprintln!("Open this address in a browser on this machine to sign in:\n\n  {url}\n");
        }
        SignInPrompt::DeviceCode { message, .. } => eprintln!("{message}\n"),
    })
    .await
}

/// The setup check: everything the old M0 spike covered except the
/// subscription, which arrives with push in M3.
async fn check(paths: &Paths, device_code: bool) -> Result<()> {
    let app = App::open(paths).await?;
    let overrides = Config::env_overrides();
    let mut sources = Vec::new();
    if paths.config_file().exists() {
        sources.push(paths.config_file().display().to_string());
    }
    if !overrides.is_empty() {
        sources.push(format!("the environment ({})", overrides.join(", ")));
    }
    let source = sources.join(" and ");
    row(
        "Config",
        &format!(
            "client {}, tenant {}, from {source}",
            app.config.client_id, app.config.tenant_id
        ),
    );
    row("Token store", &app.auth.secrets().describe());

    match app.auth.access_token().await {
        Ok(_) => row("Sign-in", "ok, renewed the stored sign-in"),
        Err(Error::AuthRequired(why)) => {
            row("Sign-in", &format!("needed ({why})"));
            sign_in(&app.auth, device_code).await?;
            row("Sign-in", "ok");
        }
        Err(e) => return Err(e),
    }

    if app.auth.granted_scopes().is_some() {
        let missing: Vec<&str> = app
            .auth
            .scopes()
            .split_whitespace()
            .filter(|s| *s != "offline_access" && app.auth.has_scope(s) == Some(false))
            .collect();
        if missing.is_empty() {
            row("Consent", "all permissions granted");
        } else {
            row("Consent", &format!("MISSING {}", missing.join(", ")));
            if missing == [auth::PRESENCE_SCOPE] {
                println!(
                    "{:<14} signed in before comrade set your presence: run `comrade login` to allow it",
                    ""
                );
            }
        }
    }

    let me = app.graph.me().await?;
    row(
        "GET /me",
        &format!(
            "ok: {} <{}>",
            me.display_name.as_deref().unwrap_or("?"),
            me.mail
                .as_deref()
                .or(me.user_principal_name.as_deref())
                .unwrap_or("?")
        ),
    );

    let page = app.graph.chats_page(None).await?;
    let count = page.value.len();
    let more = if page.next_link.is_some() { "+" } else { "" };
    row("GET /me/chats", &format!("ok: {count}{more} chats"));

    println!(
        "\nSign-in and Graph access work. Run `comrade check` again later: it should not ask you to sign in."
    );
    Ok(())
}

fn row(label: &str, value: &str) {
    println!("{label:<14} {value}");
}

/// Log to `~/.local/state/comrade/comrade.log`; the terminal belongs to the
/// UI. `COMRADE_LOG=debug` for more.
fn init_logging(paths: &Paths) {
    use std::os::unix::fs::OpenOptionsExt;
    use tracing_subscriber::EnvFilter;
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .mode(0o600)
        .open(paths.log_file())
    else {
        return;
    };
    let filter = EnvFilter::try_from_env("COMRADE_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(false)
        .with_writer(std::sync::Mutex::new(file))
        .try_init();
}

#[cfg(test)]
mod tests {
    use super::*;

    const CLIENT: &str = "0b8f2c9e-6a1d-4c3e-9f7a-2d5b8e1c4a70";
    const TENANT: &str = "72f988bf-86f1-41af-91ab-2d7cd011db47";

    fn run_setup(typed: &str) -> (Result<Config>, String) {
        let mut out = Vec::new();
        let result = prompt_for_config(&mut typed.as_bytes(), &mut out);
        (result, String::from_utf8(out).unwrap())
    }

    #[test]
    fn asks_for_both_ids() {
        let (config, out) = run_setup(&format!("{CLIENT}\n{TENANT}\n"));
        let config = config.unwrap();
        assert_eq!(config.client_id, CLIENT);
        assert_eq!(config.tenant_id, TENANT);
        assert!(out.contains("App registrations → comrade → Overview"));
    }

    #[test]
    fn asks_again_after_a_mistake() {
        let typed = format!("\nnot an id\n  \"{CLIENT}\"  \n{CLIENT}\ncontoso.com\n");
        let (config, out) = run_setup(&typed);
        let config = config.unwrap();
        assert_eq!(config.tenant_id, "contoso.com");
        assert!(out.contains("isn't an Application (client) ID"));
        assert!(out.contains("That's the client ID again"));
    }

    #[test]
    fn ctrl_d_cancels() {
        let (config, _) = run_setup(&format!("{CLIENT}\n"));
        assert_eq!(config.unwrap_err().to_string(), "setup cancelled");
    }
}
