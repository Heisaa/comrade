# GUI prototypes

Small throwaway frontends for choosing comrade's GUI toolkit (M5). Each
one draws the same window from the same data, through the real core, so
they differ only in the toolkit and renderer:

| Variant     | Toolkit                 | Renderer                      |
|-------------|-------------------------|-------------------------------|
| `iced-gpu`  | iced 0.14               | wgpu (Vulkan, or GL)          |
| `iced-cpu`  | iced 0.14               | tiny-skia (software)          |
| `slint-cpu` | Slint 1.19              | software                      |
| `slint-gpu` | Slint 1.19              | FemtoVG (OpenGL)              |
| `zgui`      | zgui (git main)         | Vello on wgpu (GPU only)      |

`measure.sh` also runs `core`: the same core and data with no window, so
what each variant adds on top of it is the toolkit's cost.

They're not part of comrade's build: every directory here is its own Cargo
workspace, and nothing in `../Cargo.toml` refers to them.

## Building

Each takes ten minutes or so the first time (and 2–3 GB in its `target/`):

    cd prototypes/iced   && cargo build --release
    cd prototypes/slint  && cargo build --release
    cd prototypes/zgui   && cargo build --release
    cd prototypes/common && cargo build --release --example headless

Slint and zgui need fontconfig's, and zgui also libxkbcommon's and
wayland's, development files (on Arch they come with the libraries
themselves), plus `pkgconf`. At run time, X11 also needs libXcursor and
libxkbcommon-x11; Wayland doesn't.

Run zgui once before measuring it: its first start builds a font cache in
`~/.cache/zgui`.

## Running one

    prototypes/iced/target/release/comrade-iced [--demo] [--autoscroll] [--messages N]

- Without `--demo` it shows a copy of your comrade cache, taken with
  SQLite's `VACUUM INTO` (reading the cache, never writing it) into
  `$XDG_RUNTIME_DIR/comrade-proto/`. The copy is deleted when the window
  closes or the program gets SIGTERM or SIGINT; after a `kill -9`, the
  next run deletes it. The core runs
  offline on the copy: nothing reaches Teams, and the compose box never
  sends. With `--demo` it shows 60 generated chats instead, the first with
  1,500 messages of mixed formatting.
- It opens the most recent chat and loads `--messages` of it (500 by
  default), then prints `comrade-proto: ready, …` on stderr.
- `--autoscroll` scrolls that chat from the bottom to the top and back
  every 8 seconds, for measuring the cost of scrolling.
- Clicking a chat opens it; clicking a link prints it on stderr (it isn't
  opened).

Choosing the renderer:

    ICED_BACKEND=wgpu      comrade-iced    # iced-gpu
    ICED_BACKEND=tiny-skia comrade-iced    # iced-cpu
    SLINT_BACKEND=winit-software comrade-slint   # slint-cpu
    SLINT_BACKEND=winit-femtovg  comrade-slint   # slint-gpu

## Measuring

    prototypes/measure.sh              # all of them, on a copy of your cache
    prototypes/measure.sh --demo       # all of them, on the generated chats
    prototypes/measure.sh iced-gpu zgui
    prototypes/measure.sh --demo --messages 1500   # a longer chat

For each variant it starts the program, waits until it's ready, lets it
settle for 3 seconds, then:

1. **Idle**: 10 seconds with nothing happening. Don't touch the window.
2. **Scrolling**: a second run with `--autoscroll`, 10 seconds.

and prints a table:

- **ready**: milliseconds from start until the core had loaded the chat
  (not the first frame; mostly the same for all of them).
- **PSS / RSS**: memory, in MiB, from `/proc/PID/smaps_rollup`. PSS
  splits shared libraries fairly between the programs using them, so it's
  the better number to compare. While scrolling, the highest seen.
- **CPU**: percent of one core, averaged over the 10 seconds.
- **GPU**: graphics memory the driver reports for the process in
  `/proc/PID/fdinfo` (`drm-resident-*`, or `drm-memory-*` on older
  amdgpu), in MiB. Empty when the driver doesn't report it.

Things to know:

- Keep the windows visible while it measures (same workspace, not
  minimised). A compositor stops sending frames to hidden windows, which
  makes scrolling look free.
- Graphics memory is only partly in PSS: on a discrete card most of it is
  in VRAM, which only the GPU column shows. With integrated graphics it's
  in RAM and partly in PSS too, so don't add the columns up.
- The message lists of iced and zgui aren't virtual (below), so their
  memory grows with the number of messages loaded, and Slint's shouldn't.
  Measuring with `--messages 1500` too shows by how much.
- Also judge by hand, which no number here measures: scroll the long chat
  with the touchpad, resize the window, and see how each feels.
- Binaries are stripped but not LTO-built; comrade's release build would
  be about 20% smaller.

## What every prototype shows

The spec they were built to, so they stay comparable:

- Window titled `comrade (<toolkit>)`, 1280×800 logical pixels, colours
  from `comrade_proto::colors` (dark).
- Left: the chat list, 320 px wide, on `SIDEBAR`. Each row shows the title
  (bold) and the time (dim) on one line, the preview (dim, one line,
  cut off) below it, and the unread count in a pill on `UNREAD` when there
  is one. The open chat's row is on `SELECTED`. Clicking a row opens it.
- Right: the chat's title in a header bar, the messages in a scrollable
  list that starts at the bottom (newest), and a compose box with the
  placeholder "Write a message" below them. Enter clears it; nothing is
  sent.
- Each message: a header line when it starts a run (sender name bold in
  its colour, time dim), then its paragraphs, wrapped to the width. Text
  styles: bold, italic, strikethrough, code (monospace, `CODE`), links
  (`LINK`, underlined, clicking prints the URL), mentions (bold `ACCENT`),
  mentions of you (bold `ON_ACCENT` on `ACCENT`), dim (`DIM`).
- The message list is virtual where the toolkit has one (only rows on
  screen are built), since comrade will need that for long chats.

The data comes from `common/` (`comrade-proto`): it copies the cache or
makes the demo, starts the core, opens the first chat, and turns the
core's events into `ChatItem`s and `MessageItem`s. A prototype only draws
those.

## Notes per toolkit

What each could and couldn't do; more in the comment at the top of each
one's main file.

**iced** (`iced/src/main.rs`)
- No virtual list in 0.14: the messages are one `rich_text` each in a
  `column`, built once per load inside `lazy`. Every update lays out every
  message (cheap, as no text is reshaped), and drawing skips what's off
  screen. Each autoscroll tick is an update, so its scrolling number is
  worse than touchpad scrolling, which sends no update.
- Rich text does everything the spec asks, backgrounds included. Text
  can't be cut off with "…", only clipped.
- iced's text engine asks for "Open Sans" and "Noto Sans Mono" by name
  rather than through fontconfig, and picks a wrong face when they're
  missing, so it asks `fc-match` for the desktop's fonts at start.
- With `ICED_BACKEND` set there's no fallback: if that renderer can't
  start, it exits. Unset, it tries wgpu, then tiny-skia.

**Slint** (`slint/ui/app.slint`, `slint/src/main.rs`)
- Both lists are `ListView`s, which only build the rows on screen. Rows
  not yet built have estimated heights, so the scroll bar is approximate.
- Rich text is a `StyledText`, which wraps mixed styles as one paragraph
  and reports link clicks, but can only be made from markdown: each
  message is written as markdown and parsed on the core's thread. It
  can't colour a span's background, so a mention of you is underlined
  instead of highlighted, and code gets Slint's grey box (drawn slightly
  smaller). All links are one colour.
- Once you scroll, the list stops following new messages at the bottom
  until another chat opens.

**zgui** (`zgui/src/main.rs`)
- The chat list is zgui's `VirtualList`, which needs rows of one fixed
  height. The messages vary in height, so they're a plain list and all
  of them are built: about 50 KiB a message under a software driver.
- Rich text is an inline element per piece, styled with CSS. Links are
  inline-blocks, since zgui sends a click inside a paragraph to the
  paragraph, so a link can't wrap across lines.
- Message text can't be selected: zgui only selects text in input fields.
- It uses zgui's patched fontique (`[patch.crates-io]`), as zgui says
  applications should.

## Tried here first

They were checked on a machine without a GPU or a desktop, with
`--demo`:

- iced (both renderers) and zgui ran under Xvfb with Mesa's software
  drivers (lavapipe for wgpu): they draw the window above, scroll, open
  chats, print links and clear the compose box, and used no CPU while
  idle.
- Slint was only drawn off-screen with its software renderer, which
  showed the same window and scrolling. Its real window and FemtoVG
  weren't tried.

Numbers from that machine say nothing about a laptop with a GPU.

`tools/screenshot.sh` runs a prototype on a private Xvfb and saves a PNG,
for checking changes without a desktop.
