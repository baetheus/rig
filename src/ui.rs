//! Everything shown to the user, and everything asked of them.

use crate::config::Config;
use chrono::{DateTime, Utc};
use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, IsTerminal},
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
    s.replace("\r\n", "\n")
        .chars()
        .map(|c| {
            if hidden(c) {
                c.escape_unicode().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

/// Prompts use stderr, so stdout can be redirected. If stdin is a pipe the
/// answer comes from the terminal, never from the piped text.
/// Returns None when there is no one to answer.
pub fn read_answer(prompt: &str) -> Option<String> {
    eprint!("{prompt}");
    let mut s = String::new();
    let read = if io::stdin().is_terminal() {
        io::stdin().read_line(&mut s)
    } else {
        fs::File::open("/dev/tty").and_then(|tty| io::BufReader::new(tty).read_line(&mut s))
    };
    read.ok().filter(|&n| n > 0).map(|_| s.trim().to_string())
}

/// A lowercased answer to a multiple-choice prompt; empty if unanswered.
pub fn choice(prompt: &str) -> String {
    read_answer(prompt).unwrap_or_default().to_lowercase()
}

/// What the user wants done with a proposed patch.
pub enum Choice {
    Apply,
    Save,
    Reject(String),
    /// Write the patch to stdout and finish, as in unattended mode.
    Print,
}

/// Show a patch and ask what to do with it.
pub fn choose(patch: &str) -> Choice {
    eprintln!("\n{}", clean(patch));
    // With no one to ask, write nothing.
    let Some(answer) = read_answer("Apply? [y]es / [s]ave patchfile only / [N]o: ") else {
        return Choice::Reject("no one was available to confirm it".into());
    };
    match answer.to_lowercase().as_str() {
        "y" => Choice::Apply,
        "s" => Choice::Save,
        _ => {
            Choice::Reject(read_answer("Message to the assistant (optional): ").unwrap_or_default())
        }
    }
}

/// Whoever answers the prompts of a session. Tests script the answers.
pub trait User {
    fn choice(&mut self, prompt: &str) -> String {
        choice(prompt)
    }
    fn ask(&mut self, questions: &[String]) -> Vec<String> {
        ask(questions)
    }
    fn choose(&mut self, patch: &str) -> Choice {
        choose(patch)
    }
}

pub struct Terminal;

impl User for Terminal {}

/// Print what a run starts with.
pub fn start(config: &Config, system: &str, prompt: &str) {
    let mode = if config.mode.unattended {
        "unattended"
    } else {
        "interactive"
    };
    let file = config.file.as_ref().map(|path| path.display().to_string());
    let hidden = config.extra_hidden.join(", ");
    for (name, value) in [
        ("Base URL", Some(config.base_url.as_str())),
        ("Model", Some(config.model.as_str())),
        ("Mode", Some(mode)),
        ("Config", file.as_deref()),
        (
            "Added Hidden Files",
            (!hidden.is_empty()).then_some(hidden.as_str()),
        ),
        ("System Prompt", Some(system)),
        ("Prompt", Some(prompt)),
    ] {
        if let Some(value) = value {
            eprintln!("{name}: {}", clean(value));
        }
    }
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

/// Ask the questions one at a time, then allow changes before the answers are
/// submitted.
pub fn ask(questions: &[String]) -> Vec<String> {
    ask_with(questions, read_answer)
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
    answers
        .into_iter()
        .map(|a| {
            if a.is_empty() {
                "(no answer)".into()
            } else {
                a
            }
        })
        .collect()
}

/// Print the line that starts each response from the model.
pub fn metadata(usage: &Value, round: usize, elapsed: Duration) {
    eprintln!("\n\n{}", header(Utc::now(), usage, round, elapsed));
}

/// Token counts include how many the provider served from its cache.
fn header(now: DateTime<Utc>, usage: &Value, round: usize, elapsed: Duration) -> String {
    let tokens = match usage["prompt_tokens"].as_u64() {
        Some(input) => {
            let cached = usage["prompt_tokens_details"]["cached_tokens"]
                .as_u64()
                .or(usage["prompt_cache_hit_tokens"].as_u64())
                .unwrap_or(0);
            let output = usage["completion_tokens"].as_u64().unwrap_or(0);
            format!("{input} in ({cached} cached), {output} out")
        }
        None => "not reported".into(),
    };
    format!(
        "[{} UTC | round {round} | {:.1}s | tokens: {tokens}]",
        now.format("%Y-%m-%d %H:%M:%S"),
        elapsed.as_secs_f64(),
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

pub fn api_error(code: u16, body: &str, max_chars: usize) -> String {
    let json: Value = serde_json::from_str(body).unwrap_or_default();
    let detail = json["error"]["message"]
        .as_str()
        .or(json["error"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.trim().chars().take(max_chars).collect());
    let hint = match code {
        401 | 403 => "\nhint: check the API key",
        404 => "\nhint: check the base URL and model name",
        429 => "\nhint: rate limited or out of credit; try again later",
        500.. => "\nhint: the provider failed; try again",
        _ => "",
    };
    format!("HTTP {code}: {detail}{hint}")
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let usage = serde_json::json!({"prompt_tokens": 10, "completion_tokens": 2});
        assert_eq!(
            header(now, &usage, 3, Duration::from_millis(1500)),
            "[2024-02-29 01:01:01 UTC | round 3 | 1.5s | tokens: 10 in (0 cached), 2 out]"
        );
        assert!(header(now, &Value::Null, 1, Duration::ZERO).ends_with("tokens: not reported]"));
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
    }
}
