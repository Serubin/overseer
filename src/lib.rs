//! Overseer: `sr` owns task state in SQLite and drives Orca workers.

#[macro_use]
pub mod out;

pub mod adjudicate;
pub mod app;
pub mod assemble;
pub mod basesync;
pub mod bind;
pub mod cleanup;
pub mod config;
pub mod db;
pub mod decisions;
pub mod design;
pub mod detect;
pub mod doc;
pub mod done;
pub mod durable;
pub mod flow;
pub mod gate;
pub mod gc;
pub mod git;
pub mod hint;
pub mod hook;
pub mod ingest;
pub mod lean;
pub mod orca;
pub mod pipeline;
pub mod plan_review;
pub mod procs;
pub mod push;
pub mod reclaim;
pub mod sha256;
pub mod spec;
pub mod stack;
pub mod stack_cleanup;
pub mod stats;
pub mod status;
pub mod store;
pub mod sweep;
pub mod trust;
pub mod ui;
pub mod usage;
pub mod view;
pub mod watch;
pub mod worker;
