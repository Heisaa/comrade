//! Desktop notifications through the freedesktop notification service on
//! the session bus (GNOME, KDE, mako, dunst, swaync…).
//!
//! Each chat has at most one notification: newer messages replace it, and
//! it closes when you look at the chat.

use std::collections::HashMap;

use tokio::sync::Mutex;
use zbus::Variant;

use crate::api::Notification;

#[zbus::proxy(
    default_service = "org.freedesktop.Notifications",
    default_path = "/org/freedesktop/Notifications",
    interface = "org.freedesktop.Notifications"
)]
trait Notifications {
    #[allow(clippy::too_many_arguments)]
    fn notify(
        &self,
        app_name: &str,
        replaces_id: u32,
        app_icon: &str,
        summary: &str,
        body: &str,
        actions: &[&str],
        hints: HashMap<&str, Variant<'_>>,
        expire_timeout: i32,
    ) -> zbus::Result<u32>;

    fn close_notification(&self, id: u32) -> zbus::Result<()>;

    fn get_capabilities(&self) -> zbus::Result<Vec<String>>;
}

pub struct DesktopNotifier {
    proxy: NotificationsProxy<'static>,
    /// The server renders a little HTML in bodies, so text must be escaped.
    markup: bool,
    /// Notification ID shown for each chat.
    shown: Mutex<HashMap<String, u32>>,
}

impl DesktopNotifier {
    /// `None` without a session bus or notification service (SSH sessions,
    /// containers); comrade then just doesn't notify.
    pub async fn connect() -> Option<Self> {
        let result: zbus::Result<Self> = async {
            let connection = zbus::Connection::session().await?;
            let proxy = NotificationsProxy::new(&connection).await?;
            let capabilities = proxy.get_capabilities().await?;
            Ok(Self {
                markup: capabilities.iter().any(|c| c == "body-markup"),
                proxy,
                shown: Mutex::new(HashMap::new()),
            })
        }
        .await;
        match result {
            Ok(notifier) => Some(notifier),
            Err(e) => {
                tracing::info!("no desktop notifications: {e}");
                None
            }
        }
    }

    /// Show a notification, replacing the chat's previous one.
    pub async fn show(&self, notification: &Notification) {
        let mut shown = self.shown.lock().await;
        let replaces = shown.get(&notification.chat_id).copied().unwrap_or(0);
        let body = if self.markup {
            escape(&notification.body)
        } else {
            notification.body.clone()
        };
        let hints = HashMap::from([
            ("category", Variant::from("im.received")),
            ("urgency", Variant::U8(1)),
        ]);
        match self
            .proxy
            .notify(
                "comrade",
                replaces,
                "internet-group-chat",
                &notification.summary,
                &body,
                &[],
                hints,
                -1,
            )
            .await
        {
            Ok(id) => {
                shown.insert(notification.chat_id.clone(), id);
            }
            Err(e) => tracing::warn!("showing a notification failed: {e}"),
        }
    }

    /// Close the chat's notification, if one is showing.
    pub async fn close(&self, chat_id: &str) {
        let id = self.shown.lock().await.remove(chat_id);
        if let Some(id) = id {
            let _ = self.proxy.close_notification(id).await;
        }
    }
}

/// Escape text for servers that render markup in bodies.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escapes_markup() {
        assert_eq!(escape("<b>a & b</b>"), "&lt;b&gt;a &amp; b&lt;/b&gt;");
    }
}
