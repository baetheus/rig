//! Everything shown to the user, and everything asked of them.

use crate::{
    config::{Config, DEFAULT_PAGER},
    net::{self, Traffic},
};
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, IsTerminal, Write},
    os::fd::AsFd,
    process::{Command, Stdio},
    time::Duration,
};

/// Make control and text-direction characters visible, so untrusted text can't
/// drive the terminal or hide what a patch contains.
pub fn clean(s: &str) -> String {
    let hidden = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(
                c,
                '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'
            )
    };
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\r' && chars.peek() == Some(&'\n') {
            chars.next();
            out.push('\n');
        } else if hidden(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// What the user wants done with a proposed patch.
pub enum Choice {
    Apply,
    Save,
    Reject(String),
    /// Write the patch to stdout and finish, as in unattended mode.
    Print,
}

/// A terminal and, when stdin is piped, one persistent buffered /dev/tty.
pub struct Terminal {
    tty: Option<io::BufReader<fs::File>>,
}

impl Terminal {
    pub fn new() -> Self {
        let tty = if io::stdin().is_terminal() {
            None
        } else {
            fs::File::open("/dev/tty").ok().map(io::BufReader::new)
        };
        Self { tty }
    }

    /// Prompts use stderr. Returns None when there is no one to answer.
    fn read_answer(&mut self, prompt: &str) -> Option<String> {
        eprint!("{prompt}");
        let mut s = String::new();
        let read = if io::stdin().is_terminal() {
            io::stdin().read_line(&mut s)
        } else {
            self.tty.as_mut()?.read_line(&mut s)
        };
        read.ok().filter(|&n| n > 0).map(|_| s.trim().to_string())
    }
}

impl Default for Terminal {
    fn default() -> Self {
        Self::new()
    }
}

/// Send a cleaned patch to a shell pager, with its output on stderr so stdout
/// remains reserved for the final response or unattended patch.
fn page(pager: &str, patch: &str) -> Result<()> {
    let output = io::stderr()
        .as_fd()
        .try_clone_to_owned()
        .context("could not duplicate stderr for the pager")?;
    let mut child = Command::new("sh")
        .arg("-c")
        .arg(pager)
        .stdin(Stdio::piped())
        .stdout(Stdio::from(output))
        .spawn()
        .with_context(|| format!("could not start pager {pager:?}"))?;
    let mut input = child.stdin.take().context("pager stdin was not captured")?;
    let written = input.write_all(clean(patch).as_bytes());
    drop(input);
    let status = child.wait().context("could not wait for the pager")?;
    match written {
        Err(error) if error.kind() != io::ErrorKind::BrokenPipe => {
            return Err(error).context("could not send the patch to the pager");
        }
        _ => {}
    }
    ensure!(status.success(), "pager exited with {status}");
    Ok(())
}

/// View first, then allow viewing again without rebuilding the patch.
fn choose_patch(mut read: impl FnMut(&str) -> Option<String>, mut view: impl FnMut()) -> Choice {
    view();
    loop {
        let Some(answer) = read("Apply? [y]es / [s]ave patchfile only / [v]iew / [N]o: ") else {
            return Choice::Reject("no one was available to confirm it".into());
        };
        match answer.trim().to_lowercase().as_str() {
            "y" => return Choice::Apply,
            "s" => return Choice::Save,
            "v" => view(),
            "n" | "" => {
                return Choice::Reject(
                    read("Message to the assistant (optional): ").unwrap_or_default(),
                );
            }
            _ => eprintln!("Enter y, s, v or N."),
        }
    }
}

/// Whoever answers the prompts of a session. Tests script the answers.
pub trait User {
    fn choice(&mut self, prompt: &str) -> String;
    fn ask(&mut self, questions: &[String]) -> Vec<String>;
    fn choose(&mut self, patch: &str, pager: &str) -> Choice;
}

impl User for Terminal {
    fn choice(&mut self, prompt: &str) -> String {
        self.read_answer(prompt).unwrap_or_default().to_lowercase()
    }

    fn ask(&mut self, questions: &[String]) -> Vec<String> {
        ask_with(questions, |prompt| self.read_answer(prompt))
    }

    fn choose(&mut self, patch: &str, pager: &str) -> Choice {
        let pager = if pager.trim().is_empty() {
            DEFAULT_PAGER
        } else {
            pager
        };
        choose_patch(
            |prompt| self.read_answer(prompt),
            || {
                if let Err(error) = page(pager, patch) {
                    warning(&format!(
                        "pager error: {error:#}; showing the patch directly instead"
                    ));
                    eprintln!("\n{}", clean(patch));
                }
            },
        )
    }
}

/// Print what a run starts with.
pub fn start(config: &Config, system: &str, prompt: &str) {
    let show = |name: &str, value: &str| eprintln!("{name}: {}", clean(value));
    show("Base URL", &config.base_url);
    show("Model", &config.model);
    show(
        "Mode",
        if config.mode.unattended {
            "unattended"
        } else {
            "interactive"
        },
    );
    if let Some(path) = &config.file {
        show("Config", &path.display().to_string());
    }
    if !config.extra_hidden.is_empty() {
        show("Added Hidden Files", &config.extra_hidden.join(", "));
    }
    show("System Prompt", system);
    show("Prompt", prompt);
}

/// Print an HTTP request or response.
pub fn http(first_line: &str, headers: &[(&str, &[u8])], body: &[u8]) {
    eprintln!("\n{}", http_message(first_line, headers, body));
}

/// JSON bodies are indented. All of it is cleaned, as the server is untrusted.
fn http_message(first_line: &str, headers: &[(&str, &[u8])], body: &[u8]) -> String {
    let mut out = format!("{first_line}\n");
    for (name, value) in headers {
        out += &format!("{name}: {}\n", String::from_utf8_lossy(value));
    }
    let body = match serde_json::from_slice::<Value>(body) {
        Ok(json) => format!("{json:#}"),
        Err(_) => String::from_utf8_lossy(body).into_owned(),
    };
    clean(&format!("{out}\n{body}"))
}

/// Print a count line, then the numbered items. Prints nothing if there are none.
pub fn group(items: &[String], one: &str, many: &str) {
    if items.is_empty() {
        return;
    }
    let what = if items.len() == 1 { one } else { many };
    eprintln!("\n{} {what}:", items.len());
    for (n, item) in items.iter().enumerate() {
        eprintln!("  {}. {item}", n + 1);
    }
}

/// Format failed calls like the permission groups, with explanations indented
/// beneath the original call summaries.
fn tool_failure_text(failures: &[(String, String)]) -> String {
    if failures.is_empty() {
        return String::new();
    }
    let label = if failures.len() == 1 {
        "tool call"
    } else {
        "tool calls"
    };
    let mut lines = vec![format!("{} {label} failed:", failures.len())];
    for (n, (call, description)) in failures.iter().enumerate() {
        let call = clean(call).replace('\n', " ");
        lines.push(format!("  {}. {call}", n + 1));
        lines.extend(
            clean(description)
                .lines()
                .map(|line| format!("     {line}")),
        );
    }
    lines.join("\n")
}

/// Report all failures after the step's calls have finished.
pub fn tool_failures(failures: &[(String, String)]) {
    if !failures.is_empty() {
        eprintln!("\n{}", tool_failure_text(failures));
    }
}

fn ask_with(questions: &[String], mut read: impl FnMut(&str) -> Option<String>) -> Vec<String> {
    if questions.is_empty() {
        return Vec::new();
    }
    let total = questions.len();
    let line = |n: usize| format!("{}. {}", n + 1, clean(&questions[n]).replace('\n', " "));
    let what = if total == 1 {
        "question has"
    } else {
        "questions have"
    };
    eprintln!("\n{total} {what} been asked:");
    let mut answers = vec![String::new(); total];
    let mut todo: Vec<usize> = (0..total).collect();
    'answering: loop {
        for &n in &todo {
            eprintln!("  {}", line(n));
            answers[n] = read("> ").unwrap_or_default();
        }
        eprintln!("\nYour answers:");
        for (n, answer) in answers.iter().enumerate() {
            eprintln!("  {}\n     {}", line(n), clean(answer));
        }
        loop {
            let choice =
                read("Enter to submit, or a number to change an answer: ").unwrap_or_default();
            if choice.is_empty() {
                break 'answering;
            }
            match choice.parse::<usize>() {
                Ok(n) if (1..=total).contains(&n) => {
                    todo = vec![n - 1];
                    break;
                }
                _ => eprintln!("enter a number from 1 to {total}"),
            }
        }
    }
    for answer in &mut answers {
        if answer.is_empty() {
            *answer = "(no answer)".into();
        }
    }
    answers
}

/// Changes in a patch that was applied, saved or printed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PatchTotals {
    pub lines_added: usize,
    pub lines_removed: usize,
    pub files_added: usize,
    pub files_changed: usize,
    pub files_removed: usize,
}

/// Running token counts for a session.
#[derive(Default, Clone, Copy)]
pub struct TokenTotals {
    input: u64,
    cached: u64,
    output: u64,
}

impl TokenTotals {
    fn add(&mut self, step: TokenTotals) {
        self.input += step.input;
        self.cached += step.cached;
        self.output += step.output;
    }

    fn from_usage(usage: &Value) -> Option<Self> {
        let input = usage["prompt_tokens"].as_u64()?;
        let cached = usage["prompt_tokens_details"]["cached_tokens"]
            .as_u64()
            .or(usage["prompt_cache_hit_tokens"].as_u64())
            .unwrap_or(0);
        let output = usage["completion_tokens"].as_u64().unwrap_or(0);
        Some(Self {
            input,
            cached,
            output,
        })
    }
}

/// Print the line that starts each response from the model, updating `totals`.
pub fn metadata(usage: &Value, round: usize, elapsed: Duration, totals: &mut TokenTotals) {
    eprintln!("\n\n{}", header(Utc::now(), usage, round, elapsed, totals));
}

fn format_duration(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    if total < 60 {
        format!("{total}s")
    } else if total < 3600 {
        format!("{}m{}s", total / 60, total % 60)
    } else {
        format!("{}h{}m{}s", total / 3600, (total % 3600) / 60, total % 60)
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn footer_text(
    elapsed: Duration,
    steps: usize,
    tokens: TokenTotals,
    api: Traffic,
    tools: Traffic,
    patch: Option<PatchTotals>,
) -> String {
    let label = if steps == 1 { "step" } else { "steps" };
    let mut out = format!(
        "Session took {} for {steps} {label}\n\
         Tokens Used: {} in, {} out, {} cached\n\
         API Data: {} out, {} in\n\
         Tool Data: {} out, {} in",
        format_duration(elapsed),
        tokens.input,
        tokens.output,
        tokens.cached,
        format_bytes(api.sent),
        format_bytes(api.received),
        format_bytes(tools.sent),
        format_bytes(tools.received),
    );
    if let Some(patch) = patch {
        out.push_str(&format!(
            "\nPatched Lines: {} added, {} removed\nPatched Files: {} added, {} changed, {} removed",
            patch.lines_added,
            patch.lines_removed,
            patch.files_added,
            patch.files_changed,
            patch.files_removed,
        ));
    }
    out
}

/// Print final accounting without contaminating a response or patch on stdout.
pub fn footer(
    elapsed: Duration,
    steps: usize,
    tokens: TokenTotals,
    api: Traffic,
    tools: Traffic,
    patch: Option<PatchTotals>,
) {
    eprintln!(
        "\n{}",
        footer_text(elapsed, steps, tokens, api, tools, patch)
    );
}

/// Format the response header and add any reported usage to `totals`.
/// Cached token counts are only shown when non-zero.
fn header(
    now: DateTime<Utc>,
    usage: &Value,
    round: usize,
    elapsed: Duration,
    totals: &mut TokenTotals,
) -> String {
    let step = TokenTotals::from_usage(usage);
    if let Some(step) = step {
        totals.add(step);
    }
    let count = |value: Option<u64>, total: u64| match value {
        Some(n) => format!("{n}/{total}"),
        None => format!("-/{total}"),
    };
    let input = count(step.map(|s| s.input), totals.input);
    let output = count(step.map(|s| s.output), totals.output);
    let cached = if totals.cached > 0 {
        format!(" ({} cached)", count(step.map(|s| s.cached), totals.cached))
    } else {
        String::new()
    };
    format!(
        "[{} UTC | Step {round} in {} | {input} in{cached} {output} out]",
        now.format("%Y-%m-%d %H:%M:%S"),
        format_duration(elapsed),
    )
}

pub fn warning(message: &str) {
    eprintln!("warning: {}", clean(message));
}

pub fn error(message: &str) {
    let message = clean(message).replace('\n', "\n  ");
    eprintln!("error: {message}");
}

/// Show the model's text as written, without surrounding blank lines, so the
/// spacing around it stays the same.
pub fn response(text: &str) {
    println!("{}", clean(text).trim_start_matches('\n').trim_end());
}

/// Intermediate model text never contaminates redirected stdout.
pub fn commentary(text: &str) {
    eprintln!("{}", clean(text).trim_start_matches('\n').trim_end());
}

/// Print a patch exactly when redirected, but sanitize it on a terminal.
pub fn print_patch(patch: &str) -> io::Result<()> {
    let mut out = io::stdout();
    if out.is_terminal() {
        out.write_all(clean(patch).as_bytes())?;
    } else {
        out.write_all(patch.as_bytes())?;
    }
    out.flush()
}

pub fn status(message: &str) {
    eprintln!("{}", clean(message));
}

pub fn progress(current: usize, total: usize, item: &str) {
    eprintln!("\n[{current}/{total}] {item}");
}

pub fn api_error(code: u16, body: &str, max_chars: usize) -> String {
    let json: Value = serde_json::from_str(body).unwrap_or_default();
    let detail = json["error"]["message"]
        .as_str()
        .or(json["error"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.to_string());
    let detail: String = detail.trim().chars().take(max_chars).collect();
    let action = match code {
        401 | 403 => "Check the API key and its access to the requested model.",
        408 => "The request timed out; retrying may help.",
        404 => "Check the base URL and model name.",
        429 => "The request was rate limited or the account may be out of credit; try again later.",
        500.. => "The provider failed to process the request; retrying may help.",
        _ => "Check the request and provider configuration.",
    };
    let mut message = format!(
        "The API server was reached, but it returned HTTP {}. {action}",
        net::status(code)
    );
    if !detail.is_empty() {
        message.push_str(&format!(" Server response: {detail}"));
    }
    message
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_failures_form_an_indented_group() {
        let failures = vec![
            (
                "read \"missing\"".into(),
                "The file at 'missing' returned ENOENT because it does not exist.".into(),
            ),
            (
                "get_url \"https://example.com/missing\"".into(),
                "The URL was reached, but the HTTP server returned 404 (Not Found).\nCheck the URL."
                    .into(),
            ),
        ];
        assert_eq!(
            tool_failure_text(&failures),
            concat!(
                "2 tool calls failed:\n",
                "  1. read \"missing\"\n",
                "     The file at 'missing' returned ENOENT because it does not exist.\n",
                "  2. get_url \"https://example.com/missing\"\n",
                "     The URL was reached, but the HTTP server returned 404 (Not Found).\n",
                "     Check the URL."
            )
        );
        assert!(tool_failure_text(&failures[..1]).starts_with("1 tool call failed:"));
        assert!(tool_failure_text(&[]).is_empty());
    }

    #[test]
    fn api_errors_explain_the_status_and_next_step() {
        let body = r#"{"error":{"message":"model missing"}}"#;
        assert_eq!(
            api_error(404, body, 500),
            "The API server was reached, but it returned HTTP 404 (Not Found). \
             Check the base URL and model name. Server response: model missing"
        );
        let auth = api_error(401, "", 500);
        assert!(auth.contains("401 (Unauthorized)"));
        assert!(auth.contains("Check the API key"));
    }

    #[test]
    fn patches_can_be_viewed_again_before_deciding() {
        let mut answers = ["v", "invalid", "v", "s"].into_iter();
        let mut views = 0;
        let choice = choose_patch(|_| answers.next().map(str::to_string), || views += 1);
        assert!(matches!(choice, Choice::Save));
        assert_eq!(views, 3);

        let mut answers = ["", "change it"].into_iter();
        let choice = choose_patch(|_| answers.next().map(str::to_string), || {});
        let Choice::Reject(message) = choice else {
            panic!("empty answer did not reject the patch");
        };
        assert_eq!(message, "change it");
    }

    #[test]
    fn custom_pagers_receive_a_clean_patch_on_stdin() {
        let tmp = tempfile::tempdir().unwrap();
        let output = tmp.path().join("patch");
        let pager = format!("cat > {}", output.display());
        page(&pager, "a\x1b\r\nb").unwrap();
        assert_eq!(fs::read_to_string(output).unwrap(), "a\\u{1b}\nb");
        assert!(page("exit 7", "patch").is_err());
    }

    #[test]
    fn answers_can_be_changed() {
        let questions = ["a?".to_string(), "b?".to_string()];
        let mut input = ["one", "", "9", "2", "two", ""].into_iter();
        let out = ask_with(&questions, |_| input.next().map(str::to_string));
        assert_eq!(out, ["one", "two"]);
        assert_eq!(
            ask_with(&questions, |_| None),
            ["(no answer)", "(no answer)"]
        );
    }

    #[test]
    fn response_header() {
        let now = DateTime::from_timestamp(19_782 * 86_400 + 3_661, 0).unwrap();
        let mut totals = TokenTotals::default();
        assert_eq!(
            header(now, &Value::Null, 1, Duration::ZERO, &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 1 in 0s | -/0 in -/0 out]"
        );

        let usage = serde_json::json!({"prompt_tokens": 10, "completion_tokens": 2});
        assert_eq!(
            header(now, &usage, 2, Duration::from_millis(1500), &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 2 in 1s | 10/10 in 2/2 out]"
        );

        let usage = serde_json::json!({
            "prompt_tokens": 20,
            "prompt_tokens_details": {"cached_tokens": 5},
            "completion_tokens": 8
        });
        assert_eq!(
            header(now, &usage, 3, Duration::from_secs(502), &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 3 in 8m22s | 20/30 in (5/5 cached) 8/10 out]"
        );

        let usage = serde_json::json!({"prompt_tokens": 15, "completion_tokens": 4});
        assert_eq!(
            header(now, &usage, 4, Duration::from_secs(3723), &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 4 in 1h2m3s | 15/45 in (0/5 cached) 4/14 out]"
        );

        let usage = serde_json::json!({
            "prompt_tokens": 5,
            "prompt_cache_hit_tokens": 3,
            "completion_tokens": 1
        });
        assert_eq!(
            header(now, &usage, 5, Duration::from_secs(482), &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 5 in 8m2s | 5/50 in (3/8 cached) 1/15 out]"
        );

        assert_eq!(
            header(now, &Value::Null, 6, Duration::from_secs(45), &mut totals),
            "[2024-02-29 01:01:01 UTC | Step 6 in 45s | -/50 in (-/8 cached) -/15 out]"
        );
    }

    #[test]
    fn session_footer() {
        let tokens = TokenTotals {
            input: 50,
            cached: 8,
            output: 15,
        };
        let api = Traffic {
            sent: 1536,
            received: 2048,
        };
        let tools = Traffic {
            sent: 0,
            received: 3072,
        };
        let patch = PatchTotals {
            lines_added: 4,
            lines_removed: 2,
            files_added: 1,
            files_changed: 2,
            files_removed: 0,
        };
        assert_eq!(
            footer_text(Duration::from_secs(65), 2, tokens, api, tools, Some(patch),),
            "Session took 1m5s for 2 steps\n\
             Tokens Used: 50 in, 15 out, 8 cached\n\
             API Data: 1.5 KiB out, 2.0 KiB in\n\
             Tool Data: 0 B out, 3.0 KiB in\n\
             Patched Lines: 4 added, 2 removed\n\
             Patched Files: 1 added, 2 changed, 0 removed"
        );
        assert!(footer_text(
            Duration::ZERO,
            1,
            TokenTotals::default(),
            Traffic::default(),
            Traffic::default(),
            None,
        )
        .starts_with("Session took 0s for 1 step"));
    }

    #[test]
    fn http_messages() {
        let headers: [(&str, &[u8]); 1] = [("a", b"b")];
        assert_eq!(
            http_message("> x", &headers, b"{\"k\":1}"),
            "> x\na: b\n\n{\n  \"k\": 1\n}"
        );
        assert_eq!(http_message("< x", &[], b"\x1b"), "< x\n\n\\u{1b}");
    }

    #[test]
    fn hidden_characters_are_shown() {
        assert_eq!(clean("a\x1b\u{202e}\r\n"), "a\\u{1b}\\u{202e}\n");
        assert_eq!(clean("a\r\rb\n"), "a\\u{d}\\u{d}b\n");
    }
}
