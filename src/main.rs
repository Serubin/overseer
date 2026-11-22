//! `sr`: the Overseer CLI.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use sr::app::{self, Ctx, InitArgs, StartArgs};
use sr::db;
use sr::done::DoneWhen;

#[derive(Parser)]
#[command(
    name = "sr",
    version,
    about = "Overseer: coordinate Claude workers on top of Orca"
)]
struct Cli {
    /// SQLite database path [env: SR_DB] [default: ~/.local/share/overseer/sr.db]
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Register the current Orca workspace as a coordinator workspace.
    Init {
        /// Orca worktree selector for the coordinator workspace (e.g. path:/repo). Default: path:<git toplevel>.
        #[arg(long)]
        workspace: Option<String>,
        /// Claude config to trust the repo and its task worktrees in; repeatable.
        /// Default: ~/.claude-*/.claude.json
        #[arg(long = "claude-config", value_name = "PATH")]
        claude_configs: Vec<PathBuf>,
        /// Base branch for task worktrees. Default: origin's HEAD, else main/master.
        #[arg(long)]
        base: Option<String>,
        /// Objective for the Orca run.
        #[arg(long)]
        objective: Option<String>,
        /// When a task's work is done, so cleanup may remove it and sr may close it on its own.
        /// Required the first time; a rerun without it keeps the stored value.
        #[arg(long, value_enum)]
        done_when: Option<DoneWhenArg>,
    },
    /// Show or change the current workspace's repo settings.
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Manage tasks.
    #[command(subcommand)]
    Task(TaskCmd),
    /// Answer a worker's question (or escalation) and reply through Orca.
    Answer {
        /// Question id, Q-n.
        question: String,
        text: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// List open questions in the current workspace.
    Questions {
        /// Include answered questions.
        #[arg(long)]
        all: bool,
        /// Questions from every workspace, each labelled with its workspace path.
        #[arg(long)]
        all_workspaces: bool,
        #[arg(long)]
        json: bool,
        /// Workspace path or Orca id.
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Append a note to a task. Inside a task worktree the task comes from SR_TASK or the path.
    Note {
        /// `[T-n] <text>`
        #[arg(num_args = 1..=2, required = true, value_name = "ARGS")]
        args: Vec<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Serve the read-only status page on 127.0.0.1.
    Ui {
        /// Port to bind; 0 picks a random one. Without it, sr ui uses 7575, or a random port
        /// with a warning when 7575 is in use. The page's browser-side state is kept per port.
        #[arg(long)]
        port: Option<u16>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum DoneWhenArg {
    /// The task branch's tip is on its branch on origin.
    Pushed,
    /// Pushed, and a PR from that branch is open or merged (checked with `gh`).
    Pr,
    /// The work has landed on the repo's base.
    Merged,
}

impl From<DoneWhenArg> for DoneWhen {
    fn from(d: DoneWhenArg) -> Self {
        match d {
            DoneWhenArg::Pushed => DoneWhen::Pushed,
            DoneWhenArg::Pr => DoneWhen::Pr,
            DoneWhenArg::Merged => DoneWhen::Merged,
        }
    }
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Change a repo setting without rerunning `sr init`.
    Set {
        /// When a task's work is done; pushed and pr need an origin remote.
        #[arg(long, value_enum)]
        done_when: DoneWhenArg,
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show the repo's path, origin, base and done-when setting.
    Show {
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Build,
    Debug,
    Misc,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Build => "build",
            Kind::Debug => "debug",
            Kind::Misc => "misc",
        }
    }
}

#[derive(Subcommand)]
enum TaskCmd {
    /// Add a task to the current workspace; prints its id.
    Add {
        title: String,
        #[arg(long, value_enum, default_value = "misc")]
        kind: Kind,
        #[arg(long)]
        brief: Option<String>,
        /// Read the brief from a file, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        brief_file: Option<PathBuf>,
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// List tasks in the current workspace.
    List {
        /// All workspaces.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show one task with its questions and recent events.
    Show {
        task: String,
        #[arg(long)]
        json: bool,
    },
    /// Create the task worktree if needed, trust it, and start a worker.
    Start {
        task: String,
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Base branch for a new worktree (default: the repo's base).
        #[arg(long)]
        base: Option<String>,
        /// Start a new Orca task even if the last attempt failed (no --retry-of).
        #[arg(long)]
        fresh: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Mark a task done, release its settled and reported workers, and remove its worktree,
    /// branch and trust if the work meets the repo's done-when rule and the worktree is clean.
    Done {
        task: String,
        #[arg(long)]
        reason: Option<String>,
        /// Keep the worktree, branch and trust; still release settled worker terminals.
        #[arg(long)]
        keep_worktree: bool,
        /// Confirm that workers Orca no longer reports have ended, so cleanup may proceed.
        #[arg(long)]
        worker_ended: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Cancel a task, release its settled and reported workers, and remove its worktree,
    /// branch and trust if the work meets the repo's done-when rule and the worktree is clean.
    Cancel {
        task: String,
        #[arg(long)]
        reason: Option<String>,
        /// Keep the worktree, branch and trust; still release settled worker terminals.
        #[arg(long)]
        keep_worktree: bool,
        /// Confirm that workers Orca no longer reports have ended, so cleanup may proceed.
        #[arg(long)]
        worker_ended: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Retry cleanup for a done or canceled task, by the same rules as done and cancel.
    Cleanup {
        task: String,
        /// Keep the worktree, branch and trust; still release settled worker terminals.
        #[arg(long)]
        keep_worktree: bool,
        /// Confirm that workers Orca no longer reports have ended, so cleanup may proceed.
        #[arg(long)]
        worker_ended: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

fn run(cli: Cli) -> Result<()> {
    let db_path = match cli.db {
        Some(p) => p,
        None => db::default_path()?,
    };
    let mut ctx = Ctx::open(db_path)?;
    match cli.cmd {
        Cmd::Init {
            workspace,
            claude_configs,
            base,
            objective,
            done_when,
        } => app::init(
            &mut ctx,
            InitArgs {
                workspace,
                claude_configs,
                base,
                objective,
                done_when: done_when.map(Into::into),
            },
        ),
        Cmd::Repo(r) => match r {
            RepoCmd::Set {
                done_when,
                workspace,
            } => app::repo_set(&mut ctx, workspace.as_deref(), done_when.into()),
            RepoCmd::Show { json, workspace } => app::repo_show(&mut ctx, workspace.as_deref(), json),
        },
        Cmd::Task(t) => match t {
            TaskCmd::Add {
                title,
                kind,
                brief,
                brief_file,
                workspace,
            } => {
                let brief = app::read_brief(brief, brief_file)?;
                app::task_add(
                    &mut ctx,
                    workspace.as_deref(),
                    &title,
                    kind.as_str(),
                    &brief,
                )
            }
            TaskCmd::List {
                all,
                json,
                workspace,
            } => app::task_list(&mut ctx, workspace.as_deref(), all, json),
            TaskCmd::Show { task, json } => app::task_show(&mut ctx, &task, json),
            TaskCmd::Start {
                task,
                agent,
                base,
                fresh,
                confirm_workspace,
            } => app::task_start(
                &mut ctx,
                &task,
                StartArgs {
                    agent,
                    base,
                    fresh,
                    confirm_workspace,
                },
            ),
            TaskCmd::Done {
                task,
                reason,
                keep_worktree,
                worker_ended,
                confirm_workspace,
            } => app::task_finish(
                &mut ctx,
                &task,
                "done",
                reason.as_deref(),
                keep_worktree,
                worker_ended,
                confirm_workspace.as_deref(),
            ),
            TaskCmd::Cancel {
                task,
                reason,
                keep_worktree,
                worker_ended,
                confirm_workspace,
            } => app::task_finish(
                &mut ctx,
                &task,
                "canceled",
                reason.as_deref(),
                keep_worktree,
                worker_ended,
                confirm_workspace.as_deref(),
            ),
            TaskCmd::Cleanup {
                task,
                keep_worktree,
                worker_ended,
                confirm_workspace,
            } => app::task_cleanup(
                &mut ctx,
                &task,
                keep_worktree,
                worker_ended,
                confirm_workspace.as_deref(),
            ),
        },
        Cmd::Answer {
            question,
            text,
            confirm_workspace,
        } => app::answer(&mut ctx, &question, &text, confirm_workspace.as_deref()),
        Cmd::Questions {
            all,
            all_workspaces,
            json,
            workspace,
        } => app::questions(&mut ctx, workspace.as_deref(), all_workspaces, all, json),
        Cmd::Note {
            args,
            confirm_workspace,
        } => match args.as_slice() {
            [text] => app::note(&mut ctx, None, text, confirm_workspace.as_deref()),
            [task, text] => app::note(&mut ctx, Some(task), text, confirm_workspace.as_deref()),
            _ => unreachable!("clap enforces 1..=2 args"),
        },
        Cmd::Ui { port } => sr::ui::serve(&mut ctx, port),
    }
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("sr: {e:#}");
            ExitCode::FAILURE
        }
    }
}
