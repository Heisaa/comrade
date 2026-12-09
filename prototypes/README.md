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
| `gpui`      | GPUI (Zed's main)       | wgpu (GPU only)               |

`measure.sh` also runs `core`: the same core and data with no window, so
what each variant adds on top of it is the toolkit's cost.

They're not part of comrade's build: every directory here is its own Cargo
workspace, and nothing in `../Cargo.toml` refers to them.

## Result: GPUI

GPUI was chosen on 9 December 2026. Measured with
`measure.sh --demo --messages 1500` on the screen comrade will mostly run
on: a 1078×1900 window (a tile, not 1280×800) at scale 1. Memory in MiB,
idle / scrolling:

| Variant     | PSS       | Graphics memory | CPU scrolling | GPU busy | fps |
|-------------|-----------|-----------------|---------------|----------|-----|
| `slint-cpu` | 43 / 50   | –               | 63%           | –        | 60  |
| `slint-gpu` | 83 / 92   | 54 / 53         | 52%           | 2.1%     | 59  |
| `iced-gpu`  | 131 / 131 | 104 / 96        | 38%           | 2.2%     | 60  |
| `zgui`      | 141 / 175 | 110 / 156       | 21%           | 3.6%     | 60  |
| `gpui`      | 82 / 84   | 99 / 99         | 34%           | 2.5%     | 60  |

None of them used any CPU while idle. GPUI's scrolling CPU was within 0.4
points over three runs.

- Slint was ruled out by its rich text, whatever its numbers: it can't
  colour a span's background and can only be made from markdown.
- GPUI uses the least memory of the GPU renderers, and its memory doesn't
  grow with the chat, as its message list is virtual. iced and zgui build
  every message, and zgui grew while it scrolled.
- Its scrolling CPU is in the middle: zgui's is lower, at twice the memory.
  The GPU did almost nothing for any of them, so a low CPU number isn't
  work moved onto the GPU.
- Its graphics memory is wgpu's rather than GPUI's: iced's, also on wgpu,
  is the same.
- What it lacks, a text input and selectable message text, comrade builds
  itself or takes from gpui-component. Until Zed publishes GPUI as a
  crate, it comes from the `gpui-pre` snapshot (see the notes below).

## Building

Each takes ten minutes or so the first time (and 2–3 GB in its `target/`):

    cd prototypes/iced   && cargo build --release
    cd prototypes/slint  && cargo build --release
    cd prototypes/zgui   && cargo build --release
    cd prototypes/gpui   && cargo build --release
    cd prototypes/common && cargo build --release --example headless

Slint and zgui need fontconfig's, and zgui also libxkbcommon's and
wayland's, development files (on Arch they come with the libraries
themselves), plus `pkgconf`. At run time, X11 also needs libXcursor and
libxkbcommon-x11; Wayland doesn't. GPUI links libxcb, libxkbcommon and
libxkbcommon-x11 whichever it runs on.

Run zgui once before measuring it: its first start builds a font cache in
`~/.cache/zgui`.

## Running one

    prototypes/iced/target/release/comrade-iced [--demo] [--autoscroll] [--messages N] [--size WxH]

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
  every 8 seconds, for measuring the cost of scrolling. It moves every
  16 ms, so a toolkit that keeps up draws about 60 frames a second (fewer
  if the display refreshes more slowly).
- `--size WxH` opens the window at that size in logical pixels instead of
  1280×800, e.g. your screen's, to measure it full size.
- It counts the frames it draws, and on SIGUSR1 prints how many, with its
  window's size in physical pixels and its scale factor:
  `comrade-proto: frames 1234, window 2560x1600 px, scale 2`.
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
    prototypes/measure.sh --demo --size 1440x900 slint-cpu gpui   # bigger windows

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
- **GPU busy**: while scrolling, how long the GPU worked for the process,
  in percent of the 10 seconds, from the same files (`drm-engine-*`, or
  `drm-cycles-*` on Intel's xe). It's summed over the GPU's engines
  (drawing, copying, …), so like CPU it could pass 100. Empty when the
  driver doesn't report it, and for the software renderers, which don't
  use the GPU themselves. It's the counterpart of CPU for the GPU
  renderers: work they moved off the CPU shows up here, and it costs
  battery too.
- **fps**: frames the window drew a second while scrolling. About 60 is
  keeping up with the autoscroll; less is dropping frames, and then its
  CPU number flatters it. Each toolkit counts where it can see frames go
  by: Slint at winit's redraw events, iced with a widget that's drawn in
  every frame, zgui with its frame probe (presented frames only), GPUI
  with a canvas painted in every frame.
- **scale** and **window**: the window's scale factor and its size in
  physical pixels while it scrolled. Software renderers draw every one of
  those pixels on the CPU, so their numbers depend on them.

Things to know:

- Keep the windows visible while it measures (same workspace, not
  minimised). A compositor stops sending frames to hidden windows, which
  makes scrolling look free; the fps column shows it if that happens.
- A tiling window manager opens the windows on the focused monitor and
  gives them a tile's size, not `--size`. Each prototype has its own app
  ID to match in a window rule: `comrade-iced`, `comrade-slint`,
  `comrade-zgui` and `comrade-gpui`. In mangowm, this line in
  `~/.config/mango/config.conf` opens them all floating on monitor `DP-1`.
  Floating windows keep the size they ask for:

      window_rule=monitor:DP-1,is_floating:1,app_id:^comrade-(iced|slint|zgui|gpui)$

  `mmsg get all-monitors` (or `wlr-randr`) lists the monitors' names, and
  `mmsg dispatch reload_config` applies the rule without logging out.
- Compare runs only at the same scale and window size. On a scale 2
  display a 1280×800 window is 2560×1600 pixels, four times the work for
  the software renderers, and the GPU renderers' graphics memory grows
  too.
- A window that looks blurry is being drawn at a lower scale and scaled
  up by the compositor, which makes it look cheaper than the others; the
  scale column should match the display's.
- Graphics memory is only partly in PSS: on a discrete card most of it is
  in VRAM, which only the GPU column shows. With integrated graphics it's
  in RAM and partly in PSS too, so don't add the columns up.
- Neither CPU nor GPU busy includes the compositor's work, which isn't
  the same for all of them. A software renderer hands the compositor
  every frame in memory, and the compositor copies it to the GPU. A GPU
  renderer's frames are already there.
- The message lists of iced and zgui aren't virtual (below), so their
  memory grows with the number of messages loaded, and Slint's and GPUI's
  shouldn't. Measuring with `--messages 1500` too shows by how much.
- Also judge by hand, which no number here measures: scroll the long chat
  with the touchpad, resize the window, and see how each feels.
- Binaries are stripped but not LTO-built; comrade's release build would
  be about 20% smaller.

## What every prototype shows

The spec they were built to, so they stay comparable:

- Window titled `comrade (<toolkit>)`, 1280×800 logical pixels (or
  `--size`), colours from `comrade_proto::colors` (dark).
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

**GPUI** (`gpui/src/main.rs`)
- It's GPUI as on Zed's main branch on 7 December 2026, from `gpui-pre`
  0.3.16: a weekly snapshot of it on crates.io, made by gpui-component's
  authors. The files checked against Zed's repository were identical. The
  `gpui` crate on crates.io is 0.2.2 from October 2025, which still drew
  with Blade; Zed now draws with wgpu.
- The messages are GPUI's `list`, a virtual list of rows of any height.
  Rows not yet on screen have an estimated height, so the scroll range is
  approximate, as in Slint. The list follows the newest message, and
  starts again once you scroll back to the bottom.
- GPUI's lists draw no scroll bar (Zed draws its own). This one draws a
  thumb that shows where you are, but it can't be dragged.
- Rich text does everything the spec asks, backgrounds included, and the
  chat list's previews are cut off with "…". Code backgrounds have square
  corners.
- GPUI has no text input: Zed's editor is a crate of its own. The compose
  box takes typed characters, Backspace and Enter, and nothing else (no
  cursor movement, selection, clipboard or input method). gpui-component
  has a real one, and GPUI's own `examples/input.rs` is one in about 700
  lines.
- Message text can't be selected.
- By default GPUI draws an unfocused window, and any window in low-power
  mode, at 30 fps at most. Both limits are off here, so it's measured at
  the same frame rate as the others; comrade would keep them.
- Like iced, it asks `fc-match` for the desktop's fonts, as GPUI's own
  default on Linux is Zed's (IBM Plex Sans).

## Tried here first

They were checked on a machine without a GPU or a desktop, with
`--demo`:

- iced (both renderers), zgui and GPUI ran under Xvfb with Mesa's
  software drivers (lavapipe for wgpu): they draw the window above,
  scroll, open chats, print links and clear the compose box, and used no
  CPU while idle.
- Slint was only drawn off-screen with its software renderer, which
  showed the same window and scrolling. Its real window and FemtoVG
  weren't tried.

Numbers from that machine say nothing about a laptop with a GPU.

`tools/screenshot.sh` runs a prototype on a private Xvfb and saves a PNG,
for checking changes without a desktop.
