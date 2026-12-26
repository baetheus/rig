mod limits;
mod perms;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use clap::{builder::NonEmptyStringValueParser, Parser};
use limits::Limits;
use session::Session;
use std::{env, fs, io::{self, IsTerminal, Read, Write}};

const CONFIG: &str = ".rig.toml";

const HELP: &str = "\
rig - a minimal AI coding harness for Chat Completions APIs

USAGE:
    rig [OPTIONS] [PROMPT]...

    Answers the prompt from arguments, stdin or both, then exits. With neither,
    starts an interactive prompt. Options go before the prompt; use -- if the
    prompt starts with a dash.

OPTIONS:
    -m, --model <NAME>     Model to use
    -u, --base-url <URL>   API base URL
    -k, --api-key <KEY>    API key, if your provider needs one (visible in
                           shell history and process listings)
        --no-color         Disable colors and markdown rendering
        --limit <KEY=VALUE>
                           Change a limit; repeat or separate with commas,
                           as in --limit rounds=80,read_lines=1000
    -h, --help             Show this help
    -V, --version          Show the version

CONFIGURATION:
    Options are also read from ./.rig.toml if it exists. Flags win.

        model = \"<name>\"       Required unless --model is given
        base_url = \"<url>\"     Required unless --base-url is given
        api_key = \"<key>\"      Optional
        no_color = true        Optional

        [limits]               Optional; must come after the keys above
        rounds = 80

LIMITS (defaults):
    rounds=40                  Tool-calling rounds per prompt
    output_bytes=40000         Output per search, read, list_tree or get_url
    read_lines=400             Lines per read
    read_line_chars=500        Characters per line in read
    read_file_bytes=5000000    read refuses files of this size or larger
    list_entries=1000          Entries per list_tree
    search_context_lines=20    Lines before or after each search match
    search_line_chars=300      Characters per line in search
    url_timeout_secs=30        get_url timeout
    connect_timeout_secs=30    API connection timeout
    response_timeout_secs=600  API timeout without data
    questions=20               Questions per clarify call
    error_chars=500            Characters shown of an unrecognized API error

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
    p to pick one by one, or N to deny all. A patch is shown with the chat text,
    then you choose: a (apply), s (save patchfile), b (both) or r (reject, with
    an optional message). After a patch is applied, the program exits. rig writes
    no other files.

    If a request to the model times out, rig offers to retry it.

EXAMPLES:
    rig \"What is the temperature in Spain?\"
    echo \"What is the temperature in Spain?\" | rig
    cat src/main.rs | rig explain this file
    rig -u <url> -k <key> -m <name>
    rig -u http://localhost:11434/v1 -m <name>
";

struct Config { base: String, key: String, model: String, prompt: String, limits: Limits }

#[derive(Parser)]
#[command(name = "rig", version, override_help = HELP, args_override_self = true)]
struct Cli {
    #[arg(short, long, value_parser = NonEmptyStringValueParser::new())]
    model: Option<String>,
    #[arg(short = 'u', long, value_parser = NonEmptyStringValueParser::new())]
    base_url: Option<String>,
    #[arg(short = 'k', long, value_parser = NonEmptyStringValueParser::new())]
    api_key: Option<String>,
    #[arg(long)]
    no_color: bool,
    #[arg(long = "limit", value_name = "KEY=VALUE", value_delimiter = ',', value_parser = parse_limit)]
    limits: Vec<(String, u64)>,
    /// The first word starts the prompt, and everything after it belongs to it.
    #[arg(trailing_var_arg = true)]
    prompt: Vec<String>,
}

fn parse_limit(text: &str) -> Result<(String, u64), String> {
    let (name, value) = text.split_once('=')
        .ok_or("expected key=value, separated by commas without spaces")?;
    let (name, value) = (name.trim(), value.trim());
    let value = value.parse().map_err(|_| format!("limit {name} needs a whole number"))?;
    Limits::default().set(name, value).map_err(|e| e.to_string())?;
    Ok((name.to_string(), value))
}

/// Options from either the flags or the config file.
#[derive(Default)]
struct Settings {
    model: Option<String>,
    base: Option<String>,
    key: Option<String>,
    no_color: bool,
    /// Applied in order, so later entries win.
    limits: Vec<(String, u64)>,
}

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
            "limits" => {
                let limits = value.as_table()
                    .ok_or_else(|| anyhow!("{name} in {CONFIG} must be a table"))?;
                for (key, value) in limits {
                    let number = value.as_integer().and_then(|n| u64::try_from(n).ok())
                        .ok_or_else(|| anyhow!("limit {key} in {CONFIG} must be a positive integer"))?;
                    Limits::default().set(key, number)
                        .map_err(|e| anyhow!("{e} in {CONFIG}"))?;
                    settings.limits.push((key.clone(), number));
                }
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
        limits: file.limits.into_iter().chain(flags.limits).collect(),
    })
}

fn configure(cli: Cli) -> Result<Config> {
    if cli.no_color {
        ui::disable_color();
    }
    let prompt = cli.prompt.join(" ");
    let flags = Settings {
        model: cli.model,
        base: cli.base_url,
        key: cli.api_key,
        no_color: cli.no_color,
        limits: cli.limits,
    };

    let file = match fs::read_to_string(CONFIG) {
        Ok(text) => parse_config(&text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
        Err(e) => return Err(anyhow!("could not read {CONFIG}: {e}")),
    };
    let Settings { model, base, key, no_color, limits: overrides } = merge(flags, file)?;
    let mut limits = Limits::default();
    for (name, value) in overrides {
        limits.set(&name, value)?;
    }
    if no_color {
        ui::disable_color();
    }
    let mut missing = Vec::new();
    if model.is_none() { missing.push("model (or --model)"); }
    if base.is_none() { missing.push("base_url (or --base-url)"); }
    if !missing.is_empty() {
        return Err(anyhow!("missing required options: {}", missing.join(", ")));
    }
    Ok(Config {
        base: base.unwrap_or_default(),
        key: key.unwrap_or_default(),
        model: model.unwrap_or_default(),
        prompt,
        limits,
    })
}

fn report(result: Result<()>) {
    if let Err(e) = result {
        ui::error(&format!("{e:#}"));
    }
}

fn main() -> Result<()> {
    // clap exits by itself for --help, --version and bad arguments.
    let Config { base, key, model, mut prompt, limits } = match configure(Cli::parse()) {
        Ok(config) => config,
        Err(e) => {
            ui::error(&e.to_string());
            eprintln!("\n{HELP}");
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let banner = format!("rig: {} via {} in {}\nType /help for help, /exit to quit.",
        ui::clean(&model), ui::clean(&base), root.display());
    let mut session = Session::new(base, key, model, root, limits);

    let piped = !io::stdin().is_terminal();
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

    #[test]
    fn limit_flags_win_over_the_file() {
        let cli = Cli::try_parse_from(
            ["rig", "--limit", "rounds=2, questions=3", "--limit=read_lines=4", "say", "--limit"],
        ).unwrap();
        assert_eq!(cli.prompt, ["say", "--limit"]);
        let file = parse_config("[limits]\nrounds = 9\nlist_entries = 5").unwrap();
        let flags = Settings { limits: cli.limits, ..Settings::default() };
        let mut limits = Limits::default();
        for (name, value) in merge(flags, file).unwrap().limits {
            limits.set(&name, value).unwrap();
        }
        assert_eq!((limits.rounds, limits.questions), (2, 3));
        assert_eq!((limits.read_lines, limits.list_entries), (4, 5));
        for bad in ["rounds=0", "nope=1", "rounds", "rounds=1,"] {
            assert!(Cli::try_parse_from(["rig", "--limit", bad]).is_err(), "{bad}");
        }
        assert!(parse_config("[limits]\nrounds = -1").is_err());
    }
}
