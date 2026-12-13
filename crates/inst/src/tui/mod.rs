//! Interactive Ratatui dashboard for live speed test metrics, sparklines, options, and profiles.

mod state;
mod ui;

use std::io;
use std::path::PathBuf;
use std::time::Duration;

use inst_core::{Config, ProfileStore, ProgressEvent, SpeedTestResult, Unit};
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;

use crate::tui::state::{AppState, OptionField};

struct ActiveRun {
    cancel: CancellationToken,
    progress_rx: mpsc::Receiver<ProgressEvent>,
    done_rx: oneshot::Receiver<inst_core::Result<SpeedTestResult>>,
}

impl ActiveRun {
    fn spawn(config: Config) -> Self {
        let cancel = CancellationToken::new();
        let run_cancel = cancel.clone();
        let (progress_tx, progress_rx) = mpsc::channel(128);
        let (done_tx, done_rx) = oneshot::channel();

        tokio::spawn(async move {
            let outcome = inst_core::run(&config, Some(progress_tx), run_cancel).await;
            let _ = done_tx.send(outcome);
        });

        Self {
            cancel,
            progress_rx,
            done_rx,
        }
    }
}

/// Initializes the alternate terminal screen and runs the interactive speed test TUI.
///
/// Always restores terminal state before returning.
pub async fn run_tui(
    config: Config,
    unit: Unit,
    ca_cert_path: Option<PathBuf>,
    active_profile: Option<String>,
    store: Option<ProfileStore>,
) -> io::Result<()> {
    let mut terminal = ratatui::init();
    let result = run_loop(
        &mut terminal,
        config,
        unit,
        ca_cert_path,
        active_profile,
        store,
    )
    .await;
    ratatui::restore();
    result
}

async fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    config: Config,
    unit: Unit,
    ca_cert_path: Option<PathBuf>,
    active_profile: Option<String>,
    store: Option<ProfileStore>,
) -> io::Result<()> {
    let mut state = AppState::new(config.clone(), unit, ca_cert_path, active_profile, store);
    let mut active = Some(ActiveRun::spawn(config));
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        terminal.draw(|frame| ui::draw(frame, &state))?;

        while event::poll(Duration::ZERO)? {
            if let Event::Key(key) = event::read()?
                && key.kind == KeyEventKind::Press
            {
                let ctrl_c = key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'));

                if ctrl_c {
                    if let Some(run) = active.take() {
                        run.cancel.cancel();
                    }
                    return Ok(());
                }

                if state.options_open {
                    handle_options_key(&mut state, key.code, &mut active);
                    continue;
                }

                if matches!(
                    key.code,
                    KeyCode::Char('q') | KeyCode::Char('Q') | KeyCode::Esc
                ) {
                    if let Some(run) = active.take() {
                        run.cancel.cancel();
                    }
                    return Ok(());
                }

                match key.code {
                    KeyCode::Char('o') | KeyCode::Char('O') => state.open_options(),
                    KeyCode::Char('u') | KeyCode::Char('U') => state.toggle_unit(),
                    KeyCode::Char('c') | KeyCode::Char('C') => {
                        if let Some(ref run) = active {
                            run.cancel.cancel();
                        }
                    }
                    KeyCode::Char('r') | KeyCode::Char('R') if !state.is_running() => {
                        restart_run(&mut state, &mut active);
                    }
                    _ => {}
                }
            }
        }

        if let Some(run) = active.as_mut() {
            tokio::select! {
                _ = tick.tick() => {}
                ev = run.progress_rx.recv() => {
                    if let Some(ev) = ev {
                        state.apply_event(ev);
                        while let Ok(more) = run.progress_rx.try_recv() {
                            state.apply_event(more);
                        }
                    }
                }
                outcome = &mut run.done_rx => {
                    while let Ok(more) = run.progress_rx.try_recv() {
                        state.apply_event(more);
                    }
                    if let Ok(res) = outcome {
                        state.apply_outcome(res);
                    }
                    active = None;
                }
            }
        } else {
            tick.tick().await;
        }
    }
}

fn handle_options_key(state: &mut AppState, code: KeyCode, active: &mut Option<ActiveRun>) {
    if state.editing_url {
        match code {
            KeyCode::Enter => {
                state.commit_url_edit();
            }
            KeyCode::Esc => state.cancel_url_edit(),
            KeyCode::Backspace => state.pop_url_char(),
            KeyCode::Char(c) => state.push_url_char(c),
            _ => {}
        }
        return;
    }

    if state.saving_profile {
        match code {
            KeyCode::Enter => {
                state.commit_profile_save();
            }
            KeyCode::Esc => state.cancel_profile_save(),
            KeyCode::Backspace => state.pop_profile_char(),
            KeyCode::Char(c) => state.push_profile_char(c),
            _ => {}
        }
        return;
    }

    match code {
        KeyCode::Esc | KeyCode::Char('o') | KeyCode::Char('O') => state.close_options(),
        KeyCode::Up | KeyCode::Char('k') => state.move_option(-1),
        KeyCode::Down | KeyCode::Char('j') => state.move_option(1),
        KeyCode::Left | KeyCode::Char('-') | KeyCode::Char('h') => state.adjust_option(-1),
        KeyCode::Right | KeyCode::Char('+') | KeyCode::Char('=') | KeyCode::Char('l') => {
            state.adjust_option(1);
        }
        KeyCode::Char(' ') => state.adjust_option(1),
        KeyCode::Enter => {
            if state.selected_option() == OptionField::ServerUrl {
                state.start_url_edit();
            } else {
                state.adjust_option(1);
            }
        }
        KeyCode::Char('p') | KeyCode::Char('P') => state.cycle_saved_profile(),
        KeyCode::Char('s') | KeyCode::Char('S') => state.start_profile_save(false),
        KeyCode::Char('d') | KeyCode::Char('D') => state.set_active_as_default(),
        KeyCode::Char('x') | KeyCode::Char('X') => state.delete_active_profile(),
        KeyCode::Char('r') | KeyCode::Char('R') => {
            if let Err(err) = state.config.validate() {
                state.options_error = Some(err.to_string());
                return;
            }
            state.close_options();
            restart_run(state, active);
        }
        _ => {}
    }
}

fn restart_run(state: &mut AppState, active: &mut Option<ActiveRun>) {
    if let Some(old) = active.take() {
        old.cancel.cancel();
    }
    state.reset_for_run();
    *active = Some(ActiveRun::spawn(state.config.clone()));
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use inst_core::{
        BitRate, BufferbloatSummary, ByteSize, Config, IpVersion, LatencyStats, Phase,
        ProfileStore, ProgressEvent, RateLimit, ServerInfo, SpeedTestResult, TransferStats, Unit,
    };
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    use crate::tui::state::{AppState, OptionField, RunStatus};
    use crate::tui::ui;

    #[test]
    fn renders_speeds_bufferbloat_grade_and_probe_loss() {
        let mut state = AppState::new(Config::default(), Unit::Mbps, None, None, None);
        assert!(state.is_running());

        state.apply_event(ProgressEvent::ServerDetected(ServerInfo {
            provider: Some("cloudflare".into()),
            colo: Some("LHR".into()),
            city: Some("London".into()),
            country: Some("GB".into()),
            client_ip: Some("203.0.113.1".into()),
            asn: Some("13335".into()),
            timezone: None,
        }));
        state.apply_event(ProgressEvent::PhaseStarted(Phase::Latency));
        state.apply_event(ProgressEvent::PingSample {
            phase: Phase::Latency,
            index: 1,
            total: Some(5),
            rtt_ms: 15.0,
        });
        state.apply_event(ProgressEvent::PingLost {
            phase: Phase::Latency,
            index: 2,
            total: Some(5),
        });
        state.apply_event(ProgressEvent::PhaseStarted(Phase::Download));
        state.apply_event(ProgressEvent::ThroughputTick {
            phase: Phase::Download,
            elapsed_secs: 2.0,
            duration_secs: 8.0,
            instant_rate: BitRate::from_mbps(100),
            total_bytes: ByteSize::from_mb(25),
            latest_rtt_ms: Some(95.0),
        });
        assert_eq!(state.dl_history, vec![10_000]);
        assert_eq!(state.unloaded_lost, 1);

        state.toggle_unit();
        assert_eq!(state.unit, Unit::MBytesPerSec);

        let unloaded = LatencyStats::from_measurements(vec![15.0, 15.0, 15.0, 15.0], 5, 1);
        let dl_loaded = LatencyStats::from_measurements(vec![95.0, 105.0], 2, 0);
        let ul_loaded = LatencyStats::from_measurements(vec![45.0, 55.0], 2, 0);
        let bloat =
            BufferbloatSummary::compute(unloaded.as_ref(), dl_loaded.as_ref(), ul_loaded.as_ref());

        state.apply_outcome(Ok(SpeedTestResult {
            server: state.server.clone(),
            latency: unloaded,
            download: Some(TransferStats {
                rate: BitRate::from_mbps(120),
                bytes: ByteSize::from_mb(90),
                duration_secs: 8.0,
                loaded_latency: dl_loaded,
            }),
            upload: Some(TransferStats {
                rate: BitRate::from_mbps(40),
                bytes: ByteSize::from_mb(30),
                duration_secs: 8.0,
                loaded_latency: ul_loaded,
            }),
            bufferbloat: bloat,
        }));
        assert_eq!(state.status, RunStatus::Done);
        assert!(!state.is_running());

        let backend = TestBackend::new(110, 30);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::draw(f, &state)).unwrap();

        let rendered: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered.contains("Cloudflare LHR"));
        assert!(rendered.contains("15.00 MB/s"));
        assert!(rendered.contains("5.00 MB/s"));
        assert!(rendered.contains("Grade C"));
        assert!(rendered.contains("20.0% (1/5)"));
        assert!(rendered.contains("DONE"));
    }

    #[test]
    fn options_modal_edits_config_saves_sets_default_and_switches_profiles() {
        let dir = std::env::temp_dir().join(format!("inst_tui_prof_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ProfileStore::open(dir.clone());

        let mut state = AppState::new(
            Config::default(),
            Unit::Mbps,
            None,
            None,
            Some(store.clone()),
        );
        state.open_options();
        assert!(state.options_open);
        assert_eq!(state.selected_option(), OptionField::Streams);

        // Increase streams from 4 -> 5, decrease duration 8s -> 7s, cycle IP Auto -> V4 -> V6.
        state.adjust_option(1);
        assert_eq!(state.config.streams.get(), 5);

        state.move_option(1);
        state.adjust_option(-1);
        assert_eq!(state.config.duration, Duration::from_secs(7));

        state.options_cursor = 6;
        state.adjust_option(1);
        state.adjust_option(1);
        assert_eq!(state.config.ip_version, IpVersion::V6);

        // Step Download limit (index 8): Unlimited -> 1 Mbps -> 5 Mbps.
        state.options_cursor = 8;
        assert_eq!(state.selected_option(), OptionField::DownloadLimit);
        state.adjust_option(1);
        state.adjust_option(1);
        assert_eq!(state.config.download_limit, Some(RateLimit::const_mbps(5)));

        // Validate URL editing (invalid rejected, valid accepted).
        state.options_cursor = 10;
        assert_eq!(state.selected_option(), OptionField::ServerUrl);
        state.start_url_edit();
        state.url_draft = "ftp://invalid".into();
        assert!(!state.commit_url_edit());
        assert!(state.options_error.is_some());

        state.url_draft = "http://192.168.1.10:8080".into();
        assert!(state.commit_url_edit());

        // Save as profile "home-lan" and mark as default.
        state.start_profile_save(false);
        state.profile_name_draft = "home-lan".into();
        assert!(state.commit_profile_save());
        assert_eq!(state.active_profile.as_deref(), Some("home-lan"));

        state.set_active_as_default();
        assert_eq!(state.default_profile.as_deref(), Some("home-lan"));
        assert!(dir.join("profiles/home-lan.json").is_file());
        assert!(dir.join("profiles.json").is_file());

        // Render modal on compact 80x22 pane.
        let backend = TestBackend::new(80, 22);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| ui::draw(f, &state)).unwrap();

        let modal_view: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(modal_view.contains("home-lan (default)"));
        assert!(modal_view.contains("http://192.168.1.10:8080"));

        // Close modal and verify dashboard shows profile badge + config summary.
        state.close_options();
        terminal.draw(|f| ui::draw(f, &state)).unwrap();
        let dash_view: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(dash_view.contains("[home-lan] 5 streams · 7s"));

        // Delete profile and confirm default clears.
        state.open_options();
        state.delete_active_profile();
        assert!(state.active_profile.is_none());
        assert!(state.default_profile.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn clears_auth_token_on_origin_change_and_keeps_it_on_same_origin() {
        use inst_core::{AuthToken, Profile, ServerUrl};

        let dir = std::env::temp_dir().join(format!("inst_tui_auth_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = ProfileStore::open(dir.clone());

        let lan_url = ServerUrl::parse("https://192.168.1.10:8443").unwrap();
        let lan_fast = Profile {
            base_url: lan_url.clone(),
            ..Profile::default()
        };
        let cf_profile = Profile::default();
        store.save("a-lan", &lan_fast).unwrap();
        store.save("b-cf", &cf_profile).unwrap();

        let cfg = Config {
            base_url: lan_url,
            auth_token: Some(AuthToken::new("lan-secret").unwrap()),
            ..Config::default()
        };
        let mut state = AppState::new(cfg, Unit::Mbps, None, None, Some(store));

        // Cycling to a profile with the same non-Cloudflare origin preserves auth_token.
        state.cycle_saved_profile();
        assert_eq!(state.active_profile.as_deref(), Some("a-lan"));
        assert!(state.config.auth_token.is_some());

        // Cycling to Cloudflare clears auth_token so the secret is never sent to Cloudflare.
        state.cycle_saved_profile();
        assert_eq!(state.active_profile.as_deref(), Some("b-cf"));
        assert!(state.config.auth_token.is_none());

        // Manual URL edit to a different origin also clears auth_token.
        state.config.base_url = ServerUrl::parse("https://192.168.1.10:8443").unwrap();
        state.config.auth_token = Some(AuthToken::new("lan-secret").unwrap());
        state.start_url_edit();
        state.url_draft = "https://other.example:8443".into();
        assert!(state.commit_url_edit());
        assert!(state.config.auth_token.is_none());

        let _ = fs::remove_dir_all(&dir);
    }
}
