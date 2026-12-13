use std::path::PathBuf;
use std::time::Duration;

use inst_core::{
    BitRate, BufferbloatGrade, BufferbloatSummary, ByteSize, Config, InstError, IpVersion,
    LatencyStats, Phase, Profile, ProfileStore, ProgressEvent, RateLimit, ServerInfo, ServerUrl,
    SpeedTestResult, TransferStats, Unit,
};

const MAX_HISTORY: usize = 120;
const LIMIT_PRESETS: &[Option<RateLimit>] = &[
    None,
    Some(RateLimit::const_mbps(1)),
    Some(RateLimit::const_mbps(5)),
    Some(RateLimit::const_mbps(10)),
    Some(RateLimit::const_mbps(25)),
    Some(RateLimit::const_mbps(50)),
    Some(RateLimit::const_mbps(100)),
    Some(RateLimit::const_mbps(250)),
    Some(RateLimit::const_mbps(500)),
    Some(RateLimit::const_mbps(1000)),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OptionField {
    Streams,
    DurationSecs,
    Pings,
    Download,
    Upload,
    LoadedLatency,
    IpVersion,
    Unit,
    DownloadLimit,
    UploadLimit,
    ServerUrl,
}

impl OptionField {
    pub const ALL: &'static [Self] = &[
        Self::Streams,
        Self::DurationSecs,
        Self::Pings,
        Self::Download,
        Self::Upload,
        Self::LoadedLatency,
        Self::IpVersion,
        Self::Unit,
        Self::DownloadLimit,
        Self::UploadLimit,
        Self::ServerUrl,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Streams => "Streams",
            Self::DurationSecs => "Duration",
            Self::Pings => "Ping samples",
            Self::Download => "Download test",
            Self::Upload => "Upload test",
            Self::LoadedLatency => "Loaded latency",
            Self::IpVersion => "IP version",
            Self::Unit => "Display unit",
            Self::DownloadLimit => "Download limit",
            Self::UploadLimit => "Upload limit",
            Self::ServerUrl => "Server URL",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RunStatus {
    Running(Phase),
    Done,
    Cancelled,
    Error(String),
}

#[derive(Debug)]
pub(crate) struct AppState {
    pub config: Config,
    pub unit: Unit,
    pub ca_cert_path: Option<PathBuf>,
    pub store: Option<ProfileStore>,
    pub active_profile: Option<String>,
    pub profile_dirty: bool,
    pub default_profile: Option<String>,
    pub saved_profiles: Vec<String>,
    pub status: RunStatus,
    pub server: Option<ServerInfo>,
    pub phase_progress: f64,
    pub phase_detail: String,
    pub unloaded_samples: Vec<f64>,
    pub unloaded_lost: usize,
    pub live_unloaded_latency: Option<LatencyStats>,
    pub live_dl_rate: Option<BitRate>,
    pub live_dl_bytes: ByteSize,
    pub live_dl_rtt: Option<f64>,
    pub live_dl_lost: usize,
    pub dl_history: Vec<u64>,
    pub live_ul_rate: Option<BitRate>,
    pub live_ul_bytes: ByteSize,
    pub live_ul_rtt: Option<f64>,
    pub live_ul_lost: usize,
    pub ul_history: Vec<u64>,
    pub result: Option<SpeedTestResult>,
    pub options_open: bool,
    pub options_cursor: usize,
    pub editing_url: bool,
    pub url_draft: String,
    pub saving_profile: bool,
    pub set_default_after_save: bool,
    pub profile_name_draft: String,
    pub options_error: Option<String>,
    pub options_notice: Option<String>,
}

impl AppState {
    pub fn new(
        config: Config,
        unit: Unit,
        ca_cert_path: Option<PathBuf>,
        active_profile: Option<String>,
        store: Option<ProfileStore>,
    ) -> Self {
        let mut state = Self {
            config,
            unit,
            ca_cert_path,
            store,
            active_profile,
            profile_dirty: false,
            default_profile: None,
            saved_profiles: Vec::new(),
            status: RunStatus::Running(Phase::Warmup),
            server: None,
            phase_progress: 0.0,
            phase_detail: "Connecting...".into(),
            unloaded_samples: Vec::new(),
            unloaded_lost: 0,
            live_unloaded_latency: None,
            live_dl_rate: None,
            live_dl_bytes: ByteSize::ZERO,
            live_dl_rtt: None,
            live_dl_lost: 0,
            dl_history: Vec::new(),
            live_ul_rate: None,
            live_ul_bytes: ByteSize::ZERO,
            live_ul_rtt: None,
            live_ul_lost: 0,
            ul_history: Vec::new(),
            result: None,
            options_open: false,
            options_cursor: 0,
            editing_url: false,
            url_draft: String::new(),
            saving_profile: false,
            set_default_after_save: false,
            profile_name_draft: String::new(),
            options_error: None,
            options_notice: None,
        };
        state.refresh_profiles();
        state
    }

    pub fn refresh_profiles(&mut self) {
        let Some(ref store) = self.store else {
            return;
        };
        if let Ok(index) = store.load_index() {
            self.default_profile = index.default;
        }
        if let Ok(entries) = store.list() {
            self.saved_profiles = entries.into_iter().map(|e| e.name).collect();
        }
    }

    pub fn reset_for_run(&mut self) {
        self.status = RunStatus::Running(Phase::Warmup);
        self.server = None;
        self.phase_progress = 0.0;
        self.phase_detail = "Connecting...".into();
        self.unloaded_samples.clear();
        self.unloaded_lost = 0;
        self.live_unloaded_latency = None;
        self.live_dl_rate = None;
        self.live_dl_bytes = ByteSize::ZERO;
        self.live_dl_rtt = None;
        self.live_dl_lost = 0;
        self.dl_history.clear();
        self.live_ul_rate = None;
        self.live_ul_bytes = ByteSize::ZERO;
        self.live_ul_rtt = None;
        self.live_ul_lost = 0;
        self.ul_history.clear();
        self.result = None;
    }

    pub fn is_running(&self) -> bool {
        matches!(self.status, RunStatus::Running(_))
    }

    pub fn toggle_unit(&mut self) {
        self.unit = match self.unit {
            Unit::Mbps => Unit::MBytesPerSec,
            Unit::MBytesPerSec => Unit::Mbps,
        };
        self.profile_dirty = true;
    }

    pub fn open_options(&mut self) {
        self.refresh_profiles();
        self.options_open = true;
        self.editing_url = false;
        self.saving_profile = false;
        self.set_default_after_save = false;
        self.options_error = None;
        self.options_notice = None;
    }

    pub fn close_options(&mut self) {
        self.options_open = false;
        self.editing_url = false;
        self.saving_profile = false;
        self.set_default_after_save = false;
        self.options_error = None;
        self.options_notice = None;
    }

    pub fn selected_option(&self) -> OptionField {
        OptionField::ALL[self.options_cursor.min(OptionField::ALL.len() - 1)]
    }

    pub fn move_option(&mut self, delta: isize) {
        let len = OptionField::ALL.len() as isize;
        let next = (self.options_cursor as isize + delta).rem_euclid(len);
        self.options_cursor = next as usize;
        self.options_error = None;
    }

    pub fn adjust_option(&mut self, delta: isize) {
        self.options_error = None;
        self.options_notice = None;
        match self.selected_option() {
            OptionField::Streams => {
                self.config.streams = self.config.streams.saturating_step(delta);
                self.profile_dirty = true;
            }
            OptionField::DurationSecs => {
                let cur = self.config.duration.as_secs().max(1) as isize;
                let next = (cur + delta).clamp(1, 60) as u64;
                self.config.duration = Duration::from_secs(next);
                self.profile_dirty = true;
            }
            OptionField::Pings => {
                self.config.ping_samples = self.config.ping_samples.saturating_step(delta, 50);
                self.profile_dirty = true;
            }
            OptionField::Download => {
                self.config.run_download = !self.config.run_download;
                self.profile_dirty = true;
            }
            OptionField::Upload => {
                self.config.run_upload = !self.config.run_upload;
                self.profile_dirty = true;
            }
            OptionField::LoadedLatency => {
                self.config.measure_loaded_latency = !self.config.measure_loaded_latency;
                self.profile_dirty = true;
            }
            OptionField::IpVersion => {
                self.config.ip_version = match (self.config.ip_version, delta >= 0) {
                    (IpVersion::Auto, true) | (IpVersion::V6, false) => IpVersion::V4,
                    (IpVersion::V4, true) | (IpVersion::Auto, false) => IpVersion::V6,
                    (IpVersion::V6, true) | (IpVersion::V4, false) => IpVersion::Auto,
                };
                self.profile_dirty = true;
            }
            OptionField::Unit => self.toggle_unit(),
            OptionField::DownloadLimit => {
                self.config.download_limit = step_limit_preset(self.config.download_limit, delta);
                self.profile_dirty = true;
            }
            OptionField::UploadLimit => {
                self.config.upload_limit = step_limit_preset(self.config.upload_limit, delta);
                self.profile_dirty = true;
            }
            OptionField::ServerUrl => self.start_url_edit(),
        }
    }

    pub fn start_url_edit(&mut self) {
        self.editing_url = true;
        self.url_draft = self.config.base_url.to_string();
        self.options_error = None;
        self.options_notice = None;
    }

    pub fn push_url_char(&mut self, c: char) {
        if !c.is_control() {
            self.url_draft.push(c);
            self.options_error = None;
        }
    }

    pub fn pop_url_char(&mut self) {
        self.url_draft.pop();
        self.options_error = None;
    }

    pub fn commit_url_edit(&mut self) -> bool {
        match ServerUrl::parse(&self.url_draft) {
            Ok(url) => {
                let origin_changed = !url
                    .origin()
                    .eq_ignore_ascii_case(self.config.base_url.origin());
                let cleared_token = if origin_changed && self.config.auth_token.is_some() {
                    self.config.auth_token = None;
                    true
                } else {
                    false
                };
                self.config.base_url = url;
                self.editing_url = false;
                self.profile_dirty = true;
                self.options_error = None;
                if cleared_token {
                    self.options_notice =
                        Some("Cleared auth token after changing server origin".into());
                }
                true
            }
            Err(err) => {
                self.options_error = Some(err.to_string());
                false
            }
        }
    }

    pub fn cancel_url_edit(&mut self) {
        self.editing_url = false;
        self.url_draft.clear();
        self.options_error = None;
    }

    pub fn start_profile_save(&mut self, set_default: bool) {
        if self.store.is_none() {
            self.options_error = Some("Profile storage unavailable".into());
            return;
        }
        self.saving_profile = true;
        self.set_default_after_save = set_default;
        self.profile_name_draft = self.active_profile.clone().unwrap_or_default();
        self.options_error = None;
        self.options_notice = None;
    }

    pub fn push_profile_char(&mut self, c: char) {
        if !c.is_control() {
            self.profile_name_draft.push(c);
            self.options_error = None;
        }
    }

    pub fn pop_profile_char(&mut self) {
        self.profile_name_draft.pop();
        self.options_error = None;
    }

    pub fn cancel_profile_save(&mut self) {
        self.saving_profile = false;
        self.set_default_after_save = false;
        self.profile_name_draft.clear();
        self.options_error = None;
    }

    pub fn commit_profile_save(&mut self) -> bool {
        let Some(ref store) = self.store else {
            self.options_error = Some("Profile storage unavailable".into());
            return false;
        };
        let target = self.profile_name_draft.trim().to_owned();
        let profile = Profile::from_config(&self.config, self.unit, self.ca_cert_path.clone());
        match store.save(&target, &profile) {
            Ok(saved_path) => {
                let mut notice = format!("Saved profile '{target}' ({})", saved_path.display());
                if self.set_default_after_save {
                    match store.set_default(&target) {
                        Ok(def) => {
                            notice = format!("Saved '{target}' and set as default ({def})");
                        }
                        Err(err) => {
                            self.options_error = Some(err.to_string());
                            return false;
                        }
                    }
                }
                self.active_profile = Some(target);
                self.profile_dirty = false;
                self.saving_profile = false;
                self.set_default_after_save = false;
                self.profile_name_draft.clear();
                self.options_error = None;
                self.options_notice = Some(notice);
                self.refresh_profiles();
                true
            }
            Err(err) => {
                self.options_error = Some(err.to_string());
                false
            }
        }
    }

    pub fn set_active_as_default(&mut self) {
        self.options_error = None;
        self.options_notice = None;
        if self.store.is_none() {
            self.options_error = Some("Profile storage unavailable".into());
            return;
        }
        let Some(target) = self.active_profile.clone() else {
            // No saved profile active yet: prompt for a name and mark it default on save.
            self.start_profile_save(true);
            return;
        };
        if self.profile_dirty {
            // Save updated options before marking default so default reflects what's on screen.
            self.start_profile_save(true);
            return;
        }
        if let Some(ref store) = self.store {
            match store.set_default(&target) {
                Ok(def) => {
                    self.default_profile = Some(def.clone());
                    self.options_notice = Some(format!("Default profile set to '{def}'"));
                    self.refresh_profiles();
                }
                Err(err) => {
                    self.options_error = Some(err.to_string());
                }
            }
        }
    }

    pub fn cycle_saved_profile(&mut self) {
        self.options_error = None;
        self.options_notice = None;
        self.refresh_profiles();
        if self.saved_profiles.is_empty() {
            self.options_notice = Some("No saved profiles yet — press [s] to save one".into());
            return;
        }
        let next_idx = match self
            .active_profile
            .as_deref()
            .and_then(|cur| self.saved_profiles.iter().position(|n| n == cur))
        {
            Some(idx) => (idx + 1) % self.saved_profiles.len(),
            None => 0,
        };
        let next_name = self.saved_profiles[next_idx].clone();
        let Some(ref store) = self.store else {
            return;
        };
        match store.load(&next_name) {
            Ok(profile) => {
                let same_origin = profile
                    .base_url
                    .origin()
                    .eq_ignore_ascii_case(self.config.base_url.origin())
                    && !profile.base_url.is_default_cloudflare();
                let cleared_token = !same_origin && self.config.auth_token.is_some();
                let auth_token = if same_origin {
                    self.config.auth_token.clone()
                } else {
                    None
                };
                match profile.to_config(auth_token) {
                    Ok(cfg) => {
                        self.config = cfg;
                        self.unit = profile.unit;
                        self.ca_cert_path = profile.ca_cert_path;
                        self.active_profile = Some(next_name.clone());
                        self.profile_dirty = false;
                        self.options_notice = Some(if cleared_token {
                            format!(
                                "Loaded profile '{next_name}' (cleared auth token for new origin)"
                            )
                        } else {
                            format!("Loaded profile '{next_name}'")
                        });
                    }
                    Err(err) => {
                        self.options_error = Some(err.to_string());
                    }
                }
            }
            Err(err) => {
                self.options_error = Some(err.to_string());
            }
        }
    }

    pub fn delete_active_profile(&mut self) {
        self.options_error = None;
        self.options_notice = None;
        let Some(target) = self.active_profile.clone() else {
            self.options_error = Some("No active named profile to delete".into());
            return;
        };
        let Some(ref store) = self.store else {
            return;
        };
        match store.delete(&target) {
            Ok(()) => {
                self.active_profile = None;
                self.profile_dirty = false;
                self.options_notice = Some(format!("Deleted profile '{target}'"));
                self.refresh_profiles();
            }
            Err(err) => {
                self.options_error = Some(err.to_string());
            }
        }
    }

    pub fn profile_badge(&self) -> String {
        match &self.active_profile {
            Some(name) => {
                let is_def = self.default_profile.as_deref() == Some(name.as_str());
                let mut tag = name.clone();
                if is_def {
                    tag.push_str(" (default)");
                }
                if self.profile_dirty {
                    tag.push('*');
                }
                tag
            }
            None => "Custom".into(),
        }
    }

    pub fn option_value_display(&self, field: OptionField) -> String {
        match field {
            OptionField::Streams => format!("{}", self.config.streams),
            OptionField::DurationSecs => format!("{}s", self.config.duration.as_secs()),
            OptionField::Pings => format!("{}", self.config.ping_samples),
            OptionField::Download => on_off(self.config.run_download).into(),
            OptionField::Upload => on_off(self.config.run_upload).into(),
            OptionField::LoadedLatency => on_off(self.config.measure_loaded_latency).into(),
            OptionField::IpVersion => match self.config.ip_version {
                IpVersion::Auto => "Auto".into(),
                IpVersion::V4 => "IPv4".into(),
                IpVersion::V6 => "IPv6".into(),
            },
            OptionField::Unit => self.unit.label().into(),
            OptionField::DownloadLimit => format_limit(self.config.download_limit, self.unit),
            OptionField::UploadLimit => format_limit(self.config.upload_limit, self.unit),
            OptionField::ServerUrl => {
                if self.editing_url {
                    format!("{}_", self.url_draft)
                } else {
                    self.config.base_url.to_string()
                }
            }
        }
    }

    pub fn config_summary(&self) -> String {
        let ip = match self.config.ip_version {
            IpVersion::Auto => "Auto",
            IpVersion::V4 => "IPv4",
            IpVersion::V6 => "IPv6",
        };
        let phases = match (self.config.run_download, self.config.run_upload) {
            (true, true) => "DL+UL",
            (true, false) => "DL only",
            (false, true) => "UL only",
            (false, false) => "Ping only",
        };
        let profile_prefix = self
            .active_profile
            .as_deref()
            .map(|p| format!("[{p}] "))
            .unwrap_or_default();
        let limit_suffix = match (self.config.download_limit, self.config.upload_limit) {
            (None, None) => String::new(),
            (Some(d), Some(u)) if d == u => format!(" · cap {}", d.format(self.unit)),
            (d, u) => format!(
                " · cap DL {}/UL {}",
                d.map_or_else(|| "∞".into(), |v| v.format(self.unit)),
                u.map_or_else(|| "∞".into(), |v| v.format(self.unit))
            ),
        };
        format!(
            "{profile_prefix}{} streams · {}s · {} pings · {} · {}{limit_suffix}",
            self.config.streams,
            self.config.duration.as_secs(),
            self.config.ping_samples,
            phases,
            ip
        )
    }

    pub fn apply_event(&mut self, event: ProgressEvent) {
        match event {
            ProgressEvent::ServerDetected(info) => {
                self.server = Some(info);
            }
            ProgressEvent::PhaseStarted(phase) => {
                self.status = RunStatus::Running(phase);
                self.phase_progress = 0.0;
                self.phase_detail = match phase {
                    Phase::Warmup => "Connecting...".into(),
                    Phase::Latency => "Measuring unloaded latency...".into(),
                    Phase::Download => "Measuring download...".into(),
                    Phase::Upload => "Measuring upload...".into(),
                };
            }
            ProgressEvent::PingSample {
                phase,
                index,
                total,
                rtt_ms,
            } => match phase {
                Phase::Latency => {
                    self.unloaded_samples.push(rtt_ms);
                    self.recompute_live_unloaded();
                    if let Some(t) = total
                        && t > 0
                    {
                        self.phase_progress = (index as f64 / t as f64).clamp(0.0, 1.0);
                        self.phase_detail = format!("Unloaded ping {index}/{t}: {rtt_ms:.1} ms");
                    }
                }
                Phase::Download => {
                    self.live_dl_rtt = Some(rtt_ms);
                }
                Phase::Upload => {
                    self.live_ul_rtt = Some(rtt_ms);
                }
                Phase::Warmup => {}
            },
            ProgressEvent::PingLost {
                phase,
                index,
                total,
            } => match phase {
                Phase::Latency => {
                    self.unloaded_lost += 1;
                    self.recompute_live_unloaded();
                    if let Some(t) = total
                        && t > 0
                    {
                        self.phase_progress = (index as f64 / t as f64).clamp(0.0, 1.0);
                        self.phase_detail = format!("Unloaded ping {index}/{t}: lost");
                    }
                }
                Phase::Download => {
                    self.live_dl_lost += 1;
                }
                Phase::Upload => {
                    self.live_ul_lost += 1;
                }
                Phase::Warmup => {}
            },
            ProgressEvent::ThroughputTick {
                phase,
                elapsed_secs,
                duration_secs,
                instant_rate,
                total_bytes,
                latest_rtt_ms,
            } => {
                if duration_secs > 0.0 {
                    self.phase_progress = (elapsed_secs / duration_secs).clamp(0.0, 1.0);
                }
                let scaled = instant_rate.as_bps() / 10_000; // 0.01 Mbps units
                match phase {
                    Phase::Download => {
                        self.live_dl_rate = Some(instant_rate);
                        self.live_dl_bytes = total_bytes;
                        if latest_rtt_ms.is_some() {
                            self.live_dl_rtt = latest_rtt_ms;
                        }
                        push_capped(&mut self.dl_history, scaled);
                        self.phase_detail =
                            format!("Download ({elapsed_secs:.1}/{duration_secs:.0}s)");
                    }
                    Phase::Upload => {
                        self.live_ul_rate = Some(instant_rate);
                        self.live_ul_bytes = total_bytes;
                        if latest_rtt_ms.is_some() {
                            self.live_ul_rtt = latest_rtt_ms;
                        }
                        push_capped(&mut self.ul_history, scaled);
                        self.phase_detail =
                            format!("Upload ({elapsed_secs:.1}/{duration_secs:.0}s)");
                    }
                    _ => {}
                }
            }
            ProgressEvent::PhaseCompleted(_) => {
                self.phase_progress = 1.0;
            }
        }
    }

    pub fn apply_outcome(&mut self, outcome: inst_core::Result<SpeedTestResult>) {
        match outcome {
            Ok(result) => {
                if result.server.is_some() {
                    self.server = result.server.clone();
                }
                self.result = Some(result);
                self.status = RunStatus::Done;
                self.phase_progress = 1.0;
                self.phase_detail = "Complete — press [r] to run again or [o] for options".into();
            }
            Err(InstError::Cancelled) => {
                self.status = RunStatus::Cancelled;
                self.phase_detail = "Cancelled — press [r] to run again or [o] for options".into();
            }
            Err(err) => {
                let msg = err.to_string();
                self.status = RunStatus::Error(msg.clone());
                self.phase_detail = format!("Error: {msg}");
            }
        }
    }

    fn recompute_live_unloaded(&mut self) {
        let sent = self.unloaded_samples.len() + self.unloaded_lost;
        self.live_unloaded_latency = LatencyStats::from_measurements(
            self.unloaded_samples.clone(),
            sent,
            self.unloaded_lost,
        );
    }

    pub fn unloaded_latency(&self) -> Option<&LatencyStats> {
        self.result
            .as_ref()
            .and_then(|res| res.latency.as_ref())
            .or(self.live_unloaded_latency.as_ref())
    }

    pub fn download_stats(&self) -> Option<&TransferStats> {
        self.result.as_ref().and_then(|r| r.download.as_ref())
    }

    pub fn upload_stats(&self) -> Option<&TransferStats> {
        self.result.as_ref().and_then(|r| r.upload.as_ref())
    }

    pub fn bufferbloat(&self) -> Option<&BufferbloatSummary> {
        self.result.as_ref().and_then(|r| r.bufferbloat.as_ref())
    }

    pub fn live_bufferbloat_grade(&self) -> Option<BufferbloatGrade> {
        if let Some(b) = self.bufferbloat() {
            return Some(b.grade);
        }
        let base = self.unloaded_latency()?.median_ms;
        let dl_delta = self.live_dl_rtt.map(|ms| (ms - base).max(0.0));
        let ul_delta = self.live_ul_rtt.map(|ms| (ms - base).max(0.0));
        let max_delta = match (dl_delta, ul_delta) {
            (Some(d), Some(u)) => d.max(u),
            (Some(d), None) => d,
            (None, Some(u)) => u,
            (None, None) => return None,
        };
        Some(BufferbloatGrade::from_delta_ms(max_delta))
    }
}

fn on_off(val: bool) -> &'static str {
    if val { "On" } else { "Off" }
}

fn format_limit(limit: Option<RateLimit>, unit: Unit) -> String {
    match limit {
        Some(lim) => lim.format(unit),
        None => "Unlimited".into(),
    }
}

fn step_limit_preset(current: Option<RateLimit>, delta: isize) -> Option<RateLimit> {
    let idx = match current {
        None => 0,
        Some(val) => LIMIT_PRESETS
            .iter()
            .position(|&p| p == Some(val))
            .unwrap_or_else(|| {
                LIMIT_PRESETS
                    .iter()
                    .enumerate()
                    .skip(1)
                    .find(|(_, p)| p.is_some_and(|v| v > val))
                    .map_or(LIMIT_PRESETS.len() - 1, |(i, _)| i)
            }),
    };
    let len = LIMIT_PRESETS.len() as isize;
    let next = (idx as isize + delta).rem_euclid(len) as usize;
    LIMIT_PRESETS[next]
}

fn push_capped(buf: &mut Vec<u64>, val: u64) {
    if buf.len() >= MAX_HISTORY {
        buf.remove(0);
    }
    buf.push(val);
}
