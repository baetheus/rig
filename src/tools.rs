use crate::{ask, clean};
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

pub const NAMES: [&str; 6] = [
    "search",
    "list_tree",
    "read",
    "get_url",
    "check_patch",
    "offer_patch",
];
const MAX_LINES: usize = 400;
const MAX_BYTES: usize = 40_000;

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
            "check_patch",
            "Build a patchfile. Each old must match exactly once; empty old creates a new file",
            json!({"edits": {"type": "array", "items": {"type": "object",
            "properties": {"path": s, "old": s, "new": s}, "required": ["path", "old", "new"]}}}),
            &["edits"]
        ),
        f(
            "offer_patch",
            "Check a patchfile and offer to apply it",
            json!({"patchfile": s}),
            &["patchfile"]
        ),
    ])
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
        name == ".env" || name.starts_with(".env.")
    });
    ensure!(!secret, ".env files are off limits");
    Ok(out)
}

/// The normalized, project-relative name of a file that may be patched.
fn patch_key(root: &Path, path: &str) -> Result<String> {
    let full = resolve(root, path)?;
    let key = full
        .strip_prefix(root)?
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

fn cap(mut s: String) -> String {
    if s.len() > MAX_BYTES {
        let mut i = MAX_BYTES;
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
}

impl Hits<'_> {
    fn push(&mut self, n: Option<u64>, sep: char, bytes: &[u8]) -> bool {
        let line: String = String::from_utf8_lossy(bytes)
            .trim_end()
            .chars()
            .take(300)
            .collect();
        self.out.push_str(&format!(
            "{}{sep}{}{sep}{line}\n",
            self.file,
            n.unwrap_or(0)
        ));
        self.out.len() < MAX_BYTES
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

pub fn run(root: &Path, name: &str, a: &Value) -> Result<String> {
    let dir = || resolve(root, a["path"].as_str().unwrap_or("."));
    let rel = |p: &Path| p.strip_prefix(root).unwrap_or(p).display().to_string();
    match name {
        "search" => {
            let matcher = RegexMatcher::new_line_matcher(str_arg(a, "pattern")?)?;
            let ctx = |k| a[k].as_u64().unwrap_or(0).min(20) as usize;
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
                };
                searcher.search_path(&matcher, e.path(), sink).ok();
                if out.len() >= MAX_BYTES {
                    break;
                }
            }
            Ok(if out.is_empty() {
                "no matches".into()
            } else {
                cap(out)
            })
        }
        "list_tree" => {
            let mut items = walk(&dir()?).flatten().skip(1);
            let mut out: String = items
                .by_ref()
                .take(1000)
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
            Ok(cap(out))
        }
        "read" => {
            let path = resolve(root, str_arg(a, "path")?)?;
            let meta = fs::metadata(&path)?;
            ensure!(
                meta.is_file() && meta.len() < 5_000_000,
                "not a regular file under 5 MB"
            );
            let text = fs::read_to_string(path)?;
            let total = text.lines().count();
            let start = a["start"].as_u64().unwrap_or(1).max(1) as usize;
            let end = (a["end"].as_u64().map_or(total, |e| e as usize))
                .min(total)
                .min(start.saturating_add(MAX_LINES - 1));
            let mut out: String = text
                .lines()
                .enumerate()
                .take(end)
                .skip(start - 1)
                .map(|(i, l)| {
                    format!(
                        "{:>5}\t{}\n",
                        i + 1,
                        l.chars().take(500).collect::<String>()
                    )
                })
                .collect();
            out.push_str(&format!("[lines {start}-{end} of {total}]"));
            Ok(cap(out))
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
                .timeout(Duration::from_secs(30))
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
                .take(MAX_BYTES as u64 + 1)
                .read_to_end(&mut buf)?;
            Ok(cap(String::from_utf8_lossy(&buf).into_owned()))
        }
        "check_patch" => check_patch(root, a),
        "offer_patch" => offer_patch(root, str_arg(a, "patchfile")?),
        _ => bail!("unknown tool"),
    }
}

type Files = BTreeMap<String, (Option<String>, String)>;

fn check_patch(root: &Path, a: &Value) -> Result<String> {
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
    let patch = render(&files);
    apply(root, &patch, true)?;
    let dir = resolve(root, ".harness")?;
    fs::create_dir_all(&dir)?;
    let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let name = format!(".harness/{id}.patch");
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(root.join(&name))?
        .write_all(patch.as_bytes())?;
    Ok(format!("patchfile: {name}\n{}", cap(patch)))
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
        "patch is stale or malformed; run check_patch again"
    );
    Ok(files)
}

fn apply(root: &Path, patch: &str, check: bool) -> Result<()> {
    // Every file is patched in memory before the first one is written.
    let files = plan(root, patch)?;
    if check {
        return Ok(());
    }
    for (path, (orig, new)) in files {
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

fn offer_patch(root: &Path, file: &str) -> Result<String> {
    // Read once, so what is shown is exactly what gets applied.
    let patch = fs::read_to_string(resolve(root, file)?)?;
    apply(root, &patch, true)?;
    eprintln!("\n{}", clean(&patch));
    if ask("Apply this patch? [y/N]: ") != "y" {
        return Ok("User declined the patch.".into());
    }
    apply(root, &patch, false)?;
    Ok("Patch applied.".into())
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
        assert!(apply(&root, &format!("{patch}+ignored\n"), true).is_err());
        apply(&root, &patch, false).unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "a\n\nb\nc\n");
        assert!(apply(&root, &patch, true).is_err(), "must not append twice");
    }

    #[test]
    fn round_trip() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("a b.sh"), "one\ntwo").unwrap();
        fs::set_permissions(root.join("a b.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        let out = check_patch(
            &root,
            &json!({"edits": [
                {"path": "a b.sh", "old": "two", "new": "three"},
                {"path": "sub/new.txt", "old": "", "new": "hi\n"},
                {"path": "empty", "old": "", "new": ""},
            ]}),
        )
        .unwrap();
        assert_eq!(fs::read_to_string(root.join("a b.sh")).unwrap(), "one\ntwo");
        let file = out
            .lines()
            .next()
            .unwrap()
            .strip_prefix("patchfile: ")
            .unwrap();
        let patch = fs::read_to_string(root.join(file)).unwrap();
        apply(&root, &patch, false).unwrap();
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
        assert!(apply(&root, &patch, true).is_err(), "stale patch must fail");
        let evil = "diff --git a/../x b/../x\nnew file mode 100644\n--- /dev/null\n+++ b/../x\n@@ -0,0 +1 @@\n+x\n";
        assert!(apply(&root, evil, false).is_err());
    }
}
