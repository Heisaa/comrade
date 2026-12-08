//! `comrade watch`: live updates printed in the terminal, until the chat
//! view (M2) takes over.

use comrade_core::graph::models::Sender;
use comrade_core::paths::Paths;
use comrade_core::push::{Push, PushEvent, PushOptions, PushStatus, Tailscale};
use comrade_core::store::{self, MessageRow, Store};
use comrade_core::{Error, Result, sync, timestamp};
use time::macros::format_description;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::mpsc;

use crate::{App, LOCAL_OFFSET};

pub async fn run(app: App, paths: &Paths) -> Result<()> {
    let me = app.graph.me().await?;
    let store = Store::open(&paths.database())?;
    let my_id = me.id.clone();
    store
        .call({
            let my_id = my_id.clone();
            move |c| store::kv_set(c, "me", &my_id)
        })
        .await?;

    let (tx, mut events) = mpsc::channel(64);
    let push = Push::start(
        app.graph.clone(),
        PushOptions {
            user_id: me.id.clone(),
            listen_port: app.config.listen_port,
            funnel_port: app.config.funnel_port,
            tailscale: Tailscale::default(),
        },
        tx,
    );
    println!("Watching your Teams chats. New messages appear here; Ctrl+C stops.\n");

    // Only show what happens from now on, not a new chat's history.
    let started = timestamp::now_ms() - 60_000;
    let mut last_status: Option<PushStatus> = None;
    let mut terminate = signal(SignalKind::terminate())?;
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    let result = loop {
        tokio::select! {
            _ = &mut ctrl_c => break Ok(()),
            _ = terminate.recv() => break Ok(()),
            event = events.recv() => match event {
                None => break Err(Error::Push("live updates stopped".into())),
                Some(PushEvent::Status(status)) => {
                    print_status(&status, last_status.as_ref());
                    last_status = Some(status);
                }
                Some(PushEvent::ChatChanged { chat_id }) => {
                    match sync::fetch_chat_changes(&app.graph, &store, &chat_id).await {
                        Ok(changes) => {
                            let rows = changes.changed;
                            tracing::info!(changed = rows.len(), "fetched a chat's changes");
                            let (id, me) = (chat_id.clone(), my_id.clone());
                            let title = store
                                .call(move |c| store::chat_title(c, &id, Some(&me)))
                                .await
                                .unwrap_or_else(|_| "Chat".into());
                            for row in rows.iter().filter(|r| r.modified_at >= started) {
                                print_message(&title, row, &my_id);
                            }
                        }
                        Err(e) => eprintln!("  couldn't fetch the new messages: {e}"),
                    }
                }
                // The catch-up sync comes with the chat view.
                Some(PushEvent::CatchUp) => {}
            }
        }
    };
    println!("\nStopping: deleting the subscription and turning Funnel off…");
    push.stop().await;
    result
}

fn print_status(status: &PushStatus, last: Option<&PushStatus>) {
    if Some(status) == last {
        return;
    }
    match status {
        // Retries go Connecting → Down every few seconds; keep it quiet.
        PushStatus::Connecting if matches!(last, Some(PushStatus::Down { .. })) => {}
        PushStatus::Connecting => {
            println!("· Connecting: checking Tailscale, starting Funnel, subscribing…")
        }
        PushStatus::ApproveFunnel { url } => println!(
            "! Tailscale needs you to allow Funnel for this machine. Open:\n\n    {url}\n\n  comrade continues once it's approved."
        ),
        PushStatus::Live { public_url } => println!(
            "✓ Live. Graph delivers notifications to {public_url}\n  Try it: have someone message you, or write in one of your chats from your phone.\n  (Your \"chat with yourself\" doesn't send notifications.)\n"
        ),
        PushStatus::Down { reason } => {
            println!("✗ Live updates are down: {reason}\n  Retrying by itself…")
        }
        PushStatus::Sleeping => println!("· Paused while the machine sleeps."),
    }
}

fn print_message(chat: &str, m: &MessageRow, my_id: &str) {
    let offset = LOCAL_OFFSET.get().copied().unwrap_or(time::UtcOffset::UTC);
    let at = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(m.modified_at) * 1_000_000)
        .map(|t| t.to_offset(offset))
        .ok()
        .and_then(|t| t.format(format_description!("[hour]:[minute]")).ok())
        .unwrap_or_default();
    let who = match &m.sender {
        Sender::User { id, .. } if id.as_deref() == Some(my_id) => "you".to_owned(),
        Sender::System => "system".to_owned(),
        s => s.name().unwrap_or("someone").to_owned(),
    };
    let what = if m.deleted_at.is_some() {
        " (deleted a message)"
    } else if m.edited_at.is_some() {
        " (edited)"
    } else {
        ""
    };
    println!("{at} · {chat} · {who}{what}");
    if m.deleted_at.is_none() {
        let text = if m.body_text.is_empty() && m.sender == Sender::System {
            "[system event]"
        } else {
            m.body_text.as_str()
        };
        for line in text.lines().take(12) {
            println!("  {line}");
        }
        if text.lines().count() > 12 {
            println!("  …");
        }
    }
    println!();
}
