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
    io::{self, IsTerminal, Read},
};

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
            eprintln!("\n{}", config::help());
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let mut api = api::Api::new(&config, &root);
    let mut session = Session::new(config, root);

    if piped {
        let mut input = String::new();
        io::stdin().read_to_string(&mut input)?;
        prompt = format!("{prompt}\n\n{input}");
    }
    let prompt = prompt.trim();
    if prompt.is_empty() {
        ui::error("empty prompt");
        std::process::exit(2);
    }
    let model = |history: &[_], round| api.request(history, round);
    if let Err(e) = session.send(prompt, &mut ui::Terminal, model) {
        ui::error(&format!("{e:#}"));
        std::process::exit(1);
    }
    Ok(())
}
