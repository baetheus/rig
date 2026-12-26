use crate::{
    tools::{Gate, Parsed},
    ui,
};
use std::{collections::BTreeSet, path::PathBuf};

/// What a yes covers: a tool, its search pattern if any, and its path.
type Target = (&'static str, Option<String>, PathBuf);

/// Decide without asking: reading the project is allowed, and nothing else.
pub fn unattended(calls: &[&Parsed]) -> Vec<bool> {
    let allowed: Vec<bool> = calls
        .iter()
        .map(|call| call.tool.gate == Gate::Once)
        .collect();
    let lines = |wanted: bool| -> Vec<String> {
        calls
            .iter()
            .zip(&allowed)
            .filter(|&(_, &a)| a == wanted)
            .map(|(call, _)| call.summary())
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
pub struct Perms {
    granted: BTreeSet<Target>,
}

impl Perms {
    fn covers(&self, target: &Option<Target>) -> bool {
        target.as_ref().is_some_and(|t| self.granted.contains(t))
    }

    /// Returns whether each call is allowed, asking through `choice`.
    pub fn approve(
        &mut self,
        calls: &[&Parsed],
        mut choice: impl FnMut(&str) -> String,
    ) -> Vec<bool> {
        let targets: Vec<Option<Target>> = calls.iter().map(|call| call.target()).collect();
        let line = |i: usize| calls[i].summary();
        let mut allowed: Vec<bool> = targets.iter().map(|t| self.covers(t)).collect();
        let (permitted, pending): (Vec<usize>, Vec<usize>) =
            (0..calls.len()).partition(|&i| allowed[i]);
        let lines =
            |indices: &[usize]| -> Vec<String> { indices.iter().map(|&i| line(i)).collect() };
        permitted_group(&lines(&permitted));
        ui::group(
            &lines(&pending),
            "tool call needs permission",
            "tool calls need permission",
        );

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
    use crate::config::Limits;
    use serde_json::{json, Value};

    fn parsed(calls: &[(&str, &Value)]) -> Vec<Parsed> {
        let limits = Limits::default();
        calls
            .iter()
            .map(|(name, args)| Parsed::new(name, &args.to_string(), false, &limits).unwrap())
            .collect()
    }

    fn run(p: &mut Perms, calls: &[(&str, &Value)], answers: &[&str]) -> Vec<bool> {
        let calls = parsed(calls);
        let calls: Vec<&Parsed> = calls.iter().collect();
        let mut it = answers.iter();
        let out = p.approve(&calls, |_| it.next().expect("extra prompt").to_string());
        assert!(it.next().is_none(), "unused answer");
        out
    }

    #[test]
    fn unattended_only_reads() {
        let search = json!({"pattern": "x"});
        let read = json!({"path": "a"});
        let list = json!({});
        let url = json!({"url": "http://u"});
        let calls = parsed(&[
            ("search", &search),
            ("read", &read),
            ("list_tree", &list),
            ("get_url", &url),
        ]);
        let calls: Vec<&Parsed> = calls.iter().collect();
        assert_eq!(unattended(&calls), [true, true, true, false]);
    }

    #[test]
    fn get_url_is_asked_every_time() {
        let (file, url) = (json!({"path": "a"}), json!({"url": "http://u"}));
        let again = json!({"path": "./a", "start": 2});
        let calls = [("read", &file), ("get_url", &url), ("read", &again)];
        let mut p = Perms::default();
        assert_eq!(run(&mut p, &calls, &[""]), [false, false, false]);
        assert_eq!(run(&mut p, &calls, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &calls, &["n"]), [true, false, true]);
        assert_eq!(run(&mut p, &calls, &["y"]), [true, true, true]);
        assert_eq!(run(&mut p, &calls, &[""]), [true, false, true]);

        let mut p = Perms::default();
        assert_eq!(
            run(&mut p, &calls, &["p", "n", "y", "y"]),
            [false, true, true]
        );
        let mut p = Perms::default();
        assert_eq!(run(&mut p, &calls, &["p", "y", "n"]), [true, false, true]);
    }

    #[test]
    fn a_yes_covers_only_the_same_target() {
        let mut p = Perms::default();
        let first = json!({"pattern": "x"});
        let same = json!({"pattern": "x", "path": ".", "after": 2});
        let other = json!({"pattern": "y"});
        let list = json!({});
        assert_eq!(run(&mut p, &[("search", &first)], &["y"]), [true]);
        assert_eq!(run(&mut p, &[("search", &same)], &[]), [true]);
        assert_eq!(run(&mut p, &[("search", &other)], &["n"]), [false]);
        assert_eq!(run(&mut p, &[("list_tree", &list)], &["n"]), [false]);
    }
}
