//! The save tool: plan the changes, render them as a patch, then apply or store it.

use super::{Env, Reply, Schema};
use crate::{
    content_hash,
    paths::{locate, resolve, Hidden},
    ui::{self, Choice},
};
use anyhow::{ensure, Context, Result};
use chrono::Utc;
use diffy::{DiffOptions, PatchFormatter};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt, fs,
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::{Component, Path, PathBuf},
    sync::atomic::{AtomicUsize, Ordering},
};

pub(super) fn schema() -> Schema {
    let text = |description: &str| json!({"type": "string", "description": description});
    let object = |props: Value, req: &[&str]| {
        json!({"type": "object", "properties": props, "required": req,
            "additionalProperties": false})
    };
    let kind = |name: &str| json!({"type": "string", "enum": [name]});
    let edit = object(
        json!({
            "old": text("Exact text to replace; nonempty unless old equals new, which is a no-op"),
            "new": text("Complete replacement for old; may be empty to delete the matched text"),
            "occurrence": {
                "type": "integer",
                "minimum": 1,
                "description": "Optional 1-based match to replace when old is repeated; omit to require exactly one match"
            }
        }),
        &["old", "new"],
    );
    let change = json!({"anyOf": [
        object(
            json!({
                "type": kind("create"),
                "path": text("Project-relative path for a new file; it must not already exist"),
                "content": text("Complete UTF-8 text content of the new file")
            }),
            &["type", "path", "content"]
        ),
        object(
            json!({
                "type": kind("remove"),
                "path": text("Project-relative path of an existing file to delete")
            }),
            &["type", "path"]
        ),
        object(
            json!({
                "type": kind("modify"),
                "path": text("Project-relative path of an existing UTF-8 text file to change"),
                "rename": text("Optional new project-relative path; it must not already exist and may be combined with edits"),
                "edits": {
                    "type": "array",
                    "items": edit,
                    "description": "Ordered exact replacements; omit for a rename-only or no-op modification"
                }
            }),
            &["type", "path"]
        ),
    ]});
    (
        "Propose all requested file changes as one patch for review. Include every change \
         in this call, with one create, remove, or modify entry per affected file. For \
         modify, edits are applied in order to the current file text. Without occurrence, \
         old must match exactly once; occurrence selects a 1-based match. An edit where \
         old equals new is a no-op. Empty edits, unchanged modifications, and an empty \
         changes list are allowed. Applying, saving, or printing the patch ends the \
         session, so explain assumptions and anything the user needs to know before \
         calling. Rejection does not end the session and allows a corrected proposal.",
        json!({
            "subject": text("Short summary of the complete patch"),
            "changes": {
                "type": "array",
                "items": change,
                "description": "All file changes, with at most one entry per affected file; may be empty"
            }
        }),
        &["subject", "changes"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Save {
    subject: String,
    changes: Vec<Request>,
}

/// A change as the model asks for it.
#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "lowercase", deny_unknown_fields)]
enum Request {
    Create {
        path: String,
        content: String,
    },
    Remove {
        path: String,
    },
    Modify {
        path: String,
        rename: Option<String>,
        #[serde(default)]
        edits: Vec<Edit>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Edit {
    old: String,
    new: String,
    occurrence: Option<u64>,
}

/// A checked change to one file.
#[derive(Debug, PartialEq)]
enum Change {
    Create(String),
    Remove {
        orig: String,
        executable: bool,
    },
    Modify {
        orig: String,
        new: String,
        rename: Option<String>,
    },
}

/// Changes by the path each file has before them.
type Changes = BTreeMap<String, Change>;

/// The normalized, project-relative name of a file that may be patched.
fn patch_key(root: &Path, hidden: &Hidden, path: &str) -> Result<String> {
    // Said whether or not the file exists, so it gives nothing away.
    let full = locate(root, hidden, path)?
        .with_context(|| format!("{path}: changes are not allowed here"))?;
    let relative = full.strip_prefix(root)?;
    // Hooks and config in .git can run commands.
    ensure!(
        !relative
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git")),
        "writing inside .git is not allowed"
    );
    let key = relative.to_str().context("non-UTF-8 path")?;
    ensure!(
        !key.chars().any(|c| c.is_control() || c == '"' || c == '\\'),
        "unsupported path"
    );
    Ok(key.to_string())
}

fn executable(path: &Path) -> bool {
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o100 != 0)
}

fn read_original(root: &Path, key: &str, limits: &crate::config::Limits) -> Result<String> {
    let path = root.join(key);
    let meta = fs::metadata(&path).with_context(|| format!("cannot read {key}"))?;
    ensure!(
        meta.is_file() && meta.len() < limits.read_file_bytes as u64,
        "{key}: not a regular file under {} bytes",
        limits.read_file_bytes
    );
    let text = fs::read_to_string(path).with_context(|| format!("cannot read {key}"))?;
    ensure!(!text.contains('\0'), "{key}: binary content");
    Ok(text)
}

/// Reject every symlink component, including one hidden by a trailing slash.
fn ensure_not_link(root: &Path, path: &str) -> Result<()> {
    let mut full = root.to_path_buf();
    for component in Path::new(path).components() {
        if let Component::Normal(part) = component {
            full.push(part);
            ensure!(
                !full.is_symlink(),
                "{path}: cannot remove or rename through a symlink"
            );
        }
    }
    Ok(())
}

#[derive(Debug)]
struct EditFailure {
    path: String,
    old: String,
    new: String,
    reason: String,
}

#[derive(Debug)]
struct EditFailures {
    total: usize,
    failures: Vec<EditFailure>,
}

/// A single-line, bounded representation suitable for an error summary.
fn preview(text: &str) -> String {
    const MAX_CHARS: usize = 48;
    let mut chars = text.chars();
    let mut shown: String = chars.by_ref().take(MAX_CHARS).collect();
    if chars.next().is_some() {
        shown.push_str("..");
    }
    format!("{shown:?}")
}

impl fmt::Display for EditFailures {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} out of {} save changes have errors:",
            self.failures.len(),
            self.total
        )?;
        for (n, failure) in self.failures.iter().enumerate() {
            write!(
                f,
                "\n  {}. edit {:?} from {} to {}\n     {}",
                n + 1,
                failure.path,
                failure.old,
                failure.new,
                failure.reason
            )?;
        }
        write!(
            f,
            "\nSuggestion: Correct the listed edits and resubmit the complete save; no files were changed."
        )
    }
}

impl std::error::Error for EditFailures {}

fn match_lines(text: &str, matches: &[usize]) -> String {
    let mut lines: Vec<String> = matches
        .iter()
        .take(8)
        .map(|pos| (text[..*pos].bytes().filter(|byte| *byte == b'\n').count() + 1).to_string())
        .collect();
    if matches.len() > 8 {
        lines.push("...".into());
    }
    lines.join(", ")
}

/// Apply what can be applied, collecting every rejection for one useful retry.
fn apply_edits(path: &str, mut text: String, edits: &[Edit]) -> (String, Vec<EditFailure>) {
    let mut failures = Vec::new();
    for (index, edit) in edits.iter().enumerate() {
        let number = index + 1;
        let failure = |reason: String| EditFailure {
            path: path.into(),
            old: preview(&edit.old),
            new: preview(&edit.new),
            reason,
        };
        if edit.occurrence == Some(0) {
            failures.push(failure(format!(
                "Edit {number}: `occurrence` must be at least 1. Use a 1-based match number or omit it."
            )));
            continue;
        }
        // A no-op needs no anchor and cannot make the file binary.
        if edit.old == edit.new {
            continue;
        }
        if edit.old.is_empty() {
            failures.push(failure(format!(
                "Edit {number}: `old` is empty. Replace a nonempty exact anchor, putting any insertion around that anchor in `new`."
            )));
            continue;
        }
        if edit.new.contains('\0') {
            failures.push(failure(format!(
                "Edit {number}: `new` contains a NUL byte. Remove it; modified files must remain NUL-free UTF-8 text."
            )));
            continue;
        }
        // char_indices includes overlapping matches and keeps every position on a UTF-8 boundary.
        let matches: Vec<usize> = text
            .char_indices()
            .filter(|(i, _)| text[*i..].starts_with(edit.old.as_str()))
            .map(|(i, _)| i)
            .collect();
        let pos = if matches.is_empty() {
            failures.push(failure(format!(
                "Edit {number}: `old` matched 0 times after earlier successful edits. Re-read the file and copy `old` exactly, including whitespace."
            )));
            continue;
        } else if let Some(occurrence) = edit.occurrence {
            let selected = usize::try_from(occurrence - 1).unwrap_or(usize::MAX);
            let Some(&pos) = matches.get(selected) else {
                let noun = if matches.len() == 1 { "time" } else { "times" };
                failures.push(failure(format!(
                    "Edit {number}: `occurrence` is {occurrence}, but `old` matched only {} {noun} at lines {}. Choose a value from 1 to {}.",
                    matches.len(),
                    match_lines(&text, &matches),
                    matches.len()
                )));
                continue;
            };
            pos
        } else if matches.len() != 1 {
            failures.push(failure(format!(
                "Edit {number}: `old` matched {} times at lines {}; without `occurrence`, it must match exactly once. Add surrounding context to `old`, or set `occurrence` to the 1-based match to replace.",
                matches.len(),
                match_lines(&text, &matches)
            )));
            continue;
        } else {
            matches[0]
        };
        text.replace_range(pos..pos + edit.old.len(), &edit.new);
    }
    (text, failures)
}

/// Work out what would change, without writing anything.
fn plan(
    root: &Path,
    hidden: &Hidden,
    limits: &crate::config::Limits,
    requests: &[Request],
) -> Result<Changes> {
    let mut changes = Changes::new();
    let total_edits: usize = requests
        .iter()
        .map(|request| match request {
            Request::Modify { edits, .. } => edits.len(),
            _ => 0,
        })
        .sum();
    let mut edit_failures = Vec::new();
    // Every path that is changed or renamed to, so no two changes can collide.
    let mut taken = BTreeSet::new();
    for request in requests {
        let (key, change) = match request {
            Request::Create { path, content } => {
                let key = patch_key(root, hidden, path)?;
                ensure!(!root.join(&key).exists(), "{path}: already exists");
                ensure!(!content.contains('\0'), "{path}: binary content");
                (key, Change::Create(content.clone()))
            }
            Request::Remove { path } => {
                let key = patch_key(root, hidden, path)?;
                ensure_not_link(root, path)?;
                let orig = read_original(root, &key, limits)?;
                let executable = executable(&root.join(&key));
                (key, Change::Remove { orig, executable })
            }
            Request::Modify {
                path,
                rename,
                edits,
            } => {
                let key = patch_key(root, hidden, path)?;
                let orig = read_original(root, &key, limits)?;
                let (new, mut failures) = apply_edits(path, orig.clone(), edits);
                edit_failures.append(&mut failures);
                let rename = match rename {
                    Some(to) => {
                        ensure_not_link(root, path)?;
                        let to_key = patch_key(root, hidden, to)?;
                        ensure!(!root.join(&to_key).exists(), "{to}: already exists");
                        ensure!(taken.insert(to_key.clone()), "{to}: more than one change");
                        Some(to_key)
                    }
                    None => None,
                };
                (key, Change::Modify { orig, new, rename })
            }
        };
        ensure!(taken.insert(key.clone()), "{key}: more than one change");
        let noop = matches!(
            &change,
            Change::Modify { orig, new, rename: None } if orig == new
        );
        if !noop {
            changes.insert(key, change);
        }
    }
    if !edit_failures.is_empty() {
        return Err(EditFailures {
            total: total_edits,
            failures: edit_failures,
        }
        .into());
    }
    Ok(changes)
}

/// Make the subject a single line that contains no diff syntax markers.
fn clean_subject(subject: &str) -> String {
    let spaced = subject.replace(char::is_control, " ");
    let words: Vec<_> = spaced.split_whitespace().collect();
    let mut out = String::new();
    for c in words.join(" ").chars() {
        // A backslash goes before the character that would complete a marker.
        let completes = match c {
            '-' => out.ends_with("--"),
            '+' => out.ends_with("++"),
            '@' => out.ends_with('@'),
            'f' => out.ends_with("dif"),
            _ => false,
        };
        if completes {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Write a patchfile to .patches/<date>-<hash>.patchfile and return its name.
fn store(root: &Path, patch: &str) -> Result<String> {
    // rig's own writes: hidden_files is only about what the model sees.
    let none = Hidden::none();
    fs::create_dir_all(resolve(root, &none, ".patches")?)?;
    let name = format!(
        ".patches/{}-{:016x}.patchfile",
        Utc::now().format("%Y-%m-%d"),
        content_hash(patch)
    );
    let full = resolve(root, &none, &name)?;
    match fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&full)
    {
        Ok(mut file) => file.write_all(patch.as_bytes())?,
        // The same patch can be offered again, for example after being declined.
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => ensure!(
            fs::read_to_string(&full)? == patch,
            "{name} already exists with different content"
        ),
        Err(e) => return Err(e).with_context(|| format!("cannot create {name}")),
    }
    Ok(name)
}

impl Save {
    pub(super) fn error_description(error: &anyhow::Error) -> String {
        if error.downcast_ref::<EditFailures>().is_some() {
            error.to_string()
        } else {
            super::explained("The save could not be completed", error)
        }
    }

    /// Build and check a patch, then do what the user chooses. rig is done if
    /// the patch was applied, saved or printed.
    pub(super) fn run(&self, env: &mut Env) -> Result<Reply> {
        let root = env.root;
        let subject = clean_subject(&self.subject);
        ensure!(!subject.is_empty(), "'subject' is empty");
        let changes = plan(root, env.hidden, env.limits, &self.changes)?;
        let model = env.model.replace(char::is_control, "");
        let (rendered, totals) = render(&changes);
        let patch = format!("Subject: {subject}\nOrigin: rig:{model}\n\n{rendered}");
        let result = match (env.choose)(&patch) {
            Choice::Apply => {
                apply(root, env.hidden, env.limits, &changes)
                    .context("could not apply the patch")?;
                *env.patch = Some(totals);
                ui::status("Patch applied.");
                return Ok(("Patch applied.".into(), true));
            }
            Choice::Print => {
                ui::print_patch(&patch).context("could not print the patch")?;
                *env.patch = Some(totals);
                return Ok(("Patch printed.".into(), true));
            }
            Choice::Save => {
                let name = store(root, &patch)?;
                *env.patch = Some(totals);
                ui::status(&format!("Patch saved to {name}"));
                return Ok((
                    format!(
                        "User saved the patch to {name} without applying it. Files are unchanged."
                    ),
                    true,
                ));
            }
            Choice::Reject(why) if why.is_empty() => "User rejected the patch.".into(),
            Choice::Reject(why) => format!("User rejected the patch: {why}"),
        };
        Ok((result, false))
    }
}

/// Count only hunk contents, not the `---` and `+++` file headers.
fn changed_lines(diff: &str) -> (usize, usize) {
    let mut in_hunk = false;
    let (mut added, mut removed) = (0, 0);
    for line in diff.lines() {
        if line.starts_with("@@") {
            in_hunk = true;
        } else if in_hunk && line.starts_with('+') {
            added += 1;
        } else if in_hunk && line.starts_with('-') {
            removed += 1;
        }
    }
    (added, removed)
}

/// Format changes as a git-style patch and total what they change.
fn render(changes: &Changes) -> (String, ui::PatchTotals) {
    let formatter = PatchFormatter::new().suppress_blank_empty(false);
    let mut out = String::new();
    let mut totals = ui::PatchTotals::default();
    for (path, change) in changes {
        let (mut from, mut to) = (format!("a/{path}"), format!("b/{path}"));
        let mut target = path;
        let (header, orig, new) = match change {
            Change::Create(content) => {
                totals.files_added += 1;
                from = "/dev/null".into();
                ("new file mode 100644\n".to_string(), "", content.as_str())
            }
            Change::Remove { orig, executable } => {
                totals.files_removed += 1;
                to = "/dev/null".into();
                let mode = if *executable { "100755" } else { "100644" };
                (format!("deleted file mode {mode}\n"), orig.as_str(), "")
            }
            Change::Modify { orig, new, rename } => {
                totals.files_changed += 1;
                let mut header = String::new();
                if let Some(renamed) = rename {
                    target = renamed;
                    to = format!("b/{renamed}");
                    header = format!("rename from {path}\nrename to {renamed}\n");
                }
                (header, orig.as_str(), new.as_str())
            }
        };
        out.push_str(&format!("diff --git a/{path} b/{target}\n{header}"));
        // A rename alone has no diff.
        if target != path && orig == new {
            continue;
        }
        let mut options = DiffOptions::new();
        options
            .set_original_filename(from)
            .set_modified_filename(to);
        let patch = options.create_patch(orig, new);
        let rendered = formatter.fmt_patch(&patch).to_string();
        let (added, removed) = changed_lines(&rendered);
        totals.lines_added += added;
        totals.lines_removed += removed;
        out.push_str(&rendered);
    }
    (out, totals)
}

/// New content written next to its destination, waiting to be moved there.
/// Dropping it removes the temporary file if it was not moved.
struct Staged {
    temp: PathBuf,
    target: PathBuf,
}

impl Drop for Staged {
    fn drop(&mut self) {
        fs::remove_file(&self.temp).ok();
    }
}

fn stage(target: PathBuf, content: &str, permissions: Option<fs::Permissions>) -> Result<Staged> {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    target.parent().map_or(Ok(()), fs::create_dir_all)?;
    let temp = target.with_file_name(format!(
        ".rig-tmp-{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::Relaxed)
    ));
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let staged = Staged { temp, target };
    file.write_all(content.as_bytes())?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()?;
    Ok(staged)
}

/// One change to the project, once all new content is written.
enum Step {
    Put {
        staged: Staged,
        moved_from: Option<PathBuf>,
    },
    Move(PathBuf, PathBuf),
    Delete(PathBuf),
}

fn apply(
    root: &Path,
    hidden: &Hidden,
    limits: &crate::config::Limits,
    changes: &Changes,
) -> Result<()> {
    // A symlink may have appeared, which would redirect a write.
    let check = |path: &str, vacant: bool| -> Result<()> {
        ensure!(
            patch_key(root, hidden, path)? == path,
            "{path}: now points elsewhere"
        );
        if vacant {
            ensure!(
                !root.join(path).exists(),
                "{path}: now exists; call save again"
            );
        }
        Ok(())
    };
    // The user may have taken a while, so check every file before writing any.
    for (path, change) in changes {
        let orig = match change {
            Change::Create(_) => {
                check(path, true)?;
                continue;
            }
            Change::Remove { orig, .. } => orig,
            Change::Modify { orig, rename, .. } => {
                if let Some(to) = rename {
                    check(to, true)?;
                }
                orig
            }
        };
        check(path, false)?;
        ensure!(
            read_original(root, path, limits).is_ok_and(|now| now == *orig),
            "{path}: changed since the patch was made; call save again"
        );
    }
    // Write all new content first, so that a failure here changes no file.
    let mut steps = Vec::new();
    for (path, change) in changes {
        let full = root.join(path);
        steps.push(match change {
            Change::Create(content) => Step::Put {
                staged: stage(full, content, None)?,
                moved_from: None,
            },
            Change::Remove { .. } => Step::Delete(full),
            Change::Modify { orig, new, rename } => {
                let permissions = fs::metadata(&full)?.permissions();
                ensure!(!permissions.readonly(), "{path}: is read-only");
                match rename.as_ref().map(|to| root.join(to)) {
                    Some(target) if orig == new => Step::Move(full, target),
                    target => {
                        let moved_from = target.is_some().then(|| full.clone());
                        let staged = stage(target.unwrap_or(full), new, Some(permissions))?;
                        Step::Put { staged, moved_from }
                    }
                }
            }
        });
    }
    // Each file is replaced atomically.
    for step in steps {
        match step {
            Step::Put { staged, moved_from } => {
                fs::rename(&staged.temp, &staged.target)?;
                if let Some(old) = moved_from {
                    fs::remove_file(old)?;
                }
            }
            Step::Move(from, to) => {
                to.parent().map_or(Ok(()), fs::create_dir_all)?;
                fs::rename(from, to)?;
            }
            Step::Delete(path) => fs::remove_file(path)?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Limits,
        tools::testing::{call, project},
    };
    use diffy::patch_set::{FileOperation, ParseOptions, PatchSet};

    fn propose(root: &Path, args: &Value, choose: impl FnMut(&str) -> Choice) -> Reply {
        let (hidden, limits) = (Hidden::default(), Limits::default());
        call(root, &hidden, &limits, "save", args, choose).unwrap()
    }

    fn modify(orig: &str, new: &str, rename: Option<&str>) -> Change {
        Change::Modify {
            orig: orig.into(),
            new: new.into(),
            rename: rename.map(Into::into),
        }
    }

    #[test]
    fn conflicting_changes_are_refused() {
        let (_tmp, root) = project(&[("f", "a\n"), ("g", "a\n")]);
        for changes in [
            json!([{"type": "create", "path": "f", "content": ""}]),
            json!([{"type": "remove", "path": "missing"}]),
            json!([{"type": "modify", "path": "f", "rename": "g"}]),
            json!([{"type": "remove", "path": "f"}, {"type": "remove", "path": "f"}]),
            json!([{"type": "modify", "path": "f", "rename": "h"},
                {"type": "create", "path": "h", "content": ""}]),
        ] {
            let requests = Vec::<Request>::deserialize(&changes).unwrap();
            let planned = plan(&root, &Hidden::default(), &Limits::default(), &requests);
            assert!(planned.is_err(), "{changes}");
        }
        let extra = json!({"type": "remove", "path": "f", "content": ""});
        assert!(Request::deserialize(&extra).is_err());
    }

    #[test]
    fn only_unchanged_files_are_written() {
        let (_tmp, root) = project(&[("f", "a\n"), ("g", "edited\n")]);
        let change = || modify("a\n", "b\n", None);
        let stale = Changes::from([("f".into(), change()), ("g".into(), change())]);
        let (hidden, limits) = (Hidden::default(), Limits::default());
        assert!(apply(&root, &hidden, &limits, &stale).is_err());
        assert_eq!(fs::read_to_string(root.join("f")).unwrap(), "a\n");
        let existing = Changes::from([("f".into(), Change::Create("b\n".into()))]);
        assert!(apply(&root, &hidden, &limits, &existing).is_err());
        let occupied = Changes::from([("f".into(), modify("a\n", "a\n", Some("g")))]);
        assert!(apply(&root, &hidden, &limits, &occupied).is_err());
        let outside = Changes::from([("../x".into(), Change::Create("x\n".into()))]);
        assert!(apply(&root, &hidden, &limits, &outside).is_err());
        assert!(patch_key(&root, &hidden, ".git/hooks/pre-commit").is_err());
        assert!(patch_key(&root, &Hidden::none(), ".git/hooks/pre-commit").is_err());
    }

    #[test]
    fn occurrences_select_overlapping_matches() {
        let edits = [Edit {
            old: "aba".into(),
            new: "x".into(),
            occurrence: None,
        }];
        let (unchanged, errors) = apply_edits("f", "ababa".into(), &edits);
        assert_eq!(unchanged, "ababa");
        assert_eq!(errors.len(), 1);
        assert!(errors[0].reason.contains("matched 2 times"));

        let edits = [Edit {
            occurrence: Some(2),
            new: edits[0].new.clone(),
            old: edits[0].old.clone(),
        }];
        let (changed, errors) = apply_edits("f", "ababa".into(), &edits);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(changed, "abx");

        let edits = [Edit {
            old: "one".into(),
            new: "two".into(),
            occurrence: None,
        }];
        let (changed, errors) = apply_edits("f", "one".into(), &edits);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(changed, "two");
    }

    #[test]
    fn empty_changes_and_noop_edits_are_allowed() {
        let (_tmp, root) = project(&[("f", "same\n")]);
        for args in [
            json!({"subject": "empty", "changes": []}),
            json!({"subject": "empty edits", "changes": [
                {"type": "modify", "path": "f", "edits": []}
            ]}),
            json!({"subject": "noops", "changes": [
                {"type": "modify", "path": "f", "edits": [
                    {"old": "", "new": ""},
                    {"old": "missing", "new": "missing", "occurrence": 99}
                ]}
            ]}),
        ] {
            assert_eq!(
                propose(&root, &args, |_| Choice::Apply),
                ("Patch applied.".into(), true)
            );
            assert_eq!(fs::read_to_string(root.join("f")).unwrap(), "same\n");
        }
    }

    #[test]
    fn edit_errors_are_aggregated_and_explained() {
        let (_tmp, root) = project(&[("f", "same\nsame\n"), ("g", "x\n")]);
        let requests = Vec::<Request>::deserialize(&json!([
            {"type": "modify", "path": "f", "edits": [
                {"old": "same", "new": "different"},
                {"old": "absent", "new": "other"},
                {"old": "same", "new": "same"},
                {"old": "same", "new": "last", "occurrence": 3}
            ]},
            {"type": "modify", "path": "g", "edits": [
                {"old": "", "new": "x"}
            ]}
        ]))
        .unwrap();
        let error = plan(&root, &Hidden::default(), &Limits::default(), &requests).unwrap_err();
        let shown = error.to_string();
        for expected in [
            "4 out of 5 save changes have errors:",
            "  1. edit \"f\" from \"same\" to \"different\"",
            "matched 2 times at lines 1, 2",
            "set `occurrence`",
            "  2. edit \"f\" from \"absent\" to \"other\"",
            "matched 0 times",
            "  3. edit \"f\" from \"same\" to \"last\"",
            "`occurrence` is 3",
            "  4. edit \"g\" from \"\" to \"x\"",
            "`old` is empty",
            "Suggestion: Correct the listed edits and resubmit the complete save; no files were changed.",
        ] {
            assert!(shown.contains(expected), "missing {expected:?} in {shown}");
        }
        assert_eq!(Save::error_description(&error), shown);
    }

    #[test]
    fn edit_previews_are_bounded_and_single_line() {
        assert_eq!(preview("a\nb"), "\"a\\nb\"");
        assert_eq!(
            preview(&"x".repeat(49)),
            format!("{:?}", "x".repeat(48) + "..")
        );
    }

    #[test]
    fn save_refuses_fifos_large_files_and_symlink_renames() {
        let (_tmp, root) = project(&[("f", "1234"), ("real/file", "x\n")]);
        let limits = Limits {
            read_file_bytes: 4,
            ..Limits::default()
        };
        assert!(read_original(&root, "f", &limits).is_err());
        assert!(std::process::Command::new("mkfifo")
            .arg(root.join("pipe"))
            .status()
            .unwrap()
            .success());
        assert!(read_original(&root, "pipe", &Limits::default()).is_err());
        std::os::unix::fs::symlink("real", root.join("link")).unwrap();
        assert!(ensure_not_link(&root, "link/file").is_err());
        assert!(ensure_not_link(&root, "link/").is_err());
    }

    #[test]
    fn pure_renames_respect_read_only_files() {
        let (_tmp, root) = project(&[("f", "x\n")]);
        fs::set_permissions(root.join("f"), fs::Permissions::from_mode(0o444)).unwrap();
        let args = json!({"subject": "move", "changes": [
            {"type": "modify", "path": "f", "rename": "g"}
        ]});
        let result = call(
            &root,
            &Hidden::default(),
            &Limits::default(),
            "save",
            &args,
            |_| Choice::Apply,
        );
        assert!(result.is_err());
        assert!(root.join("f").exists() && !root.join("g").exists());
    }

    #[test]
    fn rendered_patches_can_be_read_back() {
        let removed = Change::Remove {
            orig: "bye\n".into(),
            executable: true,
        };
        let changes = Changes::from([
            ("a b.sh".into(), modify("one\n\ntwo", "one\n\nthree", None)),
            ("sub/new.txt".into(), Change::Create("hi\n".into())),
            ("empty".into(), Change::Create(String::new())),
            ("gone".into(), removed),
            ("moved".into(), modify("x\n", "x\n", Some("sub/moved"))),
            ("old".into(), modify("x\n", "y\n", Some("new"))),
        ]);
        let (patch, totals) = render(&changes);
        assert_eq!(
            totals,
            ui::PatchTotals {
                lines_added: 3,
                lines_removed: 3,
                files_added: 2,
                files_changed: 3,
                files_removed: 1,
            }
        );
        let mut read = 0;
        for file in PatchSet::parse(&patch, ParseOptions::gitdiff()) {
            let file = file.unwrap();
            let (path, target) = match file.operation() {
                FileOperation::Create(name) => {
                    let path = name.strip_prefix("b/").unwrap();
                    (path, path)
                }
                FileOperation::Delete(name) => {
                    let path = name.strip_prefix("a/").unwrap();
                    (path, path)
                }
                FileOperation::Modify { original, modified } => (
                    original.strip_prefix("a/").unwrap(),
                    modified.strip_prefix("b/").unwrap(),
                ),
                FileOperation::Rename { from, to } => (from.as_ref(), to.as_ref()),
                _ => panic!("unexpected operation"),
            };
            let (orig, new) = match &changes[path] {
                Change::Create(content) => ("", content.as_str()),
                Change::Remove { orig, .. } => (orig.as_str(), ""),
                Change::Modify { orig, new, rename } => {
                    assert_eq!(rename.as_deref().unwrap_or(path), target);
                    (orig.as_str(), new.as_str())
                }
            };
            let applied = file
                .patch()
                .as_text()
                .map_or(orig.to_string(), |hunks| diffy::apply(orig, hunks).unwrap());
            assert_eq!(applied, new, "{path}");
            read += 1;
        }
        assert_eq!(read, changes.len());
    }

    #[test]
    fn header_helpers() {
        let subject = clean_subject("a\n----- +++ @@@ diff --git");
        for marker in ["---", "+++", "@@", "diff", "\n"] {
            assert!(!subject.contains(marker), "{subject}");
        }
    }

    #[test]
    fn round_trip() {
        let (_tmp, root) = project(&[("a b.sh", "one\ntwo"), ("gone", "bye\n"), ("tool", "run\n")]);
        fs::set_permissions(root.join("a b.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(root.join("tool"), fs::Permissions::from_mode(0o755)).unwrap();
        let args = json!({"subject": "Update", "changes": [
            {"type": "modify", "path": "a b.sh", "edits": [{"old": "two", "new": "three"}]},
            {"type": "create", "path": "sub/new.txt", "content": "hi\n"},
            {"type": "create", "path": "empty", "content": ""},
            {"type": "remove", "path": "gone"},
            {"type": "modify", "path": "tool", "rename": "bin/tool"},
        ]});
        let mut shown = String::new();
        let rejected = propose(&root, &args, |_| Choice::Reject("no".into()));
        assert_eq!(rejected, ("User rejected the patch: no".into(), false));
        assert!(!root.join(".patches").exists());
        let saved = propose(&root, &args, |p| {
            shown = p.into();
            Choice::Save
        });
        assert!(saved.1);
        assert_eq!(fs::read_to_string(root.join("a b.sh")).unwrap(), "one\ntwo");
        let stored = fs::read_dir(root.join(".patches"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read_to_string(stored).unwrap(), shown);
        assert!(shown.starts_with("Subject: Update\nOrigin: rig:m\n\ndiff --git "));
        assert!(propose(&root, &args, |_| Choice::Apply).1);
        assert_eq!(
            fs::read_to_string(root.join("a b.sh")).unwrap(),
            "one\nthree"
        );
        assert_eq!(
            fs::read_to_string(root.join("sub/new.txt")).unwrap(),
            "hi\n"
        );
        assert!(root.join("empty").exists());
        assert!(!root.join("gone").exists());
        assert!(!root.join("tool").exists());
        assert_eq!(fs::read_to_string(root.join("bin/tool")).unwrap(), "run\n");
        assert!(executable(&root.join("bin/tool")));
        assert!(executable(&root.join("a b.sh")));
        // No temporary files are left behind.
        let left = fs::read_dir(&root)
            .unwrap()
            .flatten()
            .any(|e| e.file_name().to_string_lossy().starts_with(".rig-tmp"));
        assert!(!left);
    }
}
