# comrade: Implementation Plan

Dec 7, 2026 · @Henrik Sandhall

## Overview

comrade is a small Rust client for Microsoft Teams chat built on the official Microsoft Graph API. All Teams logic lives in a shared core library, with a ratatui terminal UI first and a GPUI desktop UI later. New messages arrive as Graph change notifications, which comrade receives itself through Tailscale Funnel, so the client never polls Graph on a timer. The goals are a stable sign-in that survives weeks without prompting, low memory use, and no browser or Electron.

**In scope for v1**

- Sign-in in the browser (authorization code + PKCE) or with a device code over SSH; token refresh; tokens kept in the system keyring
- 1:1 and group chats: list, read history, send, mark read and unread (synced with the official clients)
- Live updates through Graph change notifications received over Tailscale Funnel, with desktop notifications
- Local SQLite cache for instant startup and offline search

**Later**

- Team channels (needs permissions that usually require admin consent)
- Seeing colleagues' presence (yours is set: Available while comrade runs, and the status you choose)
- Marking messages important or urgent (it's shown), reacting with emoji beyond Teams' six (other people's show), mentioning `@everyone`
- Saving attachments to disk; sending files other than images; animated GIFs in the terminal
- GPUI desktop frontend
- A background daemon so notifications work with no UI open

**Not planned**

- Audio, video, meetings and screen sharing (no viable Graph route for a client)
- Personal (consumer) Teams accounts
- Admin or tenant management features

## Prerequisites

### Entra app registration

The whole project depends on one app registration that your tenant allows; check this before writing any code. All v1 permissions are delegated scopes that Microsoft marks as user-consentable, but tenants often narrow that. Under the common consent setting, users can only approve permissions an admin has classified as low-impact, and `Chat.ReadWrite` usually isn't one. Expect an admin to grant consent, and possibly to create the registration, since many tenants stop regular users from registering apps.

**Registration settings**

1. Entra admin center → App registrations → New registration, single tenant, name `comrade`. If you can't create registrations, ask IT to create it or to give you the Application Developer role.
2. Authentication → add the "Mobile and desktop applications" platform with redirect URI `http://localhost`. This is the main sign-in path; Entra accepts any port on localhost, so the client can listen on a random one.
3. Authentication → enable **Allow public client flows**. The app has no client secret, and this setting also enables device code sign-in for SSH sessions.
4. Note the **Application (client) ID** and **Directory (tenant) ID** from the Overview page. comrade asks for them the first time it runs and saves them in `~/.config/comrade/config.toml`; `COMRADE_CLIENT_ID` and `COMRADE_TENANT_ID` override the file. The tenant can also be given as your organization's domain.
5. Add the delegated Microsoft Graph permissions below, then sign in once to see whether consent goes through.

| Scope | Used for | Admin consent by default | Phase |
| --- | --- | --- | --- |
| `offline_access` | Refresh tokens | No | v1 |
| `User.Read` | Your own profile and user ID | No | v1 |
| `Chat.ReadWrite` | List chats, read messages, mark chats read and unread, subscribe to new messages | No | v1 |
| `ChatMessage.Send` | Send chat messages | No | v1 |
| `User.ReadBasic.All` | Names and photos of chat members; finding people to start a chat with | No | v1 |
| `Presence.ReadWrite` | Showing you as Available while comrade runs, and setting your status | No | Since Dec 10, 2026 |
| `Presence.Read.All` | Colleagues' presence | No | Later |
| `Channel.ReadBasic.All` | List channels in your teams | No | Later |
| `ChannelMessage.Send` | Post in channels | No | Later |
| `ChannelMessage.Read.All` | Read channel messages | **Yes** | Later |

A sign-in from before comrade asked for `Presence.ReadWrite` keeps working: renewals that Entra refuses for lack of consent (AADSTS65001) are retried without it, and comrade offers to sign in again to add it. `presence = false` in the config leaves it out of the sign-in altogether, for tenants that won't allow it.

Source: [Graph permissions reference](https://learn.microsoft.com/en-us/graph/permissions-reference). Reading channels needs an admin to approve `ChannelMessage.Read.All`, which is why channels are not in v1. Change-notification subscriptions for your chats need no extra scope; `Chat.ReadWrite` covers them.

### Tailscale Funnel

Graph delivers notifications only to a public HTTPS address. Funnel gives this machine one on your own tailnet, and Tailscale's servers pass the traffic along without being able to decrypt it ([Funnel](https://tailscale.com/kb/1223/funnel), [CLI reference](https://tailscale.com/kb/1311/tailscale-funnel)).

**comrade starts Funnel itself.** At startup it runs `tailscale funnel --https=443 --yes http://127.0.0.1:8787` in the foreground, as a child process, and stops it on exit. In foreground mode tailscaled ties the Funnel config to that process's connection and deletes it when the connection closes (`DeleteForegroundSession` in tailscaled), so the machine has a public address only while comrade runs, even after a crash. The child also gets `PR_SET_PDEATHSIG`, so it dies with comrade. If a `--bg` Funnel already forwards the port to comrade's listener, comrade uses it and starts nothing.

One-time setup:

1. In the Tailscale admin console, turn on MagicDNS and HTTPS certificates if they aren't on already.
2. Run `sudo tailscale set --operator=$USER` so comrade can change Funnel settings without `sudo`.
3. Approve Funnel for this machine: the first time comrade starts Funnel, Tailscale prints a link to approve it in the policy file, and comrade shows that link. You can also do it by hand with `tailscale funnel 8787` and Ctrl+C once it says "Available on the internet".
4. In the admin console, disable key expiry for this machine. By default Tailscale makes a device sign in again every 180 days, which would silently stop Funnel.

The public DNS name can take up to 10 minutes to appear the first time. If port 443 is already used by another Funnel or `tailscale serve` setup, set `funnel_port = 8443` in the config.

**Setup check:** `comrade check` signs in, reports which permissions were granted, and calls `GET /me` and `GET /me/chats`. "Need admin approval" means asking IT before going further. If Conditional Access blocks one of the two sign-in methods, note which; the client supports both. The subscription through Funnel is first tested in M3.

## Architecture

One Cargo workspace with three crates. `core` holds all Teams logic, including the small webhook listener that receives Graph's notifications; `tui` and `gui` only draw state and send commands.

```
        ┌───────────────────────────────┐
        │        Microsoft Graph        │
        └──────▲───────────────┬────────┘
    REST calls │               │ change notifications (HTTPS)
               │               ▼
               │       ┌──────────────────────┐
               │       │ Tailscale Funnel     │  Tailscale's server,
               │       │ server               │  can't decrypt
               │       └───────┬──────────────┘
               │               │ Tailscale tunnel
               │       ┌───────▼──────────────┐
               │       │ tailscaled           │  TLS ends here
               │       │ (your machine)       │
               │       └───────┬──────────────┘
               │               │ HTTP to 127.0.0.1:8787
┌──────────────┴───────────────▼──────────────────┐
│ core · own tokio thread                         │
│ auth · graph · push · sync · store (own thread) │
└───────────▲───────────────────────┬─────────────┘
    Command │ mpsc             mpsc │ Event
┌───────────┴───────────────────────▼─────────────┐
│ tui (ratatui)              gui (GPUI, M5)       │
└─────────────────────────────────────────────────┘
```

The keyring, the SQLite file and desktop notifications sit outside the program.

- **Threads:** the core runs as tasks on a tokio runtime. The TUI drives its own loop on that same runtime; the GUI starts the runtime on its own threads, which keeps GPUI's executor and tokio apart. `rusqlite` calls block, so the store gets its own thread and the async code talks to it over a channel.
- **Channels:** frontends send `Command`s and receive `Event`s over two tokio `mpsc` channels. Only one frontend runs at a time, so there's no need for `broadcast`, which silently drops events for a receiver that falls behind.
- **Later daemon:** derive `Serialize` and `Deserialize` on `Command` and `Event` so the core can move into a separate process without redesign.
- **Notification source:** the push module hands each raw notification body to one handler. Funnel delivers it to the local listener; the [Cloudflare Worker fallback](#fallback-cloudflare-worker-relay) would deliver it over a WebSocket instead. Nothing else changes between the two.

**Repository layout**

```
comrade/
├── Cargo.toml          # workspace: core, tui, gui
├── core/               # package comrade-core
│   ├── src/
│   │   ├── api.rs      # Api handle, Command, Event; the core task (M2)
│   │   ├── auth/       # browser.rs (PKCE), device.rs, secrets.rs (keyring / file), refresh
│   │   ├── graph/      # client.rs, models.rs (serde types), urls.rs, ids.rs
│   │   ├── push/       # webhook listener, subscription, funnel.rs, sleep handling (M3)
│   │   ├── sync.rs     # catch-up sync, per-chat fetches (M2)
│   │   ├── store.rs    # SQLite thread, migrations, chat list summaries
│   │   ├── html.rs     # message HTML to plain text and styled runs
│   │   ├── system_event.rs  # "Robin added Megan", "Call ended · 12 min"
│   │   ├── notify.rs   # desktop notifications over D-Bus
│   │   ├── open.rs     # opening links, and downloading images to open
│   │   ├── config.rs, paths.rs, lock.rs, timestamp.rs
│   └── tests/fixtures/ # saved Graph JSON
├── tui/src/           # package comrade-tui, binary comrade: main.rs (commands),
│                       # view.rs (state, input), keys.rs (key bindings),
│                       # draw.rs (drawing), images.rs (images in the
│                       # messages), watch.rs
├── packaging/arch/     # PKGBUILD for comrade-git
└── gui/src/           # package comrade-gui (M5): lib.rs (startup), backend.rs
                        # (core on tokio), model.rs (view rows), window.rs (views)
```

Packages are prefixed `comrade-`; a package called plain `core` would collide with Rust's built-in `core` crate, and Cargo warns about it.

**Core dependencies:** `tokio`, `reqwest` (rustls with the system's CA store), `serde` / `serde_json`, `keyring-core` with `zbus-secret-service-keyring-store`, `rusqlite` (bundled, with FTS5), `axum` (webhook listener, M3), `zbus` (logind sleep handling and desktop notifications, M3), `time` (RFC 3339 parsing), `html2text`, `webbrowser`, `sha2` / `base64` / `getrandom` (PKCE and random tokens), `percent-encoding` / `url`, `toml`, `thiserror`, `tracing`, `directories`. The OAuth flows are hand-written (about 300 lines) rather than the `oauth2` crate: Entra needs only two flows, and its quirks (scope on refresh, AADSTS errors) are easier to handle directly. The zbus-based keyring store is pure Rust, so building needs no libdbus headers, and it shares `zbus` with the sleep handling. Desktop notifications call `org.freedesktop.Notifications` directly through the same `zbus` rather than `notify-rust`, which would build a second zbus version. Tailscale's state comes from `tailscale status --json` and `tailscale funnel status --json`, and the single-instance lock uses `std::fs::File::try_lock`.

**Frontend dependencies:** `ratatui`, `crossterm`, `tui-textarea` and `arboard` for the TUI (for clipboard over SSH, fall back to the OSC 52 escape sequence); for the GUI, `gpui-pre` and `gpui-pre-platform` (weekly crates.io snapshots of Zed's GPUI) and `gpui-component`, pinned to exact versions. [prototypes/README.md](../prototypes/README.md) explains the choice of GPUI.

## Sign-in and token storage

- **Browser sign-in (default):** authorization code + PKCE. The client listens on `http://localhost:{random port}`, opens the browser, and exchanges the code.
- **Device code (SSH sessions):** used when `SSH_CONNECTION` is set or there is no display, or when forced with `--device-code`. Expect some tenants to block it: since February 2025 Microsoft has been rolling out a managed Conditional Access policy that blocks device code sign-in by default in tenants that haven't used it recently ([announcement](https://techcommunity.microsoft.com/blog/microsoft-entra-blog/new-microsoft-managed-policies-to-raise-your-identity-security-posture/4286758)). The sign-in mockups in `docs/PLAN/` show this screen; it is now the SSH path.
- **Refresh:** renew the access token a few minutes before it expires. Each refresh returns a new refresh token; save it to the keyring every time.
- **Storage:** the refresh token goes in the Secret Service keyring under the service name `comrade`, through `keyring-core`. The `keyring` crate is now a thin 4.x wrapper, and each storage backend is its own crate, so pick one explicitly. Without a Secret Service (an SSH session, a bare window manager), fall back to a file only you can read (`0600`) in the state directory, and say so at sign-in. The access token stays in memory.
- **One instance at a time:** a lock file in the state directory stops a second copy from renewing the subscription, syncing and notifying twice.

## Graph API surface

v1 needs these Graph v1.0 calls, all under `https://graph.microsoft.com/v1.0`. Call them with plain `reqwest` and hand-written serde structs rather than a generated SDK.

| Action | Request | Scope | Notes |
| --- | --- | --- | --- |
| Who am I | `GET /me` | `User.Read` | User ID and tenant ID, needed for mark-read and the subscription |
| List chats | `GET /me/chats?$expand=lastMessagePreview&$orderby=lastMessagePreview/createdDateTime desc&$top=50` | `Chat.ReadWrite` | Max 50 per page, descending only; follow `@odata.nextLink` |
| Get one chat | `GET /chats/{id}` | `Chat.ReadWrite` | For a chat ID first seen in a notification |
| Chat members | `GET /chats/{id}/members` | `Chat.ReadWrite` | Use this, not `$expand=members`, which caps at 25 members per chat |
| Message history | `GET /chats/{id}/messages?$top=50&$orderby=createdDateTime desc&$filter=createdDateTime lt {oldest}` | `Chat.ReadWrite` | Scroll-back paging; omit the filter for the newest page |
| New and edited messages | `GET /chats/{id}/messages?$orderby=lastModifiedDateTime desc&$filter=lastModifiedDateTime gt {cursor}` | `Chat.ReadWrite` | Run after a notification or during a catch-up sync, never on a timer; catches edits and deletions too |
| Send | `POST /chats/{id}/messages` | `ChatMessage.Send` | Body `{"body":{"contentType":"html","content":"…"}}` |
| Mark read | `POST /chats/{id}/markChatReadForUser` | `Chat.ReadWrite` | Body `{"user":{"id":…,"tenantId":…}}`, returns 204 |
| Mark unread | `POST /chats/{id}/markChatUnreadForUser` | `Chat.ReadWrite` | Same body, plus optional `lastMessageReadDateTime`; returns 204 |
| Subscribe | `POST /subscriptions` | `Chat.ReadWrite` | Resource `/users/{my-id}/chats/getAllMessages`; see [Push path](#push-path) |
| Renew | `PATCH /subscriptions/{id}` | `Chat.ReadWrite` | New `expirationDateTime` |
| Find old subscriptions | `GET /subscriptions` | `Chat.ReadWrite` | Delete leftovers from earlier runs; a duplicate subscription gets `409 Conflict` |
| Unsubscribe | `DELETE /subscriptions/{id}` | `Chat.ReadWrite` | On exit, before sleep, and when Tailscale goes down |
| Send with mentions or images | `POST /chats/{id}/messages` | `ChatMessage.Send` | `<at id="0">Name</at>` in the body and a `mentions` entry per tag; images as `hostedContents` (base64, at most 4 MB each) that the body's `<img src="../hostedContents/1/$value">` points at |
| Edit your message | `PATCH /chats/{id}/messages/{id}` | `Chat.ReadWrite` | New `body` and `mentions`; `204`. The body keeps the old one's `<attachment>` tags so quotes and files stay. Then `GET` the message to cache it |
| Delete your message, or bring it back | `POST /users/{my-id}/chats/{id}/messages/{id}/softDelete` (`undoSoftDelete`) | `Chat.ReadWrite` | No body; `204`. Only under `/users/{id}` |
| Find people | `GET /users?$search="displayName:rob" OR "mail:rob"&$select=id,displayName,mail,userPrincipalName` | `User.ReadBasic.All` | Needs `ConsistencyLevel: eventual`. Several words: each must start a word of the name. Asked once typing pauses for 300 ms, after the cached members who match |
| Start a chat | `POST /chats` | `Chat.ReadWrite` | `oneOnOne` for one other person (the existing chat comes back if there is one), `group` for more, each member `owner` bound as `users('{id}')`; not retried after a 503 |
| Your presence session | `POST /users/{my-id}/presence/setPresence`, `clearPresence` | `Presence.ReadWrite` | `sessionId` is the client ID; Available every 4 minutes while you're there (it fades after 5), Away every 50 while your desktop is idle or locked, each lasting an hour; cleared on exit and before sleep |
| Your status | `POST /users/{my-id}/presence/setUserPreferredPresence`, `clearUserPreferredPresence` | `Presence.ReadWrite` | Wins over every session; Teams keeps it a day (Busy, Do not disturb) or a week |

Sources: [list chats](https://learn.microsoft.com/en-us/graph/api/chat-list), [list messages](https://learn.microsoft.com/en-us/graph/api/chat-list-messages), [send message](https://learn.microsoft.com/en-us/graph/api/chat-post-messages), [mark chat read](https://learn.microsoft.com/en-us/graph/api/chat-markchatreadforuser), [mark chat unread](https://learn.microsoft.com/en-us/graph/api/chat-markchatunreadforuser), [chat message notifications](https://learn.microsoft.com/en-us/graph/teams-changenotifications-chatmessage), [webhook delivery](https://learn.microsoft.com/en-us/graph/change-notifications-delivery-webhooks).

**Details that affect the code**

- **No timed polling.** Microsoft allows checking a resource for changes only once per day; anything more frequent must use change notifications, and breaking the rule violates the Microsoft APIs Terms of Use ([polling requirements](https://learn.microsoft.com/en-us/graph/api/resources/teams-api-overview#polling-requirements)). Fetching when the user opens or refreshes something is allowed, and so is fetching in response to a notification.
- **Unread state:** each chat carries a read marker with `lastMessageReadDateTime`. A chat is unread when its preview's `createdDateTime` is newer, ignoring messages you sent and system events. Graph gives no unread count: count cached messages newer than the marker, and show "50+" beyond the backfilled window. Microsoft's own examples name the field both `viewpoint` and `chatViewpoint`, so deserialize with `#[serde(alias = "chatViewpoint")]`.
- **Timestamps:** parse every timestamp and store milliseconds since the epoch. Graph varies fractional-second precision even within one message (`"…18:19:52Z"` next to `"…18:19:52.105Z"`), so comparing them as strings gives wrong answers.
- **Message bodies are HTML.** Store the raw HTML, and a plain-text rendering (`html2text`) for search. For display, map `html2text`'s rich annotations to ratatui styles so code blocks, bold text and links look like the mockups. Mentions arrive as `<at id="0">Name</at>` tags.
- **Senders:** `from` is null for system events (member added, chat renamed, call ended) and holds `application` instead of `user` for bots. Model it as an enum, and show system events as dim one-line entries.
- **Attachments, cards and inline images:** show placeholders such as `[file: report.pdf]` or `[card]`. Inline images point at `hostedContents` URLs that need the access token to fetch; both frontends draw them (the terminal through ratatui-image) and fall back to `[image]`.
- **Message filters only apply** when `$orderby` and `$filter` use the same property; otherwise Graph silently ignores the filter. Add a unit test that builds each URL.
- **Rate limits:** listing chats is limited to 1 request per second per user, and reading or posting messages to 1 per second per chat ([Teams service limits](https://learn.microsoft.com/en-us/graph/throttling-limits)). Notifications are debounced per chat, so a burst of messages costs one fetch, and the first-run backfill fetches at most 4 chats at a time.
- **Unknown fields:** don't use `deny_unknown_fields`; Graph adds properties over time.

## Sync strategy and cache

Graph sends a notification for every new, edited or deleted message in your chats, and the client fetches only what changed. The notifications reach comrade's own listener through Tailscale Funnel. The only calls to Graph on a timer are the subscription renewals.

### Push path

1. **Check Tailscale:** run `tailscale status --json`. It must report `BackendState` as `Running`; the public address is `https://` plus `Self.DNSName` without the trailing dot.
2. **Listen and start Funnel:** start the webhook listener on `127.0.0.1:8787`. If `tailscale funnel status --json` doesn't already show Funnel forwarding to it, start `tailscale funnel --https={funnel_port} --yes http://127.0.0.1:8787` as a foreground child (see [Prerequisites](#tailscale-funnel)). Show any approval link it prints; if it exits, show its error and treat push as down.
3. **Warm up:** request comrade's own public address once, so Tailscale has its certificate before Graph's 10-second setup check.
4. **Clean up:** list subscriptions with `GET /subscriptions` and delete any left over from an earlier run. Graph rejects a duplicate with `409 Conflict`.
5. **Subscribe:** create one subscription with a fresh random path and `clientState`. If Graph's setup check fails, retry with backoff.

   ```json
   {
     "changeType": "created,updated,deleted",
     "resource": "/users/{my-id}/chats/getAllMessages",
     "notificationUrl": "https://{machine}.{tailnet}.ts.net/graph/{random path}",
     "lifecycleNotificationUrl": "https://{machine}.{tailnet}.ts.net/graph/{random path}",
     "includeResourceData": false,
     "clientState": "{random}",
     "expirationDateTime": "{now + 60 minutes}"
   }
   ```

   Without resource data there is no encryption certificate to manage, and notifications carry only chat and message IDs. A Teams subscription longer than one hour requires a lifecycle URL; any expiry under 45 minutes is raised to 45 ([subscription lifetime](https://learn.microsoft.com/en-us/graph/api/resources/subscription#subscription-lifetime)).
6. **Catch up:** run a catch-up sync to cover the time the app was closed.
7. **Handle notifications:** see [Webhook listener](#webhook-listener). Each valid notification marks its chat dirty; after a 500 ms debounce, fetch that chat's messages modified since its cursor.
8. **New chats:** a chat ID the store doesn't know means a new chat. Fetch it with `GET /chats/{id}` and its members.
9. **Renew:** every 45 minutes with `PATCH /subscriptions/{id}`, which also renews the authorization Graph holds for the subscription.
10. **Lifecycle notifications:** on `reauthorizationRequired`, renew at once. On `subscriptionRemoved`, create a new subscription and run a catch-up sync. On `missed`, run a catch-up sync.
11. **Sleep:** hold a logind "delay" inhibitor lock. On `PrepareForSleep(true)`, delete the subscription and release the lock; logind waits at most 5 seconds by default (`InhibitDelayMaxSec`). On resume, take the lock again, repeat steps 1 and 3–6, and start over from a fresh subscription. Without this, deliveries fail while the laptop sleeps, and if they time out, Graph treats the address as slow and delays new notifications by 10 minutes for a while.
12. **Tailscale goes down:** check `tailscale status --json` once a minute (a local call, not Graph), and watch the Funnel child. If Tailscale stops running or the child exits, delete the subscription and show that push is down; when it's back, restart the child and repeat steps 1–6.
13. **Exit:** on a clean exit, delete the subscription, then stop the Funnel child, which removes the public address. After a crash, tailscaled drops the foreground Funnel config when the child dies, Graph's deliveries fail until the subscription expires, and the next start cleans it up.

Graph documents average delivery latency under 10 seconds for chat messages, with a maximum of one minute ([latency](https://learn.microsoft.com/en-us/graph/api/resources/subscription#latency)).

### Webhook listener

A small `axum` server in the core, bound to `127.0.0.1:8787` only, so nothing else on your network can reach it; only Funnel forwards to it.

- **`POST /graph/{path}`** for the current subscription's random path only:
  - If the request has a `validationToken` query parameter, reply `200` with `Content-Type: text/plain` and the URL-decoded token. Graph waits up to 10 seconds.
  - Otherwise check that every notification's `subscriptionId` and `clientState` match, reply `202` at once (Graph expects an answer within 3 seconds and throttles slow endpoints), then queue the chat IDs.
- **Everything else** gets `404`. Machine names with Funnel certificates appear in public certificate logs, so expect random requests.
- **Untrusted input:** cap request bodies (256 KB is plenty), take only the chat and message IDs from a notification, check them against the expected format, URL-encode them in Graph requests, and never display anything from the notification itself.
- **What Tailscale sees:** that Microsoft sends requests to your machine, when, and how large they are; not the chat or message IDs, which stay on your machine.

### Catch-up sync

A catch-up sync runs at startup, after resume, after Tailscale comes back, after a subscription is recreated, on a `missed` notification, and when the user presses refresh. All of these are triggered by events or by the user, which the polling rules allow.

1. Render everything from SQLite immediately.
2. Fetch the first page of `/me/chats` with `lastMessagePreview`, and update read markers.
3. For each chat whose preview is newer than the stored one, fetch messages modified since that chat's cursor.

Opening a chat refreshes it too, which picks up edits to older messages. When you read a chat, call `markChatReadForUser` so the official clients and your phone agree; "mark unread" calls `markChatUnreadForUser`. Read state you set on another device doesn't produce a message notification, so it shows up at the next catch-up sync or when you open the chat.

### Failure handling

- **429 or 503:** wait for the `Retry-After` header if present; otherwise exponential backoff with jitter, capped at 5 minutes.
- **401:** refresh the access token once and retry. If the refresh fails, emit `AuthRequired` and let the UI start a new sign-in.
- **Tailscale down or Funnel off:** the status bar shows that push is down, and the user can refresh by hand. There is no timed polling to fall back on.
- **Network down:** keep the UI working from the cache and show an offline marker.

**First run backfill:** the newest 50 messages for each of the 50 most recent chats, 4 chats at a time. Older history loads when you scroll up.

### SQLite schema (v1)

```sql
CREATE TABLE chats (
  id TEXT PRIMARY KEY,
  chat_type TEXT NOT NULL,          -- oneOnOne | group | meeting
  topic TEXT,
  last_message_at INTEGER,          -- epoch ms, from lastMessagePreview
  last_read_at INTEGER,             -- epoch ms, from viewpoint.lastMessageReadDateTime
  msg_cursor INTEGER                -- epoch ms, highest lastModifiedDateTime stored
);
CREATE TABLE users (id TEXT PRIMARY KEY, display_name TEXT, email TEXT);
CREATE TABLE members (chat_id TEXT, user_id TEXT, PRIMARY KEY (chat_id, user_id));
CREATE TABLE messages (
  pk INTEGER PRIMARY KEY,           -- stable rowid for the FTS index
  chat_id TEXT NOT NULL,
  id TEXT NOT NULL,
  message_type TEXT NOT NULL,       -- message | systemEventMessage | ...
  from_kind TEXT,                   -- user | application | NULL for system events
  from_id TEXT,
  from_name TEXT,
  created_at INTEGER NOT NULL,      -- epoch ms
  modified_at INTEGER NOT NULL,     -- epoch ms
  deleted_at INTEGER,               -- epoch ms
  edited_at INTEGER,                -- epoch ms of the last text edit (v2; modified_at also moves for reactions)
  reply_to_id TEXT,
  body_html TEXT,                   -- always HTML; plain-text bodies are escaped
  body_text TEXT,                   -- for search, with [file: name] placeholders
  attachments TEXT,                 -- JSON: [{kind: file|card|quote|other, name, url}]
  event_detail TEXT,                -- JSON, system events only
  mentions TEXT,                    -- JSON (v3): [{id, user_id, everyone}], who each <at id> mentions
  UNIQUE (chat_id, id)
);
CREATE INDEX messages_by_time ON messages (chat_id, created_at);
CREATE VIRTUAL TABLE messages_fts USING fts5(
  body_text, content='messages', content_rowid='pk'
);
CREATE TRIGGER messages_ai AFTER INSERT ON messages BEGIN
  INSERT INTO messages_fts(rowid, body_text) VALUES (new.pk, new.body_text);
END;
CREATE TRIGGER messages_ad AFTER DELETE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, body_text)
    VALUES ('delete', old.pk, old.body_text);
END;
CREATE TRIGGER messages_au AFTER UPDATE ON messages BEGIN
  INSERT INTO messages_fts(messages_fts, rowid, body_text)
    VALUES ('delete', old.pk, old.body_text);
  INSERT INTO messages_fts(rowid, body_text) VALUES (new.pk, new.body_text);
END;
CREATE TABLE kv (key TEXT PRIMARY KEY, value TEXT);  -- schema version, my user id, tenant id
```

- **Upsert only:** write messages with `INSERT … ON CONFLICT (chat_id, id) DO UPDATE`, never `INSERT OR REPLACE`. REPLACE gives the row a new `pk` and skips the delete trigger unless `recursive_triggers` is on, which leaves stale entries in the search index.
- **Explicit `pk`:** without an `INTEGER PRIMARY KEY`, `VACUUM` can renumber rows and break the index's references.
- **Deleted messages** keep their row, with `deleted_at` set and an empty body.
- **No going back:** the upsert only applies when the incoming `modified_at` is at least the stored one, so a stale page can't undo an edit. Each chat's `msg_cursor` only moves forward.
- **Migrations:** `PRAGMA user_version` counts applied migrations; a cache written by a newer comrade is refused rather than damaged.
- **Tokens** are not stored here; see [Sign-in and token storage](#sign-in-and-token-storage).

## Milestones

Five milestones, each ending at a gate you can check; M3 is the first version you can use day to day. The separate M0 spike was dropped: `comrade check` in M1 covers sign-in and Graph access, and the subscription through Funnel is first tested in M3.

| Milestone | Gate |
| --- | --- |
| M1 Core: auth and store | `comrade check` signs in and `/me/chats` returns 200; a second `comrade check` doesn't ask you to sign in; unit tests pass |
| M2 Read-only TUI | Browse chats and history from the cache, including offline |
| M3 Push and send | New messages show up within seconds with no timed polling, also after the laptop wakes from sleep, and you can reply |
| M4 Daily-driver polish | Search, mentions and mark unread work; installed from the PKGBUILD |
| M5 GPUI frontend | The same features in a desktop window |

If `comrade check` shows the tenant blocks consent, or M3 shows it blocks the subscription, stop and talk to IT.

The mockups in `docs/PLAN/` predate the switch to push and the new name. The sign-in screens lead with device code, the GUI status bar says "Polling every 10 s", group chats are marked with `#`, and the window titles say teams-rs.

**M1 Core: auth and store**

- [x] Register the app and add the v1 scopes; run `comrade check` on the machine and network you'll use day to day. Result (Dec 8, 2026): browser sign-in works, all v1 permissions granted, and a second `comrade check` renewed the stored sign-in without asking. Device code not tried yet
- [x] Workspace with `comrade-core` and `comrade-tui` packages; config at `~/.config/comrade/config.toml` (client ID, tenant ID, listener port, Funnel port); the first run asks for the IDs and checks them, `comrade init` changes them, and `COMRADE_CLIENT_ID` / `COMRADE_TENANT_ID` override them
- [x] `auth`: PKCE with the localhost redirect (IPv4 and IPv6 loopback), device code for SSH sessions, refresh five minutes before expiry and serialized so a refresh token is never spent twice, rotated refresh token saved each time, keyring with `0600` file fallback, access token in memory, hints for common AADSTS errors
- [x] Test that sign-in survives a restart: automated for the file store; for the keyring, `cargo test -p comrade-core -- --ignored keyring` on the desktop, and the gate's second `comrade check`
- [x] Single-instance lock
- [x] `graph`: client with auth header injection, 401 retry, 429 and 503 backoff with `Retry-After`; serde models for chat, member and message, covering null and application senders and system events
- [x] `store`: own thread, SQLite migrations for the v1 schema, upsert-only writes
- [x] Unit tests: URL building; model parsing against saved JSON fixtures; timestamp parsing; search index still correct after edit, delete and `VACUUM`; token refresh and device code against a local test server

**M2 Read-only TUI**

- [x] `Api` handle; `Command` / `Event` enums over two `mpsc` channels; fetches run four chats at a time, never two for the same chat
- [x] Catch-up sync at startup, on a refresh key and when push asks for one
- [x] Chat list sorted by last message, with unread markers and counts computed locally; group chats marked `◆`, meeting chats `▷`
- [x] Message view: rich HTML rendering (bold, italics, links, code, mentions, emoji, lists), sender names grouped per run of messages, day separators, timestamps, system events in words, attachment placeholders, edited and deleted markers
- [x] Scroll up to load older pages, from the cache first and then from Graph
- [x] Tests: store summaries and unread counts, HTML rendering, system event text, the `Api` against a fake Graph, and the drawn view
- [ ] Try it for real: browse, scroll back, quit and reopen offline

**M3 Push and send**

Live updates were built before M2, since the subscription was the last open question about the tenant.

- [x] `push`: Tailscale check, Funnel started as a foreground child (or an existing `--bg` Funnel reused), webhook listener, certificate warm-up, subscription with retry, renewal every 45 minutes (sooner if Graph grants less), lifecycle notifications
- [x] Sleep handling through logind, and the once-a-minute Tailscale check; both start over and ask for a catch-up sync (the sync itself comes with M2)
- [x] Debounced per-chat fetch on notifications; fetch new chats on first sight
- [x] Unit tests for the listener: validation reply, wrong path, wrong `clientState`, oversized body, malformed IDs; end-to-end tests with a fake `tailscale` and a fake Graph
- [x] `comrade watch` prints new messages as they arrive, until the chat view takes over
- [x] Try it for real: the tenant accepts the subscription, Graph validates the Funnel address, and a message from a colleague arrived in `comrade watch` (Dec 8, 2026). Messages in your "chat with yourself" send no notification
- [ ] Try it after the laptop wakes from sleep
- [x] Compose box with `ratatui-textarea` (the maintained successor of `tui-textarea`); send as HTML with escaped text and `<br>` for newlines. Sends go out one at a time in order, and are retried only on 429: after a 503 or 504 the message may already be posted. Drafts stay with their chat; a failed send goes back into the box
- [x] Mark chat read when opened, and when new messages arrive while you're looking at the chat
- [x] Desktop notifications for new messages from others that arrive live (not catch-up syncs, edits or reactions), unless you're looking at that chat; one per chat, replaced by newer messages and closed when you look; `notifications = false` turns them off
- [x] Status bar: live, connecting, push down, sleeping, sync progress, sync failed (offline shows as a failed sync)

**M4 Daily-driver polish**

- [x] Full-text search over cached messages (FTS5): `/` opens a search pane in place of the chat list, results come newest first with the matches highlighted, and Enter shows the hit in its chat with five messages of context above it
- [x] Highlight @mentions of you; unread count in the window title. Mentions of you (or `@everyone`) are drawn highlighted, unread ones put `@` in the chat list and "mentioned you" in the desktop notification, and the terminal title reads "(3) comrade" while three chats have unread messages
- [x] Mark unread, synced through `markChatUnreadForUser`: `u` in the chat list toggles read and unread; in the messages it marks the chat unread and goes back to the list. The newest message from someone else becomes unread, as in the official clients
- [x] Keybindings in the config file: `[keys]`, `[keys.compose]`, `[keys.search]` and `[keys.links]` map actions to keys, replacing the defaults; the hints follow them, and mistakes stop comrade with a message before the TUI starts. `comrade init` now changes only the IDs in an existing config file, keeping your other settings
- [x] Package as an AUR `-git` PKGBUILD for yourself, with the Funnel setup steps in the README: `packaging/arch/PKGBUILD` builds `comrade-git` from this checkout until there is a public repository. makepkg's LTO flags broke the link on Arch (GCC bytecode in the bundled SQLite that rust-lld can't read), so it builds with `!lto`; checked by running its steps with Arch's build flags on Debian, which has no makepkg. Release builds use Rust's own fat LTO instead (21.4 → 16.8 MB stripped). Switching rustls from aws-lc to ring would save 2 MB more, but rustls 0.23.48 deprecated ring for lacking post-quantum key exchange, so it stays on aws-lc
- [x] Links: drawn with their site after them ("the PR (github.com)"), bare addresses linked too, and sent to the terminal as OSC 8 hyperlinks (each cell carries the codes, with its real width for ratatui's diff), so foot, kitty, herdr and others make them clickable. `o` lists the open chat's links, shared files and images; Enter opens a link or file in the browser, and downloads an image from `hostedContents` (with the token, only to Graph's own origin) into `~/.cache/comrade/images/` and opens it with `xdg-open`. Only `http`, `https` and `mailto` links, and only PNG, JPEG, GIF, WebP and BMP images (checked by their bytes), are opened
- [ ] Try links for real: clicking in foot and in herdr, foot's Ctrl+Shift+O, and opening a pasted screenshot from `o`

**M5 GPUI frontend**

- [x] Choose the toolkit by measuring: iced, Slint, zgui and GPUI prototypes on the real core and a 1500-message chat (memory, scroll CPU, GPU busy). GPUI won: the least memory of the GPU renderers, flat with chat length, and styled text runs, which Slint lacks. See [prototypes/README.md](../prototypes/README.md)
- [x] `comrade-gui` crate with GPUI and gpui-component pinned: `gpui-pre =0.3.16` (Zed's main, 2026-12-07) and `gpui-component =0.13.0`, with `Cargo.lock` committed. Zed's main follows the newest stable Rust, so the GUI needs Rust 1.100 (`std::mem::DropGuard`) while the core and the TUI still build with 1.89. `cargo build` still builds only the core and the TUI; the GUI is `-p comrade-gui`, and the PKGBUILD doesn't test or package it yet
- [x] Bridge core events into GPUI: the core runs on a 2-thread tokio runtime; a task there turns `Event`s into view rows (chat rows, message paragraphs, cached per message) and sends them over a channel read in `cx.spawn_in`, which applies only the newest chat list and messages of each batch. Startup (config, lock, sign-in in the browser with the address shown, store, push) runs there too, with a "Try again" screen when it fails. Ctrl+Q, closing the window and SIGTERM shut the core down cleanly
- [x] Chat list, message view and compose box: a `uniform_list` of chats (badges, mentions, bold unread), gpui-component's `MessageScroller` for the messages (stays at the bottom, keeps its place when rows change, loads older ones at the top, a button back to the newest) with styled runs for bold, italic, code, strike, mentions and clickable links, and its auto-growing `Textarea` (Enter sends, Shift+Enter new line, drafts per chat, a failed send goes back in the box). Mark read, notifications, the window title count, and push, sync and error status as in the TUI. `cargo run -p comrade-gui --example demo` runs it offline on generated chats
- [x] `Event::SignedOut` from the core, so each frontend says what to do: the TUI to run `comrade login`, the GUI to reopen and sign in
- [ ] Try it for real: sign in, live updates, notifications and links on the desktop it's meant for (only checked under Xvfb so far)
- [x] Mark unread and key bindings: right-click a chat for "Mark as unread" or "Mark as read", or Ctrl+U for the open chat, which then stays unread while you look at it until you open it again or write in it (the terminal steps back to the list instead). The window's keys are their own table, `[keys.gui]`, as the terminal's defaults are plain letters that would type in a compose box that nearly always has focus: quit, refresh, next and previous chat (Alt+↓/↑, Ctrl+PgDn/PgUp) and mark unread, written as in the terminal's tables and checked the same way. They're matched in a key-down listener on the window rather than bound in GPUI's keymap, so the compose box keeps the keys it uses, and so a corrected config applies on "Try again" (GPUI can't unbind a key); a mistake stops startup with the error on the window
- [x] Quote replies: the core keeps what a reply quotes (the `messageReference` attachment's JSON: the quoted message's id, sender and preview) and sends a reply through `replyWithQuote` (v1.0, `ChatMessage.Send`, which comrade already asks for) when `Command::Send` names a message to quote. Replies cached before this have no quote kept, so the core takes it from the quoted message if that's cached (its id is in the body's `<attachment id>`). Both frontends draw a reply's quote above its text; in the window you point at a message and click Reply (or right-click it), the quote waits above the compose box until you send (back with the text if sending fails), × or Esc drops it, and clicking a quote in a message scrolls to that message and lights it up, when it's loaded. The terminal can't reply with a quote yet: it has no way to pick a message
- [x] Reactions and importance: the core keeps each message's `reactions` (old clients' `like`, `heart`… as their emoji, custom ones by name) and `importance`, and sends each message's reactions by emoji with who made them; Graph usually leaves out reactors' names, so they come from the cache's users. Both frontends show them: the terminal a red IMPORTANT! or URGENT! line above the message and "👍 2  🎉 1" under it, the window the label next to the time and a pill per emoji with the names on hover, yours on a wash of the accent; urgent notifications start with "Urgent:". Schema v4 adds the columns, and chats already cached fetch their newest page once more on their next fetch, as only changes are fetched after the first time (that also fills in quotes in recent replies)
- [ ] Search, and the list of links and images
- [x] Images in messages: the core keeps each `<img>`'s address and the size Teams gave it, and `Command::FetchImage` downloads it into the image cache (Teams' own with the token, Giphy's GIFs without; other sites refused) four at a time. The window asks only for images on screen, reserves their space from that size so nothing jumps, decodes and scales them down to their shown size off the UI thread (GIFs and WebPs keep their animation up to 12 MB), keeps at most 64 MB decoded, longest unseen let go first and freed from the GPU's atlas too, and opens one full size on a click. Images without alt text now show as `[image]` in the TUI too
- [x] Images in the terminal: ratatui-image 12 (without chafa, which would need the C library) draws them with kitty's protocol, iTerm2's, sixels or half blocks, whichever the terminal answers to when comrade asks at startup (before keys are read, as the answer comes on stdin; the Linux console gets none). An image takes rows of its own, as many as the size Teams gave it needs in the terminal's font, scaled down to at most 20 rows and the messages' width; without a size it's one `[image]` line until it's decoded, then laid out again. Only images on screen are fetched (`Command::FetchImage`, as for the window); each is decoded and encoded for its cells on a blocking thread, and again when the window's width changes. At most 16 are kept encoded, longest unseen first to go. `SlicedImage` draws the rows that are on screen, so one half scrolled off is cut at the pane's edge. An image that can't be fetched or decoded collapses to `[image]`. `terminal_images = false` turns it off
- [x] Mouse in the terminal: clicks and the wheel are reported (modes 1000 and 1006 only, so moving the mouse sends nothing), and each draw records where the panes, list rows, message lines and compose box went. A click opens a chat, shows a search hit, opens a link or an image (comrade does it, as the terminal no longer sees plain clicks on OSC 8 links; you stay where you were) or moves the focus to the messages or the compose box; one beside the list of links closes it. The wheel scrolls the messages three lines a step and moves through the chat list, the results and the list of links. Shift selects text as usual in most terminals. A panic turns the reporting off along with ratatui's own restore; `mouse = false` leaves the mouse to the terminal
- [x] Selecting text in the terminal: the reporting moved to mode 1002, so moves are reported while a button is down (and still not otherwise). A drag that starts on the message lines selects, kept as rendered line and column (`draw::Selection`) so it stays on its text as the view scrolls; when the lines are rendered again at the same width, each end keeps its place in its message, so new messages, older ones loading above and a picked message's bar leave it where it was, and a new width drops it. Dragging past the top or bottom scrolls a line each move, and spots off the lines are clamped to the first line's start or the last one's end. A selection takes only text, so the chat list, the empty gutter and space after a line stay out; it's drawn reversed, and copied as a line per row with the gutter's indent gone (times and names stay), a day's heading without its rule, and an image's rows as one "[image]". Soft wraps stay line breaks, as html2text doesn't say which they are. Letting go copies it: `wl-copy` or `xclip`, clipboard then primary selection, off the UI thread; with neither, no display, or one that fails, comrade writes OSC 52 to the terminal instead. Clicks on the message lines now act when the button comes up and only if it didn't drag, so a drag can start on a link; any click clears the selection
- [x] Reacting: `Command::React` adds your reaction to a message or takes it away, through `setReaction`/`unsetReaction` (v1.0, `ChatMessage.Send`, which comrade already asks for). The cache changes first, so it shows at once, and changes back with an error if Graph refuses; Teams' change notification brings the rest. Taking away a reaction an old client made retries with its old name (`like` for 👍), as the cache keeps those as emoji. Custom reactions, kept by name, can't be sent back. Both frontends offer Teams' six (`QUICK_REACTIONS`), and clicking a reaction under a message adds yours or takes it away. The window has them next to Reply when you point at a message and in its right-click menu, ticked when yours, in the colour emoji font: GPUI takes each character from the first font that has it and an emoji font can't come first, so they're set in a font without emoji of its own (DejaVu Sans has black and white ones) with fontconfig's emoji font as the fallback. The terminal picks a message with `e` or `+` (or a right-click): a bar beside it, the six numbered on a line under the messages, ↑↓ for another message and 1–6 to react; `[keys.pick]` binds the rest
- [x] Select and copy message text: each paragraph is a `MessageText` element (gui/src/text.rs), styled runs that take part in gpui-base's window selection, which gpui-component's `Root` already draws and copies on Ctrl+C (the compose box hands Ctrl+C on when nothing in it is selected). A drag selects across messages, a double click a word, a triple click a paragraph, and a click on a link still opens it while a drag from one selects. The selection also goes to the primary selection for a middle click, read two frames after the mouse comes up, as a paragraph works out its selected text only in the frame after the selection reaches it. It covers what's on screen: gpui-base drops a selection once a paragraph at either end of it is no longer drawn, and the message list draws only the rows on screen, so scrolling clears it and a drag past the edge doesn't scroll. Selecting across a scroll would need the whole list to be one selection participant
- [ ] Package it

**What people would miss** (Dec 10, 2026)

Five things a day with comrade instead of Teams would run into first, in both frontends.

- [x] Editing and deleting your messages: `Command::Edit` goes through the outbox with sends, as a `PATCH` of the body and mentions that keeps the old body's `<attachment>` tags (quotes and files stay), then a `GET` to cache it; `Event::Sent` answers it, so a failed edit goes back into the box. `edit_draft` turns a message into compose-box text with `@Name` mentions, joining newer Teams' one-`<at>`-per-word mentions into one. Messages with images can't be edited (the edit would lose them), and formatting becomes plain text. `Command::Delete` soft-deletes and shows it at once (keeping `modified_at`, so Teams' version replaces it); `Command::Undelete` brings it back. In the terminal, the message picker (`e`) gained `r` reply (the terminal can reply with a quote now), `e` edit and `d` delete (asks first; brings back a deleted one), and ↑ in an empty box edits your newest message. The window has Edit and Delete next to Reply and in the right-click menu, an "Editing your message" bar like the reply's, ↑ in an empty box, and "You deleted this message" with Undo
- [x] Writing @mentions: `@Name` in the text for a person in `mentions` becomes `<at id="n">Name</at>` with its `mentions` entry; the longest name wins, and an `@` inside a word is left alone. `ChatMessages.members` lists who can be mentioned. Both frontends list matching members as you type `@`; the window catches ↑↓, Enter, Tab and Esc for the list with `intercept_keystrokes` before the compose box sees them
- [x] Pasting images: `Command::Send` takes `pictures` (PNG, JPEG or GIF, at most 4 MB each), sent as `hostedContents` and shown at most 500 by 400. The terminal reads the clipboard with `wl-paste` or `xclip` (Ctrl+V), converting other types to PNG and large ones to JPEG. The window takes pasted images, dropped files and a file picker (+), checks them with the `image` crate, and shows thumbnails above the box; a failed send puts back the text and pictures
- [x] Starting chats: `Command::FindPeople` answers at once from cached members, then from `GET /users?$search` once typing pauses; `Command::StartChat` creates a one-on-one or group chat (or finds the one-on-one), caches it with its members and answers with `Event::ChatStarted`. The terminal's `n` opens a people picker in the chat list's place; the window's New chat (Ctrl+N, `[keys.gui] new_chat`) puts one in the messages' place, with chips for the people picked and a name for a group chat
- [x] Presence: `core/src/presence.rs` keeps comrade's presence session (Available, or Away while logind says the desktop is idle or locked), ends it on exit and before sleep (its own logind delay lock), and sets or clears your chosen status, kept in the cache as long as Teams keeps it. It needs `Presence.ReadWrite`: older sign-ins renew without it, and `Command::SignIn` signs in again from inside either frontend (`Event::SignInPrompt`, `Event::SignedIn`). The terminal shows it in the status bar, and `S` chooses a status or signs in again; the window shows a coloured dot at the foot of the chat list, with a menu, and offers "Sign in again" when signed out instead of asking you to reopen it
- [ ] Try them for real: edit, delete and undo, a mention notifying someone, a pasted screenshot from both clipboards, starting a one-on-one and a group chat, and colleagues seeing you Available, Away when locked, then Offline after quitting

## Risks and open questions

The biggest risk is tenant policy, not code, so `comrade check` comes first.

| Risk | Effect | Mitigation |
| --- | --- | --- |
| Tenant requires admin approval for the scopes | Project blocked | Ask IT early; the app only reads and sends your own chats |
| Users can't register apps | Can't start | Ask IT to create the registration or grant the Application Developer role |
| Conditional Access blocks device code sign-in | No sign-in from SSH sessions | Browser sign-in (PKCE) is the default; device code is only for SSH |
| Conditional Access requires a compliant or managed device | A custom client on Linux may not pass | `comrade check` on the real machine; if it fails, talk to IT |
| Conditional Access sign-in frequency policy | Forced re-login every N hours | Nothing client-side; surface `AuthRequired` cleanly |
| Tenant or Graph refuses the subscription | No live updates | Tested: accepted (Dec 8, 2026) |
| Your "chat with yourself" sends no notifications | Notes to self don't appear live | Refresh that chat on catch-up sync and when you open it |
| Tailscale down, signed out or Funnel off | No live updates | comrade starts Funnel itself and watches the child; once-a-minute local check; status bar shows it; catch-up sync when it's back; key expiry disabled for this machine |
| Laptop sleep | Failed deliveries; Graph may delay notifications by 10 minutes | Delete the subscription before sleep, recreate it after resume |
| First certificate slower than Graph's 10-second check | Subscription fails on first run | Warm up the certificate first; retry with backoff |
| Your machine has a public HTTPS address | Random requests from the internet | Only while comrade runs (foreground Funnel); listener bound to localhost, one random path per subscription, small body limit, strict parsing |
| Using comrade on two machines at once | Graph allows one subscription per app for the same chats, so the last machine started takes over | One machine at a time, or switch to the [Worker fallback](#fallback-cloudflare-worker-relay), which serves several machines from one subscription |
| Missed notifications | Gaps in the cache | Catch-up sync after resume, Tailscale reconnects, recreated subscriptions and `missed` notifications |
| Read state from other devices isn't pushed | Unread markers lag | Refreshed on catch-up sync and when you open a chat |
| Notification latency | Graph averages under 10 s for chat messages, at most 1 minute | Accept it |
| HTML message bodies | Lossy rendering in the TUI | Keep raw HTML; GPUI can render more later |
| GPUI API churn | Breakage on update | Pin `gpui-pre` and `gpui-component` to exact versions and update them together; commit `Cargo.lock` |
| Company policy on unofficial clients | Disallowed tool | Confirm with IT. The app uses your own registration, delegated scopes and Microsoft's documented change-notification route; notification IDs stay on your machine, and Tailscale only passes along encrypted traffic. Mention that the machine has a public HTTPS address through Funnel |
| Your presence while using only this client | Colleagues see you as Away or Offline | comrade keeps its own presence session (Available, or Away while the desktop is idle or locked) and sets your chosen status; needs `Presence.ReadWrite` |
| A tenant that won't allow `Presence.ReadWrite` | Signing in asks for it, and fails | `presence = false` leaves it out of the sign-in |

**Open questions**

- [x] Does the tenant allow consent for `Chat.ReadWrite` and `ChatMessage.Send`? Yes: all v1 permissions were granted (Dec 8, 2026)
- [ ] Which sign-in methods does the tenant allow? Browser (PKCE) works; device code not tried yet (`comrade login --device-code`)
- [ ] Will you run comrade on more than one machine at the same time? If so, the Worker fallback fits better.
- [ ] Should a daemon keep the subscription alive so notifications work with no UI open? Not for v1; `Command` and `Event` are serializable, so the core can move out later.

## Fallback: Cloudflare Worker relay

Use this instead of Funnel if Funnel doesn't work out in M3, if IT objects to the machine having a public address, or if you want comrade on several machines at once. The Worker receives Graph's notifications at `https://comrade-relay.<account>.workers.dev/graph/{route}` and forwards them over a WebSocket that comrade keeps open, with a `ping` every 30 seconds. One Durable Object holds that connection, because a plain Worker can't keep a WebSocket open between requests. It runs on the Workers Free plan. On comrade's side, the WebSocket client (`tokio-tungstenite`) replaces the listener, the Tailscale check and the sleep handling; the notification handler stays the same.

**Trade-offs against Funnel:**

- **Cloudflare sees the IDs:** chat IDs (a 1:1 chat ID contains both people's Entra user IDs), message IDs (send times in milliseconds), change types, your tenant ID and `clientState`. It never sees message text or your tokens. Colleagues' user IDs plus timestamps are likely personal data under GDPR, so decide with IT whether to use a personal or a company Cloudflare account.
- **No sleep problem:** the Worker always answers Graph at once, so Graph never treats the address as slow.
- **Several machines:** one subscription can serve every connected machine.

**Before relying on it:**

- [ ] Accept one WebSocket at a time, closing the old one when a new one connects, so a stolen secret shows up as your client being kicked
- [ ] Passkey or two-factor sign-in on the Cloudflare account; keep Worker logging off
- [ ] Keep `ROUTE` and `SECRET` in the keyring; rotate them with `wrangler secret put`

`relay/src/index.ts` (checked locally with `wrangler dev`: setup check, 401 without the secret, ping/pong, and forwarding):

```ts
import { DurableObject } from "cloudflare:workers";

interface Env {
  RELAY: DurableObjectNamespace<Relay>;
  ROUTE: string; // wrangler secret put ROUTE
  SECRET: string; // wrangler secret put SECRET
}

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const url = new URL(req.url);
    const relay = env.RELAY.get(env.RELAY.idFromName("relay"));

    // Graph: subscription validation and change notifications
    if (req.method === "POST" && url.pathname === `/graph/${env.ROUTE}`) {
      const token = url.searchParams.get("validationToken"); // already URL-decoded
      if (token !== null) {
        return new Response(token, { headers: { "Content-Type": "text/plain" } });
      }
      await relay.forward(await req.text());
      return new Response(null, { status: 202 });
    }

    // Client: WebSocket that receives notifications
    if (url.pathname === `/ws/${env.ROUTE}`) {
      if (req.headers.get("Authorization") !== `Bearer ${env.SECRET}`) {
        return new Response(null, { status: 401 });
      }
      return relay.fetch(req);
    }

    return new Response(null, { status: 404 });
  },
};

export class Relay extends DurableObject<Env> {
  constructor(ctx: DurableObjectState, env: Env) {
    super(ctx, env);
    // Heartbeat answered by the runtime without waking the object
    ctx.setWebSocketAutoResponse(new WebSocketRequestResponsePair("ping", "pong"));
  }

  async fetch(req: Request): Promise<Response> {
    if (req.headers.get("Upgrade") !== "websocket") {
      return new Response(null, { status: 426 });
    }
    const [client, server] = Object.values(new WebSocketPair());
    this.ctx.acceptWebSocket(server); // hibernation API
    return new Response(null, { status: 101, webSocket: client });
  }

  async forward(body: string): Promise<void> {
    for (const ws of this.ctx.getWebSockets()) ws.send(body);
  }

  async webSocketClose(ws: WebSocket, code: number): Promise<void> {
    ws.close(code);
  }
}
```

`relay/wrangler.jsonc`:

```jsonc
{
  "name": "comrade-relay",
  "main": "src/index.ts",
  "compatibility_date": "2026-12-01",
  "durable_objects": {
    "bindings": [{ "name": "RELAY", "class_name": "Relay" }]
  },
  "migrations": [{ "tag": "v1", "new_sqlite_classes": ["Relay"] }]
}
```

**Free-plan budget**

| Limit | Free plan, per day | Expected use |
| --- | --- | --- |
| Worker requests | 100,000 | One per notification batch from Graph, plus a few reconnects |
| Durable Object requests | 100,000 | About the same |
| Durable Object duration | 13,000 GB-s | Close to zero while hibernated |
| CPU time | 10 ms per request | Passing on a small JSON body uses far less |

A busy day of 1,000 new and edited messages uses about 1–2% of the quota. Past the limit, Cloudflare returns error 1027 and Graph retries delivery for up to 4 hours. Sources: [Durable Objects pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/), [Workers limits](https://developers.cloudflare.com/workers/platform/limits/).
