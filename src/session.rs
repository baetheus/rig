//! The conversation, held in memory: API requests and tool calls.

use crate::{limits::Limits, perms, tools, ui};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    error::Error,
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

/// The system prompt, unless the config file sets another.
pub const SYSTEM: &str = "You are a coding assistant. Paths are relative to the project root. \
    To change files, call save with a subject and the edits. If the user accepts and applies it, \
    the program exits. \
    Each round of tool calls costs the user a review, so request every call you can \
    in a single response: for example, read all relevant files at once and put all \
    edits in one save. Only wait when a call needs an earlier result. \
    When requirements are unclear, put all your questions in one ask call.";

/// Added to the system prompt in unattended mode.
pub const UNATTENDED: &str = "This session is unattended: no one can answer questions, \
    so make reasonable assumptions, and get_url is denied. The first successful save \
    prints the patch and ends the session, so include every change in it.";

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
    /// Never ask the user anything.
    pub unattended: bool,
}

impl Session {
    pub fn new(
        base: String,
        key: String,
        model: String,
        system: String,
        root: PathBuf,
        limits: Limits,
    ) -> Self {
        Self {
            perms: perms::Perms::default(),
            // Responses aren't streamed, so allow a long silence before giving up.
            agent: ureq::AgentBuilder::new()
                .timeout_connect(Duration::from_secs(limits.connect_timeout_secs as u64))
                .timeout_read(Duration::from_secs(limits.response_timeout_secs as u64))
                .build(),
            history: vec![json!({"role": "system", "content": system})],
            base,
            key,
            model,
            root,
            limits,
            prompts: 0,
            unattended: false,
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
        let mut round = 0;
        loop {
            // At the limit, the user can allow as many rounds again.
            if round > 0 && round % self.limits.rounds == 0 {
                let prompt = format!("\n{round} tool-calling rounds used. Continue? [y/N]: ");
                ensure!(
                    !self.unattended && ui::choice(&prompt) == "y",
                    "tool call limit reached"
                );
            }
            round += 1;
            let msg = self.request(round)?;
            let results = self.answer(&msg);
            self.history.push(msg);
            if results.is_empty() {
                return Ok(());
            }
            self.history.extend(results);
        }
    }

    /// Request the next message, offering to retry failures that may pass.
    fn request(&self, round: usize) -> Result<Value> {
        let url = format!("{}/chat/completions", self.base.trim_end_matches('/'));
        let mut req = self.agent.post(&url);
        if !self.key.is_empty() {
            req = req.set("Authorization", &format!("Bearer {}", self.key));
        }
        let mut body =
            json!({"model": self.model, "messages": self.history,
                "tools": tools::schema(self.unattended)});
        // Routes a project's requests to the same cache. Other providers may reject the field.
        if url.starts_with("https://api.openai.com/") {
            let id = tools::content_hash(&self.root.display().to_string());
            body["prompt_cache_key"] = json!(format!("rig-{id:016x}"));
        }
        let failed = |e: &(dyn Error + 'static)| {
            (format!("request to {} failed: {e}", self.base), timed_out(e))
        };
        let (started, bytes) = loop {
            let started = Instant::now();
            // What went wrong, and whether sending again could help.
            let (failure, transient) = match req.clone().send_json(&body) {
                Ok(r) => {
                    // Read first, so a timeout isn't reported as invalid JSON.
                    let mut bytes = Vec::new();
                    let read = r.into_reader().read_to_end(&mut bytes);
                    match read {
                        Ok(_) => break (started, bytes),
                        Err(e) => failed(&e),
                    }
                }
                Err(ureq::Error::Status(code, r)) => {
                    let body = r.into_string().unwrap_or_default();
                    let failure = ui::api_error(code, &body, self.limits.error_chars);
                    (failure, code == 429 || code >= 500)
                }
                Err(ureq::Error::Transport(e)) => failed(&e),
            };
            let retry = transient
                && !self.unattended
                && ui::choice(&format!("{}\nRetry the request? [y/N]: ", ui::clean(&failure))) == "y";
            if !retry {
                return Err(anyhow!(failure));
            }
        };
        let res: Value = serde_json::from_slice(&bytes).context("no valid JSON from the server")?;
        ui::metadata(&res["usage"], self.prompts, round, started.elapsed());
        let msg = &res["choices"][0]["message"];
        if !msg.is_object() {
            return Err(anyhow!("unexpected response: {res}"));
        }
        Ok(msg.clone())
    }

    /// Show a message and run its calls. Returns one result per call, or exits
    /// if a patch is applied.
    fn answer(&mut self, msg: &Value) -> Vec<Value> {
        let calls = msg["tool_calls"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        // With a patch to review, hold the text so it is shown right above it.
        let mut text = msg["content"].as_str().filter(|t| !t.trim().is_empty());
        if self.unattended && !calls.is_empty() {
            // Keep stdout for the patch.
            if let Some(text) = text.take() {
                eprintln!("{}", ui::clean(text));
            }
        } else if !calls.iter().any(|c| c["function"]["name"] == "save") {
            if let Some(text) = text.take() {
                ui::response(text);
            }
        }

        // Reject malformed calls first, so the user is only asked about real ones.
        let parsed: Vec<Result<(&str, Value)>> = calls
            .iter()
            .map(|call| {
                let name = call["function"]["name"].as_str().unwrap_or("");
                if !tools::NAMES.contains(&name) || (self.unattended && name == "ask") {
                    return Err(anyhow!("unknown tool '{name}'"));
                }
                let args = call["function"]["arguments"].as_str().unwrap_or("{}");
                Ok((name, serde_json::from_str(args)?))
            })
            .collect();

        // Gather all of the user's input before anything runs.
        let requests: Vec<(&str, &Value)> = parsed
            .iter()
            .flatten()
            .filter(|(name, _)| !matches!(*name, "ask" | "save"))
            .map(|(name, args)| (*name, args))
            .collect();
        let mut decisions = if self.unattended {
            perms::unattended(&requests)
        } else {
            self.perms.approve(&requests)
        }
        .into_iter();
        let questions: Vec<String> = parsed
            .iter()
            .flatten()
            .filter(|(name, _)| *name == "ask")
            .flat_map(|(_, args)| {
                tools::questions(args, self.limits.questions).unwrap_or_default()
            })
            .collect();
        let mut answers = ui::ask(&questions).into_iter();

        let results = calls
            .iter()
            .zip(parsed)
            .map(|(call, parsed)| {
                let out = parsed
                    .and_then(|(name, args)| {
                        if name == "ask" {
                            let pairs: Vec<String> = tools::questions(&args, self.limits.questions)?
                                .iter()
                                .zip(answers.by_ref())
                                .map(|(q, a)| format!("Q: {q}\nA: {a}"))
                                .collect();
                            return Ok(pairs.join("\n\n"));
                        }
                        // save has no permission prompt: the choice about the patch is it.
                        let allowed = name == "save" || decisions.next().unwrap_or(false);
                        if !allowed {
                            return Ok(if self.unattended {
                                "Permission denied in unattended mode.".into()
                            } else {
                                "Permission denied by user.".into()
                            });
                        }
                        if name == "save" {
                            let (out, done) =
                                tools::save(&self.root, &self.model, &args, |patch| {
                                    if let Some(text) = text.take() {
                                        ui::response(text);
                                    }
                                    if self.unattended {
                                        tools::Choice::Print
                                    } else {
                                        tools::choose(patch)
                                    }
                                })?;
                            if done {
                                io::stdout().flush().ok();
                                std::process::exit(0);
                            }
                            return Ok(out);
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
        results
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
