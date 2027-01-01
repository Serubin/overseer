//! `sr`: the Overseer CLI.

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::Result;
use clap::{ArgMatches, CommandFactory, FromArgMatches, Parser, Subcommand, ValueEnum};

use sr::adjudicate;
use sr::app::{self, Ctx, InitArgs, StartArgs};
use sr::config::Overrides;
use sr::doc;
use sr::done::DoneWhen;
use sr::flow::{self, AdvanceArgs};
use sr::rounds;
use sr::{db, errln, pipeline::Role};

/// Release builds set `SR_VERSION`; any other build reports the placeholder.
const VERSION: &str = match option_env!("SR_VERSION") {
    Some(v) if !v.is_empty() => v,
    _ => "0.0.0-dev",
};

#[derive(Parser)]
#[command(
    name = "sr",
    version = VERSION,
    about = "Overseer: coordinate Claude workers on top of Orca"
)]
struct Cli {
    /// SQLite database path [env: SR_DB] [default: ~/.local/share/overseer/sr.db]
    #[arg(long, global = true)]
    db: Option<PathBuf>,
    #[command(subcommand)]
    cmd: Cmd,
}

// One value is parsed per process, so the variants' sizes do not matter.
#[allow(clippy::large_enum_variant)]
#[derive(Subcommand)]
enum Cmd {
    /// Register the current Orca workspace as a Director workspace.
    Init {
        /// Orca worktree selector for the Director workspace (e.g. path:/repo). Default: path:<git toplevel>.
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
        /// Make this workspace the Director's home of a new project of that name; refused when
        /// the name exists.
        #[arg(long, value_name = "NAME", conflicts_with = "project")]
        new_project: Option<String>,
        /// Join an existing project: this repo's tasks then run on the project's run, and the
        /// project's Director covers them without --confirm-workspace. Run it from the
        /// Director's chat.
        #[arg(long, value_name = "NAME")]
        project: Option<String>,
    },
    /// Show or change the current workspace's repo settings.
    #[command(subcommand)]
    Repo(RepoCmd),
    /// Roles: which chat is a project's Director or the Chief of Staff.
    #[command(subcommand)]
    Role(RoleCmd),
    /// Feature chats: a chat that runs one design's tasks, beside the Director or in its own
    /// worktree.
    #[command(subcommand)]
    Feature(FeatureCmd),
    /// Handoffs: an idea passed from the Chief of Staff to a Director, in the user's own words.
    #[command(subcommand)]
    Handoff(HandoffCmd),
    /// Needs-you items: each stop that waits for the user, asked once by one chat.
    #[command(subcommand)]
    Needs(NeedsCmd),
    /// Where every project and ungrouped repo stands: what needs the user first, then work in
    /// progress, then which chats are closed.
    Overview {
        #[arg(long)]
        json: bool,
    },
    /// Manage tasks.
    #[command(subcommand)]
    Task(TaskCmd),
    /// Goals: what a project's tasks add up to. For display only.
    #[command(subcommand)]
    Goal(GoalCmd),
    /// Stacks: ordered, named groups of tasks that build on one another. These commands read
    /// and write sr's own records and local git only.
    #[command(subcommand)]
    Stack(StackCmd),
    /// Plans of build and debug tasks: workers submit them, the Director records the
    /// user's decision.
    #[command(subcommand)]
    Plan(PlanCmd),
    /// The user's decisions mined from the Director chat, which reviewers check the work
    /// against: see the log, mine it again, drop or add an entry.
    #[command(subcommand)]
    Decisions(DecisionsCmd),
    /// Doc tasks: specs, plans and designs kept as numbered revisions the user approves, never
    /// merged.
    #[command(subcommand)]
    Doc(DocCmd),
    /// Designs: the approved design docs and user requests that build and debug tasks are
    /// judged against, with the tasks linked to each and the "done" items no task covers.
    #[command(subcommand)]
    Design(DesignCmd),
    /// Design checker workers: rerun a command and submit the check of a result against its
    /// design (D-37); anyone: read a recorded check.
    #[command(subcommand)]
    Check(CheckCmd),
    /// Reviewer workers: submit a review verdict.
    #[command(subcommand)]
    Review(ReviewCmd),
    /// The decision at a task's failed-round limit (D-36).
    #[command(subcommand)]
    Round(RoundCmd),
    /// Validator workers: submit the validation gate's results.
    #[command(subcommand)]
    Validate(ValidateCmd),
    /// Adjudicator workers: rerun a failed validation step at the base or HEAD, and submit the
    /// rulings on which failed steps are real.
    #[command(subcommand)]
    Adjudicate(AdjudicateCmd),
    /// Delete build output (target/, node_modules/, ...) from task worktrees with no live
    /// worker, without closing any task. Skips a task whose worker may still be running.
    Gc {
        /// Show what would be deleted and how much space it would free; delete nothing.
        #[arg(long)]
        dry_run: bool,
        /// Every workspace, not only the current one (or its project).
        #[arg(long)]
        all: bool,
        /// Only this workspace, not its project. Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
        /// Only tasks in this status; repeatable. Replaces the default: todo, review, ready,
        /// failed, done and canceled. in_progress is always refused.
        #[arg(long = "status", value_name = "STATUS")]
        statuses: Vec<String>,
        /// Only parked tasks: ready, needs_attention, failed, done and canceled, the states
        /// automatic reclaim acts on. Conflicts with --status.
        #[arg(long, conflicts_with = "statuses")]
        parked: bool,
    },
    /// Watches: wait for a condition on a task, then run one fixed action, checked by a
    /// deterministic evaluator with no LLM. `--once` is the evaluator, for a timer.
    Watch(WatchArgs),
    /// Prompt tests: try one planner change on half of new tasks, split at random. Director
    /// only; refused from a worker.
    #[command(subcommand)]
    Test(TestCmd),
    /// Interrupts: the rules that stop a task for the user.
    #[command(subcommand)]
    Interrupt(InterruptCmd),
    /// Worker: record what you assumed instead of asking, when a later check would catch it.
    Assume {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The assumption.
        text: String,
    },
    /// Answer a worker's question (or escalation) and reply through Orca.
    Answer {
        /// Question id, Q-n.
        question: String,
        #[arg(required_unless_present = "needs", conflicts_with = "needs")]
        text: Option<String>,
        /// Use the answer the user gave the Chief of Staff, recorded on this item (N-n).
        #[arg(long, value_name = "ITEM")]
        needs: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// List open questions in the current workspace, or in every repo of its project.
    Questions {
        /// Include answered questions.
        #[arg(long)]
        all: bool,
        /// Questions from every workspace, each labelled with its workspace path.
        #[arg(long)]
        all_workspaces: bool,
        /// Only questions asked on this chat's Orca run, from every workspace unless
        /// --workspace is given.
        #[arg(long, conflicts_with_all = ["all_workspaces"])]
        mine: bool,
        #[arg(long)]
        json: bool,
        /// Workspace path or Orca id.
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Questions: close one that nobody can answer any more.
    #[command(subcommand)]
    Question(QuestionCmd),
    /// Append a note to a task. Inside a task worktree the task comes from SR_TASK or the path.
    Note {
        /// `[T-n] <text>`
        #[arg(num_args = 1..=2, required = true, value_name = "ARGS")]
        args: Vec<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Global settings: the model and effort each worker role runs on.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Claude Code hook entry points that sr registers for workers.
    #[command(subcommand, hide = true)]
    WorkerHook(WorkerHookCmd),
    /// Token usage of workers by task, role and model, read from their Claude transcripts.
    ///
    /// The weighted column is relative to the input price, not dollars: input + 1.25 × cache
    /// write + 0.1 × cache read + 5 × output, in input-token equivalents. It is not comparable
    /// across models with different prices.
    Stats {
        /// Every workspace.
        #[arg(long)]
        all: bool,
        /// Workspace path or Orca id.
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
        /// Only attempts started on or after this date (YYYY-MM-DD).
        #[arg(long, value_name = "DATE")]
        since: Option<String>,
        #[arg(long)]
        json: bool,
        /// First read usage for settled attempts in scope whose usage is unknown, not collected
        /// (they settled before sr tracked usage) or not recorded yet.
        #[arg(long)]
        backfill: bool,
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

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true)]
struct WatchArgs {
    /// Evaluate every pending watch once, then run base sync for repos that have it on; the
    /// timer's command (see the README). Exits 1 if a watch needs attention. Refused from a
    /// worker.
    #[arg(long)]
    once: bool,
    /// With --once: only this workspace's watches [env: SR_WORKSPACE]
    #[arg(long, env = "SR_WORKSPACE")]
    workspace: Option<String>,
    #[command(subcommand)]
    cmd: Option<WatchCmd>,
}

#[derive(Subcommand)]
enum WatchCmd {
    /// Director: add a watch. Pairs: `--when pr-ready T-n --then merge|notify`, `--when done
    /// T-n --then start T-m|notify`, `--when merged T-n --then rebase T-m|notify`. An acting
    /// watch (merge, start, rebase) first prints the exact action and a pin digest and stores
    /// nothing; rerun with `--confirm <digest>` to approve exactly that. Refused from a worker.
    Add {
        /// `<pr-ready|done|merged> <T-n>`
        #[arg(long, num_args = 2, value_names = ["CONDITION", "TASK"], required = true)]
        when: Vec<String>,
        /// `<merge|notify>`, `start <T-m>`, `rebase <T-m>` or `notify`
        #[arg(long, num_args = 1..=2, value_names = ["ACTION", "TASK"], required = true)]
        then: Vec<String>,
        /// With pr-ready: only the bottom K PRs of the task's spr stack.
        #[arg(long, value_name = "K")]
        count: Option<usize>,
        /// With `--then start`: the agent [default: claude]
        #[arg(long)]
        agent: Option<String>,
        /// With `--then start`: the model
        #[arg(long)]
        model: Option<String>,
        /// With `--then start`: the effort
        #[arg(long)]
        effort: Option<String>,
        /// At least 12 hex characters of the pin digest the preview printed.
        #[arg(long, value_name = "DIGEST")]
        confirm: Option<String>,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// List the workspace's pending, firing and needs_attention watches.
    List {
        /// Also fired and canceled watches.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show a watch: the approved pin, its state and reason, and every event.
    Show {
        watch: String,
        #[arg(long)]
        json: bool,
    },
    /// Director: cancel a pending or needs_attention watch. Refused from a worker.
    Cancel {
        watch: String,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Director: return a needs_attention watch to pending after the user re-approves it.
    /// Prints the current pin, its digest and its difference from the approved pin; an acting
    /// watch needs `--confirm <digest>`. Refused from a worker.
    ReArm {
        watch: String,
        #[arg(long, value_name = "DIGEST")]
        confirm: Option<String>,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum OnOff {
    On,
    Off,
}

#[derive(Subcommand)]
enum RepoCmd {
    /// Change a repo setting without rerunning `sr init`.
    #[command(group(
        clap::ArgGroup::new("setting")
            .required(true)
            .multiple(true)
            .args(["done_when", "gate", "clear_gate", "sync_base", "plan_approval", "jj"])
    ))]
    Set {
        /// When a task's work is done; pushed and pr need an origin remote.
        #[arg(long, value_enum)]
        done_when: Option<DoneWhenArg>,
        /// A command of the repo gate, run in order on an assembled stack's top layer once the
        /// user approves it. Repeatable; refused from a worker.
        #[arg(long = "gate", value_name = "COMMAND")]
        gate: Vec<String>,
        /// Unset the repo gate.
        #[arg(long, conflicts_with = "gate")]
        clear_gate: bool,
        /// Fast-forward the local base branch when origin's moves, from `sr watch --once`. Off
        /// by default; never rebases, resets or merges, and skips a base with commits of its
        /// own, a diverged base, or a checked-out base with changes. Refused from a worker.
        #[arg(long, value_enum, value_name = "on|off")]
        sync_base: Option<OnOff>,
        /// Who approves the plan of tasks added from now on: the user, or (auto, the default)
        /// a passing plan review unless an interrupt rule applies. Fixed when a task is added.
        /// Refused from a worker.
        #[arg(long, value_enum, value_name = "auto|user")]
        plan_approval: Option<PlanApprovalArg>,
        /// Experimental. `checkout` notices when jj rewrites a task's branch from your own
        /// checkout, and never counts a pass for a rewritten commit. `workers` also gives each
        /// worker a jj workspace; it refuses stacks and non-Claude workers, and cannot be
        /// switched while tasks still hold worktrees. Needs jj 0.48 or newer and a colocated
        /// repo. Off by default. Refused from a worker.
        #[arg(long, value_enum, value_name = "off|checkout|workers")]
        jj: Option<JjArg>,
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show the repo's path, origin, base, done-when, gate, base sync and jj settings.
    Show {
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum PlanApprovalArg {
    /// A plan that passes its review and the design check is approved by sr, not the user.
    Auto,
    /// Every plan waits for the user.
    User,
}

impl PlanApprovalArg {
    fn as_str(self) -> &'static str {
        match self {
            PlanApprovalArg::Auto => "auto",
            PlanApprovalArg::User => "user",
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum JjArg {
    /// No jj code runs. The default.
    Off,
    /// Notice when jj rewrites a task's branch.
    Checkout,
    /// Experimental: jj workspaces for workers.
    Workers,
}

impl JjArg {
    fn mode(self) -> sr::jj::Mode {
        match self {
            JjArg::Off => sr::jj::Mode::Off,
            JjArg::Checkout => sr::jj::Mode::Checkout,
            JjArg::Workers => sr::jj::Mode::Workers,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Build,
    Debug,
    Misc,
    /// A spec, plan, design or decision record: written, approved and stored, never merged.
    Doc,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Build => "build",
            Kind::Debug => "debug",
            Kind::Misc => "misc",
            Kind::Doc => "doc",
        }
    }
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Print every setting, its effective value and where it came from (default or file).
    /// The file is $SR_CONFIG, else $XDG_CONFIG_HOME/sr/config.toml, else
    /// ~/.config/sr/config.toml.
    Show {
        #[arg(long)]
        json: bool,
    },
    /// Set one key in the config file, keeping its other content. Keys: <role>.model and
    /// <role>.effort for planner, builder, reviewer, re-review and validator;
    /// coordinator.subagent_model and coordinator.code_review_model;
    /// pipeline.max_failed_rounds (1 to 20, default 2); decisions.enabled, .model, .effort
    /// and .timeout_secs (10 to 1800, default 180); lean.enabled, lean.claude_md and
    /// lean.worker_rules; and hooks.enabled (true or false), which turns the worker hooks on or
    /// off: the Stop hook that holds a worker until it hands back to sr or Orca, and the
    /// SessionStart hook that re-injects task state after compaction.
    Set { key: String, value: String },
}

#[derive(Subcommand)]
enum StackCmd {
    /// Director: create the stack if the name is new (with its stack task), then add tasks in
    /// the order given, on top or at --at. Refused if a task would sit below a task it is built
    /// on, or from a worker.
    Add {
        name: String,
        /// Tasks to add, bottom first: build, debug or misc tasks of this workspace, open and
        /// in no other stack.
        #[arg(required = true, value_name = "TASK")]
        tasks: Vec<String>,
        /// Insert at this position (1 to the member count + 1) instead of on top.
        #[arg(long, value_name = "K")]
        at: Option<usize>,
        /// Trunk branch of a new stack [default: the repo's base]; not for an existing stack.
        #[arg(long, value_name = "BRANCH")]
        trunk: Option<String>,
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: move a member to another position. Refused if it would sit below a task it
    /// is built on, or above one built on it.
    Move {
        name: String,
        task: String,
        /// New position, 1 to the member count.
        #[arg(long, value_name = "K")]
        to: usize,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: take a member out of the stack. Refused while another member is built on it.
    Remove {
        name: String,
        task: String,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: send a member at awaiting_assembly back to its builder with a note, through
    /// the builder fix round (review and validation run again). The note is untrusted data in
    /// the builder's spec. Refused from a worker, and for a task at any other stage.
    SendBack {
        name: String,
        task: String,
        /// The note: what the builder must fix. A UTF-8 file, 1 byte to 64 KiB.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
        /// Agent to start if the builder's terminal is gone.
        #[arg(long, default_value = "claude")]
        agent: String,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: build one squashed layer branch per member on the trunk, `sr/stack/s<id>-<name>/<k>-t-<n>`,
    /// and give the stack task a detached worktree at the top. Nothing is pushed. Refused from a
    /// worker, for an unready, dirty or running member, and after a push; a conflict or an empty
    /// layer stops it with a report that `sr stack send-back` can pass to the member's builder.
    Assemble {
        name: String,
        /// The message for one layer, instead of its first non-fixup commit's: `T-n=PATH`, a UTF-8
        /// file of 1 byte to 64 KiB. Repeatable, once per task.
        #[arg(long = "lead-message", value_name = "T-n=PATH")]
        lead_message: Vec<String>,
        /// The gate for this stack: commands one per line, a UTF-8 file of 1 byte to 16 KiB.
        /// Replaces the repo's gate for this stack from now on, and needs its own approval.
        #[arg(long = "gate-file", value_name = "PATH")]
        gate_file: Option<PathBuf>,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: push an assembled stack that passed the gate: every layer branch atomically
    /// (create-only on the first push), one PR per layer with the approved text, one `gh stack
    /// link` for two or more PRs, then a check through GitHub's API. A by-hand stack's PRs open
    /// ready and need `--sha` from `sr stack show <name> --push-plan`, which the user has seen.
    /// A design stack's PRs open as drafts with no sha (any PR it finds ready goes back to draft
    /// first, or nothing is sent); in a repo that refuses drafts, PRs that `sr stack ready` opened
    /// stay ready and a push to them needs the plan's `--sha`. Rerun to finish an interrupted
    /// push. Refused from a worker.
    Push {
        name: String,
        /// At least 12 hex characters of the push plan's sha256.
        #[arg(long, value_name = "HEX")]
        sha: Option<String>,
        /// A by-hand stack only: push although a design this stack completes has no passing
        /// check, recording the user's words. A design stack uses `sr stack ready` for this.
        #[arg(long, value_name = "WORDS")]
        despite_design_check: Option<String>,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: mark a design stack's draft PRs ready, once the whole-design check passed on
    /// the assembly they hold. Without `--sha` it prints the check result and each PR as GitHub
    /// shows it (number, commit, title, body) with the plan's sha256; the user sees that. `--sha`
    /// runs it; a rerun with the same sha finishes a partial run. In a repo that refuses drafts it
    /// opens each missing PR with the printed text instead. `--despite-design-check` goes past a
    /// check that did not pass, only on the user's word, for this assembly alone. `--undo` turns
    /// the PRs back to draft without a push. Refused from a worker.
    Ready {
        name: String,
        /// At least 12 hex characters of the readiness plan's sha256.
        #[arg(long, value_name = "HEX", conflicts_with = "undo")]
        sha: Option<String>,
        /// Mark ready although the design check did not pass, recording the user's words.
        #[arg(long, value_name = "WORDS", conflicts_with = "undo")]
        despite_design_check: Option<String>,
        /// Turn every open PR back to draft; changes nothing in a repo that refuses drafts.
        #[arg(long)]
        undo: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Director: clean up a closed stack task: its worktree, local layer refs, and the layer
    /// branches on origin whose PR merged and whose work landed (each only at the sha sr pushed,
    /// with no open PR based on it). Deletes on origin: only on the user's go-ahead. Refused
    /// from a worker and while the stack task is open.
    Cleanup {
        name: String,
        /// Keep the layer branches on origin.
        #[arg(long)]
        keep_remote: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// List the workspace's stacks.
    List {
        /// Stacks of every workspace.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show a stack's members bottom to top, from the database and local git.
    Show {
        name: String,
        #[arg(long)]
        json: bool,
        /// Print the exact push plan (branches, shas, PR titles and bodies) and its sha256
        /// instead; writes nothing.
        #[arg(long, conflicts_with = "json")]
        push_plan: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum WorkerHookCmd {
    /// Stop hook: block a worker's stop until it has handed back to sr or Orca. Reads the hook
    /// input from stdin; always exits 0.
    Stop,
    /// SessionStart hook for source `compact`: print the task state a worker needs after its
    /// context was compacted, as `additionalContext`. Reads the hook input from stdin; always
    /// exits 0, and prints nothing for a session that is not a running sr dispatch.
    SessionStart,
    /// PreToolUse hook: snapshot the repo's worktrees before a Bash call that runs `git worktree
    /// add`, and refuse a subagent's worktree isolation. Reads the hook input from stdin; always
    /// exits 0.
    PreTool,
    /// PostToolUse and PostToolUseFailure hook: record the worktrees a Bash call added. Reads the
    /// hook input from stdin; always exits 0 and prints nothing.
    PostTool,
    /// Print the state `session-start` injects for one dispatch, with no size cap.
    Context {
        /// The dispatch id (`ctx_...`).
        #[arg(long)]
        dispatch: String,
    },
}

#[derive(Subcommand)]
enum PlanCmd {
    /// Worker: store a new plan revision for this task (from SR_TASK or the worktree). The plan
    /// needs a Scope section (edge cases and threat model in scope, and what is out of scope)
    /// and a VALIDATION section listing the exact commands and checks that must pass.
    Submit {
        /// The plan file, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
    /// Print the latest plan revision, its sha256 and the user's decision.
    Status {
        /// Task id; default: SR_TASK or the enclosing task worktree.
        task: Option<String>,
    },
    /// Print a plan: revision, sha256, decision, VALIDATION steps and full text.
    Show {
        /// Task id; default: SR_TASK or the enclosing task worktree.
        task: Option<String>,
        /// Revision to show (default: the latest).
        #[arg(long)]
        rev: Option<i64>,
        /// Leave out the full text.
        #[arg(long)]
        summary: bool,
        #[arg(long)]
        json: bool,
    },
    /// Director: record that the user approved the latest revision and relay it. A builder
    /// that wrote the plan builds it; after a planner, approve starts a fresh builder. Refused
    /// from a task worktree or with SR_TASK set.
    Approve {
        task: String,
        /// The revision the user approved; must be the latest.
        #[arg(long)]
        rev: i64,
        /// At least 12 hex characters of the sha256 the user was shown.
        #[arg(long)]
        sha: String,
        /// Agent for the builder started after a planner [default: claude].
        #[arg(long)]
        agent: Option<String>,
        /// Model for the builder started after a planner, instead of builder.model.
        #[arg(long)]
        model: Option<String>,
        /// Effort for the builder started after a planner, instead of builder.effort.
        #[arg(long)]
        effort: Option<String>,
        /// Approve a revision whose plan review has not passed; recorded as plan_review_skipped.
        #[arg(long)]
        skip_review: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: replace only the VALIDATION section of the approved plan, for the user to
    /// approve, when a step is already known to be wrong. The new revision must equal the
    /// approved one outside that section (sr checks it); approving it keeps the build and a
    /// passed review while HEAD is still the reviewed commit, and the next `sr task advance`
    /// runs the gate on the new steps. Accepted at building, reviewing, awaiting_review,
    /// review_failed, review_incomplete, awaiting_validation, validation_incomplete,
    /// validation_failed and step_invalid. Refused from a task worktree or with SR_TASK set.
    AmendValidation {
        task: String,
        /// The new lines under the VALIDATION heading (the heading stays), or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: record that the user wants changes to the latest revision, and relay them.
    RequestChanges {
        task: String,
        #[arg(long)]
        rev: i64,
        /// At least 12 hex characters of the sha256 the user was shown.
        #[arg(long)]
        sha: String,
        /// The changes the user asked for.
        changes: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum DecisionsCmd {
    /// Print the decisions in force for a task: the latest successful mining, minus drops, plus
    /// the user's additions. Each has a key, the time the user wrote it and their words.
    Show {
        task: String,
        /// Also the dropped entries, the edit history with who made each, and every mining.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
    },
    /// Director: mine the task's chats now and show the result, so the log can be checked
    /// before a review. Reviews mine on their own. Refused from a worker.
    Mine {
        task: String,
        #[arg(long)]
        json: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: drop a mined entry that is wrong or does not bear on the task. A later
    /// mining that quotes the same span stays dropped. Refused from a worker.
    Drop {
        task: String,
        /// The entry's key, as `show` lists it.
        key: String,
        /// Why the entry goes.
        #[arg(long)]
        reason: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: bring back a dropped entry. Refused from a worker.
    Restore {
        task: String,
        key: String,
        #[arg(long)]
        reason: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: keep a decision a review rated superseded, because it still stands. Only at
    /// awaiting_decision_confirm, for a key that waits there; the kept decision then counts as a
    /// failed review and the builder fixes it. Refused from a worker.
    Keep {
        task: String,
        /// The decision's key, as `sr task show` lists it under the hold.
        key: String,
        /// Why it still stands. Your own words: never paste the user's.
        #[arg(long)]
        reason: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: add a decision the miner missed, in the user's own words. Refused from a
    /// worker.
    Add {
        task: String,
        /// The user's words, verbatim (at most 1000 characters). With --from, an exact
        /// substring of that entry's words: the part that survives a later decision.
        #[arg(long)]
        quote: String,
        /// Take the words from this entry's key (in force, dropped, or reported superseded by
        /// a review); the entry gets that entry's time unless --at is given.
        #[arg(long, value_name = "KEY")]
        from: Option<String>,
        /// When the user said it, as a UTC timestamp such as 2026-12-08T20:21:00Z [default: now,
        /// or the --from entry's time].
        #[arg(long, value_name = "TIMESTAMP")]
        at: Option<String>,
        /// Why the entry is added.
        #[arg(long)]
        reason: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum DesignCmd {
    /// List the workspace's design docs with their approved revision, linked tasks and the
    /// number of "done" items no task covers.
    List {
        /// Design docs of every workspace.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Show a design doc task (or a task added with --request): its revision and sha, the
    /// chain of replacements, each "done" item with the tasks covering it, and the items no
    /// task covers.
    Show {
        task: String,
        #[arg(long)]
        json: bool,
        /// Record the user's word that a done task's work is on the trunk, when sr cannot see
        /// it. Refused from a worker.
        #[arg(long, value_name = "T-n")]
        confirm_landed: Option<String>,
    },
    /// Director: start a fresh checker on a whole design, once every task that covers it has
    /// landed or is in one assembled stack that passed its gate. Refused from a worker.
    Check {
        task: String,
        #[arg(long, default_value = "claude")]
        agent: String,
        /// Model for the checker instead of design-checker.model.
        #[arg(long)]
        model: Option<String>,
        /// Effort for the checker instead of design-checker.effort.
        #[arg(long)]
        effort: Option<String>,
    },
}

#[derive(Subcommand)]
enum CheckCmd {
    /// Design checker: run a command in a throwaway clone at the commit under check. At most 4
    /// per item and 30 per attempt.
    Exec {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The "done" item the rerun is evidence for.
        #[arg(long)]
        item: i64,
        /// Seconds, at most adjudicate.rerun_timeout_secs.
        #[arg(long)]
        timeout: Option<u64>,
        /// The command: one string run by `sh -c`, or words that are quoted.
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Design checker: submit the report, one row per item with evidence.
    Submit {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The JSON report, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
    /// Print the newest recorded check of a task, a `check` task or a design.
    Show {
        task: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DocCmd {
    /// Worker: store a new revision of this task's doc (task from SR_TASK or the worktree) and
    /// mirror it to <data dir>/docs/<repo>/T-<n>-<slug>.md. Refused when the worktree carries
    /// commits or changes: a doc worker changes nothing in the repo.
    Submit {
        /// The markdown file, or `-` for stdin.
        file: PathBuf,
    },
    /// List the workspace's doc tasks with their latest revision, or one task's revisions.
    List {
        /// Task id: list its revisions.
        task: Option<String>,
        /// Doc tasks of every workspace.
        #[arg(long)]
        all: bool,
        #[arg(long)]
        json: bool,
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Print a doc revision with its sha256, decision and the mirror file's path, which a later
    /// brief can cite.
    Show {
        /// Task id; default: SR_TASK or the enclosing task worktree.
        task: Option<String>,
        /// Revision to show (default: the latest).
        #[arg(long)]
        rev: Option<i64>,
        /// Leave out the full text.
        #[arg(long)]
        summary: bool,
        #[arg(long)]
        json: bool,
    },
    /// Print a unified diff between two revisions.
    Diff {
        /// Task id; default: SR_TASK or the enclosing task worktree.
        task: Option<String>,
        #[arg(long)]
        from: i64,
        /// Default: the latest revision.
        #[arg(long)]
        to: Option<i64>,
    },
    /// Director: record that the user approved the latest revision. That closes the task: a
    /// doc has no branch to push and no done-when rule. Refused from a task worktree or with
    /// SR_TASK set.
    Approve {
        task: String,
        /// The revision the user approved; must be the latest.
        #[arg(long)]
        rev: i64,
        /// At least 12 hex characters of the sha256 the user was shown.
        #[arg(long)]
        sha: String,
        /// Approve a --review task whose review has not passed.
        #[arg(long)]
        skip_review: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: record that the user wants changes to the latest revision, and relay them.
    RequestChanges {
        task: String,
        #[arg(long)]
        rev: i64,
        /// At least 12 hex characters of the sha256 the user was shown.
        #[arg(long)]
        sha: String,
        /// The changes the user asked for.
        changes: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum TestCmd {
    /// Director: propose a test. Stores it and prints its id, a summary and a digest. Nothing
    /// changes until the user approves and `sr test start` runs.
    Propose {
        /// The planner change to try.
        #[arg(long, value_enum)]
        change: sr::prompt_test::Change,
        /// What the test measures in the first plan review.
        #[arg(long, value_enum)]
        measure: sr::prompt_test::Measure,
        /// Tasks per group, 1 to 500.
        #[arg(long)]
        size: i64,
        /// Only tasks in this project; repeatable. Default: every repo.
        #[arg(long = "project", value_name = "NAME")]
        projects: Vec<String>,
        /// What a better result leads to.
        #[arg(long)]
        if_better: String,
        /// What no clear difference leads to.
        #[arg(long)]
        if_no_difference: String,
        /// What a worse result leads to.
        #[arg(long)]
        if_worse: String,
    },
    /// Director: record that the user approved the start of a test. Give the digest that
    /// `propose` printed.
    Approve {
        /// Test id, PT-n.
        test: String,
        /// At least 12 hex characters of the digest.
        #[arg(long, value_name = "DIGEST")]
        digest: String,
    },
    /// Director: open an approved test. Refused with no approval, while another test is open,
    /// and for the first test if plan reviews shifted after the marks went live.
    Start {
        /// Test id, PT-n.
        test: String,
    },
    /// Director: end a test. New tasks get today's prompt; tasks already in the changed group
    /// keep their wording.
    Stop {
        /// Test id, PT-n.
        test: String,
        /// Why it ends.
        #[arg(long)]
        reason: String,
    },
    /// Director: show a test, the open one by default: change, measure, size, state and tasks
    /// per group. Shows no results.
    Status {
        /// Test id, PT-n.
        test: Option<String>,
    },
}

#[derive(Subcommand)]
enum InterruptCmd {
    /// Worker (builder, planner, reviewer or validator): an interrupt rule applies; the task
    /// waits for the user.
    Raise {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The rule that applies.
        #[arg(long, value_enum)]
        rule: sr::interrupt::Rule,
        /// Why it applies, in the user's terms.
        #[arg(long)]
        why: String,
    },
    /// Director: record the user's answer and relay it to the worker that raised it.
    Answer {
        /// Interrupt id, I-n.
        interrupt: String,
        /// The user's answer.
        #[arg(required_unless_present = "needs", conflicts_with = "needs")]
        text: Option<String>,
        /// Use the answer the user gave the Chief of Staff, recorded on this item (N-n).
        #[arg(long, value_name = "ITEM")]
        needs: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// An interrupt and whether it is answered.
    Show {
        /// Interrupt id, I-n.
        interrupt: String,
    },
}

#[derive(Subcommand)]
enum ReviewCmd {
    /// Reviewer: record the verdict. JSON: {"result":"pass|fail","findings":[{"severity":
    /// "blocker|should_fix|minor|follow_up","area":"code|plan|brief","location":"path:line",
    /// "summary":"...","detail":"..."}]}. A review fails if and only if it has a blocker or
    /// should_fix finding: a `fail` without one, or a `pass` with one, is rejected.
    /// Rejected if HEAD moved; refused, with restore commands, if only tracked files changed.
    Submit {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The JSON report, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum RoundCmd {
    /// Round decider: record what happens next. JSON: {"decision":"retry|replan|ask_user",
    /// "reason":"...","progress":{"closed":"r2.1","quote":"..."}}. A retry must name a failure
    /// of the round before the latest that is gone. Rejected if HEAD or a tracked file changed.
    Decide {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The JSON decision, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RerunSide {
    /// The commit the validator pinned as the base.
    Base,
    /// The commit the gate judged.
    Head,
}

#[derive(Subcommand)]
enum AdjudicateCmd {
    /// Adjudicator: rerun a failed step in an isolated clone (never the task worktree) at the
    /// pinned base or the judged HEAD. sr records the command, exit status and output, which
    /// is the evidence a `not_real` ruling can cite. Steps the validator refused are never
    /// rerun. The command runs under `sh -c` with the clone as its cwd; one argument is the
    /// shell string itself, several are quoted into one.
    Exec {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The step's number in the plan's VALIDATION list; it must be one you rule on.
        #[arg(long)]
        step: usize,
        /// Which commit to run at.
        #[arg(long = "at", value_enum)]
        at: RerunSide,
        /// Seconds before the command's process group is killed; it can only lower the
        /// configured `adjudicate.rerun_timeout_secs`.
        #[arg(long)]
        timeout: Option<u64>,
        #[arg(last = true, required = true)]
        command: Vec<String>,
    },
    /// Adjudicator: record the rulings. JSON: {"rulings":[{"step":3,"ruling":
    /// "real|not_real|unsure","reason":"gate_cannot_run|fails_at_base|step_wrong|external_change",
    /// "action":"waive|fix","evidence":[{"kind":"rerun","base":12,"head":13},{"kind":"refused"},
    /// {"kind":"plan_fact","quote":"..."}],"why":"...","new_step":"...","assertion_old":"...",
    /// "assertion_new":"...","fix_check":14}]}: one ruling per failed step. `not_real` needs
    /// evidence sr can check, or it is rejected and you rule `unsure`. A fix ruling makes sr
    /// amend the plan's VALIDATION section at once, within the configured cap. Rejected if HEAD
    /// or a tracked file changed.
    Submit {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The JSON report, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
}

#[derive(Subcommand)]
enum ValidateCmd {
    /// Validator: record each step's result. JSON: {"steps":[{"step":1,"result":
    /// "pass|fail|step_invalid","evidence":"...","observed":"..."}]}, one entry per VALIDATION
    /// step of the approved plan; the gate passes only if all pass. `step_invalid` is for a step
    /// that is itself wrong, never for one the code fails; it needs evidence and may carry
    /// `observed` (what the step showed when run correctly), and it goes to the user, not the
    /// builder. Rejected if HEAD moved; refused, with restore commands, if only tracked files
    /// changed.
    Submit {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The JSON report, or `-` for stdin.
        #[arg(long, value_name = "PATH")]
        file: PathBuf,
    },
    /// Builder or reviewer: flag a VALIDATION step you believe is itself wrong. It changes no
    /// stage; `sr task show` and `sr task list` show it, and `sr task advance` holds the gate
    /// until the Director amends the step or overrides the flag. Do not edit the plan or
    /// work around the step.
    Suspect {
        /// Your dispatch id, from the Orca preamble.
        #[arg(long)]
        dispatch: String,
        /// The step's number in the plan's VALIDATION list.
        #[arg(long)]
        step: usize,
        /// Why it is wrong: quote the step and say what it prints or contradicts (at most 4 KiB).
        #[arg(long)]
        evidence: String,
    },
    /// Director: record that the user accepts a validation's step_invalid results. Real
    /// failures in the same verdict then go to the builder (`sr task advance`); with none, the
    /// task is ready.
    Accept {
        task: String,
        /// The validator's dispatch id, as `sr task show` lists it.
        #[arg(long)]
        dispatch: String,
        /// For a verdict an adjudication left to the user: the failed steps that are real and go
        /// to the builder (comma separated). Without it the user waives the adjudication's
        /// unsure steps and applies its proposed fixes.
        #[arg(long, value_delimiter = ',', value_name = "STEPS")]
        real: Vec<usize>,
        /// A note recorded with the decision.
        #[arg(long)]
        note: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Director: record that the user wants a new plan revision because a validation step is
    /// wrong. `sr task start` then starts the planner, which reads the evidence in
    /// `sr plan status`.
    Revise {
        task: String,
        /// The validator's dispatch id, as `sr task show` lists it.
        #[arg(long)]
        dispatch: String,
        /// The changes the user wants.
        changes: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

// One value is parsed per process, so the variants' sizes do not matter.
#[allow(clippy::large_enum_variant)]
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
        /// Doc tasks only: one review of the first revision before the user sees it, then
        /// re-reviews of the changes.
        #[arg(long)]
        review: bool,
        /// Make the task from this handoff (H-n): its words go into the brief, or become the
        /// request of a build or debug task. Refused from a worker.
        #[arg(long, value_name = "HANDOFF")]
        handoff: Option<String>,
        /// Bind the task to this chat's Orca run (created if the chat has none), so its
        /// workers wake only this chat.
        #[arg(long)]
        local_bind: bool,
        /// Add the task as the top member of this existing stack (see `sr stack add`).
        #[arg(long, value_name = "NAME")]
        stack: Option<String>,
        /// Doc tasks only: the document is a design (a goal, key decisions, what must not
        /// change, and numbered "done" items), checked when it is submitted.
        #[arg(long)]
        design_doc: bool,
        /// With --design-doc: the approved design (T-n) this one replaces.
        #[arg(long, value_name = "TASK", requires = "design_doc")]
        revises: Option<String>,
        /// Build and debug tasks: the approved design doc (T-n) the task is judged against.
        /// Needs --covers and a brief.
        #[arg(long, value_name = "TASK", requires = "covers")]
        design: Option<String>,
        /// With --design: the numbers of the design's "done" items this task covers, e.g. 1,3.
        #[arg(long, value_delimiter = ',', value_name = "N,...", requires = "design")]
        covers: Vec<i64>,
        /// Build and debug tasks: the user's request, in their words, as the design. Needs
        /// --goal and --done. Refused from a worker.
        #[arg(long, value_name = "TEXT", conflicts_with_all = ["request_file", "design"])]
        request: Option<String>,
        /// Like --request, read from a file, or `-` for stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "design")]
        request_file: Option<PathBuf>,
        /// With --request: the goal, in one or two sentences.
        #[arg(long, value_name = "TEXT")]
        goal: Option<String>,
        /// With --request: one "done" item the result is checked against; repeat for each.
        #[arg(long, value_name = "ITEM")]
        done: Vec<String>,
        /// Put the task in this goal. Without it, the task takes the goal of its design, else
        /// of its stack. Refused from a worker.
        #[arg(long = "in", value_name = "G-N", conflicts_with = "new_goal")]
        in_goal: Option<String>,
        /// Create a goal of this name (at most 60 characters) and put the task in it. Needs
        /// --summary. Refused from a worker.
        #[arg(long, value_name = "NAME", requires = "summary")]
        new_goal: Option<String>,
        /// With --new-goal: the goal's one-line summary, at most 160 characters.
        #[arg(
            long,
            value_name = "LINE",
            requires = "new_goal",
            conflicts_with = "in_goal"
        )]
        summary: Option<String>,
        /// A short name for the task, at most 48 characters. Refused from a worker.
        #[arg(long, value_name = "TEXT")]
        short: Option<String>,
        /// What the task adds, in one line of at most 160 characters. Refused from a worker.
        #[arg(long, value_name = "LINE")]
        about: Option<String>,
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
    },
    /// Change a task's short name or summary line; empty text clears one. Refused from a
    /// worker.
    Name {
        task: String,
        /// At most 48 characters.
        #[arg(long)]
        short: Option<String>,
        /// One line, at most 160 characters.
        #[arg(long)]
        about: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Record that a task starts after another. For display only: it never starts a task.
    /// Refused from a worker.
    Link {
        task: String,
        #[arg(long, value_name = "TASK")]
        after: String,
        /// Take the link away.
        #[arg(long)]
        remove: bool,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// List tasks in the current workspace, or in every repo of its project.
    List {
        /// All workspaces.
        #[arg(long)]
        all: bool,
        /// Only tasks on this chat's Orca run, in every workspace unless --workspace is given.
        #[arg(long, conflicts_with = "all")]
        mine: bool,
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
        /// Base branch for a new worktree (default: the repo's base). With an origin it is
        /// fetched from there and always wins over a same-named local branch.
        #[arg(long, conflicts_with_all = ["base_local", "after"])]
        base: Option<String>,
        /// Start the new worktree from this local branch as it is: nothing is fetched.
        #[arg(long, value_name = "BRANCH", conflicts_with_all = ["base", "after"])]
        base_local: Option<String>,
        /// Start the new worktree from the branch of this task (T-n), as it is: nothing is
        /// fetched.
        #[arg(long, value_name = "TASK", conflicts_with_all = ["base", "base_local"])]
        after: Option<String>,
        /// Start a new Orca task even if the last attempt failed (no --retry-of).
        #[arg(long)]
        fresh: bool,
        /// Bind the task to this chat's Orca run (created if the chat has none) first; the
        /// binding is sticky for later commands on the task.
        #[arg(long)]
        local_bind: bool,
        /// With --local-bind, replace a run another chat bound; running workers keep their run.
        #[arg(long, requires = "local_bind")]
        take: bool,
        /// Model for this start instead of the role's configured one (`sr config show`).
        #[arg(long)]
        model: Option<String>,
        /// Effort for this start instead of the role's configured one.
        #[arg(long)]
        effort: Option<String>,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// Bind a task to this chat's Orca run without starting anything: its workers wake only
    /// this chat. A run is created if the chat has none.
    Bind {
        task: String,
        /// Replace a run another chat bound; running workers keep their run.
        #[arg(long)]
        take: bool,
    },
    /// Return a task to the workspace's Orca run. Running workers keep their run.
    Unbind { task: String },
    /// Take the next step of a build or debug task's pipeline: start the build of an approved
    /// plan, a fresh reviewer, the findings follow-up to the builder, or the validation gate.
    /// On a doc task with --review: start its review, or send the findings to its writer.
    Advance {
        task: String,
        /// Agent for a new reviewer, validator or builder terminal.
        #[arg(long, default_value = "claude")]
        agent: String,
        /// The user allowed another round after the failed-round or no-verdict limit.
        #[arg(long)]
        allow_another_round: bool,
        /// The user chose a new plan at the round limit of a build or debug task.
        #[arg(long, conflicts_with = "allow_another_round")]
        replan: bool,
        /// Start the validation gate although a builder or reviewer flagged a step as suspect
        /// (`sr validate suspect`); records the override.
        #[arg(long)]
        despite_suspect: bool,
        /// Model for the worker this starts instead of the role's configured one.
        #[arg(long)]
        model: Option<String>,
        /// Effort for the worker this starts instead of the role's configured one.
        #[arg(long)]
        effort: Option<String>,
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
        /// The task that takes this one's place, for display. Refused from a worker.
        #[arg(long, value_name = "TASK")]
        replaced_by: Option<String>,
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
    /// Retry cleanup for a done or canceled task, by the same rules as done and cancel. With
    /// --all, clean up every done or canceled task of the workspace that has something left and
    /// print what was removed, and what was kept and why.
    Cleanup {
        #[arg(required_unless_present = "all")]
        task: Option<String>,
        /// Every done or canceled task of the workspace; tasks kept with --keep-worktree stay.
        #[arg(long, conflicts_with_all = ["task", "worker_ended", "keep_worktree"])]
        all: bool,
        /// Keep the worktree, branch and trust; still release settled worker terminals.
        #[arg(long)]
        keep_worktree: bool,
        /// For a stack task: keep its layer branches on origin. Without it, cleaning up a stack
        /// task deletes the layer branches whose PR merged and whose work landed on the trunk.
        #[arg(long, conflicts_with = "all")]
        keep_remote: bool,
        /// Confirm that a worker has ended when sr's process probe cannot prove it: Orca keeps
        /// its terminal, reports it abandoned, or no longer reports it. Never covers a process
        /// sr can see.
        #[arg(long)]
        worker_ended: bool,
        /// Required to act on a task in another workspace (with --all: the workspace to clean
        /// up): that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
    /// List open tasks whose PRs merged or closed, or whose work landed on the trunk. With
    /// --apply, mark the merged and landed ones done and clean them up. Never cancels a task.
    Sweep {
        /// Mark merged and landed tasks done, then run cleanup on them.
        #[arg(long)]
        apply: bool,
        /// Required outside a workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum GoalCmd {
    /// Put tasks in a goal, or take them out with `none`; all or nothing. Refused from a
    /// worker.
    Set {
        /// G-n, or `none`.
        goal: String,
        #[arg(required = true, value_name = "TASK")]
        tasks: Vec<String>,
    },
    /// Change a goal's name or summary. Refused from a worker.
    Rename {
        goal: String,
        /// At most 60 characters.
        #[arg(long)]
        name: Option<String>,
        /// One line, at most 160 characters.
        #[arg(long)]
        summary: Option<String>,
    },
    /// The goals that cover the current workspace.
    List {
        /// Workspace path or Orca id [env: SR_WORKSPACE]
        #[arg(long, env = "SR_WORKSPACE")]
        workspace: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Show one goal: its summary, tasks and log.
    Show {
        goal: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum HandoffCmd {
    /// Chief of Staff: pass an idea to a Director, in the user's exact words, and wake it once.
    Add {
        /// The project whose Director takes it.
        #[arg(long, conflicts_with = "workspace")]
        project: Option<String>,
        /// A repo in no project: its own Director takes it.
        #[arg(long)]
        workspace: Option<String>,
        /// The user's words, exactly as they wrote them (a file, or `-` for stdin).
        #[arg(long, value_name = "PATH")]
        words_file: PathBuf,
        /// The Chief of Staff's own notes, kept apart from the words.
        #[arg(long, value_name = "PATH")]
        notes_file: Option<PathBuf>,
    },
    /// Print a handoff: the words, the notes, its state and the tasks made from it.
    Show { handoff: String },
    /// List the handoffs of this Director's repos.
    List {
        /// Every project.
        #[arg(long)]
        all: bool,
    },
    /// Director: give a handoff back to the Chief of Staff with a reason. Refused once a task
    /// is made from it.
    Return {
        handoff: String,
        #[arg(long, value_name = "PATH")]
        reason_file: PathBuf,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum YesNo {
    Yes,
    No,
}

#[derive(Subcommand)]
enum QuestionCmd {
    /// Director: close a question without answering it, once its worker has ended. Nothing is
    /// sent to Orca; history records who closed it and why. Refused while the worker may still
    /// be waiting (use `sr answer`), and from a worker.
    Close {
        /// Question id, Q-n.
        question: String,
        /// Why nobody can answer it any more.
        #[arg(long)]
        reason: String,
        /// Required to act on a task in another workspace: that workspace's path or Orca id.
        #[arg(long, value_name = "WORKSPACE")]
        confirm_workspace: Option<String>,
    },
}

#[derive(Subcommand)]
enum NeedsCmd {
    /// The chat that owns a task: file the stop that waits for the user. One stop is one item;
    /// filing it again returns the open one. An open `other`, `question` or `interrupt` item is
    /// replaced when its text or the given choices differ.
    File {
        task: String,
        #[arg(long, value_enum)]
        kind: sr::needs::Kind,
        /// With --kind interrupt: the interrupt, I-n.
        #[arg(long, value_name = "I-N")]
        interrupt: Option<String>,
        /// With --kind question: the question, Q-n.
        #[arg(long, value_name = "Q-N")]
        question: Option<String>,
        /// With --kind other: what the user is asked, at most 4,000 characters. The first line
        /// is the question, the rest is the reason.
        #[arg(long, value_name = "PATH")]
        about_file: Option<PathBuf>,
        /// With --kind other, question or interrupt: one choice to offer; pass 2 to 4 times. One
        /// line, at most 200 characters.
        #[arg(long = "choice", value_name = "TEXT")]
        choices: Vec<String>,
        /// Whether the user's last message started this chat's turn (yes), as opposed to mail
        /// from Orca (no). The Chief of Staff asks only when it is no.
        #[arg(long, value_enum)]
        user_here: YesNo,
    },
    /// Print an item, checking its pin. In the asking chat it also marks the item as shown, so
    /// the user's answer from then on can count; in the owning chat it says what to run.
    Show { item: String },
    /// Chief of Staff: take the user's dialog answer to an item from this chat's transcript.
    /// Takes no answer text: typed words never count.
    Answer { item: String },
    /// Owner: close an `other` item once its answer was acted on.
    Close { item: String },
}

#[derive(Subcommand)]
enum FeatureCmd {
    /// Director: record a feature chat for an approved design, when the user decided on one. The
    /// design's tasks stay with the Director until a chat runs `sr role claim feature`.
    Open {
        /// The design's doc task.
        task: String,
        /// Make the chat a worktree of its own, with its own entry in Orca's sidebar.
        #[arg(long)]
        worktree: bool,
        /// The label in the chat title ("<Project> Lead: <label>"); default: the design's title.
        #[arg(long)]
        name: Option<String>,
    },
    /// Director: take the design back from its feature chat. Refused while a worker runs on it.
    TakeBack { task: String },
}

#[derive(Subcommand)]
enum RoleCmd {
    /// Claim a role for this chat: it holds the Orca run sr stores for the role, its title is
    /// set, and the open work is printed. Run it when a chat starts, and after /clear.
    Claim {
        /// `director` (this workspace's project, or its repo), `chief-of-staff`, or `feature`.
        #[arg(value_enum)]
        role: RoleArg,
        /// For `feature`: the design's doc task (implied inside a feature worktree).
        task: Option<String>,
        /// Take the role from a chat that is still connected. Pass it only when the user asked
        /// for it: sr cannot check.
        #[arg(long)]
        take_over: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum RoleArg {
    Director,
    ChiefOfStaff,
    Feature,
}

impl Cmd {
    /// Whether the command changes state, so rerunning it to recover lost output is unsafe.
    fn changes_state(&self) -> bool {
        match self {
            Cmd::Init { .. }
            | Cmd::Answer { .. }
            | Cmd::Question(_)
            | Cmd::Note { .. }
            | Cmd::Assume { .. } => true,
            Cmd::Interrupt(i) => !matches!(i, InterruptCmd::Show { .. }),
            Cmd::Test(t) => !matches!(t, TestCmd::Status { .. }),
            Cmd::Repo(RepoCmd::Set { .. }) => true,
            Cmd::Repo(RepoCmd::Show { .. }) => false,
            Cmd::Role(_) | Cmd::Needs(_) | Cmd::Feature(_) => true,
            Cmd::Handoff(h) => matches!(h, HandoffCmd::Add { .. } | HandoffCmd::Return { .. }),
            Cmd::Overview { .. } => false,
            Cmd::Task(t) => match t {
                TaskCmd::Add { .. }
                | TaskCmd::Start { .. }
                | TaskCmd::Done { .. }
                | TaskCmd::Cancel { .. }
                | TaskCmd::Cleanup { .. }
                | TaskCmd::Bind { .. }
                | TaskCmd::Unbind { .. }
                | TaskCmd::Advance { .. }
                | TaskCmd::Name { .. }
                | TaskCmd::Link { .. } => true,
                TaskCmd::Sweep { apply, .. } => *apply,
                TaskCmd::List { .. } | TaskCmd::Show { .. } => false,
            },
            Cmd::Goal(g) => matches!(g, GoalCmd::Set { .. } | GoalCmd::Rename { .. }),
            Cmd::Stack(s) => !matches!(s, StackCmd::List { .. } | StackCmd::Show { .. }),
            Cmd::Plan(p) => match p {
                PlanCmd::Submit { .. }
                | PlanCmd::AmendValidation { .. }
                | PlanCmd::Approve { .. }
                | PlanCmd::RequestChanges { .. } => true,
                PlanCmd::Status { .. } | PlanCmd::Show { .. } => false,
            },
            Cmd::Design(d) => match d {
                DesignCmd::Check { .. } => true,
                DesignCmd::Show { confirm_landed, .. } => confirm_landed.is_some(),
                DesignCmd::List { .. } => false,
            },
            Cmd::Check(c) => !matches!(c, CheckCmd::Show { .. }),
            Cmd::Decisions(d) => !matches!(d, DecisionsCmd::Show { .. }),
            Cmd::Doc(d) => match d {
                DocCmd::Submit { .. } | DocCmd::Approve { .. } | DocCmd::RequestChanges { .. } => {
                    true
                }
                DocCmd::List { .. } | DocCmd::Show { .. } | DocCmd::Diff { .. } => false,
            },
            Cmd::Review(ReviewCmd::Submit { .. }) | Cmd::Validate(_) | Cmd::Adjudicate(_) => true,
            Cmd::Round(_) => true,
            Cmd::Config(ConfigCmd::Set { .. }) => true,
            Cmd::Config(ConfigCmd::Show { .. }) => false,
            Cmd::WorkerHook(_) => false,
            Cmd::Stats { backfill, .. } => *backfill,
            Cmd::Gc { dry_run, .. } => !dry_run,
            Cmd::Watch(w) => !matches!(&w.cmd, Some(WatchCmd::List { .. } | WatchCmd::Show { .. })),
            Cmd::Questions { .. } | Cmd::Ui { .. } => false,
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    match &cli.cmd {
        Cmd::Config(ConfigCmd::Show { json }) => return app::config_show(*json),
        Cmd::Config(ConfigCmd::Set { key, value }) => return app::config_set(key, value),
        Cmd::WorkerHook(WorkerHookCmd::Stop) => {
            // A panic must not block the stop; Claude Code reads exit 0 with no JSON as allow.
            if std::panic::catch_unwind(sr::hook::stop_main).is_err() {
                errln!("sr worker-hook: internal error; allowing stop");
            }
            return Ok(());
        }
        Cmd::WorkerHook(WorkerHookCmd::SessionStart) => {
            if std::panic::catch_unwind(sr::hook::session_start_main).is_err() {
                errln!("sr worker-hook: internal error; no context injected");
            }
            return Ok(());
        }
        Cmd::WorkerHook(WorkerHookCmd::PreTool) => {
            if std::panic::catch_unwind(sr::hook::pre_main).is_err() {
                errln!("sr worker-hook: internal error; letting the tool run");
            }
            return Ok(());
        }
        Cmd::WorkerHook(WorkerHookCmd::PostTool) => {
            if std::panic::catch_unwind(sr::hook::post_main).is_err() {
                errln!("sr worker-hook: internal error; nothing recorded");
            }
            return Ok(());
        }
        _ => {}
    }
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
            new_project,
            project,
        } => app::init(
            &mut ctx,
            InitArgs {
                workspace,
                claude_configs,
                base,
                objective,
                done_when: done_when.map(Into::into),
                project: new_project
                    .map(sr::project::InitArg::New)
                    .or_else(|| project.map(sr::project::InitArg::Join)),
            },
        ),
        Cmd::Role(RoleCmd::Claim {
            role,
            task,
            take_over,
        }) => sr::role::claim(
            &mut ctx,
            match role {
                RoleArg::Director => sr::role::Kind::Director,
                RoleArg::ChiefOfStaff => sr::role::Kind::ChiefOfStaff,
                RoleArg::Feature => sr::role::Kind::Feature,
            },
            task.as_deref(),
            take_over,
        ),
        Cmd::Feature(FeatureCmd::Open {
            task,
            worktree,
            name,
        }) => sr::feature::open(&mut ctx, &task, worktree, name.as_deref()),
        Cmd::Feature(FeatureCmd::TakeBack { task }) => sr::feature::take_back(&mut ctx, &task),
        Cmd::Handoff(h) => match h {
            HandoffCmd::Add {
                project,
                workspace,
                words_file,
                notes_file,
            } => sr::handoff::add(
                &mut ctx,
                sr::handoff::AddArgs {
                    project: project.as_deref(),
                    workspace: workspace.as_deref(),
                    words_file: &words_file,
                    notes_file: notes_file.as_deref(),
                },
            ),
            HandoffCmd::Show { handoff } => sr::handoff::show(&mut ctx, &handoff),
            HandoffCmd::List { all } => sr::handoff::list(&mut ctx, all),
            HandoffCmd::Return {
                handoff,
                reason_file,
            } => sr::handoff::return_to_chief(&mut ctx, &handoff, &reason_file),
        },
        Cmd::Needs(n) => match n {
            NeedsCmd::File {
                task,
                kind,
                interrupt,
                question,
                about_file,
                choices,
                user_here,
            } => sr::needs::file(
                &mut ctx,
                sr::needs::FileArgs {
                    task: &task,
                    kind,
                    interrupt: interrupt.as_deref(),
                    question: question.as_deref(),
                    about_file: about_file.as_deref(),
                    choices: &choices,
                    user_here: matches!(user_here, YesNo::Yes),
                },
            ),
            NeedsCmd::Show { item } => sr::needs::show(&mut ctx, &item),
            NeedsCmd::Answer { item } => sr::needs::answer(&mut ctx, &item),
            NeedsCmd::Close { item } => sr::needs::close(&mut ctx, &item),
        },
        Cmd::Overview { json } => sr::overview::run(&mut ctx, json),
        Cmd::Repo(r) => match r {
            RepoCmd::Set {
                done_when,
                gate,
                clear_gate,
                sync_base,
                plan_approval,
                jj,
                workspace,
            } => app::repo_set(
                &mut ctx,
                workspace.as_deref(),
                app::RepoSet {
                    done_when: done_when.map(Into::into),
                    gate,
                    clear_gate,
                    sync_base: sync_base.map(|s| matches!(s, OnOff::On)),
                    plan_approval: plan_approval.map(PlanApprovalArg::as_str),
                    jj: jj.map(JjArg::mode),
                },
            ),
            RepoCmd::Show { json, workspace } => {
                app::repo_show(&mut ctx, workspace.as_deref(), json)
            }
        },
        Cmd::Task(t) => match t {
            TaskCmd::Add {
                title,
                kind,
                brief,
                brief_file,
                review,
                handoff,
                local_bind,
                stack,
                design_doc,
                revises,
                design,
                covers,
                request,
                request_file,
                goal,
                done,
                in_goal,
                new_goal,
                summary,
                short,
                about,
                workspace,
            } => {
                if brief_file.as_deref().is_some_and(|p| p.as_os_str() == "-")
                    && request_file
                        .as_deref()
                        .is_some_and(|p| p.as_os_str() == "-")
                {
                    anyhow::bail!(
                        "--brief-file - and --request-file - both read stdin; use a file for one"
                    );
                }
                let request = match (request, request_file) {
                    (Some(r), _) => Some(r),
                    (None, Some(p)) => Some(sr::design::read_request(&p)?),
                    (None, None) => None,
                };
                let brief = app::read_brief(brief, brief_file)?;
                app::task_add(
                    &mut ctx,
                    app::TaskAdd {
                        workspace: workspace.as_deref(),
                        title: &title,
                        kind: kind.as_str(),
                        brief: &brief,
                        review,
                        local_bind,
                        stack: stack.as_deref(),
                        design: sr::design::AddDesign {
                            design_doc,
                            revises: revises.as_deref(),
                            design: design.as_deref(),
                            covers: &covers,
                            request: request.as_deref(),
                            goal: goal.as_deref(),
                            done: &done,
                        },
                        handoff: handoff.as_deref(),
                        labels: sr::goal::AddFlags {
                            goal: match (&in_goal, &new_goal, &summary) {
                                (Some(g), _, _) => sr::goal::GoalFlag::In(g),
                                (None, Some(name), Some(summary)) => {
                                    sr::goal::GoalFlag::New { name, summary }
                                }
                                _ => sr::goal::GoalFlag::None,
                            },
                            short: short.as_deref(),
                            about: about.as_deref(),
                        },
                    },
                )
            }
            TaskCmd::List {
                all,
                mine,
                json,
                workspace,
            } => app::task_list(&mut ctx, workspace.as_deref(), all, mine, json),
            TaskCmd::Bind { task, take } => sr::bind::bind(&mut ctx, &task, take),
            TaskCmd::Unbind { task } => sr::bind::unbind(&mut ctx, &task),
            TaskCmd::Show { task, json } => app::task_show(&mut ctx, &task, json),
            TaskCmd::Start {
                task,
                agent,
                base,
                base_local,
                after,
                fresh,
                local_bind,
                take,
                model,
                effort,
                confirm_workspace,
            } => app::task_start(
                &mut ctx,
                &task,
                StartArgs {
                    agent,
                    base,
                    base_local,
                    after,
                    fresh,
                    local_bind,
                    take,
                    confirm_workspace,
                    overrides: Overrides { model, effort },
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
                app::FinishArgs {
                    reason: reason.as_deref(),
                    keep_worktree,
                    worker_ended,
                    confirm: confirm_workspace.as_deref(),
                    replaced_by: None,
                },
            ),
            TaskCmd::Cancel {
                task,
                reason,
                replaced_by,
                keep_worktree,
                worker_ended,
                confirm_workspace,
            } => app::task_finish(
                &mut ctx,
                &task,
                "canceled",
                app::FinishArgs {
                    reason: reason.as_deref(),
                    keep_worktree,
                    worker_ended,
                    confirm: confirm_workspace.as_deref(),
                    replaced_by: replaced_by.as_deref(),
                },
            ),
            TaskCmd::Name {
                task,
                short,
                about,
                confirm_workspace,
            } => sr::goal::name_task(
                &mut ctx,
                &task,
                short.as_deref(),
                about.as_deref(),
                confirm_workspace.as_deref(),
            ),
            TaskCmd::Link {
                task,
                after,
                remove,
                confirm_workspace,
            } => sr::goal::link_after(
                &mut ctx,
                &task,
                &after,
                remove,
                confirm_workspace.as_deref(),
            ),
            TaskCmd::Advance {
                task,
                agent,
                allow_another_round,
                replan,
                despite_suspect,
                model,
                effort,
                confirm_workspace,
            } => flow::task_advance(
                &mut ctx,
                &task,
                AdvanceArgs {
                    agent: &agent,
                    allow_another_round,
                    replan,
                    despite_suspect,
                    confirm: confirm_workspace.as_deref(),
                    overrides: Overrides { model, effort },
                },
            ),
            TaskCmd::Cleanup {
                task,
                all,
                keep_worktree,
                keep_remote,
                worker_ended,
                confirm_workspace,
            } => match task {
                Some(task) if !all => app::task_cleanup(
                    &mut ctx,
                    &task,
                    app::CleanupArgs {
                        keep_worktree,
                        worker_ended,
                        keep_remote,
                        confirm: confirm_workspace.as_deref(),
                    },
                ),
                _ => app::task_cleanup_all(&mut ctx, confirm_workspace.as_deref()),
            },
            TaskCmd::Sweep {
                apply,
                confirm_workspace,
            } => sr::sweep::run(&mut ctx, apply, confirm_workspace.as_deref()),
        },
        Cmd::Goal(g) => match g {
            GoalCmd::Set { goal, tasks } => sr::goal::set(&mut ctx, &goal, &tasks),
            GoalCmd::Rename {
                goal,
                name,
                summary,
            } => sr::goal::rename(&mut ctx, &goal, name.as_deref(), summary.as_deref()),
            GoalCmd::List { workspace, json } => {
                sr::goal::list(&mut ctx, workspace.as_deref(), json)
            }
            GoalCmd::Show { goal, json } => sr::goal::show(&mut ctx, &goal, json),
        },
        Cmd::Stack(s) => match s {
            StackCmd::Add {
                name,
                tasks,
                at,
                trunk,
                workspace,
            } => sr::stack::add(
                &mut ctx,
                sr::stack::AddArgs {
                    name: &name,
                    tasks: &tasks,
                    at,
                    trunk: trunk.as_deref(),
                    workspace: workspace.as_deref(),
                },
            ),
            StackCmd::Move {
                name,
                task,
                to,
                workspace,
            } => sr::stack::move_to(&mut ctx, &name, &task, to, workspace.as_deref()),
            StackCmd::Remove {
                name,
                task,
                workspace,
            } => sr::stack::remove(&mut ctx, &name, &task, workspace.as_deref()),
            StackCmd::SendBack {
                name,
                task,
                file,
                agent,
                workspace,
            } => sr::stack::send_back_cmd(
                &mut ctx,
                &name,
                &task,
                &file,
                &agent,
                workspace.as_deref(),
            ),
            StackCmd::Assemble {
                name,
                lead_message,
                gate_file,
                workspace,
            } => sr::assemble::assemble_cmd(
                &mut ctx,
                &name,
                &lead_message,
                gate_file.as_deref(),
                workspace.as_deref(),
            ),
            StackCmd::Cleanup {
                name,
                keep_remote,
                workspace,
            } => sr::stack_cleanup::cleanup_cmd(&mut ctx, &name, keep_remote, workspace.as_deref()),
            StackCmd::List {
                all,
                json,
                workspace,
            } => sr::stack::list(&mut ctx, workspace.as_deref(), all, json),
            StackCmd::Push {
                name,
                sha,
                despite_design_check,
                workspace,
            } => sr::push::push_cmd(
                &mut ctx,
                &name,
                sha.as_deref(),
                workspace.as_deref(),
                despite_design_check.as_deref(),
            ),
            StackCmd::Ready {
                name,
                sha,
                despite_design_check,
                undo,
                workspace,
            } => sr::ready::ready_cmd(
                &mut ctx,
                &name,
                sha.as_deref(),
                undo,
                despite_design_check.as_deref(),
                workspace.as_deref(),
            ),
            StackCmd::Show {
                name,
                json,
                push_plan: true,
                workspace,
            } => {
                let _ = json;
                sr::push::show_plan(&mut ctx, &name, workspace.as_deref())
            }
            StackCmd::Show {
                name,
                json,
                push_plan: false,
                workspace,
            } => sr::stack::show(&mut ctx, &name, workspace.as_deref(), json),
        },
        Cmd::Plan(p) => match p {
            PlanCmd::Submit { file } => flow::plan_submit(&mut ctx, &file),
            PlanCmd::Status { task } => flow::plan_status(&mut ctx, task.as_deref()),
            PlanCmd::Show {
                task,
                rev,
                summary,
                json,
            } => flow::plan_show(&mut ctx, task.as_deref(), rev, summary, json),
            PlanCmd::AmendValidation {
                task,
                file,
                confirm_workspace,
            } => flow::plan_amend_validation(&mut ctx, &task, &file, confirm_workspace.as_deref()),
            PlanCmd::Approve {
                task,
                rev,
                sha,
                agent,
                model,
                effort,
                skip_review,
                confirm_workspace,
            } => flow::plan_decide(
                &mut ctx,
                &task,
                rev,
                &sha,
                true,
                None,
                confirm_workspace.as_deref(),
                flow::Handoff {
                    agent,
                    overrides: Overrides { model, effort },
                },
                skip_review,
            ),
            PlanCmd::RequestChanges {
                task,
                rev,
                sha,
                changes,
                confirm_workspace,
            } => flow::plan_decide(
                &mut ctx,
                &task,
                rev,
                &sha,
                false,
                Some(&changes),
                confirm_workspace.as_deref(),
                flow::Handoff::default(),
                false,
            ),
        },
        Cmd::Decisions(d) => match d {
            DecisionsCmd::Show { task, all, json } => {
                sr::decisions::show(&mut ctx, &task, all, json)
            }
            DecisionsCmd::Mine {
                task,
                json,
                confirm_workspace,
            } => sr::decisions::mine_now(&mut ctx, &task, confirm_workspace.as_deref(), json),
            DecisionsCmd::Drop {
                task,
                key,
                reason,
                confirm_workspace,
            } => sr::decisions::drop_entry(
                &mut ctx,
                &task,
                &key,
                &reason,
                confirm_workspace.as_deref(),
            ),
            DecisionsCmd::Restore {
                task,
                key,
                reason,
                confirm_workspace,
            } => sr::decisions::restore_entry(
                &mut ctx,
                &task,
                &key,
                reason.as_deref(),
                confirm_workspace.as_deref(),
            ),
            DecisionsCmd::Keep {
                task,
                key,
                reason,
                confirm_workspace,
            } => sr::decisions::keep_entry(
                &mut ctx,
                &task,
                &key,
                &reason,
                confirm_workspace.as_deref(),
            ),
            DecisionsCmd::Add {
                task,
                quote,
                from,
                at,
                reason,
                confirm_workspace,
            } => sr::decisions::add_entry(
                &mut ctx,
                &task,
                &quote,
                at.as_deref(),
                from.as_deref(),
                &reason,
                confirm_workspace.as_deref(),
            ),
        },
        Cmd::Design(d) => match d {
            DesignCmd::List {
                all,
                json,
                workspace,
            } => sr::design::list(&mut ctx, all, json, workspace.as_deref()),
            DesignCmd::Show {
                task,
                json,
                confirm_landed,
            } => sr::design::show(&mut ctx, &task, json, confirm_landed.as_deref()),
            DesignCmd::Check {
                task,
                agent,
                model,
                effort,
            } => sr::check::design_check(&mut ctx, &task, &agent, &Overrides { model, effort }),
        },
        Cmd::Check(c) => match c {
            CheckCmd::Exec {
                dispatch,
                item,
                timeout,
                command,
            } => sr::check::exec(
                &mut ctx,
                sr::check::ExecArgs {
                    dispatch: &dispatch,
                    item,
                    timeout,
                    command: &command,
                },
            ),
            CheckCmd::Submit { dispatch, file } => sr::check::submit(&mut ctx, &dispatch, &file),
            CheckCmd::Show { task, json } => sr::check::show(&mut ctx, &task, json),
        },
        Cmd::Doc(d) => match d {
            DocCmd::Submit { file } => doc::submit(&mut ctx, &file),
            DocCmd::List {
                task,
                all,
                json,
                workspace,
            } => doc::list(&mut ctx, task.as_deref(), all, json, workspace.as_deref()),
            DocCmd::Show {
                task,
                rev,
                summary,
                json,
            } => doc::show(&mut ctx, task.as_deref(), rev, summary, json),
            DocCmd::Diff { task, from, to } => doc::diff(&mut ctx, task.as_deref(), from, to),
            DocCmd::Approve {
                task,
                rev,
                sha,
                skip_review,
                confirm_workspace,
            } => doc::decide(
                &mut ctx,
                doc::Decide {
                    task: &task,
                    rev,
                    sha: &sha,
                    approve: true,
                    note: None,
                    skip_review,
                    confirm: confirm_workspace.as_deref(),
                },
            ),
            DocCmd::RequestChanges {
                task,
                rev,
                sha,
                changes,
                confirm_workspace,
            } => doc::decide(
                &mut ctx,
                doc::Decide {
                    task: &task,
                    rev,
                    sha: &sha,
                    approve: false,
                    note: Some(&changes),
                    skip_review: false,
                    confirm: confirm_workspace.as_deref(),
                },
            ),
        },
        Cmd::Round(RoundCmd::Decide { dispatch, file }) => {
            rounds::decide(&mut ctx, &dispatch, &file)
        }
        Cmd::Review(ReviewCmd::Submit { dispatch, file }) => {
            flow::verdict_submit(&mut ctx, Role::Reviewer, &dispatch, &file)
        }
        Cmd::Validate(ValidateCmd::Submit { dispatch, file }) => {
            flow::verdict_submit(&mut ctx, Role::Validator, &dispatch, &file)
        }
        Cmd::Adjudicate(AdjudicateCmd::Exec {
            dispatch,
            step,
            at,
            timeout,
            command,
        }) => adjudicate::exec(
            &mut ctx,
            adjudicate::ExecArgs {
                dispatch: &dispatch,
                step,
                head: matches!(at, RerunSide::Head),
                timeout,
                command: &command,
            },
        ),
        Cmd::Adjudicate(AdjudicateCmd::Submit { dispatch, file }) => {
            adjudicate::submit(&mut ctx, &dispatch, &file)
        }
        Cmd::Validate(ValidateCmd::Suspect {
            dispatch,
            step,
            evidence,
        }) => flow::validate_suspect(&mut ctx, &dispatch, step, &evidence),
        Cmd::Validate(ValidateCmd::Accept {
            task,
            dispatch,
            real,
            note,
            confirm_workspace,
        }) => flow::validate_decide(
            &mut ctx,
            flow::ValidateDecide {
                task: &task,
                dispatch: &dispatch,
                accept: true,
                note: note.as_deref(),
                real,
                confirm: confirm_workspace.as_deref(),
            },
        ),
        Cmd::Validate(ValidateCmd::Revise {
            task,
            dispatch,
            changes,
            confirm_workspace,
        }) => flow::validate_decide(
            &mut ctx,
            flow::ValidateDecide {
                task: &task,
                dispatch: &dispatch,
                accept: false,
                note: Some(&changes),
                real: Vec::new(),
                confirm: confirm_workspace.as_deref(),
            },
        ),
        Cmd::Interrupt(InterruptCmd::Raise {
            dispatch,
            rule,
            why,
        }) => sr::interrupt::raise(&mut ctx, &dispatch, rule, &why),
        Cmd::Interrupt(InterruptCmd::Answer {
            interrupt,
            text,
            needs,
            confirm_workspace,
        }) => sr::interrupt::answer(
            &mut ctx,
            &interrupt,
            text.as_deref(),
            needs.as_deref(),
            confirm_workspace.as_deref(),
        ),
        Cmd::Interrupt(InterruptCmd::Show { interrupt }) => {
            sr::interrupt::show(&mut ctx, &interrupt)
        }
        Cmd::Test(t) => match t {
            TestCmd::Propose {
                change,
                measure,
                size,
                projects,
                if_better,
                if_no_difference,
                if_worse,
            } => sr::prompt_test::propose(
                &mut ctx,
                sr::prompt_test::ProposeArgs {
                    change,
                    measure,
                    size,
                    projects: &projects,
                    if_better: &if_better,
                    if_no_difference: &if_no_difference,
                    if_worse: &if_worse,
                },
            ),
            TestCmd::Approve { test, digest } => sr::prompt_test::approve(&mut ctx, &test, &digest),
            TestCmd::Start { test } => sr::prompt_test::start(&mut ctx, &test),
            TestCmd::Stop { test, reason } => sr::prompt_test::stop(&mut ctx, &test, &reason),
            TestCmd::Status { test } => sr::prompt_test::status(&mut ctx, test.as_deref()),
        },
        Cmd::Assume { dispatch, text } => sr::interrupt::assume(&mut ctx, &dispatch, &text),
        Cmd::Answer {
            question,
            text,
            needs,
            confirm_workspace,
        } => app::answer(
            &mut ctx,
            &question,
            text.as_deref(),
            needs.as_deref(),
            confirm_workspace.as_deref(),
        ),
        Cmd::Question(QuestionCmd::Close {
            question,
            reason,
            confirm_workspace,
        }) => app::question_close(&mut ctx, &question, &reason, confirm_workspace.as_deref()),
        Cmd::Questions {
            all,
            all_workspaces,
            mine,
            json,
            workspace,
        } => app::questions(
            &mut ctx,
            workspace.as_deref(),
            all_workspaces,
            all,
            mine,
            json,
        ),
        Cmd::Note {
            args,
            confirm_workspace,
        } => match args.as_slice() {
            [text] => app::note(&mut ctx, None, text, confirm_workspace.as_deref()),
            [task, text] => app::note(&mut ctx, Some(task), text, confirm_workspace.as_deref()),
            _ => unreachable!("clap enforces 1..=2 args"),
        },
        Cmd::Stats {
            all,
            workspace,
            since,
            json,
            backfill,
        } => sr::stats::run(
            &mut ctx,
            sr::stats::StatsArgs {
                workspace: workspace.as_deref(),
                all,
                since: since.as_deref(),
                json,
                backfill,
            },
        ),
        Cmd::Gc {
            dry_run,
            all,
            workspace,
            statuses,
            parked,
        } => sr::gc::run(
            &mut ctx,
            sr::gc::Args {
                dry_run,
                all,
                workspace: workspace.as_deref(),
                statuses: &statuses,
                parked,
            },
        ),
        Cmd::Watch(w) => match w.cmd {
            None if w.once => sr::watch::once(&mut ctx, w.workspace.as_deref()),
            None => anyhow::bail!("give --once, or a subcommand: add, list, show, cancel, re-arm"),
            Some(WatchCmd::Add {
                when,
                then,
                count,
                agent,
                model,
                effort,
                confirm,
                workspace,
            }) => sr::watch::add(
                &mut ctx,
                sr::watch::AddArgs {
                    when: &when,
                    then: &then,
                    count,
                    agent,
                    model,
                    effort,
                    confirm: confirm.as_deref(),
                    workspace: workspace.as_deref(),
                },
            ),
            Some(WatchCmd::List {
                all,
                json,
                workspace,
            }) => sr::watch::list(&mut ctx, workspace.as_deref(), all, json),
            Some(WatchCmd::Show { watch, json }) => sr::watch::show(&mut ctx, &watch, json),
            Some(WatchCmd::Cancel { watch, reason }) => {
                sr::watch::cancel(&mut ctx, &watch, reason.as_deref())
            }
            Some(WatchCmd::ReArm {
                watch,
                confirm,
                workspace,
            }) => sr::watch::rearm(&mut ctx, &watch, confirm.as_deref(), workspace.as_deref()),
        },
        Cmd::WorkerHook(WorkerHookCmd::Context { dispatch }) => {
            sr::hook::context_main(&ctx.conn, &dispatch)
        }
        Cmd::Config(_) | Cmd::WorkerHook(_) => unreachable!("handled before the database opens"),
        Cmd::Ui { port } => sr::ui::serve(&mut ctx, port),
    }
}

/// The subcommand path that ran, such as `sr task cancel`.
fn command_name(mut m: &ArgMatches) -> String {
    let mut name = String::from("sr");
    while let Some((sub, next)) = m.subcommand() {
        name.push(' ');
        name.push_str(sub);
        m = next;
    }
    name
}

fn main() -> ExitCode {
    sr::out::log_panics();
    let matches = Cli::command().get_matches();
    let cli = Cli::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
    let changes_state = cli.cmd.changes_state();
    let res = run(cli);
    match &res {
        Ok(()) => sr::store::eprint_held(&sr::store::take_held()),
        Err(_) => drop(sr::store::take_held()),
    }
    match (res, sr::out::finish()) {
        (Err(e), _) => {
            errln!("sr: {e:#}");
            ExitCode::FAILURE
        }
        (Ok(()), Some(e)) => {
            let name = command_name(&matches);
            if changes_state {
                errln!(
                    "sr: `{name}` completed; only its output was lost (writing to stdout \
                     failed: {e}), so do not run it again to recover the output"
                );
            } else {
                errln!(
                    "sr: `{name}` lost its output (writing to stdout failed: {e}); it is safe \
                     to run again"
                );
            }
            ExitCode::FAILURE
        }
        (Ok(()), None) => ExitCode::SUCCESS,
    }
}
