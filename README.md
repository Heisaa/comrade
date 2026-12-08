# comrade

A small Microsoft Teams chat client in Rust, built on the official Microsoft
Graph API. Terminal UI first, GPUI later. See [docs/PLAN.md](docs/PLAN.md).

Status: sign-in, Graph client, cache (M1) and live updates (most of M3). The chat view arrives in M2.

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

Then:

```sh
cargo run --release -- watch
```

The first time, Tailscale may ask you to approve Funnel for this machine;
comrade shows the link. Once it says "Live", send yourself a Teams message,
for example from your phone, and it appears within seconds. Ctrl+C deletes
the subscription and turns Funnel off. If port 443 is taken by another
Funnel or `tailscale serve` setup, set `funnel_port = 8443` in the config.

## Development

```sh
cargo test --workspace
cargo test -p comrade-core -- --ignored keyring   # needs a Secret Service
```
