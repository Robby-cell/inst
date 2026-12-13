use std::fmt;
use std::time::Duration;

use thiserror::Error;

/// Convenience result alias using [`InstError`].
pub type Result<T> = std::result::Result<T, InstError>;

/// Errors returned by speed test execution or the built-in server.
#[derive(Debug, Error)]
pub enum InstError {
    /// Invalid client or server configuration (bad URL, out-of-range limits, malformed PEM/token).
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),

    /// Transport, DNS, or TLS error from the underlying HTTP client.
    #[error("{}", format_http_error(.0))]
    Http(#[from] reqwest::Error),

    /// IPv6 was explicitly requested, but this host has no public IPv6 route (while IPv4 is routed).
    #[error("no public IPv6 route on this host — use Auto or IPv4")]
    NoIpv6Route,

    /// Local I/O error (e.g. reading PEM files or binding a listener socket).
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),

    /// Server returned `429 Too Many Requests` (optionally with a `Retry-After` duration).
    #[error("{}", format_rate_limited(retry_after, url))]
    RateLimited {
        retry_after: Option<Duration>,
        url: String,
    },

    /// Non-2xx HTTP response returned by the speed test server (e.g. `401`, `500`).
    #[error("unexpected HTTP status {status} from {url}")]
    HttpStatus { status: u16, url: String },

    /// An HTTP request exceeded its configured timeout.
    #[error("operation timed out: {0}")]
    Timeout(String),

    /// Execution was aborted via the caller's cancellation token.
    #[error("speed test cancelled")]
    Cancelled,

    /// A measurement phase completed without collecting any valid samples.
    #[error("no measurements collected for {0}")]
    NoSamples(String),
}

fn format_http_error(err: &reqwest::Error) -> String {
    use std::error::Error;

    // Walk to the deepest root cause (e.g., "Network is unreachable (os error 101)" or
    // "invalid peer certificate: UnknownIssuer") instead of repeating reqwest's generic wrapper.
    let mut deepest: Option<String> = None;
    let mut current = err.source();
    while let Some(src) = current {
        let msg = src.to_string();
        if !msg.is_empty() {
            deepest = Some(msg);
        }
        current = src.source();
    }

    match (err.url(), deepest) {
        (Some(url), Some(cause)) => format!("network error ({url}): {cause}"),
        (None, Some(cause)) => format!("network error: {cause}"),
        _ => format!("network request failed: {err}"),
    }
}

fn format_rate_limited(retry_after: &Option<Duration>, url: &str) -> String {
    match retry_after {
        Some(d) => format!(
            "rate limited by server (HTTP 429) at {url}; retry after {}",
            HumanDuration(*d)
        ),
        None => format!("rate limited by server (HTTP 429) at {url}"),
    }
}

struct HumanDuration(Duration);

impl fmt::Display for HumanDuration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let secs = self.0.as_secs();
        if secs >= 3600 {
            write!(f, "{}h {}m", secs / 3600, (secs % 3600) / 60)
        } else if secs >= 60 {
            write!(f, "{}m {}s", secs / 60, secs % 60)
        } else {
            write!(f, "{secs}s")
        }
    }
}
