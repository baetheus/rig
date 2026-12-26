mod perms;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use session::Session;
use std::{env, fs, io::{self, IsTerminal, Read, Write}};

const CONFIG: &str = ".rig.toml";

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
    -m, --model <NAME>     Model to use
    -u, --base-url <URL>   API base URL
    -k, --api-key <KEY>    API key, if your provider needs one (visible in
                           shell history and process listings)
        --no-color         Disable colors and markdown rendering
    -h, --help             Show this help
    -V, --version          Show the version

CONFIGURATION:
    Options are also read from ./.rig.toml if it exists. Flags win.

        model = \"<name>\"       Required unless --model is given
        base_url = \"<url>\"     Required unless --base-url is given
        api_key = \"<key>\"      Optional
        no_color = true        Optional

    A base_url from .rig.toml is refused when the API key comes from
    --api-key. Tools cannot access .rig.toml or .env files.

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
    rig -u <url> -k <key> -m <name>
    rig -u http://localhost:11434/v1 -m <name>
";

struct Config { base: String, key: String, model: String, chat: bool, prompt: String }

/// Options from either the flags or the config file.
#[derive(Default)]
struct Settings { model: Option<String>, base: Option<String>, key: Option<String>, no_color: bool }

fn parse_config(text: &str) -> Result<Settings> {
    // Only the message: the full error quotes the line, which may hold the key.
    let table: toml::Table = toml::from_str(text)
        .map_err(|e| anyhow!("invalid {CONFIG}: {}", e.message()))?;
    let mut settings = Settings::default();
    for (name, value) in table {
        let slot = match name.as_str() {
            "model" => &mut settings.model,
            "base_url" => &mut settings.base,
            "api_key" => &mut settings.key,
            "no_color" => {
                settings.no_color = value.as_bool()
                    .ok_or_else(|| anyhow!("{name} in {CONFIG} must be true or false"))?;
                continue;
            }
            _ => return Err(anyhow!("unknown key '{name}' in {CONFIG}")),
        };
        let text = value.as_str()
            .ok_or_else(|| anyhow!("{name} in {CONFIG} must be a string"))?;
        *slot = Some(text.to_string()).filter(|v| !v.trim().is_empty());
    }
    Ok(settings)
}

/// Flags take priority over the config file.
fn merge(flags: Settings, file: Settings) -> Result<Settings> {
    // An untrusted project must not be able to send your key elsewhere.
    if flags.key.is_some() && flags.base.is_none() && file.base.is_some() {
        return Err(anyhow!("{CONFIG} sets base_url but the API key is from --api-key; \
            pass --base-url, or set api_key in {CONFIG}"));
    }
    Ok(Settings {
        model: flags.model.or(file.model),
        base: flags.base.or(file.base),
        key: flags.key.or(file.key),
        no_color: flags.no_color || file.no_color,
    })
}

/// Returns None when the arguments only asked for information.
fn configure(args: &[String]) -> Result<Option<Config>> {
    let mut flags = Settings::default();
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
        if arg == "--no-color" {
            flags.no_color = true;
            ui::disable_color();
            continue;
        }
        let (flag, inline) = match arg.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (arg.as_str(), None),
        };
        let slot = match flag {
            "help" | "-h" | "--help" => { print!("{HELP}"); return Ok(None); }
            "-V" | "--version" => { println!("rig {}", env!("CARGO_PKG_VERSION")); return Ok(None); }
            "-m" | "--model" => &mut flags.model,
            "-u" | "--base-url" => &mut flags.base,
            "-k" | "--api-key" => &mut flags.key,
            _ => return Err(anyhow!("unknown argument '{arg}'")),
        };
        *slot = Some(inline.or_else(|| it.next().cloned())
            .filter(|v| !v.is_empty() && !v.starts_with('-'))
            .ok_or_else(|| anyhow!("{flag} needs a value"))?);
    }

    let file = match fs::read_to_string(CONFIG) {
        Ok(text) => parse_config(&text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
        Err(e) => return Err(anyhow!("could not read {CONFIG}: {e}")),
    };
    let Settings { model, base, key, no_color } = merge(flags, file)?;
    if no_color {
        ui::disable_color();
    }
    let mut missing = Vec::new();
    if model.is_none() { missing.push("model (or --model)"); }
    if base.is_none() { missing.push("base_url (or --base-url)"); }
    if !missing.is_empty() {
        return Err(anyhow!("missing required options: {}", missing.join(", ")));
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_win_and_keys_stay_put() {
        let file = || parse_config("model = 'a'\nbase_url = 'b'\napi_key = 'c'").unwrap();
        let flags = Settings { model: Some("m".into()), ..Settings::default() };
        let merged = merge(flags, file()).unwrap();
        assert_eq!(merged.model.as_deref(), Some("m"));
        assert_eq!(merged.key.as_deref(), Some("c"));
        let flags = Settings { key: Some("k".into()), ..Settings::default() };
        assert!(merge(flags, file()).is_err());
        assert!(parse_config("modle = 'a'").is_err());
        assert!(parse_config("no_color = 'yes'").is_err());
    }
}
