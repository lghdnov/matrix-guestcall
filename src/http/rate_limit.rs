//! Per-IP sliding-window rate limiter for the guest join endpoint.
//!
//! # Deployment assumption
//!
//! The service must run behind the Caddy reverse proxy on a private network
//! and must not be reachable directly. Caddy sets the client address as the
//! rightmost `X-Forwarded-For` entry; matching Tuwunel's `IP_SOURCE`
//! convention (`rightmost_x_forwarded_for`), the client IP is taken from the
//! rightmost `X-Forwarded-For` entry that is not a trusted (loopback,
//! private, or link-local) proxy hop. When the header is absent or
//! unparseable, the TCP connect address is used instead.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, SocketAddr};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use axum::http::HeaderMap;

const WINDOW: Duration = Duration::from_secs(60);
const X_FORWARDED_FOR: &str = "x-forwarded-for";
const UNKNOWN_CLIENT_IP: &str = "unknown";

/// Sliding-window limiter allowing at most `permits_per_minute` requests per
/// client IP in any 60-second window.
pub struct RateLimiter {
    permits_per_minute: usize,
    windows: Mutex<HashMap<String, VecDeque<Instant>>>,
}

impl RateLimiter {
    /// Creates a limiter allowing `permits_per_minute` requests per IP per
    /// rolling 60-second window.
    pub fn new(permits_per_minute: u32) -> Self {
        Self {
            permits_per_minute: permits_per_minute as usize,
            windows: Mutex::new(HashMap::new()),
        }
    }

    /// Records a request from `ip` and returns `true` when it is within the
    /// permitted rate, or `false` when the client is over the limit.
    pub fn check(&self, ip: &str) -> bool {
        self.check_at(ip, Instant::now())
    }

    fn check_at(&self, ip: &str, now: Instant) -> bool {
        let mut windows = match self.windows.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        // Lazy pruning: stale windows are dropped only when a request arrives.
        windows.retain(|_, attempts| {
            prune(attempts, now);
            !attempts.is_empty()
        });
        let attempts = windows.entry(ip.to_owned()).or_default();
        prune(attempts, now);
        if attempts.len() >= self.permits_per_minute {
            return false;
        }
        attempts.push_back(now);
        true
    }
}

fn prune(attempts: &mut VecDeque<Instant>, now: Instant) {
    while let Some(oldest) = attempts.front().copied() {
        if now.saturating_duration_since(oldest) >= WINDOW {
            attempts.pop_front();
        } else {
            break;
        }
    }
}

/// Extracts the client IP from forwarded headers, falling back to the TCP
/// connect address when no usable forwarded entry exists.
pub fn client_ip(headers: &HeaderMap, connect_addr: Option<SocketAddr>) -> String {
    if let Some(ip) = forwarded_ip(headers) {
        return ip.to_string();
    }
    match connect_addr {
        Some(addr) => addr.ip().to_string(),
        None => UNKNOWN_CLIENT_IP.to_owned(),
    }
}

fn forwarded_ip(headers: &HeaderMap) -> Option<IpAddr> {
    let candidates: Vec<IpAddr> = headers
        .get_all(X_FORWARDED_FOR)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(','))
        .filter_map(|part| {
            part.trim()
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<IpAddr>()
                .ok()
        })
        .collect();
    // Prefer the rightmost address that is not a trusted proxy hop; a spoofed
    // left-hand entry is never reached while a public client hop exists.
    candidates
        .iter()
        .rev()
        .find(|ip| !is_trusted_proxy(ip))
        .copied()
        .or_else(|| candidates.last().copied())
}

fn is_trusted_proxy(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_loopback() || v4.is_private() || v4.is_link_local() || v4.is_unspecified()
        }
        IpAddr::V6(v6) => {
            let first_segment = v6.segments().first().copied().unwrap_or(0);
            v6.is_loopback()
                || v6.is_unspecified()
                || (first_segment & 0xfe00) == 0xfc00
                || (first_segment & 0xffc0) == 0xfe80
                || v6
                    .to_ipv4_mapped()
                    .is_some_and(|v4| is_trusted_proxy(&IpAddr::V4(v4)))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::time::{Duration, Instant};

    use axum::http::HeaderMap;
    use axum::http::header::HeaderValue;

    use super::*;

    fn headers_with_xff(value: &str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_str(value).expect("header value should be valid"),
        );
        headers
    }

    #[test]
    fn should_allow_up_to_limit_then_reject() {
        // Arrange
        let limiter = RateLimiter::new(2);
        let now = Instant::now();

        // Act
        let first = limiter.check_at("203.0.113.5", now);
        let second = limiter.check_at("203.0.113.5", now + Duration::from_secs(1));
        let third = limiter.check_at("203.0.113.5", now + Duration::from_secs(2));

        // Assert
        assert!(first);
        assert!(second);
        assert!(!third);
    }

    #[test]
    fn should_allow_again_after_window_elapses() {
        // Arrange
        let limiter = RateLimiter::new(1);
        let now = Instant::now();

        // Act
        let first = limiter.check_at("203.0.113.5", now);
        let within = limiter.check_at("203.0.113.5", now + Duration::from_secs(59));
        let after = limiter.check_at("203.0.113.5", now + Duration::from_secs(60));

        // Assert
        assert!(first);
        assert!(!within);
        assert!(after);
    }

    #[test]
    fn should_isolate_limits_per_ip() {
        // Arrange
        let limiter = RateLimiter::new(1);
        let now = Instant::now();

        // Act
        let first_client = limiter.check_at("203.0.113.5", now);
        let repeat_client = limiter.check_at("203.0.113.5", now);
        let other_client = limiter.check_at("198.51.100.7", now);

        // Assert
        assert!(first_client);
        assert!(!repeat_client);
        assert!(other_client);
    }

    #[test]
    fn should_extract_rightmost_non_trusted_forwarded_address() {
        // Arrange
        let headers = headers_with_xff("203.0.113.5, 198.51.100.7, 10.0.0.2");
        let fallback = Some(SocketAddr::from(([192, 0, 2, 10], 5555)));

        // Act
        let ip = client_ip(&headers, fallback);

        // Assert
        assert_eq!(ip, "198.51.100.7");
    }

    #[test]
    fn should_fall_back_to_connect_address_without_valid_xff() {
        // Arrange
        let fallback = Some(SocketAddr::from(([192, 0, 2, 10], 5555)));
        let missing = HeaderMap::new();
        let garbage = headers_with_xff("not-an-address");

        // Act
        let from_missing = client_ip(&missing, fallback);
        let from_garbage = client_ip(&garbage, fallback);

        // Assert
        assert_eq!(from_missing, "192.0.2.10");
        assert_eq!(from_garbage, "192.0.2.10");
    }

    #[test]
    fn should_keep_rightmost_address_when_all_hops_are_private() {
        // Arrange
        let headers = headers_with_xff("10.0.0.5, 172.16.0.9");

        // Act
        let ip = client_ip(&headers, None);

        // Assert
        assert_eq!(ip, "172.16.0.9");
    }

    #[test]
    fn should_treat_loopback_and_link_local_as_trusted_proxy_hops() {
        // Arrange
        let headers = headers_with_xff("203.0.113.5, 127.0.0.1, [::1], 169.254.1.2");

        // Act
        let ip = client_ip(&headers, None);

        // Assert
        assert_eq!(ip, "203.0.113.5");
    }

    #[test]
    fn should_parse_ipv6_forwarded_address() {
        // Arrange
        let headers = headers_with_xff("2001:db8::1");

        // Act
        let ip = client_ip(&headers, None);

        // Assert
        assert_eq!(
            ip,
            "2001:db8::1"
                .parse::<IpAddr>()
                .expect("ip should parse")
                .to_string()
        );
    }
}
