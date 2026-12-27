//! The tool registry and the tools. To add a tool, write its arguments struct,
//! schema and methods, then add it to `Call` and `TOOLS`.

mod save;

use crate::{
    config::Limits,
    net,
    paths::{locate, relative, resolve, walk, Hidden},
    ui::{Choice, PatchTotals},
};
use anyhow::{ensure, Context, Result};
use grep_regex::RegexMatcher;
use grep_searcher::{BinaryDetection, Searcher, SearcherBuilder, Sink, SinkContext, SinkMatch};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    fs, io,
    path::{Component, Path, PathBuf},
};

/// How a tool's calls are permitted.
#[derive(Clone, Copy, PartialEq)]
pub enum Gate {
    /// A yes lasts for the same target. Allowed in unattended mode.
    Once,
    /// Every call needs a yes. Denied in unattended mode.
    Always,
    /// No permission prompt.
    Free,
}

impl Gate {
    /// For the help.
    pub fn label(self) -> &'static str {
        match self {
            Gate::Once => "asks once",
            Gate::Always => "asks every time",
            Gate::Free => "no prompt",
        }
    }
}

/// A tool's description, parameters and required parameters.
type Schema = (&'static str, Value, &'static [&'static str]);

pub struct Tool {
    pub name: &'static str,
    pub help: &'static str,
    pub gate: Gate,
    /// Whether it is offered in unattended mode.
    unattended: bool,
    schema: fn() -> Schema,
}

pub const TOOLS: &[Tool] = &[
    Tool {
        name: "search",
        help: "Regex search with optional context lines",
        gate: Gate::Once,
        unattended: true,
        schema: search_schema,
    },
    Tool {
        name: "list_tree",
        help: "List files",
        gate: Gate::Once,
        unattended: true,
        schema: list_tree_schema,
    },
    Tool {
        name: "read",
        help: "Read a file or a range of lines",
        gate: Gate::Once,
        unattended: true,
        schema: read_schema,
    },
    Tool {
        name: "get_url",
        help: "Fetch an http(s) URL",
        gate: Gate::Always,
        unattended: false,
        schema: get_url_schema,
    },
    Tool {
        name: "ask",
        help: "Ask you a list of questions",
        gate: Gate::Free,
        unattended: false,
        schema: ask_schema,
    },
    Tool {
        name: "save",
        help: "Propose a patch; you choose what to do",
        gate: Gate::Free,
        unattended: true,
        schema: save::schema,
    },
];

/// Concrete dispatch avoids allocation and vtable lookup for every call.
enum Call {
    Search(Search),
    ListTree(ListTree),
    Read(ReadFile),
    GetUrl(GetUrl),
    Ask(Ask),
    Save(save::Save),
}

impl Call {
    fn parse(tool: &Tool, args: Value) -> Result<Self> {
        Ok(match tool.name {
            "search" => Self::Search(serde_json::from_value(args).context("invalid arguments")?),
            "list_tree" => {
                Self::ListTree(serde_json::from_value(args).context("invalid arguments")?)
            }
            "read" => Self::Read(serde_json::from_value(args).context("invalid arguments")?),
            "get_url" => Self::GetUrl(serde_json::from_value(args).context("invalid arguments")?),
            "ask" => Self::Ask(serde_json::from_value(args).context("invalid arguments")?),
            "save" => Self::Save(serde_json::from_value(args).context("invalid arguments")?),
            _ => unreachable!("tool registry and dispatch disagree"),
        })
    }

    fn check(&self, limits: &Limits) -> Result<()> {
        match self {
            Self::GetUrl(call) => call.check(limits),
            Self::Ask(call) => call.check(limits),
            _ => Ok(()),
        }
    }

    fn target(&self) -> Option<(Option<&str>, &str)> {
        match self {
            Self::Search(call) => call.target(),
            Self::ListTree(call) => call.target(),
            Self::Read(call) => call.target(),
            _ => None,
        }
    }

    fn summary(&self) -> String {
        match self {
            Self::Search(call) => call.summary(),
            Self::ListTree(call) => call.summary(),
            Self::Read(call) => call.summary(),
            Self::GetUrl(call) => call.summary(),
            Self::Ask(_) | Self::Save(_) => String::new(),
        }
    }

    fn questions(&self) -> &[String] {
        match self {
            Self::Ask(call) => call.questions(),
            _ => &[],
        }
    }

    fn run(&self, env: &mut Env) -> Result<Reply> {
        match self {
            Self::Search(call) => call.run(env),
            Self::ListTree(call) => call.run(env),
            Self::Read(call) => call.run(env),
            Self::GetUrl(call) => call.run(env),
            Self::Ask(call) => call.run(env),
            Self::Save(call) => call.run(env),
        }
    }
}

/// A call to a known tool with valid arguments.
pub struct Parsed {
    pub tool: &'static Tool,
    call: Call,
}

impl Parsed {
    pub fn new(name: &str, arguments: &str, unattended: bool, limits: &Limits) -> Result<Self> {
        let tool = TOOLS
            .iter()
            .find(|t| t.name == name && (t.unattended || !unattended))
            .with_context(|| format!("unknown tool '{name}'"))?;
        let call = Call::parse(tool, serde_json::from_str(arguments)?)?;
        call.check(limits)?;
        Ok(Self { tool, call })
    }

    /// What a yes covers. None for calls that need approval every time.
    pub fn target(&self) -> Option<(&'static str, Option<String>, PathBuf)> {
        if self.tool.gate != Gate::Once {
            return None;
        }
        let (pattern, path) = self.call.target()?;
        // "./a" and "a" are the same file.
        let path = Path::new(path)
            .components()
            .filter(|&c| c != Component::CurDir)
            .collect();
        Some((self.tool.name, pattern.map(String::from), path))
    }

    pub fn summary(&self) -> String {
        format!("{} {}", self.tool.name, self.call.summary())
    }

    pub fn questions(&self) -> &[String] {
        self.call.questions()
    }

    pub fn run(&self, env: &mut Env) -> Result<Reply> {
        self.call.run(env)
    }
}

/// The tools offered to the model. No one can be asked in unattended mode.
pub fn schema(unattended: bool) -> Value {
    TOOLS
        .iter()
        .filter(|t| t.unattended || !unattended)
        .map(|t| {
            let (description, properties, required) = (t.schema)();
            json!({"type": "function", "function": {
                "name": t.name, "description": description,
                "parameters": {"type": "object", "properties": properties, "required": required}}})
        })
        .collect()
}

/// What tool calls work with.
pub struct Env<'a> {
    pub root: &'a Path,
    pub hidden: &'a Hidden,
    pub model: &'a str,
    pub limits: &'a Limits,
    /// Shared by all URL fetches in this session.
    pub agent: &'a ureq::Agent,
    /// The user's answers to all `ask` questions, in order.
    pub answers: &'a mut dyn Iterator<Item = String>,
    /// Asks what to do with a proposed patch.
    pub choose: &'a mut dyn FnMut(&str) -> Choice,
    /// Body traffic from tools such as `get_url`.
    pub traffic: &'a mut net::Traffic,
    /// Set when a patch is applied, saved or printed.
    pub patch: &'a mut Option<PatchTotals>,
}

/// The result for the model, and whether rig is done.
pub type Reply = (String, bool);

// ---------------------------------------------------------------------------
// Shared helpers
// ---------------------------------------------------------------------------

fn string_type() -> Value {
    json!({"type": "string"})
}

fn count_type() -> Value {
    json!({"type": "integer", "minimum": 0})
}

fn dot() -> String {
    ".".into()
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

// ---------------------------------------------------------------------------
// search
// ---------------------------------------------------------------------------

fn search_schema() -> Schema {
    let (s, n) = (string_type(), count_type());
    (
        "Regex search of files, respecting .gitignore",
        json!({"pattern": s, "path": s, "before": n, "after": n}),
        &["pattern"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Search {
    pattern: String,
    #[serde(default = "dot")]
    path: String,
    before: Option<u64>,
    after: Option<u64>,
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

impl Search {
    fn target(&self) -> Option<(Option<&str>, &str)> {
        Some((Some(&self.pattern), &self.path))
    }

    fn summary(&self) -> String {
        let mut s = format!("{:?} in {:?}", self.pattern, self.path);
        if let Some(n) = self.before {
            s += &format!(" -B{n}");
        }
        if let Some(n) = self.after {
            s += &format!(" -A{n}");
        }
        s
    }

    fn run(&self, env: &mut Env) -> Result<Reply> {
        let limits = env.limits;
        let matcher = RegexMatcher::new_line_matcher(&self.pattern)?;
        let context = |lines: Option<u64>| {
            let lines = lines.unwrap_or(0);
            lines.min(limits.search_context_lines as u64) as usize
        };
        let mut searcher = SearcherBuilder::new()
            .before_context(context(self.before))
            .after_context(context(self.after))
            .binary_detection(BinaryDetection::quit(0))
            .build();
        let mut out = String::new();
        let dir = locate(env.root, env.hidden, &self.path)?;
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
}

// ---------------------------------------------------------------------------
// list_tree
// ---------------------------------------------------------------------------

fn list_tree_schema() -> Schema {
    (
        "List files, respecting .gitignore",
        json!({"path": string_type()}),
        &[],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ListTree {
    #[serde(default = "dot")]
    path: String,
}

impl ListTree {
    fn target(&self) -> Option<(Option<&str>, &str)> {
        Some((None, &self.path))
    }

    fn summary(&self) -> String {
        format!("{:?}", self.path)
    }

    fn run(&self, env: &mut Env) -> Result<Reply> {
        // Leave out the directory itself, but not a file that was asked for.
        let dir = locate(env.root, env.hidden, &self.path)?;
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
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

fn read_schema() -> Schema {
    let (s, n) = (string_type(), count_type());
    (
        "Read a file with line numbers; start/end are 1-based, inclusive",
        json!({"path": s, "start": n, "end": n}),
        &["path"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadFile {
    path: String,
    start: Option<u64>,
    end: Option<u64>,
}

impl ReadFile {
    fn target(&self) -> Option<(Option<&str>, &str)> {
        Some((None, &self.path))
    }

    fn summary(&self) -> String {
        let mut s = format!("{:?}", self.path);
        if self.start.is_some() || self.end.is_some() {
            let end = self.end.map_or("end".into(), |n| n.to_string());
            s += &format!(" lines {}-{end}", self.start.unwrap_or(1));
        }
        s
    }

    fn run(&self, env: &mut Env) -> Result<Reply> {
        let limits = env.limits;
        let path = resolve(env.root, env.hidden, &self.path)?;
        let meta = fs::metadata(&path)?;
        ensure!(
            meta.is_file() && meta.len() < limits.read_file_bytes as u64,
            "not a regular file under {} bytes",
            limits.read_file_bytes
        );
        let text = fs::read_to_string(path)?;
        let total = text.lines().count();
        let start = usize::try_from(self.start.unwrap_or(1).max(1)).unwrap_or(usize::MAX);
        let end = (self
            .end
            .map_or(total, |e| usize::try_from(e).unwrap_or(usize::MAX)))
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
}

// ---------------------------------------------------------------------------
// get_url
// ---------------------------------------------------------------------------

fn get_url_schema() -> Schema {
    ("HTTP GET a URL", json!({"url": string_type()}), &["url"])
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct GetUrl {
    url: String,
}

impl GetUrl {
    fn check(&self, _: &Limits) -> Result<()> {
        ensure!(
            self.url
                .get(..7)
                .is_some_and(|s| s.eq_ignore_ascii_case("http://"))
                || self
                    .url
                    .get(..8)
                    .is_some_and(|s| s.eq_ignore_ascii_case("https://")),
            "http(s) only"
        );
        Ok(())
    }

    fn summary(&self) -> String {
        let warning = if net::is_local(&self.url) {
            "  [WARNING: local network address]"
        } else {
            ""
        };
        format!("{:?}{warning}", self.url)
    }

    fn run(&self, env: &mut Env) -> Result<Reply> {
        let limits = env.limits;
        // No redirects: the user approved this URL, not wherever it points.
        let mut res = env.agent.get(&self.url).call()?;
        if res.status().is_redirection() {
            let location = res.headers().get("location").and_then(|v| v.to_str().ok());
            let out = format!("redirect to {}", location.unwrap_or("?"));
            return Ok((out, false));
        }
        let mut buf = Vec::new();
        let read = net::read_capped(res.body_mut().as_reader(), limits.output_bytes, &mut buf);
        env.traffic.add_received(buf.len());
        read?;
        let out = cap(
            String::from_utf8_lossy(&buf).into_owned(),
            limits.output_bytes,
        );
        Ok((out, false))
    }
}

// ---------------------------------------------------------------------------
// ask
// ---------------------------------------------------------------------------

fn ask_schema() -> Schema {
    (
        "Ask the user questions and get their answers. Put every open question in one call",
        json!({"questions": {"type": "array", "items": string_type()}}),
        &["questions"],
    )
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ask {
    questions: Vec<String>,
}

impl Ask {
    fn check(&self, limits: &Limits) -> Result<()> {
        let max = limits.questions;
        ensure!(
            (1..=max).contains(&self.questions.len()),
            "ask 1 to {max} questions"
        );
        Ok(())
    }

    fn questions(&self) -> &[String] {
        &self.questions
    }

    /// The user has already answered, so pair each question with its answer.
    fn run(&self, env: &mut Env) -> Result<Reply> {
        let pairs: Vec<String> = self
            .questions
            .iter()
            .zip(&mut *env.answers)
            .map(|(q, a)| format!("Q: {q}\nA: {a}"))
            .collect();
        Ok((pairs.join("\n\n"), false))
    }
}

#[cfg(test)]
pub mod testing {
    use super::*;
    use std::time::Duration;

    /// A directory holding these files. It is removed when the guard drops.
    pub fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        for (name, text) in files {
            let path = root.join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(path, text).unwrap();
        }
        (tmp, root)
    }

    pub fn call(
        root: &Path,
        hidden: &Hidden,
        limits: &Limits,
        name: &str,
        args: &Value,
        mut choose: impl FnMut(&str) -> Choice,
    ) -> Result<Reply> {
        let mut answers = std::iter::empty();
        let mut traffic = net::Traffic::default();
        let mut patch = None;
        let agent = net::agent(
            net::Timeouts {
                global: Some(Duration::from_secs(limits.url_timeout_secs as u64)),
                ..net::Timeouts::default()
            },
            true,
        );
        let mut env = Env {
            root,
            hidden,
            model: "m",
            limits,
            agent: &agent,
            answers: &mut answers,
            choose: &mut choose,
            traffic: &mut traffic,
            patch: &mut patch,
        };
        Parsed::new(name, &args.to_string(), false, limits)?.run(&mut env)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        testing::{call, project},
        *,
    };

    /// The output of a tool that proposes no patch, or its error.
    fn output(
        root: &Path,
        hidden: &Hidden,
        limits: &Limits,
        name: &str,
        args: Value,
    ) -> Result<String, String> {
        call(root, hidden, limits, name, &args, |_| unreachable!())
            .map(|reply| reply.0)
            .map_err(|e| e.to_string())
    }

    #[test]
    fn read_and_list_report_what_they_show() {
        let (_tmp, root) = project(&[("f", "a\nb\nc\n")]);
        let limits = Limits {
            output_bytes: 20,
            ..Limits::default()
        };
        let hidden = Hidden::default();
        let run = |name: &str, args: Value| output(&root, &hidden, &limits, name, args).unwrap();
        assert_eq!(
            run("read", json!({"path": "f"})),
            "    1\ta\n    2\tb\n[lines 1-2 of 3]"
        );
        assert_eq!(
            run("read", json!({"path": "f", "start": 10})),
            "[no lines in that range; the file has 3]"
        );
        assert_eq!(run("list_tree", json!({"path": "f"})), "f\n");
    }

    #[test]
    fn bad_arguments_are_refused() {
        let limits = Limits::default();
        for (name, args) in [
            ("read", r#"{"path": "f", "start": "5"}"#),
            ("read", r#"{"path": "f", "extra": 1}"#),
            ("read", "{}"),
            ("get_url", r#"{"url": "file:///etc/passwd"}"#),
            ("ask", r#"{"questions": []}"#),
        ] {
            let parsed = Parsed::new(name, args, false, &limits);
            assert!(parsed.is_err(), "{name} {args}");
        }
        assert!(Parsed::new(
            "get_url",
            r#"{"url":"HTTPS://example.com"}"#,
            false,
            &limits,
        )
        .is_ok());
    }
}
