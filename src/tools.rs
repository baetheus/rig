use crate::config::{self, Limits};
use crate::ui::{clean, read_answer};
use anyhow::{bail, ensure, Context, Result};
use chrono::Utc;
use diffy::{DiffOptions, PatchFormatter};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use ignore::{
    gitignore::{Gitignore, GitignoreBuilder},
    Walk, WalkBuilder,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    io::{self, IsTerminal, Read, Write},
    path::{Component, Path, PathBuf},
    time::Duration,
};

pub const NAMES: [&str; 6] = ["search", "list_tree", "read", "get_url", "save", "ask"];

/// The tools offered to the model. No one can be asked in unattended mode.
pub fn schema(unattended: bool) -> Value {
    let mut tools = vec![
        search_schema(),
        list_tree_schema(),
        read_schema(),
        get_url_schema(),
        save_schema(),
    ];
    if !unattended {
        tools.push(ask_schema());
    }
    Value::Array(tools)
}

/// What tool calls work with.
pub struct Env<'a> {
    pub root: &'a Path,
    pub hidden: &'a Hidden,
    pub model: &'a str,
    pub limits: &'a Limits,
    /// The user's answers to all `ask` questions, in order.
    pub answers: &'a mut dyn Iterator<Item = String>,
    /// Asks what to do with a proposed patch.
    pub choose: &'a mut dyn FnMut(&str) -> Choice,
}

/// The result for the model, and whether rig is done.
type Reply = (String, bool);

/// Route a tool call to its tool.
pub fn run(env: &mut Env, name: &str, a: &Value) -> Result<Reply> {
    match name {
        "search" => search(env, a),
        "list_tree" => list_tree(env, a),
        "read" => read(env, a),
        "get_url" => get_url(env, a),
        "save" => save(env, a),
        "ask" => ask(env, a),
        _ => bail!("unknown tool"),
    }
}

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

/// The definition of one tool, as the API expects it.
fn function(name: &str, description: &str, properties: Value, required: &[&str]) -> Value {
    json!({"type": "function", "function": {
        "name": name, "description": description,
        "parameters": {"type": "object", "properties": properties, "required": required}}})
}

fn string_type() -> Value {
    json!({"type": "string"})
}

fn count_type() -> Value {
    json!({"type": "integer", "minimum": 0})
}

fn str_arg<'a>(a: &'a Value, k: &str) -> Result<&'a str> {
    a[k].as_str().with_context(|| format!("missing '{k}'"))
}

/// The files the model is not to know about.
#[derive(Clone)]
pub struct Hidden {
    patterns: Gitignore,
    /// Config files, which no pattern can show.
    configs: Vec<PathBuf>,
}

impl Default for Hidden {
    fn default() -> Self {
        Self::new(&config::HIDDEN_FILES.map(String::from)).expect("valid default patterns")
    }
}

impl Hidden {
    /// Takes .gitignore patterns, relative to the project root.
    pub fn new(patterns: &[String]) -> Result<Self> {
        let mut builder = GitignoreBuilder::new("");
        builder.case_insensitive(true)?;
        for pattern in patterns {
            // "./a" means "/a". As written, it would match nothing.
            let line = match pattern.strip_prefix('.') {
                Some(rest) if rest.starts_with('/') => rest,
                _ => pattern,
            };
            builder.add_line(None, line)?;
        }
        Ok(Self {
            patterns: builder.build()?,
            configs: vec![config::FILE.into()],
        })
    }

    /// Also hide a config file, under any name that leads to it.
    pub fn hide_config(&mut self, path: PathBuf) {
        self.configs.push(path);
    }

    /// Whether a path is one of the config files, by name or by identity.
    fn is_config(&self, root: &Path, path: &Path) -> bool {
        // Also covers a config file that doesn't exist yet.
        let standard = path
            .file_name()
            .is_some_and(|n| n.eq_ignore_ascii_case(config::FILE));
        // Only regular files are opened: opening a pipe would block.
        standard
            || path.is_file()
                && self.configs.iter().any(|config| {
                    let config = root.join(config);
                    config.is_file() && same_file::is_same_file(path, config).unwrap_or(false)
                })
    }

    /// Whether a path under root, or a directory it is in, is hidden.
    fn covers(&self, root: &Path, path: &Path) -> bool {
        let Ok(relative) = path.strip_prefix(root) else {
            return false;
        };
        let mut prefix = PathBuf::new();
        let mut parts = relative.components().peekable();
        while let Some(part) = parts.next() {
            prefix.push(part);
            let is_dir = parts.peek().is_some() || root.join(&prefix).is_dir();
            if self.is_config(root, &root.join(&prefix))
                || self.patterns.matched(&prefix, is_dir).is_ignore()
            {
                return true;
            }
        }
        false
    }
}

/// Resolve a path, refusing anything (including symlinks) that leaves root.
/// None if it is hidden, either by name or by where it leads.
fn locate(root: &Path, hidden: &Hidden, p: &str) -> Result<Option<PathBuf>> {
    let p = Path::new(p);
    ensure!(
        !p.components().any(|c| c == Component::ParentDir),
        "'..' is not allowed"
    );
    let full = root.join(p);
    // Checked first, so that no other error gives away what is there.
    if hidden.covers(root, &full) {
        return Ok(None);
    }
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
    Ok((!hidden.covers(root, &out)).then_some(out))
}

/// Like locate, but a hidden path fails the way a missing file does.
fn resolve(root: &Path, hidden: &Hidden, p: &str) -> Result<PathBuf> {
    // Error 2 is "not found" on both Unix and Windows.
    locate(root, hidden, p)?.ok_or_else(|| io::Error::from_raw_os_error(2).into())
}

/// The optional 'path' argument, defaulting to the whole project.
fn dir_arg(env: &Env, a: &Value) -> Result<Option<PathBuf>> {
    locate(env.root, env.hidden, a["path"].as_str().unwrap_or("."))
}

fn relative(root: &Path, p: &Path) -> String {
    p.strip_prefix(root).unwrap_or(p).display().to_string()
}

fn walk(root: &Path, hidden: &Hidden, dir: &Path) -> Walk {
    let (root, hidden) = (root.to_path_buf(), hidden.clone());
    WalkBuilder::new(dir)
        .require_git(false)
        .filter_entry(move |e| {
            let leads_to_hidden = || {
                let target = e.path().canonicalize();
                target.is_ok_and(|t| hidden.covers(&root, &t))
            };
            !(hidden.covers(&root, e.path()) || e.path_is_symlink() && leads_to_hidden())
        })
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

/// Names patchfiles and cache keys. It is not a security measure.
pub fn content_hash(text: &str) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(text)
}

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn search_schema() -> Value {
    let (s, n) = (string_type(), count_type());
    function(
        "search",
        "Regex search of files, respecting .gitignore",
        json!({"pattern": s, "path": s, "before": n, "after": n}),
        &["pattern"],
    )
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

fn search(env: &mut Env, a: &Value) -> Result<Reply> {
    let limits = env.limits;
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
    let dir = dir_arg(env, a)?;
    for e in dir
        .iter()
        .flat_map(|d| walk(env.root, env.hidden, d))
        .flatten()
        .filter(|e| e.file_type().is_some_and(|t| t.is_file()))
    {
        let sink = Hits {
            file: relative(env.root, e.path()),
            out: &mut out,
            limits,
        };
        searcher.search_path(&matcher, e.path(), sink).ok();
        if out.len() >= limits.output_bytes {
            break;
        }
    }
    let out = if out.is_empty() {
        "no matches".into()
    } else {
        cap(out, limits.output_bytes)
    };
    Ok((out, false))
}

// ---------------------------------------------------------------------------
// list_tree
// ---------------------------------------------------------------------------

fn list_tree_schema() -> Value {
    function(
        "list_tree",
        "List files, respecting .gitignore",
        json!({"path": string_type()}),
        &[],
    )
}

fn list_tree(env: &mut Env, a: &Value) -> Result<Reply> {
    // Leave out the directory itself, but not a file that was asked for.
    let dir = dir_arg(env, a)?;
    let mut items = dir
        .iter()
        .flat_map(|d| walk(env.root, env.hidden, d))
        .flatten()
        .filter(|e| e.depth() > 0 || e.file_type().is_some_and(|t| !t.is_dir()));
    let mut out: String = items
        .by_ref()
        .take(env.limits.list_entries)
        .map(|e| {
            let slash = if e.file_type().is_some_and(|t| t.is_dir()) {
                "/"
            } else {
                ""
            };
            format!("{}{slash}\n", relative(env.root, e.path()))
        })
        .collect();
    if items.next().is_some() {
        out.push_str("[truncated]\n");
    }
    Ok((cap(out, env.limits.output_bytes), false))
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

fn read_schema() -> Value {
    let (s, n) = (string_type(), count_type());
    function(
        "read",
        "Read a file with line numbers; start/end are 1-based, inclusive",
        json!({"path": s, "start": n, "end": n}),
        &["path"],
    )
}

fn read(env: &mut Env, a: &Value) -> Result<Reply> {
    let limits = env.limits;
    let path = resolve(env.root, env.hidden, str_arg(a, "path")?)?;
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
    if start > end {
        let out = format!("[no lines in that range; the file has {total}]");
        return Ok((out, false));
    }
    let mut out = String::new();
    let mut last = start - 1;
    for l in text.lines().take(end).skip(start - 1) {
        let shown: String = l.chars().take(limits.read_line_chars).collect();
        let line = format!("{:>5}\t{shown}\n", last + 1);
        if out.len() + line.len() > limits.output_bytes {
            // Stop at a whole line, unless not even one fits.
            if out.is_empty() {
                out = cap(line, limits.output_bytes) + "\n";
                last += 1;
            }
            break;
        }
        out.push_str(&line);
        last += 1;
    }
    // Added after capping, so the file's length is never cut off.
    out.push_str(&format!("[lines {start}-{last} of {total}]"));
    Ok((out, false))
}

// ---------------------------------------------------------------------------
// get_url
// ---------------------------------------------------------------------------

fn get_url_schema() -> Value {
    function(
        "get_url",
        "HTTP GET a URL",
        json!({"url": string_type()}),
        &["url"],
    )
}

fn get_url(env: &mut Env, a: &Value) -> Result<Reply> {
    let limits = env.limits;
    let url = str_arg(a, "url")?;
    ensure!(
        url.starts_with("http://") || url.starts_with("https://"),
        "http(s) only"
    );
    // No redirects: the user approved this URL, not wherever it points.
    let agent: ureq::Agent = ureq::Agent::config_builder()
        // Environment variables are not read.
        .proxy(None)
        .max_redirects(0)
        .timeout_global(Some(Duration::from_secs(limits.url_timeout_secs as u64)))
        .build()
        .into();
    let mut res = agent.get(url).call()?;
    if res.status().is_redirection() {
        let location = res.headers().get("location").and_then(|v| v.to_str().ok());
        let out = format!("redirect to {}", location.unwrap_or("?"));
        return Ok((out, false));
    }
    let mut buf = Vec::new();
    res.body_mut()
        .as_reader()
        .take(limits.output_bytes as u64 + 1)
        .read_to_end(&mut buf)?;
    let out = cap(
        String::from_utf8_lossy(&buf).into_owned(),
        limits.output_bytes,
    );
    Ok((out, false))
}

// ---------------------------------------------------------------------------
// ask
// ---------------------------------------------------------------------------

fn ask_schema() -> Value {
    function(
        "ask",
        "Ask the user questions and get their answers. Put every open question in one call",
        json!({"questions": {"type": "array", "items": string_type()}}),
        &["questions"],
    )
}

/// The questions of one call. Also used to gather them all before any tool runs.
pub fn questions(a: &Value, max: usize) -> Result<Vec<String>> {
    let list = a["questions"].as_array().context("missing 'questions'")?;
    ensure!((1..=max).contains(&list.len()), "ask 1 to {max} questions");
    list.iter()
        .map(|q| q.as_str().map(String::from).context("questions must be strings"))
        .collect()
}

/// The user has already answered, so pair each question with its answer.
fn ask(env: &mut Env, a: &Value) -> Result<Reply> {
    let pairs: Vec<String> = questions(a, env.limits.questions)?
        .iter()
        .zip(&mut *env.answers)
        .map(|(q, a)| format!("Q: {q}\nA: {a}"))
        .collect();
    Ok((pairs.join("\n\n"), false))
}

// ---------------------------------------------------------------------------
// save
// ---------------------------------------------------------------------------

fn save_schema() -> Value {
    let s = string_type();
    let object = |props: Value, req: &[&str]| {
        json!({"type": "object", "properties": props, "required": req,
            "additionalProperties": false})
    };
    let kind = |name: &str| json!({"type": "string", "enum": [name]});
    let edit = object(json!({"old": s, "new": s}), &["old", "new"]);
    let change = json!({"anyOf": [
        object(
            json!({"type": kind("create"), "path": s, "content": s}),
            &["type", "path", "content"]
        ),
        object(json!({"type": kind("remove"), "path": s}), &["type", "path"]),
        object(
            json!({"type": kind("modify"), "path": s,
                "rename": {"type": "string", "description": "New path, to move the file"},
                "edits": {"type": "array", "items": edit}}),
            &["type", "path"]
        ),
    ]});
    function(
        "save",
        "Save changes as a patchfile in .patches/ and ask the user to apply it. \
         If the user applies it, the program exits, so include \
         every change in one call and say anything the user needs to know before it. \
         Use one change per file: create a new file, remove a file, or modify one \
         with edits, a rename or both. Edits apply in order, and each old must \
         match exactly once",
        json!({"subject": {"type": "string", "description": "Describes the changes being made"},
            "changes": {"type": "array", "items": change}}),
        &["subject", "changes"],
    )
}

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

#[cfg(unix)]
fn executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o100 != 0)
}

#[cfg(not(unix))]
fn executable(_: &Path) -> bool {
    false
}

fn read_original(root: &Path, key: &str) -> Result<String> {
    let text = fs::read_to_string(root.join(key)).with_context(|| format!("cannot read {key}"))?;
    ensure!(!text.contains('\0'), "{key}: binary content");
    Ok(text)
}

/// Removing or renaming through a symlink would act on its target instead.
fn ensure_not_link(root: &Path, path: &str) -> Result<()> {
    ensure!(
        !root.join(path).is_symlink(),
        "{path}: cannot remove or rename a symlink"
    );
    Ok(())
}

fn apply_edits(path: &str, mut text: String, edits: &[Edit]) -> Result<String> {
    for Edit { old, new } in edits {
        ensure!(!old.is_empty(), "{path}: 'old' is empty");
        // Count overlapping matches too.
        let hits = text
            .char_indices()
            .filter(|(i, _)| text[*i..].starts_with(old.as_str()))
            .count();
        ensure!(
            hits == 1,
            "{path}: 'old' matched {hits} times, need exactly 1"
        );
        text = text.replacen(old.as_str(), new, 1);
    }
    ensure!(!text.contains('\0'), "{path}: binary content");
    Ok(text)
}

/// Work out what would change, without writing anything.
fn plan(root: &Path, hidden: &Hidden, a: &Value) -> Result<Changes> {
    let requests = Vec::<Request>::deserialize(&a["changes"]).context("invalid 'changes'")?;
    let mut changes = Changes::new();
    // Every path that is changed or renamed to, so no two changes can collide.
    let mut taken = BTreeSet::new();
    for request in requests {
        let (key, change) = match request {
            Request::Create { path, content } => {
                let key = patch_key(root, hidden, &path)?;
                ensure!(!root.join(&key).exists(), "{path}: already exists");
                ensure!(!content.contains('\0'), "{path}: binary content");
                (key, Change::Create(content))
            }
            Request::Remove { path } => {
                let key = patch_key(root, hidden, &path)?;
                ensure_not_link(root, &path)?;
                let orig = read_original(root, &key)?;
                let executable = executable(&root.join(&key));
                (key, Change::Remove { orig, executable })
            }
            Request::Modify {
                path,
                rename,
                edits,
            } => {
                let key = patch_key(root, hidden, &path)?;
                let orig = read_original(root, &key)?;
                let new = apply_edits(&path, orig.clone(), &edits)?;
                let rename = match rename {
                    Some(to) => {
                        ensure_not_link(root, &path)?;
                        let to_key = patch_key(root, hidden, &to)?;
                        ensure!(!root.join(&to_key).exists(), "{to}: already exists");
                        ensure!(taken.insert(to_key.clone()), "{to}: more than one change");
                        Some(to_key)
                    }
                    None => None,
                };
                ensure!(rename.is_some() || orig != new, "{path}: no changes");
                (key, Change::Modify { orig, new, rename })
            }
        };
        ensure!(taken.insert(key.clone()), "{key}: more than one change");
        changes.insert(key, change);
    }
    ensure!(!changes.is_empty(), "no changes");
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
    let none = Hidden {
        patterns: Gitignore::empty(),
        configs: Vec::new(),
    };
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

/// What the user wants done with a proposed patch.
pub enum Choice {
    Apply,
    Save,
    Reject(String),
    /// Write the patch to stdout and finish, as in unattended mode.
    Print,
}

pub fn choose(patch: &str) -> Choice {
    eprintln!("\n{}", clean(patch));
    // With no one to ask, write nothing.
    let Some(answer) = read_answer("Apply? [y]es / [s]ave patchfile only / [N]o: ") else {
        return Choice::Reject("no one was available to confirm it".into());
    };
    match answer.to_lowercase().as_str() {
        "y" => Choice::Apply,
        "s" => Choice::Save,
        _ => Choice::Reject(read_answer("Message to the assistant (optional): ").unwrap_or_default()),
    }
}

/// Build and check a patch, then do what the user chooses. rig is done if the
/// patch was applied or printed.
fn save(env: &mut Env, a: &Value) -> Result<Reply> {
    let root = env.root;
    let subject = clean_subject(str_arg(a, "subject")?);
    ensure!(!subject.is_empty(), "'subject' is empty");
    let changes = plan(root, env.hidden, a)?;
    let model = env.model.replace(char::is_control, "");
    let patch = format!("Subject: {subject}\nOrigin: rig:{model}\n\n{}", render(&changes));
    let result = match (env.choose)(&patch) {
        Choice::Apply => {
            apply(root, env.hidden, &changes).context("could not apply the patch")?;
            eprintln!("Patch applied.");
            return Ok(("Patch applied.".into(), true));
        }
        Choice::Print => {
            // Exact when redirected, but never able to drive a terminal.
            let mut out = io::stdout();
            let shown = if out.is_terminal() { clean(&patch) } else { patch };
            out.write_all(shown.as_bytes())
                .and_then(|()| out.flush())
                .context("could not print the patch")?;
            return Ok(("Patch printed.".into(), true));
        }
        Choice::Save => {
            let name = store(root, &patch)?;
            eprintln!("Patch saved to {name}");
            format!("User saved the patch to {name} without applying it. Files are unchanged.")
        }
        Choice::Reject(why) if why.is_empty() => "User rejected the patch.".into(),
        Choice::Reject(why) => format!("User rejected the patch: {why}"),
    };
    Ok((result, false))
}

/// Format changes as a git-style patch.
fn render(changes: &Changes) -> String {
    let formatter = PatchFormatter::new().suppress_blank_empty(false);
    let mut out = String::new();
    for (path, change) in changes {
        let (mut from, mut to) = (format!("a/{path}"), format!("b/{path}"));
        let mut target = path;
        let (header, orig, new) = match change {
            Change::Create(content) => {
                from = "/dev/null".into();
                ("new file mode 100644\n".to_string(), "", content.as_str())
            }
            Change::Remove { orig, executable } => {
                to = "/dev/null".into();
                let mode = if *executable { "100755" } else { "100644" };
                (format!("deleted file mode {mode}\n"), orig.as_str(), "")
            }
            Change::Modify { orig, new, rename } => {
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
        out.push_str(&formatter.fmt_patch(&patch).to_string());
    }
    out
}

fn create_parent(path: &Path) -> io::Result<()> {
    path.parent().map_or(Ok(()), fs::create_dir_all)
}

fn apply(root: &Path, hidden: &Hidden, changes: &Changes) -> Result<()> {
    // A symlink may have appeared, which would redirect a write.
    let same_place = |path: &str| -> Result<()> {
        ensure!(patch_key(root, hidden, path)? == path, "{path}: now points elsewhere");
        Ok(())
    };
    let vacant = |path: &str| -> Result<()> {
        same_place(path)?;
        ensure!(
            !root.join(path).exists(),
            "{path}: now exists; call save again"
        );
        Ok(())
    };
    // The user may have taken a while, so check every file before writing any.
    for (path, change) in changes {
        let orig = match change {
            Change::Create(_) => {
                vacant(path)?;
                continue;
            }
            Change::Remove { orig, .. } => orig,
            Change::Modify { orig, rename, .. } => {
                if let Some(to) = rename {
                    vacant(to)?;
                }
                orig
            }
        };
        same_place(path)?;
        ensure!(
            fs::read_to_string(root.join(path)).is_ok_and(|now| now == *orig),
            "{path}: changed since the patch was made; call save again"
        );
    }
    for (path, change) in changes {
        let full = root.join(path);
        match change {
            Change::Create(content) => {
                create_parent(&full)?;
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(full)?
                    .write_all(content.as_bytes())?;
            }
            Change::Remove { .. } => fs::remove_file(full)?,
            Change::Modify { orig, new, rename } => {
                let target = match rename {
                    Some(to) => {
                        let target = root.join(to);
                        create_parent(&target)?;
                        fs::rename(full, &target)?;
                        target
                    }
                    None => full,
                };
                // Writing in place keeps the file's permissions.
                if orig != new {
                    fs::write(target, new)?;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use diffy::patch_set::{FileOperation, ParseOptions, PatchSet};
    use std::os::unix::fs::PermissionsExt;

    fn call(
        root: &Path,
        name: &str,
        args: &Value,
        limits: &Limits,
        mut choose: impl FnMut(&str) -> Choice,
    ) -> Reply {
        let mut answers = std::iter::empty();
        let mut env = Env {
            root,
            hidden: &Hidden::default(),
            model: "m",
            limits,
            answers: &mut answers,
            choose: &mut choose,
        };
        run(&mut env, name, args).unwrap()
    }

    fn propose(root: &Path, args: &Value, choose: impl FnMut(&str) -> Choice) -> Reply {
        call(root, "save", args, &Limits::default(), choose)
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
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("f"), "a\n").unwrap();
        fs::write(root.join("g"), "a\n").unwrap();
        for changes in [
            json!([]),
            json!([{"type": "create", "path": "f", "content": ""}]),
            json!([{"type": "remove", "path": "missing"}]),
            json!([{"type": "modify", "path": "f"}]),
            json!([{"type": "modify", "path": "f", "rename": "g"}]),
            json!([{"type": "remove", "path": "f", "content": ""}]),
            json!([{"type": "remove", "path": "f"}, {"type": "remove", "path": "f"}]),
            json!([{"type": "modify", "path": "f", "rename": "h"},
                {"type": "create", "path": "h", "content": ""}]),
        ] {
            let args = json!({"changes": changes});
            assert!(plan(&root, &Hidden::default(), &args).is_err(), "{changes}");
        }
    }

    #[test]
    fn only_unchanged_files_are_written() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("f"), "a\n").unwrap();
        fs::write(root.join("g"), "edited\n").unwrap();
        let change = || modify("a\n", "b\n", None);
        let stale = Changes::from([("f".into(), change()), ("g".into(), change())]);
        let hidden = Hidden::default();
        assert!(apply(&root, &hidden, &stale).is_err());
        assert_eq!(fs::read_to_string(root.join("f")).unwrap(), "a\n");
        let existing = Changes::from([("f".into(), Change::Create("b\n".into()))]);
        assert!(apply(&root, &hidden, &existing).is_err());
        let occupied = Changes::from([("f".into(), modify("a\n", "a\n", Some("g")))]);
        assert!(apply(&root, &hidden, &occupied).is_err());
        let outside = Changes::from([("../x".into(), Change::Create("x\n".into()))]);
        assert!(apply(&root, &hidden, &outside).is_err());
        assert!(patch_key(&root, &hidden, ".git/hooks/pre-commit").is_err());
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
        let patch = render(&changes);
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
    fn read_and_list_report_what_they_show() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("f"), "a\nb\nc\n").unwrap();
        let limits = Limits { output_bytes: 20, ..Limits::default() };
        let run_tool = |name: &str, args: Value| {
            call(&root, name, &args, &limits, |_| unreachable!()).0
        };
        let read = |args: Value| run_tool("read", args);
        assert_eq!(read(json!({"path": "f"})), "    1\ta\n    2\tb\n[lines 1-2 of 3]");
        assert_eq!(
            read(json!({"path": "f", "start": 10})),
            "[no lines in that range; the file has 3]"
        );
        let listed = run_tool("list_tree", json!({"path": "f"}));
        assert_eq!(listed, "f\n");
    }

    #[test]
    fn hidden_files_seem_absent() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join("private")).unwrap();
        for file in ["open", "key.PEM", "private/f", "a.pem"] {
            fs::write(root.join(file), "x\n").unwrap();
        }
        std::os::unix::fs::symlink("key.PEM", root.join("link")).unwrap();
        let patterns = ["*.pem", "./private/", "!a.pem"].map(String::from);
        let hidden = Hidden::new(&patterns).unwrap();
        let limits = Limits::default();
        let run_tool = |name: &str, args: Value| {
            let mut env = Env {
                root: &root,
                hidden: &hidden,
                model: "m",
                limits: &limits,
                answers: &mut std::iter::empty(),
                choose: &mut |_| unreachable!(),
            };
            run(&mut env, name, &args)
                .map(|reply| reply.0)
                .map_err(|e| e.to_string())
        };
        let listed = run_tool("list_tree", json!({})).unwrap();
        assert_eq!(listed, "a.pem\nopen\n");
        let found = run_tool("search", json!({"pattern": "x"})).unwrap();
        assert_eq!(found, "a.pem:1:x\nopen:1:x\n");
        let missing = run_tool("read", json!({"path": "missing"}));
        for path in ["key.PEM", "link", "private", "private/f", "private/none"] {
            let args = json!({"path": path, "pattern": "x"});
            assert_eq!(run_tool("read", args.clone()), missing, "{path}");
            assert_eq!(run_tool("list_tree", args.clone()).unwrap(), "", "{path}");
            assert_eq!(run_tool("search", args).unwrap(), "no matches", "{path}");
            assert!(patch_key(&root, &hidden, path).is_err(), "{path}");
        }
    }

    #[test]
    fn config_files_cannot_be_shown() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::create_dir(root.join("sub")).unwrap();
        for file in ["open", "real.toml", "sub/my.toml"] {
            fs::write(root.join(file), "x\n").unwrap();
        }
        std::os::unix::fs::symlink("real.toml", root.join(".rig.toml")).unwrap();
        std::os::unix::fs::symlink("sub/my.toml", root.join("link")).unwrap();
        fs::hard_link(root.join("sub/my.toml"), root.join("hard")).unwrap();
        let patterns = ["!.rig.toml", "!real.toml", "!my.toml"].map(String::from);
        let mut hidden = Hidden::new(&patterns).unwrap();
        hidden.hide_config("sub/my.toml".into());
        for path in [
            ".rig.toml",
            "sub/.RIG.toml",
            "real.toml",
            "sub/my.toml",
            "link",
            "hard",
        ] {
            assert!(patch_key(&root, &hidden, path).is_err(), "{path}");
        }
        let found: Vec<_> = walk(&root, &hidden, &root)
            .flatten()
            .filter(|e| !e.path().is_dir())
            .map(|e| relative(&root, e.path()))
            .collect();
        assert_eq!(found, ["open"]);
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
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        fs::write(root.join("a b.sh"), "one\ntwo").unwrap();
        fs::set_permissions(root.join("a b.sh"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("gone"), "bye\n").unwrap();
        fs::write(root.join("tool"), "run\n").unwrap();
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
        assert!(!saved.1);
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
        assert_ne!(
            fs::metadata(root.join("a b.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o111,
            0
        );
    }
}
