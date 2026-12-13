//! Strongly-typed domain primitives for bandwidth, transfer sizes, limits, URLs, and credentials.
//!
//! These newtypes enforce invariants at construction/deserialization boundaries ("parse, don't
//! validate") so invalid speeds, out-of-range stream counts, malformed URLs, and unredacted
//! tokens cannot silently flow through the engine.

use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::num::{NonZeroU8, NonZeroU64};
use std::str::FromStr;
use std::time::Duration;

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use subtle::ConstantTimeEq;
use zeroize::{ZeroizeOnDrop, Zeroizing};

use crate::cloudflare::DEFAULT_BASE_URL;
use crate::error::{InstError, Result};
use crate::metrics::Unit;

/// Measured or configured network throughput in bits per second (`bps`).
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct BitRate(u64);

impl BitRate {
    pub const ZERO: Self = Self(0);

    pub const fn from_bps(bps: u64) -> Self {
        Self(bps)
    }

    pub const fn from_kbps(kbps: u64) -> Self {
        Self(kbps.saturating_mul(1_000))
    }

    pub const fn from_mbps(mbps: u64) -> Self {
        Self(mbps.saturating_mul(1_000_000))
    }

    pub const fn from_gbps(gbps: u64) -> Self {
        Self(gbps.saturating_mul(1_000_000_000))
    }

    pub const fn from_bytes_per_sec(bytes_per_sec: u64) -> Self {
        Self(bytes_per_sec.saturating_mul(8))
    }

    /// Computes a [`BitRate`] from transferred `bytes` over `duration`.
    pub fn from_transfer(bytes: ByteSize, duration: Duration) -> Self {
        let secs = duration.as_secs_f64();
        if secs <= 0.0 || bytes.as_bytes() == 0 {
            return Self::ZERO;
        }
        let bps = ((bytes.as_bytes() as f64) * 8.0 / secs).round();
        if !bps.is_finite() || bps <= 0.0 {
            Self::ZERO
        } else {
            Self(bps.min(u64::MAX as f64) as u64)
        }
    }

    pub const fn as_bps(self) -> u64 {
        self.0
    }

    pub const fn as_bytes_per_sec(self) -> u64 {
        self.0 / 8
    }

    pub fn as_kbps(self) -> f64 {
        self.0 as f64 / 1_000.0
    }

    pub fn as_mbps(self) -> f64 {
        self.0 as f64 / 1_000_000.0
    }

    pub fn as_gbps(self) -> f64 {
        self.0 as f64 / 1_000_000_000.0
    }

    pub fn as_mbytes_per_sec(self) -> f64 {
        self.0 as f64 / 8_000_000.0
    }

    /// Formats this rate in the requested decimal SI [`Unit`].
    pub fn format(self, unit: Unit) -> String {
        let value = match unit {
            Unit::Mbps => self.as_mbps(),
            Unit::MBytesPerSec => self.as_mbytes_per_sec(),
        };
        format!("{value:.2} {}", unit.label())
    }
}

impl fmt::Display for BitRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.format(Unit::Mbps))
    }
}

impl FromStr for BitRate {
    type Err = InstError;

    /// Parses human-readable rates such as `"50"`, `"50mbps"`, `"500kbps"`, `"1gbps"`, `"10MB/s"`.
    ///
    /// Bare numbers default to decimal `Mbps`.
    fn from_str(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(InstError::InvalidConfig("rate must not be empty".into()));
        }

        let split_idx = trimmed
            .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '_')
            .unwrap_or(trimmed.len());

        let num_part = trimmed[..split_idx].replace('_', "");
        let unit_part = trimmed[split_idx..].trim().to_ascii_lowercase();

        let value: f64 = num_part.parse().map_err(|_| {
            InstError::InvalidConfig(format!(
                "invalid rate '{input}' (e.g. 50mbps, 10MB/s, 500kbps)"
            ))
        })?;
        if !value.is_finite() || value < 0.0 {
            return Err(InstError::InvalidConfig(
                "rate must be a non-negative finite number".into(),
            ));
        }

        let multiplier: f64 = match unit_part.as_str() {
            "" | "m" | "mbps" => 1_000_000.0,
            "bps" => 1.0,
            "k" | "kbps" => 1_000.0,
            "g" | "gbps" => 1_000_000_000.0,
            "b/s" | "bytes" => 8.0,
            "kb/s" | "kbytes" => 8_000.0,
            "mb/s" | "mbytes" => 8_000_000.0,
            "gb/s" | "gbytes" => 8_000_000_000.0,
            _ => {
                return Err(InstError::InvalidConfig(format!(
                    "unknown rate unit '{unit_part}' in '{input}' (use bps, kbps, mbps, gbps, KB/s, MB/s)"
                )));
            }
        };

        let bps = (value * multiplier).round();
        if !bps.is_finite() || bps > u64::MAX as f64 {
            return Err(InstError::InvalidConfig(format!(
                "rate '{input}' is out of range"
            )));
        }
        Ok(Self(bps as u64))
    }
}

/// Validated non-zero artificial bandwidth cap (`>= 8 bps`, i.e., at least `1 byte/sec`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RateLimit(NonZeroU64);

impl RateLimit {
    /// Minimum enforceable limit (`8 bps` = `1 byte/sec`).
    pub const MIN_BPS: u64 = 8;

    /// Constructs a [`RateLimit`] from a [`BitRate`], failing if below `8 bps`.
    pub fn new(rate: BitRate) -> Result<Self> {
        Self::from_bps(rate.as_bps())
    }

    pub fn from_bps(bps: u64) -> Result<Self> {
        if bps < Self::MIN_BPS {
            return Err(InstError::InvalidConfig(format!(
                "rate limit must be at least {} bps",
                Self::MIN_BPS
            )));
        }
        Ok(Self(NonZeroU64::new(bps).expect("bps >= 8 is non-zero")))
    }

    pub fn from_mbps(mbps: u64) -> Result<Self> {
        Self::from_bps(mbps.saturating_mul(1_000_000))
    }

    /// Const helper for compile-time presets; panics if `mbps == 0`.
    pub const fn const_mbps(mbps: u64) -> Self {
        let bps = mbps.saturating_mul(1_000_000);
        assert!(bps >= Self::MIN_BPS, "RateLimit::const_mbps requires >= 1");
        Self(NonZeroU64::new(bps).unwrap())
    }

    pub const fn bit_rate(self) -> BitRate {
        BitRate::from_bps(self.0.get())
    }

    pub const fn as_bps(self) -> u64 {
        self.0.get()
    }

    /// Guaranteed non-zero bytes per second (`>= 1`).
    pub const fn bytes_per_sec(self) -> NonZeroU64 {
        NonZeroU64::new(self.0.get() / 8).expect("bps >= 8 implies bytes_per_sec >= 1")
    }

    pub fn format(self, unit: Unit) -> String {
        self.bit_rate().format(unit)
    }
}

impl From<RateLimit> for BitRate {
    fn from(limit: RateLimit) -> Self {
        limit.bit_rate()
    }
}

impl TryFrom<BitRate> for RateLimit {
    type Error = InstError;

    fn try_from(rate: BitRate) -> Result<Self> {
        Self::new(rate)
    }
}

impl fmt::Display for RateLimit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.bit_rate().fmt(f)
    }
}

impl FromStr for RateLimit {
    type Err = InstError;

    fn from_str(s: &str) -> Result<Self> {
        let rate = BitRate::from_str(s)?;
        Self::new(rate)
    }
}

impl Serialize for RateLimit {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_u64(self.as_bps())
    }
}

impl<'de> Deserialize<'de> for RateLimit {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = u64::deserialize(deserializer)?;
        Self::from_bps(raw).map_err(serde::de::Error::custom)
    }
}

/// Byte count for transferred payloads or server request size limits.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(transparent)]
pub struct ByteSize(u64);

impl ByteSize {
    pub const ZERO: Self = Self(0);

    pub const fn from_bytes(bytes: u64) -> Self {
        Self(bytes)
    }

    pub const fn from_kb(kb: u64) -> Self {
        Self(kb.saturating_mul(1_000))
    }

    pub const fn from_mb(mb: u64) -> Self {
        Self(mb.saturating_mul(1_000_000))
    }

    pub const fn from_mib(mib: u64) -> Self {
        Self(mib.saturating_mul(1024 * 1024))
    }

    pub const fn as_bytes(self) -> u64 {
        self.0
    }

    pub fn as_usize(self) -> usize {
        usize::try_from(self.0).unwrap_or(usize::MAX)
    }
}

impl fmt::Display for ByteSize {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const KB: f64 = 1_000.0;
        const MB: f64 = 1_000_000.0;
        const GB: f64 = 1_000_000_000.0;
        let b = self.0 as f64;
        if b >= GB {
            write!(f, "{:.2} GB", b / GB)
        } else if b >= MB {
            write!(f, "{:.1} MB", b / MB)
        } else if b >= KB {
            write!(f, "{:.1} KB", b / KB)
        } else {
            write!(f, "{} B", self.0)
        }
    }
}

/// Validated concurrent stream count (`1..=32`) with `NonZeroU8` niche optimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct StreamCount(NonZeroU8);

impl StreamCount {
    pub const MIN: u8 = 1;
    pub const MAX: u8 = 32;
    pub const DEFAULT: Self = Self(NonZeroU8::new(4).unwrap());

    pub fn new(n: usize) -> Result<Self> {
        if n < Self::MIN as usize || n > Self::MAX as usize {
            return Err(InstError::InvalidConfig(format!(
                "streams must be between {} and {}",
                Self::MIN,
                Self::MAX
            )));
        }
        Ok(Self(NonZeroU8::new(n as u8).expect("n >= 1 is non-zero")))
    }

    pub const fn get(self) -> usize {
        self.0.get() as usize
    }

    /// Steps the stream count by `delta`, clamping within `MIN..=MAX`.
    pub fn saturating_step(self, delta: isize) -> Self {
        let next =
            (self.0.get() as isize + delta).clamp(Self::MIN as isize, Self::MAX as isize) as u8;
        Self(NonZeroU8::new(next).expect("MIN >= 1"))
    }
}

impl Default for StreamCount {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for StreamCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for StreamCount {
    type Err = InstError;

    fn from_str(s: &str) -> Result<Self> {
        let n: usize = s.trim().parse().map_err(|_| {
            InstError::InvalidConfig(format!("invalid stream count '{s}' (expected 1..=32)"))
        })?;
        Self::new(n)
    }
}

impl Serialize for StreamCount {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.0.get())
    }
}

impl<'de> Deserialize<'de> for StreamCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = usize::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated unloaded latency probe count (`1..=100`) with `NonZeroU8` niche optimization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PingCount(NonZeroU8);

impl PingCount {
    pub const MIN: u8 = 1;
    pub const MAX: u8 = 100;
    pub const DEFAULT: Self = Self(NonZeroU8::new(10).unwrap());

    pub fn new(n: usize) -> Result<Self> {
        if n < Self::MIN as usize || n > Self::MAX as usize {
            return Err(InstError::InvalidConfig(format!(
                "ping_samples must be between {} and {}",
                Self::MIN,
                Self::MAX
            )));
        }
        Ok(Self(NonZeroU8::new(n as u8).expect("n >= 1 is non-zero")))
    }

    pub const fn get(self) -> usize {
        self.0.get() as usize
    }

    /// Steps the ping count by `delta`, clamping within `MIN..=max_val`.
    pub fn saturating_step(self, delta: isize, max_val: u8) -> Self {
        let upper = max_val.min(Self::MAX) as isize;
        let next = (self.0.get() as isize + delta).clamp(Self::MIN as isize, upper) as u8;
        Self(NonZeroU8::new(next).expect("MIN >= 1"))
    }
}

impl Default for PingCount {
    fn default() -> Self {
        Self::DEFAULT
    }
}

impl fmt::Display for PingCount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl FromStr for PingCount {
    type Err = InstError;

    fn from_str(s: &str) -> Result<Self> {
        let n: usize = s.trim().parse().map_err(|_| {
            InstError::InvalidConfig(format!("invalid ping count '{s}' (expected 1..=100)"))
        })?;
        Self::new(n)
    }
}

impl Serialize for PingCount {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.0.get())
    }
}

impl<'de> Deserialize<'de> for PingCount {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = usize::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

/// Validated Bearer authentication token that redacts itself in [`fmt::Debug`], compares in
/// constant time, and zeroizes its backing buffer on drop.
#[derive(Clone)]
pub struct AuthToken(Zeroizing<String>);

impl ZeroizeOnDrop for AuthToken {}

impl AuthToken {
    /// Validates that `token` is non-empty and contains only visible ASCII characters.
    pub fn new(token: impl Into<String>) -> Result<Self> {
        let s = Zeroizing::new(token.into());
        if s.is_empty() {
            return Err(InstError::InvalidConfig(
                "auth_token must not be empty".into(),
            ));
        }
        if s.bytes().any(|b| b < 0x21 || b == 0x7f) {
            return Err(InstError::InvalidConfig(
                "auth_token must contain only visible ASCII characters without whitespace".into(),
            ));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Constant-time comparison against an untrusted candidate token.
    pub fn ct_eq(&self, candidate: &str) -> bool {
        bool::from(candidate.as_bytes().ct_eq(self.0.as_bytes()))
    }
}

impl PartialEq for AuthToken {
    fn eq(&self, other: &Self) -> bool {
        self.ct_eq(other.as_str())
    }
}

impl Eq for AuthToken {}

impl fmt::Debug for AuthToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AuthToken(<redacted>)")
    }
}

impl FromStr for AuthToken {
    type Err = InstError;

    fn from_str(s: &str) -> Result<Self> {
        Self::new(s)
    }
}

/// Validated HTTP or HTTPS base URL for a speed test server (normalized without trailing `/`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ServerUrl(String);

impl ServerUrl {
    /// Parses and validates an `http://` or `https://` base URL.
    pub fn parse(raw: impl AsRef<str>) -> Result<Self> {
        let trimmed = raw.as_ref().trim().trim_end_matches('/');
        let rest = trimmed
            .strip_prefix("https://")
            .or_else(|| trimmed.strip_prefix("http://"))
            .ok_or_else(|| {
                InstError::InvalidConfig("base_url must start with http:// or https://".into())
            })?;
        let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
        if authority.contains('@') {
            return Err(InstError::InvalidConfig(
                "base_url must not contain embedded credentials; use --auth-token or INST_AUTH_TOKEN"
                    .into(),
            ));
        }
        if authority.is_empty()
            || rest.chars().any(|c| c.is_whitespace() || c.is_control())
            || rest.contains('?')
            || rest.contains('#')
        {
            return Err(InstError::InvalidConfig(format!(
                "invalid server URL '{trimmed}'"
            )));
        }
        Ok(Self(trimmed.to_owned()))
    }

    /// Default public Cloudflare speed test endpoint (`https://speed.cloudflare.com`).
    pub fn cloudflare() -> Self {
        Self(DEFAULT_BASE_URL.to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Returns the `scheme://authority` prefix (excluding any path) for origin comparisons.
    pub fn origin(&self) -> &str {
        let scheme_len = if self.0.starts_with("https://") {
            "https://".len()
        } else if self.0.starts_with("http://") {
            "http://".len()
        } else {
            0
        };
        let rest = &self.0[scheme_len..];
        let end = rest.find('/').unwrap_or(rest.len());
        &self.0[..scheme_len + end]
    }

    pub fn is_default_cloudflare(&self) -> bool {
        self.0 == DEFAULT_BASE_URL
    }

    pub fn is_http(&self) -> bool {
        self.0.starts_with("http://")
    }

    pub fn is_https(&self) -> bool {
        self.0.starts_with("https://")
    }

    pub fn is_loopback(&self) -> bool {
        let rest = self
            .0
            .strip_prefix("http://")
            .or_else(|| self.0.strip_prefix("https://"))
            .unwrap_or(&self.0);
        let authority = rest.split('/').next().unwrap_or("");
        if let Some(bracketed) = authority.strip_prefix('[') {
            let Some((ipv6, suffix)) = bracketed.split_once(']') else {
                return false;
            };
            if !suffix.is_empty() && !suffix.starts_with(':') {
                return false;
            }
            return ipv6.parse::<Ipv6Addr>().is_ok_and(|ip| ip.is_loopback());
        }
        let host = authority.split_once(':').map_or(authority, |(h, _)| h);
        host.eq_ignore_ascii_case("localhost")
            || host.parse::<Ipv4Addr>().is_ok_and(|ip| ip.is_loopback())
    }
}

impl Default for ServerUrl {
    fn default() -> Self {
        Self::cloudflare()
    }
}

impl fmt::Display for ServerUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for ServerUrl {
    type Err = InstError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

impl Serialize for ServerUrl {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(&self.0)
    }
}

impl<'de> Deserialize<'de> for ServerUrl {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(raw).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bitrate_and_rate_limit_parsing_and_formatting() {
        assert_eq!("50".parse::<BitRate>().unwrap(), BitRate::from_mbps(50));
        assert_eq!(
            "2.5mbps".parse::<BitRate>().unwrap(),
            BitRate::from_bps(2_500_000)
        );
        assert_eq!(
            "500kbps".parse::<BitRate>().unwrap(),
            BitRate::from_kbps(500)
        );
        assert_eq!("1G".parse::<BitRate>().unwrap(), BitRate::from_gbps(1));
        assert_eq!("10MB/s".parse::<BitRate>().unwrap(), BitRate::from_mbps(80));
        assert_eq!(
            "125 KB/s".parse::<BitRate>().unwrap(),
            BitRate::from_mbps(1)
        );
        assert_eq!("0".parse::<BitRate>().unwrap(), BitRate::ZERO);

        assert_eq!(BitRate::from_mbps(125).format(Unit::Mbps), "125.00 Mbps");
        assert_eq!(
            BitRate::from_mbps(80).format(Unit::MBytesPerSec),
            "10.00 MB/s"
        );

        let limit: RateLimit = "25mbps".parse().unwrap();
        assert_eq!(limit.bit_rate(), BitRate::from_mbps(25));
        assert_eq!(limit.bytes_per_sec().get(), 3_125_000);

        assert!("0mbps".parse::<RateLimit>().is_err());
        assert!("4bps".parse::<RateLimit>().is_err());
        assert!("-5mbps".parse::<BitRate>().is_err());
        assert!("10parsec".parse::<BitRate>().is_err());
    }

    #[test]
    fn byte_size_display_scales_cleanly() {
        assert_eq!(ByteSize::from_bytes(512).to_string(), "512 B");
        assert_eq!(ByteSize::from_kb(42).to_string(), "42.0 KB");
        assert_eq!(ByteSize::from_mb(36).to_string(), "36.0 MB");
        assert_eq!(ByteSize::from_bytes(2_500_000_000).to_string(), "2.50 GB");
    }

    #[test]
    fn bounded_counts_and_server_url_validate() {
        assert!(StreamCount::new(0).is_err());
        assert!(StreamCount::new(33).is_err());
        assert_eq!(StreamCount::new(4).unwrap().saturating_step(-10).get(), 1);
        assert_eq!(StreamCount::new(30).unwrap().saturating_step(10).get(), 32);

        assert!(PingCount::new(0).is_err());
        assert!(PingCount::new(101).is_err());

        assert_eq!(std::mem::size_of::<Option<StreamCount>>(), 1);
        assert_eq!(std::mem::size_of::<Option<PingCount>>(), 1);
        assert_eq!(std::mem::size_of::<Option<RateLimit>>(), 8);

        let url = ServerUrl::parse("https://127.0.0.1:8443/").unwrap();
        assert_eq!(url.as_str(), "https://127.0.0.1:8443");
        assert_eq!(url.origin(), "https://127.0.0.1:8443");
        assert!(url.is_https());
        assert!(url.is_loopback());
        assert!(
            ServerUrl::parse("http://LOCALHOST:8080/sub")
                .unwrap()
                .is_loopback()
        );
        assert!(ServerUrl::parse("http://[::1]:8080").unwrap().is_loopback());
        assert!(
            !ServerUrl::parse("http://localhost.evil.com")
                .unwrap()
                .is_loopback()
        );
        assert!(
            !ServerUrl::parse("http://127.0.0.1.evil.com:8080")
                .unwrap()
                .is_loopback()
        );
        assert!(
            !ServerUrl::parse("http://[::1].evil.com")
                .unwrap()
                .is_loopback()
        );
        assert_eq!(
            ServerUrl::parse("https://example.com:8443/prefix")
                .unwrap()
                .origin(),
            "https://example.com:8443"
        );
        assert!(ServerUrl::parse("ftp://example.com").is_err());
        assert!(ServerUrl::parse("https://").is_err());
        let cred_err = ServerUrl::parse("https://alice:s3cr3t@example.com").unwrap_err();
        assert!(!cred_err.to_string().contains("s3cr3t"));
        assert!(ServerUrl::parse("https://example.com?foo=bar").is_err());
        assert!(ServerUrl::parse("https://example.com#frag").is_err());
        assert!(ServerUrl::parse("https://example.com/\x1b[31m").is_err());
    }

    #[test]
    fn auth_token_validates_redacts_and_compares_ct() {
        fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}
        assert_zeroize_on_drop::<AuthToken>();

        let tok = AuthToken::new("secret-token_123").unwrap();
        let same = AuthToken::new("secret-token_123").unwrap();
        let diff = AuthToken::new("other-token").unwrap();
        assert_eq!(format!("{tok:?}"), "AuthToken(<redacted>)");
        assert!(tok.ct_eq("secret-token_123"));
        assert!(!tok.ct_eq("wrong"));
        assert_eq!(tok, same);
        assert_ne!(tok, diff);

        assert!(AuthToken::new("").is_err());
        assert!(AuthToken::new("has space").is_err());
        assert!(AuthToken::new("bad\r\nline").is_err());
    }
}
