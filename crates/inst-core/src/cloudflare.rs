use reqwest::header::HeaderMap;
use serde::{Deserialize, Serialize};

use crate::types::ServerUrl;

/// Default public speed test endpoint (`https://speed.cloudflare.com`).
pub const DEFAULT_BASE_URL: &str = "https://speed.cloudflare.com";

/// Server and client edge metadata parsed from HTTP response headers.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    /// HTTP `Server` header value (e.g. `"cloudflare"` or `"inst-server"`).
    pub provider: Option<String>,
    /// Edge POP code (e.g. `"LHR"`) or custom `--label` in `--serve` mode.
    pub colo: Option<String>,
    /// Client city reported by the edge server, if available.
    pub city: Option<String>,
    /// Client country code reported by the edge server, if available.
    pub country: Option<String>,
    /// Public or peer client IP address seen by the server.
    pub client_ip: Option<String>,
    /// Autonomous System Number reported by the edge server, if available.
    pub asn: Option<String>,
    /// Client timezone reported by the edge server, if available.
    pub timezone: Option<String>,
}

impl ServerInfo {
    pub(crate) fn from_headers(headers: &HeaderMap) -> Option<Self> {
        let info = Self {
            provider: header_any(headers, &["server"]),
            colo: header_any(headers, &["colo", "cf-meta-colo"]),
            city: header_any(headers, &["city", "cf-meta-city"]),
            country: header_any(headers, &["country", "cf-meta-country"]),
            client_ip: header_any(headers, &["cf-meta-ip"]),
            asn: header_any(headers, &["asn", "cf-meta-asn"]),
            timezone: header_any(headers, &["timezone", "cf-meta-timezone"]),
        };

        if info.provider.is_none()
            && info.colo.is_none()
            && info.city.is_none()
            && info.country.is_none()
            && info.client_ip.is_none()
            && info.asn.is_none()
            && info.timezone.is_none()
        {
            None
        } else {
            Some(info)
        }
    }

    /// Formats a human-readable one-line summary of the server and client metadata.
    pub fn display_name(&self) -> String {
        let mut parts = Vec::new();
        match (&self.provider, &self.colo) {
            (Some(p), Some(c)) if p.eq_ignore_ascii_case("cloudflare") => {
                parts.push(format!("Cloudflare {c}"));
            }
            (Some(p), Some(c)) => parts.push(format!("{p} ({c})")),
            (Some(p), None) => parts.push(p.clone()),
            (None, Some(c)) => parts.push(c.clone()),
            (None, None) => {}
        }
        match (&self.city, &self.country) {
            (Some(city), Some(country)) => parts.push(format!("{city}, {country}")),
            (Some(city), None) => parts.push(city.clone()),
            (None, Some(country)) => parts.push(country.clone()),
            (None, None) => {}
        }
        if let Some(ref asn) = self.asn {
            parts.push(format!("AS{asn}"));
        }
        if let Some(ref ip) = self.client_ip {
            parts.push(ip.clone());
        }
        if parts.is_empty() {
            "Connected".into()
        } else {
            parts.join(" | ")
        }
    }
}

pub(crate) fn down_url(base_url: &ServerUrl, bytes: usize) -> String {
    format!("{}/__down?bytes={bytes}", base_url.as_str())
}

pub(crate) fn up_url(base_url: &ServerUrl) -> String {
    format!("{}/__up", base_url.as_str())
}

pub(crate) fn upload_bytes_from_headers(headers: &HeaderMap) -> Option<u64> {
    header_any(headers, &["cf-meta-upload-bytes"])?.parse().ok()
}

fn header_any(headers: &HeaderMap, names: &[&str]) -> Option<String> {
    names.iter().find_map(|&name| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
    })
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderName, HeaderValue};

    use super::*;

    #[test]
    fn parses_cloudflare_headers() {
        let mut headers = HeaderMap::new();
        headers.insert(
            HeaderName::from_static("colo"),
            HeaderValue::from_static("LHR"),
        );
        headers.insert(
            HeaderName::from_static("cf-meta-ip"),
            HeaderValue::from_static("203.0.113.10"),
        );
        headers.insert(
            HeaderName::from_static("asn"),
            HeaderValue::from_static("13335"),
        );
        headers.insert(
            HeaderName::from_static("city"),
            HeaderValue::from_static("London"),
        );
        headers.insert(
            HeaderName::from_static("country"),
            HeaderValue::from_static("GB"),
        );

        let info = ServerInfo::from_headers(&headers).unwrap();
        assert_eq!(info.colo.as_deref(), Some("LHR"));
        assert_eq!(info.client_ip.as_deref(), Some("203.0.113.10"));
        assert_eq!(info.asn.as_deref(), Some("13335"));
        assert_eq!(info.city.as_deref(), Some("London"));
        assert_eq!(info.country.as_deref(), Some("GB"));
    }

    #[test]
    fn empty_headers_return_none() {
        assert!(ServerInfo::from_headers(&HeaderMap::new()).is_none());
    }

    #[test]
    fn builds_clean_urls() {
        let base = ServerUrl::parse("https://speed.cloudflare.com/").unwrap();
        assert_eq!(
            down_url(&base, 1024),
            "https://speed.cloudflare.com/__down?bytes=1024"
        );
        assert_eq!(up_url(&base), "https://speed.cloudflare.com/__up");
    }
}
