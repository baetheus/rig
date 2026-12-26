mod perms;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use perms::Perms;
use serde_json::{json, Value};
use std::{collections::HashMap, env, fs, path::Path,
          io::{self, BufRead, IsTerminal, Read, Write}};

/// Strip terminal control sequences from untrusted text.
pub fn clean(s: &str) -> String {
    s.chars().filter(|&c| !c.is_control() || c == '\n' || c == '\t').collect()
}

/// Prompts use stderr, so stdout can be redirected. If stdin is a pipe the
/// answer comes from the terminal, never from the piped text.
pub fn ask(prompt: &str) -> String {
    eprint!("{prompt}");
    let mut s = String::new();
    if io::stdin().is_terminal() {
        io::stdin().read_line(&mut s).ok();
    } else if let Ok(tty) = fs::File::open("/dev/tty") {
        io::BufReader::new(tty).read_line(&mut s).ok();
    }
    s.trim().to_lowercase()
}

const HELP: &str = "\
harness - a minimal AI coding harness for OpenAI-compatible APIs

USAGE:
    harness [OPTIONS]                   Start an interactive session
    harness chat [OPTIONS] [PROMPT]...  Answer one prompt, then exit
    harness help                        Show this help

COMMANDS:
    chat                   Send the prompt from arguments, stdin or both.
                           With neither, start an interactive session.
    help                   Show this help

OPTIONS:
    -m, --model <NAME>     Model to use (overrides OPENAI_MODEL)
    -u, --base-url <URL>   API base URL (overrides OPENAI_BASE_URL)
    -h, --help             Show this help
    -V, --version          Show the version

ENVIRONMENT:
    OPENAI_MODEL           Required unless --model is given
    OPENAI_API_KEY         Required for the default API; optional otherwise
    OPENAI_BASE_URL        Default: https://api.openai.com/v1
    HOME                   Required; permissions are saved beneath it
    NO_COLOR               Disable colors and markdown rendering

    OPENAI_* variables are also read from ./.env if it exists. Flags win,
    then the shell, then .env. A base URL from .env is refused when the API
    key comes from the shell. Tools cannot access .env files.

SESSION COMMANDS:
    /help                  Show this help
    /exit                  Quit (or press Ctrl-D)

TOOLS (all file access is confined to the current directory):
    search                 Regex search with optional context lines    [savable]
    read                   Read a file or a range of lines             [savable]
    check_patch            Build a patchfile in .harness/              [savable]
    list_tree              List files                                  [asks every time]
    get_url                Fetch an http(s) URL                        [asks every time]
    offer_patch            Check a patchfile, then offer to apply it   [asks every time]

    Every tool asks first. Answer y (once), N (deny) or, for savable
    tools, a (always, for this directory). Saved grants are stored in
    ~/.config/harness/perms.json.

    When several calls need permission, answer y to allow all of them,
    p to pick one by one, or N to deny all. Applying a patch is always
    confirmed separately.

EXAMPLES:
    harness chat \"What is the temperature in Spain?\"
    echo \"What is the temperature in Spain?\" | harness chat
    cat src/main.rs | harness chat explain this file
    OPENAI_API_KEY=sk-... OPENAI_MODEL=<name> harness
    harness -u http://localhost:11434/v1 -m <name>
";

struct Config { base: String, key: String, model: String, chat: bool, prompt: String }

/// KEY=value lines, optionally quoted or prefixed with `export`. No ${VAR}
/// expansion: a project file must not be able to read your shell's secrets.
fn parse_env(text: &str) -> HashMap<String, String> {
    text.lines().filter_map(|line| {
        let line = line.trim();
        if line.starts_with('#') { return None; }
        let (key, value) = line.strip_prefix("export ").unwrap_or(line).split_once('=')?;
        let value = value.trim();
        let quoted = ['"', '\''].into_iter()
            .find_map(|q| value.strip_prefix(q)?.split_once(q).map(|(inner, _)| inner));
        let value = quoted.unwrap_or_else(|| value.split(" #").next().unwrap_or("").trim_end());
        Some((key.trim().to_string(), value.to_string()))
    }).collect()
}

/// Returns None when the arguments only asked for information.
fn configure(args: &[String]) -> Result<Option<Config>> {
    // .env is read into a map, never into the process, so it can't override HOME.
    let dotenv = match fs::read_to_string(".env") {
        Ok(text) => parse_env(&text),
        Err(e) if e.kind() == io::ErrorKind::NotFound => HashMap::new(),
        Err(e) => return Err(anyhow!("could not read .env: {e}")),
    };
    let shell = |name: &str| env::var(name).ok().filter(|v| !v.trim().is_empty());
    let file = |name: &str| dotenv.get(name).cloned().filter(|v| !v.trim().is_empty());
    let var = |name: &str| shell(name).or_else(|| file(name));
    let (mut model, mut base) = (None, None);
    let (mut chat, mut words) = (false, Vec::new());
    let mut it = args.iter();
    while let Some(arg) = it.next() {
        // After `chat`, the first non-flag (or `--`) starts the prompt.
        if chat && (arg == "--" || !arg.starts_with('-')) {
            if arg != "--" { words.push(arg.clone()); }
            words.extend(it.by_ref().cloned());
            break;
        }
        if arg == "chat" && !chat { chat = true; continue; }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let slot = match flag {
            "help" | "-h" | "--help" => { print!("{HELP}"); return Ok(None); }
            "-V" | "--version" => { println!("harness {}", env!("CARGO_PKG_VERSION")); return Ok(None); }
            "-m" | "--model" => &mut model,
            "-u" | "--base-url" => &mut base,
            _ => return Err(anyhow!("unknown argument '{arg}'")),
        };
        *slot = Some(inline.or_else(|| it.next().cloned())
            .filter(|v| !v.is_empty() && !v.starts_with('-'))
            .ok_or_else(|| anyhow!("{flag} needs a value"))?);
    }

    // An untrusted project must not be able to send your shell's key elsewhere.
    if base.is_none() && shell("OPENAI_BASE_URL").is_none()
        && file("OPENAI_BASE_URL").is_some() && shell("OPENAI_API_KEY").is_some()
    {
        return Err(anyhow!(".env sets OPENAI_BASE_URL but OPENAI_API_KEY is from your shell; \
            pass --base-url, or set both in the same place"));
    }
    let base = base.or_else(|| var("OPENAI_BASE_URL"));
    let model = model.or_else(|| var("OPENAI_MODEL"));
    let key = var("OPENAI_API_KEY");
    let mut missing = Vec::new();
    if model.is_none() { missing.push("OPENAI_MODEL (or --model)"); }
    if key.is_none() && base.is_none() { missing.push("OPENAI_API_KEY"); }
    if shell("HOME").is_none() { missing.push("HOME"); }
    if !missing.is_empty() {
        return Err(anyhow!("missing required environment: {}", missing.join(", ")));
    }
    Ok(Some(Config {
        base: base.unwrap_or_else(|| "https://api.openai.com/v1".into()),
        key: key.unwrap_or_default(),
        model: model.unwrap_or_default(),
        chat,
        prompt: words.join(" "),
    }))
}

fn main() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    let Config { base, key, model, chat, mut prompt } = match configure(&args) {
        Ok(Some(config)) => config,
        Ok(None) => return Ok(()),
        Err(e) => {
            ui::error(&e.to_string());
            eprintln!("\n{HELP}");
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let mut perms = Perms::load(&root)?;
    let mut history = vec![json!({"role": "system", "content":
        "You are a coding assistant. Paths are relative to the project root. \
         To change files, call check_patch, then offer_patch with the returned patchfile. \
         Each round of tool calls costs the user a review, so request every call you can \
         in a single response: for example, read all relevant files at once and put all \
         edits in one check_patch. Only wait when a call needs an earlier result, as \
         offer_patch needs check_patch."})];

    let piped = !io::stdin().is_terminal();
    if chat {
        if piped {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input)?;
            prompt = format!("{prompt}\n\n{input}");
        }
        let prompt = prompt.trim();
        if !prompt.is_empty() {
            history.push(json!({"role": "user", "content": prompt}));
            if let Err(e) = turn(&base, &key, &model, &root, &mut perms, &mut history) {
                ui::error(&format!("{e:#}"));
                std::process::exit(1);
            }
            return Ok(());
        }
        if piped {
            ui::error("empty prompt");
            std::process::exit(2);
        }
    }

    println!("harness: {} via {} in {}\nType /help for help, /exit to quit.",
        clean(&model), clean(&base), root.display());

    loop {
        print!("\n> ");
        io::stdout().flush()?;
        let mut input = String::new();
        if io::stdin().read_line(&mut input)? == 0 || input.trim() == "/exit" { break; }
        match input.trim() {
            "" => continue,
            "/help" => { print!("{HELP}"); continue; }
            c if c.starts_with('/') && !c.contains(char::is_whitespace) && c.matches('/').count() == 1 => {
                println!("unknown command {}; try /help", clean(c));
                continue;
            }
            _ => {}
        }
        let start = history.len();
        history.push(json!({"role": "user", "content": input.trim()}));
        if let Err(e) = turn(&base, &key, &model, &root, &mut perms, &mut history) {
            ui::error(&format!("{e:#}"));
            history.truncate(start);
        }
    }
    Ok(())
}

fn turn(base: &str, key: &str, model: &str, root: &Path, perms: &mut Perms, history: &mut Vec<Value>) -> Result<()> {
    for _ in 0..40 {
        let mut req = ureq::post(&format!("{}/chat/completions", base.trim_end_matches('/')));
        if !key.is_empty() { req = req.set("Authorization", &format!("Bearer {key}")); }
        let body = json!({"model": model, "messages": history, "tools": tools::schema()});
        let res: Value = match req.send_json(body) {
            Ok(r) => r.into_json().map_err(|e| anyhow!("the server sent invalid JSON: {e}"))?,
            Err(ureq::Error::Status(code, r)) => {
                return Err(anyhow!(ui::api_error(code, &r.into_string().unwrap_or_default())))
            }
            Err(e) => return Err(anyhow!("request to {base} failed: {e}")),
        };
        let msg = res["choices"][0]["message"].clone();
        if !msg.is_object() { return Err(anyhow!("unexpected response: {res}")); }
        if let Some(text) = msg["content"].as_str().filter(|t| !t.trim().is_empty()) {
            ui::response(text);
        }
        history.push(msg.clone());
        let Some(calls) = msg["tool_calls"].as_array().filter(|c| !c.is_empty()) else { return Ok(()) };

        // Reject malformed calls first, so the user is only asked about real ones.
        let parsed: Vec<Result<(&str, Value)>> = calls.iter().map(|call| {
            let name = call["function"]["name"].as_str().unwrap_or("");
            if !tools::NAMES.contains(&name) { return Err(anyhow!("unknown tool '{name}'")); }
            let args = call["function"]["arguments"].as_str().unwrap_or("{}");
            Ok((name, serde_json::from_str(args)?))
        }).collect();
        let requests: Vec<(&str, String)> = parsed.iter().flatten()
            .map(|(name, args)| (*name, ui::summary(name, args))).collect();
        let mut decisions = perms.approve(&requests)?.into_iter();

        for (call, parsed) in calls.iter().zip(parsed) {
            let out = parsed.and_then(|(name, args)| {
                if !decisions.next().unwrap_or(false) { return Ok("Permission denied by user.".into()); }
                tools::run(root, name, &args)
            }).unwrap_or_else(|e| {
                ui::error(&format!("tool failed: {e:#}"));
                format!("error: {e:#}")
            });
            history.push(json!({"role": "tool", "tool_call_id": call["id"], "content": out}));
        }
    }
    Err(anyhow!("tool call limit reached"))
}
