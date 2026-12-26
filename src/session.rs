//! The conversation, held in memory: API requests and tool calls.

use crate::{
    config::{Config, Limits},
    perms, tools, ui,
};
use anyhow::{anyhow, ensure, Context, Result};
use serde_json::{json, Value};
use std::{
    io::{self, Read, Write},
    path::PathBuf,
    time::{Duration, Instant},
};

/// Added to the system prompt in unattended mode.
const UNATTENDED: &str = "This session is unattended: no one can answer questions, \
    so make reasonable assumptions, and get_url is denied. The first successful save \
    prints the patch and ends the session, so include every change in it.";

/// Whether a request failed because of a timeout.
fn timed_out(error: &ureq::Error) -> bool {
    match error {
        ureq::Error::Timeout(_) => true,
        ureq::Error::Io(e) => matches!(
            e.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ),
        _ => false,
    }
}

pub struct Session {
    base: String,
    key: String,
    model: String,
    root: PathBuf,
    hidden: tools::Hidden,
    perms: perms::Perms,
    agent: ureq::Agent,
    history: Vec<Value>,
    limits: Limits,
    /// Never ask the user anything.
    unattended: bool,
    /// Print each API request and response.
    verbose: bool,
}

impl Session {
    pub fn new(config: Config, root: PathBuf) -> Self {
        let Config {
            gateway,
            system_prompt: mut system,
            hidden_files,
            limits,
            mode,
        } = config;
        if mode.unattended {
            system = format!("{system}\n\n{UNATTENDED}");
        }
        Self {
            perms: perms::Perms::default(),
            // Responses aren't streamed, so allow a long silence before giving up.
            agent: ureq::Agent::config_builder()
                // Environment variables are not read.
                .proxy(None)
                // Keep error responses, so their body can be shown.
                .http_status_as_error(false)
                .timeout_connect(Some(Duration::from_secs(
                    limits.connect_timeout_secs as u64,
                )))
                .timeout_per_read(Some(Duration::from_secs(
                    limits.response_timeout_secs as u64,
                )))
                .build()
                .into(),
            history: vec![json!({"role": "system", "content": system})],
            base: gateway.base_url.unwrap_or_default(),
            key: gateway.api_key.unwrap_or_default(),
            model: gateway.model.unwrap_or_default(),
            root,
            hidden: hidden_files,
            limits,
            unattended: mode.unattended,
            verbose: mode.verbose,
        }
    }

    /// Send the prompt, then run tool calls until the model is done.
    pub fn send(&mut self, prompt: &str) -> Result<()> {
        ui::start(
            &self.base,
            &self.model,
            self.unattended,
            self.history[0]["content"].as_str().unwrap_or_default(),
            prompt,
        );
        self.history
            .push(json!({"role": "user", "content": prompt}));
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
        let mut body =
            json!({"model": self.model, "messages": self.history,
                "tools": tools::schema(self.unattended)});
        // Routes a project's requests to the same cache. Other providers may reject the field.
        if url.starts_with("https://api.openai.com/") {
            let id = tools::content_hash(&self.root.display().to_string());
            body["prompt_cache_key"] = json!(format!("rig-{id:016x}"));
        }
        let failed = |e: &ureq::Error| {
            (format!("request to {} failed: {e}", self.base), timed_out(e))
        };
        let mut headers = vec![("content-type", "application/json; charset=utf-8".to_string())];
        if !self.key.is_empty() {
            headers.push(("authorization", format!("Bearer {}", self.key)));
        }
        let (started, bytes) = loop {
            if self.verbose {
                // The key stays out of terminals and logs.
                let shown: Vec<(&str, &[u8])> = headers
                    .iter()
                    .map(|(name, value)| match *name {
                        "authorization" => (*name, &b"Bearer [redacted]"[..]),
                        _ => (*name, value.as_bytes()),
                    })
                    .collect();
                let sent = serde_json::to_vec(&body)?;
                ui::http(&format!("> POST {url}"), &shown, &sent);
            }
            let started = Instant::now();
            // What went wrong, and whether sending again could help.
            let mut req = self.agent.post(&url);
            for (name, value) in &headers {
                req = req.header(*name, value.as_str());
            }
            let (failure, transient) = match req.send_json(&body) {
                Ok(mut r) => {
                    let code = r.status().as_u16();
                    // Read first, so a timeout isn't reported as invalid JSON.
                    let mut bytes = Vec::new();
                    let read = r.body_mut().as_reader().read_to_end(&mut bytes);
                    // Shown even if reading failed, with whatever arrived.
                    if self.verbose {
                        let received: Vec<(&str, &[u8])> = r
                            .headers()
                            .iter()
                            .map(|(name, value)| (name.as_str(), value.as_bytes()))
                            .collect();
                        let status = format!("< {:?} {}", r.version(), r.status());
                        ui::http(&status, &received, &bytes);
                    }
                    match read {
                        _ if code >= 400 => {
                            let body = String::from_utf8_lossy(&bytes);
                            let failure = ui::api_error(code, &body, self.limits.error_chars);
                            (failure, code == 429 || code >= 500)
                        }
                        Ok(_) => break (started, bytes),
                        Err(e) => failed(&e.into()),
                    }
                }
                Err(e) => failed(&e),
            };
            let retry = transient
                && !self.unattended
                && ui::choice(&format!("{}\nRetry the request? [y/N]: ", ui::clean(&failure))) == "y";
            if !retry {
                return Err(anyhow!(failure));
            }
        };
        let res: Value = serde_json::from_slice(&bytes).context("no valid JSON from the server")?;
        ui::metadata(&res["usage"], round, started.elapsed());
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
        if let Some(text) = msg["content"].as_str().filter(|t| !t.trim().is_empty()) {
            if self.unattended && !calls.is_empty() {
                // Keep stdout for the patch.
                eprintln!("{}", ui::clean(text).trim_start_matches('\n').trim_end());
            } else {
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

        let mut choose = |patch: &str| {
            if self.unattended {
                tools::Choice::Print
            } else {
                tools::choose(patch)
            }
        };
        let mut env = tools::Env {
            root: &self.root,
            hidden: &self.hidden,
            model: &self.model,
            limits: &self.limits,
            answers: &mut answers,
            choose: &mut choose,
        };

        calls
            .iter()
            .zip(parsed)
            .map(|(call, parsed)| {
                let out = parsed
                    .and_then(|(name, args)| {
                        // ask and save have no permission prompt: answering the
                        // questions, or choosing what to do with the patch, is it.
                        let allowed = matches!(name, "ask" | "save")
                            || decisions.next().unwrap_or(false);
                        if !allowed {
                            return Ok(if self.unattended {
                                "Permission denied in unattended mode.".into()
                            } else {
                                "Permission denied by user.".into()
                            });
                        }
                        let (out, done) = tools::run(&mut env, name, &args)?;
                        if done {
                            io::stdout().flush().ok();
                            std::process::exit(0);
                        }
                        Ok(out)
                    })
                    .unwrap_or_else(|e| {
                        ui::error(&format!("tool failed: {e:#}"));
                        format!("error: {e:#}")
                    });
                json!({"role": "tool", "tool_call_id": call["id"], "content": out})
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_timeouts_can_be_retried() {
        let io = |kind| ureq::Error::from(io::Error::from(kind));
        assert!(timed_out(&io(io::ErrorKind::TimedOut)));
        assert!(timed_out(&io(io::ErrorKind::WouldBlock)));
        assert!(!timed_out(&io(io::ErrorKind::ConnectionReset)));
        // A timeout while reading the body arrives wrapped in an I/O error.
        let wrapped = ureq::Error::Timeout(ureq::Timeout::PerRead).into_io();
        assert!(timed_out(&wrapped.into()));
    }
}
