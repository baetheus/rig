//! Every option: its default, its help, and how flags, the environment and the
//! config file set it.

mod limits;

pub use limits::Limits;

use crate::{
    net,
    paths::{Hidden, HIDDEN_FILES},
    tools::TOOLS,
    ui,
};
use anyhow::{anyhow, ensure, Result};
use clap::{builder::NonEmptyStringValueParser, Args, CommandFactory, FromArgMatches, Parser};
use serde::Deserialize;
use std::{
    env,
    ffi::OsString,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

/// The system prompt, unless the config file sets another.
const SYSTEM: &str = "You are a coding assistant. You are limited to tools that can list the \
                      current directory, read individual files, search(grep) for patterns in \
                      files, get urls, ask the user questions, and save file changes that have \
                      been requested. Each round of tool calls requires user input so request \
                      tool calls in large batches all at once. Your workflow is: 1. Build \
                      context using list, read, search, and get_url. 2. Ask questions to \
                      refine the scope of work. 3. Submit all changes in one save tool call. \
                      Include any assumptions, risks, or context about the changes before the \
                      final save tool call, as the session is ended once the save is accepted.";

/// Added to the system prompt in unattended mode, unless the config file sets
/// another.
const UNATTENDED: &str = "This session is unattended: no one can answer questions, \
    so make reasonable assumptions. The ask and get_url tool calls are not allowed \
    in this context. A call to the save tool ends the session and prints the changes \
    as a patchfile to stdout then exits, so include every change in it.";

/// The resolved configuration.
pub struct Config {
    pub model: String,
    pub base_url: String,
    /// Empty if there is none.
    pub api_key: String,
    pub system_prompt: String,
    /// Follows the system prompt in unattended mode.
    pub unattended_prompt: String,
    pub hidden_files: Hidden,
    /// What the config file added to the hidden files.
    pub extra_hidden: Vec<String>,
    /// The config file that was read, if any.
    pub file: Option<PathBuf>,
    pub limits: Limits,
    pub mode: Mode,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            model: String::new(),
            base_url: String::new(),
            api_key: String::new(),
            system_prompt: SYSTEM.to_string(),
            unattended_prompt: UNATTENDED.to_string(),
            hidden_files: Hidden::default(),
            extra_hidden: Vec::new(),
            file: None,
            limits: Limits::default(),
            mode: Mode::default(),
        }
    }
}

/// The API to talk to: the [gateway] table, its flags and variables.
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

impl Gateway {
    /// RIG_MODEL, RIG_BASE_URL and RIG_API_KEY. Empty values count as unset.
    fn from_vars(var: impl Fn(&str) -> Option<String>) -> Self {
        let get = |name: &str| var(name).filter(|v| !v.trim().is_empty());
        Self {
            model: get("RIG_MODEL"),
            base_url: get("RIG_BASE_URL"),
            api_key: get("RIG_API_KEY"),
        }
    }

    fn or(self, other: Self) -> Self {
        Self {
            model: self.model.or(other.model),
            base_url: self.base_url.or(other.base_url),
            api_key: self.api_key.or(other.api_key),
        }
    }
}

/// How rig runs. Only flags, so a config file can't change it.
#[derive(Args, Clone, Copy, Default)]
pub struct Mode {
    /// Run without asking anything (see UNATTENDED MODE)
    #[arg(short = 'U', long)]
    pub unattended: bool,
    /// Print API request and response headers and bodies to stderr
    #[arg(short, long)]
    pub verbose: bool,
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
    /// Read options from this config file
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
    Other than ask and save, every tool asks first. Answer y or N (deny). A y for
    search, read or list_tree lasts until rig exits, for the same target only:
    the file for read, the path for list_tree, and the pattern and path for
    search. get_url needs a y for every call, and warns about local addresses.

    When several calls need permission, answer y to allow all of them,
    p to pick one by one, or N to deny all. Calls already allowed are listed.
    A run starts with the base URL, model, mode, config file, added hidden
    files, system prompt and prompt. Each response starts with its UTC time,
    step number, elapsed time and token counts, followed by the chat text.
    When shown a patch, you choose: y (apply), s (save patchfile without
    applying) or N (reject, with an optional message). After a patch is applied,
    the program exits. rig writes no other files.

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
    rig --config ~/rig.toml explain this project
    rig -u http://localhost:11434/v1 -m <name> explain this project
";

/// The default hidden files, on indented lines.
fn hidden_list() -> String {
    let mut out = String::new();
    for chunk in HIDDEN_FILES.chunks(7) {
        out += &format!("        {}\n", chunk.join("  "));
    }
    out
}

/// The config file keys, the tools, then the notes.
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
    let unattended = row(
        "unattended_prompt = \"..\"",
        "Replaces the built-in unattended addition",
    );
    let hidden = row(
        "hidden_files = [\"..\"]",
        "More files and globs to hide from tools",
    );
    let limits = row("read_lines = 400", "Any limit flag, with _ for -");
    let defaults = hidden_list();
    let tools: String = TOOLS
        .iter()
        .map(|t| {
            let gate = t.gate.label();
            format!("    {:<12}{:<48}[{gate}]\n", t.name, t.help)
        })
        .collect();
    format!(
        "CONFIGURATION:\n    \
         Options are read from flags, then RIG_MODEL, RIG_BASE_URL and RIG_API_KEY,\n    \
         then the --config file. No file is read without --config.\n    \
         model and base_url are required.\n\n\
         {system}{unattended}{hidden}\n    [gateway]\n{gateway}\n    [limits]\n{limits}\n    \
         A base_url from the config file is refused when the API key comes from\n    \
         --api-key or RIG_API_KEY. A key is only sent over plain http:// to this\n    \
         machine. --api-key is visible in shell history and process listings.\n\n    \
         Tools act as if hidden files don't exist, and can't change them.\n    \
         hidden_files takes .gitignore patterns, ignoring case, and adds to the\n    \
         defaults:\n{defaults}    \
         The --config file is always hidden.\n\n\
         TOOLS (all file access is confined to the current directory):\n{tools}{NOTES}"
    )
}

pub fn help() -> String {
    Cli::command().render_help().to_string()
}

/// What the config file sets.
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Settings {
    system_prompt: Option<String>,
    unattended_prompt: Option<String>,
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
        &mut settings.unattended_prompt,
    ] {
        *value = value.take().filter(|v| !v.trim().is_empty());
    }
    Ok(settings)
}

fn read_file(path: &Path) -> Result<Settings> {
    let name = path.display();
    let text = fs::read_to_string(path).map_err(|e| anyhow!("could not read {name}: {e}"))?;
    let settings = parse_file(&text).map_err(|e| anyhow!("invalid {name}: {e}"))?;
    let exposed = fs::metadata(path).is_ok_and(|m| m.permissions().mode() & 0o077 != 0);
    if settings.gateway.api_key.is_some() && exposed {
        ui::warning(&format!(
            "{name} holds an API key and other users can access it; run chmod 600"
        ));
    }
    Ok(settings)
}

/// Flags take priority over the environment, then the config file.
fn merge(flags: Gateway, vars: Gateway, file: Gateway, path: Option<&Path>) -> Result<Gateway> {
    let given = flags.or(vars);
    // An untrusted config file must not be able to send your key elsewhere.
    if let Some(path) = path {
        if given.api_key.is_some() && given.base_url.is_none() && file.base_url.is_some() {
            let name = path.display();
            return Err(anyhow!(
                "{name} sets base_url but the API key is from --api-key or RIG_API_KEY; \
                pass --base-url or set RIG_BASE_URL, or set api_key under [gateway] in {name}"
            ));
        }
    }
    Ok(given.or(file))
}

/// A key must not cross the network unencrypted.
fn check_transport(base_url: &str, api_key: &str) -> Result<()> {
    ensure!(
        api_key.is_empty()
            || base_url.to_ascii_lowercase().starts_with("https://")
            || net::is_loopback(base_url),
        "refusing to send the API key without https; only this machine may use http"
    );
    Ok(())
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

/// Combine the flags, the environment, the config file and the defaults. Also
/// returns the prompt from the arguments.
pub fn load() -> Result<(Config, String)> {
    let args: Vec<OsString> = env::args_os().collect();
    // clap exits by itself for --help, --version and bad arguments. This comes
    // first, so that they work even if the config file is broken.
    let path = Cli::parse_from(&args).config;
    let file = path
        .as_deref()
        .map(read_file)
        .transpose()?
        .unwrap_or_default();
    let cli = parse(&args, &file.limits)?;
    let vars = Gateway::from_vars(|name| env::var(name).ok());
    let gateway = merge(cli.gateway, vars, file.gateway, path.as_deref())?;
    let mut missing = Vec::new();
    if gateway.model.is_none() {
        missing.push("model (--model, RIG_MODEL or [gateway])");
    }
    if gateway.base_url.is_none() {
        missing.push("base_url (--base-url, RIG_BASE_URL or [gateway])");
    }
    if !missing.is_empty() {
        return Err(anyhow!("missing required options: {}", missing.join(", ")));
    }
    let base_url = gateway.base_url.unwrap_or_default();
    let api_key = gateway.api_key.unwrap_or_default();
    check_transport(&base_url, &api_key)?;
    let extra_hidden = file.hidden_files.unwrap_or_default();
    let mut hidden_files = Hidden::new(&extra_hidden)?;
    if let Some(path) = &path {
        hidden_files.hide_config(path.clone());
    }
    let config = Config {
        model: gateway.model.unwrap_or_default(),
        base_url,
        api_key,
        system_prompt: file.system_prompt.unwrap_or_else(|| SYSTEM.to_string()),
        unattended_prompt: file
            .unattended_prompt
            .unwrap_or_else(|| UNATTENDED.to_string()),
        hidden_files,
        extra_hidden,
        file: path,
        limits: cli.limits,
        mode: cli.mode,
    };
    Ok((config, cli.prompt.join(" ")))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_then_variables_then_the_file() {
        let file = || Gateway {
            model: Some("a".into()),
            base_url: Some("b".into()),
            api_key: Some("c".into()),
        };
        let vars =
            |name: &'static str| Gateway::from_vars(move |n| (n == name).then(|| "v".to_string()));
        let flags = Gateway {
            model: Some("m".into()),
            ..Gateway::default()
        };
        let path = Some(Path::new("rig.toml"));
        let merged = merge(flags, vars("RIG_MODEL"), file(), path).unwrap();
        assert_eq!(merged.model.as_deref(), Some("m"));
        assert_eq!(merged.api_key.as_deref(), Some("c"));
        let merged = merge(Gateway::default(), vars("RIG_MODEL"), file(), path).unwrap();
        assert_eq!(merged.model.as_deref(), Some("v"));
        let key = Gateway {
            api_key: Some("k".into()),
            ..Gateway::default()
        };
        assert!(merge(key, Gateway::default(), file(), path).is_err());
        assert!(merge(Gateway::default(), vars("RIG_API_KEY"), file(), path).is_err());
    }

    #[test]
    fn keys_need_https_or_loopback() {
        assert!(check_transport("https://example.com", "k").is_ok());
        assert!(check_transport("http://localhost:1/v1", "k").is_ok());
        assert!(check_transport("http://example.com", "").is_ok());
        assert!(check_transport("http://example.com", "k").is_err());
        assert!(check_transport("example.com", "k").is_err());
    }

    #[test]
    fn config_files_are_checked() {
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
            "unattended_prompt = \"..\"",
            "RIG_API_KEY",
            "id_ed25519*",
        ] {
            assert!(help.contains(text), "{text}\n{help}");
        }
        for tool in TOOLS {
            assert!(help.contains(tool.help), "{}\n{help}", tool.name);
        }
    }

    #[test]
    fn readme_shows_the_defaults() {
        let readme = include_str!("../../README.md");
        let example = readme
            .split("```toml\n")
            .nth(1)
            .and_then(|s| s.split("```").next());
        let settings = parse_file(example.unwrap()).unwrap();
        assert!(settings.system_prompt.is_none());
        assert!(settings.unattended_prompt.is_none());
        assert_eq!(settings.hidden_files, Some(Vec::new()));
        let shown: toml::Table = toml::from_str(example.unwrap()).unwrap();
        let defaults = toml::Table::try_from(Limits::default()).unwrap();
        assert_eq!(shown["limits"].as_table(), Some(&defaults));
        for pattern in HIDDEN_FILES {
            assert!(readme.contains(&format!("`{pattern}`")), "{pattern}");
        }
        for tool in TOOLS {
            assert!(
                readme.contains(&format!("| `{}` |", tool.name)),
                "{}",
                tool.name
            );
        }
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
