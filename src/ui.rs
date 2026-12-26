use serde_json::Value;
use std::{
    fs,
    io::{self, BufRead, IsTerminal},
    sync::atomic::{AtomicBool, Ordering},
};

static NO_COLOR: AtomicBool = AtomicBool::new(false);

/// Turn off colors and markdown rendering.
pub fn disable_color() {
    NO_COLOR.store(true, Ordering::Relaxed);
}

/// Make control and text-direction characters visible, so untrusted text can't
/// drive the terminal or hide what a patch contains.
pub fn clean(s: &str) -> String {
    let hidden = |c: char| {
        (c.is_control() && c != '\n' && c != '\t')
            || matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
    };
    s.replace("\r\n", "\n")
        .chars()
        .map(|c| if hidden(c) { c.escape_unicode().to_string() } else { c.to_string() })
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
pub fn ask(prompt: &str) -> String {
    read_answer(prompt).unwrap_or_default().to_lowercase()
}

/// Show every question, take answers one at a time, then allow changes before
/// they are submitted.
pub fn clarify(questions: &[String]) -> Vec<String> {
    clarify_with(questions, read_answer)
}

fn clarify_with(questions: &[String], mut read: impl FnMut(&str) -> Option<String>) -> Vec<String> {
    if questions.is_empty() {
        return Vec::new();
    }
    let total = questions.len();
    let line = |n: usize| format!("{}. {}", n + 1, clean(&questions[n]).replace('\n', " "));
    eprintln!("\n{}", bold(&format!("The assistant has {total} question(s):")));
    for n in 0..total {
        eprintln!("  {}", line(n));
    }
    let mut answers = vec![String::new(); total];
    let mut todo: Vec<usize> = (0..total).collect();
    'answering: loop {
        for &n in &todo {
            eprintln!("\n{}", bold(&line(n)));
            answers[n] = read("> ").unwrap_or_default();
        }
        eprintln!("\n{}", bold("Your answers:"));
        for (n, answer) in answers.iter().enumerate() {
            eprintln!("  {}\n     {}", line(n), clean(answer));
        }
        loop {
            let choice = read("Enter to submit, or a number to change an answer: ").unwrap_or_default();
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
    answers.into_iter().map(|a| if a.is_empty() { "(no answer)".into() } else { a }).collect()
}

/// Report token counts, including how many the provider served from its cache.
pub fn usage(usage: &Value) {
    let Some(input) = usage["prompt_tokens"].as_u64() else { return };
    let cached = usage["prompt_tokens_details"]["cached_tokens"].as_u64()
        .or(usage["prompt_cache_hit_tokens"].as_u64())
        .unwrap_or(0);
    let output = usage["completion_tokens"].as_u64().unwrap_or(0);
    eprintln!("{}", dim(&format!("  tokens: {input} in ({cached} cached), {output} out")));
}

fn color(tty: bool) -> bool {
    tty && !NO_COLOR.load(Ordering::Relaxed)
}

fn paint(code: &str, text: &str) -> String {
    if color(io::stderr().is_terminal()) { format!("\x1b[{code}m{text}\x1b[0m") } else { text.into() }
}

pub fn dim(text: &str) -> String { paint("2", text) }
pub fn bold(text: &str) -> String { paint("1", text) }

pub fn error(message: &str) {
    let message = clean(message).replace('\n', "\n  ");
    eprintln!("{} {message}", paint("1;31", "error:"));
}

/// Render markdown on a terminal; leave it untouched when redirected.
pub fn response(text: &str) {
    let text = clean(text);
    if color(io::stdout().is_terminal()) {
        println!();
        termimad::print_text(&text);
    } else {
        println!("{text}");
    }
}

pub fn api_error(code: u16, body: &str, max_chars: usize) -> String {
    let json: Value = serde_json::from_str(body).unwrap_or_default();
    let detail = json["error"]["message"].as_str().or(json["error"].as_str())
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

/// One line per call. {:?} escapes newlines and control characters, so
/// arguments can't forge extra lines in an approval prompt.
pub fn summary(tool: &str, args: &Value) -> String {
    let get = |k: &str| args[k].as_str().unwrap_or(".");
    let num = |k: &str| args[k].as_u64();
    let detail = match tool {
        "search" => {
            let mut s = format!("{:?} in {:?}", get("pattern"), get("path"));
            if let Some(n) = num("before") { s += &format!(" -B{n}"); }
            if let Some(n) = num("after") { s += &format!(" -A{n}"); }
            s
        }
        "read" => {
            let mut s = format!("{:?}", get("path"));
            if num("start").is_some() || num("end").is_some() {
                let end = num("end").map_or("end".into(), |n| n.to_string());
                s += &format!(" lines {}-{end}", num("start").unwrap_or(1));
            }
            s
        }
        "list_tree" => format!("{:?}", get("path")),
        "get_url" => format!("{:?}", get("url")),
        _ => String::new(),
    };
    format!("{tool} {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_can_be_changed() {
        let questions = ["a?".to_string(), "b?".to_string()];
        let mut input = ["one", "", "9", "2", "two", ""].into_iter();
        let out = clarify_with(&questions, |_| input.next().map(str::to_string));
        assert_eq!(out, ["one", "two"]);
        assert_eq!(clarify_with(&questions, |_| None), ["(no answer)", "(no answer)"]);
    }

    #[test]
    fn hidden_characters_are_shown() {
        assert_eq!(clean("a\x1b\u{202e}\r\n"), "a\\u{1b}\\u{202e}\n");
    }
}
