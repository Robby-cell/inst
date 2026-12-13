use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use futures_util::{StreamExt, stream};
use reqwest::header::{AUTHORIZATION, CONTENT_LENGTH, HeaderMap, HeaderValue, RETRY_AFTER};
use reqwest::{Body, Certificate, Client, Response, StatusCode};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use zeroize::Zeroizing;

use crate::cloudflare::{self, ServerInfo};
use crate::error::{InstError, Result};
use crate::metrics::{BufferbloatSummary, LatencyStats, ThroughputTracker, TransferStats};
use crate::throttle::ByteLimiter;
use crate::types::{AuthToken, BitRate, ByteSize, PingCount, RateLimit, ServerUrl, StreamCount};

const DOWNLOAD_INITIAL_CHUNK: usize = 256 * 1024;
const DOWNLOAD_MIN_CHUNK: usize = 256 * 1024;
const DOWNLOAD_MAX_CHUNK: usize = 4 * 1024 * 1024;
const UPLOAD_INITIAL_CHUNK: usize = 64 * 1024;
const UPLOAD_MIN_CHUNK: usize = 64 * 1024;
const UPLOAD_MAX_CHUNK: usize = 4 * 1024 * 1024;
const TICK_INTERVAL: Duration = Duration::from_millis(100);
const INSTANT_WINDOW: Duration = Duration::from_secs(1);
const MAX_LOADED_PROBE_TIMEOUT: Duration = Duration::from_secs(4);

/// IP address family preference for outgoing connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IpVersion {
    /// Use the OS default (dual-stack).
    #[default]
    Auto,
    /// Bind local sockets to IPv4 (`0.0.0.0`).
    V4,
    /// Bind local sockets to IPv6 (`::`).
    V6,
}

/// Execution phase of a speed test run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Phase {
    Warmup,
    Latency,
    Download,
    Upload,
}

/// Real-time progress events emitted during [`run`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ProgressEvent {
    /// Server/edge metadata parsed from the warmup response headers.
    ServerDetected(ServerInfo),
    /// A test phase is starting.
    PhaseStarted(Phase),
    /// A latency probe succeeded (either unloaded or concurrent loaded).
    PingSample {
        phase: Phase,
        index: usize,
        total: Option<usize>,
        rtt_ms: f64,
    },
    /// A latency probe timed out or failed (non-fatal unless all probes fail).
    PingLost {
        phase: Phase,
        index: usize,
        total: Option<usize>,
    },
    /// Periodic transfer snapshot (~10 Hz) with a 1-second rolling throughput rate.
    ThroughputTick {
        phase: Phase,
        elapsed_secs: f64,
        duration_secs: f64,
        instant_rate: BitRate,
        total_bytes: ByteSize,
        latest_rtt_ms: Option<f64>,
    },
    /// A test phase finished.
    PhaseCompleted(Phase),
}

/// Configuration for a speed test run passed to [`run`].
#[derive(Clone)]
pub struct Config {
    /// Base URL of the speed test server (defaults to [`ServerUrl::cloudflare`]).
    pub base_url: ServerUrl,
    /// Concurrent HTTP/1.1 TCP streams per transfer direction (`1..=32`).
    pub streams: StreamCount,
    /// Wall-clock duration for each enabled transfer phase (`>= 500ms`).
    pub duration: Duration,
    /// Initial window trimmed from steady-state throughput to exclude TCP slow-start.
    pub warmup: Duration,
    /// Number of unloaded latency probes (`1..=100`).
    pub ping_samples: PingCount,
    /// Pause between concurrent loaded-latency probes during download/upload.
    pub loaded_ping_interval: Duration,
    /// Per-request HTTP timeout.
    pub request_timeout: Duration,
    /// Run the unloaded latency phase.
    pub run_ping: bool,
    /// Run the download throughput phase.
    pub run_download: bool,
    /// Run the upload throughput phase.
    pub run_upload: bool,
    /// Probe latency concurrently during download/upload to measure bufferbloat.
    pub measure_loaded_latency: bool,
    /// IP family preference (`Auto`, `V4`, or `V6`).
    pub ip_version: IpVersion,
    /// Optional Bearer token sent via `Authorization: Bearer <token>`.
    pub auth_token: Option<AuthToken>,
    /// Optional PEM-encoded CA or self-signed server certificate bundle to trust.
    pub ca_cert_pem: Option<Vec<u8>>,
    /// Disable TLS certificate verification (insecure; intended for LAN testing only).
    pub danger_accept_invalid_certs: bool,
    /// Optional artificial download throttle cap (`None` = unlimited).
    pub download_limit: Option<RateLimit>,
    /// Optional artificial upload throttle cap (`None` = unlimited).
    pub upload_limit: Option<RateLimit>,
}

impl fmt::Debug for Config {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Config")
            .field("base_url", &self.base_url)
            .field("streams", &self.streams)
            .field("duration", &self.duration)
            .field("warmup", &self.warmup)
            .field("ping_samples", &self.ping_samples)
            .field("loaded_ping_interval", &self.loaded_ping_interval)
            .field("request_timeout", &self.request_timeout)
            .field("run_ping", &self.run_ping)
            .field("run_download", &self.run_download)
            .field("run_upload", &self.run_upload)
            .field("measure_loaded_latency", &self.measure_loaded_latency)
            .field("ip_version", &self.ip_version)
            .field("auth_token", &self.auth_token)
            .field("ca_cert_pem_len", &self.ca_cert_pem.as_ref().map(Vec::len))
            .field(
                "danger_accept_invalid_certs",
                &self.danger_accept_invalid_certs,
            )
            .field("download_limit", &self.download_limit)
            .field("upload_limit", &self.upload_limit)
            .finish()
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            base_url: ServerUrl::default(),
            streams: StreamCount::default(),
            duration: Duration::from_secs(8),
            warmup: Duration::from_secs(1),
            ping_samples: PingCount::default(),
            loaded_ping_interval: Duration::from_millis(250),
            request_timeout: Duration::from_secs(15),
            run_ping: true,
            run_download: true,
            run_upload: true,
            measure_loaded_latency: true,
            ip_version: IpVersion::Auto,
            auth_token: None,
            ca_cert_pem: None,
            danger_accept_invalid_certs: false,
            download_limit: None,
            upload_limit: None,
        }
    }
}

impl Config {
    /// Validates runtime constraints before any network connections are opened.
    pub fn validate(&self) -> Result<()> {
        if self.duration < Duration::from_millis(500) {
            return Err(InstError::InvalidConfig(
                "duration must be at least 500ms".into(),
            ));
        }
        if self.request_timeout.is_zero() {
            return Err(InstError::InvalidConfig(
                "request_timeout must be greater than zero".into(),
            ));
        }
        if !self.run_ping && !self.run_download && !self.run_upload {
            return Err(InstError::InvalidConfig(
                "at least one test phase must be enabled".into(),
            ));
        }
        if let Some(ref pem) = self.ca_cert_pem {
            let certs = Certificate::from_pem_bundle(pem).map_err(|err| {
                InstError::InvalidConfig(format!("invalid CA certificate PEM: {err}"))
            })?;
            if certs.is_empty() {
                return Err(InstError::InvalidConfig(
                    "CA certificate PEM contains no certificates".into(),
                ));
            }
        }
        Ok(())
    }

    fn effective_warmup(&self) -> Duration {
        self.warmup.min(self.duration / 3)
    }
}

/// Aggregated results returned by [`run`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpeedTestResult {
    /// Server/edge metadata if returned in response headers.
    pub server: Option<ServerInfo>,
    /// Unloaded latency and jitter statistics.
    pub latency: Option<LatencyStats>,
    /// Download throughput and loaded download latency.
    pub download: Option<TransferStats>,
    /// Upload throughput and loaded upload latency.
    pub upload: Option<TransferStats>,
    /// Overall bufferbloat grade comparing loaded latency against unloaded latency.
    pub bufferbloat: Option<BufferbloatSummary>,
}

/// Runs a speed test according to `config`, streaming optional [`ProgressEvent`] updates.
///
/// Uses two isolated HTTP/1.1 keep-alive clients: `transfer_client` drives `config.streams`
/// parallel TCP connections, while `probe_client` keeps loaded-latency probes on a separate
/// socket so results reflect network bufferbloat rather than client-side stream queueing.
///
/// Upload bytes are credited only after the server returns HTTP `200 OK` (using adaptive
/// `64 KB`–`4 MB` chunks) so kernel socket send buffers cannot inflate measured upload speed.
///
/// Cancelling `cancel` aborts in-flight workers and returns [`InstError::Cancelled`].
pub async fn run(
    config: &Config,
    progress: Option<mpsc::Sender<ProgressEvent>>,
    cancel: CancellationToken,
) -> Result<SpeedTestResult> {
    config.validate()?;

    // Dedicated clients: HTTP/1.1 keep-alive ensures N streams use N real TCP connections,
    // and keeps loaded latency probes isolated from bulk transfer sockets.
    let probe_client = build_client(config)?;
    let transfer_client = build_client(config)?;

    emit(&progress, ProgressEvent::PhaseStarted(Phase::Warmup));
    let server =
        warmup_and_detect(&probe_client, &config.base_url, config.ip_version, &cancel).await?;
    if let Some(ref info) = server {
        emit(&progress, ProgressEvent::ServerDetected(info.clone()));
    }
    emit(&progress, ProgressEvent::PhaseCompleted(Phase::Warmup));

    let latency = if config.run_ping {
        Some(measure_unloaded_latency(&probe_client, config, &progress, &cancel).await?)
    } else {
        None
    };

    let download = if config.run_download {
        Some(
            measure_transfer(
                Phase::Download,
                &transfer_client,
                &probe_client,
                config,
                &progress,
                &cancel,
            )
            .await?,
        )
    } else {
        None
    };

    let upload = if config.run_upload {
        Some(
            measure_transfer(
                Phase::Upload,
                &transfer_client,
                &probe_client,
                config,
                &progress,
                &cancel,
            )
            .await?,
        )
    } else {
        None
    };

    let bufferbloat = BufferbloatSummary::compute(
        latency.as_ref(),
        download.as_ref().and_then(|d| d.loaded_latency.as_ref()),
        upload.as_ref().and_then(|u| u.loaded_latency.as_ref()),
    );

    Ok(SpeedTestResult {
        server,
        latency,
        download,
        upload,
        bufferbloat,
    })
}

fn build_client(config: &Config) -> Result<Client> {
    let mut builder = Client::builder()
        .http1_only()
        .redirect(reqwest::redirect::Policy::none())
        .min_tls_version(reqwest::tls::Version::TLS_1_2)
        .pool_max_idle_per_host(config.streams.get().max(2))
        .timeout(config.request_timeout)
        .user_agent(concat!("inst/", env!("CARGO_PKG_VERSION")));

    if let Some(ref token) = config.auth_token {
        let mut headers = HeaderMap::new();
        let header_val = Zeroizing::new(format!("Bearer {}", token.as_str()));
        let mut value = HeaderValue::from_str(&header_val)
            .map_err(|err| InstError::InvalidConfig(format!("invalid auth_token header: {err}")))?;
        value.set_sensitive(true);
        headers.insert(AUTHORIZATION, value);
        builder = builder.default_headers(headers);
    }

    if let Some(ref pem) = config.ca_cert_pem {
        let certs = Certificate::from_pem_bundle(pem).map_err(|err| {
            InstError::InvalidConfig(format!("invalid CA certificate PEM: {err}"))
        })?;
        for cert in certs {
            builder = builder.add_root_certificate(cert);
        }
    }

    if config.danger_accept_invalid_certs {
        builder = builder.danger_accept_invalid_certs(true);
    }

    match config.ip_version {
        IpVersion::Auto => {}
        IpVersion::V4 => {
            builder = builder.local_address(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
        IpVersion::V6 => {
            builder = builder.local_address(IpAddr::V6(Ipv6Addr::UNSPECIFIED));
        }
    }

    Ok(builder.build()?)
}

async fn warmup_and_detect(
    client: &Client,
    base_url: &ServerUrl,
    ip_version: IpVersion,
    cancel: &CancellationToken,
) -> Result<Option<ServerInfo>> {
    let url = cloudflare::down_url(base_url, 0);
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(InstError::Cancelled),
        res = client.get(&url).send() => res.map_err(|e| map_reqwest_err(e, ip_version, base_url))?,
    };
    check_response_status(&resp, &url)?;
    let server = ServerInfo::from_headers(resp.headers());
    let _ = resp.bytes().await;
    Ok(server)
}

async fn ping_once(
    client: &Client,
    url: &str,
    timeout: Option<Duration>,
    ip_version: IpVersion,
    base_url: &ServerUrl,
    cancel: &CancellationToken,
) -> Result<f64> {
    let start = Instant::now();
    let mut req = client.get(url);
    if let Some(t) = timeout {
        req = req.timeout(t);
    }
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(InstError::Cancelled),
        res = req.send() => res.map_err(|e| map_reqwest_err(e, ip_version, base_url))?,
    };
    check_response_status(&resp, url)?;
    tokio::select! {
        _ = cancel.cancelled() => return Err(InstError::Cancelled),
        res = resp.bytes() => { res.map_err(|e| map_reqwest_err(e, ip_version, base_url))?; }
    }
    Ok(start.elapsed().as_secs_f64() * 1000.0)
}

async fn measure_unloaded_latency(
    client: &Client,
    config: &Config,
    progress: &Option<mpsc::Sender<ProgressEvent>>,
    cancel: &CancellationToken,
) -> Result<LatencyStats> {
    emit(progress, ProgressEvent::PhaseStarted(Phase::Latency));
    let url = cloudflare::down_url(&config.base_url, 0);
    let total_pings = config.ping_samples.get();
    let mut samples = Vec::with_capacity(total_pings);
    let mut lost = 0usize;
    let mut last_err: Option<InstError> = None;

    for idx in 0..total_pings {
        match ping_once(
            client,
            &url,
            None,
            config.ip_version,
            &config.base_url,
            cancel,
        )
        .await
        {
            Ok(rtt_ms) => {
                samples.push(rtt_ms);
                emit(
                    progress,
                    ProgressEvent::PingSample {
                        phase: Phase::Latency,
                        index: idx + 1,
                        total: Some(total_pings),
                        rtt_ms,
                    },
                );
            }
            Err(err @ (InstError::Cancelled | InstError::RateLimited { .. })) => return Err(err),
            Err(err) => {
                lost += 1;
                last_err = Some(err);
                emit(
                    progress,
                    ProgressEvent::PingLost {
                        phase: Phase::Latency,
                        index: idx + 1,
                        total: Some(total_pings),
                    },
                );
            }
        }
    }

    emit(progress, ProgressEvent::PhaseCompleted(Phase::Latency));
    LatencyStats::from_measurements(samples, total_pings, lost)
        .ok_or_else(|| last_err.unwrap_or_else(|| InstError::NoSamples("unloaded latency".into())))
}

async fn measure_transfer(
    phase: Phase,
    transfer_client: &Client,
    probe_client: &Client,
    config: &Config,
    progress: &Option<mpsc::Sender<ProgressEvent>>,
    cancel: &CancellationToken,
) -> Result<TransferStats> {
    emit(progress, ProgressEvent::PhaseStarted(phase));

    let phase_cancel = cancel.child_token();
    let total_bytes = Arc::new(AtomicU64::new(0));
    let latest_rtt_bits = Arc::new(AtomicU64::new(f64::NAN.to_bits()));

    // Spawn bulk transfer workers.
    let mut workers: JoinSet<Result<()>> = JoinSet::new();
    let upload_buf = (phase == Phase::Upload).then(|| Bytes::from(vec![0u8; UPLOAD_MAX_CHUNK]));
    let phase_limit = match phase {
        Phase::Download => config.download_limit,
        Phase::Upload => config.upload_limit,
        _ => None,
    };
    let streams = config.streams.get();
    let shared_ctx = Arc::new(TransferWorkerCtx {
        client: transfer_client.clone(),
        base_url: config.base_url.clone(),
        ip_version: config.ip_version,
        counter: Arc::clone(&total_bytes),
        limiter: phase_limit.map(ByteLimiter::new),
        limit: phase_limit,
        streams,
        cancel: phase_cancel.clone(),
    });

    for _ in 0..streams {
        let ctx = Arc::clone(&shared_ctx);
        let payload = upload_buf.clone();

        workers.spawn(async move {
            match phase {
                Phase::Download => download_worker(ctx).await,
                Phase::Upload => {
                    upload_worker(ctx, payload.expect("upload buffer initialized")).await
                }
                _ => Ok(()),
            }
        });
    }

    // Spawn concurrent loaded-latency prober on its own isolated keep-alive client.
    let probe_handle = if config.measure_loaded_latency {
        let client = probe_client.clone();
        let base_url = config.base_url.clone();
        let ip_version = config.ip_version;
        let ping_url = cloudflare::down_url(&config.base_url, 0);
        let interval = config.loaded_ping_interval;
        let probe_timeout = config.request_timeout.min(MAX_LOADED_PROBE_TIMEOUT);
        let token = phase_cancel.clone();
        let latest_rtt = Arc::clone(&latest_rtt_bits);
        let progress_tx = progress.clone();

        Some(tokio::spawn(async move {
            let mut samples = Vec::new();
            let mut sent = 0usize;
            let mut lost = 0usize;
            while !token.is_cancelled() {
                match ping_once(
                    &client,
                    &ping_url,
                    Some(probe_timeout),
                    ip_version,
                    &base_url,
                    &token,
                )
                .await
                {
                    Ok(rtt_ms) => {
                        sent += 1;
                        samples.push(rtt_ms);
                        latest_rtt.store(rtt_ms.to_bits(), Ordering::Relaxed);
                        emit(
                            &progress_tx,
                            ProgressEvent::PingSample {
                                phase,
                                index: sent,
                                total: None,
                                rtt_ms,
                            },
                        );
                    }
                    Err(InstError::Cancelled | InstError::RateLimited { .. }) => break,
                    Err(_) => {
                        sent += 1;
                        lost += 1;
                        emit(
                            &progress_tx,
                            ProgressEvent::PingLost {
                                phase,
                                index: sent,
                                total: None,
                            },
                        );
                    }
                }
                tokio::select! {
                    _ = token.cancelled() => break,
                    _ = tokio::time::sleep(interval) => {}
                }
            }
            (samples, sent, lost)
        }))
    } else {
        None
    };

    let start = Instant::now();
    let mut tracker = ThroughputTracker::new();
    let mut ticker = tokio::time::interval(TICK_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    ticker.tick().await; // consume immediate first tick
    let deadline = tokio::time::sleep(config.duration);
    tokio::pin!(deadline);
    let mut first_err: Option<InstError> = None;
    let mut rate_limited: Option<InstError> = None;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => {
                phase_cancel.cancel();
                workers.abort_all();
                if let Some(h) = probe_handle {
                    h.abort();
                }
                return Err(InstError::Cancelled);
            }
            Some(joined) = workers.join_next(), if !workers.is_empty() => {
                if let Ok(Err(err)) = joined
                    && !matches!(err, InstError::Cancelled)
                {
                    if matches!(err, InstError::RateLimited { .. }) {
                        // Stop all workers and probes immediately so we respect server backoff.
                        rate_limited = Some(err);
                        phase_cancel.cancel();
                        break;
                    }
                    if first_err.is_none() {
                        first_err = Some(err);
                    }
                }
                if workers.is_empty() {
                    break;
                }
            }
            _ = &mut deadline => break,
            _ = ticker.tick() => {
                let elapsed = start.elapsed();
                let bytes = total_bytes.load(Ordering::Relaxed);
                tracker.record(elapsed, bytes);
                let rtt_val = f64::from_bits(latest_rtt_bits.load(Ordering::Relaxed));
                emit(
                    progress,
                    ProgressEvent::ThroughputTick {
                        phase,
                        elapsed_secs: elapsed.as_secs_f64(),
                        duration_secs: config.duration.as_secs_f64(),
                        instant_rate: tracker.instant_rate(INSTANT_WINDOW),
                        total_bytes: ByteSize::from_bytes(bytes),
                        latest_rtt_ms: rtt_val.is_finite().then_some(rtt_val),
                    },
                );
            }
        }
    }

    let final_elapsed = start.elapsed();
    let final_bytes = total_bytes.load(Ordering::Relaxed);
    tracker.record(final_elapsed, final_bytes);

    phase_cancel.cancel();

    while let Some(joined) = workers.join_next().await {
        if let Ok(Err(err)) = joined
            && !matches!(err, InstError::Cancelled)
        {
            if matches!(err, InstError::RateLimited { .. }) && rate_limited.is_none() {
                rate_limited = Some(err);
            } else if first_err.is_none() {
                first_err = Some(err);
            }
        }
    }

    let loaded_latency = match probe_handle {
        Some(handle) => handle
            .await
            .ok()
            .and_then(|(samples, sent, lost)| LatencyStats::from_measurements(samples, sent, lost)),
        None => None,
    };

    if cancel.is_cancelled() {
        return Err(InstError::Cancelled);
    }

    if let Some(err) = rate_limited {
        return Err(err);
    }

    if final_bytes == 0 {
        if let Some(err) = first_err {
            return Err(err);
        }
        return Err(InstError::NoSamples(format!("{phase:?}")));
    }

    let rate = tracker.steady_state_rate(config.effective_warmup());

    emit(progress, ProgressEvent::PhaseCompleted(phase));

    Ok(TransferStats {
        rate,
        bytes: ByteSize::from_bytes(final_bytes),
        duration_secs: final_elapsed.as_secs_f64(),
        loaded_latency,
    })
}

struct TransferWorkerCtx {
    client: Client,
    base_url: ServerUrl,
    ip_version: IpVersion,
    counter: Arc<AtomicU64>,
    limiter: Option<ByteLimiter>,
    limit: Option<RateLimit>,
    streams: usize,
    cancel: CancellationToken,
}

async fn download_worker(ctx: Arc<TransferWorkerCtx>) -> Result<()> {
    // Adaptive chunk sizing avoids firing four huge (25+ MB) requests up front,
    // preventing wasted mid-flight aborts and large-chunk rate limits on public endpoints.
    let max_chunk = match ctx.limit {
        Some(lim) => (lim.bytes_per_sec().get() as usize / ctx.streams / 2)
            .clamp(16 * 1024, DOWNLOAD_MAX_CHUNK),
        None => DOWNLOAD_MAX_CHUNK,
    };
    let min_chunk = DOWNLOAD_MIN_CHUNK.min(max_chunk);
    let mut chunk_size = DOWNLOAD_INITIAL_CHUNK.min(max_chunk);

    while !ctx.cancel.is_cancelled() {
        let url = cloudflare::down_url(&ctx.base_url, chunk_size);
        let req_start = Instant::now();

        let resp = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(()),
            res = ctx.client.get(&url).send() => res.map_err(|e| map_reqwest_err(e, ctx.ip_version, &ctx.base_url))?,
        };
        check_response_status(&resp, &url)?;

        let mut stream = resp.bytes_stream();
        loop {
            let next_chunk = tokio::select! {
                _ = ctx.cancel.cancelled() => return Ok(()),
                item = stream.next() => item,
            };
            match next_chunk {
                Some(Ok(chunk)) => {
                    if let Some(ref lim) = ctx.limiter
                        && !lim.acquire(chunk.len(), &ctx.cancel).await
                    {
                        return Ok(());
                    }
                    ctx.counter.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                }
                Some(Err(err)) => return Err(map_reqwest_err(err, ctx.ip_version, &ctx.base_url)),
                None => break,
            }
        }

        let elapsed = req_start.elapsed();
        if elapsed < Duration::from_millis(50) {
            chunk_size = (chunk_size * 4).min(max_chunk);
        } else if elapsed < Duration::from_millis(250) {
            chunk_size = (chunk_size * 2).min(max_chunk);
        } else if elapsed > Duration::from_millis(1500) {
            chunk_size = (chunk_size / 2).max(min_chunk);
        }
    }
    Ok(())
}

async fn upload_worker(ctx: Arc<TransferWorkerCtx>, payload_buf: Bytes) -> Result<()> {
    let url = cloudflare::up_url(&ctx.base_url);
    let max_chunk = match ctx.limit {
        Some(lim) => (lim.bytes_per_sec().get() as usize / ctx.streams / 3)
            .clamp(16 * 1024, UPLOAD_MAX_CHUNK),
        None => UPLOAD_MAX_CHUNK,
    };
    let min_chunk = UPLOAD_MIN_CHUNK.min(max_chunk);
    let mut chunk_size = UPLOAD_INITIAL_CHUNK.min(max_chunk);

    while !ctx.cancel.is_cancelled() {
        let req_start = Instant::now();
        let req = ctx
            .client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/octet-stream")
            .header(CONTENT_LENGTH, chunk_size);
        let req = if ctx.limiter.is_some() {
            req.body(Body::wrap_stream(paced_upload_stream(
                payload_buf.clone(),
                chunk_size,
                Arc::clone(&ctx),
            )))
        } else {
            req.body(payload_buf.slice(0..chunk_size))
        };

        let resp = tokio::select! {
            _ = ctx.cancel.cancelled() => return Ok(()),
            res = req.send() => res.map_err(|e| map_reqwest_err(e, ctx.ip_version, &ctx.base_url))?,
        };
        check_response_status(&resp, &url)?;

        // Only credit bytes after the server acknowledges receipt so kernel send buffers
        // cannot inflate measured upload speed.
        let acknowledged =
            cloudflare::upload_bytes_from_headers(resp.headers()).unwrap_or(chunk_size as u64);
        let _ = resp.bytes().await;
        ctx.counter.fetch_add(acknowledged, Ordering::Relaxed);

        // Adapt chunk size so fast links avoid RTT overhead and slow links still complete multiple POSTs.
        let elapsed = req_start.elapsed();
        if elapsed < Duration::from_millis(50) {
            chunk_size = (chunk_size * 4).min(max_chunk);
        } else if elapsed < Duration::from_millis(250) {
            chunk_size = (chunk_size * 2).min(max_chunk);
        } else if elapsed > Duration::from_millis(1500) {
            chunk_size = (chunk_size / 2).max(min_chunk);
        }
    }
    Ok(())
}

fn paced_upload_stream(
    buf: Bytes,
    total: usize,
    ctx: Arc<TransferWorkerCtx>,
) -> impl futures_util::Stream<Item = std::io::Result<Bytes>> {
    let slice_sz = ctx
        .limiter
        .as_ref()
        .map_or(64 * 1024, |lim| lim.slice_size(64 * 1024));
    stream::unfold(0usize, move |sent| {
        let buf = buf.clone();
        let ctx = Arc::clone(&ctx);
        async move {
            if sent >= total {
                return None;
            }
            let n = (total - sent).min(slice_sz);
            if let Some(ref lim) = ctx.limiter
                && !lim.acquire(n, &ctx.cancel).await
            {
                return Some((
                    Err(std::io::Error::new(
                        std::io::ErrorKind::Interrupted,
                        "cancelled",
                    )),
                    total,
                ));
            }
            Some((Ok(buf.slice(0..n)), sent + n))
        }
    })
}

fn check_response_status(resp: &Response, url: &str) -> Result<()> {
    let status = resp.status();
    if status.is_success() {
        return Ok(());
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        let retry_after = resp
            .headers()
            .get(RETRY_AFTER)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(Duration::from_secs);
        return Err(InstError::RateLimited {
            retry_after,
            url: url.to_owned(),
        });
    }
    Err(InstError::HttpStatus {
        status: status.as_u16(),
        url: url.to_owned(),
    })
}

fn map_reqwest_err(err: reqwest::Error, ip_version: IpVersion, base_url: &ServerUrl) -> InstError {
    if err.is_timeout() {
        InstError::Timeout(err.to_string())
    } else if ip_version == IpVersion::V6
        && err.is_connect()
        && has_network_unreachable(&err)
        && is_public_ipv6_candidate(base_url)
        && host_lacks_public_ipv6_with_ipv4()
    {
        InstError::NoIpv6Route
    } else {
        InstError::Http(err)
    }
}

fn has_network_unreachable(err: &reqwest::Error) -> bool {
    use std::error::Error;

    let mut current = err.source();
    while let Some(src) = current {
        if let Some(io_err) = src.downcast_ref::<std::io::Error>()
            && io_err.kind() == std::io::ErrorKind::NetworkUnreachable
        {
            return true;
        }
        current = src.source();
    }
    false
}

fn is_public_ipv6_candidate(base_url: &ServerUrl) -> bool {
    let origin = base_url.origin();
    let authority = origin
        .strip_prefix("https://")
        .or_else(|| origin.strip_prefix("http://"))
        .unwrap_or(origin);

    if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((ip_str, _)) = bracketed.split_once(']') else {
            return false;
        };
        if ip_str.contains('%') {
            return false;
        }
        let Ok(ip) = ip_str.parse::<Ipv6Addr>() else {
            return false;
        };
        return !(ip.is_loopback()
            || ip.is_unspecified()
            || ip.is_unicast_link_local()
            || ip.is_unique_local()
            || ip.is_multicast());
    }

    let host = authority.split_once(':').map_or(authority, |(h, _)| h);
    host.parse::<Ipv4Addr>().is_err() && !host.eq_ignore_ascii_case("localhost")
}

fn host_lacks_public_ipv6_with_ipv4() -> bool {
    // Non-sending UDP connect checks only the local OS routing table (no packets leave the host).
    let ipv6_unreachable = std::net::UdpSocket::bind((Ipv6Addr::UNSPECIFIED, 0))
        .and_then(|sock| sock.connect((Ipv6Addr::new(0x2000, 0, 0, 0, 0, 0, 0, 1), 80)))
        .is_err_and(|err| err.kind() == std::io::ErrorKind::NetworkUnreachable);
    if !ipv6_unreachable {
        return false;
    }
    std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))
        .and_then(|sock| sock.connect((Ipv4Addr::new(192, 0, 2, 1), 80)))
        .is_ok()
}

fn emit(tx: &Option<mpsc::Sender<ProgressEvent>>, event: ProgressEvent) {
    if let Some(tx) = tx {
        // Never block measurement tasks if a slow UI consumer falls behind.
        let _ = tx.try_send(event);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_ipv6_candidate_excludes_local_and_ipv4_literals() {
        assert!(is_public_ipv6_candidate(
            &ServerUrl::parse("https://speed.cloudflare.com").unwrap()
        ));
        assert!(is_public_ipv6_candidate(
            &ServerUrl::parse("https://[2606:4700:7::da]:443").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://[::1]:8080").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://[fdd3:a7eb:ccf7:1::1]:8080").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://[fe80::1]:8080").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://[fe80::1%25eno1]:8080").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://127.0.0.1:8080").unwrap()
        ));
        assert!(!is_public_ipv6_candidate(
            &ServerUrl::parse("http://localhost:8080").unwrap()
        ));
    }
}
