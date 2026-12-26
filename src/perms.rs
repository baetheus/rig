use crate::{ask, ui};
use anyhow::Result;
use serde_json::{json, Value};
use std::{collections::BTreeSet, env, fs, path::{Path, PathBuf}};

/// Saved grants live outside the project, so a repo can't pre-approve itself.
pub struct Perms { file: PathBuf, key: String, all: Value }

fn savable(tool: &str) -> bool {
    matches!(tool, "read" | "search" | "check_patch")
}

impl Perms {
    pub fn load(root: &Path) -> Result<Self> {
        let file = PathBuf::from(env::var("HOME")?).join(".config/harness/perms.json");
        let all = fs::read_to_string(&file).ok()
            .and_then(|s| serde_json::from_str(&s).ok()).unwrap_or(json!({}));
        Ok(Self { file, key: root.display().to_string(), all })
    }

    fn saved(&self) -> BTreeSet<String> {
        serde_json::from_value(self.all[&self.key].clone()).unwrap_or_default()
    }

    fn save(&mut self, tool: &str) -> Result<()> {
        let mut saved = self.saved();
        saved.insert(tool.into());
        self.all[&self.key] = json!(saved);
        fs::create_dir_all(self.file.parent().unwrap())?;
        fs::write(&self.file, self.all.to_string())?;
        Ok(())
    }

    /// Takes (tool, summary) pairs and returns one decision for each.
    pub fn approve(&mut self, calls: &[(&str, String)]) -> Result<Vec<bool>> {
        self.approve_with(calls, ask)
    }

    fn approve_with(&mut self, calls: &[(&str, String)], mut ask: impl FnMut(&str) -> String)
        -> Result<Vec<bool>> {
        let saved = self.saved();
        let mut allowed: Vec<bool> = calls.iter().map(|(t, _)| saved.contains(*t)).collect();
        for ((_, line), _) in calls.iter().zip(&allowed).filter(|(_, ok)| **ok) {
            eprintln!("{}", ui::dim(&format!("  allowed  {line}")));
        }
        let pending: Vec<usize> = (0..calls.len()).filter(|&i| !allowed[i]).collect();
        if pending.is_empty() { return Ok(allowed); }

        if pending.len() > 1 {
            eprintln!("\n{}", ui::bold(&format!("{} tool calls need permission:", pending.len())));
            for (n, &i) in pending.iter().enumerate() {
                eprintln!("  {}. {}", n + 1, calls[i].1);
            }
            match ask("Allow all? [y]es / [p]ick / [N]o: ").as_str() {
                "y" => return Ok(vec![true; calls.len()]),
                "p" => {}
                _ => return Ok(allowed),
            }
        }

        for (n, &i) in pending.iter().enumerate() {
            let (tool, line) = &calls[i];
            // An "always" earlier in this batch covers the rest.
            if self.saved().contains(*tool) {
                allowed[i] = true;
                continue;
            }
            let count = if pending.len() > 1 { format!("[{}/{}] ", n + 1, pending.len()) } else { String::new() };
            eprintln!("\n{count}{}", ui::bold(line));
            let answer = ask(if savable(tool) { "Allow? [y]es / [a]lways / [N]o: " } else { "Allow? [y/N]: " });
            allowed[i] = answer == "y";
            if answer == "a" && savable(tool) {
                self.save(tool)?;
                allowed[i] = true;
            }
        }
        Ok(allowed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_approval() {
        let tmp = tempfile::tempdir().unwrap();
        let mut p = Perms { file: tmp.path().join("p.json"), key: "k".into(), all: json!({}) };
        let calls = [("read", "a".into()), ("get_url", "b".into()), ("read", "c".into())];
        let run = |p: &mut Perms, answers: &[&str]| {
            let mut it = answers.iter();
            let out = p.approve_with(&calls, |_| it.next().expect("extra prompt").to_string()).unwrap();
            assert!(it.next().is_none(), "unused answer");
            out
        };
        assert_eq!(run(&mut p, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &[""]), [false, false, false]);
        assert_eq!(run(&mut p, &["p", "n", "y", "y"]), [false, true, true]);
        assert_eq!(run(&mut p, &["p", "a", "a"]), [true, false, true]); // get_url can't be saved
        assert_eq!(run(&mut p, &["y"]), [true, true, true]); // only get_url pending
    }
}
