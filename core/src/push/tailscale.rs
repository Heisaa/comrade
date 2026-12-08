//! Tailscale: is it running, what is this machine's public name, and Funnel.
//!
//! comrade runs `tailscale funnel` in the foreground as a child process. In
//! foreground mode tailscaled ties the Funnel config to the CLI's
//! connection and deletes it when that connection closes, so the machine
//! has a public address only while the child runs. The child gets
//! `PR_SET_PDEATHSIG`, so it dies with comrade even after a crash.

use std::collections::HashMap;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::Deserialize;
use tokio::sync::mpsc;

use crate::{Error, Result};

/// The `tailscale` CLI.
#[derive(Debug, Clone)]
pub struct Tailscale {
    bin: PathBuf,
}

impl Default for Tailscale {
    fn default() -> Self {
        Self::with_binary("tailscale")
    }
}

/// This machine on the tailnet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Node {
    /// `machine.tailnet.ts.net`, without the trailing dot.
    pub dns_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Status {
    #[serde(default)]
    backend_state: String,
    #[serde(rename = "Self")]
    self_node: Option<SelfNode>,
}

#[derive(Deserialize)]
struct SelfNode {
    #[serde(rename = "DNSName", default)]
    dns_name: String,
}

/// The parts of tailscaled's `ServeConfig` comrade reads.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct ServeConfig {
    #[serde(default)]
    web: HashMap<String, WebServerConfig>,
    #[serde(default)]
    allow_funnel: HashMap<String, bool>,
    /// Configs of foreground `tailscale funnel` processes, by session.
    #[serde(default)]
    foreground: HashMap<String, ServeConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct WebServerConfig {
    #[serde(default)]
    handlers: HashMap<String, HttpHandler>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HttpHandler {
    #[serde(default)]
    proxy: String,
}

impl Tailscale {
    pub fn with_binary(bin: impl Into<PathBuf>) -> Self {
        Self { bin: bin.into() }
    }

    /// Check that Tailscale is up, and get this machine's DNS name.
    pub async fn node(&self) -> Result<Node> {
        let out = self.run(&["status", "--json"]).await?;
        parse_status(&out)
    }

    /// Whether Funnel already forwards `https://{node}:{funnel_port}/` to
    /// comrade's listener, from a `--bg` setup or a leftover child.
    pub async fn funnel_forwards(
        &self,
        node: &Node,
        funnel_port: u16,
        listen_port: u16,
    ) -> Result<bool> {
        let out = self.run(&["funnel", "status", "--json"]).await?;
        Ok(parse_funnel_forwards(&out, node, funnel_port, listen_port))
    }

    /// Start `tailscale funnel --https={funnel_port} --yes {listen_port}` in
    /// the foreground.
    pub fn start_funnel(&self, funnel_port: u16, listen_port: u16) -> Result<FunnelChild> {
        FunnelChild::spawn(
            &self.bin,
            &[
                "funnel".to_owned(),
                format!("--https={funnel_port}"),
                "--yes".to_owned(),
                listen_port.to_string(),
            ],
        )
    }

    async fn run(&self, args: &[&str]) -> Result<String> {
        let output = tokio::time::timeout(
            Duration::from_secs(15),
            tokio::process::Command::new(&self.bin)
                .args(args)
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .map_err(|_| Error::Push(format!("`tailscale {}` didn't answer", args.join(" "))))?
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                Error::Push("the tailscale command isn't installed".into())
            } else {
                Error::Push(format!("couldn't run tailscale: {e}"))
            }
        })?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let first = stderr
                .lines()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("no output");
            return Err(Error::Push(format!(
                "`tailscale {}` failed: {first}",
                args.join(" ")
            )));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

fn parse_status(json: &str) -> Result<Node> {
    let status: Status = serde_json::from_str(json).map_err(|source| Error::Decode {
        what: "tailscale status".into(),
        source,
    })?;
    match status.backend_state.as_str() {
        "Running" => {}
        "NeedsLogin" => {
            return Err(Error::Push(
                "Tailscale is signed out; run `tailscale up`".into(),
            ));
        }
        "Stopped" => {
            return Err(Error::Push(
                "Tailscale is stopped; run `tailscale up`".into(),
            ));
        }
        other => {
            return Err(Error::Push(format!(
                "Tailscale isn't running (state {other})"
            )));
        }
    }
    let dns_name = status
        .self_node
        .map(|n| n.dns_name.trim_end_matches('.').to_owned())
        .unwrap_or_default();
    if dns_name.is_empty() {
        return Err(Error::Push(
            "this machine has no Tailscale DNS name; turn on MagicDNS in the Tailscale admin console".into(),
        ));
    }
    Ok(Node { dns_name })
}

fn parse_funnel_forwards(json: &str, node: &Node, funnel_port: u16, listen_port: u16) -> bool {
    let json = json.trim();
    // No serve config at all prints `null`.
    if json.is_empty() || json == "null" {
        return false;
    }
    let Ok(config) = serde_json::from_str::<ServeConfig>(json) else {
        tracing::warn!("couldn't read `tailscale funnel status --json`");
        return false;
    };
    let host_port = format!("{}:{funnel_port}", node.dns_name);
    config_forwards(&config, &host_port, listen_port)
}

fn config_forwards(config: &ServeConfig, host_port: &str, listen_port: u16) -> bool {
    let here = config.allow_funnel.get(host_port).copied().unwrap_or(false)
        && config
            .web
            .get(host_port)
            .and_then(|w| w.handlers.get("/"))
            .is_some_and(|h| proxies_to(&h.proxy, listen_port));
    here || config
        .foreground
        .values()
        .any(|fg| config_forwards(fg, host_port, listen_port))
}

/// tailscaled writes the target as `http://127.0.0.1:8787`, but older
/// versions and hand-made configs use other spellings.
fn proxies_to(target: &str, port: u16) -> bool {
    let t = target
        .trim()
        .trim_start_matches("http://")
        .trim_end_matches('/');
    let port = port.to_string();
    t == port || t == format!("127.0.0.1:{port}") || t == format!("localhost:{port}")
}

/// Output from the Funnel child.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FunnelOutput {
    Line(String),
    /// Tailscale needs Funnel approved for this machine at this address.
    Approve(String),
    /// The child exited; the text explains how.
    Exited(String),
}

/// A foreground `tailscale funnel` process. Dropping it stops Funnel.
pub struct FunnelChild {
    pid: i32,
    exited: Arc<AtomicBool>,
    output: mpsc::UnboundedReceiver<FunnelOutput>,
}

impl FunnelChild {
    fn spawn(bin: &std::path::Path, args: &[String]) -> Result<Self> {
        let (tx, rx) = mpsc::unbounded_channel();
        let (pid_tx, pid_rx) = std::sync::mpsc::channel();
        let exited = Arc::new(AtomicBool::new(false));
        let exited_flag = exited.clone();
        let (bin, args) = (bin.to_path_buf(), args.to_vec());
        // The child is started and waited for on this thread, which lives
        // exactly as long as the child does. PR_SET_PDEATHSIG fires when the
        // *thread* that forked exits, so a pooled thread would be wrong.
        std::thread::Builder::new()
            .name("comrade-funnel".into())
            .spawn(move || supervise(&bin, &args, &tx, &pid_tx, &exited_flag))?;
        let pid = pid_rx
            .recv()
            .map_err(|_| Error::Push("the Funnel thread stopped".into()))??;
        Ok(Self {
            pid,
            exited,
            output: rx,
        })
    }

    /// The next line of output, or how the child exited. Pending forever
    /// after the exit has been reported.
    pub async fn next(&mut self) -> FunnelOutput {
        match self.output.recv().await {
            Some(out) => out,
            None => std::future::pending().await,
        }
    }

    /// Stop Funnel, and wait briefly for tailscaled to see it go.
    pub async fn stop(mut self) {
        self.signal_stop();
        let wait = async {
            while let Some(out) = self.output.recv().await {
                if let FunnelOutput::Exited(_) = out {
                    return;
                }
            }
        };
        let _ = tokio::time::timeout(Duration::from_secs(3), wait).await;
    }

    fn signal_stop(&self) {
        if !self.exited.load(Ordering::SeqCst) {
            // SAFETY: plain kill(2) on our own child, which hasn't been
            // reaped yet, so the PID can't have been reused.
            unsafe {
                libc::kill(self.pid, libc::SIGTERM);
            }
        }
    }
}

impl Drop for FunnelChild {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn supervise(
    bin: &std::path::Path,
    args: &[String],
    tx: &mpsc::UnboundedSender<FunnelOutput>,
    pid_tx: &std::sync::mpsc::Sender<Result<i32>>,
    exited: &AtomicBool,
) {
    use std::os::unix::process::CommandExt;
    let mut command = Command::new(bin);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // SAFETY: prctl is async-signal-safe, and nothing else runs between
    // fork and exec here.
    unsafe {
        command.pre_exec(|| {
            if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound {
                "the tailscale command isn't installed".to_owned()
            } else {
                format!("couldn't start `tailscale funnel`: {e}")
            };
            let _ = pid_tx.send(Err(Error::Push(msg)));
            return;
        }
    };
    let _ = pid_tx.send(Ok(child.id() as i32));

    let stderr = child.stderr.take().expect("piped stderr");
    let err_tx = tx.clone();
    let stderr_thread = std::thread::spawn(move || {
        let mut last = Vec::new();
        for line in BufReader::new(stderr)
            .lines()
            .map_while(std::result::Result::ok)
        {
            tracing::info!(target: "comrade_core::funnel", "{line}");
            let _ = err_tx.send(classify(&line));
            if !line.trim().is_empty() {
                last.push(line);
                if last.len() > 3 {
                    last.remove(0);
                }
            }
        }
        last
    });
    let stdout = child.stdout.take().expect("piped stdout");
    for line in BufReader::new(stdout)
        .lines()
        .map_while(std::result::Result::ok)
    {
        tracing::info!(target: "comrade_core::funnel", "{line}");
        let _ = tx.send(classify(&line));
    }
    let status = child.wait();
    exited.store(true, Ordering::SeqCst);
    let last = stderr_thread.join().unwrap_or_default();
    let how = match status {
        Ok(s) => format!("`tailscale funnel` exited ({s})"),
        Err(e) => format!("`tailscale funnel` failed: {e}"),
    };
    let msg = if last.is_empty() {
        how
    } else {
        format!("{how}: {}", last.join(" "))
    };
    let _ = tx.send(FunnelOutput::Exited(msg));
}

/// Spot the approval link Tailscale prints when Funnel isn't allowed for
/// this machine yet.
fn classify(line: &str) -> FunnelOutput {
    let url = line
        .split_whitespace()
        .find(|w| w.starts_with("https://login.tailscale.com/"));
    match url {
        Some(url) => FunnelOutput::Approve(url.to_owned()),
        None => FunnelOutput::Line(line.to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node() -> Node {
        Node {
            dns_name: "laptop.tail1234.ts.net".into(),
        }
    }

    #[test]
    fn status_running() {
        let json = r#"{"Version":"1.90.0","BackendState":"Running","Self":{"ID":"n1","HostName":"laptop","DNSName":"laptop.tail1234.ts.net.","Online":true},"CurrentTailnet":{"Name":"me@example.com","MagicDNSSuffix":"tail1234.ts.net","MagicDNSEnabled":true}}"#;
        assert_eq!(parse_status(json).unwrap(), node());
    }

    #[test]
    fn status_not_running() {
        for (state, expect) in [
            ("NeedsLogin", "signed out"),
            ("Stopped", "stopped"),
            ("Starting", "Starting"),
        ] {
            let json = format!(
                r#"{{"BackendState":"{state}","Self":{{"DNSName":"laptop.tail1234.ts.net."}}}}"#
            );
            let err = parse_status(&json).unwrap_err().to_string();
            assert!(err.contains(expect), "{err}");
        }
        let err = parse_status(r#"{"BackendState":"Running","Self":{"DNSName":""}}"#).unwrap_err();
        assert!(err.to_string().contains("MagicDNS"));
    }

    #[test]
    fn funnel_background_config() {
        let json = r#"{
          "TCP": {"443": {"HTTPS": true}},
          "Web": {"laptop.tail1234.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8787"}}}},
          "AllowFunnel": {"laptop.tail1234.ts.net:443": true}
        }"#;
        assert!(parse_funnel_forwards(json, &node(), 443, 8787));
        assert!(
            !parse_funnel_forwards(json, &node(), 443, 9999),
            "other port"
        );
        assert!(
            !parse_funnel_forwards(json, &node(), 8443, 8787),
            "other funnel port"
        );
    }

    #[test]
    fn funnel_foreground_config() {
        let json = r#"{"Foreground": {"sess-1": {
          "TCP": {"8443": {"HTTPS": true}},
          "Web": {"laptop.tail1234.ts.net:8443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8787"}}}},
          "AllowFunnel": {"laptop.tail1234.ts.net:8443": true}
        }}}"#;
        assert!(parse_funnel_forwards(json, &node(), 8443, 8787));
    }

    #[test]
    fn serve_without_funnel_does_not_count() {
        let json = r#"{"Web": {"laptop.tail1234.ts.net:443": {"Handlers": {"/": {"Proxy": "http://127.0.0.1:8787"}}}}}"#;
        assert!(
            !parse_funnel_forwards(json, &node(), 443, 8787),
            "tailnet-only serve"
        );
        assert!(!parse_funnel_forwards("", &node(), 443, 8787));
        assert!(!parse_funnel_forwards("{}", &node(), 443, 8787));
        assert!(!parse_funnel_forwards("null\n", &node(), 443, 8787));
        assert!(!parse_funnel_forwards("not json", &node(), 443, 8787));
    }

    #[test]
    fn proxy_spellings() {
        for t in [
            "http://127.0.0.1:8787",
            "http://127.0.0.1:8787/",
            "localhost:8787",
            "8787",
            "http://localhost:8787",
        ] {
            assert!(proxies_to(t, 8787), "{t}");
        }
        assert!(!proxies_to("http://127.0.0.1:87870", 8787));
        assert!(!proxies_to("http://10.0.0.5:8787", 8787));
    }

    #[test]
    fn approval_link() {
        assert_eq!(
            classify("Funnel is not enabled on your tailnet. To enable, visit:"),
            FunnelOutput::Line("Funnel is not enabled on your tailnet. To enable, visit:".into())
        );
        assert_eq!(
            classify("         https://login.tailscale.com/f/funnel?node=nXYZ"),
            FunnelOutput::Approve("https://login.tailscale.com/f/funnel?node=nXYZ".into())
        );
    }

    fn fake_tailscale(dir: &tempfile::TempDir, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.path().join("tailscale");
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[tokio::test]
    async fn funnel_child_runs_until_stopped() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("args");
        let bin = fake_tailscale(
            &dir,
            &format!(
                "echo \"$@\" > {}\necho 'Available on the internet:'\necho 'https://laptop.tail1234.ts.net/'\nexec sleep 30",
                marker.display()
            ),
        );
        let mut child = Tailscale::with_binary(&bin)
            .start_funnel(8443, 8787)
            .unwrap();
        assert_eq!(
            child.next().await,
            FunnelOutput::Line("Available on the internet:".into())
        );
        assert_eq!(
            child.next().await,
            FunnelOutput::Line("https://laptop.tail1234.ts.net/".into())
        );
        assert_eq!(
            std::fs::read_to_string(&marker).unwrap().trim(),
            "funnel --https=8443 --yes 8787"
        );
        let start = std::time::Instant::now();
        child.stop().await;
        assert!(start.elapsed() < Duration::from_secs(3), "stopped promptly");
    }

    #[tokio::test]
    async fn funnel_child_reports_its_exit() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_tailscale(
            &dir,
            "echo 'error: port 443 is already serving' >&2\nexit 1",
        );
        let mut child = Tailscale::with_binary(&bin)
            .start_funnel(443, 8787)
            .unwrap();
        loop {
            match child.next().await {
                FunnelOutput::Exited(msg) => {
                    assert!(msg.contains("already serving"), "{msg}");
                    break;
                }
                _ => continue,
            }
        }
    }

    #[tokio::test]
    async fn missing_binary() {
        let err = Tailscale::with_binary("/nonexistent/tailscale")
            .node()
            .await
            .unwrap_err();
        assert!(err.to_string().contains("isn't installed"), "{err}");
        let err = Tailscale::with_binary("/nonexistent/tailscale")
            .start_funnel(443, 8787)
            .err()
            .unwrap();
        assert!(err.to_string().contains("isn't installed"), "{err}");
    }

    #[tokio::test]
    async fn failing_status_command() {
        let dir = tempfile::tempdir().unwrap();
        let bin = fake_tailscale(
            &dir,
            "echo 'failed to connect to local tailscaled; it doesn'\\''t appear to be running' >&2\nexit 1",
        );
        let err = Tailscale::with_binary(&bin)
            .node()
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed to connect to local tailscaled"),
            "{err}"
        );
    }
}
