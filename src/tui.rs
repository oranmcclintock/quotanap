use std::io::{self, IsTerminal, Write};
use std::panic;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::{Duration, Instant};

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
use ratatui::symbols;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
    Block, BorderType, Clear, LineGauge, List, ListItem, Paragraph, Scrollbar,
    ScrollbarOrientation, ScrollbarState, Sparkline,
};
use tokio::sync::mpsc;

use crate::ipc::ControlAction;
use crate::quota::QuotaZone;
use crate::telemetry::{BucketSnapshot, TelemetryEvent, TelemetryEventKind, WatcherSnapshot};
use crate::watcher::WatcherHandle;

const TOAST_TTL: Duration = Duration::from_secs(3);
const CONTEXT_BUDGET_BYTES: u64 = 500 * 1024;
const CACHE_TTL_SECS: i64 = 300;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeKind {
    #[default]
    CatppuccinMocha,
    TokyoNight,
    GruvboxDark,
    TerminalDefault,
}

impl ThemeKind {
    pub const ALL: [Self; 4] = [
        Self::CatppuccinMocha,
        Self::TokyoNight,
        Self::GruvboxDark,
        Self::TerminalDefault,
    ];

    pub fn next(self) -> Self {
        match self {
            Self::CatppuccinMocha => Self::TokyoNight,
            Self::TokyoNight => Self::GruvboxDark,
            Self::GruvboxDark => Self::TerminalDefault,
            Self::TerminalDefault => Self::CatppuccinMocha,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::CatppuccinMocha => "Catppuccin Mocha",
            Self::TokyoNight => "Tokyo Night",
            Self::GruvboxDark => "Gruvbox Dark",
            Self::TerminalDefault => "Terminal Default",
        }
    }

    pub fn palette(self) -> ThemePalette {
        match self {
            Self::CatppuccinMocha => ThemePalette {
                bg: Color::Rgb(30, 30, 46),
                border: Color::Rgb(88, 91, 112),
                border_focus: Color::Rgb(137, 180, 250),
                text: Color::Rgb(205, 214, 244),
                muted: Color::Rgb(147, 153, 178),
                accent: Color::Rgb(203, 166, 247),
                cache_hot: Color::Rgb(148, 226, 213),
                ok: Color::Rgb(166, 227, 161),
                warn: Color::Rgb(249, 226, 175),
                danger: Color::Rgb(243, 139, 168),
            },
            Self::TokyoNight => ThemePalette {
                bg: Color::Rgb(26, 27, 38),
                border: Color::Rgb(65, 72, 104),
                border_focus: Color::Rgb(122, 162, 247),
                text: Color::Rgb(192, 202, 245),
                muted: Color::Rgb(130, 137, 174),
                accent: Color::Rgb(187, 154, 247),
                cache_hot: Color::Rgb(115, 218, 202),
                ok: Color::Rgb(158, 206, 106),
                warn: Color::Rgb(224, 175, 104),
                danger: Color::Rgb(247, 118, 142),
            },
            Self::GruvboxDark => ThemePalette {
                bg: Color::Rgb(40, 40, 40),
                border: Color::Rgb(102, 92, 84),
                border_focus: Color::Rgb(250, 189, 47),
                text: Color::Rgb(235, 219, 178),
                muted: Color::Rgb(168, 153, 132),
                accent: Color::Rgb(211, 134, 155),
                cache_hot: Color::Rgb(142, 192, 124),
                ok: Color::Rgb(184, 187, 38),
                warn: Color::Rgb(250, 189, 47),
                danger: Color::Rgb(251, 73, 52),
            },
            Self::TerminalDefault => ThemePalette {
                bg: Color::Reset,
                border: Color::DarkGray,
                border_focus: Color::Cyan,
                text: Color::Reset,
                muted: Color::Gray,
                accent: Color::Magenta,
                cache_hot: Color::Cyan,
                ok: Color::Green,
                warn: Color::Yellow,
                danger: Color::Red,
            },
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThemePalette {
    pub bg: Color,
    pub border: Color,
    pub border_focus: Color,
    pub text: Color,
    pub muted: Color,
    pub accent: Color,
    pub cache_hot: Color,
    pub ok: Color,
    pub warn: Color,
    pub danger: Color,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ActiveView {
    #[default]
    Overview,
    Sprint,
    Events,
}

impl ActiveView {
    pub const ALL: [Self; 3] = [Self::Overview, Self::Sprint, Self::Events];

    pub fn next(self) -> Self {
        match self {
            Self::Overview => Self::Sprint,
            Self::Sprint => Self::Events,
            Self::Events => Self::Overview,
        }
    }

    pub fn prev(self) -> Self {
        match self {
            Self::Overview => Self::Events,
            Self::Sprint => Self::Overview,
            Self::Events => Self::Sprint,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum EventFilter {
    #[default]
    All,
    Warn,
    Checkpoint,
    Poll,
}

impl EventFilter {
    pub fn next(self) -> Self {
        match self {
            Self::All => Self::Warn,
            Self::Warn => Self::Checkpoint,
            Self::Checkpoint => Self::Poll,
            Self::Poll => Self::All,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "ALL",
            Self::Warn => "WARN",
            Self::Checkpoint => "CHKPT",
            Self::Poll => "POLL",
        }
    }

    pub fn matches(self, kind: TelemetryEventKind) -> bool {
        match self {
            Self::All => true,
            Self::Warn => matches!(
                kind,
                TelemetryEventKind::QuotaError
                    | TelemetryEventKind::InjectYellow
                    | TelemetryEventKind::InjectRed
                    | TelemetryEventKind::Terminate
                    | TelemetryEventKind::CompactAdvisory
                    | TelemetryEventKind::ModelSwitch
            ),
            Self::Checkpoint => matches!(
                kind,
                TelemetryEventKind::ManualCheckpoint
                    | TelemetryEventKind::HandoffSynthesized
                    | TelemetryEventKind::TimerScheduled
                    | TelemetryEventKind::NotifySent
                    | TelemetryEventKind::Stop
            ),
            Self::Poll => matches!(
                kind,
                TelemetryEventKind::QuotaPoll
                    | TelemetryEventKind::QuotaError
                    | TelemetryEventKind::CacheHeartbeat
            ),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TuiAppState {
    pub theme: ThemeKind,
    pub view: ActiveView,
    pub filter: EventFilter,
    pub show_help: bool,
    pub scroll_offset: usize,
    pub toast: Option<(String, Instant)>,
    pub tick: u64,
}

impl TuiAppState {
    pub fn set_toast(&mut self, msg: impl Into<String>) {
        self.toast = Some((msg.into(), Instant::now()));
    }

    pub fn active_toast(&self) -> Option<&str> {
        self.toast.as_ref().and_then(|(msg, ts)| {
            if ts.elapsed() < TOAST_TTL {
                Some(msg.as_str())
            } else {
                None
            }
        })
    }

    pub fn prune_expired_toast(&mut self) {
        if self
            .toast
            .as_ref()
            .is_some_and(|(_, ts)| ts.elapsed() >= TOAST_TTL)
        {
            self.toast = None;
        }
    }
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
        let state = TuiAppState::default();
        self.draw_with_state(snapshot, &state)
    }

    pub fn draw_with_state(
        &mut self,
        snapshot: &WatcherSnapshot,
        state: &TuiAppState,
    ) -> Result<()> {
        self.terminal
            .draw(|frame| render_ui_with_state(frame, snapshot, state))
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
    ForceDetach,
    ToggleHelp,
    CloseModal,
    CycleTheme,
    NextView,
    PrevView,
    SelectView(ActiveView),
    CycleFilter,
    ScrollUp,
    ScrollDown,
    ScrollBottom,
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
    let mut rx = handle.subscribe();
    let mut last_seq = 0u64;
    let initial = rx.borrow().clone();
    let target_label = if initial.global_mode {
        "GLOBAL".to_string()
    } else {
        handle.repo_root.display().to_string()
    };
    println!(
        "[quotanap] watching {} (socket={})",
        target_label,
        handle.socket_path.display()
    );
    let _ = io::stdout().flush();

    flush_plain_events(&initial, &mut last_seq);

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
    let mut state = TuiAppState::default();
    {
        let snap = rx.borrow().clone();
        guard.draw_with_state(&snap, &state)?;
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
                        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
                        let mapped = match key.code {
                            KeyCode::Char('c') if ctrl => Some(UiEvent::ForceDetach),
                            KeyCode::Char('c' | 'C') if !ctrl => Some(UiEvent::Checkpoint),
                            KeyCode::Char('p' | 'P') if !ctrl => Some(UiEvent::Poll),
                            KeyCode::Char('q' | 'Q') if !ctrl => Some(UiEvent::Detach),
                            KeyCode::Char('?') => Some(UiEvent::ToggleHelp),
                            KeyCode::Esc => Some(UiEvent::CloseModal),
                            KeyCode::Char('t' | 'T') if !ctrl => Some(UiEvent::CycleTheme),
                            KeyCode::Tab => Some(UiEvent::NextView),
                            KeyCode::BackTab => Some(UiEvent::PrevView),
                            KeyCode::Char('1') => Some(UiEvent::SelectView(ActiveView::Overview)),
                            KeyCode::Char('2') => Some(UiEvent::SelectView(ActiveView::Sprint)),
                            KeyCode::Char('3') => Some(UiEvent::SelectView(ActiveView::Events)),
                            KeyCode::Char('f' | 'F') if !ctrl => Some(UiEvent::CycleFilter),
                            KeyCode::Char('k') | KeyCode::Up => Some(UiEvent::ScrollUp),
                            KeyCode::Char('j') | KeyCode::Down => Some(UiEvent::ScrollDown),
                            KeyCode::Char('G') => Some(UiEvent::ScrollBottom),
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
                state.prune_expired_toast();
                let snap = rx.borrow().clone();
                if let Err(err) = guard.draw_with_state(&snap, &state) {
                    break Err(err);
                }
            }
            maybe_ui = ui_rx.recv() => {
                let mut should_redraw = true;
                match maybe_ui {
                    Some(UiEvent::ForceDetach) | None => {
                        break Ok(());
                    }
                    Some(UiEvent::Detach) => {
                        if state.show_help {
                            state.show_help = false;
                        } else {
                            break Ok(());
                        }
                    }
                    Some(UiEvent::CloseModal) => {
                        if state.show_help {
                            state.show_help = false;
                        } else {
                            should_redraw = false;
                        }
                    }
                    Some(UiEvent::ToggleHelp) => {
                        state.show_help = !state.show_help;
                    }
                    Some(UiEvent::CycleTheme) => {
                        state.theme = state.theme.next();
                        state.set_toast(format!("Theme: {}", state.theme.label()));
                    }
                    Some(UiEvent::NextView) => {
                        state.view = state.view.next();
                    }
                    Some(UiEvent::PrevView) => {
                        state.view = state.view.prev();
                    }
                    Some(UiEvent::SelectView(v)) => {
                        state.view = v;
                    }
                    Some(UiEvent::CycleFilter) => {
                        state.filter = state.filter.next();
                        state.scroll_offset = 0;
                        state.set_toast(format!("Filter: {}", state.filter.label()));
                    }
                    Some(UiEvent::ScrollUp) => {
                        state.scroll_offset = state.scroll_offset.saturating_add(1);
                    }
                    Some(UiEvent::ScrollDown) => {
                        state.scroll_offset = state.scroll_offset.saturating_sub(1);
                    }
                    Some(UiEvent::ScrollBottom) => {
                        state.scroll_offset = 0;
                    }
                    Some(UiEvent::Checkpoint) => {
                        if !rx.borrow().manual_checkpoint_armed {
                            let _ = handle.send_control(ControlAction::Checkpoint);
                            state.set_toast("Checkpoint armed");
                        } else {
                            state.set_toast("Checkpoint already armed");
                        }
                    }
                    Some(UiEvent::Poll) => {
                        let _ = handle.send_control(ControlAction::Poll);
                        state.set_toast("Quota poll triggered");
                    }
                    Some(UiEvent::Resize) => {}
                }
                if should_redraw {
                    state.prune_expired_toast();
                    let snap = rx.borrow().clone();
                    if let Err(err) = guard.draw_with_state(&snap, &state) {
                        break Err(err);
                    }
                }
            }
            _ = tick.tick() => {
                state.tick = state.tick.wrapping_add(1);
                state.prune_expired_toast();
                let snap = rx.borrow().clone();
                if let Err(err) = guard.draw_with_state(&snap, &state) {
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

fn zone_palette_color(zone: Option<QuotaZone>, p: &ThemePalette) -> Color {
    match zone {
        Some(QuotaZone::Green) => p.ok,
        Some(QuotaZone::Yellow) => p.warn,
        Some(QuotaZone::Red) => p.danger,
        None => p.cache_hot,
    }
}

fn zone_glyph(zone: Option<QuotaZone>) -> &'static str {
    match zone {
        Some(QuotaZone::Green) => "●",
        Some(QuotaZone::Yellow) => "▲",
        Some(QuotaZone::Red) => "◆",
        None => "○",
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
    p: &ThemePalette,
) -> Color {
    let Some(b) = bucket else {
        return p.muted;
    };
    if b.remaining_fraction < red_threshold {
        p.danger
    } else if b.remaining_fraction <= yellow_threshold {
        p.warn
    } else {
        p.ok
    }
}

fn format_cache_bar(rem_secs: Option<i64>, p: &ThemePalette) -> (String, Color) {
    match rem_secs {
        Some(rem) if rem > 0 => {
            let clamped = rem.clamp(0, CACHE_TTL_SECS);
            let filled =
                ((clamped * 10 + CACHE_TTL_SECS - 1) / CACHE_TTL_SECS).clamp(0, 10) as usize;
            let empty = 10usize.saturating_sub(filled);
            let mins = clamped / 60;
            let secs = clamped % 60;
            let bar = format!(
                "[{}{}] {:02}:{:02}",
                "█".repeat(filled),
                "░".repeat(empty),
                mins,
                secs
            );
            let color = if clamped > 120 {
                p.cache_hot
            } else if clamped >= 60 {
                p.warn
            } else {
                p.danger
            };
            (bar, color)
        }
        Some(_) => ("COLD".to_string(), p.danger),
        None => ("CACHE --".to_string(), p.muted),
    }
}

fn format_stale_badge(snapshot: &WatcherSnapshot, now: DateTime<Utc>, compact: bool) -> String {
    if snapshot.is_stale_at(now) {
        if let Some(polled) = snapshot.last_poll_at {
            let age = (now - polled).num_seconds().max(0) as u64;
            let age_disp = format_stale_age(age);
            if compact {
                format!("[STALE:{age_disp}]")
            } else {
                format!("[STALE: {age_disp} ago]")
            }
        } else {
            "[STALE]".to_string()
        }
    } else if snapshot.last_poll_error.is_some() {
        "[POLL ERR]".to_string()
    } else {
        String::new()
    }
}

fn format_poll_status(snapshot: &WatcherSnapshot, now: DateTime<Utc>) -> String {
    let is_stale = snapshot.is_stale_at(now);
    match (snapshot.last_poll_at, &snapshot.last_poll_error) {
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
    }
}

fn format_repo_header(snapshot: &WatcherSnapshot) -> String {
    if snapshot.global_mode {
        format!("GLOBAL ({} repos)", snapshot.active_repos_count)
    } else {
        snapshot.repo_root.display().to_string()
    }
}

fn format_velocity_metrics_line(snapshot: &WatcherSnapshot) -> String {
    let vel_tok = match snapshot.effective_burn_rate_pct_per_hr() {
        Some(v) => format!("vel:{v:.1}%/h"),
        None => "vel:--%/h".to_string(),
    };
    let cap_tok = format!(
        "cap:{}/h",
        format_pct_compact(snapshot.burn_rate_cap_pct_per_hr)
    );
    let red_tok = format!(
        "red:{}",
        format_pct_compact(snapshot.effective_dynamic_red_pct())
    );
    let wk_delta_disp = snapshot
        .session_weekly_delta_pct
        .map(format_pct_compact)
        .unwrap_or_else(|| "--".to_string());
    let wk_tok = format!(
        "wk:{}/{}",
        wk_delta_disp,
        format_pct_compact(snapshot.max_session_weekly_pct)
    );
    format!("{vel_tok} {cap_tok} {red_tok} {wk_tok}")
}

/// Renders the complete `quotanap` interactive TUI for the given `WatcherSnapshot`.
/// Safe at `120x36`, `80x24`, `60x18`, `50x12`, `40x12`, and smaller edge dimensions without panicking.
pub fn render_ui(frame: &mut Frame, snapshot: &WatcherSnapshot) {
    render_ui_with_state(frame, snapshot, &TuiAppState::default());
}

pub fn render_ui_with_state(frame: &mut Frame, snapshot: &WatcherSnapshot, state: &TuiAppState) {
    render_ui_with_state_at(frame, snapshot, state, Utc::now());
}

#[cfg(test)]
fn render_ui_at(frame: &mut Frame, snapshot: &WatcherSnapshot, now: DateTime<Utc>) {
    render_ui_with_state_at(frame, snapshot, &TuiAppState::default(), now);
}

fn render_ui_with_state_at(
    frame: &mut Frame,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    now: DateTime<Utc>,
) {
    let area = frame.area();
    if area.width == 0 || area.height == 0 {
        return;
    }

    let palette = state.theme.palette();
    if palette.bg != Color::Reset {
        frame.render_widget(
            Block::default().style(Style::default().bg(palette.bg)),
            area,
        );
    }

    // Tiny terminal mode: width < 60 || height < 14
    if area.width < 60 || area.height < 14 {
        render_tiny_layout(frame, area, snapshot, state, &palette, now);
        if state.show_help && area.width >= 20 && area.height >= 8 {
            render_help_modal(frame, area, state, &palette);
        }
        return;
    }

    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(5),
        Constraint::Length(1),
    ])
    .split(area);

    render_top_status_strip(frame, chunks[0], snapshot, state, &palette, now);

    match state.view {
        ActiveView::Overview => {
            render_overview_body(frame, chunks[1], snapshot, state, &palette, now);
        }
        ActiveView::Sprint => {
            render_sprint_view(frame, chunks[1], snapshot, &palette, now);
        }
        ActiveView::Events => {
            render_events_panel(frame, chunks[1], snapshot, state, &palette, true);
        }
    }

    render_footer(frame, chunks[2], snapshot, state, &palette);

    if state.show_help {
        render_help_modal(frame, area, state, &palette);
    }
}

fn render_tiny_layout(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let z_label = zone_label(snapshot.zone);
    let b5 = snapshot
        .bucket_5h
        .as_ref()
        .map(|b| format!("{:.1}%", b.remaining_fraction * 100.0))
        .unwrap_or_else(|| "--%".to_string());
    let bwk = snapshot
        .bucket_weekly
        .as_ref()
        .map(|b| format!("{:.1}%", b.remaining_fraction * 100.0))
        .unwrap_or_else(|| "--%".to_string());
    let (cache_str, cache_color) = format_cache_bar(snapshot.cache_warm_remaining_secs, p);

    if area.height < 6 || area.width < 16 {
        let minimal = truncate_right(
            &format!("{} | 5h:{b5} | Wk:{bwk} | [q] Detach", z_label),
            area.width as usize,
        );
        frame.render_widget(
            Paragraph::new(minimal).style(Style::default().fg(p.text)),
            area,
        );
        return;
    }

    let chunks = Layout::vertical([
        Constraint::Length(3),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(area);

    let compact_stale = snapshot.manual_checkpoint_armed && area.width < 46;
    let stale_badge = format_stale_badge(snapshot, now, compact_stale);
    let ckpt_badge = if snapshot.manual_checkpoint_armed {
        "[CKPT ARMED]"
    } else {
        ""
    };

    let mut line1 = vec![
        Span::styled(
            format!("{} {z_label}", zone_glyph(snapshot.zone)),
            Style::default()
                .fg(zone_palette_color(snapshot.zone, p))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(" | ", Style::default().fg(p.muted)),
        Span::styled(format!("5h:{b5}"), Style::default().fg(p.text)),
        Span::styled(" | ", Style::default().fg(p.muted)),
        Span::styled(format!("Wk:{bwk}"), Style::default().fg(p.text)),
    ];
    if area.width >= 44 {
        line1.push(Span::styled(" | ", Style::default().fg(p.muted)));
        line1.push(Span::styled(cache_str, Style::default().fg(cache_color)));
    }

    let mut status_lines = vec![Line::from(line1)];
    if !stale_badge.is_empty() || !ckpt_badge.is_empty() {
        let mut badge_spans = Vec::new();
        if !stale_badge.is_empty() {
            badge_spans.push(Span::styled(
                stale_badge,
                Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
            ));
        }
        if !ckpt_badge.is_empty() {
            if !badge_spans.is_empty() {
                badge_spans.push(Span::raw(" "));
            }
            badge_spans.push(Span::styled(
                ckpt_badge,
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ));
        }
        status_lines.push(Line::from(badge_spans));
    } else {
        let repo_disp = truncate_left(&format_repo_header(snapshot), area.width as usize);
        status_lines.push(Line::from(Span::styled(
            repo_disp,
            Style::default().fg(p.muted),
        )));
    }
    status_lines.push(Line::from(Span::styled(
        truncate_right(&format_velocity_metrics_line(snapshot), area.width as usize),
        Style::default().fg(p.muted),
    )));
    frame.render_widget(Paragraph::new(status_lines), chunks[0]);

    // Compact scrolling events
    let filtered: Vec<&TelemetryEvent> = snapshot
        .recent_events
        .iter()
        .filter(|ev| state.filter.matches(ev.kind))
        .collect();
    let max_rows = chunks[1].height as usize;
    let total = filtered.len();
    let max_scroll = total.saturating_sub(max_rows);
    let effective_scroll = state.scroll_offset.min(max_scroll);
    let end = total.saturating_sub(effective_scroll);
    let start = end.saturating_sub(max_rows);
    let items: Vec<ListItem> = filtered[start..end]
        .iter()
        .map(|ev| {
            let line = format!(
                "{} {:5} {}",
                ev.timestamp.format("%H:%M:%S"),
                ev.kind,
                ev.summary
            );
            ListItem::new(Line::from(Span::styled(
                truncate_right(&line, chunks[1].width as usize),
                Style::default().fg(event_kind_color(ev.kind, p)),
            )))
        })
        .collect();
    frame.render_widget(List::new(items), chunks[1]);

    // Compact footer
    let footer_text = "[c]Ckpt [p]Poll [t]Thm [q]Detach";
    frame.render_widget(
        Paragraph::new(truncate_right(footer_text, chunks[2].width as usize))
            .style(Style::default().fg(p.muted)),
        chunks[2],
    );
}

fn render_top_status_strip(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border_focus));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let z_color = zone_palette_color(snapshot.zone, p);
    let z_pill = format!(
        "{} {}",
        zone_glyph(snapshot.zone),
        zone_label(snapshot.zone)
    );
    let stale_badge = format_stale_badge(snapshot, now, inner.width < 70);
    let ckpt_badge = if snapshot.manual_checkpoint_armed {
        if inner.width >= 56 {
            "[CHECKPOINT ARMED]"
        } else {
            "[CKPT ARMED]"
        }
    } else {
        ""
    };
    let grace_badge = if snapshot.awaiting_handoff_stop {
        format!(
            "grace {}/{}",
            snapshot.active_red_hits, snapshot.red_grace_turns
        )
    } else {
        String::new()
    };

    let mut left_spans = vec![
        Span::styled(
            " QUOTANAP ",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ),
        Span::styled("│ ", Style::default().fg(p.border)),
        Span::styled(
            z_pill,
            Style::default().fg(z_color).add_modifier(Modifier::BOLD),
        ),
    ];

    if snapshot.global_mode {
        left_spans.push(Span::styled(" │ ", Style::default().fg(p.border)));
        left_spans.push(Span::styled(
            format_repo_header(snapshot),
            Style::default()
                .fg(p.cache_hot)
                .add_modifier(Modifier::BOLD),
        ));
    }

    if !stale_badge.is_empty() {
        left_spans.push(Span::raw(" "));
        let stale_style = if snapshot.consecutive_poll_errors >= 3 {
            Style::default().fg(p.danger).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.warn).add_modifier(Modifier::BOLD)
        };
        left_spans.push(Span::styled(stale_badge, stale_style));
    }
    if !ckpt_badge.is_empty() {
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            ckpt_badge,
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ));
    }
    if !grace_badge.is_empty() {
        left_spans.push(Span::raw(" "));
        left_spans.push(Span::styled(
            grace_badge,
            Style::default().fg(p.warn).add_modifier(Modifier::BOLD),
        ));
    }

    let (cache_text, cache_color) = format_cache_bar(snapshot.cache_warm_remaining_secs, p);
    let tabs_spans = build_view_tabs(state.view, p);

    let left_len: usize = left_spans.iter().map(|s| s.content.chars().count()).sum();
    let cache_len = cache_text.chars().count() + 3; // " │ " + cache
    let tabs_len: usize = tabs_spans.iter().map(|s| s.content.chars().count()).sum();
    let w = inner.width as usize;

    let mut all_spans = left_spans;
    if left_len + cache_len + tabs_len + 2 <= w {
        all_spans.push(Span::styled(" │ ", Style::default().fg(p.border)));
        all_spans.push(Span::styled(cache_text, Style::default().fg(cache_color)));
        let pad = w.saturating_sub(left_len + cache_len + tabs_len);
        all_spans.push(Span::raw(" ".repeat(pad)));
        all_spans.extend(tabs_spans);
    } else if left_len + tabs_len < w {
        let pad = w.saturating_sub(left_len + tabs_len);
        all_spans.push(Span::raw(" ".repeat(pad)));
        all_spans.extend(tabs_spans);
    }

    frame.render_widget(Paragraph::new(Line::from(all_spans)), inner);
}

fn build_view_tabs<'a>(active: ActiveView, p: &ThemePalette) -> Vec<Span<'a>> {
    let tabs = [
        (ActiveView::Overview, "[1] Overview"),
        (ActiveView::Sprint, "[2] Sprint"),
        (ActiveView::Events, "[3] Events"),
    ];
    let mut spans = Vec::with_capacity(5);
    for (idx, (view, label)) in tabs.into_iter().enumerate() {
        if idx > 0 {
            spans.push(Span::raw(" "));
        }
        let style = if view == active {
            Style::default()
                .fg(p.border_focus)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
        } else {
            Style::default().fg(p.muted)
        };
        spans.push(Span::styled(label, style));
    }
    spans
}

fn render_overview_body(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    if area.width >= 90 {
        let tele_h = if snapshot.breaker_reason.is_some() {
            11
        } else {
            10
        };
        let tele_h = tele_h.min(area.height.saturating_sub(5).max(6));
        let rows = Layout::vertical([Constraint::Length(tele_h), Constraint::Min(5)]).split(area);
        let cols = Layout::horizontal([Constraint::Percentage(58), Constraint::Percentage(42)])
            .split(rows[0]);

        render_quota_and_burn_card(frame, cols[0], snapshot, p, now);
        render_pace_and_context_card(frame, cols[1], snapshot, p, now);
        render_events_panel(frame, rows[1], snapshot, state, p, false);
    } else {
        // Stacked compact (< 90 cols)
        let tele_h = if area.height >= 16 { 8 } else { 7 };
        let tele_h = tele_h.min(area.height.saturating_sub(5).max(5));
        let rows = Layout::vertical([Constraint::Length(tele_h), Constraint::Min(5)]).split(area);
        render_compact_telemetry_card(frame, rows[0], snapshot, p, now);
        render_events_panel(frame, rows[1], snapshot, state, p, false);
    }
}

fn render_quota_and_burn_card(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border))
        .title(Span::styled(
            " Quota & Burn ",
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(1),
    ])
    .split(inner);

    render_line_gauge_row(
        frame,
        rows[0],
        "5h",
        snapshot.bucket_5h.as_ref(),
        snapshot,
        p,
    );
    frame.render_widget(
        Paragraph::new(truncate_right(
            &format!(
                "   {}",
                format_bucket_metrics(snapshot.bucket_5h.as_ref(), now)
            ),
            rows[1].width as usize,
        ))
        .style(Style::default().fg(p.muted)),
        rows[1],
    );

    render_line_gauge_row(
        frame,
        rows[2],
        "wk",
        snapshot.bucket_weekly.as_ref(),
        snapshot,
        p,
    );
    frame.render_widget(
        Paragraph::new(truncate_right(
            &format!(
                "   {}",
                format_bucket_metrics(snapshot.bucket_weekly.as_ref(), now)
            ),
            rows[3].width as usize,
        ))
        .style(Style::default().fg(p.muted)),
        rows[3],
    );

    if rows[4].height > 0 {
        render_burn_sparkline(frame, rows[4], snapshot, p);
    }
}

fn render_line_gauge_row(
    frame: &mut Frame,
    area: Rect,
    short_label: &str,
    bucket: Option<&BucketSnapshot>,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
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
    let mut color = bucket_gauge_color(bucket, snapshot.yellow_threshold, effective_red, p);
    if short_label == "wk"
        && snapshot.session_weekly_delta_pct.is_some_and(|d| {
            d + crate::telemetry::PCT_COMPARE_EPSILON >= snapshot.max_session_weekly_pct
        })
    {
        color = p.danger;
    }
    let gauge = LineGauge::default()
        .filled_style(Style::default().fg(color).add_modifier(Modifier::BOLD))
        .unfilled_style(Style::default().fg(p.border))
        .line_set(symbols::line::THICK)
        .label(Span::styled(label, Style::default().fg(p.text)))
        .ratio(ratio);
    frame.render_widget(gauge, area);
}

fn render_burn_sparkline(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let cap_x10 = (snapshot.burn_rate_cap_pct_per_hr * 10.0).round().max(10.0) as u64;
    let max_val = snapshot
        .burn_history_x10
        .iter()
        .copied()
        .max()
        .unwrap_or(0)
        .max(cap_x10);
    let spark_color = match snapshot.effective_burn_rate_pct_per_hr() {
        Some(v)
            if v + crate::telemetry::PCT_COMPARE_EPSILON >= snapshot.burn_rate_cap_pct_per_hr =>
        {
            p.danger
        }
        Some(v) if v >= 0.8 * snapshot.burn_rate_cap_pct_per_hr => p.warn,
        _ => p.cache_hot,
    };

    if area.height >= 2 {
        let rows = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(area);
        let vel_str = snapshot
            .effective_burn_rate_pct_per_hr()
            .map(|v| format!("{v:.1}%/h"))
            .unwrap_or_else(|| "--%/h".to_string());
        let header = format!(
            "Burn history: vel:{vel_str} / cap:{}/h",
            format_pct_compact(snapshot.burn_rate_cap_pct_per_hr)
        );
        frame.render_widget(
            Paragraph::new(truncate_right(&header, rows[0].width as usize))
                .style(Style::default().fg(p.muted)),
            rows[0],
        );
        let spark = Sparkline::default()
            .data(&snapshot.burn_history_x10)
            .max(max_val)
            .style(Style::default().fg(spark_color));
        frame.render_widget(spark, rows[1]);
    } else {
        let spark = Sparkline::default()
            .data(&snapshot.burn_history_x10)
            .max(max_val)
            .style(Style::default().fg(spark_color));
        frame.render_widget(spark, area);
    }
}

fn render_pace_and_context_card(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border))
        .title(Span::styled(
            " Pace & Context ",
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::new();
    let repo_disp = truncate_left(&format_repo_header(snapshot), inner.width as usize);
    lines.push(Line::from(Span::styled(
        repo_disp,
        Style::default().fg(p.text).add_modifier(Modifier::BOLD),
    )));

    let poll_status = format_poll_status(snapshot, now);
    let meta = format!("{} | poll:{}", snapshot.active_model, poll_status);
    lines.push(Line::from(Span::styled(
        truncate_right(&meta, inner.width as usize),
        Style::default().fg(p.muted),
    )));

    if let Some(ref pace) = snapshot.pace_summary {
        lines.push(Line::from(Span::styled(
            truncate_right(&format!("Pace: {pace}"), inner.width as usize),
            Style::default().fg(p.cache_hot),
        )));
    }

    lines.push(Line::from(Span::styled(
        truncate_right(
            &format_velocity_metrics_line(snapshot),
            inner.width as usize,
        ),
        Style::default().fg(p.text),
    )));

    let has_breaker = snapshot.breaker_reason.is_some();
    let text_rows = (lines.len() as u16).min(inner.height.saturating_sub(1));
    let mut constraints = vec![Constraint::Length(text_rows), Constraint::Length(1)];
    if has_breaker {
        constraints.push(Constraint::Min(1));
    }
    let sub = Layout::vertical(constraints).split(inner);

    frame.render_widget(Paragraph::new(lines), sub[0]);

    // Context / Transcript LineGauge vs 500 KB
    if sub.len() > 1 && sub[1].height > 0 {
        let bytes = snapshot.transcript_bytes.unwrap_or(0);
        let ratio = (bytes as f64 / CONTEXT_BUDGET_BYTES as f64).clamp(0.0, 1.0);
        let ctx_color = if ratio >= 0.85 {
            p.danger
        } else if ratio >= 0.65 {
            p.warn
        } else {
            p.cache_hot
        };
        let label = format!("ctx {:3}KB/500KB", bytes / 1024);
        let ctx_gauge = LineGauge::default()
            .filled_style(Style::default().fg(ctx_color))
            .unfilled_style(Style::default().fg(p.border))
            .line_set(symbols::line::THICK)
            .label(Span::styled(label, Style::default().fg(p.muted)))
            .ratio(ratio);
        frame.render_widget(ctx_gauge, sub[1]);
    }

    if let Some(ref reason) = snapshot.breaker_reason
        && sub.len() > 2
        && sub[2].height > 0
    {
        let banner = format!("BREAKER: {reason}");
        frame.render_widget(
            Paragraph::new(truncate_right(&banner, sub[2].width as usize)).style(
                Style::default()
                    .fg(Color::Black)
                    .bg(p.danger)
                    .add_modifier(Modifier::BOLD),
            ),
            sub[2],
        );
    }
}

fn render_compact_telemetry_card(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let repo_disp = truncate_left(
        &format_repo_header(snapshot),
        area.width.saturating_sub(16) as usize,
    );
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border))
        .title(Span::styled(
            format!(" Quota · {repo_disp} "),
            Style::default().fg(p.text).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let rows = Layout::vertical([
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Length(1),
        Constraint::Min(0),
    ])
    .split(inner);

    render_compact_bucket_row(
        frame,
        rows[0],
        "5h",
        snapshot.bucket_5h.as_ref(),
        snapshot,
        p,
        now,
    );
    render_compact_bucket_row(
        frame,
        rows[1],
        "wk",
        snapshot.bucket_weekly.as_ref(),
        snapshot,
        p,
        now,
    );

    if rows[2].height > 0 {
        let vel_line = format_velocity_metrics_line(snapshot);
        frame.render_widget(
            Paragraph::new(truncate_right(&vel_line, rows[2].width as usize))
                .style(Style::default().fg(p.text)),
            rows[2],
        );
    }

    if rows[3].height > 0 {
        let extra = if let Some(ref reason) = snapshot.breaker_reason {
            format!("BREAKER: {reason}")
        } else if let Some(ref pace) = snapshot.pace_summary {
            format!("{pace} | poll:{}", format_poll_status(snapshot, now))
        } else {
            format!(
                "{} | poll:{}",
                snapshot.active_model,
                format_poll_status(snapshot, now)
            )
        };
        let style = if snapshot.breaker_reason.is_some() {
            Style::default()
                .fg(Color::Black)
                .bg(p.danger)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(p.muted)
        };
        frame.render_widget(
            Paragraph::new(truncate_right(&extra, rows[3].width as usize)).style(style),
            rows[3],
        );
    }

    if rows[4].height > 0 && !snapshot.burn_history_x10.is_empty() {
        render_burn_sparkline(frame, rows[4], snapshot, p);
    }
}

fn render_compact_bucket_row(
    frame: &mut Frame,
    area: Rect,
    short_label: &str,
    bucket: Option<&BucketSnapshot>,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let cols = Layout::horizontal([Constraint::Percentage(44), Constraint::Min(8)]).split(area);
    render_line_gauge_row(frame, cols[0], short_label, bucket, snapshot, p);
    let metrics = format!(" {}", format_bucket_metrics(bucket, now));
    frame.render_widget(
        Paragraph::new(truncate_right(&metrics, cols[1].width as usize))
            .style(Style::default().fg(p.muted)),
        cols[1],
    );
}

fn render_sprint_view(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    p: &ThemePalette,
    now: DateTime<Utc>,
) {
    let rows = Layout::vertical([Constraint::Length(7), Constraint::Min(5)]).split(area);
    render_quota_and_burn_card(frame, rows[0], snapshot, p, now);
    render_pace_and_context_card(frame, rows[1], snapshot, p, now);
}

fn event_kind_color(kind: TelemetryEventKind, p: &ThemePalette) -> Color {
    match kind {
        TelemetryEventKind::QuotaError | TelemetryEventKind::Terminate => p.danger,
        TelemetryEventKind::InjectYellow
        | TelemetryEventKind::CompactAdvisory
        | TelemetryEventKind::ModelSwitch => p.warn,
        TelemetryEventKind::InjectRed | TelemetryEventKind::ManualCheckpoint => p.accent,
        TelemetryEventKind::TimerScheduled
        | TelemetryEventKind::NotifySent
        | TelemetryEventKind::CacheHeartbeat => p.cache_hot,
        TelemetryEventKind::QuotaPoll => p.ok,
        _ => p.text,
    }
}

fn render_events_panel(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    p: &ThemePalette,
    focused: bool,
) {
    let chips = [
        (EventFilter::All, "ALL"),
        (EventFilter::Warn, "WARN"),
        (EventFilter::Checkpoint, "CHKPT"),
        (EventFilter::Poll, "POLL"),
    ];
    let mut title_spans = vec![Span::styled(
        format!(" Events ({}) ", snapshot.recent_events.len()),
        Style::default().fg(p.text).add_modifier(Modifier::BOLD),
    )];
    for (filt, label) in chips {
        if filt == state.filter {
            title_spans.push(Span::styled(
                format!("[{label}] "),
                Style::default()
                    .fg(p.border_focus)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            title_spans.push(Span::styled(
                format!("{label} "),
                Style::default().fg(p.muted),
            ));
        }
    }

    let border_color = if focused { p.border_focus } else { p.border };
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color))
        .title(Line::from(title_spans));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let filtered: Vec<&TelemetryEvent> = snapshot
        .recent_events
        .iter()
        .filter(|ev| state.filter.matches(ev.kind))
        .collect();
    let total = filtered.len();
    let max_rows = inner.height as usize;
    let max_scroll = total.saturating_sub(max_rows);
    let effective_scroll = state.scroll_offset.min(max_scroll);
    let end = total.saturating_sub(effective_scroll);
    let start = end.saturating_sub(max_rows);

    let list_width = inner.width.saturating_sub(1) as usize;
    let items: Vec<ListItem> = filtered[start..end]
        .iter()
        .map(|ev| {
            let ts = ev.timestamp.format("%H:%M:%S").to_string();
            let kind_badge = format!("[{:^8}]", ev.kind);
            let prefix_len = ts.len() + 1 + kind_badge.len() + 1;
            let msg_budget = list_width.saturating_sub(prefix_len);
            let msg = truncate_right(&ev.summary, msg_budget);
            ListItem::new(Line::from(vec![
                Span::styled(ts, Style::default().fg(p.muted)),
                Span::raw(" "),
                Span::styled(
                    kind_badge,
                    Style::default()
                        .fg(event_kind_color(ev.kind, p))
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(" "),
                Span::styled(msg, Style::default().fg(p.text)),
            ]))
        })
        .collect();

    frame.render_widget(List::new(items), inner);

    if total > max_rows {
        let mut sb_state = ScrollbarState::new(total).position(start);
        let scrollbar =
            Scrollbar::new(ScrollbarOrientation::VerticalRight).style(Style::default().fg(p.muted));
        frame.render_stateful_widget(scrollbar, area, &mut sb_state);
    }
}

fn render_footer(
    frame: &mut Frame,
    area: Rect,
    snapshot: &WatcherSnapshot,
    state: &TuiAppState,
    p: &ThemePalette,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let keys = if area.width >= 76 {
        "[c] Checkpoint  [p] Poll  [t] Theme  [f] Filter  [Tab] View  [?] Help  [q] Quit"
    } else {
        "[c] Checkpoint [p] Poll [t] Thm [f] Flt [?] Help [q] Quit"
    };

    let base_style = if snapshot.manual_checkpoint_armed {
        Style::default().fg(p.accent)
    } else {
        Style::default().fg(p.muted)
    };

    if let Some(toast) = state.active_toast() {
        let toast_pill = format!(" {toast} ");
        let toast_len = toast_pill.chars().count();
        let w = area.width as usize;
        if toast_len + 4 < w {
            let left_budget = w.saturating_sub(toast_len + 1);
            let left_txt = truncate_right(keys, left_budget);
            let pad = w.saturating_sub(left_txt.chars().count() + toast_len);
            let line = Line::from(vec![
                Span::styled(left_txt, base_style),
                Span::raw(" ".repeat(pad)),
                Span::styled(
                    toast_pill,
                    Style::default()
                        .fg(Color::Black)
                        .bg(p.accent)
                        .add_modifier(Modifier::BOLD),
                ),
            ]);
            frame.render_widget(Paragraph::new(line), area);
            return;
        }
    }

    frame.render_widget(
        Paragraph::new(truncate_right(keys, area.width as usize)).style(base_style),
        area,
    );
}

fn centered_rect(percent_x: u16, height: u16, area: Rect) -> Rect {
    let modal_h = height.min(area.height);
    let modal_w = ((area.width as u32 * percent_x as u32) / 100)
        .max(24)
        .min(area.width as u32) as u16;
    let x = area.x + area.width.saturating_sub(modal_w) / 2;
    let y = area.y + area.height.saturating_sub(modal_h) / 2;
    Rect::new(x, y, modal_w, modal_h)
}

fn render_help_modal(frame: &mut Frame, area: Rect, state: &TuiAppState, p: &ThemePalette) {
    let modal = centered_rect(64, 14, area);
    frame.render_widget(Clear, modal);
    let block = Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(p.border_focus))
        .style(Style::default().bg(p.bg))
        .title(Span::styled(
            " Keybinds & Help ",
            Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
        ));
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let lines = vec![
        Line::from(vec![
            Span::styled(
                "c",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "         Arm manual checkpoint",
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "p",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "         Trigger immediate quota poll",
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "t",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("         Cycle theme ({})", state.theme.label()),
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "f",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("         Cycle event filter ({})", state.filter.label()),
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "Tab / 1-3",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                " Switch view (Overview / Sprint / Events)",
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "j/k / G",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "   Scroll events / jump to newest",
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "? / Esc",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "   Toggle or close this help modal",
                Style::default().fg(p.text),
            ),
        ]),
        Line::from(vec![
            Span::styled(
                "q / ^C",
                Style::default().fg(p.accent).add_modifier(Modifier::BOLD),
            ),
            Span::styled("    Detach watcher", Style::default().fg(p.text)),
        ]),
    ];

    frame.render_widget(Paragraph::new(lines), inner);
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
        snap.burn_history_x10 = vec![120, 180, 240, 300, 420, 390, 450];
        snap.cache_warm_remaining_secs = Some(222);
        snap.transcript_bytes = Some(180 * 1024);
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
                txt.contains("[STALE: 5m ago]") || txt.contains("[STALE:5m]"),
                "missing stale badge at {w}x{h}:\n{txt}"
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
        let mut t_drift = Terminal::new(TestBackend::new(80, 24)).unwrap();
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

    #[test]
    fn test_backend_renders_all_themes_views_sizes_and_help_modal() {
        let now = DateTime::parse_from_rfc3339("2026-12-05T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut snap = sample_snapshot(QuotaZone::Yellow, 0.18, Some(1.20));
        snap.breaker_reason = Some("velocity 96%/h > cap 45%/h".to_string());
        snap.pace_summary = Some("pace:3/4 sprints".to_string());

        for (w, h) in [(120, 36), (80, 24), (50, 12)] {
            for theme in ThemeKind::ALL {
                for view in ActiveView::ALL {
                    for show_help in [false, true] {
                        let mut state = TuiAppState {
                            theme,
                            view,
                            filter: EventFilter::All,
                            show_help,
                            scroll_offset: 0,
                            toast: None,
                            tick: 1,
                        };
                        state.set_toast("Theme switched");
                        let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
                        terminal
                            .draw(|f| render_ui_with_state_at(f, &snap, &state, now))
                            .expect("render must not panic");
                        let txt = buffer_text(&terminal);
                        if show_help && w >= 50 && h >= 12 {
                            assert!(
                                txt.contains("Keybinds & Help"),
                                "missing help modal at {w}x{h} {:?} {:?}:\n{txt}",
                                theme,
                                view
                            );
                        }
                        if w >= 120 && view == ActiveView::Overview && !show_help {
                            assert!(
                                txt.contains("Quota & Burn"),
                                "missing Quota & Burn at 120x36:\n{txt}"
                            );
                            assert!(
                                txt.contains("Pace & Context"),
                                "missing Pace & Context at 120x36:\n{txt}"
                            );
                            assert!(
                                txt.contains("BREAKER:"),
                                "missing BREAKER banner at 120x36:\n{txt}"
                            );
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn global_mode_renders_global_repo_count_in_header() {
        let now = DateTime::parse_from_rfc3339("2026-12-28T15:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let mut snap = sample_snapshot(QuotaZone::Green, 0.72, Some(0.15));
        snap.last_poll_at = Some(now);
        snap.global_mode = true;
        snap.active_repos_count = 3;

        for (w, h) in [(120, 36), (80, 24), (50, 12)] {
            let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
            terminal
                .draw(|f| render_ui_at(f, &snap, now))
                .expect("global mode render must not panic");
            let txt = buffer_text(&terminal);
            assert!(
                txt.contains("GLOBAL (3 repos)"),
                "expected 'GLOBAL (3 repos)' in {w}x{h} render:\n{txt}"
            );
        }
    }
}
