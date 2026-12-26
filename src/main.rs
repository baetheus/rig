mod limits;
mod perms;
mod session;
mod tools;
mod ui;

use anyhow::{anyhow, Result};
use clap::{builder::NonEmptyStringValueParser, Args, Parser};
use limits::Limits;
use serde::{Deserialize, Deserializer};
use session::Session;
use std::{collections::BTreeMap, env, fs, io::{self, IsTerminal, Read, Write}};

const CONFIG: &str = ".rig.toml";

/// The help text up to the table of limits.
const USAGE: &str = "\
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
        --limit <KEY=VALUE>
                           Change a limit; repeat or separate with commas,
                           as in --limit rounds=80,read_lines=1000
    -U, --unattended       Run without asking anything (see UNATTENDED MODE)
    -h, --help             Show this help
    -V, --version          Show the version

CONFIGURATION:
    Options are also read from ./.rig.toml if it exists. Flags win.

        model = \"<name>\"       Required unless --model is given
        base_url = \"<url>\"     Required unless --base-url is given
        api_key = \"<key>\"      Optional
        system_prompt = \"..\"   Optional; replaces the built-in system prompt

        [limits]               Optional; must come after the keys above
        rounds = 80

LIMITS (defaults):
";

/// The help text after the table of limits.
const NOTES: &str = "
    A base_url from .rig.toml is refused when the API key comes from
    --api-key. Tools cannot access .rig.toml or .env files.

INTERACTIVE COMMANDS:
    /help                  Show this help
    /exit                  Quit (or press Ctrl-D)

TOOLS (all file access is confined to the current directory):
    search                 Regex search with optional context lines    [asks once]
    read                   Read a file or a range of lines             [asks once]
    save                   Propose a patch to apply and/or save        [you choose]
    list_tree              List files                                  [asks once]
    get_url                Fetch an http(s) URL                        [asks every time]
    ask                    Ask you a list of questions                 [no permission]

    Other than ask and save, every tool asks first. Answer y or N (deny). A y for
    search, read or list_tree lasts until rig exits, for the same target only:
    the file for read, the path for list_tree, and the pattern and path for
    search. get_url needs a y for every call.

    When several calls need permission, answer y to allow all of them,
    p to pick one by one, or N to deny all. Calls already allowed are noted.
    Each response starts with its UTC time, prompt and round numbers, elapsed
    time and token counts. A patch is shown with the chat text,
    then you choose: y (apply), s (save patchfile without applying) or N (reject,
    with an optional message). After a patch is applied, the program exits. rig
    writes no other files.

    If a request to the model times out, or gets HTTP 429 or 5xx, rig offers to
    retry it. At the rounds limit, rig asks whether to continue.

UNATTENDED MODE (-U, --unattended; needs a prompt):
    search, read and list_tree are allowed, get_url is denied and ask is not
    offered. The first patch is printed to stdout and rig exits, without
    applying it or writing any file. Chat text that comes with tool calls goes
    to stderr. Failed requests are not retried, and the rounds limit ends the
    run with an error.

EXAMPLES:
    rig --unattended \"Fix the typos\" > fix.patch
    rig \"Where is the config parsed?\"
    cat build.log | rig \"why did this fail?\"
    rig \"Summarize this project\" > summary.md
    cat src/main.rs | rig explain this file
    rig -u <url> -k <key> -m <name>
    rig -u http://localhost:11434/v1 -m <name>
";

fn help() -> String {
    let limits: String = Limits::TABLE
        .iter()
        .map(|(name, default, text)| format!("    {:<27}{text}\n", format!("{name}={default}")))
        .collect();
    format!("{USAGE}{limits}{NOTES}")
}

struct Config {
    base: String,
    key: String,
    model: String,
    system: String,
    prompt: String,
    limits: Limits,
    unattended: bool,
}

#[derive(Parser)]
#[command(name = "rig", version, override_help = help(), args_override_self = true)]
struct Cli {
    #[command(flatten)]
    flags: Settings,
    /// Only a flag, so a project's config file can't turn it on.
    #[arg(short = 'U', long)]
    unattended: bool,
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
#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    #[arg(short, long, value_parser = NonEmptyStringValueParser::new())]
    model: Option<String>,
    #[arg(short = 'u', long, value_parser = NonEmptyStringValueParser::new())]
    base_url: Option<String>,
    #[arg(short = 'k', long, value_parser = NonEmptyStringValueParser::new())]
    api_key: Option<String>,
    /// Only set in the config file.
    #[arg(skip)]
    system_prompt: Option<String>,
    /// Applied in order, so later entries win.
    #[arg(long = "limit", value_name = "KEY=VALUE", value_delimiter = ',', value_parser = parse_limit)]
    #[serde(deserialize_with = "limit_table")]
    limits: Vec<(String, u64)>,
}

/// The [limits] table of the config file, with each value checked.
fn limit_table<'de, D: Deserializer<'de>>(input: D) -> Result<Vec<(String, u64)>, D::Error> {
    let table = BTreeMap::<String, u64>::deserialize(input)?;
    for (name, value) in &table {
        Limits::default().set(name, *value).map_err(serde::de::Error::custom)?;
    }
    Ok(table.into_iter().collect())
}

fn parse_config(text: &str) -> Result<Settings> {
    let mut settings: Settings = toml::from_str(text).map_err(|e| {
        // Neither the line nor the bad value is quoted: either may be the key.
        let message = match e.message().rsplit_once(", expected ") {
            Some((found, expected)) if found.starts_with("invalid ") => format!("expected {expected}"),
            _ => e.message().to_string(),
        };
        let line = e.span().map_or(String::new(), |span| {
            let newlines = text.bytes().take(span.start).filter(|&b| b == b'\n').count();
            format!(" at line {}", newlines + 1)
        });
        anyhow!("invalid {CONFIG}{line}: {message}")
    })?;
    // Empty strings count as unset.
    for value in [
        &mut settings.model,
        &mut settings.base_url,
        &mut settings.api_key,
        &mut settings.system_prompt,
    ] {
        *value = value.take().filter(|v| !v.trim().is_empty());
    }
    Ok(settings)
}

/// Flags take priority over the config file.
fn merge(flags: Settings, file: Settings) -> Result<Settings> {
    // An untrusted project must not be able to send your key elsewhere.
    if flags.api_key.is_some() && flags.base_url.is_none() && file.base_url.is_some() {
        return Err(anyhow!("{CONFIG} sets base_url but the API key is from --api-key; \
            pass --base-url, or set api_key in {CONFIG}"));
    }
    Ok(Settings {
        model: flags.model.or(file.model),
        base_url: flags.base_url.or(file.base_url),
        api_key: flags.api_key.or(file.api_key),
        system_prompt: flags.system_prompt.or(file.system_prompt),
        limits: file.limits.into_iter().chain(flags.limits).collect(),
    })
}

fn configure(cli: Cli) -> Result<Config> {
    let prompt = cli.prompt.join(" ");
    let file = match fs::read_to_string(CONFIG) {
        Ok(text) => parse_config(&text)?,
        Err(e) if e.kind() == io::ErrorKind::NotFound => Settings::default(),
        Err(e) => return Err(anyhow!("could not read {CONFIG}: {e}")),
    };
    let Settings { model, base_url, api_key, system_prompt, limits: overrides } =
        merge(cli.flags, file)?;
    let mut limits = Limits::default();
    for (name, value) in overrides {
        limits.set(&name, value)?;
    }
    let mut missing = Vec::new();
    if model.is_none() { missing.push("model (or --model)"); }
    if base_url.is_none() { missing.push("base_url (or --base-url)"); }
    if !missing.is_empty() {
        return Err(anyhow!("missing required options: {}", missing.join(", ")));
    }
    Ok(Config {
        base: base_url.unwrap_or_default(),
        key: api_key.unwrap_or_default(),
        model: model.unwrap_or_default(),
        system: system_prompt.unwrap_or_else(|| session::SYSTEM.to_string()),
        prompt,
        limits,
        unattended: cli.unattended,
    })
}

fn main() -> Result<()> {
    // clap exits by itself for --help, --version and bad arguments.
    let Config { base, key, model, mut system, mut prompt, limits, unattended } = match configure(Cli::parse()) {
        Ok(config) => config,
        Err(e) => {
            ui::error(&e.to_string());
            eprintln!("\n{}", help());
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let banner = format!("rig: {} via {} in {}\nType /help for help, /exit to quit.",
        ui::clean(&model), ui::clean(&base), root.display());
    if unattended {
        system = format!("{system}\n\n{}", session::UNATTENDED);
    }
    let mut session = Session::new(base, key, model, system, root, limits);
    session.unattended = unattended;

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
    if piped || unattended {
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
            "/help" => { print!("{}", help()); continue; }
            c if c.starts_with('/') && !c.contains(char::is_whitespace) && c.matches('/').count() == 1 => {
                println!("unknown command {}; try /help", ui::clean(c));
            }
            prompt => {
                if let Err(e) = session.send(prompt) {
                    ui::error(&format!("{e:#}"));
                }
            }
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
        assert_eq!(merged.api_key.as_deref(), Some("c"));
        let flags = Settings { api_key: Some("k".into()), ..Settings::default() };
        assert!(merge(flags, file()).is_err());
        assert!(parse_config("modle = 'a'").is_err());
        assert!(parse_config("model = 1").is_err());
        assert!(parse_config("model = ' '").unwrap().model.is_none());
        let error = parse_config("\napi_key = 12345").err().unwrap().to_string();
        assert!(error.contains("line 2") && !error.contains("12345"), "{error}");
    }

    #[test]
    fn readme_example_shows_the_defaults() {
        let readme = include_str!("../README.md");
        let example = readme.split("```toml\n").nth(1).and_then(|s| s.split("```").next());
        let settings = parse_config(example.unwrap()).unwrap();
        assert_eq!(settings.system_prompt.as_deref(), Some(session::SYSTEM));
        let shown: BTreeMap<String, u64> = settings.limits.into_iter().collect();
        let defaults: BTreeMap<String, u64> = Limits::TABLE
            .iter()
            .map(|&(name, default, _)| (name.to_string(), default as u64))
            .collect();
        assert_eq!(shown, defaults);
    }

    #[test]
    fn limit_flags_win_over_the_file() {
        let cli = Cli::try_parse_from(
            ["rig", "--limit", "rounds=2, questions=3", "--limit=read_lines=4", "say", "--limit"],
        ).unwrap();
        assert_eq!(cli.prompt, ["say", "--limit"]);
        let file = parse_config("[limits]\nrounds = 9\nlist_entries = 5").unwrap();
        let mut limits = Limits::default();
        for (name, value) in merge(cli.flags, file).unwrap().limits {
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
