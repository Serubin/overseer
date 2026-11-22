//! Overseer: `sr` owns task state in SQLite and drives Orca workers.

pub mod app;
pub mod cleanup;
pub mod db;
pub mod detect;
pub mod done;
pub mod git;
pub mod ingest;
pub mod orca;
pub mod spec;
pub mod status;
pub mod store;
pub mod trust;
pub mod ui;
pub mod view;
