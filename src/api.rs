//! Chat Completions requests: retries, limits and verbose output.

use crate::{config::Config, tools, ui};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::{
    io::{self, Read},
    path::Path,
    time::{Duration, Instant},
};

const CONTENT_TYPE: &str = "application/json; charset=utf-8";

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

/// What went wrong, and whether sending again could help.
struct Failure {
    message: String,
    transient: bool,
}

pub struct Api {
    agent: ureq::Agent,
    base: String,
    key: String,
    model: String,
    /// Identifies the project for prompt caching.
    project: u64,
    unattended: bool,
    verbose: bool,
    max_bytes: usize,
    error_chars: usize,
    tokens: ui::TokenTotals,
}

impl Api {
    pub fn new(config: &Config, root: &Path) -> Self {
        let limits = config.limits;
        let seconds = |n: usize| Some(Duration::from_secs(n as u64));
        Self {
            agent: ureq::Agent::config_builder()
                // Environment variables are not read.
                .proxy(None)
                // The key goes to the configured server only.
                .max_redirects(0)
                // Keep error responses, so their body can be shown.
                .http_status_as_error(false)
                .timeout_connect(seconds(limits.connect_timeout_secs))
                // Responses aren't streamed, so allow a long silence before giving up.
                .timeout_per_read(seconds(limits.response_timeout_secs))
                .build()
                .into(),
            base: config.base_url.clone(),
            key: config.api_key.clone(),
            model: config.model.clone(),
            project: tools::content_hash(&root.display().to_string()),
            unattended: config.mode.unattended,
            verbose: config.mode.verbose,
            max_bytes: limits.response_bytes,
            error_chars: limits.error_chars,
            tokens: ui::TokenTotals::default(),
        }
    }

    /// Request the next message, offering to retry failures that may pass.
    pub fn request(&mut self, history: &[Value], round: usize) -> Result<Value> {
        let url = format!("{}/chat/completions", self.base.trim_end_matches('/'));
        let mut body = json!({"model": self.model, "messages": history,
                "tools": tools::schema(self.unattended)});
        // Routes a project's requests to the same cache. Other providers may reject the field.
        if url.starts_with("https://api.openai.com/") {
            body["prompt_cache_key"] = json!(format!("rig-{:016x}", self.project));
        }
        let (started, bytes) = loop {
            if self.verbose {
                self.show_request(&url, &body)?;
            }
            let started = Instant::now();
            match self.send(&url, &body) {
                Ok(bytes) => break (started, bytes),
                Err(failure) => {
                    let retry = failure.transient
                        && !self.unattended
                        && ui::choice(&format!(
                            "{}\nRetry the request? [y/N]: ",
                            ui::clean(&failure.message)
                        )) == "y";
                    if !retry {
                        return Err(anyhow!(failure.message));
                    }
                }
            }
        };
        let res: Value = serde_json::from_slice(&bytes).context("no valid JSON from the server")?;
        ui::metadata(&res["usage"], round, started.elapsed(), &mut self.tokens);
        let msg = &res["choices"][0]["message"];
        if !msg.is_object() {
            let shown: String = res.to_string().chars().take(self.error_chars).collect();
            return Err(anyhow!("unexpected response: {shown}"));
        }
        Ok(msg.clone())
    }

    fn show_request(&self, url: &str, body: &Value) -> Result<()> {
        let mut headers: Vec<(&str, &[u8])> = vec![("content-type", CONTENT_TYPE.as_bytes())];
        if !self.key.is_empty() {
            // The key stays out of terminals and logs.
            headers.push(("authorization", b"Bearer [redacted]"));
        }
        ui::http(
            &format!("> POST {url}"),
            &headers,
            &serde_json::to_vec(body)?,
        );
        Ok(())
    }

    /// Send once and return the body of a successful response.
    fn send(&self, url: &str, body: &Value) -> Result<Vec<u8>, Failure> {
        let failed = |e: ureq::Error| Failure {
            message: format!("request to {} failed: {e}", self.base),
            transient: timed_out(&e),
        };
        let mut request = self.agent.post(url).header("content-type", CONTENT_TYPE);
        if !self.key.is_empty() {
            request = request.header("authorization", format!("Bearer {}", self.key));
        }
        let mut response = request.send_json(body).map_err(failed)?;
        let code = response.status().as_u16();
        // Read first, so a timeout isn't reported as invalid JSON.
        let mut bytes = Vec::new();
        let read = response
            .body_mut()
            .as_reader()
            .take(self.max_bytes as u64 + 1)
            .read_to_end(&mut bytes);
        // Shown even if reading failed, with whatever arrived.
        if self.verbose {
            let received: Vec<(&str, &[u8])> = response
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.as_bytes()))
                .collect();
            let status = format!("< {:?} {}", response.version(), response.status());
            ui::http(&status, &received, &bytes);
        }
        if code >= 400 {
            let body = String::from_utf8_lossy(&bytes);
            return Err(Failure {
                message: ui::api_error(code, &body, self.error_chars),
                transient: code == 429 || code >= 500,
            });
        }
        if code >= 300 {
            return Err(Failure {
                message: format!("HTTP {code}: redirects are not followed; check the base URL"),
                transient: false,
            });
        }
        read.map_err(|e| failed(e.into()))?;
        if bytes.len() > self.max_bytes {
            return Err(Failure {
                message: format!("the response is over {} bytes", self.max_bytes),
                transient: false,
            });
        }
        Ok(bytes)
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
