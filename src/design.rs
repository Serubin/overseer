//! Designs (D-34): every build and debug task is judged against an approved design doc or the
//! user's own request. Parsing, storage, the `sr design` commands and the views live here.

use std::collections::HashMap;
use std::fmt::Write as _;

use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, params};
use serde::Serialize;
use serde_json::{Value, json};

use crate::app::{self, Ctx};
use crate::pipeline::{collapse_ws, heading, list_item};
use crate::status::Terminal;
use crate::{db, sha256, store};

pub const MAX_ITEMS: usize = 50;
/// Characters per "done" item, doc goal or request goal.
pub const MAX_TEXT_CHARS: usize = 2_000;
pub const MAX_REQUEST_BYTES: usize = 64 * 1024;
const SHA_SHORT: usize = 12;
const APPROVED: &str = "approved by the user";
const NOT_APPROVED: &str = "from the user's request, not approved by the user";

fn is_variation_selector(c: char) -> bool {
    matches!(
        c,
        '\u{180b}'..='\u{180d}' | '\u{180f}' | '\u{fe00}'..='\u{fe0f}' | '\u{e0100}'..='\u{e01ef}'
    )
}

fn is_han(c: char) -> bool {
    matches!(
        c,
        '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'
            | '\u{20000}'..='\u{323af}'
    )
}

/// Whether the variation selector `c` follows a base that can take it, so it carries no hidden
/// byte: FE0E and FE0F after anything but a selector, the Han and Mongolian ranges after their
/// own script.
fn selector_has_a_base(prev: Option<char>, c: char) -> bool {
    let Some(p) = prev.filter(|p| !is_variation_selector(*p)) else {
        return false;
    };
    match c {
        '\u{fe0e}' | '\u{fe0f}' => true,
        '\u{180b}'..='\u{180d}' | '\u{180f}' => matches!(p, '\u{1820}'..='\u{18af}'),
        _ => is_han(p),
    }
}

/// Whether `c`, after `prev`, is printed as `\u{...}`: controls other than newline and tab, and
/// the invisible characters that can hide, fake or reorder text. See D-60 for the list.
pub fn is_escaped(prev: Option<char>, c: char) -> bool {
    if c.is_control() {
        return c != '\n' && c != '\t';
    }
    if is_variation_selector(c) {
        return !selector_has_a_base(prev, c);
    }
    matches!(
        c,
        '\u{00ad}'
            | '\u{034f}'
            | '\u{061c}'
            | '\u{180e}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{feff}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{1bca0}'..='\u{1bca3}'
            | '\u{1d173}'..='\u{1d17a}'
            | '\u{e0000}'..='\u{e00ff}'
            | '\u{e01f0}'..='\u{e0fff}'
    )
}

/// `s` with control, bidi and other invisible characters escaped, so text printed to a terminal
/// cannot move the cursor, hide a payload or reorder what the user reads. Newlines and tabs stay.
pub fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev = None;
    for c in s.chars() {
        if is_escaped(prev, c) {
            let _ = write!(out, "\\u{{{:04x}}}", c as u32);
        } else {
            out.push(c);
        }
        prev = Some(c);
    }
    out
}

/// `escape(s)` for text that must stay on one line: newlines, carriage returns and tabs are
/// escaped too, so worker text cannot start a line of its own.
pub fn escape_inline(s: &str) -> String {
    escape(s)
        .replace('\n', "\\u{000a}")
        .replace('\r', "\\u{000d}")
        .replace('\t', "\\u{0009}")
}

/// `escape(s)` with every line after the first indented by `indent`, so multi-line worker text
/// stays readable and cannot pass for a line of its own.
pub fn escape_block(s: &str, indent: &str) -> String {
    escape(s).replace('\n', &format!("\n{indent}"))
}

fn short(sha: &str) -> &str {
    &sha[..sha.len().min(SHA_SHORT)]
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

// ---- parsing a design doc -----------------------------------------------------------------

/// What a design doc must say, parsed out of its markdown.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Parsed {
    pub goal: String,
    pub key_decisions: String,
    pub must_not_change: String,
    /// The "done" items, in order; item `n` is `items[n - 1]`.
    pub items: Vec<String>,
}

impl Parsed {
    fn sections(&self) -> Value {
        json!({"key_decisions": self.key_decisions, "must_not_change": self.must_not_change})
    }
}

enum Sec<'b, 'a> {
    Missing,
    Repeated(usize),
    One(&'b [&'a str]),
}

struct Lines<'a> {
    lines: Vec<&'a str>,
    /// Whether line `i` is outside every code fence and is not a fence line itself.
    outside: Vec<bool>,
    /// The line, counted from 1, of a fence that never closes.
    unclosed: Option<usize>,
    /// `(line, level, normalized text)` of every heading outside a fence.
    heads: Vec<(usize, usize, String)>,
}

/// The code fence open so far: its character, its length and the line that opened it.
#[derive(Default)]
struct Fence(Option<(char, usize, usize)>);

impl Fence {
    /// Whether `line`, at index `at`, opens a fence or closes the open one.
    fn turn(&mut self, line: &str, at: usize) -> bool {
        let t = line.trim_start();
        let Some(mark @ ('`' | '~')) = t.chars().next() else {
            return false;
        };
        let len = t.chars().take_while(|c| *c == mark).count();
        let rest = &t[len..];
        match self.0 {
            // Backticks after the run make it an inline span, not a fence.
            None if len >= 3 && !(mark == '`' && rest.contains('`')) => {
                self.0 = Some((mark, len, at));
                true
            }
            Some((m, n, _)) if m == mark && len >= n && rest.trim().is_empty() => {
                self.0 = None;
                true
            }
            _ => false,
        }
    }

    fn is_open(&self) -> bool {
        self.0.is_some()
    }
}

fn normalize_heading(text: &str) -> String {
    let t: String = text
        .chars()
        .filter(|c| !matches!(c, '*' | '_' | '`'))
        .collect();
    collapse_ws(t.trim().trim_end_matches(':')).to_lowercase()
}

impl<'a> Lines<'a> {
    fn new(body: &'a str) -> Self {
        let lines: Vec<&str> = body.lines().collect();
        let mut fence = Fence::default();
        let mut outside = Vec::with_capacity(lines.len());
        for (i, l) in lines.iter().enumerate() {
            let turned = fence.turn(l, i);
            outside.push(!turned && !fence.is_open());
        }
        let heads = lines
            .iter()
            .enumerate()
            .filter(|(i, _)| outside[*i])
            .filter_map(|(i, l)| heading(l).map(|(lv, t)| (i, lv, normalize_heading(t))))
            .collect();
        Lines {
            lines,
            outside,
            unclosed: fence.0.map(|(_, _, at)| at + 1),
            heads,
        }
    }

    /// The lines under the heading at `heads[h]`, up to the next heading at its level or above.
    fn under(&self, h: usize) -> &[&'a str] {
        let (at, level, _) = &self.heads[h];
        let end = self.heads[h + 1..]
            .iter()
            .find(|(_, lv, _)| lv <= level)
            .map_or(self.lines.len(), |(i, _, _)| *i);
        &self.lines[at + 1..end]
    }

    /// The one section named any of `names`.
    fn section(&self, names: &[&str]) -> Sec<'_, 'a> {
        let hits: Vec<usize> = (0..self.heads.len())
            .filter(|i| names.contains(&self.heads[*i].2.as_str()))
            .collect();
        match hits.as_slice() {
            [] => Sec::Missing,
            [h] => Sec::One(self.under(*h)),
            _ => Sec::Repeated(hits.len()),
        }
    }

    /// The goal: the first `**Goal:**` line or `Goal` heading outside a fence.
    fn goal(&self) -> Option<String> {
        let by_heading = self
            .heads
            .iter()
            .position(|(_, _, t)| t == "goal")
            .map(|h| (self.heads[h].0, join(self.under(h))));
        let by_line = (0..self.lines.len())
            .filter(|i| self.outside[*i])
            .find_map(|i| {
                let t = self.lines[i].trim_start();
                let rest = ["**goal:**", "**goal**:"].iter().find_map(|m| {
                    t.get(..m.len())
                        .filter(|p| p.eq_ignore_ascii_case(m))
                        .map(|_| &t[m.len()..])
                })?;
                let mut text = rest.trim().to_owned();
                for j in i + 1..self.lines.len() {
                    let l = self.lines[j];
                    if !self.outside[j] || l.trim().is_empty() || heading(l).is_some() {
                        break;
                    }
                    text.push(' ');
                    text.push_str(l.trim());
                }
                Some((i, collapse_ws(&text)))
            });
        match (by_heading, by_line) {
            (Some(h), Some(l)) => Some(if h.0 < l.0 { h.1 } else { l.1 }),
            (Some(h), None) => Some(h.1),
            (None, Some(l)) => Some(l.1),
            (None, None) => None,
        }
    }
}

fn join(lines: &[&str]) -> String {
    collapse_ws(&lines.join(" "))
}

/// The numbered items of the Done section, and what is wrong with them.
fn parse_items(lines: &[&str], problems: &mut Vec<String>) -> Vec<String> {
    let mut items: Vec<(i64, String)> = Vec::new();
    let mut bullets = 0;
    let mut blank = false;
    let mut open = false;
    let mut fence = Fence::default();
    for (at, l) in lines.iter().enumerate() {
        if fence.turn(l, at) {
            // Text directly under a closing fence continues the item.
            blank &= fence.is_open();
            continue;
        }
        if fence.is_open() {
            // Indented or not: dropped fenced text would let a changed item count as covered.
            if open && !l.trim().is_empty() {
                let (_, text) = items.last_mut().expect("an open item exists");
                text.push(' ');
                text.push_str(l.trim());
            }
            continue;
        }
        if l.trim().is_empty() {
            blank = true;
            continue;
        }
        let top = list_item(l).filter(|(indent, _)| *indent <= 2);
        if let Some((indent, rest)) = top {
            let t = l.trim_start();
            if t.as_bytes()[0].is_ascii_digit() {
                let digits = t.bytes().take_while(u8::is_ascii_digit).count();
                items.push((t[..digits].parse().unwrap_or(i64::MAX), rest.to_owned()));
                open = true;
                blank = false;
                continue;
            }
            if indent <= 1 {
                bullets += 1;
                open = false;
                blank = false;
                continue;
            }
        }
        let indented = l.starts_with([' ', '\t']);
        if open && (!blank || indented) {
            let (_, text) = items.last_mut().expect("an open item exists");
            text.push(' ');
            text.push_str(l.trim());
        } else {
            // A separate paragraph ends the item, so a later fence does not join it.
            open = false;
        }
        blank = false;
    }
    if bullets > 0 {
        problems.push(
            "the Done section lists bullets; number the items 1., 2., 3. so each can be cited"
                .into(),
        );
    }
    if items.is_empty() {
        if bullets == 0 {
            problems.push("the Done section has no numbered items".into());
        }
        return Vec::new();
    }
    let mut out = Vec::new();
    for (k, (n, text)) in items.iter().enumerate() {
        let want = k as i64 + 1;
        let text = collapse_ws(text);
        if *n != want {
            problems.push(format!(
                "done item {want} is numbered {n}: items run 1, 2, 3 ... with no gap or repeat"
            ));
            return Vec::new();
        }
        if text.is_empty() {
            problems.push(format!("done item {want} is empty"));
        } else if chars(&text) > MAX_TEXT_CHARS {
            problems.push(format!(
                "done item {want} is {} characters; the limit is {MAX_TEXT_CHARS}",
                chars(&text)
            ));
        }
        out.push(text);
    }
    if out.len() > MAX_ITEMS {
        problems.push(format!(
            "the Done section has {} items; the limit is {MAX_ITEMS}",
            out.len()
        ));
    }
    out
}

/// The text of the one section named any of `names`; a problem when it is absent, repeated or
/// empty.
fn text_section(
    doc: &Lines<'_>,
    names: &[&str],
    label: &str,
    problems: &mut Vec<String>,
) -> Option<String> {
    match doc.section(names) {
        Sec::Missing => {
            problems.push(format!("no `{label}` section"));
            None
        }
        Sec::Repeated(n) => {
            problems.push(format!("there are {n} `{label}` sections; keep one"));
            None
        }
        Sec::One(lines) => {
            let text = lines.join("\n").trim().to_owned();
            if text.is_empty() {
                problems.push(format!("the `{label}` section is empty"));
            }
            Some(text)
        }
    }
}

/// Parses a design doc, or says everything that is missing from it.
pub fn parse(body: &str) -> Result<Parsed> {
    let doc = Lines::new(body);
    let mut problems = Vec::new();
    if let Some(line) = doc.unclosed {
        problems.push(format!(
            "the code fence opened on line {line} never closes, so everything after it is read \
             as code"
        ));
    }
    let goal = match doc.goal() {
        None => {
            problems.push("no goal (a `**Goal:** ...` line or a `Goal` heading with text)".into());
            String::new()
        }
        Some(g) if g.is_empty() => {
            problems.push("the goal is empty".into());
            g
        }
        Some(g) if chars(&g) > MAX_TEXT_CHARS => {
            problems.push(format!(
                "the goal is {} characters; the limit is {MAX_TEXT_CHARS}",
                chars(&g)
            ));
            g
        }
        Some(g) => g,
    };
    let key_decisions = text_section(
        &doc,
        &["key decisions", "key decision"],
        "Key decisions",
        &mut problems,
    );
    let must_not_change = text_section(
        &doc,
        &["what must not change", "must not change"],
        "What must not change",
        &mut problems,
    );
    let items = match doc.section(&["done means", "done"]) {
        Sec::One(lines) => parse_items(lines, &mut problems),
        Sec::Missing => {
            problems.push("no `Done means` section (or `Done`) with numbered items".into());
            Vec::new()
        }
        Sec::Repeated(n) => {
            problems.push(format!("there are {n} `Done means` sections; keep one"));
            Vec::new()
        }
    };
    if !problems.is_empty() {
        bail!(
            "this is not a design: {}. A design doc has a goal, `Key decisions`, `What must not \
             change`, and `Done means` with items numbered 1 to n",
            problems.join("; ")
        );
    }
    Ok(Parsed {
        goal,
        key_decisions: key_decisions.unwrap_or_default(),
        must_not_change: must_not_change.unwrap_or_default(),
        items,
    })
}

// ---- the "must not change" rules -----------------------------------------------------------

/// A `What must not change` section being split.
#[derive(Default)]
struct Rules<'a> {
    out: Vec<String>,
    block: Vec<&'a str>,
    heading: Option<&'a str>,
    /// Whether `heading` has a rule under it.
    used: bool,
    /// The last paragraph, when it ends in `:`.
    lead: Option<String>,
    /// The line that introduces the list being read.
    intro: Option<String>,
    /// The marker indent of the open list item.
    item: Option<usize>,
    in_list: bool,
}

impl<'a> Rules<'a> {
    fn flush(&mut self) {
        let text = self.block.join("\n").trim().to_owned();
        self.block.clear();
        let item = self.item.take();
        if text.is_empty() {
            return;
        }
        let mut rule = String::new();
        for context in [self.heading, self.intro.as_deref()].into_iter().flatten() {
            let _ = write!(rule, "[{context}] ");
        }
        rule.push_str(&text);
        self.out.push(rule);
        self.used = true;
        if item.is_none() {
            let ends = text.trim_end_matches(['*', '_']).ends_with(':');
            self.lead = ends.then_some(text);
        }
    }

    /// Ends the list and whatever introduced it.
    fn cut(&mut self) {
        self.flush();
        (self.lead, self.intro, self.in_list) = (None, None, false);
    }

    fn end_heading(&mut self) {
        if let Some(h) = self.heading.take()
            && !self.used
            && !h.is_empty()
        {
            self.out.push(h.to_owned());
        }
        self.used = false;
    }
}

fn is_break(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !c.is_whitespace());
    marks.next().is_some_and(|first| {
        matches!(first, '-' | '*' | '_') && marks.clone().count() >= 2 && marks.all(|c| c == first)
    })
}

/// The rules of a section: each top-level list item and each separate paragraph, after the
/// heading and introducing line it stands under. Text with none of these is one rule.
fn split_rules(section: &str) -> Vec<String> {
    let mut r = Rules::default();
    let mut fence = Fence::default();
    let mut blank = false;
    for (at, l) in section.lines().enumerate() {
        if fence.turn(l, at) || fence.is_open() {
            r.block.push(l.trim_end());
            blank = false;
            continue;
        }
        if l.trim().is_empty() {
            blank = true;
            continue;
        }
        let indent = l.len() - l.trim_start().len();
        let nested = r.item.is_some_and(|i| indent >= i + 2);
        if !nested && let Some((_, text)) = heading(l) {
            r.cut();
            r.end_heading();
            r.heading = Some(text);
        } else if !nested && is_break(l) {
            r.cut();
        } else if !nested && let Some((indent, rest)) = list_item(l) {
            r.flush();
            if !r.in_list {
                r.intro = r.lead.take();
                r.in_list = true;
            }
            r.item = Some(indent);
            r.block.push(rest);
        } else if nested || (!blank && !r.block.is_empty()) || (r.item.is_some() && indent > 0) {
            r.block.push(l.trim_end());
        } else {
            r.flush();
            (r.intro, r.in_list) = (None, false);
            r.block.push(l);
        }
        blank = false;
    }
    r.cut();
    r.end_heading();
    if r.out.is_empty() && !section.trim().is_empty() {
        r.out.push(section.trim().to_owned());
    }
    r.out
}

/// The numbered "must not change" rules of a design; a request has none.
pub(crate) fn rules_of(conn: &Connection, design: i64) -> Result<Vec<String>> {
    let sections: String = conn.query_row(
        "SELECT sections FROM design WHERE id = ?1",
        params![design],
        |r| r.get(0),
    )?;
    let sections: Value = serde_json::from_str(&sections)?;
    Ok(split_rules(
        sections["must_not_change"].as_str().unwrap_or(""),
    ))
}

// ---- a request as a design ----------------------------------------------------------------

/// The user's own request, with the goal and "done" items the coordinator derived from it.
#[derive(Debug, Clone)]
pub struct Request {
    /// The user's words, as given.
    pub text: String,
    pub goal: String,
    pub done: Vec<String>,
}

impl Request {
    pub fn new(text: &str, goal: &str, done: &[String]) -> Result<Request> {
        if text.trim().is_empty() {
            bail!("the request is empty");
        }
        if text.len() > MAX_REQUEST_BYTES {
            bail!(
                "the request is {} bytes; the limit is {MAX_REQUEST_BYTES}",
                text.len()
            );
        }
        let goal = collapse_ws(goal);
        if goal.is_empty() {
            bail!("--goal is empty");
        }
        if chars(&goal) > MAX_TEXT_CHARS {
            bail!(
                "--goal is {} characters; the limit is {MAX_TEXT_CHARS}",
                chars(&goal)
            );
        }
        if done.is_empty() {
            bail!("a request needs at least one --done item");
        }
        if done.len() > MAX_ITEMS {
            bail!("{} --done items; the limit is {MAX_ITEMS}", done.len());
        }
        let mut items = Vec::new();
        for (i, d) in done.iter().enumerate() {
            let d = collapse_ws(d);
            if d.is_empty() {
                bail!("--done item {} is empty", i + 1);
            }
            if chars(&d) > MAX_TEXT_CHARS {
                bail!(
                    "--done item {} is {} characters; the limit is {MAX_TEXT_CHARS}",
                    i + 1,
                    chars(&d)
                );
            }
            items.push(d);
        }
        if [text, goal.as_str()]
            .into_iter()
            .chain(items.iter().map(String::as_str))
            .any(|s| s.contains('\0'))
        {
            bail!("the request, goal and items cannot hold a NUL character");
        }
        Ok(Request {
            text: text.to_owned(),
            goal,
            done: items,
        })
    }

    /// Fingerprint of the words, goal and items together.
    pub fn sha256(&self) -> String {
        let v = json!({"request": self.text, "goal": self.goal, "done": self.done});
        sha256::hex(v.to_string().as_bytes())
    }

    /// What a worker reads: the request verbatim, the goal and the items, then any notes.
    pub fn brief(&self, notes: &str) -> String {
        let mut b = format!(
            "## The user's request (verbatim)\n\n{}\n\n## Goal\n\n{}\n\n## Done items\n\n",
            self.text.trim_end(),
            self.goal
        );
        for (i, d) in self.done.iter().enumerate() {
            let _ = writeln!(b, "{}. {d}", i + 1);
        }
        if !notes.trim().is_empty() {
            let _ = write!(b, "\n## Coordinator's notes\n\n{}\n", notes.trim_end());
        }
        b
    }
}

/// Reads a `--request-file` (`-` is stdin), refusing more than [`MAX_REQUEST_BYTES`] before it
/// is all in memory.
pub fn read_request(path: &std::path::Path) -> Result<String> {
    use std::io::Read as _;
    let mut src: Box<dyn std::io::Read> = if path.as_os_str() == "-" {
        Box::new(std::io::stdin())
    } else {
        Box::new(std::fs::File::open(path).with_context(|| format!("reading {}", path.display()))?)
    };
    let mut buf = Vec::new();
    src.by_ref()
        .take(MAX_REQUEST_BYTES as u64 + 1)
        .read_to_end(&mut buf)
        .context("reading the request")?;
    if buf.len() > MAX_REQUEST_BYTES {
        bail!("the request is over {MAX_REQUEST_BYTES} bytes; the limit is {MAX_REQUEST_BYTES}");
    }
    String::from_utf8(buf).context("the request is not UTF-8 text")
}

// ---- adding a task ------------------------------------------------------------------------

/// The design flags of `sr task add`.
#[derive(Default)]
pub struct AddDesign<'a> {
    pub design_doc: bool,
    pub revises: Option<&'a str>,
    pub design: Option<&'a str>,
    pub covers: &'a [i64],
    pub request: Option<&'a str>,
    pub goal: Option<&'a str>,
    pub done: &'a [String],
}

impl AddDesign<'_> {
    /// The same flags with `text` as the user's request.
    pub fn with_request<'b>(&'b self, text: &'b str) -> AddDesign<'b> {
        AddDesign {
            design_doc: self.design_doc,
            revises: self.revises,
            design: self.design,
            covers: self.covers,
            request: Some(text),
            goal: self.goal,
            done: self.done,
        }
    }

    pub fn is_set(&self) -> bool {
        self.design_doc
            || self.revises.is_some()
            || self.design.is_some()
            || !self.covers.is_empty()
            || self.request.is_some()
            || self.goal.is_some()
            || !self.done.is_empty()
    }
}

/// What `task add` checked without reading the database.
#[derive(Debug)]
pub struct AddPlan {
    /// The brief to store: the request's, with the coordinator's notes, or the given one.
    pub brief: String,
    pub design_doc: bool,
    pub revises: Option<String>,
    pub link: Option<(String, Vec<i64>)>,
    pub request: Option<Request>,
}

pub const NEEDS_DESIGN: &str = "link an approved design doc with `--design T-n --covers 1,2` \
    (and a brief saying what to build), or give the user's request with `--request <text>` \
    (or `--request-file <path>`), `--goal <text>` and one or more `--done <item>`";

pub fn plan_add(kind: &str, d: &AddDesign<'_>, brief: &str) -> Result<AddPlan> {
    let pipeline = matches!(kind, "build" | "debug");
    let wants_link = d.design.is_some() || !d.covers.is_empty();
    let wants_request = d.request.is_some() || d.goal.is_some() || !d.done.is_empty();
    if (d.design_doc || d.revises.is_some()) && kind != "doc" {
        bail!("--design-doc and --revises are for doc tasks (--kind doc)");
    }
    if d.revises.is_some() && !d.design_doc {
        bail!("--revises needs --design-doc: only a design doc can replace a design doc");
    }
    if (d.design_doc || d.revises.is_some()) && (wants_link || wants_request) {
        bail!("a design doc is not itself linked to a design or a request");
    }
    if (wants_link || wants_request) && !pipeline {
        bail!(
            "--design, --covers and the request flags are for build and debug tasks; a {kind} \
             task has no design to link"
        );
    }
    if wants_link && wants_request {
        bail!(
            "--design and --request cannot be combined: a task links to an approved design doc \
             or carries the user's request, not both"
        );
    }
    let mut plan = AddPlan {
        brief: brief.to_owned(),
        design_doc: d.design_doc,
        revises: d.revises.map(str::to_owned),
        link: None,
        request: None,
    };
    if let Some(design) = d.design {
        if d.covers.is_empty() {
            bail!("--design needs --covers: the numbers of the done items this task covers");
        }
        if brief.trim().is_empty() {
            bail!(
                "a task linked with --design needs a brief (--brief or --brief-file) saying what \
                 to build and which done items it covers: workers on `user` tasks never see the \
                 design, and on `auto` tasks the pinned design goes beside the brief, not instead \
                 of it"
            );
        }
        plan.link = Some((design.to_owned(), d.covers.to_vec()));
    } else if !d.covers.is_empty() {
        bail!("--covers needs --design");
    }
    if wants_request {
        let (Some(text), Some(goal)) = (d.request, d.goal) else {
            bail!("a request needs --request (or --request-file), --goal and at least one --done");
        };
        let req = Request::new(text, goal, d.done)?;
        plan.brief = req.brief(brief);
        plan.request = Some(req);
    }
    if pipeline && plan.link.is_none() && plan.request.is_none() {
        bail!("a {kind} task needs a design: {NEEDS_DESIGN}");
    }
    Ok(plan)
}

/// What the database said about the flags of a task being added.
pub struct Resolved {
    pub revises: Option<i64>,
    pub link: Option<(DesignRow, Vec<i64>)>,
}

fn repo_of_workspace(conn: &Connection, ws: i64) -> Result<i64> {
    Ok(conn.query_row(
        "SELECT repo_id FROM workspace WHERE id = ?1",
        params![ws],
        |r| r.get(0),
    )?)
}

/// Checks the flags against the database, inside the transaction that adds the task.
pub fn resolve(conn: &Connection, ws: i64, plan: &AddPlan) -> Result<Resolved> {
    let repo = repo_of_workspace(conn, ws)?;
    let revises = plan
        .revises
        .as_deref()
        .map(|r| resolve_revises(conn, repo, r))
        .transpose()?;
    let link = plan
        .link
        .as_ref()
        .map(|(design, covers)| resolve_link(conn, repo, design, covers))
        .transpose()?;
    Ok(Resolved { revises, link })
}

fn task_facts(conn: &Connection, id: i64) -> Result<Option<(bool, i64)>> {
    Ok(conn
        .query_row(
            "SELECT t.design_doc, w.repo_id FROM task t JOIN workspace w ON w.id = t.workspace_id
             WHERE t.id = ?1",
            params![id],
            |r| Ok((r.get::<_, bool>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?)
}

fn resolve_revises(conn: &Connection, repo: i64, name: &str) -> Result<i64> {
    let id = store::parse_task_id(name)?;
    let Some((design_doc, target_repo)) = task_facts(conn, id)? else {
        bail!("no such task {name}");
    };
    if !design_doc {
        bail!("{name} is not a design doc (`sr task add --kind doc --design-doc`)");
    }
    if target_repo != repo {
        bail!("{name} is in another repo; a design is revised in its own repo");
    }
    if closed_kind(conn, id)?.as_deref() == Some("canceled") {
        bail!("{name} was canceled, so there is no design to replace");
    }
    if approved_design(conn, id)?.is_none() {
        bail!(
            "{name} has no approved revision to replace; ask its writer for a new revision \
             instead"
        );
    }
    if let Some(child) = children(conn, id)?.first() {
        let approved = approved_design(conn, *child)?.is_some();
        if approved {
            let head = replacement(conn, id)?.unwrap_or(*child);
            bail!("{name} is already replaced by T-{head}; revise T-{head}, the newest design");
        }
        bail!("T-{child} is already revising {name}; one open task revises a design at a time");
    }
    Ok(id)
}

fn resolve_link(
    conn: &Connection,
    repo: i64,
    name: &str,
    covers: &[i64],
) -> Result<(DesignRow, Vec<i64>)> {
    let id = store::parse_task_id(name)?;
    let Some((design_doc, target_repo)) = task_facts(conn, id)? else {
        bail!("no such task {name}");
    };
    if !design_doc {
        bail!("{name} is not a design doc: make one with `sr task add --kind doc --design-doc`");
    }
    if target_repo != repo {
        bail!("{name} is in another repo; a task links only to a design of its own repo");
    }
    if closed_kind(conn, id)?.as_deref() == Some("canceled") {
        bail!("{name} was canceled; link to an approved design (`sr design list`)");
    }
    let Some(design) = approved_design(conn, id)? else {
        bail!(
            "{name} has no approved revision yet (`sr design show {name}`); link a task after \
             the user approves it"
        );
    };
    if let Some(newer) = replacement(conn, id)? {
        bail!("{name} is replaced by T-{newer}: link to T-{newer}");
    }
    let items = items_of(conn, design.id)?;
    let mut seen = Vec::new();
    for n in covers {
        if *n < 1 || !items.iter().any(|(m, _)| m == n) {
            bail!(
                "{name} has no done item {n}; its items are 1 to {}",
                items.len()
            );
        }
        if seen.contains(n) {
            bail!("--covers names item {n} twice");
        }
        seen.push(*n);
    }
    Ok((design, seen))
}

struct NewDesign<'a> {
    origin: &'a str,
    task: i64,
    doc_id: Option<i64>,
    source: Option<&'a str>,
    goal: &'a str,
    sections: Value,
    sha: &'a str,
    items: &'a [String],
}

fn insert_design(conn: &Connection, d: &NewDesign<'_>) -> Result<i64> {
    conn.execute(
        "INSERT INTO design(origin, task_id, doc_id, source, goal, sections, sha256)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            d.origin,
            d.task,
            d.doc_id,
            d.source,
            d.goal,
            d.sections.to_string(),
            d.sha
        ],
    )?;
    let id = conn.last_insert_rowid();
    for (i, text) in d.items.iter().enumerate() {
        conn.execute(
            "INSERT INTO design_item(design_id, n, text) VALUES (?1, ?2, ?3)",
            params![id, i as i64 + 1, text],
        )?;
    }
    Ok(id)
}

fn insert_link(conn: &Connection, task: i64, design: i64, covers: &[i64], ev: i64) -> Result<()> {
    conn.execute(
        "INSERT INTO design_link(task_id, design_id, event_id) VALUES (?1, ?2, ?3)",
        params![task, design, ev],
    )?;
    let link = conn.last_insert_rowid();
    for n in covers {
        conn.execute(
            "INSERT INTO design_link_item(link_id, design_id, n) VALUES (?1, ?2, ?3)",
            params![link, design, n],
        )?;
    }
    Ok(())
}

fn join_numbers(n: &[i64]) -> String {
    n.iter().map(i64::to_string).collect::<Vec<_>>().join(", ")
}

/// Writes the design rows of a task just inserted as `task`, in the adding transaction.
pub fn write_add(conn: &Connection, task: i64, plan: &AddPlan, resolved: &Resolved) -> Result<()> {
    if let Some(req) = &plan.request {
        let sha = req.sha256();
        let design = insert_design(
            conn,
            &NewDesign {
                origin: "request",
                task,
                doc_id: None,
                source: Some(&req.text),
                goal: &req.goal,
                sections: json!({}),
                sha: &sha,
                items: &req.done,
            },
        )?;
        let covers: Vec<i64> = (1..=req.done.len() as i64).collect();
        let ev = store::add_event(
            conn,
            task,
            None,
            "design_linked",
            "coordinator",
            Some(&format!(
                "the user's request (not approved by the user), sha256 {}, covers items {}",
                short(&sha),
                join_numbers(&covers)
            )),
            None,
        )?;
        insert_link(conn, task, design, &covers, ev)?;
    }
    if let Some((design, covers)) = &resolved.link {
        let ev = store::add_event(
            conn,
            task,
            None,
            "design_linked",
            "coordinator",
            Some(&format!(
                "T-{} r{} sha256 {}, covers items {}",
                design.task_id,
                design.revision.unwrap_or(0),
                short(&design.sha256),
                join_numbers(covers)
            )),
            None,
        )?;
        insert_link(conn, task, design.id, covers, ev)?;
    }
    Ok(())
}

/// After `task add`: what the task was linked to, so the coordinator can show the user.
pub fn print_added(conn: &Connection, task: i64) -> Result<()> {
    if let Some(d) = task_design(conn, task)? {
        for line in d.lines(true) {
            outln!("{line}");
        }
    } else if let Some(v) = design_doc_view(conn, task)? {
        outln!(
            "design doc{}",
            v.revises
                .map_or_else(String::new, |r| format!(", revises {r}"))
        );
    }
    Ok(())
}

// ---- a design doc revision ----------------------------------------------------------------

/// For `sr doc submit`: the parse of `body` when `task` is a design doc, `None` for any other
/// doc. A body that is not a design is refused before anything is stored.
pub fn check_doc(conn: &Connection, task: i64, body: &str) -> Result<Option<Parsed>> {
    let design_doc: bool = conn.query_row(
        "SELECT design_doc FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    design_doc.then(|| parse(body)).transpose()
}

/// Stores the parse of the doc revision `doc_id`, in the transaction that stores the revision.
pub fn record_doc(conn: &Connection, task: i64, doc_id: i64, sha: &str, p: &Parsed) -> Result<()> {
    insert_design(
        conn,
        &NewDesign {
            origin: "doc",
            task,
            doc_id: Some(doc_id),
            source: None,
            goal: &p.goal,
            sections: p.sections(),
            sha,
            items: &p.items,
        },
    )?;
    Ok(())
}

/// For a doc writer's spec: `None` for an ordinary doc, else the design it replaces, if any.
pub fn writer_info(conn: &Connection, task: i64) -> Result<Option<Option<String>>> {
    let (design_doc, revises): (bool, Option<i64>) = conn.query_row(
        "SELECT design_doc, revises_task_id FROM task WHERE id = ?1",
        params![task],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(design_doc.then(|| revises.map(|r| format!("T-{r}"))))
}

// ---- reading designs ----------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct DesignRow {
    pub id: i64,
    pub origin: String,
    pub task_id: i64,
    pub source: Option<String>,
    pub goal: String,
    pub sha256: String,
    /// The doc revision, for a design doc.
    pub revision: Option<i64>,
    pub approved: bool,
}

const DESIGN_COLS: &str = "d.id, d.origin, d.task_id, d.source, d.goal, d.sha256, doc.revision,
    EXISTS (SELECT 1 FROM doc_decision x WHERE x.doc_id = d.doc_id AND x.decision = 'approved')";

fn design_from(r: &rusqlite::Row<'_>) -> rusqlite::Result<DesignRow> {
    Ok(DesignRow {
        id: r.get(0)?,
        origin: r.get(1)?,
        task_id: r.get(2)?,
        source: r.get(3)?,
        goal: r.get(4)?,
        sha256: r.get(5)?,
        revision: r.get(6)?,
        approved: r.get(7)?,
    })
}

fn design_by_id(conn: &Connection, id: i64) -> Result<DesignRow> {
    Ok(conn.query_row(
        &format!(
            "SELECT {DESIGN_COLS} FROM design d LEFT JOIN doc ON doc.id = d.doc_id WHERE d.id = ?1"
        ),
        params![id],
        design_from,
    )?)
}

/// The design doc task's approved revision. Approval closes a doc task, so there is at most one.
pub(crate) fn approved_design(conn: &Connection, task: i64) -> Result<Option<DesignRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {DESIGN_COLS} FROM design d JOIN doc ON doc.id = d.doc_id
                 WHERE d.task_id = ?1 AND d.origin = 'doc'
                   AND EXISTS (SELECT 1 FROM doc_decision x
                               WHERE x.doc_id = d.doc_id AND x.decision = 'approved')
                 ORDER BY d.id DESC LIMIT 1"
            ),
            params![task],
            design_from,
        )
        .optional()?)
}

/// The latest design a doc task submitted, approved or not.
fn latest_design(conn: &Connection, task: i64) -> Result<Option<DesignRow>> {
    Ok(conn
        .query_row(
            &format!(
                "SELECT {DESIGN_COLS} FROM design d LEFT JOIN doc ON doc.id = d.doc_id
                 WHERE d.task_id = ?1 ORDER BY d.id DESC LIMIT 1"
            ),
            params![task],
            design_from,
        )
        .optional()?)
}

pub(crate) fn items_of(conn: &Connection, design: i64) -> Result<Vec<(i64, String)>> {
    Ok(conn
        .prepare("SELECT n, text FROM design_item WHERE design_id = ?1 ORDER BY n")?
        .query_map(params![design], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?)
}

fn closed_kind(conn: &Connection, task: i64) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT kind FROM task_event WHERE task_id = ?1 AND kind IN ('done', 'canceled')
             ORDER BY id DESC LIMIT 1",
            params![task],
            |r| r.get(0),
        )
        .optional()?)
}

/// Every revision link and approved design doc: what decides which designs replace which.
pub(crate) struct Revisions {
    /// The task each revision revises.
    revised: HashMap<i64, i64>,
    /// The revisions of each task that were not canceled, oldest first.
    live: HashMap<i64, Vec<i64>>,
    /// The latest approved design of each design doc task.
    approved: HashMap<i64, DesignRow>,
}

impl Revisions {
    pub(crate) fn load(conn: &Connection) -> Result<Self> {
        let links: Vec<(i64, i64)> = conn
            .prepare_cached(
                "SELECT id, revises_task_id FROM task WHERE revises_task_id IS NOT NULL
                 ORDER BY id",
            )?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let revisions: Vec<i64> = links.iter().map(|l| l.0).collect();
        let closed = crate::status::closing_events(conn, &revisions)?;
        let mut live: HashMap<i64, Vec<i64>> = HashMap::new();
        for &(task, revised) in &links {
            if closed.get(&task).map(|c| c.0) != Some(Terminal::Canceled) {
                live.entry(revised).or_default().push(task);
            }
        }
        let approved = conn
            .prepare_cached(&format!(
                "SELECT {DESIGN_COLS} FROM design d JOIN doc ON doc.id = d.doc_id
                 WHERE d.origin = 'doc'
                   AND EXISTS (SELECT 1 FROM doc_decision x
                               WHERE x.doc_id = d.doc_id AND x.decision = 'approved')
                 ORDER BY d.id"
            ))?
            .query_map([], design_from)?
            .map(|d| d.map(|d| (d.task_id, d)))
            .collect::<rusqlite::Result<_>>()?;
        Ok(Revisions {
            revised: links.into_iter().collect(),
            live,
            approved,
        })
    }

    /// The design doc task's approved revision.
    pub(crate) fn approved(&self, task: i64) -> Option<&DesignRow> {
        self.approved.get(&task)
    }

    /// The newest approved design that replaces `task`, if any.
    pub(crate) fn replacement(&self, task: i64) -> Option<i64> {
        let mut found = None;
        let mut cur = task;
        while let Some(&next) = self
            .live
            .get(&cur)
            .and_then(|c| c.iter().find(|c| self.approved.contains_key(c)))
        {
            found = Some(next);
            cur = next;
        }
        found
    }

    /// The chain `task` belongs to, oldest first: designs that replace one another, canceled
    /// revisions left out.
    pub(crate) fn chain(&self, task: i64) -> Vec<i64> {
        let mut root = task;
        while let Some(&up) = self.revised.get(&root) {
            root = up;
        }
        let mut out = vec![root];
        let mut cur = root;
        while let Some(&next) = self.live.get(&cur).and_then(|c| c.first()) {
            out.push(next);
            cur = next;
        }
        out
    }
}

/// Tasks that revise `task` and were not canceled, oldest first.
fn children(conn: &Connection, task: i64) -> Result<Vec<i64>> {
    Ok(Revisions::load(conn)?
        .live
        .remove(&task)
        .unwrap_or_default())
}

/// The newest approved design that replaces `task`, if any.
pub(crate) fn replacement(conn: &Connection, task: i64) -> Result<Option<i64>> {
    Ok(Revisions::load(conn)?.replacement(task))
}

/// The chain `task` belongs to, oldest first: designs that replace one another, canceled
/// revisions left out.
pub(crate) fn chain(conn: &Connection, task: i64) -> Result<Vec<i64>> {
    Ok(Revisions::load(conn)?.chain(task))
}

/// One task linked to a design of a chain.
#[derive(Debug, Clone, Serialize)]
pub struct LinkedTask {
    pub task: String,
    pub title: String,
    pub kind: String,
    pub status: String,
    /// The design task and revision it was linked to.
    pub design: String,
    pub revision: Option<i64>,
    pub covers: Vec<i64>,
    /// A newer approved revision of its design exists.
    pub outdated: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct ItemCover {
    pub n: i64,
    pub text: String,
    /// Tasks that cover it, canceled ones left out.
    pub covered_by: Vec<String>,
}

fn linked_tasks(
    conn: &Connection,
    revisions: &Revisions,
    design: &DesignRow,
) -> Result<Vec<(LinkedTask, bool)>> {
    let links: Vec<(i64, i64)> = conn
        .prepare("SELECT id, task_id FROM design_link WHERE design_id = ?1 ORDER BY id")?
        .query_map(params![design.id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for (link, task) in links {
        let covers: Vec<i64> = conn
            .prepare("SELECT n FROM design_link_item WHERE link_id = ?1 ORDER BY n")?
            .query_map(params![link], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let (title, kind): (String, String) = conn.query_row(
            "SELECT title, kind FROM task WHERE id = ?1",
            params![task],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        let st = crate::status::task_status(conn, task)?;
        let outdated = design.origin == "doc" && revisions.replacement(design.task_id).is_some();
        out.push((
            LinkedTask {
                task: format!("T-{task}"),
                title,
                kind,
                status: st.as_str().to_owned(),
                design: format!("T-{}", design.task_id),
                revision: design.revision,
                covers,
                outdated,
            },
            st == crate::status::Status::Canceled,
        ));
    }
    Ok(out)
}

/// The items of the approved design of `head` with the tasks that cover each, and every task
/// linked to `head` or to an older design of its chain. A canceled task covers nothing; a task
/// on an older design covers an item only when the item's text is the same apart from
/// whitespace.
pub fn coverage(conn: &Connection, head: i64) -> Result<(Vec<ItemCover>, Vec<LinkedTask>)> {
    let Some(design) = approved_design(conn, head)? else {
        let items = match latest_design(conn, head)? {
            Some(d) => items_of(conn, d.id)?,
            None => Vec::new(),
        };
        let items = items
            .into_iter()
            .map(|(n, text)| ItemCover {
                n,
                text,
                covered_by: Vec::new(),
            })
            .collect();
        return Ok((items, Vec::new()));
    };
    let mut items: Vec<ItemCover> = items_of(conn, design.id)?
        .into_iter()
        .map(|(n, text)| ItemCover {
            n,
            text,
            covered_by: Vec::new(),
        })
        .collect();
    let mut tasks = Vec::new();
    let revisions = Revisions::load(conn)?;
    for entry in revisions.chain(head) {
        let Some(d) = approved_design(conn, entry)? else {
            continue;
        };
        let old_items = items_of(conn, d.id)?;
        for (lt, canceled) in linked_tasks(conn, &revisions, &d)? {
            if !canceled {
                mark_covered(&mut items, &lt.task, &lt.covers, &old_items, entry == head);
            }
            tasks.push(lt);
        }
        if entry == head {
            break;
        }
    }
    Ok((items, tasks))
}

/// Adds `task` to each of the head design's `items` that its link covers. `covers` are item
/// numbers of the design it is linked to, whose items are `linked`; an older design covers an
/// item only when the text is the same apart from whitespace.
fn mark_covered(
    items: &mut [ItemCover],
    task: &str,
    covers: &[i64],
    linked: &[(i64, String)],
    on_head: bool,
) {
    for n in covers {
        let text = linked
            .iter()
            .find(|(m, _)| m == n)
            .map(|(_, t)| collapse_ws(t));
        for item in items.iter_mut() {
            let same = if on_head {
                item.n == *n
            } else {
                text.as_deref() == Some(collapse_ws(&item.text).as_str())
            };
            if same && !item.covered_by.iter().any(|t| t == task) {
                item.covered_by.push(task.to_owned());
            }
        }
    }
}

/// The tasks that cover an item of each head design, ascending. A head with no approved design
/// has none. The cover rule of [`coverage`], in a fixed number of queries.
pub(crate) fn covering_tasks(
    conn: &Connection,
    revisions: &Revisions,
    heads: &[i64],
) -> Result<HashMap<i64, Vec<i64>>> {
    // The approved designs of each head's chain, up to the head.
    let chains: Vec<(i64, Vec<&DesignRow>)> = heads
        .iter()
        .filter(|h| revisions.approved(**h).is_some())
        .map(|&head| {
            let mut designs = Vec::new();
            for entry in revisions.chain(head) {
                designs.extend(revisions.approved(entry));
                if entry == head {
                    break;
                }
            }
            (head, designs)
        })
        .collect();
    let mut designs: Vec<i64> = chains
        .iter()
        .flat_map(|(head, c)| {
            c.iter()
                .map(|d| d.id)
                .chain(revisions.approved(*head).map(|d| d.id))
        })
        .collect();
    designs.sort_unstable();
    designs.dedup();
    let items = db::by_id(
        conn,
        "SELECT design_id, n, text FROM design_item
         WHERE design_id IN (SELECT value FROM json_each(?1)) ORDER BY n",
        &designs,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
    )?;
    let links = db::by_id(
        conn,
        "SELECT design_id, id, task_id FROM design_link
         WHERE design_id IN (SELECT value FROM json_each(?1)) ORDER BY id",
        &designs,
        |r| Ok((r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)),
    )?;
    let all_links: Vec<i64> = links.values().flatten().map(|l| l.0).collect();
    let covers = db::by_id(
        conn,
        "SELECT link_id, n FROM design_link_item
         WHERE link_id IN (SELECT value FROM json_each(?1)) ORDER BY n",
        &all_links,
        |r| r.get::<_, i64>(1),
    )?;
    let linked: Vec<i64> = links.values().flatten().map(|l| l.1).collect();
    let closed = crate::status::closing_events(conn, &linked)?;
    let mut out = HashMap::new();
    for (head, chain) in chains {
        let Some(design) = revisions.approved(head) else {
            continue;
        };
        let mut covered: Vec<ItemCover> = items
            .get(&design.id)
            .into_iter()
            .flatten()
            .map(|(n, text)| ItemCover {
                n: *n,
                text: text.clone(),
                covered_by: Vec::new(),
            })
            .collect();
        for d in chain {
            let old = items.get(&d.id).map_or(&[][..], Vec::as_slice);
            for (link, task) in links.get(&d.id).into_iter().flatten() {
                if closed.get(task).map(|c| c.0) == Some(Terminal::Canceled) {
                    continue;
                }
                let numbers = covers.get(link).map_or(&[][..], Vec::as_slice);
                mark_covered(
                    &mut covered,
                    &format!("T-{task}"),
                    numbers,
                    old,
                    d.task_id == head,
                );
            }
        }
        let mut tasks: Vec<i64> = covered
            .iter()
            .flat_map(|i| &i.covered_by)
            .filter_map(|t| t.strip_prefix("T-")?.parse().ok())
            .collect();
        tasks.sort_unstable();
        tasks.dedup();
        out.insert(head, tasks);
    }
    Ok(out)
}

// ---- a task's design ----------------------------------------------------------------------

/// The newer approved design that replaces the one a task is linked to.
#[derive(Debug, Clone, Serialize)]
pub struct Newer {
    pub design: String,
    pub revision: Option<i64>,
    pub sha256: String,
}

/// A task's link, for `sr task show`.
#[derive(Debug, Clone, Serialize)]
pub struct TaskDesign {
    /// `doc` or `request`.
    pub origin: String,
    /// The design doc task, or the task itself for a request.
    pub design: String,
    pub revision: Option<i64>,
    pub sha256: String,
    pub approval: String,
    pub goal: String,
    /// The user's own words, for a request.
    pub request: Option<String>,
    pub covers: Vec<i64>,
    pub items: Vec<TaskItem>,
    pub outdated: bool,
    pub newer: Option<Newer>,
}

#[derive(Debug, Clone, Serialize)]
pub struct TaskItem {
    pub n: i64,
    pub text: String,
    pub covered: bool,
}

/// A task's link in a row of `sr task list`.
#[derive(Debug, Clone, Serialize)]
pub struct DesignRef {
    pub design: String,
    pub origin: String,
    pub revision: Option<i64>,
    pub sha256: String,
    pub outdated: bool,
    pub newer: Option<String>,
}

pub(crate) fn link_of(conn: &Connection, task: i64) -> Result<Option<(i64, DesignRow)>> {
    let Some((link, design)) = conn
        .query_row(
            "SELECT id, design_id FROM design_link WHERE task_id = ?1 ORDER BY id DESC LIMIT 1",
            params![task],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    Ok(Some((link, design_by_id(conn, design)?)))
}

fn newer_of(revisions: &Revisions, d: &DesignRow) -> Result<Option<Newer>> {
    if d.origin != "doc" {
        return Ok(None);
    }
    let Some(t) = revisions.replacement(d.task_id) else {
        return Ok(None);
    };
    let n = revisions
        .approved(t)
        .context("replacement lost its design")?;
    Ok(Some(Newer {
        design: format!("T-{t}"),
        revision: n.revision,
        sha256: n.sha256.clone(),
    }))
}

fn approval_of(d: &DesignRow) -> &'static str {
    if d.origin == "request" {
        NOT_APPROVED
    } else {
        APPROVED
    }
}

pub fn task_design(conn: &Connection, task: i64) -> Result<Option<TaskDesign>> {
    let Some((link, d)) = link_of(conn, task)? else {
        return Ok(None);
    };
    let covers: Vec<i64> = conn
        .prepare("SELECT n FROM design_link_item WHERE link_id = ?1 ORDER BY n")?
        .query_map(params![link], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let items = items_of(conn, d.id)?
        .into_iter()
        .map(|(n, text)| TaskItem {
            covered: covers.contains(&n),
            n,
            text,
        })
        .collect();
    let newer = newer_of(&Revisions::load(conn)?, &d)?;
    Ok(Some(TaskDesign {
        origin: d.origin.clone(),
        design: format!("T-{}", d.task_id),
        revision: d.revision,
        sha256: d.sha256.clone(),
        approval: approval_of(&d).to_owned(),
        goal: d.goal.clone(),
        request: d.source.clone(),
        covers,
        items,
        outdated: newer.is_some(),
        newer,
    }))
}

pub fn design_ref(conn: &Connection, task: i64) -> Result<Option<DesignRef>> {
    Ok(design_refs(conn, &Revisions::load(conn)?, &[task])?.remove(&task))
}

/// `design_ref` of each task of `ids` that has a design, in a fixed number of queries.
pub(crate) fn design_refs(
    conn: &Connection,
    revisions: &Revisions,
    ids: &[i64],
) -> Result<HashMap<i64, DesignRef>> {
    let mut stmt = conn.prepare_cached(&format!(
        "SELECT {DESIGN_COLS}, l.task_id FROM design_link l JOIN design d ON d.id = l.design_id
         LEFT JOIN doc ON doc.id = d.doc_id
         WHERE l.task_id IN (SELECT value FROM json_each(?1))
           AND l.id = (SELECT max(x.id) FROM design_link x WHERE x.task_id = l.task_id)"
    ))?;
    let linked = stmt
        .query_map(params![db::id_list(ids)], |r| {
            Ok((r.get::<_, i64>(8)?, design_from(r)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    linked
        .into_iter()
        .map(|(task, d)| {
            let newer = newer_of(revisions, &d)?;
            let design = DesignRef {
                design: format!("T-{}", d.task_id),
                origin: d.origin,
                revision: d.revision,
                sha256: d.sha256,
                outdated: newer.is_some(),
                newer: newer.map(|n| n.design),
            };
            Ok((task, design))
        })
        .collect()
}

impl TaskDesign {
    /// The lines `sr task show` prints; the request's own words only when `full`.
    pub fn lines(&self, full: bool) -> Vec<String> {
        let mut out = Vec::new();
        let at = match (&self.origin[..], self.revision) {
            ("doc", Some(r)) => format!("{} r{r} sha256 {}", self.design, short(&self.sha256)),
            _ => format!("request sha256 {}", short(&self.sha256)),
        };
        out.push(format!("design     {at} ({})", self.approval));
        out.push(format!("goal       {}", escape(&self.goal)));
        if let Some(n) = &self.newer {
            out.push(format!(
                "newer      {} r{} sha256 {} replaces this design; this task is on the old one",
                n.design,
                n.revision.unwrap_or(0),
                short(&n.sha256)
            ));
        }
        if self.origin == "request" {
            out.push("covers     every item of the request".into());
        } else {
            out.push(format!("covers     items {}", join_numbers(&self.covers)));
        }
        for i in &self.items {
            let mark = if i.covered { "*" } else { " " };
            out.push(format!("  {mark}{}. {}", i.n, escape(&i.text)));
        }
        if full && let Some(r) = &self.request {
            out.push("the user's words:".into());
            for l in escape(r.trim_end()).lines() {
                out.push(format!("  | {l}"));
            }
        }
        out
    }
}

/// The design a task is pinned to, as a worker is given it. The text is untrusted.
pub(crate) struct Pinned {
    pub text: String,
    pub covers: Vec<(i64, String)>,
    /// A newer approved design replaces it; names the replacement.
    pub replaced_by: Option<String>,
}

pub(crate) fn pinned(conn: &Connection, task: i64) -> Result<Option<Pinned>> {
    let Some((link, d)) = link_of(conn, task)? else {
        return Ok(None);
    };
    let covered: Vec<i64> = conn
        .prepare("SELECT n FROM design_link_item WHERE link_id = ?1 ORDER BY n")?
        .query_map(params![link], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let items = items_of(conn, d.id)?;
    let text = match &d.source {
        Some(request) => {
            let done: Vec<String> = items.iter().map(|(n, t)| format!("{n}. {t}")).collect();
            format!(
                "The user's request, not approved by the user:\n\n{}\n\nGoal: {}\n\nDone \
                 means:\n{}",
                request.trim_end(),
                d.goal,
                done.join("\n")
            )
        }
        None => conn.query_row(
            "SELECT doc.body FROM design x JOIN doc ON doc.id = x.doc_id WHERE x.id = ?1",
            params![d.id],
            |r| r.get(0),
        )?,
    };
    Ok(Some(Pinned {
        text,
        covers: items
            .into_iter()
            .filter(|(n, _)| covered.contains(n))
            .collect(),
        replaced_by: newer_of(&Revisions::load(conn)?, &d)?.map(|n| n.design),
    }))
}

/// The approved design a task is pinned to: its text and the time the user approved it. `None`
/// for a request design, which has no approval to cite, and for a task with no design.
pub(crate) fn approved_pin(conn: &Connection, task: i64) -> Result<Option<(String, String)>> {
    let Some((_, d)) = link_of(conn, task)? else {
        return Ok(None);
    };
    if d.origin != "doc" || !d.approved {
        return Ok(None);
    }
    Ok(conn
        .query_row(
            "SELECT doc.body, x.decided_at FROM design d
             JOIN doc ON doc.id = d.doc_id
             JOIN doc_decision x ON x.doc_id = d.doc_id AND x.decision = 'approved'
             WHERE d.id = ?1 ORDER BY x.id DESC LIMIT 1",
            params![d.id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

/// What a design doc task shows: the chain it is in.
#[derive(Debug, Clone, Serialize)]
pub struct DesignDocView {
    pub revises: Option<String>,
    pub replaced_by: Option<String>,
    pub approved_revision: Option<i64>,
    pub sha256: Option<String>,
}

pub fn design_doc_view(conn: &Connection, task: i64) -> Result<Option<DesignDocView>> {
    let Some((true, _)) = task_facts(conn, task)? else {
        return Ok(None);
    };
    let revises: Option<i64> = conn.query_row(
        "SELECT revises_task_id FROM task WHERE id = ?1",
        params![task],
        |r| r.get(0),
    )?;
    let approved = approved_design(conn, task)?;
    Ok(Some(DesignDocView {
        revises: revises.map(|r| format!("T-{r}")),
        replaced_by: replacement(conn, task)?.map(|r| format!("T-{r}")),
        approved_revision: approved.as_ref().and_then(|d| d.revision),
        sha256: approved.map(|d| d.sha256),
    }))
}

// ---- sr design list | show ----------------------------------------------------------------

#[derive(Serialize)]
struct ChainEntry {
    task: String,
    version: usize,
    status: String,
    revision: Option<i64>,
    sha256: Option<String>,
}

#[derive(Serialize)]
struct DesignShow {
    task: String,
    title: String,
    origin: String,
    status: String,
    revision: Option<i64>,
    sha256: Option<String>,
    approval: String,
    goal: Option<String>,
    request: Option<String>,
    chain: Vec<ChainEntry>,
    replaced_by: Option<String>,
    items: Vec<ItemCover>,
    tasks: Vec<LinkedTask>,
    uncovered: Vec<i64>,
    /// Where the whole-design check stands; absent before approval and once replaced.
    #[serde(skip_serializing_if = "Option::is_none")]
    check: Option<String>,
    check_detail: Vec<String>,
}

fn show_view(conn: &Connection, id: i64) -> Result<DesignShow> {
    let (title, kind, design_doc): (String, String, bool) = conn.query_row(
        "SELECT title, kind, design_doc FROM task WHERE id = ?1",
        params![id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let status = crate::status::task_status(conn, id)?.as_str().to_owned();
    if design_doc {
        let chain_ids = chain(conn, id)?;
        let mut chain_view = Vec::new();
        for (i, t) in chain_ids.iter().enumerate() {
            let a = approved_design(conn, *t)?;
            chain_view.push(ChainEntry {
                task: format!("T-{t}"),
                version: i + 1,
                status: crate::status::task_status(conn, *t)?.as_str().to_owned(),
                revision: a.as_ref().and_then(|d| d.revision),
                sha256: a.map(|d| d.sha256),
            });
        }
        let approved = approved_design(conn, id)?;
        let latest = approved.clone().or(latest_design(conn, id)?);
        let (items, tasks) = coverage(conn, id)?;
        let uncovered = if approved.is_some() {
            items
                .iter()
                .filter(|i| i.covered_by.is_empty())
                .map(|i| i.n)
                .collect()
        } else {
            Vec::new()
        };
        let replaced = replacement(conn, id)?;
        let state = match replaced {
            None if approved.is_some() => crate::check::state(conn, id)?,
            _ => None,
        };
        let mut check_detail = state.as_ref().map_or_else(Vec::new, |s| s.lines(id));
        let texts: Vec<(i64, String)> = items.iter().map(|i| (i.n, i.text.clone())).collect();
        for line in crate::check::left_undone(conn, &texts)? {
            check_detail.push(format!("    {line}"));
        }
        for line in crate::check::leftover_worktrees(conn, id)? {
            check_detail.push(format!("    {line}"));
        }
        return Ok(DesignShow {
            task: format!("T-{id}"),
            title,
            origin: "doc".into(),
            check: state.map(|s| s.label().to_owned()),
            check_detail,
            status,
            revision: approved.as_ref().and_then(|d| d.revision),
            sha256: approved.as_ref().map(|d| d.sha256.clone()),
            approval: if approved.is_some() {
                APPROVED.into()
            } else {
                "not approved yet".into()
            },
            goal: latest.map(|d| d.goal),
            request: None,
            chain: chain_view,
            replaced_by: replaced.map(|t| format!("T-{t}")),
            items,
            tasks,
            uncovered,
        });
    }
    let Some((_, d)) = link_of(conn, id)?.filter(|(_, d)| d.origin == "request") else {
        bail!(
            "T-{id} is a {kind} task with no request design; `sr design show` takes a design doc \
             task or a task added with --request"
        );
    };
    let items: Vec<ItemCover> = items_of(conn, d.id)?
        .into_iter()
        .map(|(n, text)| ItemCover {
            n,
            text,
            covered_by: vec![format!("T-{id}")],
        })
        .collect();
    let lt = linked_tasks(conn, &Revisions::load(conn)?, &d)?;
    let state = crate::check::request_state(conn, id)?;
    Ok(DesignShow {
        check: Some(state.label().to_owned()),
        check_detail: state.lines(id),
        task: format!("T-{id}"),
        title,
        origin: "request".into(),
        status,
        revision: None,
        sha256: Some(d.sha256),
        approval: NOT_APPROVED.into(),
        goal: Some(d.goal),
        request: d.source,
        chain: Vec::new(),
        replaced_by: None,
        items,
        tasks: lt.into_iter().map(|(t, _)| t).collect(),
        uncovered: Vec::new(),
    })
}

/// Looks for the landing of the design's done tasks, so its state is current.
fn probe_done_tasks(conn: &Connection, head: i64) -> Result<()> {
    let (items, _) = coverage(conn, head)?;
    for name in items.iter().flat_map(|i| &i.covered_by) {
        let task = store::parse_task_id(name)?;
        if crate::status::task_status(conn, task)? == crate::status::Status::Done {
            crate::check::probe_landing(conn, task, None)?;
        }
    }
    Ok(())
}

pub fn show(ctx: &mut Ctx, task: &str, json: bool, confirm_landed: Option<&str>) -> Result<()> {
    ctx.sync(None);
    let id = store::parse_task_id(task)?;
    app::require_task(&ctx.conn, id)?;
    if let Some(landed) = confirm_landed {
        crate::check::confirm_landed(ctx, id, landed)?;
    }
    probe_done_tasks(&ctx.conn, id)?;
    let v = show_view(&ctx.conn, id)?;
    if json {
        outln!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    let at = match (&v.sha256, v.revision) {
        (Some(s), Some(r)) => format!("r{r} sha256 {}", short(s)),
        (Some(s), None) => format!("sha256 {}", short(s)),
        _ => "no approved revision".into(),
    };
    outln!(
        "{}  {}  [{}] {}",
        v.task,
        v.status,
        v.origin,
        escape(&v.title)
    );
    outln!("design     {at} ({})", v.approval);
    if let Some(g) = &v.goal {
        outln!("goal       {}", escape(g));
    }
    if let Some(t) = &v.replaced_by {
        outln!("replaced   by {t}; link new tasks to it");
    }
    if v.chain.len() > 1 {
        outln!("chain:");
        for c in &v.chain {
            let rev = c
                .revision
                .map_or_else(|| "not approved".to_owned(), |r| format!("r{r}"));
            outln!("  v{} {} {} ({rev})", c.version, c.task, c.status);
        }
    }
    outln!("done items:");
    for i in &v.items {
        let by = if i.covered_by.is_empty() {
            "NOT COVERED".to_owned()
        } else {
            format!("covered by {}", i.covered_by.join(", "))
        };
        outln!("  {}. {}  [{by}]", i.n, escape(&i.text));
    }
    if v.tasks.is_empty() {
        outln!("tasks: none");
    } else {
        outln!("tasks:");
        for t in &v.tasks {
            let old = if t.outdated { "  design:old" } else { "" };
            outln!(
                "  {:<6} {:<12} {:<6} covers {} of {}{}{old}  {}",
                t.task,
                t.status,
                t.kind,
                join_numbers(&t.covers),
                t.design,
                t.revision.map_or_else(String::new, |r| format!(" r{r}")),
                escape(&t.title)
            );
        }
    }
    if v.sha256.is_some() && v.origin == "doc" {
        if v.uncovered.is_empty() {
            outln!("uncovered: none");
        } else {
            outln!("uncovered: items {}", join_numbers(&v.uncovered));
        }
    }
    for line in &v.check_detail {
        outln!("{}", escape(line));
    }
    if let Some(r) = &v.request {
        outln!("the user's words:");
        for l in escape(r.trim_end()).lines() {
            outln!("  | {l}");
        }
    }
    Ok(())
}

pub fn list(ctx: &mut Ctx, all: bool, json: bool, workspace: Option<&str>) -> Result<()> {
    ctx.sync(None);
    let ws = if all {
        None
    } else {
        Some(app::list_scope(&ctx.conn, workspace)?)
    };
    let ids: Vec<i64> = ctx
        .conn
        .prepare(
            "SELECT id FROM task WHERE design_doc = 1
               AND (?1 IS NULL OR workspace_id IN (SELECT value FROM json_each(?1)))
             ORDER BY id",
        )?
        .query_map(params![ws], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut views = Vec::new();
    for id in ids {
        probe_done_tasks(&ctx.conn, id)?;
        views.push(show_view(&ctx.conn, id)?);
    }
    if json {
        outln!("{}", serde_json::to_string_pretty(&views)?);
        return Ok(());
    }
    if views.is_empty() {
        outln!("no designs; `sr task add --kind doc --design-doc` makes one");
        return Ok(());
    }
    outln!(
        "{:<6} {:<12} {:<22} {:<6} {:<10} {:<10} TITLE",
        "ID",
        "STATUS",
        "REVISION",
        "TASKS",
        "UNCOVERED",
        "CHECK"
    );
    for v in views {
        let rev = match (&v.sha256, v.revision) {
            (Some(s), Some(r)) => format!("r{r} {}", short(s)),
            _ => "-".into(),
        };
        let live = v.tasks.iter().filter(|t| t.status != "canceled").count();
        let uncovered = if v.sha256.is_some() {
            v.uncovered.len().to_string()
        } else {
            "-".into()
        };
        let by = v
            .replaced_by
            .as_ref()
            .map_or_else(String::new, |t| format!("  replaced by {t}"));
        outln!(
            "{:<6} {:<12} {:<22} {:<6} {:<10} {:<10} {}{by}",
            v.task,
            v.status,
            rev,
            live,
            uncovered,
            v.check.as_deref().unwrap_or("-"),
            escape(&v.title)
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extra_worktree_escape_inline_keeps_text_on_one_line() {
        let got = escape_inline("a\nb\r\tc\u{202e}d");
        assert_eq!(got, "a\\u{000a}b\\u{000d}\\u{0009}c\\u{202e}d");
        assert!(!got.contains(['\n', '\r', '\t']));
        assert_eq!(escape_inline("plain /tmp/x"), "plain /tmp/x");
    }

    const APPROVED_DESIGN: &str = "# Design: fewer interrupts\n\n**Goal:** you approve the \
        design and check results.\n\n## Key decisions\n- **Design record:** goal and items.\n\n\
        ## What must not change\n- Pushes still need your yes.\n\n## Build order\n1. Records.\n\
        2. Approval.\n\n## Done means\n1. A task with a passing plan review reaches its check.\n\
        2. Tests cover each rule.\n3. A plan that contradicts the design is not approved.\n\n\
        ## Risks\n- An agent can miss it.\n";

    fn refused(body: &str) -> String {
        format!("{:#}", parse(body).unwrap_err())
    }

    #[test]
    fn the_approved_design_shape_parses() {
        let p = parse(APPROVED_DESIGN).unwrap();
        assert_eq!(p.goal, "you approve the design and check results.");
        assert_eq!(p.items.len(), 3);
        assert_eq!(p.items[1], "Tests cover each rule.");
        assert!(p.key_decisions.contains("Design record"));
        assert!(p.must_not_change.contains("Pushes"));
    }

    #[test]
    fn a_goal_heading_and_done_alone_are_accepted() {
        let body = "## Goal\n\nShip it\nsafely.\n\n## Key decisions\nA\n\n### Sub\nmore\n\n\
            ## What must not change\nB\n\n## Done\n1) one\n2) two\n   continued\n";
        let p = parse(body).unwrap();
        assert_eq!(p.goal, "Ship it safely.");
        assert_eq!(p.items, ["one", "two continued"]);
        assert!(
            p.key_decisions.contains("### Sub"),
            "a subsection stays in it"
        );
    }

    #[test]
    fn every_missing_part_is_named() {
        let e = refused("# A doc\n\nSome prose.\n");
        for want in [
            "no goal",
            "Key decisions",
            "What must not change",
            "Done means",
        ] {
            assert!(e.contains(want), "{want}: {e}");
        }
        let e = refused(&APPROVED_DESIGN.replace(
            "## Key decisions\n- **Design record:** goal and items.\n",
            "## Key decisions\n",
        ));
        assert!(e.contains("`Key decisions` section is empty"), "{e}");
    }

    #[test]
    fn done_items_need_numbers_without_gaps_or_repeats() {
        let with = |done: &str| {
            APPROVED_DESIGN
                .split("## Done means")
                .next()
                .unwrap()
                .to_owned()
                + "## Done means\n"
                + done
        };
        assert!(refused(&with("1. a\n3. c\n")).contains("item 2 is numbered 3"));
        assert!(refused(&with("1. a\n1. b\n")).contains("item 2 is numbered 1"));
        assert!(refused(&with("2. a\n")).contains("item 1 is numbered 2"));
        assert!(refused(&with("- a\n- b\n")).contains("bullets"));
        assert!(refused(&with("Nothing here\n")).contains("no numbered items"));
        assert!(refused(&with("1.\n2. b\n")).contains("item 1 is empty"));
    }

    #[test]
    fn an_introducing_line_is_a_rule_and_gives_context() {
        let text = "Nothing may weaken:\n\n- the gate.\n- the push question:\n  - asked once.\n\n  \
            even on a rerun.\n\nLogs stay.\n- and traces.";
        assert_eq!(
            split_rules(text),
            [
                "Nothing may weaken:",
                "[Nothing may weaken:] the gate.",
                "[Nothing may weaken:] the push question:\n  - asked once.\n  even on a rerun.",
                "Logs stay.",
                "and traces.",
            ]
        );
        assert_eq!(split_rules("1. a\n2) b\nstill b"), ["a", "b\nstill b"]);
        assert_eq!(split_rules("One.\n\nTwo\nlines."), ["One.", "Two\nlines."]);
        assert_eq!(split_rules("---"), ["---"]);
        assert_eq!(
            split_rules("```\n- not a rule\n```"),
            ["```\n- not a rule\n```"]
        );
    }

    #[test]
    fn a_nested_heading_gives_its_rules_context() {
        let text = "Always.\n\n### Storage\n- Never edit a migration.\n- Append only:\n\n\
            ### Files\n\n### Data\nKeep these:\n* rows\n\n```\n# not a heading\n```\n\n### Last";
        assert_eq!(
            split_rules(text),
            [
                "Always.",
                "[Storage] Never edit a migration.",
                "[Storage] Append only:",
                "Files",
                "[Data] Keep these:",
                "[Data] [Keep these:] rows\n```\n# not a heading\n```",
                "Last",
            ]
        );
    }

    #[test]
    fn headings_inside_code_fences_are_ignored() {
        let body = "**Goal:** g\n\n```\n## Key decisions\nfake\n```\n## What must not change\nx\n\
            ## Done means\n1. a\n";
        let e = refused(body);
        assert!(e.contains("no `Key decisions` section"), "{e}");
        let fenced_items = APPROVED_DESIGN.replace(
            "3. A plan that contradicts the design is not approved.\n",
            "```\n3. not an item\n```\n3. A plan that contradicts the design is not approved.\n",
        );
        assert_eq!(parse(&fenced_items).unwrap().items.len(), 3);
    }

    #[test]
    fn fenced_text_under_an_item_stays_in_the_item() {
        let with = |cmd: &str| {
            let head = APPROVED_DESIGN.split("## Done means").next().unwrap();
            format!(
                "{head}## Done means\n1. Running this prints ok:\n   ```\n   {cmd}\n   ## not a heading\n   2. not an item\n   ```\n2. two\n"
            )
        };
        let old = parse(&with("sr x --old")).unwrap();
        assert_eq!(old.items.len(), 2);
        assert!(old.items[0].contains("sr x --old"), "{:?}", old.items);
        assert!(old.items[0].contains("## not a heading"));
        assert_ne!(old.items, parse(&with("sr x --new")).unwrap().items);
    }

    #[test]
    fn an_unindented_fence_after_an_item_stays_in_the_item() {
        for (gap, after, want) in [
            ("", "", "run sr x --old"),
            ("\n", "", "run sr x --old"),
            ("", "and see ok\n", "run sr x --old and see ok"),
        ] {
            let body = format!("1. run\n{gap}```\nsr x --old\n```\n{after}2. two\n");
            let mut problems = Vec::new();
            let items = parse_items(&body.lines().collect::<Vec<_>>(), &mut problems);
            assert!(problems.is_empty(), "{problems:?}");
            assert_eq!(items, [want, "two"], "{body:?}");
        }
    }

    #[test]
    fn a_changed_fenced_command_leaves_the_item_uncovered() {
        let s = Seed::new();
        let design = |cmd: &str, revises: Option<i64>| {
            let body = format!("1. Running this prints ok:\n   ```\n   {cmd}\n   ```\n");
            let item = parse_items(&body.lines().collect::<Vec<_>>(), &mut Vec::new());
            let refs: Vec<&str> = item.iter().map(String::as_str).collect();
            s.design(revises, &refs)
        };
        let old = design("sr x --old", None);
        let a = s.build(old, &[1]);
        let new = design("sr x --new", Some(old));
        let (items, _) = coverage(&s.conn, new).unwrap();
        assert!(items[0].covered_by.is_empty(), "{items:?}");
        let same = design("sr x --old", Some(new));
        let (items, _) = coverage(&s.conn, same).unwrap();
        assert_eq!(items[0].covered_by.len(), 1, "{items:?} {a}");
    }

    #[test]
    fn crlf_and_limits_are_handled() {
        let crlf = APPROVED_DESIGN.replace('\n', "\r\n");
        assert_eq!(parse(&crlf).unwrap(), parse(APPROVED_DESIGN).unwrap());
        let long = "x".repeat(MAX_TEXT_CHARS + 1);
        let body = APPROVED_DESIGN.replace("2. Tests cover each rule.", &format!("2. {long}"));
        assert!(refused(&body).contains("done item 2 is 2001 characters"));
        let many: String = (1..=MAX_ITEMS + 1)
            .map(|n| format!("{n}. item\n"))
            .collect();
        let body = APPROVED_DESIGN
            .split("## Done means")
            .next()
            .unwrap()
            .to_owned()
            + "## Done means\n"
            + &many;
        assert!(refused(&body).contains("limit is 50"));
        let body = APPROVED_DESIGN.replace("you approve the design", &long);
        assert!(refused(&body).contains("the goal is 2020 characters"));
    }

    #[test]
    fn a_repeated_section_is_refused() {
        let body = format!("{APPROVED_DESIGN}\n## Key decisions\nagain\n");
        assert!(refused(&body).contains("2 `Key decisions` sections"));
    }

    #[test]
    fn a_request_is_checked_and_briefed() {
        let r = Request::new(
            "Please\nfix the parser.\n",
            " Fix   the parser ",
            &["It parses".into(), " Tests pass ".into()],
        )
        .unwrap();
        assert_eq!(r.goal, "Fix the parser");
        let brief = r.brief("");
        assert!(brief.starts_with("## The user's request (verbatim)\n\nPlease\nfix the parser.\n\n## Goal\n\nFix the parser\n\n## Done items\n\n1. It parses\n2. Tests pass\n"));
        assert!(!brief.contains("Coordinator's notes"));
        assert!(
            r.brief("Look at x.rs")
                .ends_with("## Coordinator's notes\n\nLook at x.rs\n")
        );
        for (text, goal, done, want) in [
            ("", "g", vec!["a".to_owned()], "request is empty"),
            ("t", " ", vec!["a".to_owned()], "--goal is empty"),
            ("t", "g", vec![], "at least one --done"),
            ("t", "g", vec![" ".to_owned()], "--done item 1 is empty"),
            ("t\0", "g", vec!["a".to_owned()], "NUL"),
        ] {
            let e = Request::new(text, goal, &done).unwrap_err().to_string();
            assert!(e.contains(want), "{want}: {e}");
        }
        let big = "a".repeat(MAX_REQUEST_BYTES + 1);
        assert!(Request::new(&big, "g", &["a".to_owned()]).is_err());
        assert_ne!(
            r.sha256(),
            Request::new("other", "g", &["a".to_owned()])
                .unwrap()
                .sha256()
        );
    }

    #[test]
    fn printed_text_has_its_control_characters_escaped() {
        assert_eq!(
            escape("a\u{1b}[2Jb\r\nc\td\u{202e}"),
            "a\\u{001b}[2Jb\\u{000d}\nc\td\\u{202e}"
        );
        assert_eq!(escape("plain ünï"), "plain ünï");
    }

    fn escaped_after(prev: Option<char>, c: char) -> bool {
        is_escaped(prev, c)
    }

    #[test]
    fn escape_covers_every_hiding_and_reordering_character() {
        let ranges: &[(u32, u32)] = &[
            (0x00ad, 0x00ad),
            (0x034f, 0x034f),
            (0x061c, 0x061c),
            (0x180e, 0x180e),
            (0x200b, 0x200f),
            (0x2028, 0x202e),
            (0x2060, 0x206f),
            (0xfeff, 0xfeff),
            (0xfff0, 0xfffb),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0000, 0xe00ff),
            (0xe01f0, 0xe0fff),
        ];
        for &(lo, hi) in ranges {
            for u in [lo, hi, (lo + hi) / 2] {
                let c = char::from_u32(u).unwrap();
                assert!(escaped_after(Some('a'), c), "{u:04x} stays raw");
                assert_eq!(escape(&format!("a{c}b")), format!("a\\u{{{u:04x}}}b"));
            }
        }
        for u in [0x00, 0x07, 0x1b, 0x7f, 0x80, 0x9b, 0x9f, 0x0d] {
            assert!(escaped_after(None, char::from_u32(u).unwrap()), "{u:02x}");
        }
        // The edges just outside each range, and the left-out examples, stay raw.
        for c in [
            '\n',
            '\t',
            ' ',
            '\u{00a0}',
            '\u{00ae}',
            '\u{034e}',
            '\u{0350}',
            '\u{061b}',
            '\u{061d}',
            '\u{0600}',
            '\u{115f}',
            '\u{1160}',
            '\u{17b4}',
            '\u{17b5}',
            '\u{2000}',
            '\u{200a}',
            '\u{2027}',
            '\u{202f}',
            '\u{205f}',
            '\u{2070}',
            '\u{3000}',
            '\u{3164}',
            '\u{ffa0}',
            '\u{ffef}',
            '\u{fffc}',
            '\u{1bc9f}',
            '\u{1bca4}',
            '\u{1d172}',
            '\u{1d17b}',
            '\u{e1000}',
        ] {
            assert!(!escaped_after(Some('a'), c), "{:04x} is escaped", c as u32);
        }
        // Variation selectors need a base that can take them.
        let han = '\u{4e00}';
        assert!(!escaped_after(Some('a'), '\u{fe0f}'));
        assert!(!escaped_after(Some('a'), '\u{fe0e}'));
        assert!(escaped_after(None, '\u{fe0f}'));
        assert!(escaped_after(Some('\u{fe0f}'), '\u{fe0f}'));
        assert!(!escaped_after(Some(han), '\u{fe00}'));
        assert!(!escaped_after(Some('\u{20000}'), '\u{e0100}'));
        assert!(escaped_after(Some('a'), '\u{fe00}'));
        assert!(escaped_after(Some('a'), '\u{e0100}'));
        assert!(escaped_after(Some(han), '\u{e01f0}'));
        assert!(escaped_after(Some('\u{fe00}'), '\u{fe00}'));
        assert!(!escaped_after(Some('\u{1820}'), '\u{180b}'));
        assert!(escaped_after(Some('a'), '\u{180b}'));
        assert!(escaped_after(Some(han), '\u{180f}'));
        // A run, and the interleaved encoding, both escape.
        assert_eq!(
            escape("a\u{e0100}\u{e0101}\u{e0102}"),
            "a\\u{e0100}\\u{e0101}\\u{e0102}"
        );
        assert_eq!(
            escape("a\u{e0100}b\u{e0101}c\u{e0102}"),
            "a\\u{e0100}b\\u{e0101}c\\u{e0102}"
        );
        assert_eq!(
            escape("\u{4e00}\u{fe00}\u{fe00}\u{fe01}"),
            "\u{4e00}\u{fe00}\\u{fe00}\\u{fe01}"
        );
        // A tag sequence and a line separator are escaped.
        assert_eq!(escape("x\u{2028}y"), "x\\u{2028}y");
        assert_eq!(
            escape("\u{1f3f4}\u{e0067}\u{e007f}"),
            "\u{1f3f4}\\u{e0067}\\u{e007f}"
        );
    }

    #[test]
    fn multilingual_text_and_emoji_print_as_today() {
        for s in [
            "中文 \u{8fa8}\u{e0100} 日本語 \u{845b}\u{fe00}",
            "こんにちは、世界 ひらがな カタカナ",
            "مرحبا بالعالم",
            "שלום עולם",
            "नमस्ते दुनिया",
            "สวัสดีชาวโลก",
            "Привет, мир",
            "ᠮᠣᠩᠭᠣᠯ \u{1822}\u{180b}",
            "e\u{0301} n\u{0303} a\u{0308}",
            "\u{2764}\u{fe0f} \u{2764}\u{fe0e}",
            "\u{1f44d}\u{1f3fd}",
            "1\u{fe0f}\u{20e3}",
            "\u{1f1ef}\u{1f1f5}",
            "\u{a0}\u{2003}\u{3000}",
            "line one\nline two\ttabbed **md** `code`",
        ] {
            assert_eq!(escape(s), s);
            assert_eq!(escape_block(s, "  "), s.replace('\n', "\n  "));
        }
        // ZWJ and ZWNJ are escaped today and stay escaped.
        assert_eq!(
            escape("\u{1f468}\u{200d}\u{1f469}"),
            "\u{1f468}\\u{200d}\u{1f469}"
        );
        assert_eq!(escape("می\u{200c}خواهم"), "می\\u{200c}خواهم");
    }

    #[test]
    fn add_flags_are_checked_before_the_database() {
        let none = AddDesign::default();
        let e = plan_add("build", &none, "b").err().unwrap().to_string();
        assert!(e.contains("--design") && e.contains("--request"), "{e}");
        assert!(plan_add("misc", &none, "b").is_ok());
        let covers = [1];
        let link = AddDesign {
            design: Some("T-5"),
            covers: &covers,
            ..Default::default()
        };
        assert!(
            plan_add("build", &link, "")
                .unwrap_err()
                .to_string()
                .contains("needs a brief")
        );
        assert!(plan_add("misc", &link, "b").is_err());
        assert!(plan_add("build", &link, "b").is_ok());
        let both = AddDesign {
            request: Some("r"),
            goal: Some("g"),
            done: &["a".to_owned()],
            design: Some("T-5"),
            covers: &covers,
            ..Default::default()
        };
        assert!(
            plan_add("build", &both, "b")
                .unwrap_err()
                .to_string()
                .contains("cannot be combined")
        );
        let revises = AddDesign {
            revises: Some("T-5"),
            ..Default::default()
        };
        assert!(
            plan_add("doc", &revises, "")
                .unwrap_err()
                .to_string()
                .contains("--design-doc")
        );
        let doc = AddDesign {
            design_doc: true,
            ..Default::default()
        };
        assert!(plan_add("build", &doc, "").is_err());
        assert!(plan_add("doc", &doc, "").is_ok());
    }

    /// A repo with one workspace, design doc tasks and build tasks, for the coverage tests.
    struct Seed {
        conn: Connection,
    }

    impl Seed {
        fn new() -> Self {
            let conn = crate::db::open_memory().unwrap();
            conn.execute_batch(
                "INSERT INTO repo(path, default_base) VALUES ('/r', 'main');
                 INSERT INTO workspace(orca_id, repo_id, path) VALUES ('x::/r', 1, '/r');",
            )
            .unwrap();
            Seed { conn }
        }

        fn task(&self, kind: &str, doc: bool, revises: Option<i64>) -> i64 {
            self.conn
                .execute(
                    "INSERT INTO task(workspace_id, title, kind, design_doc, revises_task_id)
                     VALUES (1, 't', ?1, ?2, ?3)",
                    params![kind, doc, revises],
                )
                .unwrap();
            self.conn.last_insert_rowid()
        }

        fn event(&self, task: i64, kind: &str) -> i64 {
            store::add_event(&self.conn, task, None, kind, "test", None, None).unwrap()
        }

        /// A design doc task with one approved revision of `items`.
        fn design(&self, revises: Option<i64>, items: &[&str]) -> i64 {
            let t = self.task("doc", true, revises);
            let ev = self.event(t, "doc_submitted");
            self.conn
                .execute(
                    "INSERT INTO doc(task_id, revision, body, sha256, event_id)
                     VALUES (?1, 1, 'b', ?2, ?3)",
                    params![t, format!("{t:064x}"), ev],
                )
                .unwrap();
            let doc = self.conn.last_insert_rowid();
            let items: Vec<String> = items.iter().map(|s| (*s).to_owned()).collect();
            record_doc(
                &self.conn,
                t,
                doc,
                &format!("{t:064x}"),
                &Parsed {
                    goal: "g".into(),
                    key_decisions: "k".into(),
                    must_not_change: "m".into(),
                    items,
                },
            )
            .unwrap();
            self.approve(t, doc);
            t
        }

        fn approve(&self, task: i64, doc: i64) {
            let ev = self.event(task, "doc_approved");
            self.conn
                .execute(
                    "INSERT INTO doc_decision(doc_id, decision, actor, event_id)
                     VALUES (?1, 'approved', 'coordinator', ?2)",
                    params![doc, ev],
                )
                .unwrap();
            self.event(task, "done");
        }

        fn build(&self, design: i64, covers: &[i64]) -> i64 {
            let t = self.task("build", false, None);
            let d = approved_design(&self.conn, design).unwrap().unwrap();
            let ev = self.event(t, "design_linked");
            insert_link(&self.conn, t, d.id, covers, ev).unwrap();
            t
        }
    }

    #[test]
    fn coverage_lists_the_items_no_task_covers() {
        let s = Seed::new();
        let d = s.design(None, &["one", "two", "three"]);
        let a = s.build(d, &[1, 3]);
        let (items, tasks) = coverage(&s.conn, d).unwrap();
        assert_eq!(items[0].covered_by, [format!("T-{a}")]);
        assert!(items[1].covered_by.is_empty());
        assert_eq!(items[2].covered_by, [format!("T-{a}")]);
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].covers, [1, 3]);
    }

    #[test]
    fn a_canceled_task_covers_nothing() {
        let s = Seed::new();
        let d = s.design(None, &["one", "two"]);
        let a = s.build(d, &[1, 2]);
        s.event(a, "canceled");
        let (items, tasks) = coverage(&s.conn, d).unwrap();
        assert!(items.iter().all(|i| i.covered_by.is_empty()));
        assert_eq!(tasks[0].status, "canceled");
    }

    #[test]
    fn a_task_on_an_older_revision_covers_only_an_identical_item() {
        let s = Seed::new();
        let old = s.design(None, &["alpha", "beta", "gamma"]);
        let a = s.build(old, &[1, 2]);
        let new = s.design(Some(old), &["Alpha", "beta  ", "delta", "gamma"]);
        let (items, tasks) = coverage(&s.conn, new).unwrap();
        // Whitespace differences count as identical; a changed case or a new item does not.
        assert!(items[0].covered_by.is_empty(), "case changed");
        assert_eq!(items[1].covered_by, [format!("T-{a}")]);
        assert!(items[2].covered_by.is_empty());
        assert!(tasks[0].outdated, "the old link is shown as outdated");
        assert_eq!(
            task_design(&s.conn, a)
                .unwrap()
                .unwrap()
                .newer
                .unwrap()
                .design,
            format!("T-{new}")
        );
        let r = design_ref(&s.conn, a).unwrap().unwrap();
        assert!(r.outdated);
        assert_eq!(r.newer, Some(format!("T-{new}")));
    }

    #[test]
    fn a_link_resolves_only_to_the_newest_approved_design() {
        let s = Seed::new();
        let old = s.design(None, &["one"]);
        let new = s.design(Some(old), &["one"]);
        let e = resolve_link(&s.conn, 1, &format!("T-{old}"), &[1])
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains(&format!("replaced by T-{new}")), "{e}");
        let (d, covers) = resolve_link(&s.conn, 1, &format!("T-{new}"), &[1]).unwrap();
        assert_eq!((d.task_id, covers), (new, vec![1]));
        for (covers, want) in [
            (vec![2], "no done item 2"),
            (vec![0], "no done item 0"),
            (vec![1, 1], "twice"),
        ] {
            let e = resolve_link(&s.conn, 1, &format!("T-{new}"), &covers)
                .err()
                .unwrap()
                .to_string();
            assert!(e.contains(want), "{e}");
        }
        let build = s.task("build", false, None);
        let e = resolve_link(&s.conn, 1, &format!("T-{build}"), &[1])
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("not a design doc"), "{e}");
    }

    #[test]
    fn an_open_or_unapproved_design_cannot_be_linked_or_revised_twice() {
        let s = Seed::new();
        let open = s.task("doc", true, None);
        let e = resolve_link(&s.conn, 1, &format!("T-{open}"), &[1])
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("no approved revision"), "{e}");
        let e = resolve_revises(&s.conn, 1, &format!("T-{open}"))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains("no approved revision"), "{e}");
        let d = s.design(None, &["one"]);
        assert_eq!(resolve_revises(&s.conn, 1, &format!("T-{d}")).unwrap(), d);
        let rev = s.task("doc", true, Some(d));
        let e = resolve_revises(&s.conn, 1, &format!("T-{d}"))
            .err()
            .unwrap()
            .to_string();
        assert!(e.contains(&format!("T-{rev} is already revising")), "{e}");
        s.event(rev, "canceled");
        assert_eq!(resolve_revises(&s.conn, 1, &format!("T-{d}")).unwrap(), d);
    }

    #[test]
    fn a_link_to_an_unapproved_revision_is_refused_by_the_database() {
        let s = Seed::new();
        let t = s.task("doc", true, None);
        let ev = s.event(t, "doc_submitted");
        s.conn
            .execute(
                "INSERT INTO doc(task_id, revision, body, sha256, event_id) VALUES (?1, 1, 'b', 'a', ?2)",
                params![t, ev],
            )
            .unwrap();
        let doc = s.conn.last_insert_rowid();
        record_doc(
            &s.conn,
            t,
            doc,
            "a",
            &Parsed {
                goal: "g".into(),
                key_decisions: "k".into(),
                must_not_change: "m".into(),
                items: vec!["one".into()],
            },
        )
        .unwrap();
        let build = s.task("build", false, None);
        let ev = s.event(build, "design_linked");
        let design = latest_design(&s.conn, t).unwrap().unwrap();
        let err = insert_link(&s.conn, build, design.id, &[1], ev)
            .unwrap_err()
            .to_string();
        assert!(err.contains("must be approved"), "{err}");
    }
}
