//! Overseer: `sr` owns task state in SQLite and drives Orca workers.

#[macro_use]
pub mod out;

pub mod adjudicate;
pub mod app;
pub mod assemble;
pub mod basesync;
pub mod bind;
pub mod check;
pub mod cleanup;
pub mod config;
pub mod db;
pub mod decisions;
pub mod design;
pub mod detect;
pub mod doc;
pub mod done;
pub mod durable;
pub mod extras;
pub mod feature;
pub mod flow;
pub mod gate;
pub mod gc;
pub mod git;
pub mod goal;
pub mod handoff;
pub mod hint;
pub mod hook;
pub mod ingest;
pub mod interrupt;
pub mod jj;
pub mod lean;
pub mod needs;
pub mod orca;
pub mod overview;
pub mod pipeline;
pub mod plan_review;
pub mod procs;
pub mod project;
pub mod prompt_test;
pub mod push;
pub mod ready;
pub mod reclaim;
pub mod relay;
pub mod rerun;
pub mod role;
pub mod rounds;
pub mod sha256;
pub mod spec;
pub mod stack;
pub mod stack_cleanup;
pub mod stats;
pub mod status;
pub mod store;
pub mod supersede;
pub mod sweep;
pub mod trust;
pub mod ui;
pub mod ui_refresh;
pub mod usage;
pub mod view;
pub mod wake;
pub mod watch;
pub mod worker;

/// Ends a stopped unit-test run's processes; see the file.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[path = "../tests/support/watchdog.rs"]
mod watchdog;

/// Starts the watchdog before the test harness runs any test.
#[cfg(all(test, any(target_os = "linux", target_os = "macos")))]
#[used]
#[cfg_attr(target_os = "linux", unsafe(link_section = ".init_array"))]
#[cfg_attr(target_os = "macos", unsafe(link_section = "__DATA,__mod_init_func"))]
static START_WATCHDOG: extern "C" fn() = {
    extern "C" fn start() {
        watchdog::start();
    }
    start
};
