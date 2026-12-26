//! The conversation, held in memory: API requests and tool calls.

use crate::{limits::Limits, perms::{self, Decision}, tools, ui};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::{
    error::Error,
    fmt,
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

const SYSTEM: &str = "You are a coding assistant. Paths are relative to the project root. \
    To change files, call save with a subject and the edits. If the user accepts and applies it, \
    the program exits. \
    Each round of tool calls costs the user a review, so request every call you can \
    in a single response: for example, read all relevant files at once and put all \
    edits in one save. Only wait when a call needs an earlier result. \
    When requirements are unclear, ask all your questions in one clarify call.";

/// The connection to the model timed out, so the request can be retried.
#[derive(Debug)]
struct TimedOut(String);

impl fmt::Display for TimedOut {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for TimedOut {}

/// Whether an error, or anything that caused it, is an I/O timeout.
fn timed_out(error: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(error), |&e| e.source()).any(|e| {
        e.downcast_ref::<io::Error>().is_some_and(|e| {
            matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            )
        })
    })
}

pub struct Session {
    base: String,
    key: String,
    model: String,
    root: PathBuf,
    perms: perms::Perms,
    agent: ureq::Agent,
    history: Vec<Value>,
    limits: Limits,
    /// Prompts sent so far, including ones that failed.
    prompts: usize,
}

impl Session {
    pub fn new(base: String, key: String, model: String, root: PathBuf, limits: Limits) -> Self {
        Self {
            perms: perms::Perms::default(),
            // Responses aren't streamed, so allow a long silence before giving up.
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(limits.connect_timeout_secs as u64))
                .timeout_read(Duration::from_secs(limits.response_timeout_secs as u64))
                .build(),
            history: vec![json!({"role": "system", "content": SYSTEM})],
            base,
            key,
            model,
            root,
            limits,
            prompts: 0,
        }
    }

    /// Add a prompt and answer it. A turn that fails is dropped.
    pub fn send(&mut self, prompt: &str) -> Result<()> {
        let start = self.history.len();
        self.prompts += 1;
        self.history
            .push(json!({"role": "user", "content": prompt}));
        let result = self.turn();
        if result.is_err() {
            self.history.truncate(start);
        }
        result
    }

    /// Request messages and run their tool calls until the model is done.
    fn turn(&mut self) -> Result<()> {
        for round in 1..=self.limits.rounds {
            let msg = self.complete(round)?;
            let (results, applied) = self.answer(&msg);
            self.history.push(msg);
            if applied {
                io::stdout().flush().ok();
                std::process::exit(0);
            }
            if results.is_empty() {
                return Ok(());
            }
            self.history.extend(results);
        }
        Err(anyhow!("tool call limit reached"))
    }

    /// Request the next message, offering to retry if the connection times out.
    fn complete(&self, round: usize) -> Result<Value> {
        loop {
            let e = match self.request(round) {
                Ok(msg) => return Ok(msg),
                Err(e) => e,
            };
            let retry = e.downcast_ref::<TimedOut>().is_some_and(|t| {
                ui::ask(&format!("{}\nRetry the request? [y/N]: ", ui::clean(&t.0))) == "y"
            });
            if !retry {
                return Err(e);
            }
        }
    }

    fn request(&self, round: usize) -> Result<Value> {
        let url = format!("{}/chat/completions", self.base.trim_end_matches('/'));
        let mut req = self.agent.post(&url);
        if !self.key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.key));
        }
        let mut body =
            json!({"model": self.model, "messages": self.history, "tools": tools::schema()});
        // Routes a project's requests to the same cache. Other providers may reject the field.
        if url.starts_with("https://api.openai.com/") {
            let id = tools::content_hash(&self.root.display().to_string());
            body["prompt_cache_key"] = json!(format!("rig-{id:016x}"));
        }
        let started = Instant::now();
        let res: Value = match req.send_json(body) {
            Ok(r) => {
                // Read first, so a timeout isn't reported as invalid JSON.
                let mut bytes = Vec::new();
                r.into_reader()
                    .read_to_end(&mut bytes)
                    .map_err(|e| self.failure(&e))?;
                serde_json::from_slice(&bytes).context("no valid JSON from the server")?
            }
            Err(ureq::Error::Status(code, r)) => {
                return Err(anyhow!(ui::api_error(
                    code,
                    &r.into_string().unwrap_or_default(),
                    self.limits.error_chars
                )));
            }
            Err(ureq::Error::Transport(e)) => return Err(self.failure(&e)),
        };
        ui::metadata(&res["usage"], self.prompts, round, started.elapsed());
        let msg = &res["choices"][0]["message"];
        if !msg.is_object() {
            return Err(anyhow!("unexpected response: {res}"));
        }
        Ok(msg.clone())
    }

    fn failure(&self, error: &(dyn Error + 'static)) -> anyhow::Error {
        let text = format!("request to {} failed: {error}", self.base);
        if timed_out(error) {
            TimedOut(text).into()
        } else {
            anyhow!(text)
        }
    }

    /// Show a message and run its calls. Returns one result per call, and
    /// whether a patch was applied.
    fn answer(&mut self, msg: &Value) -> (Vec<Value>, bool) {
        let calls = msg["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        // With a patch to review, hold the text so it is shown right above it.
        let mut text = msg["content"].as_str().filter(|t| !t.trim().is_empty());
        if !calls.iter().any(|c| c["function"]["name"] == "save") {
            if let Some(text) = text.take() {
                ui::response(text);
            }
        }

        // Reject malformed calls first, so the user is only asked about real ones.
        let parsed: Vec<Result<(&str, Value)>> = calls
            .iter()
            .map(|call| {
                let name = call["function"]["name"].as_str().unwrap_or("");
                if !tools::NAMES.contains(&name) {
                    return Err(anyhow!("unknown tool '{name}'"));
                }
                let args = call["function"]["arguments"].as_str().unwrap_or("{}");
                Ok((name, serde_json::from_str(args)?))
            })
            .collect();

        // Gather all of the user's input before anything runs.
        let requests: Vec<(&str, String)> = parsed
            .iter()
            .flatten()
            .filter(|(name, _)| !matches!(*name, "clarify" | "save"))
            .map(|(name, args)| (*name, ui::summary(name, args)))
            .collect();
        let mut decisions = self.perms.approve(&requests).into_iter();
        let questions: Vec<String> = parsed
            .iter()
            .flatten()
            .filter(|(name, _)| *name == "clarify")
            .flat_map(|(_, args)| {
                tools::questions(args, self.limits.questions).unwrap_or_default()
            })
            .collect();
        let mut answers = ui::clarify(&questions).into_iter();

        let mut applied = false;
        let results = calls
            .iter()
            .zip(parsed)
            .map(|(call, parsed)| {
                let out = parsed
                    .and_then(|(name, args)| {
                        if name == "clarify" {
                            let pairs: Vec<String> = tools::questions(&args, self.limits.questions)?
                                .iter()
                                .zip(answers.by_ref())
                                .map(|(q, a)| format!("Q: {q}\nA: {a}"))
                                .collect();
                            return Ok(pairs.join("\n\n"));
                        }
                        // save has no permission prompt: the choice about the patch is it.
                        let decision = if name == "save" {
                            Decision::Once
                        } else {
                            decisions.next().unwrap_or(Decision::Deny)
                        };
                        if decision == Decision::Deny {
                            return Ok("Permission denied by user.".into());
                        }
                        if applied {
                            return Ok("Skipped: a patch was applied and rig is exiting.".into());
                        }
                        if name == "save" {
                            let (out, done) =
                                tools::save(&self.root, &self.model, &args, |patch| {
                                    if let Some(text) = text.take() {
                                        ui::response(text);
                                    }
                                    tools::choose(patch)
                                })?;
                            applied = done;
                            return Ok(out);
                        }
                        if decision == Decision::Always {
                            eprintln!("  always allowed: {}", ui::summary(name, &args));
                        }
                        tools::run(&self.root, name, &args, &self.limits)
                    })
                    .unwrap_or_else(|e| {
                        ui::error(&format!("tool failed: {e:#}"));
                        format!("error: {e:#}")
                    });
                json!({"role": "tool", "tool_call_id": call["id"], "content": out})
            })
            .collect();
        // Still unshown if the patch couldn't be built.
        if let Some(text) = text {
            ui::response(text);
        }
        (results, applied)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_timeouts_can_be_retried() {
        assert!(timed_out(&io::Error::from(io::ErrorKind::TimedOut)));
        assert!(timed_out(&io::Error::from(io::ErrorKind::WouldBlock)));
        assert!(!timed_out(&io::Error::from(io::ErrorKind::ConnectionReset)));
    }
}
