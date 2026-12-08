# comrade

A small Microsoft Teams chat client in Rust, built on the official Microsoft
Graph API. Terminal UI first, GPUI later. See [docs/PLAN.md](docs/PLAN.md).

Status: milestone M1 (sign-in, Graph client, cache). The chat view arrives in M2.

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

## Development

```sh
cargo test --workspace
cargo test -p comrade-core -- --ignored keyring   # needs a Secret Service
```
