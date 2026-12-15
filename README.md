# LiteHands

Local, open-source screen + voice computer-use (T1466). The offline answer to
Skydive: screenshots/video of the monitors to a local VLM, point/click/type and
command actions, voice in the loop.

**This repo is LOCAL ONLY.** No public GitHub repository exists until Ryan says
so (T1466 decision D1). Do not push.

## Layout (phase 1, as landed by WS1)

- `crates/lh-log` — the event log: one JSON line per event to
  `%LOCALAPPDATA%\LiteHands\logs\<date>.jsonl`. WS2-5 emit to this schema.
- `harness/` — headless task-suite runner (`harness run --suite v1`), suite v1
  task definitions (`harness/suite/v1/*.toml`), fixtures (`harness/fixtures/`,
  including the reproducible `make-error-png.ps1`), `baseline.toml`, receipts
  (`harness/receipts/`, gitignored). `sandbox/` and `downloads/` are runtime
  dirs restored by each task's `[setup]` before spawn, so `--repeat` runs stay
  honest. `stub_app` is the test stand-in for the real `litehands` binary
  (WS5): same app contract, behavior selected by `STUB_MODE`. Task path
  fields (`check`, `setup`) are relative to `harness/` and accept `{var}`
  tokens from the task's `[vars]`.

Later workstreams add `crates/lh-perceive`, `crates/lh-act`, `crates/lh-voice`,
`crates/lh-agent`, and `app/` (Tauri). They are deliberately NOT scaffolded here
yet — no speculative crates.

The model-backend crate (`litetui-backends`) lives in the LiteTUI Rust port and
is wired as a workspace path dependency (see root `Cargo.toml`); no WS1 crate
consumes it yet.

## Tests

```
cargo test -p lh-log -p harness
```

Touched-crate tests only during development; never a full-suite run.

## Rules

- No model engine is started, stopped, or loaded by harness code or tests.
- No keys, tokens, or machine-absolute paths in committed files.
- Suite outcomes are checked on disk or by geometry — never from the model's
  own words alone (sub-ws1-harness.md).
- Every capture a test or example makes is DELETED at its end, no exceptions
  (Sentinel ruling 2026-12-15). `grab_all` waits for Enter so a human can look
  during the run, then deletes.
- Capture caveat (Sentinel ruling 2026-12-15): GDI BitBlt can come back BLACK
  for some fullscreen DirectX / protected windows. v1 ships GDI; if a suite
  task hits a black capture, we revisit Windows Graphics Capture.