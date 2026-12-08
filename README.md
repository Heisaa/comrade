# comrade

A small Microsoft Teams chat client in Rust, built on the official Microsoft
Graph API. Terminal UI first, GPUI later. See [docs/PLAN.md](docs/PLAN.md).

Status: sign-in, Graph client and cache (M1), the chat view (M2), live
updates, replying and desktop notifications (M3), and search and mentions
(M4, in progress).

## Try it

1. Create the Entra app registration as described in
   [docs/PLAN.md → Prerequisites](docs/PLAN.md#entra-app-registration).
2. Build and run the setup check:

   ```sh
   cargo build --release
   ./target/release/comrade check
   ```

   The first run asks for the app registration's **Application (client) ID**
   and **Directory (tenant) ID** (Entra admin center → App registrations →
   comrade → Overview; your organization's domain works for the tenant) and
   saves them. Then it signs you in (browser, or a device code over SSH or with
   `--device-code`), reports which permissions were granted, and calls
   `GET /me` and `GET /me/chats`. Run it twice: the second run should not ask
   you to sign in.

   To change the IDs later, run `comrade init` or edit
   `~/.config/comrade/config.toml`. `COMRADE_CLIENT_ID` and `COMRADE_TENANT_ID`
   in the environment take precedence over the file, which suits direnv or
   scripts.

3. Open the chat view:

   ```sh
   ./target/release/comrade
   ```

   It shows the cached chats at once, then fetches what changed. The first
   run loads the newest 50 messages of your 50 most recent chats, which takes
   a little while.

   Opening a chat puts you in its compose box: Enter sends, Alt+Enter (or
   Shift+Enter in terminals that report it, such as kitty, foot, WezTerm and
   Ghostty) starts a new line, and PgUp/PgDn scroll the messages. Unsent text
   stays with its chat when you switch, and a message that fails to send goes
   back into the box.

   | Key | Chat list | Messages | Compose box |
   | --- | --- | --- | --- |
   | ↑ ↓ / j k | Move | Scroll a line | Move the cursor |
   | PgUp PgDn | Move a page | Scroll a page; older messages load at the top | Scroll the messages |
   | Ctrl+U Ctrl+D | Move a page | Scroll half a page | |
   | g G / Home End | First, last chat | Oldest loaded, newest | |
   | Enter | Open the chat | Write | Send |
   | Alt+Enter | | | New line |
   | i | | Write | |
   | u | Mark read or unread | Mark unread, back to the list | |
   | / | Search | Search | |
   | Tab | Write | Write | Scroll with j/k |
   | Esc | | Back to the chat list | Back to the chat list |
   | r, Ctrl+R | Fetch what changed (catch-up sync) | Same | Ctrl+R only |
   | q, Ctrl+C | Quit | Quit | Ctrl+C only |

   `◆` marks group chats and `▷` meeting chats; `●` and a count mark unread
   messages, and `@` before the count means one of them mentions you (or
   everyone). Mentions of you are highlighted in the messages, and the
   terminal's title shows how many chats have unread messages, as
   "(3) comrade". Opening a chat marks it read in Teams too, as the official
   clients do, and `u` marks it unread again: its newest message from someone
   else counts as new, in Teams as well.

   `/` searches the messages comrade has cached: those from its first run
   on, and older ones you have scrolled back to. Every word matches as a
   prefix, and results come newest first. ↑↓ choose a result, Enter shows it
   in its chat with a bar beside it, Esc goes back to the results and Esc
   again closes the search.

Files: config in `~/.config/comrade/`, cache in `~/.local/share/comrade/`,
log and lock in `~/.local/state/comrade/` (`COMRADE_LOG=debug` for more).
The refresh token is kept in the Secret Service keyring, or in
`~/.local/state/comrade/refresh-token` (mode 0600) when no keyring is running.

## Live updates

Graph sends a change notification for every new, edited or deleted message
in your chats, and comrade receives it through
[Tailscale Funnel](https://tailscale.com/kb/1223/funnel). comrade starts
Funnel itself and stops it on exit, so the machine has a public address only
while comrade runs. One-time Tailscale setup:

1. In the Tailscale admin console, turn on MagicDNS and HTTPS certificates.
2. `sudo tailscale set --operator=$USER`, so comrade can start Funnel
   without sudo.
3. In the admin console, disable key expiry for this machine.

Then run `comrade`: the status bar shows `● live` once notifications
arrive. New messages from others also show as desktop notifications, unless
you're looking at that chat, and say so when someone mentions you;
`notifications = false` in the config turns them off. The first time, Tailscale may ask you to approve Funnel for this
machine; comrade shows the link. New messages appear within seconds; your
"chat with yourself" is the exception, as Graph sends no notifications for
it. Quitting deletes the subscription and turns Funnel off.
`comrade watch` does the same without the chat view, printing new messages
as they arrive.

If port 443 is taken by another Funnel or `tailscale serve` setup, set
`funnel_port = 8443` in the config.

## Development

```sh
cargo test --workspace
cargo test -p comrade-core -- --ignored keyring   # needs a Secret Service
```
