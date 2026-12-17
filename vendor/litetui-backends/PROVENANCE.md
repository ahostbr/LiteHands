# Where this crate comes from

`litetui-backends` is the model-backend crate of the LiteTUI Rust port. It is vendored here unchanged so that a clean clone of LiteHands builds without a sibling checkout (Sentinel 36aa6a62, 2026-12-17). Before this, the workspace pointed to `../.scratch/T1466-ws0/rust/litetui-backends`.

- Source repository: https://github.com/ahostbr/LiteTUI, branch `t1466/ws0-backends`, directory `rust/litetui-backends`
- Commit: `b4dfca1caafd83f3b900096fda575b94fe197943` (2026-12-15, "fix(backends): keep assistant text that comes with tool calls")
- Files: every git-tracked file under that directory at that commit. Untracked `build.log` and `test.log` were left out. One change: `license = "MIT"` added to `Cargo.toml`, matching `LICENSE`, so the notices script reads it.
- Licence: MIT, Copyright (c) 2026 Ryan Devlin. See `LICENSE`, copied from the LiteTUI repository root.

When WS0 merges in LiteTUI, replace this directory with a git dependency on that repository.
