use crate::clean;
use serde_json::Value;
use std::{env, io::{self, IsTerminal}};

fn color(tty: bool) -> bool {
    tty && env::var_os("NO_COLOR").is_none()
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

pub fn api_error(code: u16, body: &str) -> String {
    let json: Value = serde_json::from_str(body).unwrap_or_default();
    let detail = json["error"]["message"].as_str().or(json["error"].as_str())
        .map(str::to_string)
        .unwrap_or_else(|| body.trim().chars().take(500).collect());
    let hint = match code {
        401 | 403 => "\nhint: check OPENAI_API_KEY",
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
        "offer_patch" => format!("{:?}", get("patchfile")),
        "check_patch" => {
            let edits = args["edits"].as_array().map(Vec::as_slice).unwrap_or_default();
            let mut paths: Vec<_> = edits.iter().filter_map(|e| e["path"].as_str()).collect();
            paths.sort();
            paths.dedup();
            format!("{} edit(s) to {paths:?}", edits.len())
        }
        _ => String::new(),
    };
    format!("{tool} {detail}")
}
