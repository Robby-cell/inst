//! Core async library for the `inst` internet and LAN/VPN speed test tool.
//!
//! `inst-core` has no terminal or UI dependencies so it can power CLI, TUI, GUI, or daemon
//! frontends. Domain values use strongly-typed newtypes ([`BitRate`], [`RateLimit`], [`ByteSize`],
//! [`StreamCount`], [`PingCount`], [`ServerUrl`], [`AuthToken`]) so units and invariants are
//! enforced at compile time and parse boundaries.
//!
//! # Quick Start
//!
//! ```no_run
//! use inst_core::{Config, Unit, run};
//! use tokio_util::sync::CancellationToken;
//!
//! # async fn example() -> inst_core::Result<()> {
//! let result = run(&Config::default(), None, CancellationToken::new()).await?;
//! if let Some(dl) = &result.download {
//!     println!("Download: {}", dl.rate.format(Unit::Mbps));
//! }
//! if let Some(bloat) = &result.bufferbloat {
//!     println!("Bufferbloat: {} ({})", bloat.grade, bloat.grade.summary());
//! }
//! # Ok(())
//! # }
//! ```

mod cloudflare;
mod engine;
mod error;
mod metrics;
pub mod profiles;
pub mod server;
mod throttle;
mod types;

pub use cloudflare::{DEFAULT_BASE_URL, ServerInfo};
pub use engine::{Config, IpVersion, Phase, ProgressEvent, SpeedTestResult, run};
pub use error::{InstError, Result};
pub use metrics::{BufferbloatGrade, BufferbloatSummary, LatencyStats, TransferStats, Unit};
pub use profiles::{PROFILE_SCHEMA_VERSION, Profile, ProfileEntry, ProfileIndex, ProfileStore};
pub use server::{ServerConfig, TlsConfig, serve, serve_listener};
pub use types::{AuthToken, BitRate, ByteSize, PingCount, RateLimit, ServerUrl, StreamCount};
