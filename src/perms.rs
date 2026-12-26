use crate::ui;
use serde_json::Value;
use std::{
    collections::BTreeSet,
    path::{Component, Path, PathBuf},
};

/// What a yes covers: a tool, its search pattern if any, and its path.
type Target = (String, Option<String>, PathBuf);

/// None for calls that need approval every time.
fn target(tool: &str, args: &Value) -> Option<Target> {
    let pattern = match tool {
        "search" => Some(args["pattern"].as_str()?.to_string()),
        "read" | "list_tree" => None,
        _ => return None,
    };
    // "./a" and "a" are the same file.
    let path = Path::new(args["path"].as_str().unwrap_or("."))
        .components()
        .filter(|&c| c != Component::CurDir)
        .collect();
    Some((tool.to_string(), pattern, path))
}

/// Decide without asking: reading the project is allowed, and nothing else.
pub fn unattended(calls: &[(&str, &Value)]) -> Vec<bool> {
    let allowed: Vec<bool> = calls
        .iter()
        .map(|&(tool, _)| matches!(tool, "search" | "read" | "list_tree"))
        .collect();
    let lines = |wanted: bool| -> Vec<String> {
        calls
            .iter()
            .zip(&allowed)
            .filter(|&(_, &a)| a == wanted)
            .map(|(&(tool, args), _)| ui::summary(tool, args))
            .collect()
    };
    permitted_group(&lines(true));
    ui::group(&lines(false), "tool call denied", "tool calls denied");
    allowed
}

fn permitted_group(lines: &[String]) {
    ui::group(
        lines,
        "tool call already has permission",
        "tool calls already have permission",
    );
}

/// Targets that are allowed until rig exits. Nothing is stored on disk.
#[derive(Default)]
pub struct Perms { granted: BTreeSet<Target> }

impl Perms {
    /// Takes (tool, arguments) pairs and returns whether each is allowed.
    pub fn approve(&mut self, calls: &[(&str, &Value)]) -> Vec<bool> {
        self.approve_with(calls, ui::choice)
    }

    fn covers(&self, target: &Option<Target>) -> bool {
        target.as_ref().is_some_and(|t| self.granted.contains(t))
    }

    fn approve_with(&mut self, calls: &[(&str, &Value)], mut choice: impl FnMut(&str) -> String)
        -> Vec<bool> {
        let targets: Vec<Option<Target>> = calls.iter().map(|&(t, a)| target(t, a)).collect();
        let line = |i: usize| ui::summary(calls[i].0, calls[i].1);
        let mut allowed: Vec<bool> = targets.iter().map(|t| self.covers(t)).collect();
        let (permitted, pending): (Vec<usize>, Vec<usize>) =
            (0..calls.len()).partition(|&i| allowed[i]);
        let lines = |indices: &[usize]| -> Vec<String> { indices.iter().map(|&i| line(i)).collect() };
        permitted_group(&lines(&permitted));
        ui::group(&lines(&pending), "tool call needs permission", "tool calls need permission");

        if pending.len() > 1 {
            match choice("Allow all? [y]es / [p]ick / [N]o: ").as_str() {
                "y" => {
                    for &i in &pending {
                        allowed[i] = true;
                        self.granted.extend(targets[i].clone());
                    }
                    return allowed;
                }
                "p" => {}
                _ => return allowed,
            }
        }

        for (n, &i) in pending.iter().enumerate() {
            // A yes earlier in this batch covers repeats.
            if self.covers(&targets[i]) {
                allowed[i] = true;
                continue;
            }
            // A single call was just listed.
            if pending.len() > 1 {
                eprintln!("\n[{}/{}] {}", n + 1, pending.len(), line(i));
            }
            if choice("Allow? [y/N]: ") == "y" {
                allowed[i] = true;
                self.granted.extend(targets[i].clone());
            }
        }
        allowed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run(p: &mut Perms, calls: &[(&str, &Value)], answers: &[&str]) -> Vec<bool> {
        let mut it = answers.iter();
        let out = p.approve_with(calls, |_| it.next().expect("extra prompt").to_string());
        assert!(it.next().is_none(), "unused answer");
        out
    }

    #[test]
    fn unattended_only_reads() {
        let args = json!({});
        let calls = ["search", "read", "list_tree", "get_url"].map(|t| (t, &args));
        assert_eq!(unattended(&calls), [true, true, true, false]);
    }

    #[test]
    fn get_url_is_asked_every_time() {
        let (file, url) = (json!({"path": "a"}), json!({"url": "u"}));
        let again = json!({"path": "./a", "start": 2});
        let calls = [("read", &file), ("get_url", &url), ("read", &again)];
        let mut p = Perms::default();
        assert_eq!(run(&mut p, &calls, &[""]), [false, false, false]);
        assert_eq!(run(&mut p, &calls, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &calls, &["n"]), [true, false, true]);
        assert_eq!(run(&mut p, &calls, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &calls, &[""]), [true, false, true]);

        let mut p = Perms::default();
        assert_eq!(run(&mut p, &calls, &["p", "n", "y", "y"]), [false, true, true]);
        let mut p = Perms::default();
        assert_eq!(run(&mut p, &calls, &["p", "y", "n"]), [true, false, true]);
    }

    #[test]
    fn a_yes_covers_only_the_same_target() {
        let mut p = Perms::default();
        let first = json!({"pattern": "x"});
        let same = json!({"pattern": "x", "path": ".", "after": 2});
        let other = json!({"pattern": "y"});
        assert_eq!(run(&mut p, &[("search", &first)], &["y"]), [true]);
        assert_eq!(run(&mut p, &[("search", &same)], &[]), [true]);
        assert_eq!(run(&mut p, &[("search", &other)], &["n"]), [false]);
        assert_eq!(run(&mut p, &[("list_tree", &first)], &["n"]), [false]);
    }
}
