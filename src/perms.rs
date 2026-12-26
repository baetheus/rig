use crate::ui::{self, ask};
use std::collections::BTreeSet;

/// Tools that are always allowed until rig exits. Nothing is stored on disk.
#[derive(Default)]
pub struct Perms { always: BTreeSet<String> }

fn rememberable(tool: &str) -> bool {
    matches!(tool, "read" | "search")
}

impl Perms {
    /// Takes (tool, summary) pairs and returns one decision for each.
    pub fn approve(&mut self, calls: &[(&str, String)]) -> Vec<bool> {
        self.approve_with(calls, ask)
    }

    fn approve_with(&mut self, calls: &[(&str, String)], mut ask: impl FnMut(&str) -> String)
        -> Vec<bool> {
        let mut allowed: Vec<bool> = calls.iter().map(|(t, _)| self.always.contains(*t)).collect();
        for ((_, line), _) in calls.iter().zip(&allowed).filter(|(_, ok)| **ok) {
            eprintln!("{}", ui::dim(&format!("  allowed  {line}")));
        }
        let pending: Vec<usize> = (0..calls.len()).filter(|&i| !allowed[i]).collect();
        if pending.is_empty() { return allowed; }

        if pending.len() > 1 {
            eprintln!("\n{}", ui::bold(&format!("{} tool calls need permission:", pending.len())));
            for (n, &i) in pending.iter().enumerate() {
                eprintln!("  {}. {}", n + 1, calls[i].1);
            }
            match ask("Allow all? [y]es / [p]ick / [N]o: ").as_str() {
                "y" => return vec![true; calls.len()],
                "p" => {}
                _ => return allowed,
            }
        }

        for (n, &i) in pending.iter().enumerate() {
            let (tool, line) = &calls[i];
            // An "always" earlier in this batch covers the rest.
            if self.always.contains(*tool) {
                allowed[i] = true;
                continue;
            }
            let count = if pending.len() > 1 { format!("[{}/{}] ", n + 1, pending.len()) } else { String::new() };
            eprintln!("\n{count}{}", ui::bold(line));
            let answer = ask(if rememberable(tool) { "Allow? [y]es / [a]lways / [N]o: " } else { "Allow? [y/N]: " });
            let always = answer == "a" && rememberable(tool);
            if always {
                self.always.insert(tool.to_string());
            }
            allowed[i] = always || answer == "y";
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn batch_approval() {
        let mut p = Perms::default();
        let calls = [("read", "a".into()), ("get_url", "b".into()), ("read", "c".into())];
        let run = |p: &mut Perms, answers: &[&str]| {
            let mut it = answers.iter();
            let out = p.approve_with(&calls, |_| it.next().expect("extra prompt").to_string());
            assert!(it.next().is_none(), "unused answer");
            out
        };
        assert_eq!(run(&mut p, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &[""]), [false, false, false]);
        assert_eq!(run(&mut p, &["p", "n", "y", "y"]), [false, true, true]);
        assert_eq!(run(&mut p, &["p", "a", "a"]), [true, false, true]); // get_url can't be remembered
        assert_eq!(run(&mut p, &["y"]), [true, true, true]); // only get_url pending
    }
}
