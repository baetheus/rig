use crate::limits::Limits;
use crate::ui::{clean, read_answer};
use anyhow::{bail, ensure, Context, Result};
use diffy::patch_set::{FileOperation, ParseOptions, PatchSet};
use diffy::{DiffOptions, PatchFormatter};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::{Walk, WalkBuilder};
use serde_json::{json, Value};
use std::{
    collections::BTreeMap,
    fs,
    io::{self, Read, Write},
    path::{Component, Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

pub const NAMES: [&str; 6] = ["search", "list_tree", "read", "get_url", "save", "clarify"];

pub fn schema() -> Value {
    let s = json!({"type": "string"});
    let n = json!({"type": "integer", "minimum": 0});
    let f = |name: &str, desc: &str, props: Value, req: &[&str]| {
        json!({"type": "function", "function": {
        "name": name, "description": desc,
        "parameters": {"type": "object", "properties": props, "required": req}}})
    };
    json!([
        f(
            "search",
            "Regex search of files, respecting .gitignore",
            json!({"pattern": s, "path": s, "before": n, "after": n}),
            &["pattern"]
        ),
        f(
            "list_tree",
            "List files, respecting .gitignore",
            json!({"path": s}),
            &[]
        ),
        f(
            "read",
            "Read a file with line numbers; start/end are 1-based, inclusive",
            json!({"path": s, "start": n, "end": n}),
            &["path"]
        ),
        f("get_url", "HTTP GET a URL", json!({"url": s}), &["url"]),
        f(
            "save",
            "Save changes as a patchfile in .patches/ and ask the user to apply it. \
             If the user applies it, the program exits, so include \
             every change in one call and say anything the user needs to know before it. \
             Each old must match exactly once; empty old creates a new file",
            json!({"subject": {"type": "string", "description": "Describes the changes being made"},
            "edits": {"type": "array", "items": {"type": "object",
            "properties": {"path": s, "old": s, "new": s}, "required": ["path", "old", "new"]}}}),
            &["subject", "edits"]
        ),
        f(
            "clarify",
            "Ask the user questions and get their answers. Put every open question in one call",
            json!({"questions": {"type": "array", "items": s}}),
            &["questions"]
        ),
    ])
}

pub fn questions(a: &Value, max: usize) -> Result<Vec<String>> {
    let list = a["questions"].as_array().context("missing 'questions'")?;
    ensure!((1..=max).contains(&list.len()), "ask 1 to {max} questions");
    list.iter()
        .map(|q| q.as_str().map(String::from).context("questions must be strings"))
        .collect()
}

/// Resolve a path, refusing anything (including symlinks) that leaves root.
fn resolve(root: &Path, p: &str) -> Result<PathBuf> {
    let p = Path::new(p);
    ensure!(
        !p.components().any(|c| c == Component::ParentDir),
        "'..' is not allowed"
    );
    let full = root.join(p);
    let mut base = full.as_path();
    while base.symlink_metadata().is_err() {
        base = base.parent().context("bad path")?;
    }
    let real = base.canonicalize()?;
    ensure!(real.starts_with(root), "path is outside the project");
    let rest = full.strip_prefix(base)?;
    let out = if rest.as_os_str().is_empty() {
        real
    } else {
        real.join(rest)
    };
    // Keep secrets away from the model, including through symlinks.
    let secret = out.strip_prefix(root)?.components().any(|c| {
        let name = c.as_os_str().to_string_lossy().to_lowercase();
        name == ".rig.toml" || name == ".env" || name.starts_with(".env.")
    });
    ensure!(!secret, ".rig.toml and .env files are off limits");
    Ok(out)
}

/// The normalized, project-relative name of a file that may be patched.
fn patch_key(root: &Path, path: &str) -> Result<String> {
    let full = resolve(root, path)?;
    let relative = full.strip_prefix(root)?;
    // Hooks and config in .git can run commands.
    ensure!(
        !relative
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git")),
        "writing inside .git is not allowed"
    );
    let key = relative
        .to_str()
        .context("non-UTF-8 path")?;
    ensure!(
        !key.chars().any(|c| c.is_control() || c == '"' || c == '\\'),
        "unsupported path"
    );
    Ok(key.to_string())
}

fn walk(dir: &Path) -> Walk {
    WalkBuilder::new(dir)
        .require_git(false)
        .sort_by_file_path(|a, b| a.cmp(b))
        .build()
}

fn cap(mut s: String, max: usize) -> String {
    if s.len() > max {
        let mut i = max;
        while !s.is_char_boundary(i) {
            i -= 1;
        }
        s.truncate(i);
        s.push_str("\n[truncated]");
    }
    s
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Result<&'a str> {
    a[k].as_str().with_context(|| format!("missing '{k}'"))
}

struct Hits<'a> {
    file: String,
    out: &'a mut String,
    limits: &'a Limits,
}

impl Hits<'_> {
    fn push(&mut self, n: Option<u64>, sep: char, bytes: &[u8]) -> bool {
        let line: String = String::from_utf8_lossy(bytes)
            .trim_end()
            .chars()
            .take(self.limits.search_line_chars)
            .collect();
        self.out.push_str(&format!(
            "{}{sep}{}{sep}{line}\n",
            self.file,
            n.unwrap_or(0)
        ));
        self.out.len() < self.limits.output_bytes
    }
}

impl Sink for Hits<'_> {
    type Error = io::Error;
    fn matched(&mut self, _: &Searcher, m: &SinkMatch) -> io::Result<bool> {
        Ok(self.push(m.line_number(), ':', m.bytes()))
    }
    fn context(&mut self, _: &Searcher, c: &SinkContext) -> io::Result<bool> {
        Ok(self.push(c.line_number(), '-', c.bytes()))
    }
}

/// Run a read-only tool.
pub fn run(root: &Path, name: &str, a: &Value, limits: &Limits) -> Result<String> {
    let dir = || resolve(root, a["path"].as_str().unwrap_or("."));
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).display().to_string();
    match name {
        "search" => {
            let matcher = RegexMatcher::new_line_matcher(str_arg(a, "pattern")?)?;
            let ctx = |k| {
                let lines = a[k].as_u64().unwrap_or(0);
                lines.min(limits.search_context_lines as u64) as usize
            };
            let mut searcher = SearcherBuilder::new()
                .before_context(ctx("before"))
                .after_context(ctx("after"))
                .binary_detection(BinaryDetection::quit(0))
                .build();
            let mut out = String::new();
            for e in walk(&dir()?)
                .flatten()
                .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
            {
                let sink = Hits {
                    file: rel(e.path()),
                    out: &mut out,
                    limits,
                };
                searcher.search_path(&matcher, e.path(), sink).ok();
                if out.len() >= limits.output_bytes {
                    break;
                }
            }
            Ok(if out.is_empty() {
                "no matches".into()
            } else {
                cap(out, limits.output_bytes)
            })
        }
        "list_tree" => {
            let mut items = walk(&dir()?).flatten().skip(1);
            let mut out: String = items
                .by_ref()
                .take(limits.list_entries)
                .map(|e| {
                    let slash = if e.file_type().is_some_and(|t| t.is_dir()) {
                        "/"
                    } else {
                        ""
                    };
                    format!("{}{slash}\n", rel(e.path()))
                })
                .collect();
            if items.next().is_some() {
                out.push_str("[truncated]\n");
            }
            Ok(cap(out, limits.output_bytes))
        }
        "read" => {
            let path = resolve(root, str_arg(a, "path")?)?;
            let meta = fs::metadata(&path)?;
            ensure!(
                meta.is_file() && meta.len() < limits.read_file_bytes as u64,
                "not a regular file under {} bytes",
                limits.read_file_bytes
            );
            let text = fs::read_to_string(path)?;
            let total = text.lines().count();
            let start = a["start"].as_u64().unwrap_or(1).max(1) as usize;
            let end = (a["end"].as_u64().map_or(total, |e| e as usize))
                .min(total)
                .min(start.saturating_add(limits.read_lines - 1));
            let mut out: String = text
                .lines()
                .enumerate()
                .take(end)
                .skip(start - 1)
                .map(|(i, l)| {
                    format!(
                        "{:>5}\t{}\n",
                        i + 1,
                        l.chars().take(limits.read_line_chars).collect::<String>()
                    )
                })
                .collect();
            out.push_str(&format!("[lines {start}-{end} of {total}]"));
            Ok(cap(out, limits.output_bytes))
        }
        "get_url" => {
            let url = str_arg(a, "url")?;
            ensure!(
                url.starts_with("http://") || url.starts_with("https://"),
                "http(s) only"
            );
            // No redirects: the user approved this URL, not wherever it points.
            let agent = ureq::AgentBuilder::new()
                .redirects(0)
                .timeout(Duration::from_secs(limits.url_timeout_secs as u64))
                .build();
            let res = agent.get(url).call()?;
            if (300..400).contains(&res.status()) {
                return Ok(format!(
                    "redirect to {}",
                    res.header("location").unwrap_or("?")
                ));
            }
            let mut buf = Vec::new();
            res.into_reader()
                .take(limits.output_bytes as u64 + 1)
                .read_to_end(&mut buf)?;
            Ok(cap(
                String::from_utf8_lossy(&buf).into_owned(),
                limits.output_bytes,
            ))
        }
        _ => bail!("unknown tool"),
    }
}

type Files = BTreeMap<String, (Option<String>, String)>;

/// Turn the edits into a git-style diff, without writing anything.
fn diff_edits(root: &Path, a: &Value) -> Result<String> {
    // path -> (original, or None for a new file; edited)
    let mut files = Files::new();
    for e in a["edits"].as_array().context("missing 'edits'")? {
        let (path, old, new) = (str_arg(e, "path")?, str_arg(e, "old")?, str_arg(e, "new")?);
        let key = patch_key(root, path)?;
        let full = root.join(&key);
        if !files.contains_key(&key) {
            let orig = if full.exists() {
                Some(fs::read_to_string(&full)?)
            } else {
                None
            };
            let cur = orig.clone().unwrap_or_default();
            files.insert(key.clone(), (orig, cur));
        }
        let (orig, cur) = files.get_mut(&key).unwrap();
        if old.is_empty() {
            ensure!(
                orig.is_none() && cur.is_empty(),
                "{path}: empty 'old' is only for new files"
            );
            *cur = new.into();
        } else {
            // Count overlapping matches too.
            let hits = cur
                .char_indices()
                .filter(|(i, _)| cur[*i..].starts_with(old))
                .count();
            ensure!(
                hits == 1,
                "{path}: 'old' matched {hits} times, need exactly 1"
            );
            *cur = cur.replacen(old, new, 1);
        }
    }
    files.retain(|_, (orig, new)| orig.as_deref() != Some(new.as_str()));
    ensure!(!files.is_empty(), "no changes");
    for (path, (orig, new)) in &files {
        let binary = new.contains('\0') || orig.as_ref().is_some_and(|o| o.contains('\0'));
        ensure!(!binary, "{path}: binary content");
    }
    Ok(render(&files))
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

/// The UTC calendar date, given the number of days since 1970-01-01.
pub fn date(days: u64) -> String {
    let z = days + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

/// 64-bit FNV-1a. It names files and is not a security measure.
pub fn content_hash(text: &str) -> u64 {
    text.bytes().fold(0xcbf2_9ce4_8422_2325, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// Write a patchfile to .patches/<date>-<hash>.patchfile and return its name.
fn store(root: &Path, patch: &str) -> Result<String> {
    fs::create_dir_all(resolve(root, ".patches")?)?;
    let days = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() / 86_400;
    let name = format!(
        ".patches/{}-{:016x}.patchfile",
        date(days),
        content_hash(patch)
    );
    let full = resolve(root, &name)?;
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

/// What the user wants done with a proposed patch.
pub enum Choice {
    Apply,
    Save,
    Both,
    Reject(String),
}

pub fn choose(patch: &str) -> Choice {
    eprintln!("\n{}", clean(patch));
    // With no one to ask, write nothing.
    let Some(answer) = read_answer("[a]pply, [s]ave patchfile, [b]oth, or [R]eject: ") else {
        return Choice::Reject("no one was available to confirm it".into());
    };
    match answer.to_lowercase().as_str() {
        "a" => Choice::Apply,
        "s" => Choice::Save,
        "b" | "y" => Choice::Both,
        _ => Choice::Reject(read_answer("Message to the assistant (optional): ").unwrap_or_default()),
    }
}

/// Build and check a patch, then do what the user chooses. Returns the result
/// for the model, and whether the patch was applied.
pub fn save(
    root: &Path,
    model: &str,
    a: &Value,
    choose: impl FnOnce(&str) -> Choice,
) -> Result<(String, bool)> {
    let subject = clean_subject(str_arg(a, "subject")?);
    ensure!(!subject.is_empty(), "'subject' is empty");
    let diff = diff_edits(root, a)?;
    plan(root, &diff)?;
    let model = model.replace(char::is_control, "");
    let patch = format!("Subject: {subject}\nOrigin: rig:{model}\n\n{diff}");
    let (keep, run) = match choose(&patch) {
        Choice::Apply => (false, true),
        Choice::Save => (true, false),
        Choice::Both => (true, true),
        Choice::Reject(why) if why.is_empty() => {
            return Ok(("User rejected the patch.".into(), false))
        }
        Choice::Reject(why) => return Ok((format!("User rejected the patch: {why}"), false)),
    };
    let name = if keep {
        Some(store(root, &patch)?)
    } else {
        None
    };
    if let Some(name) = &name {
        eprintln!("Patch saved to {name}");
    }
    if run {
        // This checks again, in case files changed while the user was deciding.
        apply(root, &diff).context("could not apply the patch")?;
        eprintln!("Patch applied.");
        return Ok(("Patch applied.".into(), true));
    }
    let name = name.unwrap_or_default();
    Ok((
        format!("User saved the patch to {name} without applying it. Files are unchanged."),
        false,
    ))
}

/// Format changes as a git-style patch.
fn render(files: &Files) -> String {
    let formatter = PatchFormatter::new().suppress_blank_empty(false);
    let mut out = String::new();
    for (path, (orig, new)) in files {
        let (from, mode) = match orig {
            Some(_) => (format!("a/{path}"), ""),
            None => ("/dev/null".to_string(), "new file mode 100644\n"),
        };
        let mut options = DiffOptions::new();
        options
            .set_original_filename(from)
            .set_modified_filename(format!("b/{path}"));
        let patch = options.create_patch(orig.as_deref().unwrap_or(""), new);
        out.push_str(&format!(
            "diff --git a/{path} b/{path}\n{mode}{}",
            formatter.fmt_patch(&patch)
        ));
    }
    out
}

/// Apply a patch in memory, without writing anything.
fn plan(root: &Path, patch: &str) -> Result<Files> {
    let mut files = Files::new();
    for file in PatchSet::parse(patch, ParseOptions::gitdiff()) {
        let file = file.context("invalid patch")?;
        let (name, create) = match file.operation() {
            FileOperation::Create(name) => (name, true),
            FileOperation::Modify { modified, .. } => (modified, false),
            _ => bail!("deleting and renaming files are not supported"),
        };
        let path = name.strip_prefix("b/").context("invalid patch path")?;
        // A patchfile is untrusted: every path must stay inside the project.
        ensure!(patch_key(root, path)? == path, "{path}: not a normalized path");
        let full = root.join(path);
        let orig = if create {
            ensure!(!full.exists(), "{path}: already exists");
            None
        } else {
            Some(fs::read_to_string(full).with_context(|| format!("cannot read {path}"))?)
        };
        let hunks = file.patch().as_text().context("binary patch")?;
        let new = diffy::apply(orig.as_deref().unwrap_or(""), hunks)
            .with_context(|| format!("{path}: patch does not apply"))?;
        files.insert(path.to_string(), (orig, new));
    }
    // diffy skips unrecognized text and relocates hunks. Diffing the result
    // again ensures that what the user is shown is exactly what would change.
    ensure!(
        render(&files) == patch,
        "patch is stale or malformed; call save again"
    );
    Ok(files)
}

fn apply(root: &Path, patch: &str) -> Result<()> {
    // Every file is patched in memory before the first one is written.
    for (path, (orig, new)) in plan(root, patch)? {
        let full = root.join(path);
        if orig.is_some() {
            // Writing in place keeps the file's permissions.
            fs::write(full, new)?;
        } else {
            if let Some(parent) = full.parent() {
                fs::create_dir_all(parent)?;
            }
            fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(full)?
                .write_all(new.as_bytes())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn only_exact_patches_apply() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let file = root.join("f");
        fs::write(&file, "a\n\nb\n").unwrap();
        let change = (Some("a\n\nb\n".into()), "a\n\nb\nc\n".into());
        let patch = render(&Files::from([("f".to_string(), change)]));
        assert!(plan(&root, &format!("{patch}+ignored\n")).is_err());
        apply(&root, &patch).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\n\nb\nc\n");
        assert!(plan(&root, &patch).is_err(), "must not append twice");
        assert!(patch_key(&root, ".git/hooks/pre-commit").is_err());
    }

    #[test]
    fn header_helpers() {
        let subject = clean_subject("a\n----- +++ @@@ diff --git");
        for marker in ["---", "+++", "@@", "diff", "\n"] {
            assert!(!subject.contains(marker), "{subject}");
        }
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(19_782), "2024-02-29");
    }

    #[test]
    fn round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("a b.sh"), "one\ntwo").unwrap();
        fs::set_permissions(root.join("a b.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let args = json!({"subject": "Update", "edits": [
            {"path": "a b.sh", "old": "two", "new": "three"},
            {"path": "sub/new.txt", "old": "", "new": "hi\n"},
            {"path": "empty", "old": "", "new": ""},
        ]});
        let mut shown = String::new();
        let rejected = save(&root, "m", &args, |_| Choice::Reject("no".into())).unwrap();
        assert_eq!(rejected, ("User rejected the patch: no".into(), false));
        assert!(!root.join(".patches").exists());
        let saved = save(&root, "m", &args, |p| {
            shown = p.into();
            Choice::Save
        });
        assert!(!saved.unwrap().1);
        assert_eq!(fs::read_to_string(root.join("a b.sh")).unwrap(), "one\ntwo");
        let stored = fs::read_dir(root.join(".patches"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read_to_string(stored).unwrap(), shown);
        let patch = shown
            .strip_prefix("Subject: Update\nOrigin: rig:m\n\n")
            .unwrap()
            .to_string();
        assert!(save(&root, "m", &args, |_| Choice::Both).unwrap().1);
        assert_eq!(
            fs::read_to_string(root.join("a b.sh")).unwrap(),
            "one\nthree"
        );
        assert_eq!(
            fs::read_to_string(root.join("sub/new.txt")).unwrap(),
            "hi\n"
        );
        assert!(root.join("empty").exists());
        assert_ne!(
            fs::metadata(root.join("a b.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
        assert!(plan(&root, &patch).is_err(), "stale patch must fail");
        let evil = "diff --git a/../x b/../x\nnew file mode 100644\n--- /dev/null\n+++ b/../x\n@@ -0,0 +1 @@\n+x\n";
        assert!(apply(&root, evil).is_err());
    }
}
