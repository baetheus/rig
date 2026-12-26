//! Every option: its default, its help, and how flags and the config file set it.

use crate::tools::Hidden;
use anyhow::{anyhow, ensure, Result};
use clap::{
    builder::{NonEmptyStringValueParser, RangedU64ValueParser},
    Args, CommandFactory, FromArgMatches, Parser,
};
use serde::{Deserialize, Serialize};
use std::{
    env,
    ffi::OsString,
    fs, io,
    path::{Path, PathBuf},
};

/// The standard config file, read from the launch directory.
pub const FILE: &str = ".rig.toml";

/// What the tools can't see, unless the config file sets another list.
pub const HIDDEN_FILES: [&str; 5] = [FILE, ".env", ".env.*", "*.lock", "*.pem"];

/// The system prompt, unless the config file sets another.
const SYSTEM: &str = "You are a coding assistant. Paths are relative to the project root. \
    To change files, call save with a subject and the changes. If the user accepts and applies it, \
    the program exits. \
    Each round of tool calls costs the user a review, so request every call you can \
    in a single response: for example, read all relevant files at once and put all \
    changes in one save. Only wait when a call needs an earlier result. \
    When requirements are unclear, put all your questions in one ask call.";

/// The resolved configuration.
pub struct Config {
    pub gateway: Gateway,
    pub system_prompt: String,
    pub hidden_files: Hidden,
    pub limits: Limits,
    pub mode: Mode,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            gateway: Gateway::default(),
            system_prompt: SYSTEM.to_string(),
            hidden_files: Hidden::default(),
            limits: Limits::default(),
            mode: Mode::default(),
        }
    }
}

/// The API to talk to: the [gateway] table and its flags.
#[derive(Args, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Gateway {
    /// Model to use
    #[arg(short, long, value_name = "NAME", value_parser = NonEmptyStringValueParser::new())]
    pub model: Option<String>,
    /// API base URL
    #[arg(short = 'u', long, value_name = "URL", value_parser = NonEmptyStringValueParser::new())]
    pub base_url: Option<String>,
    /// API key, if your provider needs one
    #[arg(short = 'k', long, value_name = "KEY", value_parser = NonEmptyStringValueParser::new())]
    pub api_key: Option<String>,
}

/// How rig runs. Only flags, so a project's config file can't change it.
#[derive(Args, Clone, Copy, Default)]
pub struct Mode {
    /// Run without asking anything (see UNATTENDED MODE)
    #[arg(short = 'U', long)]
    pub unattended: bool,
    /// Print API request and response headers and bodies to stderr
    #[arg(short, long)]
    pub verbose: bool,
}

/// The limits: the [limits] table and its flags.
#[derive(Args, Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Limits {
    /// Tool-calling rounds before asking to continue
    #[arg(long, value_name = "N", default_value_t = Limits::default().rounds, value_parser = limit_parser())]
    pub rounds: usize,
    /// Output per search, read, list_tree or get_url
    #[arg(long, value_name = "N", default_value_t = Limits::default().output_bytes, value_parser = limit_parser())]
    pub output_bytes: usize,
    /// Lines per read
    #[arg(long, value_name = "N", default_value_t = Limits::default().read_lines, value_parser = limit_parser())]
    pub read_lines: usize,
    /// Characters per line in read
    #[arg(long, value_name = "N", default_value_t = Limits::default().read_line_chars, value_parser = limit_parser())]
    pub read_line_chars: usize,
    /// read refuses files of this size or larger
    #[arg(long, value_name = "N", default_value_t = Limits::default().read_file_bytes, value_parser = limit_parser())]
    pub read_file_bytes: usize,
    /// Entries per list_tree
    #[arg(long, value_name = "N", default_value_t = Limits::default().list_entries, value_parser = limit_parser())]
    pub list_entries: usize,
    /// Lines before or after each search match
    #[arg(long, value_name = "N", default_value_t = Limits::default().search_context_lines, value_parser = limit_parser())]
    pub search_context_lines: usize,
    /// Characters per line in search
    #[arg(long, value_name = "N", default_value_t = Limits::default().search_line_chars, value_parser = limit_parser())]
    pub search_line_chars: usize,
    /// get_url timeout
    #[arg(long, value_name = "N", default_value_t = Limits::default().url_timeout_secs, value_parser = limit_parser())]
    pub url_timeout_secs: usize,
    /// API connection timeout
    #[arg(long, value_name = "N", default_value_t = Limits::default().connect_timeout_secs, value_parser = limit_parser())]
    pub connect_timeout_secs: usize,
    /// API timeout without data
    #[arg(long, value_name = "N", default_value_t = Limits::default().response_timeout_secs, value_parser = limit_parser())]
    pub response_timeout_secs: usize,
    /// Questions per ask call
    #[arg(long, value_name = "N", default_value_t = Limits::default().questions, value_parser = limit_parser())]
    pub questions: usize,
    /// Characters shown of an unrecognized API error
    #[arg(long, value_name = "N", default_value_t = Limits::default().error_chars, value_parser = limit_parser())]
    pub error_chars: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            rounds: 40,
            output_bytes: 40_000,
            read_lines: 1200,
            read_line_chars: 1000,
            read_file_bytes: 5_000_000,
            list_entries: 1000,
            search_context_lines: 20,
            search_line_chars: 300,
            url_timeout_secs: 30,
            connect_timeout_secs: 30,
            response_timeout_secs: 600,
            questions: 20,
            error_chars: 500,
        }
    }
}

/// The upper bound keeps timeouts and sizes from overflowing.
fn limit_parser() -> RangedU64ValueParser<usize> {
    RangedU64ValueParser::new().range(1..=u64::from(u32::MAX))
}

// The doc comment is the description in the help.
/// rig - a minimal AI coding harness for Chat Completions APIs
/// Answers the prompt from arguments, stdin or both, then exits. Run without
/// arguments or piped input, it prints this help. Options go before the prompt;
/// use -- if the prompt starts with a dash.
#[derive(Default, Parser)]
#[command(
    name = "rig",
    version,
    verbatim_doc_comment,
    override_usage = "rig [OPTIONS] [PROMPT]...",
    after_help = after_help(),
    args_override_self = true
)]
pub struct Cli {
    #[command(flatten)]
    gateway: Gateway,
    /// Read this config file instead of ./.rig.toml
    #[arg(short, long, value_name = "FILE")]
    config: Option<PathBuf>,
    #[command(flatten, next_help_heading = "Limits")]
    limits: Limits,
    #[command(flatten)]
    mode: Mode,
    /// The first word starts the prompt, and everything after it belongs to it
    #[arg(trailing_var_arg = true)]
    prompt: Vec<String>,
}

/// The help text after the generated sections.
const NOTES: &str = "
    A base_url from the config file is refused when the API key comes from
    --api-key, which is also visible in shell history and process listings.
    Tools act as if files matching hidden_files don't exist, and can't change
    them. It takes .gitignore patterns, ignoring case. Setting it replaces the
    default: [\".rig.toml\", \".env\", \".env.*\", \"*.lock\", \"*.pem\"]
    .rig.toml and the --config file are always hidden.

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
    p to pick one by one, or N to deny all. Calls already allowed are listed.
    A run starts with the base URL, model, mode, system prompt and prompt.
    Each response starts with its UTC time, round number, elapsed
    time and token counts, followed by the chat text. When shown a patch,
    you choose: y (apply), s (save patchfile without applying) or N (reject,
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
    rig -u <url> -k <key> -m <name> explain this project
    rig -u http://localhost:11434/v1 -m <name> explain this project
";

/// The config file keys, then the notes.
fn after_help() -> String {
    let row = |key: &str, help: &str| format!("    {key:<27}{help}\n");
    let gateway: String = Gateway::augment_args(clap::Command::new("gateway"))
        .get_arguments()
        .map(|arg| {
            let help = arg.get_help().map(ToString::to_string).unwrap_or_default();
            row(&format!("{} = \"..\"", arg.get_id()), &help)
        })
        .collect();
    let system = row(
        "system_prompt = \"..\"",
        "Replaces the built-in system prompt",
    );
    let hidden = row(
        "hidden_files = [\"..\"]",
        "Files and globs to hide from tools",
    );
    let limits = row("read_lines = 400", "Any limit flag, with _ for -");
    format!(
        "CONFIGURATION:\n    Options are also read from ./{FILE} if it exists, or from the\n    \
         --config file instead. Flags win.\n    \
         model and base_url are required, in the file or as flags.\n\n\
         {system}{hidden}\n    [gateway]\n{gateway}\n    [limits]\n{limits}{NOTES}"
    )
}

pub fn help() -> String {
    Cli::command().render_help().to_string()
}

/// What the flags or the config file set.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    system_prompt: Option<String>,
    hidden_files: Option<Vec<String>>,
    gateway: Gateway,
    limits: Limits,
}

fn parse_file(text: &str) -> Result<Settings> {
    let mut settings: Settings = toml::from_str(text).map_err(|e| {
        // Neither the line nor the bad value is quoted: either may be the key.
        let mut message = match e.message().rsplit_once(", expected ") {
            Some((found, expected)) if found.starts_with("invalid ") => {
                format!("expected {expected}")
            }
            _ => e.message().to_string(),
        };
        // These were top-level keys once.
        if ["model", "base_url", "api_key"]
            .iter()
            .any(|key| message.starts_with(&format!("unknown field `{key}`")))
        {
            message.push_str("; it belongs under [gateway]");
        }
        let line = e.span().map_or(String::new(), |span| {
            let newlines = text
                .bytes()
                .take(span.start)
                .filter(|&b| b == b'\n')
                .count();
            format!(" at line {}: ", newlines + 1)
        });
        anyhow!("{}{message}", line.trim_start())
    })?;
    if let Some(patterns) = &settings.hidden_files {
        Hidden::new(patterns).map_err(|e| anyhow!("hidden_files: {e}"))?;
    }
    for (name, value) in toml::Table::try_from(settings.limits)? {
        let max = i64::from(u32::MAX);
        ensure!(
            value.as_integer().is_some_and(|v| (1..=max).contains(&v)),
            "limit {name} must be from 1 to {max}"
        );
    }
    // Empty strings count as unset.
    for value in [
        &mut settings.gateway.model,
        &mut settings.gateway.base_url,
        &mut settings.gateway.api_key,
        &mut settings.system_prompt,
    ] {
        *value = value.take().filter(|v| !v.trim().is_empty());
    }
    Ok(settings)
}

/// Flags take priority over the config file.
fn merge(flags: Settings, file: Settings, path: &Path) -> Result<Settings> {
    let (flag, saved) = (flags.gateway, file.gateway);
    // An untrusted project must not be able to send your key elsewhere.
    if flag.api_key.is_some() && flag.base_url.is_none() && saved.base_url.is_some() {
        let name = path.display();
        return Err(anyhow!(
            "{name} sets base_url but the API key is from --api-key; \
            pass --base-url, or set api_key under [gateway] in {name}"
        ));
    }
    Ok(Settings {
        system_prompt: flags.system_prompt.or(file.system_prompt),
        hidden_files: file.hidden_files,
        gateway: Gateway {
            model: flag.model.or(saved.model),
            base_url: flag.base_url.or(saved.base_url),
            api_key: flag.api_key.or(saved.api_key),
        },
        limits: file.limits,
    })
}

/// Parse the command line, with the file's limits as the defaults so flags win.
fn parse<T: Into<OsString> + Clone>(
    args: impl IntoIterator<Item = T>,
    file: &Limits,
) -> Result<Cli> {
    let mut command = Cli::command();
    for (name, value) in toml::Table::try_from(file)? {
        command = command.mut_arg(name, |arg| arg.default_value(value.to_string()));
    }
    Ok(Cli::from_arg_matches(&command.try_get_matches_from(args)?)?)
}

/// Combine the flags, the config file and the defaults. Also returns the prompt
/// from the arguments.
pub fn load() -> Result<(Config, String)> {
    let args: Vec<OsString> = env::args_os().collect();
    // clap exits by itself for --help, --version and bad arguments. This comes
    // first, so that they work even if the config file is broken.
    let flagged = Cli::parse_from(&args).config;
    let path = flagged.clone().unwrap_or_else(|| FILE.into());
    let name = path.display();
    let file = match fs::read_to_string(&path) {
        Ok(text) => parse_file(&text).map_err(|e| anyhow!("invalid {name}: {e}"))?,
        // Only the standard file is optional.
        Err(e) if e.kind() == io::ErrorKind::NotFound && flagged.is_none() => Settings::default(),
        Err(e) => return Err(anyhow!("could not read {name}: {e}")),
    };
    let cli = parse(&args, &file.limits)?;
    let flags = Settings {
        gateway: cli.gateway,
        ..Settings::default()
    };
    let Settings {
        system_prompt,
        hidden_files,
        gateway,
        ..
    } = merge(flags, file, &path)?;
    let mut missing = Vec::new();
    if gateway.model.is_none() {
        missing.push("model under [gateway] (or --model)");
    }
    if gateway.base_url.is_none() {
        missing.push("base_url under [gateway] (or --base-url)");
    }
    if !missing.is_empty() {
        return Err(anyhow!("missing required options: {}", missing.join(", ")));
    }
    let defaults = Config::default();
    let mut hidden_files = match hidden_files {
        Some(patterns) => Hidden::new(&patterns)?,
        None => defaults.hidden_files,
    };
    hidden_files.hide_config(path);
    let config = Config {
        gateway,
        system_prompt: system_prompt.unwrap_or(defaults.system_prompt),
        hidden_files,
        limits: cli.limits,
        mode: cli.mode,
    };
    Ok((config, cli.prompt.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_win_and_keys_stay_put() {
        let file = || parse_file("[gateway]\nmodel = 'a'\nbase_url = 'b'\napi_key = 'c'").unwrap();
        let flags = |gateway| Settings {
            gateway,
            ..Settings::default()
        };
        let model = Gateway {
            model: Some("m".into()),
            ..Gateway::default()
        };
        let merged = merge(flags(model), file(), Path::new(FILE)).unwrap();
        assert_eq!(merged.gateway.model.as_deref(), Some("m"));
        assert_eq!(merged.gateway.api_key.as_deref(), Some("c"));
        let key = Gateway {
            api_key: Some("k".into()),
            ..Gateway::default()
        };
        assert!(merge(flags(key), file(), Path::new(FILE)).is_err());
        assert!(parse_file("[gateway]\nmodle = 'a'").is_err());
        assert!(parse_file("[gateway]\nmodel = 1").is_err());
        assert!(parse_file("[gateway]\nmodel = ' '")
            .unwrap()
            .gateway
            .model
            .is_none());
        let old = parse_file("model = 'a'").err().unwrap().to_string();
        assert!(old.contains("under [gateway]"), "{old}");
        let error = parse_file("[gateway]\napi_key = 12345")
            .err()
            .unwrap()
            .to_string();
        assert!(
            error.contains("line 2") && !error.contains("12345"),
            "{error}"
        );
    }

    #[test]
    fn help_lists_every_option() {
        Cli::command().debug_assert();
        let help = help();
        for text in [
            "--base-url <URL>",
            "--config <FILE>",
            "base_url = \"..\"",
            "--rounds <N>",
            "[default: 40]",
            "--unattended",
            "--verbose",
            "hidden_files = [\"..\"]",
        ] {
            assert!(help.contains(text), "{text}\n{help}");
        }
    }

    #[test]
    fn readme_example_shows_the_defaults() {
        let readme = include_str!("../README.md");
        let example = readme
            .split("```toml\n")
            .nth(1)
            .and_then(|s| s.split("```").next());
        let settings = parse_file(example.unwrap()).unwrap();
        assert_eq!(settings.system_prompt.as_deref(), Some(SYSTEM));
        assert_eq!(settings.hidden_files.unwrap(), HIDDEN_FILES);
        let shown: toml::Table = toml::from_str(example.unwrap()).unwrap();
        let defaults = toml::Table::try_from(Limits::default()).unwrap();
        assert_eq!(shown["limits"].as_table(), Some(&defaults));
    }

    #[test]
    fn limit_flags_win_over_the_file() {
        let file = parse_file("[limits]\nrounds = 9\nlist_entries = 5").unwrap();
        let args = [
            "rig",
            "--rounds=2",
            "--questions",
            "3",
            "--read-lines=4",
            "say",
            "--rounds",
        ];
        let cli = parse(args, &file.limits).unwrap();
        assert_eq!(cli.prompt, ["say", "--rounds"]);
        assert_eq!((cli.limits.rounds, cli.limits.questions), (2, 3));
        assert_eq!((cli.limits.read_lines, cli.limits.list_entries), (4, 5));
        for bad in ["--rounds=0", "--rounds=4294967296", "--rounds", "--nope=1"] {
            assert!(Cli::try_parse_from(["rig", bad]).is_err(), "{bad}");
        }
        for bad in [
            "rounds = -1",
            "rounds = 0",
            "rounds = 4294967296",
            "nope = 1",
        ] {
            assert!(parse_file(&format!("[limits]\n{bad}")).is_err(), "{bad}");
        }
    }
}
