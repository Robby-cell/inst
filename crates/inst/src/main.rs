//! Unified CLI, interactive TUI, profile manager, and LAN/VPN server binary for `inst`.
//!
//! Mode selection:
//! - `--serve [ADDR]`: runs the built-in speed test server ([`inst_core::serve_listener`]).
//! - `--run` (`--no-tui`), `--json`, or non-TTY stdio: runs headless in plain CLI mode.
//! - Default on interactive terminals (or explicit `--tui`): launches the Ratatui dashboard.
//!
//! Option precedence: built-in defaults → default profile (or `--profile`) → explicit CLI flags.

mod tui;

use std::io::IsTerminal;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use clap::{Parser, ValueEnum};
use indicatif::{ProgressBar, ProgressStyle};
use inst_core::{
    AuthToken, InstError, IpVersion, LatencyStats, Phase, PingCount, Profile, ProfileStore,
    ProgressEvent, RateLimit, ServerConfig, ServerUrl, SpeedTestResult, StreamCount, TlsConfig,
    Unit, run, serve_listener,
};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliUnit {
    Mbps,
    Mbytes,
}

impl From<CliUnit> for Unit {
    fn from(value: CliUnit) -> Self {
        match value {
            CliUnit::Mbps => Unit::Mbps,
            CliUnit::Mbytes => Unit::MBytesPerSec,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "inst", version, about = "Internet & LAN speed test")]
struct Cli {
    /// Launch the interactive TUI dashboard (default on interactive terminals)
    #[arg(long, conflicts_with_all = ["run", "json", "serve"])]
    tui: bool,

    /// Run the speed test directly without launching the TUI
    #[arg(long, visible_alias = "no-tui", conflicts_with_all = ["tui", "serve"])]
    run: bool,

    /// Start a built-in LAN/VPN speed test server (default bind: 0.0.0.0:8080)
    #[arg(
        long,
        value_name = "ADDR",
        num_args = 0..=1,
        default_missing_value = "0.0.0.0:8080",
        conflicts_with_all = ["tui", "run", "json"]
    )]
    serve: Option<SocketAddr>,

    /// Server label advertised in --serve mode
    #[arg(long, default_value = "LAN")]
    label: String,

    /// PEM certificate chain for TLS 1.3 in --serve mode
    #[arg(long, value_name = "PATH", requires_all = ["serve", "tls_key"])]
    tls_cert: Option<PathBuf>,

    /// PEM private key for TLS 1.3 in --serve mode
    #[arg(long, value_name = "PATH", requires_all = ["serve", "tls_cert"])]
    tls_key: Option<PathBuf>,

    /// Bearer token for --serve or custom --url (also reads INST_AUTH_TOKEN for --serve / custom --url)
    #[arg(long, value_name = "TOKEN")]
    auth_token: Option<AuthToken>,

    /// Custom PEM CA or self-signed server cert to trust for HTTPS --url
    #[arg(long, value_name = "PATH")]
    ca_cert: Option<PathBuf>,

    /// Skip TLS certificate verification (insecure; LAN testing only)
    #[arg(long)]
    insecure: bool,

    /// Load a saved profile by name or standalone .json file path
    #[arg(
        short = 'p',
        long,
        value_name = "NAME_OR_PATH",
        conflicts_with = "no_profile"
    )]
    profile: Option<String>,

    /// Ignore any configured default profile for this run
    #[arg(long)]
    no_profile: bool,

    /// Save the effective options as a named profile or standalone .json file
    #[arg(long, value_name = "NAME_OR_PATH")]
    save_profile: Option<String>,

    /// Set the --save-profile or --profile target as the default in profiles.json
    #[arg(long)]
    set_default: bool,

    /// Clear the default profile in profiles.json
    #[arg(long)]
    clear_default: bool,

    /// List all saved profiles and the active default
    #[arg(long)]
    list_profiles: bool,

    /// Delete a saved named profile from profiles.json
    #[arg(long, value_name = "NAME")]
    delete_profile: Option<String>,

    /// Emit results as JSON to stdout (implies non-TUI mode)
    #[arg(long)]
    json: bool,

    /// Throughput display unit [default: mbps]
    #[arg(long, value_enum)]
    unit: Option<CliUnit>,

    /// Parallel HTTP streams per transfer phase (1-32) [default: 4]
    #[arg(short = 'n', long)]
    streams: Option<StreamCount>,

    /// Duration in seconds for each transfer phase [default: 8]
    #[arg(short = 'd', long)]
    duration: Option<u64>,

    /// Number of unloaded latency samples (1-100) [default: 10]
    #[arg(long)]
    pings: Option<PingCount>,

    /// Per-request timeout in seconds [default: 15]
    #[arg(short = 't', long)]
    timeout: Option<u64>,

    /// Skip the download test
    #[arg(long)]
    no_download: bool,

    /// Skip the upload test
    #[arg(long)]
    no_upload: bool,

    /// Skip loaded latency (bufferbloat) probes during download/upload
    #[arg(long)]
    no_loaded_latency: bool,

    /// Measure unloaded latency only
    #[arg(long)]
    ping_only: bool,

    /// Force IPv4
    #[arg(short = '4', long, conflicts_with = "ipv6")]
    ipv4: bool,

    /// Force IPv6
    #[arg(short = '6', long, conflicts_with = "ipv4")]
    ipv6: bool,

    /// Artificial bandwidth throttle for both download and upload (e.g. 50mbps, 10MB/s, 500kbps); works in client and --serve mode
    #[arg(long, value_name = "RATE")]
    limit: Option<RateLimit>,

    /// Artificial download bandwidth throttle (overrides --limit); works in client and --serve mode
    #[arg(long, value_name = "RATE")]
    download_limit: Option<RateLimit>,

    /// Artificial upload bandwidth throttle (overrides --limit); works in client and --serve mode
    #[arg(long, value_name = "RATE")]
    upload_limit: Option<RateLimit>,

    /// Override backend base URL (e.g. `http://192.168.1.10:8080`) [default: `https://speed.cloudflare.com`]
    #[arg(long)]
    url: Option<ServerUrl>,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = Cli::parse();

    if let Some(addr) = cli.serve {
        let token = match resolve_auth_token(cli.auth_token, true) {
            Ok(t) => t,
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        };
        let tls = match (&cli.tls_cert, &cli.tls_key) {
            (Some(cert), Some(key)) => {
                warn_if_key_world_accessible(key);
                match TlsConfig::from_pem_files(cert, key) {
                    Ok(cfg) => Some(cfg),
                    Err(err) => {
                        eprintln!("error: failed to load TLS files: {err}");
                        return ExitCode::from(1);
                    }
                }
            }
            _ => None,
        };
        let dl_limit = cli.download_limit.or(cli.limit);
        let ul_limit = cli.upload_limit.or(cli.limit);
        return run_server(addr, cli.label, token, tls, dl_limit, ul_limit).await;
    }

    let store = ProfileStore::open_default().ok();

    if cli.list_profiles {
        return handle_list_profiles(store.as_ref());
    }
    if let Some(ref name) = cli.delete_profile {
        return handle_delete_profile(store.as_ref(), name);
    }
    if cli.clear_default {
        return handle_clear_default(store.as_ref());
    }

    // 1. Load base profile: explicit --profile > default profile > built-in defaults.
    let (mut profile, mut active_profile) = if let Some(ref target) = cli.profile {
        let loaded = match store {
            Some(ref store) => store.load(target),
            None => Profile::load_file(target),
        };
        match loaded {
            Ok(p) => (p, Some(target.clone())),
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        }
    } else if !cli.no_profile
        && let Some(ref store) = store
    {
        match store.load_default() {
            Ok(Some((name, p))) => (p, Some(name)),
            Ok(None) => (Profile::default(), None),
            Err(err) => {
                eprintln!("error: failed to load default profile: {err}");
                return ExitCode::from(1);
            }
        }
    } else {
        (Profile::default(), None)
    };

    // 2. Apply explicit CLI overrides on top of the loaded profile.
    apply_cli_overrides(&mut profile, &cli);

    // 3. Handle --save-profile and/or --set-default.
    let mut managed_action = false;
    if let Some(ref target) = cli.save_profile {
        let Some(ref store) = store else {
            eprintln!("error: could not determine config directory for profiles");
            return ExitCode::from(1);
        };
        match store.save(target, &profile) {
            Ok(path) => {
                println!("Saved profile '{target}' -> {}", path.display());
                active_profile = Some(target.clone());
                managed_action = true;
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        }
    }

    if cli.set_default {
        let Some(ref store) = store else {
            eprintln!("error: could not determine config directory for profiles");
            return ExitCode::from(1);
        };
        let Some(target) = cli.save_profile.as_deref().or(cli.profile.as_deref()) else {
            eprintln!(
                "error: --set-default requires --save-profile <TARGET> or --profile <TARGET>"
            );
            return ExitCode::from(1);
        };
        match store.set_default(target) {
            Ok(def) => {
                println!("Default profile set to '{def}'");
                managed_action = true;
            }
            Err(err) => {
                eprintln!("error: {err}");
                return ExitCode::from(1);
            }
        }
    }

    // If the user only invoked profile management flags without requesting a run/TUI, exit cleanly.
    if managed_action && !cli.run && !cli.tui && !cli.json {
        return ExitCode::SUCCESS;
    }

    let custom_url = !profile.base_url.is_default_cloudflare();
    let auth_token = match resolve_auth_token(cli.auth_token, custom_url) {
        Ok(t) => t,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };
    if auth_token.is_some()
        && profile.base_url.is_http()
        && !profile.base_url.is_loopback()
        && !cli.json
    {
        eprintln!("warning: sending --auth-token over unencrypted HTTP");
    }

    let config = match profile.to_config(auth_token) {
        Ok(cfg) => cfg,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };
    let unit = profile.unit;

    let use_tui = if cli.tui {
        true
    } else if cli.run || cli.json {
        false
    } else {
        std::io::stdout().is_terminal() && std::io::stdin().is_terminal()
    };

    if use_tui {
        return match tui::run_tui(config, unit, profile.ca_cert_path, active_profile, store).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                eprintln!("error: TUI failed: {err}");
                ExitCode::from(1)
            }
        };
    }

    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_cancel.cancel();
        }
    });

    let (progress_tx, ui_task) = if cli.json {
        (None, None)
    } else {
        let (tx, rx) = mpsc::channel(128);
        let handle = tokio::spawn(render_progress(rx, unit));
        (Some(tx), Some(handle))
    };

    let outcome = run(&config, progress_tx, cancel).await;

    if let Some(handle) = ui_task {
        let _ = handle.await;
    }

    match outcome {
        Ok(result) => {
            if cli.json {
                match serde_json::to_string_pretty(&result) {
                    Ok(json) => println!("{json}"),
                    Err(err) => {
                        eprintln!("error: failed to serialize result: {err}");
                        return ExitCode::from(1);
                    }
                }
            } else {
                print_summary(&result, unit, active_profile.as_deref());
            }
            ExitCode::SUCCESS
        }
        Err(InstError::Cancelled) => {
            if !cli.json {
                eprintln!("Cancelled.");
            }
            ExitCode::from(130)
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn apply_cli_overrides(profile: &mut Profile, cli: &Cli) {
    if let Some(ref url) = cli.url {
        profile.base_url = url.clone();
    }
    if let Some(streams) = cli.streams {
        profile.streams = streams;
    }
    if let Some(duration) = cli.duration {
        profile.duration_secs = duration;
    }
    if let Some(pings) = cli.pings {
        profile.ping_samples = pings;
    }
    if let Some(timeout) = cli.timeout {
        profile.timeout_secs = timeout;
    }
    if let Some(unit) = cli.unit {
        profile.unit = unit.into();
    }
    if cli.ping_only {
        profile.run_download = false;
        profile.run_upload = false;
    }
    if cli.no_download {
        profile.run_download = false;
    }
    if cli.no_upload {
        profile.run_upload = false;
    }
    if cli.no_loaded_latency {
        profile.measure_loaded_latency = false;
    }
    if cli.ipv4 {
        profile.ip_version = IpVersion::V4;
    } else if cli.ipv6 {
        profile.ip_version = IpVersion::V6;
    }
    if let Some(ref ca) = cli.ca_cert {
        profile.ca_cert_path = Some(ca.clone());
    }
    if cli.insecure {
        profile.insecure = true;
    }
    if let Some(lim) = cli.limit {
        profile.download_limit_bps = Some(lim);
        profile.upload_limit_bps = Some(lim);
    }
    if let Some(lim) = cli.download_limit {
        profile.download_limit_bps = Some(lim);
    }
    if let Some(lim) = cli.upload_limit {
        profile.upload_limit_bps = Some(lim);
    }
}

fn handle_list_profiles(store: Option<&ProfileStore>) -> ExitCode {
    let Some(store) = store else {
        eprintln!("error: could not determine config directory for profiles");
        return ExitCode::from(1);
    };
    let index = match store.load_index() {
        Ok(i) => i,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };
    let entries = match store.list() {
        Ok(e) => e,
        Err(err) => {
            eprintln!("error: {err}");
            return ExitCode::from(1);
        }
    };

    println!("Config dir: {}", store.config_dir().display());
    if entries.is_empty() {
        println!("No named profiles saved.");
    } else {
        for entry in &entries {
            let marker = if entry.is_default { "*" } else { " " };
            println!("{marker} {:<20} {}", entry.name, entry.path.display());
        }
    }
    if let Some(ref def) = index.default
        && !entries.iter().any(|e| e.is_default)
    {
        println!("* (default path)       {def}");
    }
    ExitCode::SUCCESS
}

fn handle_delete_profile(store: Option<&ProfileStore>, name: &str) -> ExitCode {
    let Some(store) = store else {
        eprintln!("error: could not determine config directory for profiles");
        return ExitCode::from(1);
    };
    match store.delete(name) {
        Ok(()) => {
            println!("Deleted profile '{name}'");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

fn handle_clear_default(store: Option<&ProfileStore>) -> ExitCode {
    let Some(store) = store else {
        eprintln!("error: could not determine config directory for profiles");
        return ExitCode::from(1);
    };
    match store.clear_default() {
        Ok(()) => {
            println!("Cleared default profile");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: {err}");
            ExitCode::from(1)
        }
    }
}

#[cfg(unix)]
fn warn_if_key_world_accessible(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mode = meta.permissions().mode();
        if mode & 0o007 != 0 {
            eprintln!(
                "warning: TLS private key {} is world-accessible (mode {:04o}); consider `chmod 600`",
                path.display(),
                mode & 0o7777
            );
        }
    }
}

#[cfg(not(unix))]
fn warn_if_key_world_accessible(_path: &std::path::Path) {}

fn resolve_auth_token(
    flag: Option<AuthToken>,
    allow_env: bool,
) -> inst_core::Result<Option<AuthToken>> {
    if flag.is_some() {
        return Ok(flag);
    }
    if allow_env
        && let Ok(val) = std::env::var("INST_AUTH_TOKEN")
        && !val.is_empty()
    {
        return AuthToken::new(val).map(Some);
    }
    Ok(None)
}

async fn run_server(
    addr: SocketAddr,
    label: String,
    auth_token: Option<AuthToken>,
    tls: Option<TlsConfig>,
    download_limit: Option<RateLimit>,
    upload_limit: Option<RateLimit>,
) -> ExitCode {
    let has_tls = tls.is_some();
    let has_auth = auth_token.is_some();

    let cfg = ServerConfig {
        label: label.clone(),
        auth_token,
        tls,
        download_limit,
        upload_limit,
        ..ServerConfig::default()
    };
    if let Err(err) = cfg.validate() {
        eprintln!("error: {err}");
        return ExitCode::from(1);
    }

    if has_auth && !has_tls && !addr.ip().is_loopback() {
        eprintln!(
            "warning: --auth-token is active without --tls-cert/--tls-key; tokens will be sent in plaintext"
        );
    }

    let listener = match TcpListener::bind(addr).await {
        Ok(l) => l,
        Err(err) => {
            eprintln!("error: failed to bind {addr}: {err}");
            return ExitCode::from(1);
        }
    };
    let bound = listener.local_addr().unwrap_or(addr);
    let scheme = if has_tls { "https" } else { "http" };
    let tls_status = if has_tls { "TLS 1.3" } else { "off" };
    let auth_status = if has_auth { "bearer" } else { "off" };
    let limit_status = match (download_limit, upload_limit) {
        (None, None) => "off".to_owned(),
        (Some(d), Some(u)) if d == u => d.to_string(),
        (d, u) => format!(
            "DL {} / UL {}",
            d.map_or_else(|| "∞".into(), |v| v.to_string()),
            u.map_or_else(|| "∞".into(), |v| v.to_string())
        ),
    };
    let hint_host = if bound.ip().is_unspecified() {
        "<host>".to_owned()
    } else if bound.is_ipv6() {
        format!("[{}]", bound.ip())
    } else {
        bound.ip().to_string()
    };
    let mut hint = format!("inst --url {scheme}://{hint_host}:{}", bound.port());
    if has_tls {
        hint.push_str(" --ca-cert <cert.pem>");
    }
    if has_auth {
        hint.push_str(" --auth-token <token>");
    }
    println!(
        "inst server listening on {scheme}://{bound} (label: {label}, tls: {tls_status}, auth: {auth_status}, limit: {limit_status})\n\
         Test from another machine with: {hint}\n\
         Press Ctrl-C to stop."
    );

    let cancel = CancellationToken::new();
    let signal_cancel = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            signal_cancel.cancel();
        }
    });

    match serve_listener(listener, cfg, cancel).await {
        Ok(()) => {
            println!("Server stopped.");
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("error: server failed: {err}");
            ExitCode::from(1)
        }
    }
}

async fn render_progress(mut rx: mpsc::Receiver<ProgressEvent>, unit: Unit) {
    let pb = ProgressBar::new_spinner();
    pb.set_style(
        ProgressStyle::with_template("{spinner:.cyan} {msg}")
            .unwrap()
            .tick_chars("⠋⠙⠹⠸⠼⠴⠦⠧⠇⠏ "),
    );
    pb.enable_steady_tick(Duration::from_millis(80));

    while let Some(event) = rx.recv().await {
        match event {
            ProgressEvent::PhaseStarted(Phase::Warmup) => {
                pb.set_message("Connecting...");
            }
            ProgressEvent::ServerDetected(info) => {
                pb.set_message(format!("Connected ({})", info.display_name()));
            }
            ProgressEvent::PhaseStarted(Phase::Latency) => {
                pb.set_message("Measuring unloaded latency...");
            }
            ProgressEvent::PingSample {
                phase: Phase::Latency,
                index,
                total,
                rtt_ms,
            } => {
                let of = total.map_or(String::new(), |t| format!("/{t}"));
                pb.set_message(format!("Ping {index}{of}: {rtt_ms:.1} ms"));
            }
            ProgressEvent::PingLost {
                phase: Phase::Latency,
                index,
                total,
            } => {
                let of = total.map_or(String::new(), |t| format!("/{t}"));
                pb.set_message(format!("Ping {index}{of}: lost"));
            }
            ProgressEvent::PhaseStarted(Phase::Download) => {
                pb.set_message("Measuring download...");
            }
            ProgressEvent::PhaseStarted(Phase::Upload) => {
                pb.set_message("Measuring upload...");
            }
            ProgressEvent::ThroughputTick {
                phase,
                elapsed_secs,
                duration_secs,
                instant_rate,
                latest_rtt_ms,
                ..
            } => {
                let label = match phase {
                    Phase::Download => "Download",
                    Phase::Upload => "Upload  ",
                    _ => continue,
                };
                let speed = instant_rate.format(unit);
                let rtt = latest_rtt_ms
                    .map(|ms| format!(" | loaded ping {ms:.1} ms"))
                    .unwrap_or_default();
                pb.set_message(format!(
                    "{label}: {speed:>12}{rtt} ({elapsed_secs:.1}/{duration_secs:.0}s)"
                ));
            }
            ProgressEvent::PingSample { .. }
            | ProgressEvent::PingLost { .. }
            | ProgressEvent::PhaseCompleted(_) => {}
        }
    }

    pb.finish_and_clear();
}

fn print_summary(result: &SpeedTestResult, unit: Unit, active_profile: Option<&str>) {
    if let Some(name) = active_profile {
        println!("Profile     : {name}");
    }

    if let Some(ref server) = result.server {
        println!("Server      : {}", server.display_name());
    }

    if let Some(ref latency) = result.latency {
        println!("Latency     : {}", format_latency(latency));
    }

    if let Some(ref dl) = result.download {
        println!("Download    : {:>12} ({})", dl.rate.format(unit), dl.bytes);
        if let Some(ref loaded) = dl.loaded_latency {
            println!("  Loaded    : {}", format_latency(loaded));
        }
    }

    if let Some(ref ul) = result.upload {
        println!("Upload      : {:>12} ({})", ul.rate.format(unit), ul.bytes);
        if let Some(ref loaded) = ul.loaded_latency {
            println!("  Loaded    : {}", format_latency(loaded));
        }
    }

    if let Some(ref bloat) = result.bufferbloat {
        let mut deltas = Vec::new();
        if let Some(d) = bloat.download_delta_ms {
            deltas.push(format!("DL +{d:.0} ms"));
        }
        if let Some(u) = bloat.upload_delta_ms {
            deltas.push(format!("UL +{u:.0} ms"));
        }
        println!(
            "Bufferbloat : {} — {} ({})",
            bloat.grade,
            bloat.grade.summary(),
            deltas.join(", ")
        );
    }
}

fn format_latency(l: &LatencyStats) -> String {
    let loss = if l.lost > 0 {
        format!(", loss {:.1}% ({}/{})", l.loss_pct, l.lost, l.sent)
    } else {
        ", loss 0.0%".to_owned()
    };
    format!(
        "{:.1} ms median (min {:.1}, p95 {:.1}, jitter {:.1} ms{loss})",
        l.median_ms, l.min_ms, l.p95_ms, l.jitter_ms
    )
}
