mod api;
mod config;
mod net;
mod paths;
mod perms;
mod session;
mod tools;
mod ui;

use anyhow::Result;
use session::Session;
use std::{
    env,
    hash::{BuildHasher, BuildHasherDefault, DefaultHasher},
    io::{self, IsTerminal, Read},
    time::Instant,
};

/// Names patchfiles and cache keys. Stability across releases is not required.
fn content_hash(text: &str) -> u64 {
    BuildHasherDefault::<DefaultHasher>::default().hash_one(text)
}

fn main() -> Result<()> {
    // Fails only if a provider is already installed, and nothing else installs one.
    let _ = rustls_graviola::default_provider().install_default();
    let piped = !io::stdin().is_terminal();
    // Checked before the config is loaded, so help needs no setup.
    if env::args_os().len() <= 1 && !piped {
        print!("{}", config::help());
        return Ok(());
    }
    let (config, mut prompt) = match config::load() {
        Ok(loaded) => loaded,
        Err(e) => {
            ui::error(&e.to_string());
            ui::status("Run 'rig --help' for usage.");
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let mut api = api::Api::new(&config, &root);
    let mut session = Session::new(config, root);

    // Trim the CLI portion, but preserve piped source or diff text byte-for-byte.
    prompt = prompt.trim().to_string();
    if piped {
        let mut input = String::new();
        io::stdin().read_to_string(&mut input)?;
        if !prompt.is_empty() && !input.is_empty() {
            prompt.push_str("\n\n");
        }
        prompt.push_str(&input);
    }
    if prompt.trim().is_empty() {
        ui::error("empty prompt");
        std::process::exit(2);
    }
    let mut terminal = ui::Terminal::new();
    let model = |history: &[_], round, user: &mut dyn ui::User| api.request(history, round, user);
    let started = Instant::now();
    let result = session.send(&prompt, &mut terminal, model);
    if let Err(e) = &result {
        ui::error(&format!("{e:#}"));
    }
    let session_totals = session.totals();
    let (tokens, api_traffic) = api.totals();
    ui::footer(
        started.elapsed(),
        session_totals.steps,
        tokens,
        api_traffic,
        session_totals.tools,
        session_totals.patch,
    );
    if result.is_err() {
        std::process::exit(1);
    }
    Ok(())
}
