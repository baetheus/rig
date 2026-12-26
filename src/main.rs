mod config;
mod perms;
mod session;
mod tools;
mod ui;

use anyhow::Result;
use session::Session;
use std::{env, io::{self, IsTerminal, Read, Write}};

fn main() -> Result<()> {
    let (config, mut prompt) = match config::load() {
        Ok(loaded) => loaded,
        Err(e) => {
            ui::error(&e.to_string());
            eprintln!("\n{}", config::help());
            std::process::exit(2);
        }
    };
    let root = env::current_dir()?.canonicalize()?;
    let banner = format!("rig: {} via {} in {}\nType /help for help, /exit to quit.",
        ui::clean(config.gateway.model.as_deref().unwrap_or_default()),
        ui::clean(config.gateway.base_url.as_deref().unwrap_or_default()),
        root.display());
    let unattended = config.mode.unattended;
    let mut session = Session::new(config, root);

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
            "/help" => { print!("{}", config::help()); continue; }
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
