# Ideas from the open-source Skydive clones

Ryan, 2026-12-16 (via Sentinel): *"pass them to litehands agent tell him to look at them espeically the local only"*.

This is a reading of three repos on GitHub, for ideas only. Nothing was cloned, installed, built or run: every file was read through `gh api`. No build work follows from this doc until Ryan picks.

| Repo | License | Main when read (2026-12-16) | What it is |
|---|---|---|---|
| [EschatiaLabs/localdive](https://github.com/EschatiaLabs/localdive) | Apache-2.0 | `717fd8f` | **Fully local.** Python. A decision model picks each action from a labeled list, the OS accessibility tree gives targets, Deixis (a small pointing model) is the fallback, sherpa-onnx or VoxCPM voice, MCP server. |
| [saadkamal/opensky](https://github.com/saadkamal/opensky) | MIT | `e21370c` | JS/Electron. Cloud (ChatGPT via Codex, Gemini Live) or offline (Ollama + whisper.cpp). Strong on latency measurement and click guards. |
| [BOT-HARI-01/opendive](https://github.com/BOT-HARI-01/opendive) | MIT | `edc1d9c` | TS/Electron. Gemini Live / OpenAI Realtime + local Whisper. Linux-first, Windows experimental. Strong on frame-change logic. |

Paths below are relative to each repo's root.

## What LiteHands does today (for comparison)

- **Model:** one VLM (Qwen4 on Basalt, `:8091`) sees a 1280-long-side JPEG per monitor and emits tool calls with pixel coordinates (`crates/lh-agent/src/toolset.rs`, `tool_specs`).
- **Targets:** screenshot pixels only. There is no accessibility tree and no OCR (a grep of `crates/` for UIAutomation/accessib/ocr finds nothing).
- **Change detection:** an exact FNV-1a hash per monitor (`SentScreens`, `crates/lh-agent/src/agent.rs` ~L143). Any changed pixel counts, so a blinking caret or a clock re-sends the monitor.
- **Gating:** Confirm mode gates every input action or none (`crates/lh-act/src/actions.rs` `Mode`). There is no content-aware risk check in Auto mode.
- **Already at parity with them:**
  - the halt is checked under one lock before every action (`crates/lh-act/src/safety.rs`);
  - barge-in;
  - whisper.cpp STT on `:8080`;
  - acting mid-stream (5d1026a);
  - a per-window guard.

## Ranked: worth porting

### 1. Accessibility snapshot of the foreground window as labeled targets
**Sources:**
- localdive `src/localdive/a11y/uia.py` and `src/localdive/a11y/base.py`;
- opensky `app/controls/windows.js` and `app/controls/map.js`.

**What they do:**
- **Reading the tree.** Both read UI Automation for the foreground window through one cached request: Name, ControlType, BoundingRectangle, IsEnabled, HasKeyboardFocus, IsOffscreen, and the Value/Toggle/SelectionItem patterns.
- **Limits.** The walk is bounded at 200 nodes and 1.5 s (`TraversalBudget`). Roles are normalized to a small set: button, link, tab, checkbox, radio, textbox, combobox, menuitem and so on.
- **What the model receives.** opensky hands the model up to 48 rows of `[role, label, center x, center y]`, marked as untrusted text (`hints()` in `map.js`).
- **Filtering.** opensky drops password fields, Edit controls, and names that look like secrets, emails, URLs or long digit runs (`cleanName`).
- **Clicking.** opensky clicks a button whose center was hit by calling the UIA Invoke pattern ("press") instead of moving the mouse. If that times out, it never sends a second click (`app/controls/guard.js` `centerButton`).

**Why for LiteHands:**
- Clicks become exact: the model picks a named element instead of guessing pixels.
- The snapshot carries the state a picture hides: a textbox's value, a checkbox's state, which control has focus.
- The Explorer rename slip (`renamed.txt.txt`) is the kind of thing a textbox value read back would catch.
- It may let the image shrink or be skipped for some turns, which is the speed lever left open after 5d1026a.

**Cost:**
- A UIA client in Rust through the `windows` crate (already a dependency in lh-act and lh-voice).
- A `click` that accepts an element id as well as coordinates.
- The guard rules still apply: never read or act on protected windows.

### 2. Perceptual change detection, plus a "no visible change" reply to the model
**Sources:**
- opendive `src/core/frameDiff.ts` (`diffGray`): a 160×90 grayscale thumbnail, changed when mean ≥ 0.5 or ≥ 0.25 % of pixels moved by more than 24 levels.
- localdive `src/localdive/agent/decision.py` (`_screen_signature`, a 64×64 grayscale image), and `_unchanged >= 3`, which stops the task.
- opensky `app/controls/guard.js` (`after()`).

**What they do:**
- After an action that should change the screen, they compare the frames before and after.
- If nothing changed, they wait 120 ms and check once more.
- If it still hasn't changed, they tell the model: *"No visible change near the click. Inspect the new image for effects elsewhere. Do not repeat the click or assume it worked."*
- They refuse an identical retry (`repeats()` within 5 units) and end the task after three steps with no change.

**Why for LiteHands:** the exact hash re-sends monitors over caret blinks and clocks, which costs image tokens, and it never tells the model that its click did nothing. Both fixes are pure functions with unit tests and no model or I/O.

### 3. Stale-target guard before each click
**Sources:**
- opendive `src/core/frameDiff.ts` (`roiDiff`, the patch around the target), `src/core/targeting.ts` (`checkPointerTargetsStale`) and `src/core/streamPlanner.ts` (`isMajorPlanChange`, which drops the rest of a streamed plan on a large change and moves the baseline past the agent's own actions);
- opensky `guard.js` (`patchMatches`, checked again after a confirmation).

**Why for LiteHands:** since 5d1026a, LiteHands acts on a tool call as soon as its arguments parse. The frame the model reasoned on can be older than the screen it acts on. A patch compare around (x, y) before injecting catches a moved or closed target. In Confirm mode it also catches a screen that changed while Ryan was deciding.

### 4. A local command lane for voice, plus early transcription
**Sources:**
- opensky `app/commands.js` (`local()`, `LocalCommands`, which handles "a little more" within 15 s of a scroll) and `docs/fast-voice.md`;
- opendive `src/core/localLane.ts`.

**What they do:**
- **Local commands.** Exact phrases never reach the model: "scroll down/up", "a little more", "press ctrl+t", "open notepad", "type …". opendive keeps the local lane to scroll, tab switch, zoom and stop; open, click, type and arbitrary chords stay with the model.
- **Early transcription.** opensky's speech detector ends an utterance after 13 quiet 20 ms blocks, but starts Whisper after 6 of them. It discards that attempt if speech resumes, tries at most twice, and only on clips of 3 s or less.
- **Measured result.** 266 ms median from the last voiced block to changed pixels (`docs/benchmarks/scroll-local.jsonl`, M3 Max, whisper.cpp `base`).

**Why for LiteHands:** this is the Skydive feel for the common case, on the whisper.cpp server LiteHands already uses. The lane must still go through `Safety::act` and the window guard.

### 5. A deterministic risk policy outside the model (Auto mode)
**Source:** localdive `src/localdive/safety/policy.py`.

**What it does:** it checks the action, its target text, the typed text and the window title. It asks for confirmation on:
- words such as send, submit, post, delete, pay, buy, transfer, install, publish or checkout;
- typing or keys in a terminal window;
- `sudo`, `rm -r`, `mkfs` or `shutdown` in typed text;
- typed card numbers (Luhn check);
- alt+f4 or ctrl+w;
- closing with unsaved markers.

**Why for LiteHands:** today the choice is Confirm-everything or nothing. This would confirm only the risky steps in Auto mode. It's a pure function and easy to test. Its word list is crude, so it should only add confirmations, never remove the guard.

### 6. Router and confidence gate from first-token logprobs
**Sources:** localdive `src/localdive/decide/engine.py`, `decide/prompt.py`, `decide/readout.py` and `decide/calibrate.py`, plus the `_route` function in `agent/decision.py`.

**What it does:**
- It lists the options as letters (A, B, C, …) plus an "unknown" option.
- It pre-fills the assistant reply as a JSON skeleton and asks for **one token** (`max_tokens: 1`, `temperature: 0`, `top_logprobs: 20`), then applies a softmax over the legal letters only.
- It optionally rescales with a fitted temperature, then acts if confidence ≥ 0.6 and asks the user otherwise (`act_min_confidence`).
- It uses the same call to route a request to act, show, answer or ask before any screenshot loop starts.

**Why for LiteHands:** a one-token call is far cheaper than a full turn, so it fits "is this an action or a question?" and "is this task done?". It could use the Qwen4 already loaded, with no new model.

**Open question:** does Basalt return `logprobs` on a raw-prompt completions endpoint? That needs checking with whoever owns Basalt before any design.

**Caveat, in their own docs (`docs/models.md`):** Deem-4B's calibration was fitted on non-GUI data, so the confidence is not proven for desktop actions.

### 7. The Deixis grounding contract (the prompt shape, not the model)
**Sources:** localdive `src/localdive/grounding/deixis.py` and `grounding/_mapping.py`; `docs/architecture.md` ("Screen and coordinate contracts").

**What it does:**
- Coordinates are integers in 0–1000 on the image the model saw.
- The output has an explicit `{"not_found": true}` branch, and a `box` or `drag` variant.
- One adapter maps the answer back: undo the downscale, add the monitor origin, divide by the scale.
- Deixis itself is a small model (`mertkayacs/deixis-0.8b` / `deixis-4b`). It is used only when the accessibility tree has no usable target.

**Why for LiteHands:**
- An explicit not-found answer stops the model from clicking a guess.
- LiteHands already maps pixels per monitor (`toolset.rs`), so only the not-found branch is new.
- A second pointing model would be a new VRAM load, which needs Ryan's go. opensky's own benchmark had Qwen4 35B-A3B inside the target 7 of 7 times (`docs/latency.md`, "Pointing at controls"), so it is likely unnecessary.

### 8. OCR label match for "point to X"
**Sources:**
- opensky `app/pointing.js` (`matchLabel`) and `app/label-worker.js`: tesseract-wasm kept warm in a worker with a 700 ms timeout. It accepts only a unique, complete label match where every word has confidence ≥ 0.78. A match draws a label and never clicks.
- opendive `src/core/ocr.ts`.

**For LiteHands:** Windows ships an OCR engine (Windows.Media.Ocr), so nothing would need downloading. Useful for Show-me answers and as a fallback where UIA has no names (canvas apps, games). Lower value once #1 exists.

### 9. Voice-loop details
**Source:** localdive `docs/duplex.md`.
- **Echo filter:** while TTS plays, a transcript that overlaps the sentence being spoken by 0.6 or more of its tokens is dropped as speaker echo. It's cheap, and helps barge-in on speakers.
- **Correction:** an utterance during a task (other than a stop word) cancels the task and restarts it with `Previous request: <old>; correction: <new>`.
- **Screen sampler:** at most 1 frame/s, only during speech or a task, and paused after 30 s idle. That is close to what lh-perceive's idle path already does.

## Not worth porting (or already covered)

- **Overlay hidden from capture.** localdive `overlay/pointer.py` calls `SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE)`. LiteHands captures with `BitBlt(... SRCCOPY)` without `CAPTUREBLT` (`crates/lh-perceive/src/capture.rs` L118), which normally leaves layered windows out of the capture. This is unverified on a frame; one frame with the ring showing would settle it.
- **Password-field redaction before sending a frame** (opendive `src/core/frameGuard.ts`). That matters for cloud models, and LiteHands is local-only. It's only relevant if saved frames (`frame_store`) should be scrubbed.
- **Gemini Live / OpenAI Realtime streaming** (opensky `app/gemini.js`, opendive `src/live.ts`). These are cloud-only, so they're out by the local-only rule.
- **Batching up to 8 actions per call** (opensky `commands.js`, `maxSteps`). LiteHands already acts mid-stream. Batching without #2 and #3 makes blind clicks worse.

## Suggested order, if Ryan picks any
1. **#2 and #3 together:** pure functions, no new dependency, and they protect the mid-stream acting already shipped.
2. **#1, the UIA snapshot:** the largest gain in accuracy, and possibly in speed.
3. **#4, the local lane and early Whisper:** the largest gain in how fast voice feels.
4. **#5, the risk policy:** small, and only adds confirmations.
5. **#6, the logprob router:** only after Basalt's logprob support is confirmed.

Each would be tested on its own files only, with no new model load. Desktop runs would follow the standing run rules.
