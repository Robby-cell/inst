use inst_core::{BitRate, BufferbloatGrade, Phase};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Gauge, Paragraph, Sparkline};

use crate::tui::state::{AppState, OptionField, RunStatus};

pub(crate) fn draw(frame: &mut Frame, state: &AppState) {
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // Header
            Constraint::Length(3), // Phase progress gauge
            Constraint::Length(9), // KPI cards
            Constraint::Min(6),    // Sparklines
            Constraint::Length(1), // Keybindings footer
        ])
        .split(frame.area());

    draw_header(frame, chunks[0], state);
    draw_progress(frame, chunks[1], state);
    draw_kpis(frame, chunks[2], state);
    draw_sparklines(frame, chunks[3], state);
    draw_footer(frame, chunks[4], state);

    if state.options_open {
        draw_options_modal(frame, state);
    }
}

fn draw_header(frame: &mut Frame, area: Rect, state: &AppState) {
    let (badge_text, badge_color) = match &state.status {
        RunStatus::Running(Phase::Warmup) => ("CONNECTING", Color::Yellow),
        RunStatus::Running(Phase::Latency) => ("PINGING", Color::Cyan),
        RunStatus::Running(Phase::Download) => ("DOWNLOADING", Color::Green),
        RunStatus::Running(Phase::Upload) => ("UPLOADING", Color::Magenta),
        RunStatus::Done => ("DONE", Color::Green),
        RunStatus::Cancelled => ("CANCELLED", Color::Yellow),
        RunStatus::Error(_) => ("ERROR", Color::Red),
    };

    let server_text = state
        .server
        .as_ref()
        .map(|s| s.display_name())
        .unwrap_or_else(|| "Detecting server...".into());

    let line = Line::from(vec![
        Span::styled(
            " inst ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(
            format!(" {badge_text} "),
            Style::default()
                .fg(Color::Black)
                .bg(badge_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw("  "),
        Span::styled(server_text, Style::default().fg(Color::Gray)),
    ]);

    let block = Block::default().borders(Borders::ALL).title(" Speed Test ");
    frame.render_widget(Paragraph::new(line).block(block), area);
}

fn draw_progress(frame: &mut Frame, area: Rect, state: &AppState) {
    let color = match &state.status {
        RunStatus::Running(Phase::Download) | RunStatus::Done => Color::Green,
        RunStatus::Running(Phase::Upload) => Color::Magenta,
        RunStatus::Running(Phase::Latency) => Color::Cyan,
        RunStatus::Error(_) => Color::Red,
        _ => Color::Yellow,
    };

    let title = format!(" Progress — {} ", state.config_summary());
    let gauge = Gauge::default()
        .block(Block::default().borders(Borders::ALL).title(title))
        .gauge_style(Style::default().fg(color))
        .ratio(state.phase_progress.clamp(0.0, 1.0))
        .label(state.phase_detail.as_str());

    frame.render_widget(gauge, area);
}

fn draw_kpis(frame: &mut Frame, area: Rect, state: &AppState) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Percentage(36),
            Constraint::Percentage(32),
            Constraint::Percentage(32),
        ])
        .split(area);

    draw_latency_card(frame, cols[0], state);
    draw_transfer_card(frame, cols[1], state, Phase::Download);
    draw_transfer_card(frame, cols[2], state, Phase::Upload);
}

fn draw_latency_card(frame: &mut Frame, area: Rect, state: &AppState) {
    let unloaded = state.unloaded_latency();
    let mut lines = Vec::new();

    if let Some(l) = unloaded {
        let mut head = vec![
            Span::styled(
                format!("{:.1} ms", l.median_ms),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" idle", Style::default().fg(Color::DarkGray)),
        ];
        if let Some(grade) = state.live_bufferbloat_grade() {
            head.push(Span::raw("  "));
            head.push(Span::styled(
                format!(" Grade {grade} "),
                Style::default()
                    .fg(Color::Black)
                    .bg(grade_color(grade))
                    .add_modifier(Modifier::BOLD),
            ));
        }
        lines.push(Line::from(head));
        lines.push(Line::from(format!(
            "Min {:.1} | p95 {:.1} | Jitter {:.1} ms",
            l.min_ms, l.p95_ms, l.jitter_ms
        )));
        let loss_style = if l.lost > 0 {
            Style::default().fg(Color::Red)
        } else {
            Style::default().fg(Color::DarkGray)
        };
        lines.push(Line::from(Span::styled(
            format!("Probe loss: {:.1}% ({}/{})", l.loss_pct, l.lost, l.sent),
            loss_style,
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "-- ms",
            Style::default().fg(Color::DarkGray),
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(""));
    }

    let base_ms = unloaded.map(|l| l.median_ms);
    let dl_loaded = state
        .download_stats()
        .and_then(|s| s.loaded_latency.as_ref())
        .map(|l| (l.median_ms, l.lost))
        .or_else(|| state.live_dl_rtt.map(|ms| (ms, state.live_dl_lost)));
    let ul_loaded = state
        .upload_stats()
        .and_then(|s| s.loaded_latency.as_ref())
        .map(|l| (l.median_ms, l.lost))
        .or_else(|| state.live_ul_rtt.map(|ms| (ms, state.live_ul_lost)));

    lines.push(format_loaded_line("DL load", dl_loaded, base_ms));
    lines.push(format_loaded_line("UL load", ul_loaded, base_ms));

    if let Some(bloat) = state.bufferbloat() {
        lines.push(Line::from(Span::styled(
            bloat.grade.summary(),
            Style::default().fg(grade_color(bloat.grade)),
        )));
    }

    let block = Block::default()
        .borders(Borders::ALL)
        .title(" Latency & Bufferbloat ");
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn grade_color(grade: BufferbloatGrade) -> Color {
    match grade {
        BufferbloatGrade::APlus | BufferbloatGrade::A => Color::Green,
        BufferbloatGrade::B => Color::Cyan,
        BufferbloatGrade::C => Color::Yellow,
        BufferbloatGrade::D | BufferbloatGrade::F => Color::Red,
    }
}

fn format_loaded_line(
    label: &str,
    loaded: Option<(f64, usize)>,
    base_ms: Option<f64>,
) -> Line<'static> {
    let Some((ms, lost)) = loaded else {
        return Line::from(Span::styled(
            format!("{label}: --"),
            Style::default().fg(Color::DarkGray),
        ));
    };

    let delta = base_ms.map(|b| (ms - b).max(0.0));
    let color = match delta {
        Some(d) => grade_color(BufferbloatGrade::from_delta_ms(d)),
        None => Color::White,
    };
    let delta_str = delta.map(|d| format!(" (+{d:.0} ms)")).unwrap_or_default();
    let lost_str = if lost > 0 {
        format!(" [{lost} lost]")
    } else {
        String::new()
    };

    Line::from(vec![
        Span::raw(format!("{label}: ")),
        Span::styled(
            format!("{ms:.1} ms{delta_str}{lost_str}"),
            Style::default().fg(color),
        ),
    ])
}

fn draw_transfer_card(frame: &mut Frame, area: Rect, state: &AppState, phase: Phase) {
    let (title, color, final_stats, live_rate, live_bytes, live_rtt, live_lost) = match phase {
        Phase::Download => (
            " Download ",
            Color::Green,
            state.download_stats(),
            state.live_dl_rate,
            state.live_dl_bytes,
            state.live_dl_rtt,
            state.live_dl_lost,
        ),
        Phase::Upload => (
            " Upload ",
            Color::Magenta,
            state.upload_stats(),
            state.live_ul_rate,
            state.live_ul_bytes,
            state.live_ul_rtt,
            state.live_ul_lost,
        ),
        _ => return,
    };

    let rate = final_stats.map(|s| s.rate).or(live_rate);
    let bytes = final_stats.map(|s| s.bytes).unwrap_or(live_bytes);
    let loaded = final_stats.and_then(|s| s.loaded_latency.as_ref());

    let speed_line = match rate {
        Some(val) => Line::from(Span::styled(
            val.format(state.unit),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        )),
        None => Line::from(Span::styled("--", Style::default().fg(Color::DarkGray))),
    };

    let status_tag = if final_stats.is_some() {
        Line::from(Span::styled("Final", Style::default().fg(Color::DarkGray)))
    } else if state.status == RunStatus::Running(phase) {
        Line::from(Span::styled("Live", Style::default().fg(color)))
    } else {
        Line::from("")
    };

    let bytes_line = if bytes.as_bytes() > 0 {
        Line::from(format!("Transferred: {bytes}"))
    } else {
        Line::from(Span::styled(
            "Transferred: --",
            Style::default().fg(Color::DarkGray),
        ))
    };

    let (ping_line, jitter_line, loss_line) = match loaded {
        Some(l) => {
            let loss = if l.lost > 0 {
                Line::from(Span::styled(
                    format!("Loss: {:.1}% ({}/{})", l.loss_pct, l.lost, l.sent),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from(Span::styled(
                    format!("Loss: 0.0% (0/{})", l.sent),
                    Style::default().fg(Color::DarkGray),
                ))
            };
            (
                Line::from(format!(
                    "Loaded: {:.1} ms (p95 {:.1})",
                    l.median_ms, l.p95_ms
                )),
                Line::from(format!("Jitter: {:.1} ms", l.jitter_ms)),
                loss,
            )
        }
        None => {
            let ping = match live_rtt {
                Some(ms) => Line::from(format!("Loaded ping: {ms:.1} ms")),
                None => Line::from(Span::styled(
                    "Loaded ping: --",
                    Style::default().fg(Color::DarkGray),
                )),
            };
            let loss = if live_lost > 0 {
                Line::from(Span::styled(
                    format!("Probes lost: {live_lost}"),
                    Style::default().fg(Color::Red),
                ))
            } else {
                Line::from("")
            };
            (ping, Line::from(""), loss)
        }
    };

    let block = Block::default().borders(Borders::ALL).title(title);
    frame.render_widget(
        Paragraph::new(vec![
            speed_line,
            status_tag,
            bytes_line,
            ping_line,
            jitter_line,
            loss_line,
        ])
        .block(block),
        area,
    );
}

fn draw_sparklines(frame: &mut Frame, area: Rect, state: &AppState) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
        .split(area);

    let dl_peak = state
        .dl_history
        .iter()
        .copied()
        .max()
        .map(|v| BitRate::from_bps(v * 10_000).format(state.unit))
        .unwrap_or_else(|| "--".into());
    let dl_spark = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Download History (peak {dl_peak}) ")),
        )
        .data(&state.dl_history)
        .style(Style::default().fg(Color::Green));
    frame.render_widget(dl_spark, cols[0]);

    let ul_peak = state
        .ul_history
        .iter()
        .copied()
        .max()
        .map(|v| BitRate::from_bps(v * 10_000).format(state.unit))
        .unwrap_or_else(|| "--".into());
    let ul_spark = Sparkline::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!(" Upload History (peak {ul_peak}) ")),
        )
        .data(&state.ul_history)
        .style(Style::default().fg(Color::Magenta));
    frame.render_widget(ul_spark, cols[1]);
}

fn draw_footer(frame: &mut Frame, area: Rect, state: &AppState) {
    let unit_label = state.unit.label();
    let footer = if state.options_open {
        if state.editing_url {
            Line::from(vec![
                Span::styled(" [Enter] ", Style::default().fg(Color::Green)),
                Span::raw("Save URL   "),
                Span::styled("[Esc] ", Style::default().fg(Color::Yellow)),
                Span::raw("Cancel edit"),
            ])
        } else if state.saving_profile {
            Line::from(vec![
                Span::styled(" [Enter] ", Style::default().fg(Color::Green)),
                Span::raw("Save profile   "),
                Span::styled("[Esc] ", Style::default().fg(Color::Yellow)),
                Span::raw("Cancel"),
            ])
        } else {
            Line::from(vec![
                Span::styled(" [↑↓] ", Style::default().fg(Color::Cyan)),
                Span::raw("Select  "),
                Span::styled("[←→] ", Style::default().fg(Color::Green)),
                Span::raw("Change  "),
                Span::styled("[p] ", Style::default().fg(Color::Cyan)),
                Span::raw("Profile  "),
                Span::styled("[s] ", Style::default().fg(Color::Green)),
                Span::raw("Save  "),
                Span::styled("[d] ", Style::default().fg(Color::Yellow)),
                Span::raw("Default  "),
                Span::styled("[x] ", Style::default().fg(Color::Red)),
                Span::raw("Del  "),
                Span::styled("[r] ", Style::default().fg(Color::Magenta)),
                Span::raw("Run  "),
                Span::styled("[Esc] ", Style::default().fg(Color::DarkGray)),
                Span::raw("Close"),
            ])
        }
    } else {
        Line::from(vec![
            Span::styled(" [r] ", Style::default().fg(Color::Cyan)),
            Span::raw("Run / Re-run   "),
            Span::styled("[c] ", Style::default().fg(Color::Yellow)),
            Span::raw("Cancel   "),
            Span::styled("[o] ", Style::default().fg(Color::Magenta)),
            Span::raw("Options   "),
            Span::styled("[u] ", Style::default().fg(Color::Green)),
            Span::raw(format!("Unit ({unit_label})   ")),
            Span::styled("[q] ", Style::default().fg(Color::Red)),
            Span::raw("Quit"),
        ])
    };
    frame.render_widget(Paragraph::new(footer), area);
}

fn draw_options_modal(frame: &mut Frame, state: &AppState) {
    let area = centered_rect(frame.area(), 74, 20);
    frame.render_widget(Clear, area);

    let mut lines = Vec::with_capacity(OptionField::ALL.len() + 6);
    for (idx, &field) in OptionField::ALL.iter().enumerate() {
        let selected = !state.saving_profile && idx == state.options_cursor;
        let marker = if selected { "▶ " } else { "  " };
        let val = state.option_value_display(field);
        let hint = if selected && field == OptionField::ServerUrl && !state.editing_url {
            "  [Enter to edit]"
        } else if selected && field != OptionField::ServerUrl {
            "  ◀ ▶"
        } else {
            ""
        };

        let row_style = if selected {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };

        let val_style = if selected && state.editing_url && field == OptionField::ServerUrl {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD)
        } else if selected {
            row_style
        } else {
            Style::default().fg(Color::Green)
        };

        lines.push(Line::from(vec![
            Span::styled(format!("{marker}{:<16} ", field.label()), row_style),
            Span::styled(val, val_style),
            Span::styled(hint, row_style),
        ]));
    }

    lines.push(Line::from(""));

    if state.saving_profile {
        let prompt = if state.set_default_after_save {
            "  Save & set default (name or .json): "
        } else {
            "  Save profile (name or .json): "
        };
        lines.push(Line::from(vec![
            Span::styled(prompt, Style::default().fg(Color::Cyan)),
            Span::styled(
                format!("{}_", state.profile_name_draft),
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    } else {
        let saved_count = state.saved_profiles.len();
        lines.push(Line::from(Span::styled(
            format!(
                "  Profiles ({saved_count} saved): [p] switch  [s] save  [d] set default  [x] delete"
            ),
            Style::default().fg(Color::Gray),
        )));
    }

    if let Some(ref err) = state.options_error {
        lines.push(Line::from(Span::styled(
            format!("  ! {err}"),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )));
    } else if let Some(ref notice) = state.options_notice {
        lines.push(Line::from(Span::styled(
            format!("  ✓ {notice}"),
            Style::default().fg(Color::Green),
        )));
    } else if state.is_running() {
        lines.push(Line::from(Span::styled(
            "  Changes apply on next run — press [r] to restart now",
            Style::default().fg(Color::DarkGray),
        )));
    } else {
        lines.push(Line::from(Span::styled(
            "  Press [r] to run with these options, or [Esc] to close",
            Style::default().fg(Color::DarkGray),
        )));
    }

    let title = format!(" Options — Profile: {} ", state.profile_badge());
    let block = Block::default()
        .borders(Borders::ALL)
        .border_style(Style::default().fg(Color::Cyan))
        .title(title);
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

fn centered_rect(area: Rect, max_width: u16, max_height: u16) -> Rect {
    let width = max_width
        .min(area.width.saturating_sub(2))
        .max(20)
        .min(area.width);
    let height = max_height
        .min(area.height.saturating_sub(2))
        .max(8)
        .min(area.height);
    let x = area.x + area.width.saturating_sub(width) / 2;
    let y = area.y + area.height.saturating_sub(height) / 2;
    Rect::new(x, y, width, height)
}
