//! Which URLs point at this machine or the local network. Names are not looked
//! up, since a lookup before approval could itself carry data out.

use std::net::{IpAddr, Ipv4Addr};
use ureq::http::Uri;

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
}
