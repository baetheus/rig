mod perms;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use session::Session;
use std::{collections::HashMap, env, fs,
          io::{self, IsTerminal, Read, Write}};

const HELP: &str = "\
rig - a minimal AI coding harness for Chat Completions APIs

USAGE:
    rig [OPTIONS]                   Start an interactive prompt
    rig chat [OPTIONS] [PROMPT]...  Answer one prompt, then exit
    rig help                        Show this help

COMMANDS:
    chat                   Send the prompt from arguments, stdin or both.
                           With neither, start an interactive prompt.
    help                   Show this help

OPTIONS:
    -m, --model <NAME>     Model to use (overrides LLM_MODEL)
    -u, --base-url <URL>   API base URL (overrides LLM_BASE_URL)
    -h, --help             Show this help
    -V, --version          Show the version

ENVIRONMENT:
    LLM_MODEL              Required unless --model is given
    LLM_BASE_URL           Required unless --base-url is given
    LLM_API_KEY            Optional; set it if your provider needs one
    NO_COLOR               Disable colors and markdown rendering

    LLM_* variables are also read from ./.env if it exists. Flags win,
    then the shell, then .env. A base URL from .env is refused when the API
    key comes from the shell. Tools cannot access .env files.

INTERACTIVE COMMANDS:
    /help                  Show this help
    /exit                  Quit (or press Ctrl-D)

TOOLS (all file access is confined to the current directory):
    search                 Regex search with optional context lines    [rememberable]
    read                   Read a file or a range of lines             [rememberable]
    save                   Propose a patch to apply and/or save        [you choose]
    list_tree              List files                                  [asks every time]
    get_url                Fetch an http(s) URL                        [asks every time]
    clarify                Ask you a list of questions                 [no permission]

    Other than clarify and save, every tool asks first. Answer y (once), N (deny) or,
    for rememberable tools, a (always, until rig exits).

    When several calls need permission, answer y to allow all of them,
    p to pick one by one, or N to deny all. A patch is shown with the chat text
    and description, then you choose: a (apply), s (save patchfile), b (both) or
    r (reject, with an optional message). After a patch is applied, the program
    exits. rig writes no other files.

    If a request to the model times out, rig offers to retry it.

EXAMPLES:
    rig chat \"What is the temperature in Spain?\"
    echo \"What is the temperature in Spain?\" | rig chat
    cat src/main.rs | rig chat explain this file
    LLM_BASE_URL=<url> LLM_API_KEY=<key> LLM_MODEL=<name> rig
    rig -u http://localhost:11434/v1 -m <name>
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
    // .env is read into a map, never into the process environment.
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
            "-V" | "--version" => { println!("rig {}", env!("CARGO_PKG_VERSION")); return Ok(None); }
            "-m" | "--model" => &mut model,
            "-u" | "--base-url" => &mut base,
            _ => return Err(anyhow!("unknown argument '{arg}'")),
        };
        *slot = Some(inline.or_else(|| it.next().cloned())
            .filter(|v| !v.is_empty() && !v.starts_with('-'))
            .ok_or_else(|| anyhow!("{flag} needs a value"))?);
    }

    // An untrusted project must not be able to send your shell's key elsewhere.
    if base.is_none() && shell("LLM_BASE_URL").is_none()
        && file("LLM_BASE_URL").is_some() && shell("LLM_API_KEY").is_some()
    {
        return Err(anyhow!(".env sets LLM_BASE_URL but LLM_API_KEY is from your shell; \
            pass --base-url, or set both in the same place"));
    }
    let base = base.or_else(|| var("LLM_BASE_URL"));
    let model = model.or_else(|| var("LLM_MODEL"));
    let key = var("LLM_API_KEY");
    let mut missing = Vec::new();
    if model.is_none() { missing.push("LLM_MODEL (or --model)"); }
    if base.is_none() { missing.push("LLM_BASE_URL (or --base-url)"); }
    if !missing.is_empty() {
        return Err(anyhow!("missing required environment: {}", missing.join(", ")));
    }
    Ok(Some(Config {
        base: base.unwrap_or_default(),
        key: key.unwrap_or_default(),
        model: model.unwrap_or_default(),
        chat,
        prompt: words.join(" "),
    }))
}

fn report(result: Result<()>) {
    if let Err(e) = result {
        ui::error(&format!("{e:#}"));
    }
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
    let banner = format!("rig: {} via {} in {}\nType /help for help, /exit to quit.",
        ui::clean(&model), ui::clean(&base), root.display());
    let mut session = Session::new(base, key, model, root);

    let piped = !io::stdin().is_terminal();
    if chat {
        if piped {
            let mut input = String::new();
            io::stdin().read_to_string(&mut input)?;
            prompt = format!("{prompt}\n\n{input}");
        }
        let prompt = prompt.trim();
        if !prompt.is_empty() {
            if let Err(e) = session.send(prompt) {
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

    println!("{banner}");

    loop {
        print!("\n> ");
        io::stdout().flush()?;
        let mut input = String::new();
        if io::stdin().read_line(&mut input)? == 0 || input.trim() == "/exit" { break; }
        match input.trim() {
            "" => continue,
            "/help" => { print!("{HELP}"); continue; }
            c if c.starts_with('/') && !c.contains(char::is_whitespace) && c.matches('/').count() == 1 => {
                println!("unknown command {}; try /help", ui::clean(c));
            }
            prompt => report(session.send(prompt)),
        }
    }
    Ok(())
}
