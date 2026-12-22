use std::io::{self, IsTerminal, Write};
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use anyhow::Result;
use chrono::{DateTime, Utc};
use crossterm::cursor::{Hide, Show};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Gauge, List, ListItem, Paragraph};
use tokio::sync::mpsc;

use crate::ipc::ControlAction;
use crate::quota::QuotaZone;
use crate::telemetry::{BucketSnapshot, TelemetryEvent, TelemetryEventKind, WatcherSnapshot};
use crate::watcher::WatcherHandle;

static PANIC_HOOK_ONCE: Once = Once::new();
static TUI_ACTIVE: AtomicBool = AtomicBool::new(false);

fn restore_terminal_best_effort() {
    if TUI_ACTIVE.swap(false, Ordering::SeqCst) {
        let _ = disable_raw_mode();
        let mut stdout = io::stdout();
        let _ = execute!(stdout, LeaveAlternateScreen, Show);
        let _ = stdout.flush();
    }
}

fn install_panic_hook_once() {
    PANIC_HOOK_ONCE.call_once(|| {
        let prev = panic::take_hook();
        panic::set_hook(Box::new(move |info| {
            restore_terminal_best_effort();
            prev(info);
        }));
    });
}

/// RAII guard that enters raw mode + alternate screen and restores the terminal on `Drop`.
pub struct TerminalGuard {
    terminal: Terminal<CrosstermBackend<io::Stdout>>,
}

impl TerminalGuard {
    pub fn enter() -> Result<Self> {
        install_panic_hook_once();
        enable_raw_mode()?;
        TUI_ACTIVE.store(true, Ordering::SeqCst);

        let mut stdout = io::stdout();
        if let Err(err) = execute!(stdout, EnterAlternateScreen, Hide) {
            restore_terminal_best_effort();
            return Err(err.into());
        }

        let backend = CrosstermBackend::new(stdout);
        match Terminal::new(backend) {
            Ok(mut terminal) => {
                if let Err(err) = terminal.clear() {
                    let _ = disable_raw_mode();
                    let _ = execute!(terminal.backend_mut(), LeaveAlternateScreen, Show);
                    let _ = terminal.backend_mut().flush();
                    TUI_ACTIVE.store(false, Ordering::SeqCst);
                    return Err(err.into());
                }
                Ok(Self { terminal })
            }
            Err(err) => {
                restore_terminal_best_effort();
                Err(err.into())
            }
        }
    }

    pub fn draw(&mut self, snapshot: &WatcherSnapshot) -> Result<()> {
        self.terminal
            .draw(|frame| render_ui(frame, snapshot))
            .map(|_| ())
            .map_err(Into::into)
    }
}

impl Drop for TerminalGuard {
    fn drop(&mut self) {
        TUI_ACTIVE.store(false, Ordering::SeqCst);
        let _ = disable_raw_mode();
        let _ = execute!(self.terminal.backend_mut(), LeaveAlternateScreen, Show);
        let _ = self.terminal.show_cursor();
        let _ = self.terminal.backend_mut().flush();
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiEvent {
    Checkpoint,
    Poll,
    Detach,
    Resize,
}

/// Entrypoint for watching a repository in either interactive TUI mode or `--plain`/non-TTY mode.
pub async fn run_watch_ui(handle: WatcherHandle, force_plain: bool) -> Result<()> {
    let use_plain = force_plain || !io::stdout().is_terminal();
    if use_plain {
        run_plain_stream(handle).await
    } else {
        run_interactive_tui(handle).await
    }
}

pub fn plain_kind_label(kind: TelemetryEventKind) -> &'static str {
    match kind {
        TelemetryEventKind::WatcherStarted => "START",
        TelemetryEventKind::WatcherDetached => "DETACH",
        TelemetryEventKind::PreInvocation => "PreInvocation",
        TelemetryEventKind::PreToolUse => "PreToolUse",
        TelemetryEventKind::PostToolUse => "PostToolUse",
        TelemetryEventKind::PostInvocation => "PostInvocation",
        TelemetryEventKind::Stop => "Stop",
        TelemetryEventKind::QuotaPoll => "QuotaPoll",
        TelemetryEventKind::QuotaError => "QuotaError",
        TelemetryEventKind::InjectYellow => "YELLOW",
        TelemetryEventKind::InjectRed => "RED",
        TelemetryEventKind::Terminate => "Terminate",
        TelemetryEventKind::ManualCheckpoint => "Checkpoint",
        TelemetryEventKind::HandoffSynthesized => "Handoff",
        TelemetryEventKind::NotifySent => "Notify",
        TelemetryEventKind::TimerScheduled => "TimerScheduled",
        TelemetryEventKind::CacheHeartbeat => "CacheHeartbeat",
        TelemetryEventKind::CompactAdvisory => "CompactAdvisory",
        TelemetryEventKind::ModelSwitch => "ModelSwitch",
    }
}

fn normalize_poll_summary_zone(summary: &str) -> String {
    if let Some(rest) = summary.strip_prefix("Green ") {
        format!("GREEN {rest}")
    } else if let Some(rest) = summary.strip_prefix("Yellow ") {
        format!("YELLOW {rest}")
    } else if let Some(rest) = summary.strip_prefix("Red ") {
        format!("RED {rest}")
    } else {
        summary.to_string()
    }
}

fn format_pct_compact(pct: f64) -> String {
    if !pct.is_finite() {
        return "--%".to_string();
    }
    if (pct - pct.round()).abs() < 0.05 {
        format!("{:.0}%", pct.round())
    } else {
        format!("{pct:.1}%")
    }
}

pub fn format_plain_event_line(event: &TelemetryEvent, snapshot: &WatcherSnapshot) -> String {
    let ts = event.timestamp.format("%H:%M:%S");
    let kind = plain_kind_label(event.kind);
    let summary = if event.kind == TelemetryEventKind::QuotaPoll {
        let normalized = normalize_poll_summary_zone(&event.summary);
        let eta_suffix = snapshot
            .bucket_5h
            .as_ref()
            .or(snapshot.bucket_weekly.as_ref())
            .and_then(|b| b.eta_to_red_secs)
            .map(|secs| format!(" eta={}", format_duration_compact(secs)))
            .unwrap_or_default();
        let vel_str = snapshot
            .effective_burn_rate_pct_per_hr()
            .map(|r| format!("{r:.1}%/h"))
            .unwrap_or_else(|| "--%/h".to_string());
        let cap_str = format!(
            "{}/h",
            format_pct_compact(snapshot.burn_rate_cap_pct_per_hr)
        );
        let red_str = format_pct_compact(snapshot.effective_dynamic_red_pct());
        let wk_str = snapshot
            .session_weekly_delta_pct
            .map(|w| {
                format!(
                    " wk={}/{}",
                    format_pct_compact(w),
                    format_pct_compact(snapshot.max_session_weekly_pct)
                )
            })
            .unwrap_or_default();
        let breaker_str = snapshot
            .breaker_reason
            .as_ref()
            .map(|r| format!(" breaker={r:?}"))
            .unwrap_or_default();
        format!(
            "{normalized}{eta_suffix} vel={vel_str} cap={cap_str} red={red_str}{wk_str}{breaker_str}"
        )
    } else {
        event.summary.clone()
    };
    format!("[{ts}] [{kind}] {summary}")
}

fn flush_plain_events(snapshot: &WatcherSnapshot, last_seq: &mut u64) {
    let mut emitted = false;
    for ev in &snapshot.recent_events {
        if ev.seq > *last_seq {
            println!("{}", format_plain_event_line(ev, snapshot));
            *last_seq = ev.seq;
            emitted = true;
        }
    }
    if emitted {
        let _ = io::stdout().flush();
    }
}

async fn run_plain_stream(handle: WatcherHandle) -> Result<()> {
    println!(
        "[quotanap] watching {} (socket={})",
        handle.repo_root.display(),
        handle.socket_path.display()
    );
    let _ = io::stdout().flush();

    let mut rx = handle.subscribe();
    let mut last_seq = 0u64;
    {
        let initial = rx.borrow().clone();
        flush_plain_events(&initial, &mut last_seq);
    }

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;

    let mut detach_sent = false;
    loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break;
                }
                let snap = rx.borrow().clone();
                flush_plain_events(&snap, &mut last_seq);
            }
            _ = tokio::signal::ctrl_c(), if !detach_sent => {
                detach_sent = true;
                let _ = handle.send_control(ControlAction::Detach);
            }
            _ = async {
                #[cfg(unix)]
                {
                    sigterm.recv().await;
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<()>().await;
                }
            }, if !detach_sent => {
                detach_sent = true;
                let _ = handle.send_control(ControlAction::Detach);
            }
        }
    }

    let final_snap = rx.borrow().clone();
    flush_plain_events(&final_snap, &mut last_seq);
    handle.wait().await?;
    Ok(())
}

async fn run_interactive_tui(handle: WatcherHandle) -> Result<()> {
    let mut guard = TerminalGuard::enter()?;
    let mut rx = handle.subscribe();
    {
        let snap = rx.borrow().clone();
        guard.draw(&snap)?;
    }

    let stop_flag = Arc::new(AtomicBool::new(false));
    let (ui_tx, mut ui_rx) = mpsc::unbounded_channel();
    let reader_stop = stop_flag.clone();
    let reader_handle = std::thread::spawn(move || {
        while !reader_stop.load(Ordering::Relaxed) {
            match event::poll(Duration::from_millis(50)) {
                Ok(true) => match event::read() {
                    Ok(Event::Key(key)) => {
                        if key.kind != KeyEventKind::Press {
                            continue;
                        }
                        let mapped = match key.code {
                            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                                Some(UiEvent::Detach)
                            }
                            KeyCode::Char('c' | 'C')
                                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                Some(UiEvent::Checkpoint)
                            }
                            KeyCode::Char('p' | 'P')
                                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                Some(UiEvent::Poll)
                            }
                            KeyCode::Char('q' | 'Q')
                                if !key.modifiers.contains(KeyModifiers::CONTROL) =>
                            {
                                Some(UiEvent::Detach)
                            }
                            _ => None,
                        };
                        if let Some(ev) = mapped
                            && ui_tx.send(ev).is_err()
                        {
                            break;
                        }
                    }
                    Ok(Event::Resize(_, _)) => {
                        if ui_tx.send(UiEvent::Resize).is_err() {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                Ok(false) => {}
                Err(_) => break,
            }
        }
    });

    #[cfg(unix)]
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let loop_result: Result<()> = loop {
        tokio::select! {
            changed = rx.changed() => {
                if changed.is_err() {
                    break Ok(());
                }
                let snap = rx.borrow().clone();
                if let Err(err) = guard.draw(&snap) {
                    break Err(err);
                }
            }
            maybe_ui = ui_rx.recv() => {
                match maybe_ui {
                    Some(UiEvent::Checkpoint) => {
                        if !rx.borrow().manual_checkpoint_armed {
                            let _ = handle.send_control(ControlAction::Checkpoint);
                        }
                    }
                    Some(UiEvent::Poll) => {
                        let _ = handle.send_control(ControlAction::Poll);
                    }
                    Some(UiEvent::Resize) => {
                        let snap = rx.borrow().clone();
                        if let Err(err) = guard.draw(&snap) {
                            break Err(err);
                        }
                    }
                    Some(UiEvent::Detach) | None => {
                        break Ok(());
                    }
                }
            }
            _ = tick.tick() => {
                let snap = rx.borrow().clone();
                if let Err(err) = guard.draw(&snap) {
                    break Err(err);
                }
            }
            _ = tokio::signal::ctrl_c() => {
                break Ok(());
            }
            _ = async {
                #[cfg(unix)]
                {
                    sigterm.recv().await;
                }
                #[cfg(not(unix))]
                {
                    std::future::pending::<()>().await;
                }
            } => {
                break Ok(());
            }
        }
    };

    stop_flag.store(true, Ordering::Relaxed);
    let _ = reader_handle.join();
    drop(guard);
    let shutdown_result = handle.shutdown().await;

    loop_result?;
    shutdown_result
}

pub fn zone_label(zone: Option<QuotaZone>) -> &'static str {
    match zone {
        Some(QuotaZone::Green) => "GREEN",
        Some(QuotaZone::Yellow) => "YELLOW",
        Some(QuotaZone::Red) => "RED",
        None => "INIT",
    }
}

pub fn zone_color(zone: Option<QuotaZone>) -> Color {
    match zone {
        Some(QuotaZone::Green) => Color::Green,
        Some(QuotaZone::Yellow) => Color::Yellow,
        Some(QuotaZone::Red) => Color::Red,
        None => Color::Cyan,
    }
}

pub fn truncate_left(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s
            .chars()
            .skip(count.saturating_sub(max_chars))
            .collect::<String>();
    }
    let tail: String = s.chars().skip(count - (max_chars - 3)).collect();
    format!("...{tail}")
}

pub fn truncate_right(s: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let head: String = s.chars().take(max_chars - 3).collect();
    format!("{head}...")
}

pub fn format_duration_compact(secs: u64) -> String {
    if secs < 60 {
        return format!("{secs}s");
    }
    let mins = secs / 60;
    if mins < 60 {
        let rem_s = secs % 60;
        return if rem_s == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m{rem_s:02}s")
        };
    }
    let hours = mins / 60;
    let rem_m = mins % 60;
    if hours < 24 {
        format!("{hours}h{rem_m:02}m")
    } else {
        let days = hours / 24;
        let rem_h = hours % 24;
        format!("{days}d{rem_h:02}h")
    }
}

fn format_stale_age(secs: u64) -> String {
    if secs < 60 {
        format!("{secs}s")
    } else if secs < 3600 {
        format!("{}m", secs / 60)
    } else {
        format_duration_compact(secs)
    }
}

fn format_reset_countdown(bucket: &BucketSnapshot, now: DateTime<Utc>) -> String {
    match bucket.parsed_reset_time {
        Some(dt) => {
            let secs = (dt - now).num_seconds().max(0) as u64;
            format_duration_compact(secs)
        }
        None => "--".to_string(),
    }
}

fn format_bucket_metrics(bucket: Option<&BucketSnapshot>, now: DateTime<Utc>) -> String {
    let Some(b) = bucket else {
        return "rst:-- burn:-- eta:--".to_string();
    };
    let rst = format_reset_countdown(b, now);
    let burn = match b.burn_pct_per_min {
        Some(r) => format!("{r:.2}%/m"),
        None => "--".to_string(),
    };
    let eta = match b.eta_to_red_secs {
        Some(0) => "NOW".to_string(),
        Some(s) => format_duration_compact(s),
        None => "--".to_string(),
    };
    format!("rst:{rst} burn:{burn} eta:{eta}")
}

fn bucket_gauge_color(
    bucket: Option<&BucketSnapshot>,
    yellow_threshold: f64,
    red_threshold: f64,
) -> Color {
    let Some(b) = bucket else {
        return Color::DarkGray;
    };
    if b.remaining_fraction < red_threshold {
        Color::Red
    } else if b.remaining_fraction <= yellow_threshold {
        Color::Yellow
    } else {
        Color::Green
    }
}

fn render_bucket_row(
    frame: &mut Frame,
    area: Rect,
    short_label: &str,
    bucket: Option<&BucketSnapshot>,
    snapshot: &WatcherSnapshot,
    now: DateTime<Utc>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }

    let gauge_pct = if area.width >= 50 { 42 } else { 40 };
    let cols =
        Layout::horizontal([Constraint::Percentage(gauge_pct), Constraint::Min(8)]).split(area);

    let (ratio, label) = match bucket {
        Some(b) => (
            b.remaining_fraction.clamp(0.0, 1.0),
            format!("{short_label} {:5.1}%", b.remaining_fraction * 100.0),
        ),
        None => (0.0, format!("{short_label}   --%")),
    };

    let effective_red = if short_label == "5h" {
        (snapshot.effective_dynamic_red_pct() / 100.0).max(snapshot.red_threshold)
    } else {
        snapshot.red_threshold
    };
    let mut color = bucket_gauge_color(bucket, snapshot.yellow_threshold, effective_red);
    if short_label == "wk"
        && snapshot.session_weekly_delta_pct.is_some_and(|d| {
            d + crate::telemetry::PCT_COMPARE_EPSILON >= snapshot.max_session_weekly_pct
        })
    {
        color = Color::Red;
    }
    let gauge = Gauge::default()
        .ratio(ratio)
        .label(label)
        .gauge_style(Style::default().fg(color).bg(Color::DarkGray));
    frame.render_widget(gauge, cols[0]);

    let metrics = format!(" {}", format_bucket_metrics(bucket, now));
    let metrics_text = truncate_right(&metrics, cols[1].width as usize);
    frame.render_widget(
        Paragraph::new(metrics_text).style(Style::default().fg(Color::Gray)),
        cols[1],
    );
}

/// Renders the complete `quotanap` interactive TUI for the given `WatcherSnapshot`.
/// Safe at `60x18`, `40x12`, and smaller edge dimensions without panicking.
pub fn render_ui(frame: &mut Frame, snapshot: &WatcherSnapshot) {
    render_ui_at(frame, snapshot, Utc::now());
}

fn render_ui_at(frame: &mut Frame, snapshot: &WatcherSnapshot, now: DateTime<Utc>) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    if area.height < 6 || area.width < 16 {
        let minimal = truncate_right(
            &format!(
                "quotanap [{}] {}",
                zone_label(snapshot.zone),
                snapshot.repo_root.display()
            ),
            area.width as usize,
        );
        frame.render_widget(Paragraph::new(minimal), area);
        return;
    }

    let header_h = if area.height >= 15 {
        5
    } else if area.height >= 10 {
        4
    } else {
        3
    };
    let gauges_h = if area.height >= 10 { 4 } else { 2 };
    let footer_h = 1;

    let chunks = Layout::vertical([
        Constraint::Length(header_h),
        Constraint::Length(gauges_h),
        Constraint::Min(1),
        Constraint::Length(footer_h),
    ])
    .split(area);

    // 1. Header
    render_header(frame, chunks[0], snapshot, now);

    // 2. Gauges (5h + weekly)
    render_gauges(frame, chunks[1], snapshot, now);

    // 3. Scrolling Event Feed
    render_events(frame, chunks[2], snapshot);

    // 4. Footer
    render_footer(frame, chunks[3], snapshot);
}

fn render_header(frame: &mut Frame, area: Rect, snapshot: &WatcherSnapshot, now: DateTime<Utc>) {
    let block = Block::bordered().title("quotanap");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let zone_str = format!("[{}]", zone_label(snapshot.zone));
    let is_stale = snapshot.is_stale_at(now);
    let stale_str = if is_stale {
        if let Some(polled) = snapshot.last_poll_at {
            let age = (now - polled).num_seconds().max(0) as u64;
            let age_disp = format_stale_age(age);
            if inner.width < 46 && snapshot.manual_checkpoint_armed {
                format!(" [STALE:{age_disp}]")
            } else {
                format!(" [STALE: {age_disp} ago]")
            }
        } else {
            " [STALE]".to_string()
        }
    } else if snapshot.last_poll_error.is_some() {
        " [POLL ERR]".to_string()
    } else {
        String::new()
    };
    let ckpt_str = if snapshot.manual_checkpoint_armed {
        if inner.width >= 50 {
            " [CHECKPOINT ARMED]"
        } else {
            " [CKPT ARMED]"
        }
    } else {
        ""
    };
    let badge_chars =
        zone_str.chars().count() + stale_str.chars().count() + ckpt_str.chars().count();
    let repo_budget = (inner.width as usize).saturating_sub(badge_chars + 1);
    let repo_raw = snapshot.repo_root.display().to_string();
    let repo_disp = truncate_left(&repo_raw, repo_budget);
    let used = repo_disp.chars().count() + badge_chars;
    let spacer_len = (inner.width as usize).saturating_sub(used);

    let zone_style = Style::default()
        .fg(zone_color(snapshot.zone))
        .add_modifier(Modifier::BOLD);
    let stale_style = if snapshot.consecutive_poll_errors >= 3 {
        Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
    } else {
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD)
    };

    let mut line1_spans = vec![
        Span::styled(repo_disp, Style::default().add_modifier(Modifier::BOLD)),
        Span::raw(" ".repeat(spacer_len)),
        Span::styled(zone_str, zone_style),
    ];
    if !stale_str.is_empty() {
        line1_spans.push(Span::styled(stale_str, stale_style));
    }
    if !ckpt_str.is_empty() {
        line1_spans.push(Span::styled(
            ckpt_str,
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ));
    }

    let mut lines = vec![Line::from(line1_spans)];

    if inner.height >= 2 {
        let conv = snapshot
            .active_conversation_id
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or("-");
        let poll_status = match (snapshot.last_poll_at, &snapshot.last_poll_error) {
            (Some(polled), Some(err)) => {
                let age = (now - polled).num_seconds().max(0) as u64;
                format!(
                    "STALE({} ago) err:{}",
                    format_stale_age(age),
                    truncate_right(err, 12)
                )
            }
            (None, Some(err)) => format!("err:{}", truncate_right(err, 12)),
            (Some(polled), None) => {
                let age = (now - polled).num_seconds().max(0) as u64;
                if is_stale {
                    format!("STALE({} ago)", format_stale_age(age))
                } else {
                    format!("{} ago", format_duration_compact(age))
                }
            }
            (None, None) => "pending".to_string(),
        };
        let meta_line = if is_stale || snapshot.last_poll_error.is_some() {
            format!(
                "poll:{} | conv:{} | {} ({})",
                poll_status,
                truncate_right(conv, 14),
                snapshot.active_model,
                snapshot.active_group
            )
        } else {
            format!(
                "conv:{} | {} ({}) | poll:{}",
                truncate_right(conv, 14),
                snapshot.active_model,
                snapshot.active_group,
                poll_status
            )
        };
        lines.push(Line::from(Span::styled(
            truncate_right(&meta_line, inner.width as usize),
            Style::default().fg(Color::Gray),
        )));
    }

    if inner.height >= 3 {
        let vel_val = snapshot.effective_burn_rate_pct_per_hr();
        let vel_tok = match vel_val {
            Some(v) => format!("vel:{v:.1}%/h"),
            None => "vel:--%/h".to_string(),
        };
        let cap = snapshot.burn_rate_cap_pct_per_hr;
        let cap_tok = format!("cap:{}/h", format_pct_compact(cap));
        let eff_red = snapshot.effective_dynamic_red_pct();
        let red_tok = format!("red:{}", format_pct_compact(eff_red));
        let wk_delta_disp = snapshot
            .session_weekly_delta_pct
            .map(format_pct_compact)
            .unwrap_or_else(|| "--".to_string());
        let wk_tok = format!(
            "wk:{}/{}",
            wk_delta_disp,
            format_pct_compact(snapshot.max_session_weekly_pct)
        );
        let turn_tok = snapshot
            .last_turn_delta_pct
            .map(|d| format!(" turn:{}", format_pct_compact(d)))
            .unwrap_or_default();

        let core_line = format!("{vel_tok} {cap_tok} {red_tok} {wk_tok}");
        let width = inner.width as usize;
        if core_line.chars().count() > width {
            lines.push(Line::from(Span::styled(
                truncate_right(&core_line, width),
                Style::default().fg(Color::Gray),
            )));
        } else {
            let vel_style = match vel_val {
                Some(v) if v + crate::telemetry::PCT_COMPARE_EPSILON >= cap => {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                }
                Some(v) if v >= 0.8 * cap => Style::default().fg(Color::Yellow),
                _ => Style::default().fg(Color::Gray),
            };
            let cap_style = if cap < 75.0 {
                Style::default().fg(Color::Cyan)
            } else {
                Style::default().fg(Color::Gray)
            };
            let red_style = if eff_red > snapshot.red_threshold * 100.0 + 0.05 {
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(Color::Gray)
            };
            let wk_style = match snapshot.session_weekly_delta_pct {
                Some(d)
                    if d + crate::telemetry::PCT_COMPARE_EPSILON
                        >= snapshot.max_session_weekly_pct =>
                {
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD)
                }
                Some(d) if d >= 0.8 * snapshot.max_session_weekly_pct => {
                    Style::default().fg(Color::Yellow)
                }
                _ => Style::default().fg(Color::Gray),
            };

            let mut spans = vec![
                Span::styled(vel_tok, vel_style),
                Span::raw(" "),
                Span::styled(cap_tok, cap_style),
                Span::raw(" "),
                Span::styled(red_tok, red_style),
                Span::raw(" "),
                Span::styled(wk_tok, wk_style),
            ];
            let mut used_width = core_line.chars().count();
            if !turn_tok.is_empty() && used_width + turn_tok.chars().count() <= width {
                spans.push(Span::styled(
                    turn_tok.clone(),
                    Style::default().fg(Color::Gray),
                ));
                used_width += turn_tok.chars().count();
            }
            if let Some(ref pace) = snapshot.pace_summary {
                let pace_tok = format!(" {pace}");
                if used_width + pace_tok.chars().count() <= width {
                    spans.push(Span::styled(
                        pace_tok.clone(),
                        Style::default().fg(Color::Cyan),
                    ));
                    used_width += pace_tok.chars().count();
                }
            }
            if let Some(rem) = snapshot.cache_warm_remaining_secs {
                let cache_tok = format!(" cache:{rem}s");
                if used_width + cache_tok.chars().count() <= width {
                    let style = if rem <= 60 {
                        Style::default().fg(Color::Yellow)
                    } else {
                        Style::default().fg(Color::Cyan)
                    };
                    spans.push(Span::styled(cache_tok.clone(), style));
                    used_width += cache_tok.chars().count();
                }
            }
            if let Some(bytes) = snapshot.transcript_bytes {
                let ctx_tok = format!(" ctx:{}KB", bytes / 1024);
                if used_width + ctx_tok.chars().count() <= width {
                    spans.push(Span::styled(ctx_tok, Style::default().fg(Color::Gray)));
                }
            }
            lines.push(Line::from(spans));
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_gauges(frame: &mut Frame, area: Rect, snapshot: &WatcherSnapshot, now: DateTime<Utc>) {
    if area.height >= 4 {
        let block = Block::bordered().title("Quota");
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(inner);
        render_bucket_row(
            frame,
            rows[0],
            "5h",
            snapshot.bucket_5h.as_ref(),
            snapshot,
            now,
        );
        if inner.height >= 2 {
            render_bucket_row(
                frame,
                rows[1],
                "wk",
                snapshot.bucket_weekly.as_ref(),
                snapshot,
                now,
            );
        }
    } else {
        let rows = Layout::vertical([Constraint::Length(1), Constraint::Length(1)]).split(area);
        render_bucket_row(
            frame,
            rows[0],
            "5h",
            snapshot.bucket_5h.as_ref(),
            snapshot,
            now,
        );
        if area.height >= 2 {
            render_bucket_row(
                frame,
                rows[1],
                "wk",
                snapshot.bucket_weekly.as_ref(),
                snapshot,
                now,
            );
        }
    }
}

fn render_events(frame: &mut Frame, area: Rect, snapshot: &WatcherSnapshot) {
    let title = truncate_right(
        &format!(
            "Events ({}) - {}",
            snapshot.recent_events.len(),
            snapshot.state_summary
        ),
        area.width.saturating_sub(2) as usize,
    );
    let block = Block::bordered().title(title);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let max_rows = inner.height as usize;
    let total = snapshot.recent_events.len();
    let skip = total.saturating_sub(max_rows);

    let items: Vec<ListItem> = snapshot
        .recent_events
        .iter()
        .skip(skip)
        .map(|ev| {
            let color = match ev.kind {
                TelemetryEventKind::QuotaError | TelemetryEventKind::Terminate => Color::Red,
                TelemetryEventKind::InjectYellow
                | TelemetryEventKind::CompactAdvisory
                | TelemetryEventKind::ModelSwitch => Color::Yellow,
                TelemetryEventKind::InjectRed | TelemetryEventKind::ManualCheckpoint => {
                    Color::Magenta
                }
                TelemetryEventKind::TimerScheduled
                | TelemetryEventKind::NotifySent
                | TelemetryEventKind::CacheHeartbeat => Color::Cyan,
                TelemetryEventKind::QuotaPoll => Color::Green,
                _ => Color::White,
            };
            let line = format!(
                "{} {:8} {}",
                ev.timestamp.format("%H:%M:%S"),
                ev.kind,
                ev.summary
            );
            let clipped = truncate_right(&line, inner.width as usize);
            ListItem::new(Line::from(Span::styled(
                clipped,
                Style::default().fg(color),
            )))
        })
        .collect();

    frame.render_widget(List::new(items), inner);
}

fn render_footer(frame: &mut Frame, area: Rect, snapshot: &WatcherSnapshot) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let text = if area.width >= 46 {
        "[c] Checkpoint  [p] Poll  [q/Ctrl-C] Detach"
    } else {
        "[c]Ckpt [p]Poll [q/Ctrl-C]Detach"
    };
    let style = if snapshot.manual_checkpoint_armed {
        Style::default().fg(Color::Magenta)
    } else {
        Style::default().fg(Color::DarkGray)
    };
    frame.render_widget(
        Paragraph::new(truncate_right(text, area.width as usize)).style(style),
        area,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    use chrono::Duration as ChronoDuration;
    use ratatui::backend::TestBackend;

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    fn sample_snapshot(zone: QuotaZone, rem_5h: f64, burn: Option<f64>) -> WatcherSnapshot {
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let reset_5h = now + ChronoDuration::minutes(125);
        let reset_wk = now + ChronoDuration::hours(48);
        let eta_5h = crate::telemetry::eta_to_red_secs(rem_5h, 0.08, burn);

        let mut snap = WatcherSnapshot::initial(
            PathBuf::from("/home/dev/projects/very-deep/workspace/repo_a"),
            "gemini-4-neon-medium".to_string(),
            "Gemini Models".to_string(),
            0.20,
            0.08,
            2,
        );
        snap.active_conversation_id = Some("conv-tui-42".to_string());
        snap.zone = Some(zone);
        snap.last_poll_at = Some(now - ChronoDuration::seconds(12));
        snap.bucket_5h = Some(BucketSnapshot {
            id: "gemini-5h".to_string(),
            name: "Five Hour".to_string(),
            window: "5h".to_string(),
            remaining_fraction: rem_5h,
            reset_time: reset_5h.to_rfc3339(),
            parsed_reset_time: Some(reset_5h),
            burn_pct_per_min: burn,
            eta_to_red_secs: eta_5h,
        });
        snap.bucket_weekly = Some(BucketSnapshot {
            id: "gemini-weekly".to_string(),
            name: "Weekly".to_string(),
            window: "weekly".to_string(),
            remaining_fraction: 0.85,
            reset_time: reset_wk.to_rfc3339(),
            parsed_reset_time: Some(reset_wk),
            burn_pct_per_min: Some(0.10),
            eta_to_red_secs: Some(46200),
        });
        snap.state_summary = format!("{:?} zone", zone);
        snap.recent_events = vec![
            TelemetryEvent {
                seq: 1,
                timestamp: now,
                kind: TelemetryEventKind::WatcherStarted,
                summary: "watching repo_a".to_string(),
            },
            TelemetryEvent {
                seq: 2,
                timestamp: now,
                kind: TelemetryEventKind::PostToolUse,
                summary: "conv=conv-tui-42 tool=cargo_test status=ok".to_string(),
            },
        ];
        snap
    }

    #[test]
    fn test_backend_renders_60x18_green_yellow_red_and_checkpoint_badge() {
        let mut terminal = Terminal::new(TestBackend::new(60, 18)).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // GREEN with burn rate + ETA
        let green = sample_snapshot(QuotaZone::Green, 0.72, Some(1.60));
        terminal
            .draw(|f| render_ui_at(f, &green, now))
            .expect("green draw");
        let g_txt = buffer_text(&terminal);
        assert!(g_txt.contains("repo_a"), "missing repo_a:\n{g_txt}");
        assert!(g_txt.contains("GREEN"), "missing GREEN:\n{g_txt}");
        assert!(g_txt.contains("5h"), "missing 5h:\n{g_txt}");
        assert!(g_txt.contains("72.0%"), "missing 72.0%:\n{g_txt}");
        assert!(g_txt.contains("1.60%/m"), "missing burn rate:\n{g_txt}");
        assert!(g_txt.contains("eta:40m"), "missing eta:\n{g_txt}");
        assert!(g_txt.contains("cargo_test"), "missing tool event:\n{g_txt}");
        assert!(g_txt.contains("[c] Checkpoint"), "missing footer:\n{g_txt}");

        // YELLOW + Manual Checkpoint Armed
        let mut yellow = sample_snapshot(QuotaZone::Yellow, 0.16, Some(0.80));
        yellow.manual_checkpoint_armed = true;
        terminal
            .draw(|f| render_ui_at(f, &yellow, now))
            .expect("yellow draw");
        let y_txt = buffer_text(&terminal);
        assert!(y_txt.contains("YELLOW"), "missing YELLOW:\n{y_txt}");
        assert!(
            y_txt.contains("[CHECKPOINT ARMED]"),
            "missing armed badge:\n{y_txt}"
        );

        // RED
        let red = sample_snapshot(QuotaZone::Red, 0.04, Some(1.00));
        terminal
            .draw(|f| render_ui_at(f, &red, now))
            .expect("red draw");
        let r_txt = buffer_text(&terminal);
        assert!(r_txt.contains("RED"), "missing RED:\n{r_txt}");
        assert!(r_txt.contains("eta:NOW"), "missing eta:NOW:\n{r_txt}");
    }

    #[test]
    fn test_backend_renders_tiny_40x12_and_scrolls_to_newest_events() {
        let mut terminal = Terminal::new(TestBackend::new(40, 12)).unwrap();
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut snap = sample_snapshot(QuotaZone::Green, 0.65, None);
        snap.recent_events = (1..=30)
            .map(|i| TelemetryEvent {
                seq: i,
                timestamp: now,
                kind: TelemetryEventKind::PostToolUse,
                summary: format!("tool_{i}"),
            })
            .collect();

        terminal
            .draw(|f| render_ui_at(f, &snap, now))
            .expect("40x12 draw");
        let txt = buffer_text(&terminal);
        assert!(txt.contains("GREEN"), "missing GREEN in 40x12:\n{txt}");
        assert!(
            txt.contains("tool_30"),
            "newest event must be visible at bottom:\n{txt}"
        );
        assert!(
            !txt.contains("tool_1\n"),
            "oldest event should scroll off:\n{txt}"
        );
        assert!(txt.contains("[c]Ckpt"), "missing compact footer:\n{txt}");

        // Edge microscopic terminal (10x4) must not panic
        let mut micro = Terminal::new(TestBackend::new(10, 4)).unwrap();
        micro
            .draw(|f| render_ui_at(f, &snap, now))
            .expect("10x4 draw");
    }

    #[test]
    fn plain_formatter_emits_uppercase_zones_event_names_and_burn_eta() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let snap = sample_snapshot(QuotaZone::Yellow, 0.16, Some(0.80));

        let poll_ev = TelemetryEvent {
            seq: 1,
            timestamp: now,
            kind: TelemetryEventKind::QuotaPoll,
            summary: "Yellow 16.0% on gemini-5h burn=0.80%/min".to_string(),
        };
        let poll_line = format_plain_event_line(&poll_ev, &snap);
        assert!(poll_line.contains("YELLOW 16.0%"), "{poll_line}");
        assert!(poll_line.contains("burn=0.80%/min"), "{poll_line}");
        assert!(poll_line.contains("eta=10m"), "{poll_line}");

        let pre_ev = TelemetryEvent {
            seq: 2,
            timestamp: now,
            kind: TelemetryEventKind::PreInvocation,
            summary: "conv=c1 model=gemini-4-neon-medium".to_string(),
        };
        assert!(format_plain_event_line(&pre_ev, &snap).contains("[PreInvocation]"));

        let stop_ev = TelemetryEvent {
            seq: 3,
            timestamp: now,
            kind: TelemetryEventKind::Stop,
            summary: "conv=c1 reason=NO_TOOL_CALL".to_string(),
        };
        assert!(format_plain_event_line(&stop_ev, &snap).contains("[Stop]"));
    }

    #[test]
    fn test_backend_renders_stale_indicator_across_layouts() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);

        // Fresh snapshot (12s ago, no error) must NOT render [STALE:
        let fresh = sample_snapshot(QuotaZone::Green, 0.72, Some(1.60));
        let mut t_fresh = Terminal::new(TestBackend::new(80, 24)).unwrap();
        t_fresh
            .draw(|f| render_ui_at(f, &fresh, now))
            .expect("fresh draw");
        assert!(!buffer_text(&t_fresh).contains("[STALE:"));

        // Stale due to poll error after 5m across 80x24, 60x18, 40x12
        let mut stale_err = sample_snapshot(QuotaZone::Green, 0.72, Some(1.60));
        stale_err.last_poll_at = Some(now - ChronoDuration::minutes(5));
        stale_err.last_poll_error = Some("timeout".to_string());
        stale_err.consecutive_poll_errors = 3;
        stale_err.is_stale = true;

        for (w, h) in [(80, 24), (60, 18), (40, 12)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| render_ui_at(f, &stale_err, now))
                .expect("stale err draw");
            let txt = buffer_text(&terminal);
            assert!(
                txt.contains("[STALE: 5m ago]"),
                "missing [STALE: 5m ago] at {w}x{h}:\n{txt}"
            );
            assert!(txt.contains("GREEN"), "missing GREEN at {w}x{h}:\n{txt}");
            assert!(txt.contains("72.0%"), "missing 72.0% at {w}x{h}:\n{txt}");
        }

        // Render-time drift detection even without an error or updated is_stale flag
        let mut stale_drift = sample_snapshot(QuotaZone::Green, 0.72, Some(1.60));
        stale_drift.last_poll_at = Some(now - ChronoDuration::minutes(10));
        stale_drift.last_poll_error = None;
        stale_drift.poll_secs = 30;
        stale_drift.is_stale = false;
        let mut t_drift = Terminal::new(TestBackend::new(60, 18)).unwrap();
        t_drift
            .draw(|f| render_ui_at(f, &stale_drift, now))
            .expect("stale drift draw");
        assert!(
            buffer_text(&t_drift).contains("[STALE: 10m ago]"),
            "missing drift [STALE: 10m ago]"
        );

        // 40x12 with stale + manual checkpoint armed fits cleanly without panic
        let mut stale_ckpt = stale_err.clone();
        stale_ckpt.manual_checkpoint_armed = true;
        let mut t_tiny = Terminal::new(TestBackend::new(40, 12)).unwrap();
        t_tiny
            .draw(|f| render_ui_at(f, &stale_ckpt, now))
            .expect("stale ckpt tiny draw");
        let tiny_txt = buffer_text(&t_tiny);
        assert!(tiny_txt.contains("[CKPT ARMED]"), "{tiny_txt}");
        assert!(tiny_txt.contains("[STALE:"), "{tiny_txt}");
    }

    #[test]
    fn test_backend_renders_burn_velocity_cap_dynamic_red_and_weekly_at_60x18_and_80x24() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut snap = sample_snapshot(QuotaZone::Green, 0.79, Some(1.60));
        snap.active_model = "gemini-4-carbon-high".to_string();
        snap.burn_rate_pct_per_hr = Some(96.0);
        snap.burn_rate_cap_pct_per_hr = 45.0;
        snap.dynamic_red_pct = 15.0;
        snap.last_turn_delta_pct = Some(6.0);
        snap.session_weekly_delta_pct = Some(4.0);
        snap.max_session_weekly_pct = 15.0;

        for (w, h) in [(60, 18), (80, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| render_ui_at(f, &snap, now))
                .expect("r2 draw");
            let txt = buffer_text(&terminal);
            assert!(
                txt.contains("vel:96.0%/h"),
                "missing vel at {w}x{h}:\n{txt}"
            );
            assert!(txt.contains("cap:45%/h"), "missing cap at {w}x{h}:\n{txt}");
            assert!(txt.contains("red:15%"), "missing red at {w}x{h}:\n{txt}");
            assert!(txt.contains("wk:4%/15%"), "missing wk at {w}x{h}:\n{txt}");
        }

        let poll_ev = TelemetryEvent {
            seq: 1,
            timestamp: now,
            kind: TelemetryEventKind::QuotaPoll,
            summary: "Yellow 16.0% on gemini-5h burn=0.80%/min".to_string(),
        };
        let plain = format_plain_event_line(&poll_ev, &snap);
        assert!(plain.contains("burn=0.80%/min"), "{plain}");
        assert!(plain.contains("vel=96.0%/h"), "{plain}");
        assert!(plain.contains("cap=45%/h"), "{plain}");
        assert!(plain.contains("red=15%"), "{plain}");
        assert!(plain.contains("wk=4%/15%"), "{plain}");
    }
}
