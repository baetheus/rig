//! Chat Completions requests: retries, limits and verbose output.

use crate::{
    config::Config,
    content_hash, net, tools,
    ui::{self, User},
};
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::{
    io,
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

/// Run attempts until one succeeds or the user declines a transient retry.
fn retry<T>(
    unattended: bool,
    user: &mut dyn User,
    mut attempt: impl FnMut() -> Result<T, Failure>,
) -> Result<T> {
    loop {
        match attempt() {
            Ok(value) => return Ok(value),
            Err(failure) => {
                let again = failure.transient
                    && !unattended
                    && user.choice(&format!(
                        "{}\nRetry the request? [y/N]: ",
                        ui::clean(&failure.message)
                    )) == "y";
                if !again {
                    return Err(anyhow!(failure.message));
                }
            }
        }
    }
}

fn status_failure(code: u16, body: &str, error_chars: usize) -> Option<Failure> {
    if code >= 400 {
        Some(Failure {
            message: ui::api_error(code, body, error_chars),
            transient: matches!(code, 408 | 429) || code >= 500,
        })
    } else if code >= 300 {
        Some(Failure {
            message: format!(
                "The API server returned HTTP {}; redirects are not followed. Check the base URL.",
                net::status(code)
            ),
            transient: false,
        })
    } else {
        None
    }
}

fn size_failure(actual: usize, max_bytes: usize) -> Option<Failure> {
    (actual > max_bytes).then(|| Failure {
        message: format!(
            "The API response exceeded the configured response_bytes limit of {max_bytes} bytes. \
             Increase the limit or use a provider that returns smaller responses."
        ),
        transient: false,
    })
}

/// Headers used for verbose logging; the real key is never included.
fn request_headers(key: &str) -> Vec<(&'static str, &'static [u8])> {
    let mut headers: Vec<(&str, &[u8])> = vec![("content-type", CONTENT_TYPE.as_bytes())];
    if !key.is_empty() {
        headers.push(("authorization", b"Bearer [redacted]"));
    }
    headers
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
    traffic: net::Traffic,
}

impl Api {
    pub fn new(config: &Config, root: &Path) -> Self {
        let limits = config.limits;
        let seconds = |n: usize| Some(Duration::from_secs(n as u64));
        Self {
            agent: net::agent(
                net::Timeouts {
                    connect: seconds(limits.connect_timeout_secs),
                    // Responses aren't streamed, so allow a long silence before giving up.
                    response: seconds(limits.response_timeout_secs),
                    global: None,
                },
                // Keep error responses, so their body can be shown.
                false,
            ),
            base: config.base_url.clone(),
            key: config.api_key.clone(),
            model: config.model.clone(),
            project: content_hash(&root.display().to_string()),
            unattended: config.mode.unattended,
            verbose: config.mode.verbose,
            max_bytes: limits.response_bytes,
            error_chars: limits.error_chars,
            tokens: ui::TokenTotals::default(),
            traffic: net::Traffic::default(),
        }
    }

    pub fn totals(&self) -> (ui::TokenTotals, net::Traffic) {
        (self.tokens, self.traffic)
    }

    /// Request the next message, offering to retry failures that may pass.
    pub fn request(
        &mut self,
        history: &[Value],
        round: usize,
        user: &mut dyn User,
    ) -> Result<Value> {
        let url = format!("{}/chat/completions", self.base.trim_end_matches('/'));
        let mut body = json!({"model": self.model, "messages": history,
                "tools": tools::schema(self.unattended)});
        // Routes a project's requests to the same cache. Other providers may reject the field.
        if net::is_openai(&url) {
            body["prompt_cache_key"] = json!(format!("rig-{:016x}", self.project));
        }
        let (started, bytes) = retry(self.unattended, user, || {
            if self.verbose {
                self.show_request(&url, &body).map_err(|e| Failure {
                    message: format!("The API request could not be prepared for display: {e}"),
                    transient: false,
                })?;
            }
            let started = Instant::now();
            self.send(&url, &body).map(|bytes| (started, bytes))
        })?;
        let res: Value = serde_json::from_slice(&bytes)
            .context("The API server returned a response that was not valid JSON")?;
        ui::metadata(&res["usage"], round, started.elapsed(), &mut self.tokens);
        if res["choices"][0]["finish_reason"].as_str() == Some("length") {
            ui::warning("the model response was truncated at its output limit");
        }
        let msg = &res["choices"][0]["message"];
        if !msg.is_object() {
            let shown: String = res.to_string().chars().take(self.error_chars).collect();
            return Err(anyhow!(
                "The API response did not contain an object at choices[0].message. \
                 Response (truncated): {shown}"
            ));
        }
        Ok(msg.clone())
    }

    fn show_request(&self, url: &str, body: &Value) -> Result<()> {
        // The key stays out of terminals and logs.
        ui::http(
            &format!("> POST {url}"),
            &request_headers(&self.key),
            &serde_json::to_vec(body)?,
        );
        Ok(())
    }

    /// Send once and return the body of a successful response.
    fn send(&mut self, url: &str, body: &Value) -> Result<Vec<u8>, Failure> {
        let body = serde_json::to_vec(body).map_err(|e| Failure {
            message: format!("could not encode the request: {e}"),
            transient: false,
        })?;
        // Count each attempt, even if the connection or response later fails.
        self.traffic.add_sent(body.len());
        let base = self.base.clone();
        let failed = move |e: ureq::Error| {
            let transient = timed_out(&e);
            let message = if transient {
                format!(
                    "The API request to {base} timed out: {e}. Check the connection or increase \
                     the configured timeouts."
                )
            } else {
                format!(
                    "The API request to {base} failed before a complete response was received: {e}. \
                     Check the base URL, network connection, and TLS configuration."
                )
            };
            Failure { message, transient }
        };
        let mut request = self.agent.post(url).header("content-type", CONTENT_TYPE);
        if !self.key.is_empty() {
            request = request.header("authorization", format!("Bearer {}", self.key));
        }
        let mut response = request.send(body.as_slice()).map_err(&failed)?;
        let code = response.status().as_u16();
        // Read first, so a timeout isn't reported as invalid JSON.
        let mut bytes = Vec::new();
        let read = net::read_capped(response.body_mut().as_reader(), self.max_bytes, &mut bytes);
        // Keep partial bodies from failed reads, and bodies from failed HTTP statuses.
        self.traffic.add_received(bytes.len());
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
        if let Some(failure) =
            status_failure(code, &String::from_utf8_lossy(&bytes), self.error_chars)
        {
            return Err(failure);
        }
        read.map_err(|e| failed(e.into()))?;
        if let Some(failure) = size_failure(bytes.len(), self.max_bytes) {
            return Err(failure);
        }
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::Choice;

    struct Script(Vec<&'static str>);

    impl User for Script {
        fn choice(&mut self, _: &str) -> String {
            assert!(!self.0.is_empty(), "extra prompt");
            self.0.remove(0).into()
        }
        fn ask(&mut self, _: &[String]) -> Vec<String> {
            unreachable!()
        }
        fn choose(&mut self, _: &str, _: &str) -> Choice {
            unreachable!()
        }
    }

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

    #[test]
    fn transient_statuses_retry_through_the_user() {
        let mut user = Script(vec!["y", "y", "y"]);
        let mut statuses = [408, 429, 503].into_iter();
        let out = retry(false, &mut user, || match statuses.next() {
            Some(code) => Err(status_failure(code, "", 50).unwrap()),
            None => Ok("done"),
        })
        .unwrap();
        assert_eq!(out, "done");
        assert!(user.0.is_empty());

        let mut user = Script(Vec::new());
        assert!(retry(true, &mut user, || {
            Err::<(), _>(status_failure(408, "", 50).unwrap())
        })
        .is_err());
        assert!(retry(false, &mut user, || {
            Err::<(), _>(status_failure(400, "", 50).unwrap())
        })
        .is_err());
    }

    #[test]
    fn statuses_and_oversized_bodies_are_classified() {
        for code in [408, 429, 500, 503] {
            assert!(status_failure(code, "", 50).unwrap().transient, "{code}");
        }
        assert!(!status_failure(400, "", 50).unwrap().transient);
        let redirect = status_failure(302, "", 50).unwrap();
        assert!(!redirect.transient && redirect.message.contains("redirects"));
        assert!(status_failure(200, "", 50).is_none());
        assert!(size_failure(11, 10).is_some());
        assert!(size_failure(10, 10).is_none());
    }

    #[test]
    fn verbose_headers_redact_the_key() {
        let headers = request_headers("secret");
        assert_eq!(headers[1].1, b"Bearer [redacted]");
        assert!(headers
            .iter()
            .all(|(_, value)| !String::from_utf8_lossy(value).contains("secret")));
        assert_eq!(request_headers("").len(), 1);
    }
}
