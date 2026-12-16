//! Anchored wiring edits — how a generator wires its output into the app itself.
//!
//! The scaffold's `src/lib.rs` and `src/main.rs` carry stable anchor comments
//! (`// rush:routes`, `// rush:manage`, `// rush:router`, …). A generator describes its
//! wiring as a list of [`Edit`]s, each "put these lines before that anchor". [`run`]
//! applies them — or only plans them, for `--dry-run` — and says for each edit what
//! happened:
//!
//! - [`Outcome::Applied`] — the lines were inserted;
//! - [`Outcome::Present`] — the app already has them (a second run, or wired by hand),
//!   so nothing is added twice;
//! - [`Outcome::MissingAnchor`] — the file has no (or more than one) such anchor, as in
//!   an app generated before the anchors existed; the generator prints the recipe for
//!   that step instead, exactly as it always did;
//! - [`Outcome::Conflict`] — the file holds something the edit would clash with (a
//!   second `.assets(…)` call, say); also left to the recipe.
//!
//! The anchor line is never removed, so every later generator finds it again.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

thread_local! {
    /// Every edit [`run`] applied (with its outcome) while [`recording`] is active.
    static RECORD: RefCell<Option<Vec<Recorded>>> = const { RefCell::new(None) };
}

/// Run `f`, collecting the edits every [`run`] with `write` set decided inside it. This
/// is how `--dry-run` learns what the real run (on a scratch copy) wired.
pub fn recording<T>(f: impl FnOnce() -> T) -> (T, Vec<Recorded>) {
    let before = RECORD.with(|r| r.borrow_mut().replace(Vec::new()));
    let out = f();
    let recorded = RECORD.with(|r| std::mem::replace(&mut *r.borrow_mut(), before));
    (out, recorded.unwrap_or_default())
}

/// An applied edit, its outcome and the conflict note (see [`Report::conflict_note`]).
pub type Recorded = (Edit, Outcome, Option<String>);

/// One anchored insertion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    /// The recipe step this edit replaces (the generator names its steps).
    pub key: &'static str,
    /// The file to edit, relative to the app root.
    pub file: &'static str,
    /// The anchor, without the `// ` (e.g. `rush:routes`).
    pub anchor: &'static str,
    /// The lines to insert before the anchor, indented relative to each other; the
    /// anchor's own indentation is added to every non-empty line.
    pub lines: Vec<String>,
    /// If the file already contains any of these, the wiring is in place.
    pub present: Vec<String>,
    /// If the file contains any of these (and none of `present`), the edit would clash
    /// with what is there, so it is not applied.
    pub blockers: Vec<String>,
    /// What the file would hold if the app wired a value of the same type its own way
    /// (a `Mailer` built as `smtp`, storage kept in a `SharedStorage` binding, a
    /// `JobRunner` under another name): the type's name (`Mailer`) and the markers that
    /// show it. When one matches and none of `present` does, the edit is a
    /// [`Outcome::Conflict`], never a second value: `AppState::manage` keeps the last
    /// one, so a generated insert would silently replace the app's own.
    pub foreign: Option<Foreign>,
    /// Set by the generator when an earlier run (or the owner) already did this step in
    /// a way `src/lib.rs` does not show: the Mailer or storage backend built in another
    /// module and handed to `.manage(…)` as a call. Holds the type and the file that
    /// proves it ([`Taken`]); the edit is then a [`Outcome::Conflict`], never a second
    /// value that `manage` would let replace the first.
    pub taken: Option<Taken>,
    /// Set for a nested route: the line goes **inside the parent's `resources … { }` block**,
    /// not before the anchor (see [`Nest`]). The anchor is then only the fallback's name.
    pub nest: Option<Nest>,
}

/// Where a nested `resources` line goes: into the block of the parent's own
/// `resources "<parent>" => …` statement in `routes!`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Nest {
    /// The parent's base pattern, e.g. `/posts`.
    pub parent: String,
    /// The placeholder name to write after the parent's controller (`as person_id`) when
    /// `routes!` cannot derive it from the path; `None` when it can.
    pub param: Option<String>,
}

/// See [`Edit::taken`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Taken {
    pub what: &'static str,
    /// The file that shows the step is done (`src/mailers/user_mailer.rs`).
    pub by: String,
}

/// See [`Edit::foreign`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Foreign {
    /// The type, for the message ("an existing Mailer was found at …").
    pub what: &'static str,
    /// Markers (same syntax as `present`) of code that holds such a value.
    pub markers: Vec<String>,
    /// Lines holding any of these are not wiring (the `let _mailer = …` dev-mailbox
    /// example of a scaffold before 0.38, uncommented, manages nothing).
    pub except: Vec<String>,
}

impl Edit {
    pub fn new(key: &'static str, file: &'static str, anchor: &'static str) -> Self {
        Edit {
            key,
            file,
            anchor,
            lines: Vec::new(),
            present: Vec::new(),
            blockers: Vec::new(),
            foreign: None,
            taken: None,
            nest: None,
        }
    }

    /// Insert into the block of the parent's `resources` statement (see [`Nest`]).
    pub fn nested_in(mut self, parent: &str, param: Option<&str>) -> Self {
        self.nest = Some(Nest {
            parent: parent.to_string(),
            param: param.map(str::to_string),
        });
        self
    }

    pub fn lines<S: AsRef<str>>(mut self, lines: &[S]) -> Self {
        self.lines = lines.iter().map(|l| l.as_ref().to_string()).collect();
        self
    }

    pub fn present<S: AsRef<str>>(mut self, markers: &[S]) -> Self {
        self.present = markers.iter().map(|m| m.as_ref().to_string()).collect();
        self
    }

    pub fn blockers<S: AsRef<str>>(mut self, markers: &[S]) -> Self {
        self.blockers = markers.iter().map(|m| m.as_ref().to_string()).collect();
        self
    }

    pub fn foreign<S: AsRef<str>>(mut self, what: &'static str, markers: &[S]) -> Self {
        self.foreign = Some(Foreign {
            what,
            markers: markers.iter().map(|m| m.as_ref().to_string()).collect(),
            except: Vec::new(),
        });
        self
    }

    /// Lines holding any of `except` do not count as foreign wiring.
    pub fn foreign_except<S: AsRef<str>>(mut self, except: &[S]) -> Self {
        if let Some(f) = self.foreign.as_mut() {
            f.except = except.iter().map(|m| m.as_ref().to_string()).collect();
        }
        self
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Applied,
    Present,
    MissingAnchor,
    Conflict,
}

impl Outcome {
    /// The step needs no recipe: it is in the file now (or already was).
    pub fn wired(self) -> bool {
        matches!(self, Outcome::Applied | Outcome::Present)
    }

    /// The word `--dry-run` reports.
    pub fn status(self) -> &'static str {
        match self {
            Outcome::Applied => "insert",
            Outcome::Present => "present",
            Outcome::MissingAnchor => "missing-anchor",
            Outcome::Conflict => "conflict",
        }
    }
}

/// The result of [`run`]: one outcome per edit, in order.
#[derive(Debug)]
pub struct Report {
    pub edits: Vec<Edit>,
    pub outcomes: Vec<Outcome>,
    /// Per edit, why it is a conflict when the app already wires such a value itself.
    pub notes: Vec<Option<String>>,
}

impl Report {
    /// Whether the edit with this key is in place.
    pub fn wired(&self, key: &str) -> bool {
        let mut seen = false;
        for (edit, outcome) in self.edits.iter().zip(&self.outcomes) {
            if edit.key == key {
                seen = true;
                if !outcome.wired() {
                    return false;
                }
            }
        }
        seen
    }

    /// Whether an edit with this key was asked for and is not in place. An edit that was
    /// never asked for (a derived resource asks for no `parent-route`: its pages link the
    /// parent through the label, not through `path()`) is not missing.
    pub fn missing(&self, key: &str) -> bool {
        self.edits.iter().any(|e| e.key == key) && !self.wired(key)
    }

    /// Whether this run inserted the edit with this key (not merely found it in place).
    pub fn applied(&self, key: &str) -> bool {
        self.edits
            .iter()
            .zip(&self.outcomes)
            .any(|(e, o)| e.key == key && *o == Outcome::Applied)
    }

    /// The one-line reason the edit with this key was left alone because the app already
    /// wires a value of the same type (`an existing Mailer was found at src/lib.rs:103;
    /// not adding another`), when that is why.
    pub fn conflict_note(&self, key: &str) -> Option<&str> {
        self.edits
            .iter()
            .zip(&self.notes)
            .find(|(e, n)| e.key == key && n.is_some())
            .and_then(|(_, n)| n.as_deref())
    }

    /// The files that were (or, in a dry run, would be) changed, deduplicated.
    pub fn changed_files(&self) -> Vec<&'static str> {
        let mut files: Vec<&'static str> = Vec::new();
        for (edit, outcome) in self.edits.iter().zip(&self.outcomes) {
            if *outcome == Outcome::Applied && !files.contains(&edit.file) {
                files.push(edit.file);
            }
        }
        files
    }

    /// `  ~ src/lib.rs (wired: routes, manage)` lines for the generator's summary.
    pub fn summary_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        for file in self.changed_files() {
            let mut keys: Vec<&str> = Vec::new();
            for (e, o) in self.edits.iter().zip(&self.outcomes) {
                if e.file == file && *o == Outcome::Applied && !keys.contains(&e.key) {
                    keys.push(e.key);
                }
            }
            out.push(format!("  ~ {file} (wired: {})", keys.join(", ")));
        }
        out
    }
}

/// The index of the one line holding `// <anchor>`; `None` when absent or ambiguous.
fn anchor_line(src: &str, anchor: &str) -> Option<usize> {
    let want = format!("// {anchor}");
    let mut found = None;
    for (n, line) in src.lines().enumerate() {
        let t = line.trim();
        if t == want || t.strip_prefix(&want).is_some_and(|r| r.starts_with(' ')) {
            if found.is_some() {
                return None;
            }
            found = Some(n);
        }
    }
    found
}

/// Insert `lines` into `src` before line number `at`, keeping the file's trailing
/// newline (or lack of one) and its line endings: a CRLF file gets CRLF on the lines
/// added, every other line is left byte for byte. Shared with the module-root
/// declarations.
pub fn insert_lines(src: &str, at: usize, lines: &[String]) -> String {
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let segments: Vec<&str> = src.split_inclusive('\n').collect();
    let at = at.min(segments.len());
    let mut out = segments[..at].concat();
    if at == segments.len() && !out.is_empty() && !out.ends_with('\n') {
        // Appending after a last line that has no newline: keep that "no trailing
        // newline" shape, but the new lines still start on their own line.
        out.push_str(eol);
        out.push_str(&lines.join(eol));
        return out;
    }
    for l in lines {
        out.push_str(l);
        out.push_str(eol);
    }
    out.push_str(&segments[at..].concat());
    out
}

/// The module name of a `pub mod x;` / `mod x;` line.
fn mod_name(line: &str) -> Option<&str> {
    let t = line.trim();
    let rest = t
        .strip_prefix("pub mod ")
        .or_else(|| t.strip_prefix("mod "))?;
    rest.strip_suffix(';')
        .filter(|n| !n.is_empty() && !n.contains(' '))
}

/// Add `decl` (`pub mod x;`) to `src` among the module declarations already there, in
/// alphabetical position — the order `cargo fmt` keeps a run of `mod` lines in, so the
/// owner's next `cargo fmt` does not move it. `near` names a module whose run to use
/// (the scaffold's `resources` in lib.rs); without it, the last run, or the end of the
/// file when there is none. `None` when `near` names no module declared here.
pub fn insert_mod_sorted(src: &str, decl: &str, near: Option<&str>) -> Option<String> {
    let new_name = mod_name(decl)?;
    let lines: Vec<&str> = src.lines().collect();
    // A module's attribute and doc lines (`#[cfg(..)]`, `///`) belong to it: the unit
    // starts at the first of them, so an insertion before the module goes above them
    // and never between them and their `mod` line.
    let unit_start = |i: usize| {
        let mut s = i;
        while s > 0 && {
            let t = lines[s - 1].trim_start();
            t.starts_with("#[") || t.starts_with("///")
        } {
            s -= 1;
        }
        s
    };
    // Runs of consecutive module declarations (units), as (first line, one past the last).
    let mut runs: Vec<(usize, usize)> = Vec::new();
    for (i, l) in lines.iter().enumerate() {
        if mod_name(l).is_some() {
            let start = unit_start(i);
            match runs.last_mut() {
                Some((_, end)) if *end == start => *end = i + 1,
                _ => runs.push((start, i + 1)),
            }
        }
    }
    let run = match near {
        Some(m) => *runs
            .iter()
            .find(|(a, b)| lines[*a..*b].iter().any(|l| mod_name(l) == Some(m)))?,
        None => match runs.last() {
            Some(run) => *run,
            None => {
                let at = lines.len();
                return Some(insert_lines(src, at, &[decl.to_string()]));
            }
        },
    };
    let at = (run.0..run.1)
        .find(|i| mod_name(lines[*i]).is_some_and(|n| n > new_name))
        .map_or(run.1, unit_start);
    Some(insert_lines(src, at, &[decl.to_string()]))
}

/// Whether `code` holds `marker`. A plain marker is a substring. `A&&B` needs both parts
/// inside one statement (between two `;`), so a marker can name the wiring statement
/// itself (`.manage(` of a `Mailer`) and not any code that merely mentions the type.
fn has_marker(code: &str, marker: &str) -> bool {
    if !marker.contains("&&") {
        return code.contains(marker);
    }
    let parts: Vec<&str> = marker.split("&&").collect();
    code.split(';')
        .any(|statement| parts.iter().all(|p| statement.contains(p)))
}

/// `src` with every comment line blanked (line numbers kept): markers are looked for in
/// code only, so a commented-out `// let app = app.manage(mailer);` is not wiring (and
/// must not hide the fallback recipe either).
fn code_of(src: &str) -> String {
    src.lines()
        .map(|l| {
            if l.trim_start().starts_with("//") {
                ""
            } else {
                l
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// The 0-based line of code in `src` that already holds a value of the edit's
/// [`Foreign`] type, wired some way the edit's own `present` markers do not name.
/// `use` lines and the `except` lines do not count.
fn foreign_line(src: &str, edit: &Edit) -> Option<usize> {
    let foreign = edit.foreign.as_ref()?;
    let code: String = code_of(src)
        .lines()
        .map(|l| {
            let t = l.trim_start();
            let skipped = t.starts_with("use ")
                || t.starts_with("pub use ")
                || foreign.except.iter().any(|x| l.contains(x.as_str()));
            if skipped { "" } else { l }
        })
        .collect::<Vec<_>>()
        .join("\n");
    foreign
        .markers
        .iter()
        .filter(|m| has_marker(&code, m))
        .filter_map(|m| {
            let first = m.split("&&").next().unwrap_or(m);
            code.lines().position(|l| l.contains(first))
        })
        .min()
}

/// Why an edit is a [`Outcome::Conflict`] when foreign wiring caused it: "an existing
/// Mailer was found at src/lib.rs:103; not adding another".
pub fn foreign_note(src: &str, edit: &Edit) -> Option<String> {
    if let Some(t) = &edit.taken {
        return Some(format!(
            "an existing {} is wired through {}; not adding another",
            t.what, t.by
        ));
    }
    let what = edit.foreign.as_ref()?.what;
    let line = foreign_line(src, edit)?;
    Some(format!(
        "an existing {what} was found at {}:{}; not adding another",
        edit.file,
        line + 1
    ))
}

/// Decide one edit against `src`; on [`Outcome::Applied`] also return the new source.
pub fn apply_to(src: &str, edit: &Edit) -> (Outcome, Option<String>) {
    let code = code_of(src);
    if edit.present.iter().any(|m| has_marker(&code, m)) {
        return (Outcome::Present, None);
    }
    if let Some(nest) = &edit.nest {
        return apply_nest(src, edit, nest);
    }
    // An earlier run or the owner wired this in another module: leave it be.
    if edit.taken.is_some() {
        return (Outcome::Conflict, None);
    }
    // The app wired a value of this type its own way: leave it be.
    if foreign_line(src, edit).is_some() {
        return (Outcome::Conflict, None);
    }
    let Some(at) = anchor_line(src, edit.anchor) else {
        return (Outcome::MissingAnchor, None);
    };
    if edit.blockers.iter().any(|m| has_marker(&code, m)) {
        return (Outcome::Conflict, None);
    }
    let indent: String = src
        .lines()
        .nth(at)
        .map(|l| l.chars().take_while(|c| c.is_whitespace()).collect())
        .unwrap_or_default();
    let lines: Vec<String> = edit
        .lines
        .iter()
        .map(|l| {
            if l.is_empty() {
                String::new()
            } else {
                format!("{indent}{l}")
            }
        })
        .collect();
    (Outcome::Applied, Some(insert_lines(src, at, &lines)))
}

/// Put `edit.lines` into the block of the parent's `resources "<parent>" => …` statement.
///
/// Three shapes are understood, anything else is [`Outcome::MissingAnchor`] (the generator
/// prints the lines as a recipe instead of guessing):
///
/// - a one-line `resources "/posts" => PostsController;` becomes a block holding the lines;
/// - a statement that already opens a block (`… PostsController {`) gets the lines before the
///   `}` that closes it;
/// - a `declare`d or merged-router parent has no `resources` statement to nest into.
fn apply_nest(src: &str, edit: &Edit, nest: &Nest) -> (Outcome, Option<String>) {
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let lines: Vec<&str> = src.lines().collect();
    let head = format!("resources \"{}\" =>", nest.parent);
    let Some(at) = lines.iter().position(|l| l.trim_start().starts_with(&head)) else {
        return (Outcome::MissingAnchor, None);
    };
    // The statement must be the only one on its line(s).
    let stmt = lines[at].trim_end();
    let indent: String = lines[at]
        .chars()
        .take_while(|c| c.is_whitespace())
        .collect();
    let as_part = nest
        .param
        .as_deref()
        .map(|p| format!(" as {p}"))
        .unwrap_or_default();
    let body_indent = format!("{indent}    ");
    let new_lines: Vec<String> = edit
        .lines
        .iter()
        .map(|l| format!("{body_indent}{l}"))
        .collect();

    let mut out: Vec<String> = lines.iter().map(|l| l.to_string()).collect();
    if let Some(open) = stmt.strip_suffix(';') {
        // One-line statement → block.
        if open.contains('{') {
            return (Outcome::MissingAnchor, None);
        }
        let mut block = vec![format!("{open}{as_part} {{")];
        block.extend(new_lines);
        block.push(format!("{indent}}}"));
        out.splice(at..=at, block);
    } else if stmt.ends_with('{') {
        // Existing block → before its closing brace (same indent as the statement).
        let Some(close) = lines
            .iter()
            .enumerate()
            .skip(at + 1)
            .find(|(_, l)| {
                let t = l.trim();
                (t == "}" || t == "};")
                    && l.starts_with(&indent)
                    && l[indent.len()..].trim_start() == t
            })
            .map(|(i, _)| i)
        else {
            return (Outcome::MissingAnchor, None);
        };
        if !as_part.is_empty() && !stmt.contains(" as ") {
            let open = stmt.trim_end_matches('{').trim_end().to_string();
            out[at] = format!("{open}{as_part} {{");
        }
        out.splice(close..close, new_lines);
    } else {
        return (Outcome::MissingAnchor, None);
    }
    let mut text = out.join(eol);
    if src.ends_with('\n') {
        text.push_str(eol);
    }
    (Outcome::Applied, Some(text))
}

/// Apply `edits` in order under `root`. Edits to one file see each other's insertions
/// (an edit may target an anchor an earlier edit created). With `write` false nothing
/// is written — the same outcomes, for `--dry-run`.
pub fn run(root: &Path, edits: Vec<Edit>, write: bool) -> Result<Report, String> {
    let mut sources: BTreeMap<&'static str, Option<String>> = BTreeMap::new();
    let mut dirty: Vec<&'static str> = Vec::new();
    let mut outcomes = Vec::new();
    let mut notes: Vec<Option<String>> = Vec::new();
    for edit in &edits {
        let slot = sources
            .entry(edit.file)
            .or_insert_with(|| fs::read_to_string(root.join(edit.file)).ok());
        let Some(src) = slot.as_ref() else {
            outcomes.push(Outcome::MissingAnchor);
            notes.push(None);
            continue;
        };
        let (outcome, new) = apply_to(src, edit);
        notes.push(if outcome == Outcome::Conflict {
            foreign_note(src, edit)
        } else {
            None
        });
        if let Some(new) = new {
            *slot = Some(new);
            if !dirty.contains(&edit.file) {
                dirty.push(edit.file);
            }
        }
        outcomes.push(outcome);
    }
    if write {
        for file in dirty {
            if let Some(Some(src)) = sources.get(file) {
                fs::write(root.join(file), src)
                    .map_err(|e| format!("could not edit {file}: {e}"))?;
            }
        }
    }
    if write {
        RECORD.with(|r| {
            if let Some(log) = r.borrow_mut().as_mut() {
                log.extend(
                    edits
                        .iter()
                        .cloned()
                        .zip(outcomes.iter().copied())
                        .zip(notes.iter().cloned())
                        .map(|((e, o), n)| (e, o, n)),
                );
            }
        });
    }
    Ok(Report {
        edits,
        outcomes,
        notes,
    })
}

fn json_str(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// How a generator's run changed one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Create,
    Modify,
}

impl Kind {
    fn word(self) -> &'static str {
        match self {
            Kind::Create => "create",
            Kind::Modify => "modify",
        }
    }
}

/// The `--dry-run` document: every path the real run creates or modifies (`files`, each
/// with its `kind`: Cargo.toml, mod roots and test helpers included, not only the
/// generated files) and, for the wiring done at `// rush:` anchors, one entry per edit
/// (`edits`: the anchor, the lines inserted, and `status` — `insert`, `present`,
/// `missing-anchor` or `conflict`). `--dry-run` alone prints this for every generator.
pub fn dry_run_json(generator: &str, files: &[(String, Kind)], edits: &[Recorded]) -> String {
    let mut out = String::new();
    out.push_str("{\n");
    out.push_str(&format!("  \"generator\": {},\n", json_str(generator)));
    out.push_str("  \"dry_run\": true,\n");
    out.push_str("  \"files\": [");
    for (i, (f, kind)) in files.iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        out.push_str(&format!(
            "    {{ \"path\": {}, \"kind\": {} }}",
            json_str(f),
            json_str(kind.word())
        ));
    }
    out.push_str(if files.is_empty() { "],\n" } else { "\n  ],\n" });
    out.push_str("  \"edits\": [");
    for (i, (e, o, note)) in edits.iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        let lines = e
            .lines
            .iter()
            .map(|l| json_str(l))
            .collect::<Vec<_>>()
            .join(", ");
        out.push_str(&format!(
            "    {{ \"key\": {}, \"file\": {}, \"anchor\": {}, \"status\": {}, \"lines\": [{}]{} }}",
            json_str(e.key),
            json_str(e.file),
            json_str(e.anchor),
            json_str(o.status()),
            lines,
            note.as_deref()
                .map(|n| format!(", \"note\": {}", json_str(n)))
                .unwrap_or_default()
        ));
    }
    out.push_str(if edits.is_empty() { "]\n" } else { "\n  ]\n" });
    out.push_str("}\n");
    out
}

// ---------------------------------------------------------------------------------
// What each generator wires. Names are paths from the crate root, so no `use` line is
// needed (and no generator can collide with another's imports).
// ---------------------------------------------------------------------------------

const LIB: &str = "src/lib.rs";
const MAIN: &str = "src/main.rs";
const SEED: &str = "src/bin/seed.rs";

/// Columns a statement may take before rustfmt wraps it, and the indent of the wiring
/// anchors (`build_app`'s and `main`'s bodies). Lines are shaped the way `cargo fmt`
/// would leave them, so the owner's next `cargo fmt --check` has nothing to change there.
const WIDTH: usize = 100;
const BODY_INDENT: usize = 4;

/// How long one `rustfmt` run may take. A generator that waits longer keeps the source as it
/// is: a stuck `rustfmt` must not hang `rush`.
const RUSTFMT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// `src` as `rustfmt --edition <edition>` formats it, from stdin to stdout. `dir` is where
/// `rustfmt` looks for a `rustfmt.toml` (the current directory if `None`). Returns `None` where
/// `rustfmt` is absent, rejects the source (a rustup proxy without the component exits non-zero
/// too) or takes longer than [`RUSTFMT_TIMEOUT`].
pub fn rustfmt(src: &str, dir: Option<&Path>, edition: &str) -> Option<String> {
    rustfmt_with(Path::new("rustfmt"), src, dir, edition, RUSTFMT_TIMEOUT)
}

/// [`rustfmt`] with the program and the time limit as parameters (tests use a stuck program).
fn rustfmt_with(
    program: &Path,
    src: &str,
    dir: Option<&Path>,
    edition: &str,
    timeout: std::time::Duration,
) -> Option<String> {
    use std::io::{Read as _, Write as _};
    use std::process::{Command, Stdio};
    let mut cmd = Command::new(program);
    cmd.args(["--edition", edition, "--emit", "stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(dir) = dir {
        cmd.current_dir(dir);
    }
    let mut child = cmd.spawn().ok()?;
    let mut stdin = child.stdin.take()?;
    let mut stdout = child.stdout.take()?;
    // Separate threads write and read, so a large file cannot fill both pipes at once. The
    // reader sends the output when `rustfmt` closes stdout, or the timeout ends the wait.
    let input = src.to_string();
    std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut out = Vec::new();
        let _ = tx.send(stdout.read_to_end(&mut out).map(|_| out));
    });
    let Ok(Ok(out)) = rx.recv_timeout(timeout) else {
        let _ = child.kill();
        let _ = child.wait();
        return None;
    };
    if !child.wait().ok()?.success() {
        return None;
    }
    String::from_utf8(out).ok()
}

/// One statement at body indent, in the shape `rustfmt` gives it. Asks `rustfmt` to format the
/// statement inside a function body, so a long path or turbofish wraps exactly as
/// `cargo fmt --check` expects. Returns `None` where [`rustfmt`] gives no output.
fn rustfmt_statement(stmt: &str) -> Option<Vec<String>> {
    let text = rustfmt(&format!("fn f() {{\n    {stmt}\n}}\n"), None, "2024")?;
    let lines: Vec<&str> = text.lines().collect();
    let body = lines.get(1..lines.len().checked_sub(1)?)?;
    // The statement has no leading indent in an edit's `lines`: the edit adds the anchor's.
    Some(
        body.iter()
            .map(|l| l.strip_prefix("    ").unwrap_or(l).to_string())
            .collect(),
    )
}

/// `head expr`, on one line when it fits, else broken the way `rustfmt` breaks it.
fn break_after_eq(head: &str, expr: &str) -> Vec<String> {
    let one = format!("{head} {expr}");
    // Without `rustfmt`, fall back to the width rule (it misses a few shapes of long calls).
    rustfmt_statement(&one).unwrap_or_else(|| {
        if BODY_INDENT + one.len() <= WIDTH {
            vec![one]
        } else {
            vec![head.to_string(), format!("    {expr}")]
        }
    })
}

/// The session-revocation install, in rustfmt's shape for a long turbofish.
fn revocation_lines(model: &str) -> Vec<String> {
    let one = format!(
        "let app = app.manage(onrush::auth::SessionRevocationVerifier::<{model}>::shared());"
    );
    if BODY_INDENT + one.len() <= WIDTH {
        vec![one]
    } else {
        vec![
            "let app = app.manage(onrush::auth::SessionRevocationVerifier::<".to_string(),
            format!("    {model},"),
            ">::shared());".to_string(),
        ]
    }
}

/// `gen resource` (HTML): the `resources` route, one upload route per attachment, the
/// `declare` a `references` parent's link needs, and the shared storage attachments use.
pub fn resource_edits(
    singular: &str,
    controller: &str,
    table: &str,
    attachments: &[&str],
    parent_paths: &[String],
) -> Vec<Edit> {
    let module = format!("crate::controllers::{singular}_controller");
    // One edit per route, so a hand-wired `resources` line never hides a missing
    // upload route (each is detected on its own pattern).
    let mut edits = vec![
        Edit::new("routes", LIB, "rush:routes")
            .lines(&[format!("resources \"/{table}\" => {module}::{controller};")])
            .present(&[format!("resources \"/{table}\"")]),
    ];
    for n in attachments {
        edits.push(
            Edit::new("routes", LIB, "rush:routes")
                .lines(&[format!(
                    "post \"/{table}/{{id}}/{n}\" => {module}::upload_{n};"
                )])
                .present(&[format!("\"/{table}/{{id}}/{n}\"")]),
        );
    }
    if !attachments.is_empty() {
        edits.push(storage_edit());
    }
    for parent in parent_paths {
        edits.push(
            Edit::new("parent-route", LIB, "rush:routes")
                .lines(&[format!("declare \"/{parent}/{{id}}\";")])
                .present(&[
                    format!("\"/{parent}/{{id}}\""),
                    format!("resources \"/{parent}\""),
                ]),
        );
    }
    edits
}

/// `gen resource` for a derived resource: `resources "/{table}" => derived <Resource>;` at the
/// `// rush:routes` anchor (no controller, so no upload routes and no parents either: a resource
/// with either one is generated with its controller).
pub fn derived_resource_edits(singular: &str, struct_name: &str, table: &str) -> Vec<Edit> {
    vec![
        Edit::new("routes", LIB, "rush:routes")
            .lines(&[format!(
                "resources \"/{table}\" => derived crate::resources::{singular}::{struct_name};"
            )])
            .present(&[format!("resources \"/{table}\"")]),
    ]
}

/// The path `routes!` mounts `struct_name` at with `derived` (`resources "/posts" => derived
/// crate::resources::post::Post …`): the pattern as written, `"/posts"`. The resource path
/// matches when it is `struct_name` or ends in `::struct_name`. The statement may span lines;
/// `//` comments are skipped. `None` when no `derived` statement names the resource (a
/// controller or `--json` resource, or one routed outside `routes!`).
pub fn find_derived_mount(src: &str, struct_name: &str) -> Option<String> {
    // Drop `//` comments (outside string literals) so a commented-out mount does not count.
    let code: String = src
        .lines()
        .map(|line| {
            let mut in_str = false;
            let mut prev = '\0';
            let mut cut = line.len();
            for (i, c) in line.char_indices() {
                if c == '"' && prev != '\\' {
                    in_str = !in_str;
                } else if !in_str && c == '/' && prev == '/' {
                    cut = i - 1;
                    break;
                }
                prev = c;
            }
            &line[..cut]
        })
        .collect::<Vec<_>>()
        .join("\n");
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let mut rest = code.as_str();
    while let Some(at) = rest.find("resources") {
        let before = rest[..at].chars().next_back();
        let after = &rest[at + "resources".len()..];
        rest = after;
        if before.is_some_and(is_word) || after.chars().next().is_some_and(is_word) {
            continue;
        }
        let Some(after) = after.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(close) = after.find('"') else {
            continue;
        };
        let pattern = &after[..close];
        let Some(after) = after[close + 1..].trim_start().strip_prefix("=>") else {
            continue;
        };
        let Some(after) = after.trim_start().strip_prefix("derived") else {
            continue;
        };
        if !after.starts_with(char::is_whitespace) {
            continue; // `derived_mod::Post`, a controller path
        }
        let after = after.trim_start();
        let end = after
            .find(|c: char| !(is_word(c) || c == ':'))
            .unwrap_or(after.len());
        let path = &after[..end];
        if path == struct_name || path.ends_with(&format!("::{struct_name}")) {
            return Some(pattern.to_string());
        }
    }
    None
}

/// The template-name stem the derived pages look up for a mount pattern (`onrush::crud`'s
/// `{table}`): the pattern without its leading `/`, other `/` and `-` as `_`.
pub fn mount_table(pattern: &str) -> String {
    pattern.trim_start_matches('/').replace(['/', '-'], "_")
}

/// How [`mount_pages`] found the resource's `resources … => derived …` statement.
#[derive(Debug, PartialEq, Eq)]
pub enum PagesMount {
    /// The statement now reads `… derived <Resource> with <pages>…`; the new source.
    Rewritten(String),
    /// It already names a `with` type (this one or another): left alone.
    AlreadyHasPages,
    /// No `resources "/{table}" => derived …` statement on a line of its own in the source
    /// (a controller mount, a merged router, a `declare`): nothing to rewrite.
    NoDerivedStatement,
}

/// Rewrite `resources "/{table}" => derived Path…` to `… derived Path with {pages}…` in the
/// `routes!` source, keeping whatever follows the resource path (`;`, `as x {`, `{ actions … }`).
/// Line-based like the anchored edits: a statement split over several lines is
/// [`PagesMount::NoDerivedStatement`] and the caller prints the line as a recipe.
pub fn mount_pages(src: &str, table: &str, pages: &str) -> PagesMount {
    let head = format!("resources \"/{table}\" =>");
    let eol = if src.contains("\r\n") { "\r\n" } else { "\n" };
    let mut found = false;
    let mut out: Vec<String> = Vec::new();
    for line in src.lines() {
        let trimmed = line.trim_start();
        let rest = trimmed
            .strip_prefix(&head)
            .map(str::trim_start)
            .and_then(|r| r.strip_prefix("derived"))
            .filter(|r| r.starts_with(char::is_whitespace));
        match rest {
            Some(rest) if !found => {
                found = true;
                let rest = rest.trim_start();
                let end = rest
                    .find(|c: char| c.is_whitespace() || c == ';' || c == '{')
                    .unwrap_or(rest.len());
                let (path, tail) = rest.split_at(end);
                if tail.trim_start().starts_with("with ") || tail.trim_start().starts_with("with\t")
                {
                    return PagesMount::AlreadyHasPages;
                }
                let indent = &line[..line.len() - trimmed.len()];
                out.push(format!("{indent}{head} derived {path} with {pages}{tail}"));
            }
            _ => out.push(line.to_string()),
        }
    }
    if !found {
        return PagesMount::NoDerivedStatement;
    }
    let mut text = out.join(eol);
    if src.ends_with('\n') {
        text.push_str(eol);
    }
    PagesMount::Rewritten(text)
}

/// `gen resource --nested`: the child's `resources` line inside its parent's block, the parent's
/// `declare` is not needed (the parent must already be a `resources` statement).
pub fn nested_resource_edits(
    singular: &str,
    controller: &str,
    table: &str,
    parent_table: &str,
    param: Option<&str>,
) -> Vec<Edit> {
    let module = format!("crate::controllers::{singular}_controller");
    vec![
        Edit::new("nest", LIB, "rush:routes")
            .lines(&[format!("resources \"/{table}\" => {module}::{controller};")])
            .present(&[format!("resources \"/{table}\"")])
            .nested_in(&format!("/{parent_table}"), param),
    ]
}

/// `gen resource --nested` for derived pages: `resources "/{table}" => derived …;` inside the
/// parent's block (the parent may be derived or a controller; see [`nested_resource_edits`]).
pub fn nested_derived_resource_edits(
    singular: &str,
    struct_name: &str,
    table: &str,
    parent_table: &str,
    param: Option<&str>,
) -> Vec<Edit> {
    vec![
        Edit::new("nest", LIB, "rush:routes")
            .lines(&[format!(
                "resources \"/{table}\" => derived crate::resources::{singular}::{struct_name};"
            )])
            .present(&[format!("resources \"/{table}\"")])
            .nested_in(&format!("/{parent_table}"), param),
    ]
}

/// The first `.rs` file under `dir` (relative to `root`, sorted) other than `mod.rs` and
/// `own.rs` for which `holds` is true: the proof that another module already did a
/// wiring step whose call `src/lib.rs` need not name.
fn other_module(root: &Path, dir: &str, own: &str, holds: impl Fn(&str) -> bool) -> Option<String> {
    let mut names: Vec<String> = fs::read_dir(root.join(dir))
        .ok()?
        .filter_map(|e| e.ok()?.file_name().into_string().ok())
        .filter(|n| n.ends_with(".rs") && n != "mod.rs" && *n != format!("{own}.rs"))
        .collect();
    names.sort();
    names.into_iter().find_map(|n| {
        let text = fs::read_to_string(root.join(dir).join(&n)).ok()?;
        holds(&text).then(|| format!("{dir}/{n}"))
    })
}

/// Another mailer module already exists (`own` is the one being generated): the app's
/// Mailer is managed already, maybe by `.manage(crate::mail::transport()?)`.
pub fn mailer_taken(root: &Path, own: &str) -> Option<String> {
    other_module(root, "src/mailers", own, |_| true)
}

/// Another resource already has an attachment field, so the app manages its storage.
pub fn storage_taken(root: &Path, own: &str) -> Option<String> {
    other_module(root, "src/resources", own, |t| {
        t.lines()
            .any(|l| l.contains("rush(") && l.contains("attachment"))
    })
}

/// Mark the edit under `key` as already done elsewhere (see [`Edit::taken`]).
pub fn mark_taken(edits: &mut [Edit], key: &str, what: &'static str, by: Option<String>) {
    if let Some(by) = by {
        for e in edits.iter_mut().filter(|e| e.key == key) {
            e.taken = Some(Taken {
                what,
                by: by.clone(),
            });
        }
    }
}

/// Attachment storage, managed once per app (the first attachment field adds it).
fn storage_edit() -> Edit {
    Edit::new("storage", LIB, "rush:manage")
        .lines(&[
            "// Attachments need a managed storage backend. Dev/single-node: LocalStorage;",
            "// production: onrush-storage-cloud (experimental). Tests get a throwaway temp",
            "// dir, so `cargo test` never writes into the real ./storage.",
            "let storage = if app.config().environment.is_test() {",
            "    LocalStorage::new(",
            "        std::env::temp_dir().join(format!(\"onrush-test-storage-{}\", std::process::id())),",
            "    )",
            "} else {",
            "    LocalStorage::from_env()",
            "};",
            "let app = app.manage::<SharedStorage>(std::sync::Arc::new(storage));",
        ])
        // The `manage::<SharedStorage>(…)` statement, not a bare `use …SharedStorage;`.
        .present(&["SharedStorage>("])
        // Storage the app keeps in its own binding (`let storage: SharedStorage = …;
        // app.manage(storage)`) or builds with a backend of its own: `manage` would
        // replace it with the generated LocalStorage.
        .foreign(
            "storage backend",
            &[
                "SharedStorage",
                "LocalStorage::",
                "CloudStorage::",
                "S3Builder",
                "GcsBuilder",
                "AzureBuilder",
            ],
        )
}

/// `gen resource --json`: its own `PolicyRouter::api` group, merged *under* the browser
/// router so the browser group keeps supplying the app's fallback (the 404 page).
pub fn json_resource_edits(singular: &str, struct_name: &str, table: &str) -> Vec<Edit> {
    let path = format!("crate::resources::{singular}::{struct_name}");
    vec![
        Edit::new("router", LIB, "rush:router")
            .lines(&[
                "{".to_string(),
                "    // AllowAll makes this API public. Replace it with your own Policy (or make"
                    .to_string(),
                "    // the resource actor-aware with #[rush(actor)]) before you ship.".to_string(),
                "    use onrush::json::JsonApi;".to_string(),
                "    use onrush::web::authz::{AllowAll, shared};".to_string(),
                "    use onrush::web::axum::Extension;".to_string(),
                "    router = PolicyRouter::api(".to_string(),
                "        JsonApi::new()".to_string(),
                format!("            .resource::<{path}>(\"/api/{table}\")"),
                "            .into_router()".to_string(),
                "            .layer(Extension(shared(AllowAll))),".to_string(),
                "        app.state().clone(),".to_string(),
                "    )".to_string(),
                "    .merge(router);".to_string(),
                "}".to_string(),
            ])
            // `json_resources::<R>` was removed in 0.24, but an app still pinned to 0.23 may
            // have the line: recognize it so `gen` does not mount the same routes twice.
            .present(&[
                format!(".resource::<{path}>(\"/api/{table}\")"),
                format!("json_resources::<{path}>"),
                format!("json_resources::<{struct_name}>"),
            ]),
    ]
}

/// `gen auth`: the `declare` list, the library auth router and the two-factor controller in
/// the browser pipeline, and the session-revocation install.
#[cfg(test)]
pub fn auth_edits(singular: &str, struct_name: &str, controller: &str) -> Vec<Edit> {
    auth_edits_with(
        singular,
        struct_name,
        controller,
        crate::gen_auth::Registration::Open,
    )
}

/// `auth_edits` for a registration mode. `Closed` and `Invite` declare no `/register`, and
/// mount `routes_with` with the mode. `Invite` also declares and mounts the invitation routes.
pub fn auth_edits_with(
    singular: &str,
    struct_name: &str,
    controller: &str,
    registration: crate::gen_auth::Registration,
) -> Vec<Edit> {
    use crate::gen_auth::Registration;
    let model = format!("crate::resources::{singular}::{struct_name}");
    let register = if registration == Registration::Open {
        "\"/register\", "
    } else {
        ""
    };
    let first = format!("declare {register}\"/login\", \"/logout\", \"/password/reset\",");
    // The last declare line ends the `declare` statement. An invite-only app adds one more.
    let (last, invite_line) = if registration == Registration::Invite {
        (
            "    \"/mfa/challenge/passkey/finish\", \"/password/change\", \"/sessions/revoke\",",
            Some("    \"/invite\", \"/invite/{token}\", \"/invite/accept\";"),
        )
    } else {
        (
            "    \"/mfa/challenge/passkey/finish\", \"/password/change\", \"/sessions/revoke\";",
            None,
        )
    };
    let mut declare_lines: Vec<&str> = vec![
        first.as_str(),
        "    \"/password/reset/{token}\", \"/confirm/{token}\", \"/confirm\", \"/mfa/enroll\",",
        "    \"/mfa/enroll/confirm\", \"/mfa/challenge\", \"/mfa/disable\", \"/dashboard\",",
        "    \"/settings/security\",",
        "    \"/mfa/passkeys\", \"/mfa/passkeys/register\", \"/mfa/passkeys/register/begin\",",
        "    \"/mfa/passkeys/register/finish\", \"/mfa/passkeys/{id}/rename\",",
        "    \"/mfa/passkeys/{id}/remove\", \"/mfa/challenge/passkey/begin\",",
        last,
    ];
    declare_lines.extend(invite_line);
    let router_lines = match registration {
        Registration::Open => break_after_eq(
            "let browser =",
            &format!("browser.merge(onrush::auth::routes::<{model}>());"),
        ),
        Registration::Closed | Registration::Invite => {
            let mode = registration.variant();
            let mut lines = break_after_eq(
                "let auth =",
                &format!(
                    "onrush::auth::AuthConfig::new().registration(onrush::auth::Registration::{mode});"
                ),
            );
            let mount = if registration == Registration::Invite {
                format!(
                    "browser.merge(onrush::auth::routes_with::<{model}>(auth.clone())).merge(onrush::auth::invite_routes_with::<{model}, crate::resources::invite::Invite>(auth));"
                )
            } else {
                format!("browser.merge(onrush::auth::routes_with::<{model}>(auth));")
            };
            lines.extend(break_after_eq("let browser =", &mount));
            lines
        }
    };
    vec![
        Edit::new("declare", LIB, "rush:routes")
            .lines(&declare_lines)
            .present(&["\"/mfa/challenge\""]),
        Edit::new("router", LIB, "rush:browser")
            .lines(&router_lines)
            .present(&["auth::routes::<", "auth::routes_with::<"]),
        Edit::new("mount", LIB, "rush:browser")
            .lines(&break_after_eq(
                "let browser =",
                &format!(
                    "browser.merge(crate::controllers::{singular}_auth_controller::{controller}::routes());"
                ),
            ))
            .present(&[format!("{controller}::routes()")]),
        // The repo learns the user model (History, owner columns). No label on the email: every
        // signed-in user reads the generated User.
        Edit::new("actor-model", LIB, "rush:repo")
            .lines(&[format!(".actor_model::<{model}>()")])
            .present(&[".actor_model::<", ".claims_from::<"]),
        Edit::new("revocation", LIB, "rush:manage")
            .lines(&revocation_lines(&model))
            // Any install of the verifier, whichever way rustfmt broke the line.
            .present(&[REVOCATION_MARKER]),
        // The derived pages send an anonymous browser to the login page (ADR 0017).
        Edit::new("login-page", LIB, "rush:manage")
            .lines(&break_after_eq(
                "let app =",
                &format!("app.manage(onrush::auth::login_page::<{model}>());"),
            ))
            .present(&["auth::login_page::<", "LoginPage::at("]),
    ]
}

/// What an install of the session-revocation verifier looks like in code, whichever way
/// rustfmt broke the line. Shared by the `revocation` edit's `present` check and
/// [`session_revocation_wired`], so the two can never disagree.
const REVOCATION_MARKER: &str = "SessionRevocationVerifier::<";

/// Whether the app at `root` installs `SessionRevocationVerifier` in `src/lib.rs` or
/// `src/main.rs`. Comment lines don't count: a commented-out install revokes nothing.
pub fn session_revocation_wired(root: &Path) -> bool {
    [LIB, MAIN].iter().any(|f| {
        std::fs::read_to_string(root.join(f))
            .is_ok_and(|s| has_marker(&code_of(&s), REVOCATION_MARKER))
    })
}

/// Which auth mount `find_auth_mount` found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthMountKind {
    /// `onrush::auth::routes::<Model>()`: the default config, so an edit can replace it.
    Routes,
    /// `onrush::auth::routes_with::<Model>(config)`: the config does not carry over.
    RoutesWith,
}

/// The auth router mount that `find_auth_mount` found in `src/lib.rs`.
#[derive(Debug)]
pub struct AuthMountSite {
    pub kind: AuthMountKind,
    /// The path of the model as written (`crate::resources::user::User`).
    pub model: String,
    /// The byte range of the call (`onrush::auth::routes::<…>()`), for [`replace_span`].
    pub start: usize,
    pub end: usize,
}

/// `src` with every comment line blanked to spaces, so byte offsets still match `src`.
fn mask_comments(src: &str) -> String {
    let mut out = String::with_capacity(src.len());
    for line in src.split_inclusive('\n') {
        if line.trim_start().starts_with("//") {
            for c in line.chars() {
                // One byte per byte, so offsets in the mask are offsets in `src`.
                out.push_str(&if c == '\n' {
                    "\n".to_string()
                } else {
                    " ".repeat(c.len_utf8())
                });
            }
        } else {
            out.push_str(line);
        }
    }
    out
}

/// Find the mount of the library auth router: `onrush::auth::routes::<Model>()` (or the
/// `auth::routes::<Model>()` spelling after a `use`), else `routes_with::<Model>(…)`.
/// Comment lines do not count.
#[cfg(test)]
pub fn find_auth_mount(src: &str) -> Option<AuthMountSite> {
    find_auth_mounts(src).into_iter().next()
}

/// Every mount of the library auth router in `src`: the `routes` ones first, then the
/// `routes_with` ones, each in source order. Comment lines do not count.
pub fn find_auth_mounts(src: &str) -> Vec<AuthMountSite> {
    let masked = mask_comments(src);
    let mut found = Vec::new();
    for (needle, kind) in [
        ("auth::routes::<", AuthMountKind::Routes),
        ("auth::routes_with::<", AuthMountKind::RoutesWith),
    ] {
        let mut from = 0;
        while let Some(at) = masked[from..].find(needle) {
            let at = from + at;
            from = at + needle.len();
            // `mfa_routes_with::<`-style names end in another word: the char before `auth` must
            // not be part of an identifier (`::` before it is fine).
            let before = masked[..at].chars().next_back();
            if before.is_some_and(|c| c.is_alphanumeric() || c == '_') {
                continue;
            }
            let Some(close) = masked[from..].find('>') else {
                continue;
            };
            let model = masked[from..from + close]
                .split_whitespace()
                .collect::<String>();
            let model = model.trim_end_matches(',').to_string();
            if model.is_empty() || model.contains(['<', '(', ';']) {
                continue;
            }
            let mut end = from + close + 1;
            if kind == AuthMountKind::Routes {
                let rest = &masked[end..];
                let trimmed = rest.trim_start();
                if !trimmed.starts_with("()") {
                    continue;
                }
                end += rest.len() - trimmed.len() + 2;
            }
            let start = if masked[..at].ends_with("onrush::") {
                at - "onrush::".len()
            } else {
                at
            };
            found.push(AuthMountSite {
                kind,
                model,
                start,
                end,
            });
        }
    }
    found
}

/// Whether `src` (the `src/lib.rs` of an app) closes the sign-up route of the auth router:
/// `Registration::Closed` or `Registration::InviteOnly` outside a comment line.
pub fn closes_registration(src: &str) -> bool {
    let code = mask_comments(src);
    code.contains("Registration::Closed") || code.contains("Registration::InviteOnly")
}

/// `src` with the bytes `start..end` replaced by `with`.
pub fn replace_span(src: &str, start: usize, end: usize, with: &str) -> String {
    format!("{}{with}{}", &src[..start], &src[end..])
}

/// `gen mcp`: mounted as its own policy group (MCP clients carry no CSRF token).
pub fn mcp_edits() -> Vec<Edit> {
    vec![
        Edit::new("mount", LIB, "rush:router")
            .lines(&[
                "router = router.merge(PolicyRouter::independently_authenticated(",
                "    crate::mcp::routes(),",
                "));",
            ])
            .present(&["crate::mcp::routes()", "(mcp::routes()", " mcp::routes()"])
            // Another MCP server mounted under a different module name (the scaffold's
            // introspection mount is `/_introspect/mcp`, a path, not a module), or built
            // inline: `Mcp::new(..)` (what the docs teach), or `McpServer` of `onrush-ai`
            // (removed in 0.24, but an app still pinned to 0.23 may have it).
            .foreign("MCP server", &["merge(&&mcp::", "McpServer", "Mcp::new("]),
    ]
}

/// `gen live`: register the view on the live registry.
pub fn live_edits(view_snake: &str, view_pascal: &str) -> Vec<Edit> {
    vec![
        Edit::new("register", LIB, "rush:live")
            .lines(&[format!(
                "let live = live.register::<crate::live::{view_snake}::{view_pascal}>(\"{view_snake}\");"
            )])
            .present(&[
                format!("register::<crate::live::{view_snake}::{view_pascal}>"),
                format!("{view_pascal}>(\"{view_snake}\")"),
            ]),
    ]
}

/// `gen job`: the jobs table in `build_app`, the one `job_runner` function in `src/lib.rs`
/// that lists every job, and the runner as a service in `main` (`serve` starts it after boot
/// and drains it after the HTTP drain). The function is created once, at `rush:functions`,
/// and leaves a `rush:jobs` anchor behind; each job adds its own `register` line there. `main`
/// and every test call `job_runner`, so the list of jobs lives once.
pub fn job_edits(app_crate: &str, job_snake: &str, job_pascal: &str) -> Vec<Edit> {
    let job = format!("crate::jobs::{job_snake}::{job_pascal}");
    vec![
        Edit::new("jobs-table", LIB, "rush:schema")
            .lines(&["onrush::jobs::sync_schema(&repo).await?;"])
            .present(&["jobs::sync_schema("]),
        Edit::new("runner-fn", LIB, "rush:functions")
            .lines(&[
                "/// The job runner of the app. Every job is registered here, once: `main` serves this",
                "/// runner, and a test drains it (`onrush::jobs::testing::drain`).",
                "pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner {",
                "    let runner = onrush::jobs::JobRunner::new(app.repo().clone()).state(app.state().handle());",
                "    // rush:jobs",
                "    runner",
                "}",
                "",
            ])
            .present(&["fn job_runner("]),
        Edit::new("register", LIB, "rush:jobs")
            .lines(&[format!("let runner = runner.register::<{job}>();")])
            .present(&[
                format!("register::<{job}>"),
                format!("register::<{job_pascal}>"),
            ]),
        Edit::new("runner", MAIN, "rush:services")
            .lines(&[
                format!("let runner = {app_crate}::job_runner(&app);"),
                "let app = app.service(runner);".to_string(),
            ])
            .present(&["job_runner(&app)"])
            // A runner the app built in `main` (`let jr = JobRunner::new(…)`): a second
            // `.service(runner)` would run every job twice.
            .foreign("JobRunner", &["JobRunner"]),
        // The seed binary boots on the same schema as `build_app`: the extra tables that
        // `build_app` creates at `rush:schema` are created in `src/bin/seed.rs` too.
        Edit::new("jobs-table-seed", SEED, "rush:schema")
            .lines(&["onrush::jobs::sync_schema(&repo).await?;"])
            .present(&["jobs::sync_schema("]),
    ]
}

/// `gen job` for an app that builds its `JobRunner` in `src/main.rs` (generated before the
/// runner moved into `job_runner`): the old wiring, kept so that such an app keeps working.
/// The runner is created once in `main` at `rush:services` and leaves a `rush:jobs` anchor
/// behind for the `register` lines of later jobs.
pub fn legacy_job_edits(app_crate: &str, job_snake: &str, job_pascal: &str) -> Vec<Edit> {
    let job = format!("{app_crate}::jobs::{job_snake}::{job_pascal}");
    vec![
        Edit::new("jobs-table", LIB, "rush:schema")
            .lines(&["onrush::jobs::sync_schema(&repo).await?;"])
            .present(&["jobs::sync_schema("]),
        Edit::new("runner", MAIN, "rush:services")
            .lines(&[
                "let runner = onrush::jobs::JobRunner::new(app.repo().clone());",
                "// rush:jobs",
                "let app = app.service(runner);",
            ])
            // The runner the generator (or L5's recipe) builds: `let runner = …JobRunner::new(…)`.
            .present(&["let runner =&&JobRunner::new("])
            // A runner the app built under another name (`let jr = JobRunner::new(…)`):
            // a second `.service(runner)` would run every job twice.
            .foreign("JobRunner", &["JobRunner"]),
        Edit::new("register", MAIN, "rush:jobs")
            .lines(&[format!("let runner = runner.register::<{job}>();")])
            .present(&[
                format!("register::<{job}>"),
                format!("register::<{job_pascal}>"),
            ]),
        Edit::new("jobs-table-seed", SEED, "rush:schema")
            .lines(&["onrush::jobs::sync_schema(&repo).await?;"])
            .present(&["jobs::sync_schema("]),
    ]
}

/// `gen mailer`: one `Mailer` managed on the app (logging in dev).
pub fn mailer_edits() -> Vec<Edit> {
    vec![
        Edit::new("manage", LIB, "rush:manage")
            .lines(&[
                "// Dev: log mail instead of sending it. SmtpAdapter/SendmailAdapter deliver for",
                "// real; MailboxAdapter lets you browse sent mail in dev (see the Mailers chapter).",
                "let mailer = onrush::mailer::Mailer::new(onrush::mailer::LoggerAdapter::new())",
                "    .with_default_from((\"My App\", \"no-reply@example.com\"));",
                "let app = app.manage(mailer);",
            ])
            // The statement that manages the Mailer, not any code that builds one (the
            // pre-0.38 dev mailbox's `let _mailer = Mailer::new(mailbox.clone());` manages
            // nothing; the 0.38 scaffold's step 1 manages `mailer`, so it is present).
            .present(&[
                ".manage(mailer",
                "Mailer::new(&&.manage(",
                "manage::<&&Mailer>(",
            ])
            // A Mailer the app builds or manages under another name (`let smtp =
            // Mailer::new(…); app.manage(smtp)`): `manage` keeps the last value, so a second
            // one would silently replace the app's real transport. The pre-0.38 dev-mailbox
            // `let _mailer = …` manages none.
            .foreign("Mailer", &["Mailer::new(", "Mailer::from_arc("])
            .foreign_except(&["let _"]),
    ]
}

/// `gen tailwind`: point the layout at the built stylesheet.
pub fn tailwind_edits() -> Vec<Edit> {
    vec![
        Edit::new("assets", LIB, "rush:manage")
            .lines(&[
                "let app = app.assets(Assets::default().stylesheet_href(\"/static/app.css\"));",
            ])
            .present(&["stylesheet_href("])
            // A second `.assets(…)` would replace the app's existing one.
            .blockers(&[".assets("]),
    ]
}

/// Pull a boolean flag out of an argument list.
pub fn take_flag(args: &[String], flag: &str) -> (bool, Vec<String>) {
    let found = args.iter().any(|a| a == flag);
    (found, args.iter().filter(|a| *a != flag).cloned().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `gen tailwind` swaps the stylesheet, so the built-in one stops loading. It
    /// must not wire a call that keeps the default next to the built sheet.
    #[test]
    fn tailwind_wiring_replaces_the_default_stylesheet() {
        let edits = tailwind_edits();
        assert_eq!(edits.len(), 1);
        let dbg = format!("{:?}", edits[0]);
        assert!(
            dbg.contains("stylesheet_href(\\\"/static/app.css\\\")"),
            "{dbg}"
        );
        assert!(!dbg.contains("tailwind_play"), "{dbg}");
    }

    fn edit() -> Edit {
        Edit::new("routes", "src/lib.rs", "rush:routes")
            .lines(&["resources \"/posts\" => PostsController;"])
            .present(&["resources \"/posts\""])
    }

    const LIB: &str = "onrush::routes! {\n    get \"/\" => home;\n    // rush:routes\n}\n";

    /// A report where every edit hit a missing anchor (nothing is in place).
    fn unwired(edits: Vec<Edit>) -> Report {
        let n = edits.len();
        Report {
            edits,
            outcomes: vec![Outcome::MissingAnchor; n],
            notes: vec![None; n],
        }
    }

    #[test]
    fn a_derived_resource_never_reports_a_missing_parent_route() {
        // R3-19: `wired` is false for an edit that was never asked for, so the CLI printed
        // "the parent's own route must be declared" for every derived resource.
        let derived = unwired(derived_resource_edits("order", "Order", "orders"));
        assert!(!derived.wired("parent-route"));
        assert!(!derived.missing("parent-route"));
        // A controller resource with a parent asks for the `declare`, and says so while
        // it is not in place.
        let controller = unwired(resource_edits(
            "order",
            "OrdersController",
            "orders",
            &[],
            &["customers".to_string()],
        ));
        assert!(controller.missing("parent-route"));
    }

    /// A program in a fresh scratch dir that runs `body` as a shell script.
    #[cfg(unix)]
    fn fake_rustfmt(tag: &str, body: &str) -> std::path::PathBuf {
        use std::os::unix::fs::PermissionsExt as _;
        let dir =
            std::env::temp_dir().join(format!("rush-fake-rustfmt-{tag}-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("rustfmt");
        fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    /// A stuck `rustfmt` does not hang a generator: the run ends at the time limit and the
    /// source stays as it is.
    #[cfg(unix)]
    #[test]
    fn a_stuck_rustfmt_times_out() {
        let program = fake_rustfmt("stuck", "exec sleep 30");
        let started = std::time::Instant::now();
        let out = rustfmt_with(
            &program,
            "fn  main() {}",
            None,
            "2024",
            std::time::Duration::from_millis(300),
        );
        assert_eq!(out, None);
        assert!(started.elapsed() < std::time::Duration::from_secs(10));
        fs::remove_dir_all(program.parent().unwrap()).ok();
    }

    /// A `rustfmt` that fails (a rustup proxy without the component prints an error and exits
    /// non-zero) gives no output, so the generator keeps the source; a missing one too.
    #[cfg(unix)]
    #[test]
    fn a_failing_or_missing_rustfmt_gives_no_output() {
        let program = fake_rustfmt(
            "fails",
            "cat >/dev/null; echo 'fn main() {}'; echo \"error: 'rustfmt' is not installed\" >&2; exit 1",
        );
        let limit = std::time::Duration::from_secs(10);
        assert_eq!(
            rustfmt_with(&program, "fn  main() {}", None, "2024", limit),
            None
        );
        let missing = program.with_file_name("absent");
        assert_eq!(
            rustfmt_with(&missing, "fn  main() {}", None, "2024", limit),
            None
        );
        fs::remove_dir_all(program.parent().unwrap()).ok();
    }

    #[test]
    fn inserts_before_the_anchor_with_its_indent_and_keeps_the_anchor() {
        let (o, new) = apply_to(LIB, &edit());
        assert_eq!(o, Outcome::Applied);
        assert_eq!(
            new.unwrap(),
            "onrush::routes! {\n    get \"/\" => home;\n    resources \"/posts\" => PostsController;\n    // rush:routes\n}\n"
        );
    }

    #[test]
    fn a_second_run_adds_nothing() {
        let (_, new) = apply_to(LIB, &edit());
        let once = new.unwrap();
        let (o, twice) = apply_to(&once, &edit());
        assert_eq!(o, Outcome::Present);
        assert!(twice.is_none());
    }

    #[test]
    fn wired_by_hand_counts_as_present() {
        let src =
            "onrush::routes! {\n    resources \"/posts\" => crate::P;\n    // rush:routes\n}\n";
        assert_eq!(apply_to(src, &edit()).0, Outcome::Present);
        // …even in an app with no anchor at all.
        let bare = "onrush::routes! {\n    resources \"/posts\" => P;\n}\n";
        assert_eq!(apply_to(bare, &edit()).0, Outcome::Present);
    }

    #[test]
    fn a_missing_or_doubled_anchor_is_a_fallback_not_a_guess() {
        let bare = "onrush::routes! {\n    get \"/\" => home;\n}\n";
        assert_eq!(apply_to(bare, &edit()).0, Outcome::MissingAnchor);
        let twice = format!("{LIB}{LIB}");
        assert_eq!(apply_to(&twice, &edit()).0, Outcome::MissingAnchor);
    }

    #[test]
    fn a_blocker_leaves_the_file_alone() {
        let e = edit().blockers(&["get \"/\""]);
        assert_eq!(apply_to(LIB, &e).0, Outcome::Conflict);
    }

    #[test]
    fn edits_in_one_run_see_each_others_anchors() {
        let dir = tempdir("seq");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(
            dir.join("src/main.rs"),
            "fn main() {\n    // rush:services\n}\n",
        )
        .unwrap();
        let a = Edit::new("a", "src/main.rs", "rush:services")
            .lines(&["let r = 1;", "// rush:jobs"])
            .present(&["let r = 1;"]);
        let b = Edit::new("b", "src/main.rs", "rush:jobs").lines(&["let r = r + 1;"]);
        let dry = run(&dir, vec![a.clone(), b.clone()], false).unwrap();
        assert_eq!(dry.outcomes, vec![Outcome::Applied, Outcome::Applied]);
        assert_eq!(
            fs::read_to_string(dir.join("src/main.rs")).unwrap(),
            "fn main() {\n    // rush:services\n}\n",
            "a dry run writes nothing"
        );
        run(&dir, vec![a, b], true).unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("src/main.rs")).unwrap(),
            "fn main() {\n    let r = 1;\n    let r = r + 1;\n    // rush:jobs\n    // rush:services\n}\n"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn dry_run_json_lists_files_and_edits() {
        let dir = tempdir("json");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), LIB).unwrap();
        let report = run(&dir, vec![edit()], false).unwrap();
        let edits: Vec<_> = report
            .edits
            .iter()
            .cloned()
            .zip(report.outcomes.iter().copied())
            .map(|(e, o)| (e, o, None))
            .collect();
        let json = dry_run_json(
            "resource",
            &[
                ("src/resources/post.rs".into(), Kind::Create),
                ("src/lib.rs".into(), Kind::Modify),
            ],
            &edits,
        );
        let v: serde_json::Value = serde_json::from_str(&json).expect("valid json");
        assert_eq!(v["generator"], "resource");
        assert_eq!(v["files"][0]["path"], "src/resources/post.rs");
        assert_eq!(v["files"][0]["kind"], "create");
        assert_eq!(v["files"][1]["kind"], "modify");
        assert_eq!(v["edits"][0]["anchor"], "rush:routes");
        assert_eq!(v["edits"][0]["status"], "insert");
        assert_eq!(
            v["edits"][0]["lines"][0],
            "resources \"/posts\" => PostsController;"
        );
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn recording_collects_only_the_edits_run_with_write() {
        let dir = tempdir("rec");
        fs::create_dir_all(dir.join("src")).unwrap();
        fs::write(dir.join("src/lib.rs"), LIB).unwrap();
        let (_, log) = recording(|| {
            run(&dir, vec![edit()], false).unwrap();
            run(&dir, vec![edit()], true).unwrap();
        });
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].1, Outcome::Applied);
        let (_, none) = recording(|| ());
        assert!(none.is_empty());
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn insert_lines_keeps_crlf_line_endings_and_every_other_byte() {
        let src = "fn a() {\r\n    // rush:x\r\n}\r\n";
        let out = insert_lines(src, 1, &["    let a = 1;".into(), "    let b = 2;".into()]);
        assert_eq!(
            out,
            "fn a() {\r\n    let a = 1;\r\n    let b = 2;\r\n    // rush:x\r\n}\r\n"
        );
        assert!(
            !out.replace("\r\n", "").contains('\n'),
            "no bare LF: {out:?}"
        );
        // …and an LF file stays LF, with or without a trailing newline.
        assert_eq!(insert_lines("a\nb\n", 1, &["x".into()]), "a\nx\nb\n");
        assert_eq!(insert_lines("a\nb", 2, &["x".into()]), "a\nb\nx");
        assert_eq!(insert_lines("", 0, &["x".into()]), "x\n");
    }

    #[test]
    fn a_crlf_file_is_edited_with_crlf() {
        let src = "onrush::routes! {\r\n    get \"/\" => home;\r\n    // rush:routes\r\n}\r\n";
        let (o, new) = apply_to(src, &edit());
        assert_eq!(o, Outcome::Applied);
        assert_eq!(
            new.unwrap(),
            "onrush::routes! {\r\n    get \"/\" => home;\r\n    resources \"/posts\" => PostsController;\r\n    // rush:routes\r\n}\r\n"
        );
    }

    #[test]
    fn module_declarations_go_in_alphabetical_order() {
        let src = "//! root\npub mod controllers;\npub mod resources;\n\nfn f() {}\n";
        let out = insert_mod_sorted(src, "pub mod jobs;", Some("resources")).unwrap();
        assert_eq!(
            out,
            "//! root\npub mod controllers;\npub mod jobs;\npub mod resources;\n\nfn f() {}\n"
        );
        let out = insert_mod_sorted(&out, "pub mod mcp;", Some("resources")).unwrap();
        assert!(out.contains("pub mod jobs;\npub mod mcp;\npub mod resources;\n"));
        let out = insert_mod_sorted(&out, "pub mod zebra;", Some("resources")).unwrap();
        assert!(out.contains("pub mod resources;\npub mod zebra;\n\nfn f"));
        // No run holding `resources`: no guess.
        assert!(insert_mod_sorted("pub mod a;\n", "pub mod b;", Some("resources")).is_none());
        // A mod root: the last run, or the end of a file with none.
        assert_eq!(
            insert_mod_sorted("// header\npub mod b;\npub mod d;\n", "pub mod c;", None).unwrap(),
            "// header\npub mod b;\npub mod c;\npub mod d;\n"
        );
        assert_eq!(
            insert_mod_sorted("// header\n", "pub mod a;", None).unwrap(),
            "// header\npub mod a;\n"
        );
    }

    #[test]
    fn session_revocation_wired_reads_code_not_comments() {
        let dir = std::env::temp_dir().join(format!("rush-revwired-{}", std::process::id()));
        fs::create_dir_all(dir.join("src")).unwrap();
        let lib = dir.join("src/lib.rs");
        assert!(!session_revocation_wired(&dir), "no source at all");
        fs::write(
            &lib,
            "fn f() {\n    // let app = app.manage(onrush::auth::SessionRevocationVerifier::<User>::shared());\n}\n",
        )
        .unwrap();
        assert!(!session_revocation_wired(&dir), "a commented-out line");
        fs::write(
            &lib,
            "fn f() {\n    let app = app.manage(onrush::auth::SessionRevocationVerifier::<\n        User,\n    >::shared());\n}\n",
        )
        .unwrap();
        assert!(session_revocation_wired(&dir), "a rustfmt-broken install");
        fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn module_insertion_keeps_attributes_and_docs_with_their_module() {
        let src = "pub mod controllers;\n#[cfg(feature = \"reports\")]\npub mod reports;\n/// Docs.\n#[allow(dead_code)]\npub mod resources;\n";
        let out = insert_mod_sorted(src, "pub mod jobs;", Some("resources")).unwrap();
        assert_eq!(
            out,
            "pub mod controllers;\npub mod jobs;\n#[cfg(feature = \"reports\")]\npub mod reports;\n/// Docs.\n#[allow(dead_code)]\npub mod resources;\n"
        );
        let out = insert_mod_sorted(&out, "pub mod reqs;", Some("resources")).unwrap();
        assert!(out.contains(
            "pub mod reports;\npub mod reqs;\n/// Docs.\n#[allow(dead_code)]\npub mod resources;"
        ));
        let out = insert_mod_sorted(&out, "pub mod zed;", None).unwrap();
        assert!(out.ends_with("pub mod resources;\npub mod zed;\n"));
    }

    #[test]
    fn a_marker_names_the_statement_not_code_that_mentions_the_type() {
        let mailer = mailer_edits().remove(0);
        // The scaffold's dev-mailbox block, uncommented: builds a Mailer, manages none.
        let mailbox = "pub fn f() {\n    let _mailer = onrush::mailer::Mailer::new(mailbox.clone());\n    // rush:manage\n}\n";
        assert_eq!(apply_to(mailbox, &mailer).0, Outcome::Applied);
        // Managed by hand, in any of the usual shapes: present.
        for wired in [
            "let mailer = Mailer::new(A);\n    let app = app.manage(mailer);\n",
            "let app = app.manage(onrush::mailer::Mailer::new(A));\n",
            "let app = Onrush::new(c, r)\n        .manage::<Mailer>(m);\n",
        ] {
            let src = format!("fn f() {{\n    {wired}    // rush:manage\n}}\n");
            assert_eq!(apply_to(&src, &mailer).0, Outcome::Present, "{wired}");
        }
        // A bare `use …SharedStorage;` is not managed storage.
        let storage = storage_edit();
        let used = "use onrush::storage::SharedStorage;\nfn f() {\n    // rush:manage\n}\n";
        assert_eq!(apply_to(used, &storage).0, Outcome::Applied);
        for wired in [
            "let app = app.manage::<SharedStorage>(Arc::new(s));",
            "let app = app.manage::<onrush::storage::SharedStorage>(Arc::new(s));",
        ] {
            let src = format!("fn f() {{\n    {wired}\n    // rush:manage\n}}\n");
            assert_eq!(apply_to(&src, &storage).0, Outcome::Present, "{wired}");
        }
    }

    /// A body with `wired` in front of the `rush:manage` anchor.
    fn manage_body(wired: &str) -> String {
        format!("fn build_app() {{\n    {wired}\n    // rush:manage\n}}\n")
    }

    #[test]
    fn a_mailer_wired_by_hand_under_other_names_is_a_conflict_not_a_second_mailer() {
        let mailer = mailer_edits().remove(0);
        for wired in [
            "let smtp = Mailer::new(SendmailAdapter::new());\n    let app = app.manage(smtp);",
            "let transport = onrush::mailer::Mailer::new(SmtpAdapter::from_env());\n    let app = app.manage(transport);",
            // `from_arc` is the only way to pass a transport chosen at runtime.
            "let adapter: std::sync::Arc<dyn onrush::mailer::MailerAdapter> = std::sync::Arc::new(onrush::mailer::SendmailAdapter::new());\n    let app = app.manage(onrush::mailer::Mailer::from_arc(adapter));",
            "let transport = Mailer::from_arc(a);\n    let app = app.manage(transport);",
            "let app = app.manage(std::sync::Arc::new(Mailer::from_arc(adapter())));",
        ] {
            let src = manage_body(wired);
            assert_eq!(
                apply_to(&src, &mailer),
                (Outcome::Conflict, None),
                "{wired}"
            );
            let note = foreign_note(&src, &mailer).unwrap();
            assert!(
                note.starts_with("an existing Mailer was found at src/lib.rs:")
                    && note.ends_with("not adding another"),
                "{note}"
            );
        }
        // …also in an app with no anchor (the recipe prints either way).
        let bare = "fn f() {\n    let smtp = Mailer::new(A);\n    app.manage(smtp);\n}\n";
        assert_eq!(apply_to(bare, &mailer).0, Outcome::Conflict);
    }

    #[test]
    fn storage_kept_under_another_name_is_a_conflict_not_a_second_backend() {
        let storage = storage_edit();
        for wired in [
            "let storage: SharedStorage = Arc::new(LocalStorage::new(\"/srv/uploads\"));\n    let app = app.manage(storage);",
            "let uploads = onrush::storage::LocalStorage::from_env();\n    let app = app.manage(Arc::new(uploads));",
            "let s = CloudStorage::s3(b);\n    let app = app.manage(s);",
        ] {
            let src = manage_body(wired);
            assert_eq!(apply_to(&src, &storage).0, Outcome::Conflict, "{wired}");
            assert!(
                foreign_note(&src, &storage)
                    .unwrap()
                    .starts_with("an existing storage backend was found at src/lib.rs:2;")
            );
        }
    }

    #[test]
    fn a_job_runner_built_under_another_name_is_a_conflict_not_a_second_runner() {
        let runner = legacy_job_edits("demo", "sync_account", "SyncAccount").remove(1);
        let main = |wired: &str| format!("fn main() {{\n    {wired}\n    // rush:services\n}}\n");
        let hand =
            main("let jr = onrush::jobs::JobRunner::new(repo);\n    let app = app.service(jr);");
        assert_eq!(apply_to(&hand, &runner).0, Outcome::Conflict);
        assert!(foreign_note(&hand, &runner).unwrap().contains("JobRunner"));
        // The generator's own shape (a second job, a second run) is present, not a conflict.
        let own = main(
            "let runner = onrush::jobs::JobRunner::new(app.repo().clone());\n    let app = app.service(runner);",
        );
        assert_eq!(apply_to(&own, &runner).0, Outcome::Present);
        // A `use` line is not a runner.
        let used =
            main("// nothing yet").replace("fn main", "use onrush::jobs::JobRunner;\nfn main");
        assert_eq!(apply_to(&used, &runner).0, Outcome::Applied);
    }

    #[test]
    fn the_job_list_lives_in_one_function_in_lib_that_main_and_tests_call() {
        // R3-13: the runner is built once, in `job_runner` (src/lib.rs). Each job adds one
        // `register` line there; `main` calls the function.
        let lib = "pub async fn build_app() {}\n\n// rush:functions\n";
        let first = job_edits("demo", "sync_account", "SyncAccount");
        let mut lib = lib.to_string();
        for edit in first
            .iter()
            .filter(|e| e.file == "src/lib.rs" && e.key != "jobs-table")
        {
            let (outcome, out) = apply_to(&lib, edit);
            assert_eq!(outcome, Outcome::Applied, "{}", edit.key);
            lib = out.unwrap();
        }
        assert!(
            lib.contains("pub fn job_runner(app: &Onrush) -> onrush::jobs::JobRunner {"),
            "{lib}"
        );
        assert!(lib.contains("    let runner = runner.register::<crate::jobs::sync_account::SyncAccount>();\n    // rush:jobs\n    runner\n}"), "{lib}");
        // A second job adds one line to the same function, and creates no second one.
        for edit in job_edits("demo", "send_digest", "SendDigest")
            .iter()
            .filter(|e| e.file == "src/lib.rs" && e.key != "jobs-table")
        {
            let (outcome, out) = apply_to(&lib, edit);
            if edit.key == "runner-fn" {
                assert_eq!(outcome, Outcome::Present);
            } else {
                assert_eq!(outcome, Outcome::Applied, "{}", edit.key);
                lib = out.unwrap();
            }
        }
        assert_eq!(lib.matches("pub fn job_runner(").count(), 1, "{lib}");
        assert!(lib.contains("register::<crate::jobs::send_digest::SendDigest>"));
        // `main` calls the function: it names no job, and a second job adds nothing there.
        let main = "fn main() {\n    // rush:services\n}\n";
        let runner = &job_edits("demo", "sync_account", "SyncAccount")[3];
        let (outcome, out) = apply_to(main, runner);
        assert_eq!(outcome, Outcome::Applied);
        let main = out.unwrap();
        assert!(
            main.contains(
                "let runner = demo::job_runner(&app);\n    let app = app.service(runner);"
            )
        );
        assert!(!main.contains("register"));
        let again = &job_edits("demo", "send_digest", "SendDigest")[3];
        assert_eq!(apply_to(&main, again).0, Outcome::Present);
    }

    #[test]
    fn an_mcp_server_mounted_under_another_module_is_a_conflict() {
        let mcp = mcp_edits().remove(0);
        let router = |wired: &str| {
            format!("fn f() {{\n    let mut router = r;\n    {wired}\n    // rush:router\n}}\n")
        };
        for wired in [
            "router = router.merge(PolicyRouter::independently_authenticated(\n        crate::tools_mcp::routes(),\n    ));",
            // `onrush-ai` (removed in 0.24) in an app still pinned to 0.23.
            "let server = onrush::ai::McpServer::new();",
            // The spelling the docs teach: a second
            // `/mcp` mount next to it would panic at boot with an overlapping route.
            "let mcp = Mcp::new(\"app\").resource::<Post>().routes(\"/mcp\");",
            "let mcp = onrush::mcp::Mcp::new(\"app\")\n        .resource::<Post>()\n        .routes(\"/mcp\");",
        ] {
            let src = router(wired);
            assert_eq!(apply_to(&src, &mcp).0, Outcome::Conflict, "{wired}");
        }
        let own = router(
            "router = router.merge(PolicyRouter::independently_authenticated(crate::mcp::routes()));",
        );
        assert_eq!(apply_to(&own, &mcp).0, Outcome::Present);
    }

    #[test]
    fn a_json_mount_in_the_removed_spelling_is_present_not_a_second_mount() {
        let json = json_resource_edits("post", "Post", "posts").remove(0);
        let router = |wired: &str| {
            format!("fn f() {{\n    let mut router = r;\n    {wired}\n    // rush:router\n}}\n")
        };
        // `json_resources` was removed in 0.24; an app still pinned to 0.23 may have it.
        for wired in [
            "let api = Router::new().json_resources::<crate::resources::post::Post>(\"/api/posts\");",
            "let api = Router::new().json_resources::<Post>(\"/api/posts\");",
            "let api = JsonApi::new().resource::<crate::resources::post::Post>(\"/api/posts\");",
        ] {
            assert_eq!(
                apply_to(&router(wired), &json).0,
                Outcome::Present,
                "{wired}"
            );
        }
        assert_eq!(apply_to(&router("// nothing"), &json).0, Outcome::Applied);
    }

    /// R10-s1 5.9: the scaffold's dev-mailbox step 1, uncommented, manages ONE mailer with
    /// a sender (the auth mails carry no `from`: without `default_from` every one fails
    /// with "email has no sender" and the mailbox stays empty), and `rush gen mailer`
    /// then sees it as its own wiring, not a second mailer. Commented, it is no wiring.
    #[test]
    fn the_scaffold_dev_mailbox_step_manages_one_mailer_with_a_sender() {
        let template = include_str!("../templates/app_lib.rs.in");
        let step: Vec<&str> = template
            .lines()
            .skip_while(|l| !l.contains("Dev mailbox, step 1 of 2"))
            .take_while(|l| !l.contains("rush:manage"))
            .filter(|l| {
                let t = l.trim_start();
                t.starts_with("// let ") || t.starts_with("//     .")
            })
            .collect();
        assert!(!step.is_empty(), "the step-1 lines are gone");
        let code: String = step
            .iter()
            .map(|l| l.replacen("// ", "", 1))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(code.contains(".with_default_from("), "{code}");
        assert_eq!(code.matches("Mailer::new(").count(), 1, "{code}");
        let mailer = mailer_edits().remove(0);
        assert_eq!(
            apply_to(&manage_body(&code), &mailer).0,
            Outcome::Present,
            "{code}"
        );
        let commented = step.join("\n");
        assert_eq!(
            apply_to(&manage_body(&commented), &mailer).0,
            Outcome::Applied
        );
        // Step 2 mounts the pages outside the browser pipeline.
        assert!(template.contains(
            "// router = router.merge(PolicyRouter::independently_authenticated(mailbox.routes(\"/dev/mailbox\")));"
        ));
    }

    #[test]
    fn a_commented_out_wiring_line_is_not_wiring() {
        let mailer = mailer_edits().remove(0);
        // Neither the generator's own commented-out line nor a foreign one counts: the
        // generator still inserts (this fails if comment lines are read as code).
        for commented in [
            "// let app = app.manage(mailer);",
            "// let smtp = Mailer::new(SendmailAdapter::new());",
        ] {
            let src = manage_body(commented);
            assert_eq!(apply_to(&src, &mailer).0, Outcome::Applied, "{commented}");
        }
        let storage = storage_edit();
        let src = manage_body(
            "// let app = app.manage::<SharedStorage>(s);\n    // let s: SharedStorage = x;",
        );
        assert_eq!(apply_to(&src, &storage).0, Outcome::Applied);
    }

    #[test]
    fn a_conflict_carries_its_note_through_run_and_the_dry_run_report() {
        let dir = tempdir("foreign");
        fs::create_dir_all(dir.join("src")).unwrap();
        let src = manage_body("let smtp = Mailer::new(A);\n    let app = app.manage(smtp);");
        fs::write(dir.join("src/lib.rs"), &src).unwrap();
        let (report, log) = recording(|| run(&dir, mailer_edits(), true).unwrap());
        assert_eq!(report.outcomes, vec![Outcome::Conflict]);
        assert!(!report.wired("manage"));
        assert_eq!(
            report.conflict_note("manage"),
            Some("an existing Mailer was found at src/lib.rs:2; not adding another")
        );
        assert_eq!(fs::read_to_string(dir.join("src/lib.rs")).unwrap(), src);
        let json = dry_run_json("mailer", &[], &log);
        assert!(json.contains("\"status\": \"conflict\""), "{json}");
        assert!(
            json.contains("\"note\": \"an existing Mailer was found at src/lib.rs:2;"),
            "{json}"
        );
        fs::remove_dir_all(&dir).ok();
    }

    fn tempdir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rush-wiring-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    // --- nested routes: the line goes into the parent's `resources` block ---------------

    fn nest_edit(param: Option<&str>) -> Edit {
        nested_resource_edits("comment", "CommentsController", "comments", "posts", param).remove(0)
    }

    const ONE_LINE: &str = "onrush::routes! {\n    get \"/\" => home;\n    resources \"/posts\" => crate::controllers::post_controller::PostsController;\n    // rush:routes\n}\n";

    #[test]
    fn a_nested_line_turns_the_parents_statement_into_a_block() {
        let (outcome, out) = apply_to(ONE_LINE, &nest_edit(None));
        assert_eq!(outcome, Outcome::Applied);
        assert_eq!(
            out.unwrap(),
            "onrush::routes! {\n    get \"/\" => home;\n    resources \"/posts\" => crate::controllers::post_controller::PostsController {\n        resources \"/comments\" => crate::controllers::comment_controller::CommentsController;\n    }\n    // rush:routes\n}\n"
        );
    }

    #[test]
    fn a_second_nested_line_goes_before_the_blocks_closing_brace() {
        let (_, first) = apply_to(ONE_LINE, &nest_edit(None));
        let first = first.unwrap();
        let second =
            nested_resource_edits("tag", "TagsController", "tags", "posts", None).remove(0);
        let (outcome, out) = apply_to(&first, &second);
        assert_eq!(outcome, Outcome::Applied);
        let out = out.unwrap();
        assert!(
            out.contains("CommentsController;\n        resources \"/tags\" => crate::controllers::tag_controller::TagsController;\n    }\n"),
            "{out}"
        );
        // Re-running either is a no-op.
        assert_eq!(apply_to(&out, &second).0, Outcome::Present);
        assert_eq!(apply_to(&out, &nest_edit(None)).0, Outcome::Present);
    }

    #[test]
    fn an_irregular_parent_gets_its_placeholder_named() {
        let src = "onrush::routes! {\n    resources \"/people\" => PeopleController;\n}\n";
        let edit = nested_resource_edits(
            "note",
            "NotesController",
            "notes",
            "people",
            Some("person_id"),
        )
        .remove(0);
        let (outcome, out) = apply_to(src, &edit);
        assert_eq!(outcome, Outcome::Applied);
        let out = out.unwrap();
        assert!(
            out.contains("resources \"/people\" => PeopleController as person_id {\n"),
            "{out}"
        );
    }

    #[test]
    fn a_parent_that_is_not_a_resources_statement_is_left_for_a_recipe() {
        // Declared only (a merged router owns it) or not routed at all: nothing to nest into.
        for src in [
            "onrush::routes! {\n    declare \"/posts/{id}\";\n    // rush:routes\n}\n",
            "onrush::routes! {\n    get \"/\" => home;\n    // rush:routes\n}\n",
        ] {
            assert_eq!(apply_to(src, &nest_edit(None)).0, Outcome::MissingAnchor);
        }
    }

    #[test]
    fn a_nested_edit_keeps_crlf_endings() {
        let src = ONE_LINE.replace('\n', "\r\n");
        let (_, out) = apply_to(&src, &nest_edit(None));
        let out = out.unwrap();
        assert!(!out.replace("\r\n", "").contains('\n'), "{out:?}");
    }
    // --- derived mounts: `with <pages>` ---------------------------------------------------
    #[test]
    fn find_derived_mount_reads_the_pattern_the_resource_is_mounted_at() {
        let p = "crate::resources::post::Post";
        let src = format!(
            "onrush::routes! {{\n    // resources \"/old\" => derived {p};\n    resources \"/posts_archive\" => derived crate::resources::posts_archive::PostsArchive;\n    resources \"/articles\" =>\n        derived\n        {p} with X {{ actions publish; }} // the blog\n}}\n"
        );
        assert_eq!(
            find_derived_mount(&src, "Post").as_deref(),
            Some("/articles")
        );
        assert_eq!(
            find_derived_mount(&src, "PostsArchive").as_deref(),
            Some("/posts_archive")
        );
        // A controller, a JSON mount, a commented-out line and a path that merely starts
        // with the word are not derived mounts.
        for src in [
            "resources \"/posts\" => crate::controllers::post_controller::PostsController;",
            "JsonApi::new().resource::<crate::resources::post::Post>(\"/api/posts\")",
            "// resources \"/posts\" => derived crate::resources::post::Post;",
            "resources \"/posts\" => derived_mod::Post;",
            "resources \"/posts\" => derived crate::resources::post::BlogPost;",
        ] {
            assert_eq!(find_derived_mount(src, "Post"), None, "{src}");
        }
        assert_eq!(mount_table("/admin/blog-posts"), "admin_blog_posts");
    }

    const PAGES: &str = "crate::controllers::post_pages::PostPages";

    #[test]
    fn mount_pages_adds_with_after_the_resource_path() {
        let src = "onrush::routes! {\n    resources \"/posts\" => derived crate::resources::post::Post;\n    // rush:routes\n}\n";
        let PagesMount::Rewritten(out) = mount_pages(src, "posts", PAGES) else {
            panic!("not rewritten");
        };
        assert!(
            out.contains(&format!(
                "    resources \"/posts\" => derived crate::resources::post::Post with {PAGES};\n"
            )),
            "{out}"
        );
        assert!(out.ends_with("}\n"));
        // A block (nested children, actions) keeps what follows the path.
        for (tail, kept) in [(" {", " {"), (" as post_id {", " as post_id {")] {
            let src = format!(
                "    resources \"/posts\" => derived crate::resources::post::Post{tail}\n        resources \"/c\" => C;\n    }}\n"
            );
            let PagesMount::Rewritten(out) = mount_pages(&src, "posts", PAGES) else {
                panic!("not rewritten");
            };
            assert!(out.contains(&format!("Post with {PAGES}{kept}\n")), "{out}");
        }
    }

    #[test]
    fn mount_pages_leaves_alone_what_it_cannot_rewrite() {
        let has = "    resources \"/posts\" => derived Post with Mine;\n";
        assert_eq!(
            mount_pages(has, "posts", PAGES),
            PagesMount::AlreadyHasPages
        );
        let controller =
            "    resources \"/posts\" => crate::controllers::post_controller::PostsController;\n";
        assert_eq!(
            mount_pages(controller, "posts", PAGES),
            PagesMount::NoDerivedStatement
        );
        let other = "    resources \"/posts\" => derived Post;\n";
        assert_eq!(
            mount_pages(other, "notes", PAGES),
            PagesMount::NoDerivedStatement
        );
        let commented = "    // resources \"/posts\" => derived Post;\n";
        assert_eq!(
            mount_pages(commented, "posts", PAGES),
            PagesMount::NoDerivedStatement
        );
        // `derivedPost` is a path that merely starts with the word.
        let path = "    resources \"/posts\" => derived_mod::Post;\n";
        assert_eq!(
            mount_pages(path, "posts", PAGES),
            PagesMount::NoDerivedStatement
        );
    }
    #[test]
    fn the_auth_mount_is_found_in_code_and_not_in_comments() {
        let src = "// let a = onrush::auth::routes::<Old>();\nlet b = browser.merge(onrush::auth::routes::<crate::resources::user::User>());\n";
        let site = find_auth_mount(src).unwrap();
        assert_eq!(site.kind, AuthMountKind::Routes);
        assert_eq!(site.model, "crate::resources::user::User");
        assert_eq!(
            &src[site.start..site.end],
            "onrush::auth::routes::<crate::resources::user::User>()"
        );
        assert_eq!(
            replace_span(src, site.start, site.end, "X::routes()"),
            "// let a = onrush::auth::routes::<Old>();\nlet b = browser.merge(X::routes());\n"
        );
        // A broken-up turbofish, and a comment with a multi-byte char before it (offsets are bytes).
        let src = "// em dash — here\nb.merge(onrush::auth::routes::<\n    crate::resources::user::User,\n>());\n";
        let site = find_auth_mount(src).unwrap();
        assert_eq!(site.model, "crate::resources::user::User");
        assert!(replace_span(src, site.start, site.end, "X").contains("b.merge(X);"));
        // `routes_with` is its own kind. Other `routes` names are not auth mounts.
        let src = "b.merge(onrush::auth::routes_with::<User>(cfg));";
        assert_eq!(
            find_auth_mount(src).unwrap().kind,
            AuthMountKind::RoutesWith
        );
        assert!(find_auth_mount("b.merge(my_auth::routes::<User>());").is_none());
        // Two mounts are both found, `routes` first.
        let src =
            "a.merge(onrush::auth::routes_with::<A>(c));\nb.merge(onrush::auth::routes::<B>());\n";
        let all = find_auth_mounts(src);
        assert_eq!(all.len(), 2);
        assert_eq!(
            (all[0].kind, all[0].model.as_str()),
            (AuthMountKind::Routes, "B")
        );
        assert!(find_auth_mount("b.merge(routes());").is_none());
    }
}
