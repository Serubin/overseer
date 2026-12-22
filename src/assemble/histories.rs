//! Histories of two tasks on real repos: the replay and the send-back merge must leave each
//! layer as the layer below plus the edits its task made, whatever the task merged by hand.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use super::*;

static SEND_BACKS: AtomicUsize = AtomicUsize::new(0);
static TWO_SEND_BACKS: AtomicUsize = AtomicUsize::new(0);
static STARTS: [AtomicUsize; 3] = [
    AtomicUsize::new(0),
    AtomicUsize::new(0),
    AtomicUsize::new(0),
];
static UNSETTLED_JOINED: AtomicUsize = AtomicUsize::new(0);
static UNSETTLED_SENT: AtomicUsize = AtomicUsize::new(0);
static REFUSED: AtomicUsize = AtomicUsize::new(0);

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Start {
    Trunk,
    AfterTwo,
    Assembly,
}

#[derive(Clone, Copy, Debug)]
enum Step {
    TrunkAdd,
    TrunkEdit,
    MergeTrunkTwo,
    MergeTrunkFour,
    TwoEditF,
    TwoRemoveHelper,
    TwoAddLate,
    TwoRemoveTrunkWork,
    FourMergeTwo,
    FourMergeTop,
    FourEditF,
    FourEditOwn,
    FourEditShared,
    FourRemoveHelper,
    FourRestoreHelper,
    FourRemoveTrunkWork,
    /// Assemble; the flag is whether T-2 is applied again.
    Assemble(bool),
    /// A merge of an unrelated history into T-4, which ends the history.
    FourUnrelated,
    /// A merge of three commits at once into T-4, which ends the history.
    FourOctopus,
}

type Own = BTreeMap<String, Option<String>>;
type Own2 = BTreeMap<String, Vec<Option<String>>>;

fn git_out(dir: &Path, args: &[&str]) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "Dev")
        .env("GIT_AUTHOR_EMAIL", "dev@example.invalid")
        .env("GIT_COMMITTER_NAME", "Dev")
        .env("GIT_COMMITTER_EMAIL", "dev@example.invalid")
        .output()
        .unwrap();
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

fn git(dir: &Path, args: &[&str]) -> String {
    git_out(dir, args).unwrap_or_else(|| panic!("git {args:?} failed in {}", dir.display()))
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

struct Hist {
    _dir: tempfile::TempDir,
    repo: PathBuf,
    w2: PathBuf,
    w4: PathBuf,
    s: Scratch,
    start: Start,
    start2: String,
    start4: String,
    recorded4: Vec<stack::RecordedBase>,
    own2: Own,
    own4: Own,
    /// Every value a task wrote to a path, as a removal or its content.
    wrote2: Own2,
    wrote4: Own2,
    /// Every layer made, as (task, commit).
    layers: Vec<(i64, String)>,
    /// T-2's layer in the latest assembly and the tip it was made from.
    l2: Option<(String, String)>,
    l4: Option<String>,
    counter: usize,
    trace: Vec<String>,
    send_backs: usize,
    broken: bool,
}

impl Hist {
    fn new(start: Start) -> Hist {
        let dir = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        let repo = root.join("repo");
        fs::create_dir(&repo).unwrap();
        git(&repo, &["init", "-q", "-b", "main"]);
        for (f, c) in [
            ("base.txt", "base"),
            ("f.rs", "f0"),
            ("helper.rs", "h0"),
            ("shared.rs", "s0"),
        ] {
            fs::write(repo.join(f), format!("{c}\n")).unwrap();
        }
        git(&repo, &["add", "-A"]);
        git(&repo, &["commit", "-q", "--no-verify", "-m", "base"]);
        let s = Scratch::writing(&repo).unwrap();
        let w2 = root.join("w2");
        let w4 = root.join("w4");
        let start2 = git(&repo, &["rev-parse", "main"]);
        git(
            &repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sr/t-2",
                w2.to_str().unwrap(),
                "main",
            ],
        );
        let mut h = Hist {
            _dir: dir,
            repo,
            w2,
            w4,
            s,
            start,
            start2,
            start4: String::new(),
            recorded4: Vec::new(),
            own2: Own::new(),
            own4: Own::new(),
            wrote2: Own2::new(),
            wrote4: Own2::new(),
            layers: Vec::new(),
            l2: None,
            l4: None,
            counter: 0,
            trace: Vec::new(),
            send_backs: 0,
            broken: false,
        };
        h.edit(2, "two.rs", Some("t2-0"));
        let from = match start {
            Start::Trunk => git(&h.repo, &["rev-parse", "main"]),
            Start::AfterTwo => git(&h.w2, &["rev-parse", "HEAD"]),
            Start::Assembly => {
                h.assemble(true);
                h.l2.clone().unwrap().0
            }
        };
        h.start4 = from.clone();
        if start == Start::Assembly {
            h.recorded4.push(stack::RecordedBase {
                commit: from.clone(),
                assembly: Some(1),
                how: stack::BaseHow::Start,
            });
        }
        git(
            &h.repo,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "sr/t-4",
                h.w4.to_str().unwrap(),
                &from,
            ],
        );
        h.edit(4, "four.rs", Some("t4-0"));
        h
    }

    fn wt(&self, task: i64) -> &Path {
        if task == 2 { &self.w2 } else { &self.w4 }
    }

    fn unique(&mut self, what: &str) -> String {
        self.counter += 1;
        format!("{what}-{}", self.counter)
    }

    /// Commits `file` as `content` (or its removal) in a task's worktree as that task's own edit.
    fn edit(&mut self, task: i64, file: &str, content: Option<&str>) {
        // A change that leaves the file as it was is not a change of the task's own.
        if self.file(task, file).as_deref() == content {
            return;
        }
        let wt = self.wt(task).to_path_buf();
        match content {
            Some(c) => {
                fs::write(wt.join(file), format!("{c}\n")).unwrap();
                git(&wt, &["add", file]);
            }
            None => {
                git(&wt, &["rm", "-q", file]);
            }
        }
        git(&wt, &["commit", "-q", "--no-verify", "-m", file]);
        let (own, wrote) = if task == 2 {
            (&mut self.own2, &mut self.wrote2)
        } else {
            (&mut self.own4, &mut self.wrote4)
        };
        own.insert(file.to_owned(), content.map(str::to_owned));
        wrote
            .entry(file.to_owned())
            .or_default()
            .push(content.map(str::to_owned));
    }

    fn file(&self, task: i64, name: &str) -> Option<String> {
        fs::read_to_string(self.wt(task).join(name))
            .ok()
            .map(|t| t.trim().to_owned())
    }

    /// What a merge left of the task's own edits: a path holds one of the values the task wrote
    /// itself or it does not. A value of another task's is not its own change.
    fn prune(&mut self, task: i64) {
        let wt = self.wt(task).to_path_buf();
        let (own, wrote) = if task == 2 {
            (&mut self.own2, &self.wrote2)
        } else {
            (&mut self.own4, &self.wrote4)
        };
        for (p, values) in wrote {
            let now = fs::read_to_string(wt.join(p))
                .ok()
                .map(|t| t.trim().to_owned());
            if values.contains(&now) {
                own.insert(p.clone(), now);
            } else {
                own.remove(p);
            }
        }
    }

    /// A merge by hand that takes the other side wherever git cannot tell.
    fn merge(&mut self, task: i64, other: &str) {
        let wt = self.wt(task).to_path_buf();
        let ok = git_out(
            &wt,
            &[
                "merge",
                "-q",
                "--no-verify",
                "--no-edit",
                "-X",
                "theirs",
                other,
            ],
        )
        .is_some();
        if !ok {
            let unmerged = git(&wt, &["diff", "--name-only", "--diff-filter=U"]);
            for p in unmerged.lines() {
                if git_out(&wt, &["checkout", "--theirs", "--", p]).is_some() {
                    git(&wt, &["add", p]);
                } else {
                    git(&wt, &["rm", "-q", p]);
                }
            }
            git(&wt, &["commit", "-q", "--no-verify", "--no-edit"]);
        }
        self.prune(task);
    }

    fn files(&self, commit: &str) -> BTreeMap<String, String> {
        git(&self.repo, &["ls-tree", "-r", "--name-only", commit])
            .lines()
            .map(|p| {
                (
                    p.to_owned(),
                    git(&self.repo, &["show", &format!("{commit}:{p}")]),
                )
            })
            .collect()
    }

    fn expect(&self, below: &str, own: &Own) -> BTreeMap<String, String> {
        let mut files = self.files(below);
        for (p, v) in own {
            match v {
                Some(c) => {
                    files.insert(p.clone(), c.clone());
                }
                None => {
                    files.remove(p);
                }
            }
        }
        files
    }

    fn trunk_refs(&self) -> Vec<String> {
        trunk_shas(&self.repo, "main").unwrap()
    }

    fn two_waited_for(&self, tip4: &str) -> bool {
        let (Some((_, src)), true) = (&self.l2, self.start == Start::AfterTwo) else {
            return false;
        };
        let now = git(&self.w2, &["rev-parse", "HEAD"]);
        if &now == src {
            return false;
        }
        git(&self.repo, &["rev-list", &now, "--not", src])
            .lines()
            .any(|c| git::is_ancestor(&self.repo, c, tip4).unwrap())
    }

    fn assemble(&mut self, apply_two: bool) {
        let trunk_sha = git(&self.repo, &["rev-parse", "main"]);
        let mut trunk = self.trunk_refs();
        trunk.push(trunk_sha.clone());
        if apply_two || self.l2.is_none() {
            let t2 = git(&self.w2, &["rev-parse", "HEAD"]);
            let rep = replay_of(&ReplayIn::new(
                &self.s,
                2,
                &t2,
                &trunk,
                Some(&self.start2),
                &[],
                &[],
                &[],
                &self.layers,
            ))
            .unwrap()
            .expect("T-2 replays");
            let tree = match self
                .s
                .merge_tree_report(&trunk_sha, &t2, Some(&rep.base))
                .unwrap()
            {
                Merged::Clean(t) => t,
                Merged::Conflict(p) => panic!("T-2 conflicts on {p:?}\n{:#?}", self.trace),
            };
            let sha = commit_tree(&self.s, &tree, &[&trunk_sha]).unwrap();
            let want = self.expect(&trunk_sha, &self.own2);
            assert_eq!(
                self.files(&sha),
                want,
                "T-2's layer is the trunk and its edits\n{:#?}",
                self.trace
            );
            self.layers.push((2, sha.clone()));
            self.l2 = Some((sha, t2));
        }
        if self.broken || self.l2.is_none() || !self.w4.exists() {
            return;
        }
        let (l2, l2_src) = self.l2.clone().unwrap();
        let t4 = git(&self.w4, &["rev-parse", "HEAD"]);
        if self.two_waited_for(&t4) {
            return;
        }
        let mut sent = 0;
        loop {
            let t4 = git(&self.w4, &["rev-parse", "HEAD"]);
            let now2 = git(&self.w2, &["rev-parse", "HEAD"]);
            let rep = match replay_of(&ReplayIn::new(
                &self.s,
                4,
                &t4,
                &trunk,
                Some(&self.start4),
                &self.recorded4,
                &[(2, l2_src.clone())],
                &[now2],
                &self.layers,
            ))
            .unwrap()
            {
                Ok(r) => r,
                Err(why) => {
                    REFUSED.fetch_add(1, Ordering::Relaxed);
                    self.broken = true;
                    self.trace.push(format!("refused: {why}"));
                    return;
                }
            };
            let differ = unsettled_that_differ(&self.s, &l2, &t4, &rep.unsettled).unwrap();
            if !rep.unsettled.is_empty() {
                let counter = if differ.is_empty() {
                    &UNSETTLED_JOINED
                } else {
                    &UNSETTLED_SENT
                };
                counter.fetch_add(1, Ordering::Relaxed);
            }
            let merged = self.s.merge_tree_report(&l2, &t4, Some(&rep.base)).unwrap();
            match (merged, differ.is_empty()) {
                (Merged::Clean(tree), true) => {
                    let sha = commit_tree(&self.s, &tree, &[&l2]).unwrap();
                    let want = self.expect(&l2, &self.own4);
                    assert_eq!(
                        self.files(&sha),
                        want,
                        "T-4's layer is T-2's and its own edits (unsettled {:?})\n{:#?}",
                        rep.unsettled,
                        self.trace
                    );
                    self.layers.push((4, sha.clone()));
                    self.l4 = Some(sha);
                    return;
                }
                _ => {
                    sent += 1;
                    assert!(
                        sent <= 1,
                        "T-4 was sent back again straight after it resolved\n{:#?}",
                        self.trace
                    );
                    self.send_back(&rep.base, &l2);
                }
            }
        }
    }

    /// `sr`'s merge in T-4's worktree and the builder settling what is conflicted.
    fn send_back(&mut self, base: &str, commit: &str) {
        self.send_backs += 1;
        SEND_BACKS.fetch_add(1, Ordering::Relaxed);
        if self.send_backs == 2 {
            TWO_SEND_BACKS.fetch_add(1, Ordering::Relaxed);
        }
        self.recorded4.insert(
            0,
            stack::RecordedBase {
                commit: commit.to_owned(),
                assembly: None,
                how: stack::BaseHow::Merged,
            },
        );
        open_merge(&self.w4, base, commit, "sr/t-4").unwrap();
        let want = self.expect(commit, &self.own4);
        let unmerged: Vec<String> = git(&self.w4, &["diff", "--name-only", "--diff-filter=U"])
            .lines()
            .map(str::to_owned)
            .collect();
        let mut seen: Vec<String> = git(&self.w4, &["ls-files"])
            .lines()
            .map(str::to_owned)
            .collect();
        seen.extend(want.keys().cloned());
        seen.sort();
        seen.dedup();
        for p in &seen {
            if unmerged.contains(p) {
                continue;
            }
            assert_eq!(
                self.file(4, p),
                want.get(p).cloned(),
                "{p}: git merged it by itself, and wrongly\n{:#?}",
                self.trace
            );
        }
        for p in &unmerged {
            match want.get(p) {
                Some(c) => {
                    fs::write(self.w4.join(p), format!("{c}\n")).unwrap();
                    git(&self.w4, &["add", p]);
                }
                None => {
                    git(&self.w4, &["rm", "-q", "--force", p]);
                }
            }
        }
        git(&self.w4, &["add", "-A"]);
        git(&self.w4, &["commit", "-q", "--no-verify", "--no-edit"]);
    }

    fn step(&mut self, step: Step) {
        self.trace.push(format!("{step:?}"));
        match step {
            Step::TrunkAdd => {
                let name = self.unique("trunk");
                fs::write(self.repo.join(format!("{name}.rs")), "trunk\n").unwrap();
                git(&self.repo, &["add", "-A"]);
                git(
                    &self.repo,
                    &["commit", "-q", "--no-verify", "-m", "trunk add"],
                );
            }
            Step::TrunkEdit => {
                let c = self.unique("s");
                fs::write(self.repo.join("shared.rs"), format!("{c}\n")).unwrap();
                git(&self.repo, &["add", "-A"]);
                git(
                    &self.repo,
                    &["commit", "-q", "--no-verify", "-m", "trunk edit"],
                );
            }
            Step::MergeTrunkTwo => self.merge(2, "main"),
            Step::MergeTrunkFour => self.merge(4, "main"),
            Step::TwoEditF => {
                let c = self.unique("f2");
                self.edit(2, "f.rs", Some(&c));
            }
            Step::TwoRemoveHelper => self.edit(2, "helper.rs", None),
            Step::TwoAddLate => {
                let c = self.unique("late");
                self.edit(2, "late.rs", Some(&c));
            }
            Step::TwoRemoveTrunkWork => {
                if let Some(f) = self.trunk_file(2) {
                    self.edit(2, &f, None);
                }
            }
            Step::FourMergeTwo => self.merge(4, "sr/t-2"),
            Step::FourMergeTop => {
                let top = self.l4.clone().or_else(|| self.l2.clone().map(|l| l.0));
                if let Some(top) = top {
                    self.merge(4, &top);
                }
            }
            Step::FourEditF => {
                let c = self.unique("f4");
                self.edit(4, "f.rs", Some(&c));
            }
            Step::FourEditOwn => {
                let c = self.unique("own");
                self.edit(4, "four.rs", Some(&c));
            }
            Step::FourEditShared => {
                let c = self.unique("s4");
                self.edit(4, "shared.rs", Some(&c));
            }
            Step::FourRemoveHelper => self.edit(4, "helper.rs", None),
            Step::FourRestoreHelper => {
                let c = self.unique("h4");
                self.edit(4, "helper.rs", Some(&c));
            }
            Step::FourRemoveTrunkWork => {
                if let Some(f) = self.trunk_file(4) {
                    self.edit(4, &f, None);
                }
            }
            Step::Assemble(two) => self.assemble(two),
            Step::FourUnrelated => {
                let tree = git(&self.w4, &["rev-parse", "HEAD^{tree}"]);
                let root = git(&self.w4, &["commit-tree", &tree, "-m", "root"]);
                git(
                    &self.w4,
                    &[
                        "merge",
                        "-q",
                        "--no-verify",
                        "--no-ff",
                        "--no-edit",
                        "--allow-unrelated-histories",
                        &root,
                    ],
                );
                self.assemble(true);
                assert!(
                    self.broken,
                    "an unrelated history is refused\n{:#?}",
                    self.trace
                );
            }
            Step::FourOctopus => {
                for side in ["s1", "s2"] {
                    git(&self.w4, &["checkout", "-q", "-b", side]);
                    let c = self.unique(side);
                    fs::write(self.w4.join(format!("{side}.rs")), format!("{c}\n")).unwrap();
                    git(&self.w4, &["add", "-A"]);
                    git(&self.w4, &["commit", "-q", "--no-verify", "-m", side]);
                    git(&self.w4, &["checkout", "-q", "sr/t-4"]);
                }
                self.edit(4, "four.rs", Some("octopus"));
                git(
                    &self.w4,
                    &["merge", "-q", "--no-verify", "--no-edit", "s1", "s2"],
                );
                self.assemble(true);
                assert!(
                    self.broken,
                    "a merge of three is refused\n{:#?}",
                    self.trace
                );
            }
        }
    }

    /// A trunk file the task's worktree still holds.
    fn trunk_file(&self, task: i64) -> Option<String> {
        git(self.wt(task), &["ls-files"])
            .lines()
            .find(|f| f.starts_with("trunk-"))
            .map(str::to_owned)
    }
}

const STEPS: [Step; 18] = [
    Step::TrunkAdd,
    Step::TrunkEdit,
    Step::MergeTrunkTwo,
    Step::MergeTrunkFour,
    Step::TwoEditF,
    Step::TwoRemoveHelper,
    Step::TwoAddLate,
    Step::TwoRemoveTrunkWork,
    Step::FourMergeTwo,
    Step::FourMergeTop,
    Step::FourEditF,
    Step::FourEditOwn,
    Step::FourEditShared,
    Step::FourRemoveHelper,
    Step::FourRestoreHelper,
    Step::FourRemoveTrunkWork,
    Step::Assemble(true),
    Step::Assemble(false),
];

fn run_one(label: &str, start: Start, steps: &[Step]) {
    STARTS[start as usize].fetch_add(1, Ordering::Relaxed);
    let mut h = Hist::new(start);
    h.trace.push(format!("{label} {start:?}"));
    for s in steps {
        h.step(*s);
        if h.broken {
            return;
        }
    }
    h.step(Step::Assemble(true));
}

fn random_steps(seed: u64) -> (Start, Vec<Step>) {
    let mut rng = Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
    let start = [Start::Trunk, Start::AfterTwo, Start::Assembly][rng.below(3)];
    let n = 4 + rng.below(9);
    let mut steps: Vec<Step> = (0..n).map(|_| STEPS[rng.below(STEPS.len())]).collect();
    match seed % 20 {
        0 => steps.push(Step::FourUnrelated),
        1 => steps.push(Step::FourOctopus),
        _ => {}
    }
    (start, steps)
}

/// The fixed histories that reach a path `sr` cannot settle, and the ones that end in a refusal.
fn fixed_histories() -> Vec<(Start, Vec<Step>)> {
    let reach = [
        Step::TwoEditF,
        Step::Assemble(true),
        Step::FourMergeTop,
        Step::TwoEditF,
        Step::Assemble(true),
        Step::FourMergeTwo,
    ];
    let mut sent = reach.to_vec();
    sent.push(Step::FourEditF);
    vec![
        (Start::AfterTwo, sent),
        (Start::AfterTwo, reach.to_vec()),
        (
            Start::Trunk,
            vec![
                Step::TwoEditF,
                Step::Assemble(true),
                Step::FourEditF,
                Step::Assemble(true),
                Step::FourEditF,
                Step::TwoEditF,
                Step::Assemble(true),
            ],
        ),
        (
            Start::Trunk,
            vec![Step::Assemble(true), Step::FourUnrelated],
        ),
        (Start::Trunk, vec![Step::Assemble(true), Step::FourOctopus]),
    ]
}

pub(super) fn run_histories() {
    if let Ok(seed) = std::env::var("HIST_SEED") {
        let (start, steps) = random_steps(seed.parse().unwrap());
        run_one(&seed, start, &steps);
        return;
    }
    let seeds: Vec<u64> = (1..=40).collect();
    std::thread::scope(|scope| {
        for chunk in seeds.chunks(10) {
            scope.spawn(move || {
                for seed in chunk {
                    let (start, steps) = random_steps(*seed);
                    run_one(&format!("seed {seed}"), start, &steps);
                }
            });
        }
        scope.spawn(|| {
            for (start, steps) in fixed_histories() {
                run_one("fixed", start, &steps);
            }
        });
    });
    for (i, n) in STARTS.iter().enumerate() {
        assert!(n.load(Ordering::Relaxed) > 0, "start kind {i} never ran");
    }
    assert!(
        SEND_BACKS.load(Ordering::Relaxed) >= 10,
        "too few send-backs"
    );
    assert!(
        TWO_SEND_BACKS.load(Ordering::Relaxed) >= 1,
        "no history with two send-backs"
    );
    assert!(
        UNSETTLED_JOINED.load(Ordering::Relaxed) >= 1,
        "no unsettled path joined"
    );
    assert!(
        UNSETTLED_SENT.load(Ordering::Relaxed) >= 1,
        "no unsettled path sent back"
    );
    assert!(
        REFUSED.load(Ordering::Relaxed) >= 2,
        "refusals were not reached"
    );
}
