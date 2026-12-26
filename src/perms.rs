use crate::ui::ask;
use std::collections::BTreeSet;

/// Tools that are always allowed until rig exits. Nothing is stored on disk.
#[derive(Default)]
pub struct Perms { always: BTreeSet<String> }

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Decision {
    Deny,
    Once,
    /// Covered by an "always" grant.
    Always,
}

fn rememberable(tool: &str) -> bool {
    matches!(tool, "read" | "search" | "list_tree")
}

impl Perms {
    /// Takes (tool, summary) pairs and returns one decision for each.
    pub fn approve(&mut self, calls: &[(&str, String)]) -> Vec<Decision> {
        self.approve_with(calls, ask)
    }

    fn approve_with(&mut self, calls: &[(&str, String)], mut ask: impl FnMut(&str) -> String)
        -> Vec<Decision> {
        let mut decisions: Vec<Decision> = calls
            .iter()
            .map(|(t, _)| if self.always.contains(*t) { Decision::Always } else { Decision::Deny })
            .collect();
        let permitted: Vec<&str> = calls
            .iter()
            .zip(&decisions)
            .filter(|(_, &d)| d == Decision::Always)
            .map(|((_, line), _)| line.as_str())
            .collect();
        if !permitted.is_empty() {
            let s = if permitted.len() == 1 { "" } else { "s" };
            eprintln!("\n{} tool call{s} already permitted:", permitted.len());
            for line in &permitted {
                eprintln!("  {line}");
            }
        }
        let pending: Vec<usize> = (0..calls.len()).filter(|&i| decisions[i] == Decision::Deny).collect();
        if pending.is_empty() { return decisions; }

        if pending.len() > 1 {
            eprintln!("\n{} tool calls need permission:", pending.len());
            for (n, &i) in pending.iter().enumerate() {
                eprintln!("  {}. {}", n + 1, calls[i].1);
            }
            // "Always" is only offered if every waiting call can be remembered.
            let can_remember = pending.iter().all(|&i| rememberable(calls[i].0));
            let prompt = if can_remember {
                "Allow all? [y]es / [a]lways / [p]ick / [N]o: "
            } else {
                "Allow all? [y]es / [p]ick / [N]o: "
            };
            match ask(prompt).as_str() {
                "y" => {
                    for &i in &pending { decisions[i] = Decision::Once; }
                    return decisions;
                }
                "a" if can_remember => {
                    for &i in &pending {
                        self.always.insert(calls[i].0.to_string());
                        decisions[i] = Decision::Always;
                    }
                    return decisions;
                }
                "p" => {}
                _ => return decisions,
            }
        }

        for (n, &i) in pending.iter().enumerate() {
            let (tool, line) = &calls[i];
            // An "always" earlier in this batch covers the rest.
            if self.always.contains(*tool) {
                decisions[i] = Decision::Always;
                continue;
            }
            let count = if pending.len() > 1 { format!("[{}/{}] ", n + 1, pending.len()) } else { String::new() };
            eprintln!("\n{count}{line}");
            let answer = ask(if rememberable(tool) { "Allow? [y]es / [a]lways / [N]o: " } else { "Allow? [y/N]: " });
            if answer == "a" && rememberable(tool) {
                self.always.insert(tool.to_string());
                decisions[i] = Decision::Always;
            } else if answer == "y" {
                decisions[i] = Decision::Once;
            }
        }
        decisions
    }
}

#[cfg(test)]
mod tests {
    use super::{Decision::{Always, Deny, Once}, *};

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
        assert_eq!(run(&mut p, &["y"]), [Once, Once, Once]);
        assert_eq!(run(&mut p, &[""]), [Deny, Deny, Deny]);
        assert_eq!(run(&mut p, &["a"]), [Deny, Deny, Deny]); // not offered with get_url
        assert_eq!(run(&mut p, &["p", "n", "y", "y"]), [Deny, Once, Once]);
        assert_eq!(run(&mut p, &["p", "a", "a"]), [Always, Deny, Always]); // get_url can't be remembered
        assert_eq!(run(&mut p, &["y"]), [Always, Once, Always]); // only get_url pending
    }

    #[test]
    fn a_group_can_be_always_allowed() {
        let mut p = Perms::default();
        let calls = [("search", "a".into()), ("list_tree", "b".into())];
        assert_eq!(p.approve_with(&calls, |_| "a".to_string()), [Always, Always]);
        assert_eq!(p.approve_with(&calls, |_| panic!("extra prompt")), [Always, Always]);
    }
}
