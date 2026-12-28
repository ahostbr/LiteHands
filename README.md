# LiteHands

Local, open-source screen + voice computer-use (T1466). The offline answer to
Skydive: screenshots of every monitor go to a local vision model (Basalt on
`127.0.0.1:8091` by default), which points, clicks, types and runs commands
while you talk to it.

Free and open source under the MIT licence (`LICENSE`). Download the Windows
installer from https://litesuite.dev/apps/litehands; the docs are at
https://litesuite.dev/docs/litehands.

## Install

Run `LiteHands_<version>_x64-setup.exe`. It installs for the current user (no
admin rights) with an LGPL build of FFmpeg under `ffmpeg\` for the video
clips; `THIRD-PARTY-NOTICES.txt` lists every bundled component and its
licence. LiteHands needs Basalt (or another OpenAI-compatible server) with a
vision model loaded, and for voice a whisper.cpp server on `127.0.0.1:8080`.

### LiteTUI does the tool calls

Install [LiteTUI](https://litesuite.dev/apps/litetui) as well
(`pip install litetui`). LiteHands sends every task to its own agent in
LiteTUI first, named `LiteHands`, and LiteTUI's tools do the work: files, the
shell, the web and MCP. LiteHands only works the mouse and keyboard for what
has to happen on the screen, when the agent's reply ends in a
`LITEHANDS_SCREEN: <step>` line or LiteTUI fails.

- **Any model.** The agent uses whatever model you run in LiteTUI; LiteHands
  names none. We recommend **Qwen 4**. To change the agent's model, run
  `litetui --agent LiteHands` and pick one with `/model`.
- **One conversation.** The agent keeps one conversation across tasks and
  restarts (its id is saved as `litetui.conversation` in settings), with
  LiteTUI's own memory files and compaction.
- **Not installed?** LiteHands says so in a banner with the install link and
  never installs it for you. Settings > LiteTUI picks what a task does then:
  the whole task on the screen (the default) or a refusal.
- **Act mode.** Auto runs LiteTUI's tools without asking (`autonomous`);
  Confirm asks first (`strict`), and each approval waits for the same yes as a
  screen action.
- A headless LiteTUI child never starts a model engine.

### Building the installer

```
python scripts/stage_ffmpeg.py        # copies the LGPL FFmpeg into app/src-tauri/ffmpeg/
python scripts/third_party.py         # writes THIRD-PARTY-NOTICES.txt
python scripts/make_icons.py          # the app icon set from assets/icon/
cd app/src-tauri && cargo tauri build --bundles nsis
```

The version lives in `app/src-tauri/Cargo.toml`; the installer, the exe and
the window's footer all read it from there.

## Layout

- `crates/lh-log`: the event log, one JSON line per event in
  `%APPDATA%\LiteHands\logs\<date>.jsonl` (or `$LITEHANDS_LOG_DIR`).
- `crates/lh-perceive`: monitor list in virtual-desktop pixels, GDI capture,
  screenshots downscaled to long side 1280, the image↔desktop point mapping.
- `crates/lh-act`: input (SendInput over the whole virtual desktop), the
  safety gate and halt, the Shift+Esc panic key, Auto/Confirm, tools
  (commands, apps, URLs, files), the overlay (driving border, pointer ring,
  marks, the action waiting for a yes).
- `crates/lh-voice`: mic capture (any device format, converted to 16 kHz
  mono), VAD, STT, TTS (LiteSuite's Voice API, SAPI otherwise), barge-in,
  spoken stop / resume / yes / no.
- `crates/lh-agent`: the agent loop, backends (via `litetui-backends`), the
  tool set, the control API.
- `app/`: the Tauri app (window, tray, web UI in plain TS + CSS) and
  `--headless` / `--script` modes.
- `harness/`: the headless task-suite runner, suite v1, fixtures, baseline.

The model-backend crate `litetui-backends` (from the LiteTUI Rust port) is
vendored under `vendor/litetui-backends`; its `PROVENANCE.md` names the source
commit and licence.

## Running

```
cargo build --release -p litehands-app
target\release\litehands-app.exe              # window + tray (dark theme)
target\release\litehands-app.exe --hosted     # tray only; LiteSuite hosts the UI
target\release\litehands-app.exe --headless   # control API only
```

Settings live in `%APPDATA%\LiteHands\settings.json`. With the default
backend (`basalt`) and no `model` set, LiteHands asks Basalt which model it
has loaded (`GET /v1/models`) at the start of each task. Every other backend
needs a `model`: LM Studio-style servers list models they have not loaded,
and naming one loads it.

LiteHands never starts, stops or loads a model.

### Stopping it

- **Shift+Esc** (either Shift) halts everything: the action in progress
  finishes or is refused, held keys and buttons are released, the model's
  turn is dropped, running commands are killed with their whole process
  tree, the indicator goes away and it says "Stopped".
- Saying or typing **stop** alone does the same; so do the tray's Halt and
  `POST /halt`.
- A halt lasts until an explicit **resume**: say or type it, click Resume
  (the Halt button while halted, or the tray), or `POST /resume`. Tasks are
  refused while halted.

### Confirm mode

`Act: Confirm` shows each action (amber ring + caption on the screen, a bar
in the window) and waits. Answer with **yes** / **no** (said or typed alone),
the Yes/No buttons, Enter in an empty chat box, or `POST /confirm
{"yes": true, "id": n}`. A yes given while nothing waits is refused, never
kept for the next action.

## Control API

`127.0.0.1:7480`, bearer token in `%APPDATA%\LiteHands\token`. If another program
holds that port, the windowed app takes a free one (the `control_api` log line names it).

| Route | |
|---|---|
| `POST /task {"transcript"}` | start a task; 409 while halted or busy |
| `POST /halt`, `POST /resume` | stop / end a halt (409 while the halted task is ending) |
| `POST /confirm {"yes", "id"?}` | answer the waiting action; 409 when none waits |
| `POST /mode {"listen"?, "act"?, "backend"?, "base_url"?, "model"?, "hard_step_claude"?}` | change modes |
| `GET /state` | halted, modes, monitors, the waiting action |
| `GET /frame/<monitor>` | the latest screenshot (PNG) |
| `GET /events` | live SSE tail of the log |

## The harness (Phase 3)

```
cargo build --release -p litehands-app -p harness
target\release\harness.exe run --suite v1 --repeat 3       # --app defaults to target\release\litehands-app.exe
target\release\harness.exe run --suite v1 --break panic
```

The runner starts the app from `--root` as `--headless --script <task.toml>`.
The app logs `speech_end` at injection, runs the task to its `task_end`, and
exits; a `panic` line on stdin halts it. Task paths (`check`, `setup`) are
relative to `harness/` and take `{var}` tokens; `setup` can `mkdir`, `copy`,
`remove` and `touch` (newest last), so `--repeat` runs start the same.
Outcomes are checked on disk or by geometry, never from the model's words
alone. explain-1's box is in desktop pixels for a 3440x1440 primary at 100%
scaling (`harness/fixtures/error.meta.toml`). The browser tasks ask the model
to move its download into `harness/downloads`; the harness never touches the
user's own Downloads folder.

A suite run drives the real desktop: ask before running it on a machine
someone is using.

**Display scaling must be 100% on every monitor.** Other scales are not
supported or tested (Ryan, 2026-12-16: "the end user must keep their scaling
at 100%. Otherwise, they'll have issues. It's too complicated to have
different settings for different screen scales that a local agent's going to
have to worry about").

## Tests

Touched-crate tests only, never a full-suite run:

```
cargo test -p lh-act --lib
cargo test -p lh-agent
cargo test -p litehands-app
```

Gated tests that touch the real desktop run only with their variable set:
`LITEACT_HOTKEY_TEST=1` (the real keyboard hook) and `LITEACT_OVERLAY_TEST=1`
(opens the overlay window).

## Rules

- No model engine is started, stopped or loaded by any code or test.
- No test opens the mic, plays sound, sends real input or opens a window
  unless gated as above.
- No keys, tokens or machine-absolute paths in committed files.
- Every capture a test or example makes is DELETED at its end (Sentinel
  ruling 2026-12-15).
- Capture caveat (Sentinel ruling 2026-12-15): GDI BitBlt can come back BLACK
  for some fullscreen DirectX / protected windows. v1 ships GDI; if a suite
  task hits a black capture, we revisit Windows Graphics Capture.
- Dark theme only.
