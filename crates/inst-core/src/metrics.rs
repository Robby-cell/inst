use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::types::{BitRate, ByteSize};

/// Throughput display unit (decimal SI: 1 Mbps = 1,000,000 bits/sec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Unit {
    /// Megabits per second (`Mbps`).
    Mbps,
    /// Megabytes per second (`MB/s`).
    MBytesPerSec,
}

impl Unit {
    /// Short unit suffix for display (`"Mbps"` or `"MB/s"`).
    pub fn label(self) -> &'static str {
        match self {
            Unit::Mbps => "Mbps",
            Unit::MBytesPerSec => "MB/s",
        }
    }

    /// Converts a [`BitRate`] into this unit as a floating-point value.
    pub fn convert(self, rate: BitRate) -> f64 {
        match self {
            Unit::Mbps => rate.as_mbps(),
            Unit::MBytesPerSec => rate.as_mbytes_per_sec(),
        }
    }

    /// Formats a [`BitRate`] with two decimal places and the unit suffix.
    pub fn format(self, rate: BitRate) -> String {
        rate.format(self)
    }
}

/// Bufferbloat severity grade derived from added median latency under load.
///
/// Thresholds follow Waveform's grading bands:
/// - `A+`: `< 5 ms`
/// - `A`: `< 30 ms`
/// - `B`: `< 60 ms`
/// - `C`: `< 200 ms`
/// - `D`: `< 400 ms`
/// - `F`: `>= 400 ms`
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub enum BufferbloatGrade {
    #[serde(rename = "A+")]
    APlus,
    A,
    B,
    C,
    D,
    F,
}

impl BufferbloatGrade {
    /// Waveform-style grading based on added latency under load (ms).
    pub fn from_delta_ms(delta_ms: f64) -> Self {
        let d = delta_ms.max(0.0);
        if d < 5.0 {
            Self::APlus
        } else if d < 30.0 {
            Self::A
        } else if d < 60.0 {
            Self::B
        } else if d < 200.0 {
            Self::C
        } else if d < 400.0 {
            Self::D
        } else {
            Self::F
        }
    }

    /// Letter grade label (`"A+"`, `"A"`, ..., `"F"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::APlus => "A+",
            Self::A => "A",
            Self::B => "B",
            Self::C => "C",
            Self::D => "D",
            Self::F => "F",
        }
    }

    /// Plain-English description of this bufferbloat grade.
    pub fn summary(self) -> &'static str {
        match self {
            Self::APlus => "Minimal latency under load",
            Self::A => "Low latency under load",
            Self::B => "Slight bufferbloat",
            Self::C => "Moderate bufferbloat",
            Self::D => "High bufferbloat",
            Self::F => "Severe bufferbloat",
        }
    }
}

impl fmt::Display for BufferbloatGrade {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Combined download/upload bufferbloat assessment against unloaded latency.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BufferbloatSummary {
    /// Overall grade based on `max_delta_ms`.
    pub grade: BufferbloatGrade,
    /// Added median latency during download (`loaded - unloaded`, clamped `>= 0`).
    pub download_delta_ms: Option<f64>,
    /// Added median latency during upload (`loaded - unloaded`, clamped `>= 0`).
    pub upload_delta_ms: Option<f64>,
    /// Worst added median latency across available download and upload directions.
    pub max_delta_ms: f64,
}

impl BufferbloatSummary {
    /// Computes bufferbloat deltas and grade from unloaded and loaded latency stats.
    ///
    /// Returns `None` if unloaded latency or both loaded latencies are unavailable.
    pub fn compute(
        unloaded: Option<&LatencyStats>,
        download_loaded: Option<&LatencyStats>,
        upload_loaded: Option<&LatencyStats>,
    ) -> Option<Self> {
        let base = unloaded?.median_ms;
        let download_delta_ms = download_loaded.map(|l| (l.median_ms - base).max(0.0));
        let upload_delta_ms = upload_loaded.map(|l| (l.median_ms - base).max(0.0));

        let max_delta_ms = match (download_delta_ms, upload_delta_ms) {
            (Some(d), Some(u)) => d.max(u),
            (Some(d), None) => d,
            (None, Some(u)) => u,
            (None, None) => return None,
        };

        Some(Self {
            grade: BufferbloatGrade::from_delta_ms(max_delta_ms),
            download_delta_ms,
            upload_delta_ms,
            max_delta_ms,
        })
    }
}

/// Summary statistics for a series of HTTP RTT latency probes (in milliseconds).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LatencyStats {
    pub min_ms: f64,
    pub avg_ms: f64,
    pub median_ms: f64,
    pub p95_ms: f64,
    /// Mean absolute difference between consecutive RTT samples (in chronological order).
    pub jitter_ms: f64,
    /// Total probe attempts made (excluding cancelled probes).
    pub sent: usize,
    /// Number of probes that timed out or failed with a non-cancelled error.
    pub lost: usize,
    /// Percentage of failed probes (`lost / sent * 100`).
    pub loss_pct: f64,
    /// Individual successful RTT samples in chronological order (ms).
    pub samples_ms: Vec<f64>,
}

impl LatencyStats {
    /// Builds [`LatencyStats`] assuming zero lost probes.
    pub fn from_samples(samples_ms: Vec<f64>) -> Option<Self> {
        let sent = samples_ms.len();
        Self::from_measurements(samples_ms, sent, 0)
    }

    /// Builds [`LatencyStats`] from successful RTT samples along with total `sent` and `lost` counts.
    ///
    /// Non-finite or negative values are discarded; returns `None` if no valid samples remain.
    pub fn from_measurements(samples_ms: Vec<f64>, sent: usize, lost: usize) -> Option<Self> {
        let valid: Vec<f64> = samples_ms
            .into_iter()
            .filter(|v| v.is_finite() && *v >= 0.0)
            .collect();
        if valid.is_empty() {
            return None;
        }

        let total_sent = sent.max(valid.len() + lost);
        let loss_pct = if total_sent == 0 {
            0.0
        } else {
            (lost as f64 / total_sent as f64) * 100.0
        };

        let avg_ms = valid.iter().sum::<f64>() / valid.len() as f64;
        let jitter_ms = if valid.len() < 2 {
            0.0
        } else {
            let diff_sum: f64 = valid.windows(2).map(|w| (w[1] - w[0]).abs()).sum();
            diff_sum / (valid.len() - 1) as f64
        };

        let mut sorted = valid.clone();
        sorted.sort_by(f64::total_cmp);

        let min_ms = sorted[0];
        let median_ms = percentile(&sorted, 0.50);
        let p95_ms = percentile(&sorted, 0.95);

        Some(Self {
            min_ms,
            avg_ms,
            median_ms,
            p95_ms,
            jitter_ms,
            sent: total_sent,
            lost,
            loss_pct,
            samples_ms: valid,
        })
    }
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    debug_assert!(!sorted.is_empty());
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = p.clamp(0.0, 1.0) * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = idx - lo as f64;
        sorted[lo] + (sorted[hi] - sorted[lo]) * frac
    }
}

/// Throughput and concurrent loaded latency results for a transfer phase.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TransferStats {
    /// Sustained steady-state throughput (post-warmup). Serialized as `"bps"` in JSON.
    #[serde(rename = "bps")]
    pub rate: BitRate,
    /// Total bytes transferred across the entire phase.
    pub bytes: ByteSize,
    /// Total elapsed wall-clock duration of the phase in seconds.
    pub duration_secs: f64,
    /// Latency measured concurrently on an isolated connection during the transfer.
    pub loaded_latency: Option<LatencyStats>,
}

impl TransferStats {
    /// Steady-state throughput in decimal megabits per second (`Mbps`).
    pub fn mbps(&self) -> f64 {
        self.rate.as_mbps()
    }

    /// Steady-state throughput in decimal megabytes per second (`MB/s`).
    pub fn mbytes_per_sec(&self) -> f64 {
        self.rate.as_mbytes_per_sec()
    }
}

#[derive(Debug, Default)]
pub(crate) struct ThroughputTracker {
    points: Vec<(Duration, u64)>,
}

impl ThroughputTracker {
    pub fn new() -> Self {
        Self {
            points: vec![(Duration::ZERO, 0)],
        }
    }

    pub fn record(&mut self, elapsed: Duration, total_bytes: u64) {
        self.points.push((elapsed, total_bytes));
    }

    /// Rolling window throughput for smooth live display.
    pub fn instant_rate(&self, window: Duration) -> BitRate {
        let Some(&(last_t, last_b)) = self.points.last() else {
            return BitRate::ZERO;
        };
        if last_t.is_zero() {
            return BitRate::ZERO;
        }
        let target = last_t.saturating_sub(window);
        let &(start_t, start_b) = self
            .points
            .iter()
            .find(|&&(t, _)| t >= target)
            .unwrap_or(&self.points[0]);

        rate_between(start_t, start_b, last_t, last_b)
    }

    /// Sustained throughput after discarding the TCP slow-start warmup period.
    pub fn steady_state_rate(&self, warmup: Duration) -> BitRate {
        let Some(&(last_t, last_b)) = self.points.last() else {
            return BitRate::ZERO;
        };
        if last_t.is_zero() || last_b == 0 {
            return BitRate::ZERO;
        }

        // Only trim warmup when enough post-warmup measurement window exists.
        let baseline = self
            .points
            .iter()
            .find(|&&(t, _)| t >= warmup)
            .filter(|&&(t, b)| last_t.saturating_sub(t) >= Duration::from_millis(200) && last_b > b)
            .copied()
            .unwrap_or(self.points[0]);

        rate_between(baseline.0, baseline.1, last_t, last_b)
    }
}

fn rate_between(start_t: Duration, start_b: u64, end_t: Duration, end_b: u64) -> BitRate {
    let dt = end_t.saturating_sub(start_t);
    let delta = ByteSize::from_bytes(end_b.saturating_sub(start_b));
    BitRate::from_transfer(delta, dt)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latency_stats_computes_min_avg_median_p95_jitter_and_loss() {
        let stats = LatencyStats::from_measurements(vec![10.0, 20.0, 15.0, 30.0], 5, 1).unwrap();
        assert_eq!(stats.min_ms, 10.0);
        assert!((stats.avg_ms - 18.75).abs() < 1e-9);
        assert!((stats.median_ms - 17.5).abs() < 1e-9);
        // Chronological diffs: |20-10|=10, |15-20|=5, |30-15|=15 => mean 10.0
        assert!((stats.jitter_ms - 10.0).abs() < 1e-9);
        assert!(stats.p95_ms >= 28.0 && stats.p95_ms <= 30.0);
        assert_eq!(stats.sent, 5);
        assert_eq!(stats.lost, 1);
        assert!((stats.loss_pct - 20.0).abs() < 1e-9);
    }

    #[test]
    fn latency_stats_handles_single_and_invalid_samples() {
        assert!(LatencyStats::from_samples(vec![]).is_none());
        assert!(LatencyStats::from_samples(vec![f64::NAN, -1.0]).is_none());

        let single = LatencyStats::from_samples(vec![12.5]).unwrap();
        assert_eq!(single.min_ms, 12.5);
        assert_eq!(single.median_ms, 12.5);
        assert_eq!(single.jitter_ms, 0.0);
        assert_eq!(single.loss_pct, 0.0);
    }

    #[test]
    fn bufferbloat_grading_thresholds_and_summary() {
        assert_eq!(
            BufferbloatGrade::from_delta_ms(2.0),
            BufferbloatGrade::APlus
        );
        assert_eq!(BufferbloatGrade::from_delta_ms(20.0), BufferbloatGrade::A);
        assert_eq!(BufferbloatGrade::from_delta_ms(45.0), BufferbloatGrade::B);
        assert_eq!(BufferbloatGrade::from_delta_ms(120.0), BufferbloatGrade::C);
        assert_eq!(BufferbloatGrade::from_delta_ms(350.0), BufferbloatGrade::D);
        assert_eq!(BufferbloatGrade::from_delta_ms(500.0), BufferbloatGrade::F);

        let unloaded = LatencyStats::from_samples(vec![20.0]).unwrap();
        let dl = LatencyStats::from_samples(vec![45.0]).unwrap();
        let ul = LatencyStats::from_samples(vec![170.0]).unwrap();
        let summary = BufferbloatSummary::compute(Some(&unloaded), Some(&dl), Some(&ul)).unwrap();
        assert_eq!(summary.grade, BufferbloatGrade::C);
        assert_eq!(summary.download_delta_ms, Some(25.0));
        assert_eq!(summary.upload_delta_ms, Some(150.0));
        assert_eq!(summary.max_delta_ms, 150.0);
    }

    #[test]
    fn throughput_tracker_trims_warmup() {
        let mut tracker = ThroughputTracker::new();
        tracker.record(Duration::from_secs(1), 1_000_000);
        tracker.record(Duration::from_secs(2), 11_000_000);
        tracker.record(Duration::from_secs(3), 21_000_000);
        tracker.record(Duration::from_secs(4), 31_000_000);

        let steady = tracker.steady_state_rate(Duration::from_secs(1));
        assert_eq!(steady, BitRate::from_mbps(80));

        let instant = tracker.instant_rate(Duration::from_secs(1));
        assert_eq!(instant, BitRate::from_mbps(80));
    }

    #[test]
    fn unit_formatting() {
        assert_eq!(Unit::Mbps.format(BitRate::from_mbps(125)), "125.00 Mbps");
        assert_eq!(
            Unit::MBytesPerSec.format(BitRate::from_mbps(80)),
            "10.00 MB/s"
        );
    }
}
