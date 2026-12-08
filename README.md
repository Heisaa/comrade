# comrade

A small Microsoft Teams chat client in Rust, built on the official Microsoft
Graph API. Terminal UI first, GPUI later. See [docs/PLAN.md](docs/PLAN.md).

Status: sign-in, Graph client and cache (M1), the read-only chat view (M2) and
live updates (most of M3). Replying comes next.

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

   | Key | Chat list | Messages |
   | --- | --- | --- |
   | ↑ ↓ / j k | Move | Scroll a line |
   | PgUp PgDn, Ctrl+U Ctrl+D | Move a page | Scroll a page or half page; older messages load at the top |
   | g G / Home End | First, last chat | Oldest loaded, newest |
   | Enter / → | Open the chat | |
   | Esc / ← | | Back to the chat list |
   | Tab | Switch pane | Switch pane |
   | r | Fetch what changed (catch-up sync) | Same |
   | q / Ctrl+C | Quit | Quit |

   `◆` marks group chats and `▷` meeting chats; `●` and a count mark unread
   messages. Opening a chat marks it read in Teams too, as the official clients
   do.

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
arrive. The first time, Tailscale may ask you to approve Funnel for this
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
