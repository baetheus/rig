//! Which URLs point at this machine or the local network. Names are not looked
//! up, since a lookup before approval could itself carry data out.

use std::{
    io::{self, Read},
    net::{IpAddr, Ipv4Addr},
    time::Duration,
};
use ureq::{http::Uri, Agent};

/// HTTP timeouts, depending on whether a response is streamed or bounded.
#[derive(Clone, Copy, Default)]
pub struct Timeouts {
    pub connect: Option<Duration>,
    pub response: Option<Duration>,
    pub global: Option<Duration>,
}

/// HTTP body bytes submitted or read, excluding headers and transport overhead.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traffic {
    pub sent: u64,
    pub received: u64,
}

impl Traffic {
    pub fn add_sent(&mut self, bytes: usize) {
        self.sent = self.sent.saturating_add(bytes as u64);
    }

    pub fn add_received(&mut self, bytes: usize) {
        self.received = self.received.saturating_add(bytes as u64);
    }
}

/// Format an HTTP status with its standard reason when it has one.
pub fn status(code: u16) -> String {
    let reason = ureq::http::StatusCode::from_u16(code)
        .ok()
        .and_then(|status| status.canonical_reason());
    match reason {
        Some(reason) => format!("{code} ({reason})"),
        None => code.to_string(),
    }
}

/// Build an agent that ignores proxy environment variables and never redirects.
pub fn agent(timeouts: Timeouts, status_as_error: bool) -> Agent {
    Agent::config_builder()
        .proxy(None)
        .max_redirects(0)
        .http_status_as_error(status_as_error)
        .timeout_connect(timeouts.connect)
        .timeout_per_read(timeouts.response)
        .timeout_global(timeouts.global)
        .build()
        .into()
}

/// Read at most limit + 1 bytes, leaving overflow detection to the caller.
pub fn read_capped(reader: impl Read, limit: usize, out: &mut Vec<u8>) -> io::Result<()> {
    let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
    reader.take(cap).read_to_end(out)?;
    Ok(())
}

/// Only the official OpenAI HTTPS endpoint receives its provider-specific key.
pub fn is_openai(url: &str) -> bool {
    url.parse::<Uri>().is_ok_and(|uri| {
        uri.scheme_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("https"))
            && uri
                .host()
                .is_some_and(|h| h.eq_ignore_ascii_case("api.openai.com"))
            && uri.port_u16().is_none_or(|port| port == 443)
    })
}

fn host(url: &str) -> Option<String> {
    let uri: Uri = url.parse().ok()?;
    let host = uri.host()?.trim_start_matches('[').trim_end_matches(']');
    Some(host.trim_end_matches('.').to_ascii_lowercase())
}

fn is_localhost(host: &str) -> bool {
    host == "localhost" || host.ends_with(".localhost")
}

/// Whether a URL points at this machine.
pub fn is_loopback(url: &str) -> bool {
    host(url)
        .is_some_and(|h| is_localhost(&h) || h.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback()))
}

fn local_v4(ip: Ipv4Addr) -> bool {
    let [a, b, ..] = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        // "This network" and carrier-grade NAT.
        || a == 0
        || (a == 100 && (64..128).contains(&b))
}

fn local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => local_v4(ip),
        IpAddr::V6(ip) => {
            let first = ip.segments()[0];
            ip.is_loopback()
                || ip.is_unspecified()
                // Unique local and link-local.
                || first & 0xfe00 == 0xfc00
                || first & 0xffc0 == 0xfe80
                || ip.to_ipv4_mapped().is_some_and(local_v4)
        }
    }
}

/// Whether a URL may reach a local service.
pub fn is_local(url: &str) -> bool {
    let Some(host) = host(url) else {
        return false;
    };
    if let Ok(ip) = host.parse() {
        return local_ip(ip);
    }
    // Forms such as 127.1 or 2130706433 are addresses too.
    let numeric = host.split('.').all(|part| {
        part.starts_with("0x") || !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
    });
    numeric || is_localhost(&host) || host.ends_with(".local") || host.ends_with(".internal")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_urls_are_recognized() {
        for url in [
            "http://localhost:8/x",
            "http://127.0.0.1",
            "http://127.1",
            "http://2130706433",
            "http://10.0.0.1",
            "http://192.168.1.1",
            "http://169.254.169.254/latest",
            "http://[::1]:80",
            "http://[fd00::1]",
            "http://[::ffff:127.0.0.1]",
            "http://user@127.0.0.1",
            "http://printer.local.",
        ] {
            assert!(is_local(url), "{url}");
        }
        for url in [
            "https://example.com",
            "http://8.8.8.8",
            "http://[2001:db8::1]",
        ] {
            assert!(!is_local(url), "{url}");
        }
        assert!(is_loopback("http://LOCALHOST:11434/v1"));
        assert!(!is_loopback("http://192.168.1.1"));
        assert!(!is_loopback("http://localhost.example.com"));
    }

    #[test]
    fn statuses_include_standard_reasons() {
        assert_eq!(status(404), "404 (Not Found)");
        assert_eq!(status(503), "503 (Service Unavailable)");
        assert_eq!(status(999), "999");
    }

    #[test]
    fn traffic_accumulates_body_sizes() {
        let mut traffic = Traffic::default();
        traffic.add_sent(10);
        traffic.add_sent(5);
        traffic.add_received(20);
        assert_eq!(
            traffic,
            Traffic {
                sent: 15,
                received: 20,
            }
        );
    }

    #[test]
    fn capped_reads_include_one_overflow_byte() {
        let mut out = Vec::new();
        read_capped(&b"abcdef"[..], 3, &mut out).unwrap();
        assert_eq!(out, b"abcd");
    }

    #[test]
    fn openai_cache_keys_use_only_the_official_endpoint() {
        for url in [
            "https://api.openai.com/v1/chat/completions",
            "https://API.OPENAI.COM:443/v1/chat/completions",
        ] {
            assert!(is_openai(url), "{url}");
        }
        for url in [
            "http://api.openai.com/v1/chat/completions",
            "https://api.openai.com:444/v1/chat/completions",
            "https://api.openai.com.example.com/v1/chat/completions",
            "https://example.com/https://api.openai.com/",
        ] {
            assert!(!is_openai(url), "{url}");
        }
    }
}
