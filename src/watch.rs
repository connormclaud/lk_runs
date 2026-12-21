use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex,
    mpsc::{self, Receiver},
};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDateTime};
use notify::{
    EventKind, RecommendedWatcher, RecursiveMode, Watcher,
    event::{ModifyKind, RenameMode},
};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    symbols::Marker,
    text::{Line, Span},
    widgets::{Axis, Bar, BarChart, BarGroup, Block, Borders, Cell, Chart, Dataset, GraphType, Paragraph, Row, Table},
};

use crate::{
    LogRun, MIN_RUN_MS, TimeBudget, compute_stats, format_compact_ms, format_duration,
    parse_blz_log_str_with_afk, time_budget,
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_millis(250);
const SAVE_CLUSTER_WINDOW_MS: i64 = 500;
const RECONCILE_TOLERANCE_MS: i64 = 2_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SaveFileKind {
    Char,
    Settings,
    SharedStash,
}

fn classify_save_file(file_name: &str, character: Option<&str>) -> Option<SaveFileKind> {
    if file_name.eq_ignore_ascii_case("Settings.json") {
        return Some(SaveFileKind::Settings);
    }
    let (stem, ext) = file_name.rsplit_once('.')?;
    if stem.is_empty() {
        return None;
    }
    if ext.eq_ignore_ascii_case("d2i") {
        return stem
            .to_ascii_lowercase()
            .contains("sharedstash")
            .then_some(SaveFileKind::SharedStash);
    }
    if ext.eq_ignore_ascii_case("d2s") && character.is_none_or(|c| stem.eq_ignore_ascii_case(c)) {
        return Some(SaveFileKind::Char);
    }
    None
}

#[derive(Clone, Debug)]
enum WatchEvent {
    LogChanged,
    SaveFile(SaveFileKind, NaiveDateTime),
}

pub(crate) fn resolve_watch_dir(dir: &Path) -> Option<PathBuf> {
    let target = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    target.is_dir().then_some(target)
}

pub(crate) struct LiveWatcher {
    watcher: RecommendedWatcher,
    rx: Receiver<WatchEvent>,
    live_parent: Option<PathBuf>,
    watching_live: bool,
    save_dir: Option<PathBuf>,
    watched_save_dir: Arc<Mutex<Option<PathBuf>>>,
    watching_save: bool,
}

impl LiveWatcher {
    pub(crate) fn new(
        live_log: Option<&Path>,
        save_dir: Option<&Path>,
        character: Option<&str>,
    ) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let live_name = live_log.and_then(|p| p.file_name()).map(|n| n.to_os_string());
        let char_filter = character.map(str::to_string);
        let watched_save_dir: Arc<Mutex<Option<PathBuf>>> = Arc::new(Mutex::new(None));
        let cb_save_dir = Arc::clone(&watched_save_dir);

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else {
                let _ = tx.send(WatchEvent::LogChanged);
                return;
            };
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            if ev.paths.is_empty() {
                let _ = tx.send(WatchEvent::LogChanged);
                return;
            }
            let is_save_write = matches!(
                ev.kind,
                EventKind::Create(_)
                    | EventKind::Modify(
                        ModifyKind::Data(_)
                            | ModifyKind::Any
                            | ModifyKind::Name(
                                RenameMode::To | RenameMode::Both | RenameMode::Any
                            )
                    )
                    | EventKind::Any
            );
            let active_save_dir = cb_save_dir.lock().ok().and_then(|g| g.clone());
            let now = Local::now().naive_local();
            for p in &ev.paths {
                let Some(name) = p.file_name() else {
                    continue;
                };
                if live_name.as_deref() == Some(name) {
                    let _ = tx.send(WatchEvent::LogChanged);
                } else if is_save_write
                    && let Some(ref sdir) = active_save_dir
                    && p.parent() == Some(sdir.as_path())
                    && let Some(name_str) = name.to_str()
                    && let Some(kind) = classify_save_file(name_str, char_filter.as_deref())
                {
                    let _ = tx.send(WatchEvent::SaveFile(kind, now));
                }
            }
        })
        .ok()?;

        let live_parent = live_log.map(|p| {
            p.parent()
                .filter(|d| !d.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."))
                .to_path_buf()
        });
        let watching_live = live_parent
            .as_deref()
            .and_then(resolve_watch_dir)
            .is_some_and(|dir| watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok());

        let save_dir_buf = save_dir.map(Path::to_path_buf);
        let mut watching_save = false;
        if let Some(dir) = save_dir_buf.as_deref().and_then(resolve_watch_dir)
            && watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok()
        {
            if let Ok(mut g) = watched_save_dir.lock() {
                *g = Some(dir);
            }
            watching_save = true;
        }

        Some(Self {
            watcher,
            rx,
            live_parent,
            watching_live,
            save_dir: save_dir_buf,
            watched_save_dir,
            watching_save,
        })
    }

    pub(crate) fn take_events(&mut self) -> (bool, Vec<(SaveFileKind, NaiveDateTime)>) {
        let mut log_changed = false;
        let mut save_events = Vec::new();
        while let Ok(ev) = self.rx.try_recv() {
            match ev {
                WatchEvent::LogChanged => log_changed = true,
                WatchEvent::SaveFile(kind, dt) => save_events.push((kind, dt)),
            }
        }
        if !self.watching_live
            && let Some(dir) = self.live_parent.as_deref().and_then(resolve_watch_dir)
            && self
                .watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok()
        {
            self.watching_live = true;
            log_changed = true;
        }
        if !self.watching_save
            && let Some(dir) = self.save_dir.as_deref().and_then(resolve_watch_dir)
            && self
                .watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok()
        {
            if let Ok(mut g) = self.watched_save_dir.lock() {
                *g = Some(dir);
            }
            self.watching_save = true;
        }
        (log_changed, save_events)
    }
}

struct PendingSaveCluster {
    start_dt: NaiveDateTime,
    start_ms: i64,
    end_ms: i64,
    has_char: bool,
    has_settings: bool,
    has_shared_stash: bool,
    emitted: bool,
}

pub(crate) struct WatchState {
    pub(crate) session_start: Option<NaiveDateTime>,
    pub(crate) runs: Vec<LogRun>,
    log_runs: Vec<LogRun>,
    pending_runs: Vec<LogRun>,
    last_stamp: Option<(u64, Option<SystemTime>)>,
    active_cluster: Option<PendingSaveCluster>,
    mid_stash_since_exit: bool,
    town_afk_ms: Option<i64>,
}

impl WatchState {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::with_town_afk_ms(Some(crate::TOWN_AFK_MS))
    }

    pub(crate) fn with_town_afk_ms(town_afk_ms: Option<i64>) -> Self {
        Self {
            session_start: None,
            runs: Vec::new(),
            log_runs: Vec::new(),
            pending_runs: Vec::new(),
            last_stamp: None,
            active_cluster: None,
            mid_stash_since_exit: false,
            town_afk_ms,
        }
    }

    fn rebuild_runs(&mut self) {
        self.runs.clear();
        self.runs.reserve(self.log_runs.len() + self.pending_runs.len());
        self.runs.extend(self.log_runs.iter().cloned());
        self.runs.extend(self.pending_runs.iter().cloned());
    }

    fn clear_all(&mut self) {
        self.session_start = None;
        self.runs.clear();
        self.log_runs.clear();
        self.pending_runs.clear();
        self.active_cluster = None;
        self.mid_stash_since_exit = false;
    }

    pub(crate) fn record_save_event(&mut self, kind: SaveFileKind, dt: NaiveDateTime) -> bool {
        let ms = dt.and_utc().timestamp_millis();

        if let Some(prev) = &self.active_cluster
            && ms - prev.end_ms > SAVE_CLUSTER_WINDOW_MS
        {
            if !prev.emitted && prev.has_shared_stash {
                self.mid_stash_since_exit = true;
            }
            self.active_cluster = None;
        }

        let cluster = self.active_cluster.get_or_insert(PendingSaveCluster {
            start_dt: dt,
            start_ms: ms,
            end_ms: ms,
            has_char: false,
            has_settings: false,
            has_shared_stash: false,
            emitted: false,
        });
        if ms > cluster.end_ms {
            cluster.end_ms = ms;
        }
        match kind {
            SaveFileKind::Char => cluster.has_char = true,
            SaveFileKind::Settings => cluster.has_settings = true,
            SaveFileKind::SharedStash => cluster.has_shared_stash = true,
        }

        if !cluster.has_char || !cluster.has_settings || cluster.emitted {
            return false;
        }

        cluster.emitted = true;
        let exit_dt = cluster.start_dt;
        let exit_ms = cluster.start_ms;

        if let Some(last_log) = self.log_runs.last()
            && exit_ms <= last_log.exit_dt.and_utc().timestamp_millis() + RECONCILE_TOLERANCE_MS
        {
            self.mid_stash_since_exit = false;
            return false;
        }

        let prev_exit_ms = self
            .pending_runs
            .last()
            .or(self.log_runs.last())
            .map(|r| r.exit_dt.and_utc().timestamp_millis());
        let total_ms = prev_exit_ms.and_then(|pe| {
            let delta = exit_ms - pe;
            (delta > 0).then_some(delta)
        });
        let is_town_afk = self
            .town_afk_ms
            .is_some_and(|cap| total_ms.is_some_and(|t| t >= cap));
        let is_aborted = !is_town_afk && total_ms.is_some_and(|t| t < MIN_RUN_MS);

        self.pending_runs.push(LogRun {
            exit_dt,
            total_ms,
            load_ms: None,
            ingame_ms: None,
            has_stash: self.mid_stash_since_exit,
            is_menu_afk: false,
            is_town_afk,
            is_aborted,
        });
        self.mid_stash_since_exit = false;
        if self.session_start.is_none() {
            self.session_start = Some(exit_dt);
        }
        self.rebuild_runs();
        true
    }

    pub(crate) fn refresh(&mut self, live_log: &Path, character: Option<&str>) -> bool {
        let Ok(meta) = fs::metadata(live_log) else {
            if self.last_stamp.is_some() {
                self.clear_all();
                self.last_stamp = None;
                return true;
            }
            return false;
        };
        let len = meta.len();
        let stamp = (len, meta.modified().ok());
        if self.last_stamp == Some(stamp) {
            return false;
        }
        let truncated = self.last_stamp.is_some_and(|(prev_len, _)| len < prev_len);

        let Ok(content) = fs::read_to_string(live_log) else {
            return false;
        };
        self.last_stamp = Some(stamp);
        let fallback_year = Local::now().year();
        if let Some(sess) =
            parse_blz_log_str_with_afk(&content, character, fallback_year, self.town_afk_ms)
        {
            let session_changed = truncated
                || self
                    .log_runs
                    .first()
                    .is_some_and(|first| first.exit_dt != sess.start_dt);
            self.session_start = Some(sess.start_dt);
            self.log_runs = sess.runs;
            if session_changed {
                self.pending_runs.clear();
                self.active_cluster = None;
                self.mid_stash_since_exit = false;
            } else if let Some(last_log) = self.log_runs.last() {
                let cutoff = last_log.exit_dt.and_utc().timestamp_millis() + RECONCILE_TOLERANCE_MS;
                self.pending_runs
                    .retain(|r| r.exit_dt.and_utc().timestamp_millis() > cutoff);
            }
            self.rebuild_runs();
        } else if truncated || !self.log_runs.is_empty() {
            self.clear_all();
        }
        true
    }
}

pub fn run(
    live_log: &Path,
    save_dir: Option<&Path>,
    character: Option<&str>,
    town_afk_ms: Option<i64>,
) -> Result<()> {
    let mut state = WatchState::with_town_afk_ms(town_afk_ms);
    state.refresh(live_log, character);

    let mut terminal = ratatui::init();
    let res = event_loop(&mut terminal, &mut state, live_log, save_dir, character);
    ratatui::restore();
    res
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    state: &mut WatchState,
    live_log: &Path,
    save_dir: Option<&Path>,
    character: Option<&str>,
) -> Result<()> {
    let mut watcher = LiveWatcher::new(Some(live_log), save_dir, character);
    let mut last_fallback_poll = Instant::now();
    let mut dirty = true;

    loop {
        if let Some(w) = watcher.as_mut() {
            let (log_changed, save_events) = w.take_events();
            if log_changed {
                dirty |= state.refresh(live_log, character);
            }
            for (kind, dt) in save_events {
                dirty |= state.record_save_event(kind, dt);
            }
        }
        if last_fallback_poll.elapsed() >= FALLBACK_POLL_INTERVAL {
            last_fallback_poll = Instant::now();
            dirty |= state.refresh(live_log, character);
        }

        if dirty {
            terminal.draw(|f| draw(f, state, live_log, character))?;
            dirty = false;
        }

        if event::poll(POLL_INTERVAL)? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => {
                    let quit = matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL));
                    if quit {
                        break;
                    }
                }
                Event::Resize(_, _) => {
                    dirty = true;
                }
                _ => {}
            }
        }
    }
    Ok(())
}

fn draw(f: &mut Frame, state: &WatchState, live_log: &Path, character: Option<&str>) {
    draw_session(f, state.session_start, &state.runs, live_log, character, false);
}

pub(crate) fn draw_session(
    f: &mut Frame,
    session_start: Option<NaiveDateTime>,
    runs: &[LogRun],
    log_path: &Path,
    character: Option<&str>,
    can_return: bool,
) {
    let area = f.area();
    let show_trend = area.height >= 28;
    let constraints: Vec<Constraint> = if show_trend {
        vec![
            Constraint::Length(3), // KPI strip
            Constraint::Length(3), // Time budget bar
            Constraint::Min(8),    // BarChart
            Constraint::Length(8), // Rolling median trend
            Constraint::Min(8),    // Recent runs table
            Constraint::Length(1), // Footer
        ]
    } else {
        vec![
            Constraint::Length(3), // KPI strip
            Constraint::Length(3), // Time budget bar
            Constraint::Min(9),    // BarChart
            Constraint::Min(8),    // Recent runs table
            Constraint::Length(1), // Footer
        ]
    };
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    let st = compute_stats(runs);
    let budget = time_budget(runs);

    draw_kpis(f, rows[0], runs, &st);
    draw_budget(f, rows[1], &budget);
    draw_chart(f, rows[2], runs, st.med_s, st.best_s);
    let (table_idx, footer_idx) = if show_trend {
        draw_rolling_median(f, rows[3], runs, st.med_s);
        (4, 5)
    } else {
        (3, 4)
    };
    draw_runs_table(f, rows[table_idx], runs, st.med_s, st.best_s);

    let sess_str = session_start
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "waiting for runs...".to_string());
    let char_label = character.unwrap_or("all chars");
    let keys_hint = if can_return {
        "   [Esc back • q / Ctrl-C quit]"
    } else {
        "   [q / Esc / Ctrl-C to quit]"
    };
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" lk_runs ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("{} • {} • {}", char_label, sess_str, log_path.display()),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled(keys_hint, Style::default().fg(Color::Gray)),
    ]));
    f.render_widget(footer, rows[footer_idx]);
}

pub(crate) fn kpi_card(title: &str, value: String, color: Color) -> Paragraph<'_> {
    Paragraph::new(Line::from(Span::styled(
        value,
        Style::default().fg(color).add_modifier(Modifier::BOLD),
    )))
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, Style::default().fg(Color::Gray))),
    )
}

fn draw_kpis(f: &mut Frame, area: Rect, runs: &[LogRun], st: &crate::SessionStats) {
    let cols = Layout::default()
        .direction(Direction::Horizontal)
        .constraints([
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
            Constraint::Ratio(1, 6),
        ])
        .split(area);

    let runs_val = if st.active_s > 0.0 && cols[0].width >= 14 {
        format!("{} ({})", runs.len(), format_duration(st.active_s.round() as i64))
    } else {
        format!("{}", runs.len())
    };
    let pace_val = match (st.rph > 0.0, st.wall_rph > 0.0) {
        (true, true) => format!("{:.1}/hr ({:.0}w)", st.rph, st.wall_rph),
        (true, false) => format!("{:.1}/hr", st.rph),
        (false, true) => format!("- ({:.0}w)", st.wall_rph),
        _ => "-".into(),
    };
    let med_val = match (st.med_s, st.p25_s, st.p75_s) {
        (Some(m), Some(a), Some(b)) => format!("{m:.1}s ({a:.0}-{b:.0})"),
        (Some(m), _, _) => format!("{m:.1}s"),
        _ => "-".into(),
    };
    let best_val = st
        .best_s
        .map(|v| format!("{v:.1}s"))
        .unwrap_or_else(|| "-".into());
    let load_val = match (st.load_p10_s, st.load_med_s) {
        (Some(p10), Some(med)) => format!("{p10:.1}s / {med:.1}s"),
        _ => "-".into(),
    };
    let (drift_val, drift_col) = match (st.drift_s, st.afk_pct) {
        (Some(d), Some(afk)) => {
            let c = if d <= -0.3 {
                Color::Green
            } else if d >= 0.5 {
                Color::Yellow
            } else {
                Color::Gray
            };
            (format!("{d:+.1}s ({afk:.0}%)"), c)
        }
        (None, Some(afk)) => (format!("- ({afk:.0}%)"), Color::Gray),
        _ => ("-".into(), Color::DarkGray),
    };

    f.render_widget(kpi_card(" Runs (Dur) ", runs_val, Color::White), cols[0]);
    f.render_widget(kpi_card(" Pace ", pace_val, Color::Cyan), cols[1]);
    f.render_widget(kpi_card(" Med (IQR) ", med_val, Color::White), cols[2]);
    f.render_widget(kpi_card(" Best PB ", best_val, Color::Green), cols[3]);
    f.render_widget(kpi_card(" Load p10/med ", load_val, Color::Cyan), cols[4]);
    f.render_widget(kpi_card(" Drift (AFK%) ", drift_val, drift_col), cols[5]);
}

pub(crate) fn draw_budget(f: &mut Frame, area: Rect, b: &TimeBudget) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(" Time Budget ", Style::default().fg(Color::Gray)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if b.total_s <= 0.0 || inner.width < 10 {
        let p = Paragraph::new(Span::styled(
            "Waiting for completed run cycle...",
            Style::default().fg(Color::DarkGray),
        ));
        f.render_widget(p, inner);
        return;
    }

    let load_pct = 100.0 * b.load_s / b.total_s;
    let ig_pct = 100.0 * b.ingame_s / b.total_s;
    let afk_pct = 100.0 * b.afk_s / b.total_s;

    let afk_txt = if b.afk_s >= 1.0 {
        format!("AFK {:.0}% ({})", afk_pct, format_duration(b.afk_s.round() as i64))
    } else {
        format!("AFK {:.0}%", afk_pct)
    };
    let has_load = b.load_s > 0.0;
    let label = if has_load {
        format!(" Load {:.0}% | InGame {:.0}% | {}", load_pct, ig_pct, afk_txt)
    } else {
        format!(" Active {:.0}% | {}", ig_pct, afk_txt)
    };
    let bar_w = inner.width.saturating_sub(label.len() as u16 + 1) as usize;

    let w_load = if has_load {
        ((load_pct / 100.0) * bar_w as f64).round() as usize
    } else {
        0
    };
    let w_afk = (((afk_pct / 100.0) * bar_w as f64).round() as usize).min(bar_w.saturating_sub(w_load));
    let w_ig = bar_w.saturating_sub(w_load + w_afk);

    let line = if has_load {
        Line::from(vec![
            Span::styled("█".repeat(w_load), Style::default().fg(Color::Cyan)),
            Span::styled("█".repeat(w_ig), Style::default().fg(Color::Green)),
            Span::styled("█".repeat(w_afk), Style::default().fg(Color::Yellow)),
            Span::styled(format!(" Load {:.0}%", load_pct), Style::default().fg(Color::Cyan)),
            Span::styled(" | ", Style::default().fg(Color::DarkGray)),
            Span::styled(format!("InGame {:.0}%", ig_pct), Style::default().fg(Color::Green)),
            Span::styled(" | ", Style::default().fg(Color::DarkGray)),
            Span::styled(afk_txt, Style::default().fg(Color::Yellow)),
        ])
    } else {
        Line::from(vec![
            Span::styled("█".repeat(w_ig), Style::default().fg(Color::Green)),
            Span::styled("█".repeat(w_afk), Style::default().fg(Color::Yellow)),
            Span::styled(format!(" Active {:.0}%", ig_pct), Style::default().fg(Color::Green)),
            Span::styled(" | ", Style::default().fg(Color::DarkGray)),
            Span::styled(afk_txt, Style::default().fg(Color::Yellow)),
        ])
    };
    f.render_widget(Paragraph::new(line), inner);
}

fn chart_bar_layout(count: usize, inner_w: u16) -> (u16, u16, usize) {
    let w = inner_w as usize;
    if w == 0 {
        return (1, 0, 1);
    }
    for (bw, gap) in [(3u16, 1u16), (2, 1), (1, 1), (1, 0)] {
        let step = (bw + gap) as usize;
        let max_bars = ((w + gap as usize) / step).max(1);
        if count <= max_bars {
            return (bw, gap, max_bars);
        }
    }
    (1, 0, w.max(1))
}

fn draw_sparse_x_axis(
    f: &mut Frame,
    area: Rect,
    slice: &[(usize, &LogRun, f64)],
    bar_width: u16,
    bar_gap: u16,
) {
    if slice.is_empty() || area.width == 0 || area.height == 0 {
        return;
    }
    let step = (bar_width + bar_gap) as usize;
    let width = area.width as usize;
    let mut row = vec![' '; width];

    // Pick a clean run-number stride so tick labels have >= 6 cols between starts.
    let min_run_stride = 6usize.div_ceil(step).max(1);
    let nice_strides = [1, 2, 5, 10, 20, 25, 50, 100];
    let stride = nice_strides
        .iter()
        .copied()
        .find(|&s| s >= min_run_stride)
        .unwrap_or(min_run_stride);

    let mut placed_end = 0usize;
    let last_idx = slice.len() - 1;
    let last_label = format!("{}", slice[last_idx].0);
    let last_start_x = (last_idx * step).min(width.saturating_sub(last_label.len()));

    for (i, (num, _, _)) in slice.iter().enumerate() {
        let is_tick = i == 0 || i == last_idx || num % stride == 0;
        if !is_tick {
            continue;
        }
        let label = format!("{num}");
        let start_x = (i * step).min(width.saturating_sub(label.len()));
        if start_x < placed_end + usize::from(placed_end > 0) {
            continue;
        }
        // Don't let an intermediate tick crowd out the final run label.
        if i != last_idx && start_x + label.len() + 1 > last_start_x {
            continue;
        }
        for (j, ch) in label.chars().enumerate() {
            if start_x + j < width {
                row[start_x + j] = ch;
            }
        }
        placed_end = start_x + label.len();
    }

    let line: String = row.into_iter().collect();
    f.render_widget(
        Paragraph::new(Span::styled(line, Style::default().fg(Color::DarkGray))),
        area,
    );
}

const Y_AXIS_W: u16 = 6;

fn fmt_y_tick(sec: f64) -> String {
    if sec >= 1000.0 {
        format!("{:>3.0}m ┤", sec / 60.0)
    } else {
        format!("{:>3.0}s ┤", sec)
    }
}

fn draw_y_axis(f: &mut Frame, area: Rect, max_sec: f64, bar_rows: usize) {
    let bar_rows = bar_rows.min(area.height as usize);
    if area.width == 0 || bar_rows == 0 {
        return;
    }
    let mid_row = (bar_rows >= 4).then_some(bar_rows / 2);
    let last_bar_row = bar_rows - 1;
    let style = Style::default().fg(Color::DarkGray);
    let lines: Vec<Line> = (0..area.height as usize)
        .map(|r| {
            let txt = if r == 0 {
                fmt_y_tick(max_sec)
            } else if Some(r) == mid_row {
                fmt_y_tick(max_sec / 2.0)
            } else if r == last_bar_row {
                "  0s ┤".to_string()
            } else if r < bar_rows {
                "     │".to_string()
            } else {
                "      ".to_string()
            };
            Line::from(Span::styled(txt, style))
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_chart(
    f: &mut Frame,
    area: Rect,
    runs: &[LogRun],
    med_s: Option<f64>,
    best_s: Option<f64>,
) {
    let timed: Vec<(usize, &LogRun, f64)> = runs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            (!r.is_excluded())
                .then_some(r.total_ms)
                .flatten()
                .map(|ms| (i + 1, r, ms as f64 / 1000.0))
        })
        .collect();

    let inner_w = area.width.saturating_sub(2);
    let inner_h = area.height.saturating_sub(2);
    let show_y_axis = inner_w >= 16 && inner_h >= 3 && !timed.is_empty();
    let chart_w = if show_y_axis {
        inner_w.saturating_sub(Y_AXIS_W)
    } else {
        inner_w
    };
    let (bar_width, bar_gap, max_bars) = chart_bar_layout(timed.len(), chart_w);
    let start = timed.len().saturating_sub(max_bars);
    let visible = &timed[start..];

    let title = match (start > 0, visible.first(), visible.last(), med_s) {
        (true, Some((first, _, _)), Some((last, _, _)), Some(m)) => {
            format!(" Session Runs #{first}–#{last} (s) — median {m:.1}s ")
        }
        (true, Some((first, _, _)), Some((last, _, _)), None) => {
            format!(" Session Runs #{first}–#{last} (s) ")
        }
        (_, _, _, Some(m)) => format!(" Session Runs (s) — median {m:.1}s "),
        _ => " Session Runs (s) ".to_string(),
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, Style::default().fg(Color::Gray)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let max_num = visible.last().map(|(n, _, _)| *n).unwrap_or(0);
    let max_num_digits = max_num.max(1).ilog10() as usize + 1;
    let use_per_bar_labels = bar_width >= 2 && max_num_digits <= bar_width as usize;
    let show_values = bar_width >= 2;

    let (plot_row, axis_row) = if !use_per_bar_labels && inner.height >= 3 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(2), Constraint::Length(1)])
            .split(inner);
        (chunks[0], Some(chunks[1]))
    } else {
        (inner, None)
    };

    let (y_axis_area, chart_area, x_axis_area) = if show_y_axis {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Length(Y_AXIS_W), Constraint::Min(1)])
            .split(plot_row);
        let x_area = axis_row.map(|ax| Rect::new(cols[1].x, ax.y, cols[1].width, ax.height));
        (Some(cols[0]), cols[1], x_area)
    } else {
        (None, plot_row, axis_row)
    };

    let raw_max = visible.iter().map(|(_, _, s)| *s).fold(0.0_f64, f64::max);
    let step = if raw_max > 20.0 { 10.0 } else { 4.0 };
    let max_sec = ((raw_max / step).ceil() * step).max(8.0);

    let bars: Vec<Bar> = visible
        .iter()
        .map(|(num, r, sec)| {
            let is_pb = best_s.is_some_and(|b| (*sec - b).abs() < 0.05);
            let color = if is_pb {
                Color::LightGreen
            } else if r.has_stash {
                Color::Magenta
            } else if med_s.is_some_and(|m| *sec <= m) {
                Color::Green
            } else {
                Color::Cyan
            };

            let mut bar = Bar::default()
                .value((sec * 10.0).round() as u64)
                .style(Style::default().fg(color));

            if show_values {
                let txt = format!("{:.0}", sec);
                if txt.len() <= bar_width as usize {
                    bar = bar.text_value(txt);
                } else {
                    bar = bar.text_value("");
                }
            } else {
                bar = bar.text_value("");
            }

            if use_per_bar_labels {
                bar = bar.label(Line::from(format!("{num}")));
            }
            bar
        })
        .collect();

    if let Some(y_area) = y_axis_area {
        let bar_rows = if use_per_bar_labels {
            (chart_area.height as usize).saturating_sub(1).max(1)
        } else {
            chart_area.height as usize
        };
        draw_y_axis(f, y_area, max_sec, bar_rows);
    }

    let chart = BarChart::default()
        .data(BarGroup::default().bars(&bars))
        .max((max_sec * 10.0).round() as u64)
        .bar_width(bar_width)
        .bar_gap(bar_gap)
        .value_style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD));

    f.render_widget(chart, chart_area);

    if let Some(axis) = x_axis_area {
        draw_sparse_x_axis(f, axis, visible, bar_width, bar_gap);
    }
}

const ROLLING_WINDOW: usize = 10;

fn median_f64(vals: &[f64]) -> f64 {
    let mut s = vals.to_vec();
    s.sort_by(|a, b| a.total_cmp(b));
    let n = s.len();
    if n % 2 == 1 {
        s[n / 2]
    } else {
        0.5 * (s[n / 2 - 1] + s[n / 2])
    }
}

fn rolling_median_series(runs: &[LogRun], window: usize) -> Vec<(f64, f64)> {
    let timed: Vec<(usize, f64)> = runs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| {
            (!r.is_excluded())
                .then_some(r.total_ms)
                .flatten()
                .map(|ms| (i + 1, ms as f64 / 1000.0))
        })
        .collect();
    let vals: Vec<f64> = timed.iter().map(|(_, s)| *s).collect();
    timed
        .iter()
        .enumerate()
        .map(|(i, (num, _))| {
            let start = i.saturating_sub(window - 1);
            (*num as f64, median_f64(&vals[start..=i]))
        })
        .collect()
}

fn draw_rolling_median(f: &mut Frame, area: Rect, runs: &[LogRun], med_s: Option<f64>) {
    let series = rolling_median_series(runs, ROLLING_WINDOW);
    let title = match (series.last().map(|&(_, y)| y), med_s) {
        (Some(cur), Some(m)) if series.len() >= 3 => {
            let d = cur - m;
            format!(" Rolling Median ({ROLLING_WINDOW}-run) — now {cur:.1}s ({d:+.1}s vs med) ")
        }
        (Some(cur), None) if series.len() >= 3 => {
            format!(" Rolling Median ({ROLLING_WINDOW}-run) — now {cur:.1}s ")
        }
        _ => format!(" Rolling Median ({ROLLING_WINDOW}-run) "),
    };

    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(title, Style::default().fg(Color::Gray)));

    if series.len() < 3 || area.width < 16 || area.height < 4 {
        let inner = block.inner(area);
        f.render_widget(block, area);
        let msg = Paragraph::new(Span::styled(
            "Need at least 3 timed runs...",
            Style::default().fg(Color::DarkGray),
        ));
        f.render_widget(msg, inner);
        return;
    }

    let x_min = series.first().unwrap().0;
    let x_max = series.last().unwrap().0;
    let x_mid = ((x_min + x_max) / 2.0).round();

    let mut min_y = f64::INFINITY;
    let mut max_y = f64::NEG_INFINITY;
    for &(_, y) in &series {
        min_y = min_y.min(y);
        max_y = max_y.max(y);
    }
    if let Some(m) = med_s {
        min_y = min_y.min(m);
        max_y = max_y.max(m);
    }
    let span = (max_y - min_y).max(2.0);
    let pad = (span * 0.12).max(0.5);
    let y_min = (min_y - pad).max(0.0);
    let y_max = max_y + pad;
    let y_mid = 0.5 * (y_min + y_max);

    let ref_line: Vec<(f64, f64)> = med_s
        .map(|m| vec![(x_min, m), (x_max, m)])
        .unwrap_or_default();

    let mut datasets = Vec::with_capacity(2);
    if !ref_line.is_empty() {
        datasets.push(
            Dataset::default()
                .marker(Marker::Braille)
                .graph_type(GraphType::Line)
                .style(Style::default().fg(Color::DarkGray))
                .data(&ref_line),
        );
    }
    datasets.push(
        Dataset::default()
            .marker(Marker::Braille)
            .graph_type(GraphType::Line)
            .style(Style::default().fg(Color::Cyan))
            .data(&series),
    );

    let x_labels = vec![
        Span::styled(format!("#{:.0}", x_min), Style::default().fg(Color::DarkGray)),
        Span::styled(format!("#{:.0}", x_mid), Style::default().fg(Color::DarkGray)),
        Span::styled(format!("#{:.0}", x_max), Style::default().fg(Color::DarkGray)),
    ];
    let y_labels = vec![
        Span::styled(format!("{y_min:4.1}s"), Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{y_mid:4.1}s"), Style::default().fg(Color::DarkGray)),
        Span::styled(format!("{y_max:4.1}s"), Style::default().fg(Color::DarkGray)),
    ];

    let chart = Chart::new(datasets)
        .block(block)
        .x_axis(
            Axis::default()
                .bounds([x_min, x_max])
                .labels(x_labels)
                .style(Style::default().fg(Color::DarkGray)),
        )
        .y_axis(
            Axis::default()
                .bounds([y_min, y_max])
                .labels(y_labels)
                .style(Style::default().fg(Color::DarkGray)),
        );

    f.render_widget(chart, area);
}

const MIN_TABLE_PANE_W: u16 = 56;
const PANE_GAP_W: u16 = 3;

fn build_run_row<'a>(
    idx: usize,
    r: &'a LogRun,
    med_s: Option<f64>,
    best_s: Option<f64>,
) -> Row<'a> {
    let tot = format_compact_ms(r.total_ms);
    let (delta_str, delta_col) = if r.is_excluded() {
        ("    -".into(), Color::DarkGray)
    } else {
        match (r.total_ms, med_s) {
            (Some(ms), Some(m)) => {
                let d = ms as f64 / 1000.0 - m;
                let c = if d <= -0.5 {
                    Color::Green
                } else if d >= 1.0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                };
                (format!("{d:+5.1}s"), c)
            }
            _ => ("    -".into(), Color::DarkGray),
        }
    };
    let load = format_compact_ms(r.load_ms);
    let ig = format_compact_ms(r.ingame_ms);

    let is_pb = if r.is_excluded() {
        false
    } else {
        match (r.total_ms, best_s) {
            (Some(ms), Some(b)) => (ms as f64 / 1000.0 - b).abs() < 0.05,
            _ => false,
        }
    };
    let mut tags = Vec::new();
    if is_pb {
        tags.push("★PB");
    }
    if r.has_stash {
        tags.push("stash");
    }
    if r.is_afk() {
        tags.push("afk");
    }
    if r.is_aborted {
        tags.push("abort");
    }
    let tag_str = tags.join(" ");
    let tag_col = if is_pb {
        Color::LightGreen
    } else if r.is_afk() {
        Color::Yellow
    } else if r.is_aborted {
        Color::Red
    } else if r.has_stash {
        Color::Magenta
    } else {
        Color::DarkGray
    };

    let load_col = if r.is_menu_afk {
        Color::Yellow
    } else {
        Color::Cyan
    };
    let ig_cell = if r.is_town_afk {
        Cell::from(ig).style(Style::default().fg(Color::Yellow))
    } else {
        Cell::from(ig)
    };

    Row::new(vec![
        Cell::from(format!("#{}", idx + 1)).style(Style::default().fg(Color::DarkGray)),
        Cell::from(r.exit_dt.format("%H:%M:%S").to_string())
            .style(Style::default().fg(Color::Gray)),
        Cell::from(tot).style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
        Cell::from(delta_str).style(Style::default().fg(delta_col)),
        Cell::from(load).style(Style::default().fg(load_col)),
        ig_cell,
        Cell::from(tag_str).style(Style::default().fg(tag_col)),
    ])
}

fn draw_runs_table(
    f: &mut Frame,
    area: Rect,
    runs: &[LogRun],
    med_s: Option<f64>,
    best_s: Option<f64>,
) {
    let block = Block::default()
        .borders(Borders::ALL)
        .title(Span::styled(" Latest Runs (newest first) ", Style::default().fg(Color::Gray)));
    let inner = block.inner(area);
    f.render_widget(block, area);

    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let rows_per_col = (inner.height - 1) as usize;
    let max_cols = ((inner.width + PANE_GAP_W) / (MIN_TABLE_PANE_W + PANE_GAP_W)).max(1) as usize;
    let needed_cols = if runs.is_empty() {
        1
    } else {
        runs.len().div_ceil(rows_per_col)
    };
    let num_cols = needed_cols.clamp(1, max_cols);

    let mut constraints = Vec::with_capacity(num_cols * 2 - 1);
    for c in 0..num_cols {
        if c > 0 {
            constraints.push(Constraint::Length(PANE_GAP_W));
        }
        constraints.push(Constraint::Fill(1));
    }
    let chunks = Layout::default()
        .direction(Direction::Horizontal)
        .constraints(constraints)
        .split(inner);

    for c in 0..num_cols {
        if c > 0 {
            let sep_area = chunks[c * 2 - 1];
            let sep_lines: Vec<Line> = (0..sep_area.height)
                .map(|_| Line::from(Span::styled(" │ ", Style::default().fg(Color::DarkGray))))
                .collect();
            f.render_widget(Paragraph::new(sep_lines), sep_area);
        }

        let pane_area = chunks[c * 2];
        let rows: Vec<Row> = runs
            .iter()
            .enumerate()
            .rev()
            .skip(c * rows_per_col)
            .take(rows_per_col)
            .map(|(idx, r)| build_run_row(idx, r, med_s, best_s))
            .collect();

        let header = Row::new(vec!["#", "Time", "Total", "Δ Med", "Load", "InGame", "Tags"])
            .style(Style::default().fg(Color::Gray).add_modifier(Modifier::BOLD));

        let table = Table::new(
            rows,
            [
                Constraint::Length(5),
                Constraint::Length(8),
                Constraint::Length(6),
                Constraint::Length(7),
                Constraint::Length(6),
                Constraint::Length(6),
                Constraint::Min(10),
            ],
        )
        .header(header);

        f.render_widget(table, pane_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;
    use ratatui::{Terminal, backend::TestBackend};

    fn sample_runs(n: usize) -> Vec<LogRun> {
        let base = NaiveDate::from_ymd_opt(2026, 4, 1)
            .unwrap()
            .and_hms_opt(8, 0, 0)
            .unwrap();
        (0..n)
            .map(|i| {
                let total_ms = if i == n - 1 {
                    57_700
                } else {
                    21_000 + ((i * 1_700) % 9_000) as i64
                };
                LogRun {
                    exit_dt: base + chrono::Duration::seconds((i as i64) * 25),
                    total_ms: Some(total_ms),
                    load_ms: Some(5_000),
                    ingame_ms: Some(total_ms - 5_000),
                    has_stash: i == n - 1,
                    is_menu_afk: false,
                    is_town_afk: false,
                    is_aborted: false,
                }
            })
            .collect()
    }

    fn buffer_lines(terminal: &Terminal<TestBackend>) -> Vec<String> {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect()
    }

    #[test]
    fn chart_layout_shrinks_to_fit_session() {
        assert_eq!(chart_bar_layout(30, 198), (3, 1, 49));
        assert_eq!(chart_bar_layout(60, 198), (2, 1, 66));
        assert_eq!(chart_bar_layout(86, 198), (1, 1, 99));
        assert_eq!(chart_bar_layout(150, 198), (1, 0, 198));
        assert_eq!(chart_bar_layout(250, 198), (1, 0, 198));
    }

    #[test]
    fn chart_renders_whole_86_run_session() {
        let runs = sample_runs(86);
        let backend = TestBackend::new(200, 14);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_chart(f, f.area(), &runs, Some(25.6), Some(21.0)))
            .unwrap();
        let lines = buffer_lines(&terminal);
        assert!(lines[0].contains("Session Runs (s) — median 25.6s"));
        let axis_line = &lines[lines.len() - 2];
        assert!(axis_line.contains("1 "));
        assert!(axis_line.contains("86"));
    }

    #[test]
    fn runs_table_uses_multicolumn_when_wide() {
        let runs = sample_runs(86);
        let backend = TestBackend::new(200, 15);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_runs_table(f, f.area(), &runs, Some(25.6), Some(21.0)))
            .unwrap();
        let lines = buffer_lines(&terminal);
        // Header row should contain 3 panes separated by │
        assert_eq!(lines[1].matches("InGame").count(), 3);
        // First data row: #86 in col 1, #74 in col 2, #62 in col 3 (12 rows per col)
        assert!(lines[2].contains("#86"));
        assert!(lines[2].contains("#74"));
        assert!(lines[2].contains("#62"));
    }

    #[test]
    fn runs_table_stays_single_column_when_narrow() {
        let runs = sample_runs(86);
        let backend = TestBackend::new(80, 15);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_runs_table(f, f.area(), &runs, Some(25.6), Some(21.0)))
            .unwrap();
        let lines = buffer_lines(&terminal);
        assert_eq!(lines[1].matches("InGame").count(), 1);
        assert!(lines[2].contains("#86"));
        assert!(!lines[2].contains("#74"));
    }

    #[test]
    fn rolling_median_ignores_single_stash_spike() {
        let mut runs = sample_runs(12);
        for r in &mut runs {
            r.total_ms = Some(24_000);
        }
        // Single 72s stash spike should not move the 10-run rolling median off 24.0s.
        runs[11].total_ms = Some(72_000);
        runs[11].has_stash = true;
        let series = rolling_median_series(&runs, ROLLING_WINDOW);
        assert_eq!(series.len(), 12);
        assert!((series.last().unwrap().1 - 24.0).abs() < 1e-6);
    }

    #[test]
    fn rolling_median_chart_renders_with_title_and_axes() {
        let runs = sample_runs(86);
        let backend = TestBackend::new(200, 8);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| draw_rolling_median(f, f.area(), &runs, Some(25.6)))
            .unwrap();
        let lines = buffer_lines(&terminal);
        assert!(lines[0].contains("Rolling Median (10-run) — now "));
        assert!(lines[lines.len() - 2].contains("#1"));
        assert!(lines[lines.len() - 2].contains("#86"));
    }

    #[test]
    fn classifies_save_dir_files() {
        assert_eq!(classify_save_file("sork.d2s", Some("sork")), Some(SaveFileKind::Char));
        assert_eq!(classify_save_file("SORK.D2S", Some("sork")), Some(SaveFileKind::Char));
        assert_eq!(classify_save_file("mule.d2s", Some("sork")), None);
        assert_eq!(classify_save_file("mule.d2s", None), Some(SaveFileKind::Char));
        assert_eq!(
            classify_save_file("Settings.json", Some("sork")),
            Some(SaveFileKind::Settings)
        );
        assert_eq!(
            classify_save_file("ModernSharedStashSoftCoreV2.d2i", Some("sork")),
            Some(SaveFileKind::SharedStash)
        );
        assert_eq!(classify_save_file("sork.ctl", Some("sork")), None);
        assert_eq!(classify_save_file("sork.ma2", Some("sork")), None);
        assert_eq!(classify_save_file("AchievementTracker.json", Some("sork")), None);
        // Multi-byte UTF-8 filenames and bare extensions must not panic.
        assert_eq!(classify_save_file("aééx", Some("sork")), None);
        assert_eq!(classify_save_file("aé.d2s", None), Some(SaveFileKind::Char));
        assert_eq!(classify_save_file(".d2s", None), None);
    }

    #[test]
    fn save_events_emit_provisional_run_and_reconcile_with_log() {
        let dir =
            std::env::temp_dir().join(format!("lk_runs_reconcile_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log_path = dir.join("blz-log.txt");

        let log_r1 = "\
12/13 18:58:00.000  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-13 17:58:00
12/13 18:58:25.067  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/13 18:58:25.107  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        fs::write(&log_path, log_r1).unwrap();

        let mut ws = WatchState::new();
        ws.refresh(&log_path, Some("sork"));
        assert_eq!(ws.runs.len(), 1);

        let dt = |sec, ms| {
            NaiveDate::from_ymd_opt(2026, 12, 13)
                .unwrap()
                .and_hms_milli_opt(18, 58, sec, ms)
                .unwrap()
        };

        // Enter-game auto-save (no Settings.json) does not emit a run.
        assert!(!ws.record_save_event(SaveFileKind::Char, dt(30, 500)));
        assert_eq!(ws.runs.len(), 1);

        // Mid-run stash save (separate cluster) marks has_stash for next exit.
        assert!(!ws.record_save_event(SaveFileKind::SharedStash, dt(45, 0)));
        assert_eq!(ws.runs.len(), 1);

        // Save & Exit burst: Char + SharedStash + Settings -> emits provisional run #2.
        assert!(!ws.record_save_event(SaveFileKind::Char, dt(54, 601)));
        assert!(!ws.record_save_event(SaveFileKind::SharedStash, dt(54, 601)));
        assert!(ws.record_save_event(SaveFileKind::Settings, dt(54, 638)));
        // Duplicate Settings modify in same cluster does not emit again.
        assert!(!ws.record_save_event(SaveFileKind::Settings, dt(54, 645)));

        assert_eq!(ws.runs.len(), 2);
        let p = &ws.runs[1];
        assert_eq!(p.total_ms, Some(29_534));
        assert_eq!(p.load_ms, None);
        assert_eq!(p.ingame_ms, None);
        assert!(p.has_stash);

        // Now blz-log.txt flushes with initial save + run #2 -> replaces provisional run seamlessly.
        let log_r2 = format!(
            "{log_r1}\
12/13 18:58:29.550  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/13 18:58:45.000  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/path in mode 4
12/13 18:58:54.601  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/13 18:58:54.638  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
"
        );
        fs::write(&log_path, log_r2).unwrap();
        ws.refresh(&log_path, Some("sork"));

        assert_eq!(ws.runs.len(), 2);
        let r2 = &ws.runs[1];
        assert_eq!(r2.total_ms, Some(29_534));
        assert_eq!(r2.load_ms, Some(4_483));
        assert_eq!(r2.ingame_ms, Some(25_051));
        assert!(r2.has_stash);

        // Late save event for the already-logged run is ignored.
        assert!(!ws.record_save_event(SaveFileKind::Char, dt(55, 500)));
        assert!(!ws.record_save_event(SaveFileKind::Settings, dt(55, 520)));
        assert_eq!(ws.runs.len(), 2);

        // New D2R launch overwrites log with >= prev_len startup lines (0 runs) -> clears session.
        let startup_only = format!(
            "12/13 20:00:00.000  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-13 19:00:00\n{}",
            "12/13 20:00:00.100  [Info/4] [<>:0]: startup noise line padding\n".repeat(20)
        );
        fs::write(&log_path, startup_only).unwrap();
        assert!(ws.refresh(&log_path, Some("sork")));
        assert!(ws.runs.is_empty());
        assert!(ws.session_start.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn live_watcher_notifies_on_log_and_symlinked_save_dir() {
        let base = std::env::temp_dir().join(format!("lk_runs_notify_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let log_dir = base.join("game");
        let real_save_dir = base.join("real_saves");
        let link_save_dir = base.join("save_link");
        fs::create_dir_all(&log_dir).unwrap();
        fs::create_dir_all(&real_save_dir).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real_save_dir, &link_save_dir).unwrap();
        #[cfg(not(unix))]
        let link_save_dir = real_save_dir.clone();

        let log_path = log_dir.join("blz-log.txt");
        let mut watcher = LiveWatcher::new(Some(&log_path), Some(&link_save_dir), Some("sork"))
            .expect("watcher");

        fs::write(&log_path, "line 1\n").unwrap();
        fs::write(real_save_dir.join("sork.d2s"), b"char").unwrap();
        fs::write(real_save_dir.join("Settings.json"), b"{}").unwrap();

        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_log = false;
        let mut saw_char = false;
        let mut saw_settings = false;
        while Instant::now() < deadline && !(saw_log && saw_char && saw_settings) {
            let (log_changed, save_events) = watcher.take_events();
            saw_log |= log_changed;
            for (kind, _) in save_events {
                match kind {
                    SaveFileKind::Char => saw_char = true,
                    SaveFileKind::Settings => saw_settings = true,
                    SaveFileKind::SharedStash => {}
                }
            }
            if !(saw_log && saw_char && saw_settings) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }

        assert!(saw_log, "expected log change notification");
        assert!(saw_char, "expected sork.d2s notification via symlinked save dir");
        assert!(saw_settings, "expected Settings.json notification via symlinked save dir");

        // With save_dir disabled (None), save-like files in live_log's dir must not emit SaveFile.
        let mut log_only = LiveWatcher::new(Some(&log_path), None, Some("sork")).expect("watcher");
        let _ = log_only.take_events();
        fs::write(log_dir.join("sork.d2s"), b"char").unwrap();
        fs::write(log_dir.join("Settings.json"), b"{}").unwrap();
        fs::write(&log_path, "line 2\n").unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut saw_log2 = false;
        let mut saw_save_leak = false;
        while Instant::now() < deadline && !saw_log2 {
            let (lc, se) = log_only.take_events();
            saw_log2 |= lc;
            saw_save_leak |= !se.is_empty();
            if !saw_log2 {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        assert!(saw_log2, "expected log notification with save_dir=None");
        assert!(!saw_save_leak, "save_dir=None must not emit SaveFile events");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn watch_state_respects_custom_and_disabled_town_afk_ms() {
        let t0 = NaiveDate::from_ymd_opt(2026, 12, 21)
            .unwrap()
            .and_hms_opt(3, 0, 0)
            .unwrap();
        let t1 = t0 + chrono::Duration::seconds(180);

        let mut ws_600 = WatchState::with_town_afk_ms(Some(600_000));
        ws_600.record_save_event(SaveFileKind::Char, t0);
        ws_600.record_save_event(SaveFileKind::Settings, t0);
        ws_600.record_save_event(SaveFileKind::Char, t1);
        ws_600.record_save_event(SaveFileKind::Settings, t1);
        assert_eq!(ws_600.runs.len(), 2);
        assert_eq!(ws_600.runs[1].total_ms, Some(180_000));
        assert!(!ws_600.runs[1].is_afk());
        assert!(!ws_600.runs[1].is_aborted);

        let mut ws_none = WatchState::with_town_afk_ms(None);
        ws_none.record_save_event(SaveFileKind::Char, t0);
        ws_none.record_save_event(SaveFileKind::Settings, t0);
        ws_none.record_save_event(SaveFileKind::Char, t1);
        ws_none.record_save_event(SaveFileKind::Settings, t1);
        assert_eq!(ws_none.runs.len(), 2);
        assert!(!ws_none.runs[1].is_afk());
    }
}
