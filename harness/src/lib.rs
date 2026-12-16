//! `harness` library: task definitions, outcome checks, and the run loop.
//!
//! The binary (`src/main.rs`) is a thin CLI over [`runner::run_suite`]; the
//! stub app (`src/bin/stub_app.rs`) reuses [`task::TaskDef`] so fixtures and
//! the runner agree on the schema.

pub mod baseline;
pub mod checks;
pub mod ledger;
pub mod runner;
pub mod task;