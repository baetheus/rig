//! Hand-formatted help that follows clap's generated options.

use super::Cli;
use crate::{paths::HIDDEN_FILES, tools::TOOLS};
use clap::CommandFactory;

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
    Chat text that comes with tool calls goes to stderr in either mode.
    A patch opens in a pager (default: less -FRXK --mouse). Its command comes
    from --pager, RIG_PAGER or pager in the config file, in that priority order,
    and runs through sh -c with the patch on stdin. After leaving the pager,
    choose y (apply), s (save patchfile without applying), v (view again) or N
    (reject, with an optional message). If the pager fails, rig prints the patch
    instead. Applying or saving a patch ends the run. rig writes no other files.

    If a request to the model times out, or gets HTTP 408, 429 or 5xx, rig offers to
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

fn hidden_list() -> String {
    HIDDEN_FILES
        .chunks(7)
        .map(|chunk| format!("        {}\n", chunk.join("  ")))
        .collect()
}

/// The config file keys, the tools, then the notes.
pub(super) fn after_help() -> String {
    let row = |key: &str, help: &str| format!("    {key:<27}{help}\n");
    let gateway: String = [
        ("model", "Model to use"),
        ("base_url", "API base URL"),
        ("api_key", "API key, if your provider needs one"),
    ]
    .into_iter()
    .map(|(key, help)| row(&format!("{key} = \"..\""), help))
    .collect();
    let system = row(
        "system_prompt = \"..\"",
        "Replaces the built-in system prompt",
    );
    let unattended = row(
        "unattended_prompt = \"..\"",
        "Replaces the built-in unattended addition",
    );
    let pager = row(
        "pager = \"..\"",
        "Interactive patch pager; also --pager or RIG_PAGER",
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
         Options are read from flags, then RIG_MODEL, RIG_BASE_URL, RIG_API_KEY\n    \
         and RIG_PAGER, then the --config file. No file is read without --config.\n    \
         model and base_url are required.\n\n\
         {system}{unattended}{pager}{hidden}\n    [gateway]\n{gateway}\n    [limits]\n{limits}\n    \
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
