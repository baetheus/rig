//! The conversation, held in memory, and the handling of tool calls.

use crate::{
    config::{Config, SYSTEM, UNATTENDED},
    net, perms,
    tools::{self, Gate, Parsed},
    ui::{self, Choice, User},
};
use anyhow::{ensure, Result};
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};

/// What came of answering a message.
enum Outcome {
    /// One result per tool call. None means the model has finished.
    Continue(Vec<Value>),
    /// A patch was applied, saved or printed.
    Done,
}

#[derive(Clone, Copy, Default)]
pub struct SessionTotals {
    pub steps: usize,
    pub tools: net::Traffic,
    pub patch: Option<ui::PatchTotals>,
}

struct ToolFailure {
    line: String,
    description: String,
    error: anyhow::Error,
}

pub struct Session {
    config: Config,
    root: PathBuf,
    perms: perms::Perms,
    agent: ureq::Agent,
    history: Vec<Value>,
    totals: SessionTotals,
}

impl Session {
    pub fn new(config: Config, root: PathBuf) -> Self {
        let mut system = config
            .system_prompt
            .as_deref()
            .unwrap_or(SYSTEM)
            .to_string();
        if config.mode.unattended {
            let addition = config.unattended_prompt.as_deref().unwrap_or(UNATTENDED);
            system = format!("{system}\n\n{addition}");
        }
        let agent = net::agent(
            net::Timeouts {
                global: Some(Duration::from_secs(config.limits.url_timeout_secs as u64)),
                ..net::Timeouts::default()
            },
            true,
        );
        Self {
            history: vec![json!({"role": "system", "content": system})],
            perms: perms::Perms::default(),
            agent,
            config,
            root,
            totals: SessionTotals::default(),
        }
    }

    pub fn totals(&self) -> SessionTotals {
        self.totals
    }

    /// Send the prompt, then run tool calls until the model is done. `model`
    /// takes the history and round number and returns the next message.
    pub fn send(
        &mut self,
        prompt: &str,
        user: &mut dyn User,
        mut model: impl FnMut(&[Value], usize, &mut dyn User) -> Result<Value>,
    ) -> Result<()> {
        let system = self.history[0]["content"].as_str().unwrap_or_default();
        ui::start(&self.config, system, prompt);
        self.history
            .push(json!({"role": "user", "content": prompt}));
        let mut round = 0;
        loop {
            // At the limit, the user can allow as many rounds again.
            if round > 0 && round % self.config.limits.rounds == 0 {
                let prompt = format!("\n{round} tool-calling rounds used. Continue? [y/N]: ");
                ensure!(
                    !self.config.mode.unattended && user.choice(&prompt) == "y",
                    "tool call limit reached"
                );
            }
            round += 1;
            self.totals.steps = round;
            let msg = model(&self.history, round, user)?;
            match self.answer(&msg, user) {
                Outcome::Done => return Ok(()),
                Outcome::Continue(results) => {
                    self.history.push(msg);
                    if results.is_empty() {
                        return Ok(());
                    }
                    self.history.extend(results);
                }
            }
        }
    }

    /// Show a message and run its calls.
    fn answer(&mut self, msg: &Value, user: &mut dyn User) -> Outcome {
        let unattended = self.config.mode.unattended;
        let calls = msg["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        if let Some(text) = msg["content"].as_str().filter(|t| !t.trim().is_empty()) {
            if calls.is_empty() {
                ui::response(text);
            } else {
                // Keep stdout for the final response or patch, even interactively.
                ui::commentary(text);
            }
        }

        // Reject malformed calls first, so the user is only asked about real ones.
        let parsed: Vec<Result<Parsed>> = calls
            .iter()
            .map(|call| {
                let name = call["function"]["name"].as_str().unwrap_or("");
                let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
                Parsed::new(name, arguments, unattended, &self.config.limits)
            })
            .collect();

        // Gather all of the user's input before anything runs.
        let gated: Vec<&Parsed> = parsed
            .iter()
            .flatten()
            .filter(|p| p.tool.gate != Gate::Free)
            .collect();
        let mut decisions = if unattended {
            perms::unattended(&gated)
        } else {
            self.perms.approve(&gated, |prompt| user.choice(prompt))
        }
        .into_iter();
        let questions: Vec<String> = parsed
            .iter()
            .flatten()
            .flat_map(Parsed::questions)
            .cloned()
            .collect();
        let mut answers = user.ask(&questions).into_iter();

        let mut choose = |patch: &str| {
            if unattended {
                Choice::Print
            } else {
                user.choose(patch, &self.config.pager)
            }
        };
        let mut env = tools::Env {
            root: &self.root,
            hidden: &self.config.hidden_files,
            model: &self.config.model,
            limits: &self.config.limits,
            agent: &self.agent,
            answers: &mut answers,
            choose: &mut choose,
            traffic: &mut self.totals.tools,
            patch: &mut self.totals.patch,
        };

        let mut results = Vec::new();
        let mut failures = Vec::new();
        for (index, (call, parsed)) in calls.iter().zip(parsed).enumerate() {
            let out = match parsed {
                Ok(parsed) => {
                    let allowed =
                        parsed.tool.gate == Gate::Free || decisions.next().unwrap_or(false);
                    if allowed {
                        let line = parsed.summary();
                        match parsed.run(&mut env) {
                            Ok(reply) => Ok(reply),
                            Err(error) => {
                                let description =
                                    parsed.error_description(&error, env.root, env.hidden);
                                Err(ToolFailure {
                                    line,
                                    description,
                                    error,
                                })
                            }
                        }
                    } else if unattended {
                        Ok(("Permission denied in unattended mode.".into(), false))
                    } else {
                        Ok(("Permission denied by user.".into(), false))
                    }
                }
                Err(error) => {
                    let name = call["function"]["name"].as_str().unwrap_or("");
                    let arguments = call["function"]["arguments"].as_str().unwrap_or("{}");
                    let line = tools::summary(name, arguments);
                    let description = tools::parse_error_description(name, &error);
                    Err(ToolFailure {
                        line,
                        description,
                        error,
                    })
                }
            };
            let (out, done) = match out {
                Ok(reply) => reply,
                Err(failure) => {
                    let field = |value: Option<&Value>| match value {
                        Some(Value::String(s)) => format!("{s:?}"),
                        Some(value) => value.to_string(),
                        None => "<missing>".into(),
                    };
                    let detail = format!(
                        "{:#}\n  call {}/{}; id: {}; name: {}\n  raw arguments: {}",
                        failure.error,
                        index + 1,
                        calls.len(),
                        field(call.get("id")),
                        field(call.pointer("/function/name")),
                        field(call.pointer("/function/arguments")),
                    );
                    failures.push((failure.line, failure.description));
                    (format!("error: {detail}"), false)
                }
            };
            if done {
                ui::tool_failures(&failures);
                return Outcome::Done;
            }
            results.push(json!({"role": "tool", "tool_call_id": call["id"], "content": out}));
        }
        ui::tool_failures(&failures);
        Outcome::Continue(results)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::testing::project;

    /// A user with scripted answers, who applies every patch.
    struct Script {
        choices: Vec<&'static str>,
    }

    impl User for Script {
        fn choice(&mut self, _: &str) -> String {
            assert!(!self.choices.is_empty(), "extra prompt");
            self.choices.remove(0).into()
        }
        fn ask(&mut self, questions: &[String]) -> Vec<String> {
            questions.iter().map(|q| format!("re {q}")).collect()
        }
        fn choose(&mut self, _: &str, _: &str) -> Choice {
            Choice::Apply
        }
    }

    /// A message from the model that makes these calls.
    fn calls(list: &[(&str, Value)]) -> Value {
        let calls: Vec<Value> = list
            .iter()
            .enumerate()
            .map(|(i, (name, args))| {
                json!({"id": i.to_string(),
                    "function": {"name": name, "arguments": args.to_string()}})
            })
            .collect();
        json!({"role": "assistant", "content": null, "tool_calls": calls})
    }

    #[test]
    fn unattended_adds_its_prompt_to_the_system_prompt() {
        let mut config = Config {
            system_prompt: Some("base".into()),
            unattended_prompt: Some("limits".into()),
            ..Config::default()
        };
        config.mode.unattended = true;
        let session = Session::new(config, PathBuf::new());
        assert_eq!(session.history[0]["content"], "base\n\nlimits");
    }

    #[test]
    fn decisions_reach_the_right_calls() {
        let (_tmp, root) = project(&[("a", "alpha\n"), ("b", "beta\n")]);
        let mut session = Session::new(Config::default(), root);
        let first = calls(&[
            ("read", json!({"path": "a"})),
            ("ask", json!({"questions": ["q"]})),
            ("nope", json!({})),
            ("read", json!({"path": "b"})),
            ("get_url", json!({"url": "http://example.com"})),
        ]);
        let last = json!({"role": "assistant", "content": "done"});
        let mut replies = vec![first, last].into_iter();
        let mut user = Script {
            choices: vec!["p", "n", "y", "n"],
        };
        session
            .send("p", &mut user, |_, _, _| Ok(replies.next().unwrap()))
            .unwrap();
        assert!(user.choices.is_empty());
        assert_eq!(session.totals.steps, 2);
        let results: Vec<&str> = session
            .history
            .iter()
            .filter(|m| m["role"] == "tool")
            .map(|m| m["content"].as_str().unwrap())
            .collect();
        assert_eq!(results.len(), 5);
        assert_eq!(results[0], "Permission denied by user.");
        assert_eq!(results[1], "Q: q\nA: re q");
        assert!(results[2].starts_with("error: unknown tool"));
        assert!(results[3].contains("beta"));
        assert_eq!(results[4], "Permission denied by user.");
    }

    #[test]
    fn an_applied_patch_ends_the_run() {
        let (_tmp, root) = project(&[("a", "alpha\n")]);
        let mut session = Session::new(Config::default(), root.clone());
        let change = json!({"type": "create", "path": "x", "content": ""});
        let reply = calls(&[
            ("save", json!({"subject": "s", "changes": [change]})),
            ("read", json!({"path": "a"})),
        ]);
        let mut replies = vec![reply].into_iter();
        let mut user = Script { choices: vec!["y"] };
        session
            .send("p", &mut user, |_, _, _| Ok(replies.next().unwrap()))
            .unwrap();
        assert!(root.join("x").exists());
        assert_eq!(session.totals.steps, 1);
        let patch = session.totals.patch.expect("missing patch totals");
        assert_eq!(patch.files_added, 1);
        assert_eq!(patch.lines_added, 0);
    }

    #[test]
    fn tool_errors_include_call_context() {
        let (_tmp, root) = project(&[]);
        let mut session = Session::new(Config::default(), root);
        let msg = json!({
            "role": "assistant",
            "content": null,
            "tool_calls": [{
                "id": "broken-call",
                "function": {"name": "read", "arguments": r#"{"path":"unterminated}"#}
            }]
        });
        let mut user = Script { choices: vec![] };
        let Outcome::Continue(results) = session.answer(&msg, &mut user) else {
            panic!("malformed tool call ended the session");
        };
        let out = results[0]["content"].as_str().unwrap();
        assert!(out.starts_with("error: "), "{out}");
        for expected in [
            "call 1/1",
            r#"id: "broken-call""#,
            r#"name: "read""#,
            "raw arguments:",
            r#"{\"path\":\"unterminated}"#,
        ] {
            assert!(out.contains(expected), "missing {expected:?} in {out}");
        }
    }
}
