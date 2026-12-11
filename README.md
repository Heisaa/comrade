# comrade

A small Microsoft Teams chat client in Rust, built on the official Microsoft
Graph API, in the terminal and in a desktop window (GPUI). See
[docs/PLAN.md](docs/PLAN.md).

Status: sign-in, Graph client and cache (M1), the chat view (M2), live
updates, replying and desktop notifications (M3), and search, mentions,
mark unread, key bindings, links and an Arch package (M4). The desktop
window (M5) is in progress: see [Desktop window](#desktop-window). Both
edit and delete your messages, write @mentions, send pictures, start chats
and set your status in Teams.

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
   | PgUp PgDn / Ctrl+B Ctrl+F | Move a page | Scroll a page; older messages load at the top | Scroll the messages (PgUp PgDn) |
   | Ctrl+U Ctrl+D | Move half a page | Scroll half a page | |
   | g G / Home End | First, last chat | Oldest loaded, newest | |
   | Enter / → / l | Open the chat | Write | Send |
   | Alt+Enter | | | New line |
   | i | Write | Write | |
   | u | Mark read or unread | Mark unread, back to the list | |
   | / | Search | Search | |
   | o | Links, files and images in the open chat | Same | |
   | e / + | | Pick a message: react, reply, edit, delete | |
   | n | New chat | New chat | |
   | S | Your status | Your status | |
   | Ctrl+V | | | Attach the image on the clipboard |
   | ↑ | | | In an empty box: edit your newest message |
   | Tab | Write | Write | Scroll with j/k |
   | Esc / ← / h | | Back to the chat list | Back to the chat list (Esc) |
   | r, Ctrl+R | Fetch what changed (catch-up sync) | Same | Ctrl+R only |
   | q, Ctrl+C | Quit | Quit | Ctrl+C only |
   | Ctrl+L | Redraw the screen | Same | Same |

   These are the defaults; see [Keys](#keys) to change them. The compose box
   also has the usual Emacs-style editing keys (Ctrl+A, Ctrl+E, Ctrl+W, Ctrl+K,
   Alt+F, Alt+B; Ctrl+U undoes).

   The mouse works too: click a chat to open it, a search result to show it,
   a link or an image to open it, a reaction under a message to add yours
   (or take it away), and the messages or the compose box to move there;
   right-click a message to react to it. The wheel scrolls the messages and
   goes through the lists.

   Drag over the messages to select their text, across as many lines as you
   like and without the chat list beside them. Letting go copies it, to the
   clipboard and to the primary selection (for a middle click), so there's
   no Ctrl+Shift+C. Message text comes without the indent before it; times
   and names stay, and lines break where they do on screen. Dragging past
   the top or bottom scrolls, and a click clears the selection. A click on a
   link opens it when you let go, so a drag can start on one. comrade copies
   with `wl-copy` on Wayland or `xclip` on X; without them, or over SSH, it
   asks the terminal to (OSC 52, which most terminals do; in tmux it takes
   `set -g set-clipboard on`).
   To select with the terminal instead, hold Shift (most terminals; Option
   in iTerm2). `mouse = false` in the config leaves the mouse to the
   terminal.

   `◆` marks group chats and `▷` meeting chats; `●` and a count mark unread
   messages, and `@` before the count means one of them mentions you (or
   everyone). Mentions of you are highlighted in the messages, and the
   terminal's title shows how many chats have unread messages, as
   "(3) comrade". Opening a chat marks it read in Teams too, as the official
   clients do, and `u` marks it unread again: its newest message from someone
   else counts as new, in Teams as well.

   Messages show what they quote (on a line above, when they're replies),
   their reactions underneath ("👍 2  🎉 1", yours in the accent colour), and
   a red IMPORTANT! or URGENT! when the sender marked them so; an urgent
   message's notification starts with "Urgent:". comrade can't send either
   mark yet.

   To react, press `e` (or `+`) in the messages: the newest message on screen
   gets a bar beside it and Teams' six reactions appear under the messages,
   numbered. ↑↓ pick another message, 1 to 6 react (or take a reaction of
   yours away, shown in the accent colour), and Esc cancels. Your reaction
   shows at once, and goes again with an error if Teams refuses it.

   The picked message can also be replied to, edited or deleted: the line
   under the reactions shows which of these apply. `r` replies, quoting it
   above the compose box until you send (Esc drops the quote). `e` edits one
   of your messages: its text goes into the compose box under "Editing", and
   Enter saves it. What you were writing waits until you save or press Esc.
   An edit makes any formatting plain text, and messages with images can't
   be edited. `d` deletes one of your messages after asking, and on one you
   deleted, brings it back. ↑ in an empty compose box edits your newest
   message.

   To mention someone, type `@` and the start of their name: the chat's
   members who match are listed above the compose box. ↑↓ choose, and Tab or
   Enter writes their name. Only names written this way, and still whole
   when you send, mention anyone.

   Ctrl+V in the compose box attaches the image on the clipboard. It's read
   with `wl-paste` on Wayland or `xclip` on X, so it doesn't work over SSH.
   PNG, JPEG and GIF images go as they are, others as PNG, and ones over
   Teams' 4 MB as JPEG. Attached images are listed above the box; Backspace
   in an empty box drops the last one. A message can be just images.

   `n` starts a chat. Type a name: people from your chats show at once,
   others in your organization a moment later. Enter starts a chat with the
   person chosen, Tab adds them to the list for a group chat first, and
   Backspace in an empty box takes the last one off. An existing one-on-one
   chat opens rather than a new one. `S` lists the statuses you can choose
   (see [Your status in Teams](#your-status-in-teams)), and signs you in
   again when comrade needs it.

   `/` searches the messages comrade has cached: those from its first run
   on, and older ones you have scrolled back to. Every word matches as a
   prefix, and results come newest first. ↑↓ choose a result, Enter shows it
   in its chat with a bar beside it, Esc goes back to the results and Esc
   again closes the search.

   Links name their site after them, dimmed, unless their text already does:
   "the PR (github.com)". A click opens a link or shared file. They're also
   sent to the terminal as OSC 8 hyperlinks: foot (Ctrl+Shift+O) and kitty
   let you pick one with the keyboard, and with `mouse = false` terminals
   that support them make them clickable (herdr and tmux 3.4+ pass them on).
   Anywhere, `o` lists the links, files and images in the open chat, newest
   first, and Enter opens one: web pages and shared files in your browser.
   Images in messages need your sign-in, so comrade downloads them first and
   opens them with `xdg-open`; they're kept in `~/.cache/comrade/images/`
   for 30 days. comrade opens only web and email links, and only PNG, JPEG,
   GIF, WebP and BMP images.

   Images are also drawn in the messages, when the terminal can show them:
   with kitty's image protocol (kitty, Ghostty), iTerm2's (WezTerm, iTerm2)
   or sixels (foot), and in coloured half blocks in other terminals. comrade
   asks the terminal which it speaks when it starts. Each image takes the
   rows the size Teams showed it at needs, at most 20 and as wide as the
   messages, and is downloaded when it comes into view (GIFs stand still).
   Inside tmux they need `set -g allow-passthrough on`, or they fall back to
   half blocks; `terminal_images = false` in the config turns them off.

Files: config in `~/.config/comrade/`, cache in `~/.local/share/comrade/`,
log and lock in `~/.local/state/comrade/` (`COMRADE_LOG=debug` for more),
images comrade showed or opened in `~/.cache/comrade/images/`.
The refresh token is kept in the Secret Service keyring, or in
`~/.local/state/comrade/refresh-token` (mode 0600) when no keyring is running.

## Desktop window

The same chats in a window, on GPUI (Zed's UI framework) and gpui-component.
It's M5, in progress: the chat list, the messages (older ones load as you
scroll up), clickable links and files, images in messages, selecting and
copying text, the compose box, replying to a message with a quote, editing
and deleting your messages, mentions, pictures, starting chats, your status,
marking chats read and unread, key bindings, desktop notifications and the
status line work; search and the list of links and images don't yet.

| Key | Does |
| --- | --- |
| Enter / Shift+Enter | send / new line |
| Esc | stop replying or editing |
| ↑ in an empty compose box | edit your newest message |
| Ctrl+V | paste text, or attach the image on the clipboard |
| Ctrl+N | new chat |
| Alt+↓ / Alt+↑, Ctrl+PgDn / Ctrl+PgUp | next / previous chat |
| Ctrl+U | mark the open chat unread (or read again) |
| Ctrl+R, F5 | refresh |
| Ctrl+C | copy the selected text |
| Ctrl+Q | quit |

Right-click a chat in the list to mark it read or unread. A chat you mark
unread while it's open stays unread as you look at it, until you open it again
or write in it. The keys can be changed in `[keys.gui]`; see [Keys](#keys).

To reply to a message, point at it and click Reply (or right-click it): it's
quoted above the compose box until you send, and × or Esc drops it. A reply
shows what it quotes above its text, as in Teams; click the quote to go to the
message, if it's loaded. In the terminal, `e` then `r` replies with a quote.

Point at one of your messages for Edit and Delete next to Reply (or
right-click it). Edit puts its text in the compose box under "Editing your
message"; Enter saves it, and × or Esc goes back to what you were writing.
↑ in an empty compose box edits your newest message, as in Teams. An edit
makes any formatting plain text, and messages with images can't be edited.
Delete takes the message away at once; it then reads "You deleted this
message", with Undo to bring it back.

Type `@` and the start of a name to mention someone: the chat's members who
match are listed above the compose box. ↑↓ choose, and Enter, Tab or a
click writes their name. Only names written this way, and still whole when
you send, mention anyone.

To send pictures, paste one (Ctrl+V), drop image files on the chat, or click
+ in the compose box to pick files. They wait above the box as thumbnails, ×
takes one off, and a message can be just pictures. Teams takes PNG, JPEG and
GIF, at most 4 MB each.

New chat, at the top of the chat list (or Ctrl+N), finds people as you type
their name: people from your chats at once, others in your organization a
moment later. Click one or press Enter to add them, and start the chat with
Start, or Enter with nothing typed. With two or more people it's a group
chat, which you can name. An existing one-on-one chat opens rather than a
new one.

Your status shows at the foot of the chat list. Click it to choose one, or
Automatic (see [Your status in Teams](#your-status-in-teams)). When comrade
needs you to sign in again, for this or because the sign-in has gone, the
foot says so, and Sign in again opens your browser.

Reactions sit under their message, each emoji with how many used it; point
at one to see who. Yours are on a light wash of the accent colour, and
clicking one adds yours or takes it away. To react to a message, point at it
and pick one of Teams' six reactions next to Reply, or right-click it.
Messages
the sender marked important or urgent say so in red next to their time.

Select message text with the mouse (drag, or double-click a word,
triple-click a paragraph), across messages too, and copy it with Ctrl+C;
what you select is also there for a middle click, as in other Linux apps.
The selection covers what's on screen: scrolling clears it, and dragging past
the top or bottom doesn't scroll.

Images show in their messages, at the size Teams showed them (at most
480×360), and GIFs move while the window has focus. Clicking one opens it
full size in your image viewer. They're downloaded when they first come into
view, into the same cache as the images you open from the terminal: Teams'
own with your sign-in, and GIFs from Giphy (Teams' GIF picker) without it.
Images from other sites aren't fetched; they stay a line you can click to
open in the browser. The window keeps at most 64 MB of images decoded and
lets go of the ones seen longest ago first.

```sh
cargo build --release -p comrade-gui
./target/release/comrade-gui
```

It uses the same setup, sign-in and cache as `comrade`, and only one of the
two runs at a time. Set it up with `comrade init` (or `comrade check`) first;
when the sign-in is missing, the window signs you in in your browser. Enter
sends, Shift+Enter starts a new line, Ctrl+R (or F5) fetches what changed and
Ctrl+Q quits. Unsent text stays with its chat, and a message that fails to
send goes back into the box.

Building it needs Rust 1.100 or newer (`rustup update stable`) and the
development files of fontconfig, libxkbcommon (with its X11 part), libxcb
and Wayland, which on Arch come with the libraries themselves. GPUI is big:
the first build takes several minutes. It draws with Vulkan, so it needs
your GPU's Vulkan driver (`vulkan-radeon`, `vulkan-intel` or NVIDIA's), and
gpui-component expects the DejaVu fonts (`ttf-dejavu`) to be installed.

To try the window without your account, on generated chats (offline:
nothing reaches Teams, and sending fails):

```sh
cargo run --release -p comrade-gui --example demo
```

## Install on Arch Linux

`packaging/arch/PKGBUILD` builds two packages from this repository, from the
commit checked out here (so commit first): `comrade-git`, the terminal, and
`comrade-gui-git`, the desktop window.

```sh
cd packaging/arch
makepkg -si
```

`comrade-git` installs `/usr/bin/comrade`, with this README in
`/usr/share/doc/comrade/` and the licenses in
`/usr/share/licenses/comrade-git/`. `comrade-gui-git` installs
`/usr/bin/comrade-gui` and a launcher entry, `comrade`, in your desktop's
menu; it needs `comrade-git` from the same build, since both read the same
cache. To install only the terminal, build with `makepkg -s` and install its
package alone with `sudo pacman -U comrade-git-<version>-<arch>.pkg.tar.zst`. The build
needs Rust 1.100 or newer and takes several minutes the first time, for the
window's GPUI.
Run `makepkg -si` again after new commits to update. Then set comrade up as
in [Try it](#try-it), and Tailscale as in [Live updates](#live-updates).
Optional packages: `tailscale` for live updates, a Secret Service such as
`gnome-keyring` or `keepassxc` to keep the sign-in in a keyring, a
notification daemon (`mako`, `dunst`, or your desktop's own) for desktop
notifications, `xdg-utils` to open images from messages, and
`wl-clipboard` (Wayland) or `xclip` (X) to copy selected text and paste
images into messages.

## Keys

Every key in the table above can be changed in `~/.config/comrade/config.toml`.
Name an action and give its keys; that replaces the action's default keys,
and an empty list (`[]`) unbinds it. These are the defaults:

```toml
[keys]                  # the chat list and the messages
quit = ["q", "ctrl+c"]
refresh = ["r", "ctrl+r"]
redraw = ["ctrl+l"]
up = ["up", "k"]
down = ["down", "j"]
page_up = ["pageup", "ctrl+b"]
page_down = ["pagedown", "ctrl+f"]
half_page_up = ["ctrl+u"]
half_page_down = ["ctrl+d"]
top = ["home", "g"]
bottom = ["end", "G"]
open = ["enter", "right", "l"]       # open the chat; in the messages, write
back = ["esc", "left", "h"]          # from the messages to the chat list
write = ["i", "tab", "shift+tab"]
mark_unread = ["u"]
find = ["/"]                         # open the search
open_link = ["o"]                    # list the open chat's links, files and images
react = ["e", "+"]                   # pick a message to react to, reply to, edit or delete
new_chat = ["n"]                     # find people and start a chat
status = ["S"]                       # choose your status, or sign in again

[keys.compose]          # while writing
send = ["enter"]
newline = ["alt+enter", "shift+enter"]
back = ["esc", "shift+tab"]
messages = ["tab"]
scroll_up = ["pageup"]
scroll_down = ["pagedown"]
paste_image = ["ctrl+v"]             # attach the image on the clipboard

[keys.search]           # while typing a search
up = ["up", "ctrl+p"]
down = ["down", "ctrl+n"]
show = ["enter"]
close = ["esc"]
messages = ["tab"]

[keys.links]            # the list of links, files and images
up = ["up", "k", "ctrl+p"]
down = ["down", "j", "ctrl+n"]
open = ["enter", "o"]
close = ["esc", "q"]

[keys.pick]             # a picked message; 1 to 6 react
older = ["up", "k"]
newer = ["down", "j"]
close = ["esc", "q"]
reply = ["r"]
edit = ["e"]                         # your own messages
delete = ["d"]                       # asks first; on your deleted message, brings it back

[keys.gui]              # the desktop window; the terminal doesn't read it
quit = ["ctrl+q"]
refresh = ["ctrl+r", "f5"]
next_chat = ["alt+down", "ctrl+pagedown"]
previous_chat = ["alt+up", "ctrl+pageup"]
mark_unread = ["ctrl+u"]             # the open chat; read again if it's unread
new_chat = ["ctrl+n"]
```

Keys are written like `"q"`, `"G"` (Shift is the capital), `"/"`, `"ctrl+r"`,
`"alt+enter"`, `"shift+tab"`, `"space"`, `"pageup"`, `"f5"`. `quit`,
`refresh` and `redraw` also work while you type, with their keys that have
Ctrl or Alt; plain letters can't be bound in `[keys.compose]` or
`[keys.search]`, since you need them for typing. Many terminals send
Ctrl+Enter and Shift+Enter as plain Enter; kitty, foot, WezTerm and Ghostty
tell them apart. comrade refuses to start with a key it doesn't know, an
action that doesn't exist, or a key bound to two actions, and says which.

In the desktop window the keys in `[keys.gui]` work wherever the focus is,
so they can't be plain letters; the compose box keeps the keys it uses itself
(the arrows, Enter, Tab, PageUp and PageDown, Home and End, Ctrl+A, Ctrl+C and
the like) while you write in it. Enter sends and Shift+Enter starts a new line
there, as in other chat apps; they aren't in the table.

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

## Your status in Teams

While comrade runs, Teams shows you as Available, and as Away while your
desktop is idle or locked, as the official clients do. comrade keeps its own
presence session, which Teams combines with your other devices'. When
comrade quits, its session ends: you show as Offline unless another client is
signed in. Before the laptop sleeps comrade ends the session too, and starts
it again after. comrade learns that your desktop is idle or locked from
logind. GNOME and KDE tell logind; on sway, add `idlehint 300` to your
swayidle command. Without logind, you show as Available for as long as
comrade runs.

You can also choose a status: Busy, Do not disturb, Be right back, Appear
away or Appear offline. This works as in Teams: it overrides every client and
lasts a day (Busy, Do not disturb) or a week. Automatic goes back to what
your clients say.

This needs the `Presence.ReadWrite` permission, which comrade asks for when
you sign in. A sign-in from an older comrade keeps working without it, and
comrade offers to sign in again to add it. To keep comrade out of your
presence, or if your tenant refuses the permission, set
`presence = false` in the config.

## Development

```sh
cargo test --workspace
cargo test -p comrade-core -- --ignored keyring   # needs a Secret Service
```

## License

comrade is licensed under either of the [Apache License, Version 2.0](LICENSE-APACHE)
or the [MIT license](LICENSE-MIT), at your option.

Unless you explicitly state otherwise, any contribution intentionally submitted
for inclusion in comrade by you, as defined in the Apache-2.0 license, shall be
dual licensed as above, without any additional terms or conditions.
