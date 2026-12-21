use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use chrono::{Local, NaiveDate};
use notify::{EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Alignment, Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, Cell, Paragraph, Row, Table, TableState},
};

use crate::{
    AggregateSummary, DIST_BUCKETS, LogSession, SessionQuery, SessionStats, compute_drift,
    compute_stats, format_drift_plain, format_duration, mean, percentile, sparkline,
    toggle_session_hidden,
    watch::{self, LiveWatcher, WatchState},
};

const POLL_INTERVAL: Duration = Duration::from_millis(50);
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(1);

struct SourceWatcher {
    _watcher: RecommendedWatcher,
    rx: Receiver<()>,
    live_parent: PathBuf,
    watching_live: bool,
    archive_dir: PathBuf,
    watching_archive: bool,
}

impl SourceWatcher {
    fn new(archive_dir: &Path, live_log: &Path) -> Option<Self> {
        let (tx, rx) = mpsc::channel();
        let live_name = live_log.file_name().map(|n| n.to_os_string());

        let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(ev) = res else {
                let _ = tx.send(());
                return;
            };
            if matches!(ev.kind, EventKind::Access(_)) {
                return;
            }
            let relevant = ev.paths.is_empty()
                || ev.paths.iter().any(|p| {
                    let Some(name) = p.file_name() else {
                        return false;
                    };
                    if live_name.as_deref() == Some(name) {
                        return true;
                    }
                    name.to_str().is_some_and(|s| {
                        s.starts_with("blz-log")
                            && (s.ends_with(".txt") || s.ends_with(".txt.hidden"))
                    })
                });
            if relevant {
                let _ = tx.send(());
            }
        })
        .ok()?;

        let live_parent = live_log
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let watching_live = watch::resolve_watch_dir(&live_parent)
            .is_some_and(|dir| watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok());
        let watching_archive = watch::resolve_watch_dir(archive_dir)
            .is_some_and(|dir| watcher.watch(&dir, RecursiveMode::NonRecursive).is_ok());

        Some(Self {
            _watcher: watcher,
            rx,
            live_parent,
            watching_live,
            archive_dir: archive_dir.to_path_buf(),
            watching_archive,
        })
    }

    fn take_changed(&mut self) -> bool {
        let mut changed = false;
        while self.rx.try_recv().is_ok() {
            changed = true;
        }
        if !self.watching_live
            && let Some(dir) = watch::resolve_watch_dir(&self.live_parent)
        {
            self.watching_live = self
                ._watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok();
            if self.watching_live {
                changed = true;
            }
        }
        if !self.watching_archive
            && let Some(dir) = watch::resolve_watch_dir(&self.archive_dir)
        {
            self.watching_archive = self
                ._watcher
                .watch(&dir, RecursiveMode::NonRecursive)
                .is_ok();
            if self.watching_archive {
                changed = true;
            }
        }
        changed
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct SourceSnapshot {
    live: Option<FileStamp>,
    archives: Vec<(OsString, FileStamp)>,
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let meta = fs::metadata(path).ok()?;
    meta.is_file().then(|| FileStamp {
        len: meta.len(),
        modified: meta.modified().ok(),
    })
}

fn snapshot_sources(archive_dir: &Path, live_log: &Path) -> SourceSnapshot {
    let live = file_stamp(live_log);
    let mut archives = Vec::new();
    if let Ok(entries) = fs::read_dir(archive_dir) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if !name_str.starts_with("blz-log")
                || !(name_str.ends_with(".txt") || name_str.ends_with(".txt.hidden"))
            {
                continue;
            }
            if let Ok(meta) = entry.metadata()
                && meta.is_file()
            {
                archives.push((
                    name,
                    FileStamp {
                        len: meta.len(),
                        modified: meta.modified().ok(),
                    },
                ));
            }
        }
    }
    archives.sort_by(|a, b| a.0.cmp(&b.0));
    SourceSnapshot { live, archives }
}

fn ensure_live_session(sessions: &mut Vec<LogSession>, live_log: &Path) {
    if sessions.iter().any(|s| s.is_live) {
        return;
    }
    let now = Local::now().naive_local();
    sessions.push(LogSession {
        start_dt: now,
        end_dt: now,
        runs: Vec::new(),
        source: live_log.to_path_buf(),
        is_live: true,
        is_hidden: false,
    });
}

enum ViewMode {
    List,
    Watch {
        idx: usize,
        live: Option<Box<WatchState>>,
        save_watcher: Option<Box<LiveWatcher>>,
    },
}

struct BrowserApp {
    sessions: Vec<LogSession>,
    stats: Vec<SessionStats>,
    visible: Vec<usize>,
    show_hidden: bool,
    last: Option<usize>,
    summary: AggregateSummary,
    table_state: TableState,
    status_msg: Option<String>,
    mode: ViewMode,
    last_snapshot: Option<SourceSnapshot>,
}

impl BrowserApp {
    fn new(sessions: Vec<LogSession>, show_hidden: bool, last: Option<usize>) -> Self {
        let stats: Vec<SessionStats> = sessions.iter().map(|s| compute_stats(&s.runs)).collect();
        let empty = AggregateSummary::from_sessions(&[], &[]);
        let mut app = Self {
            sessions,
            stats,
            visible: Vec::new(),
            show_hidden,
            last,
            summary: empty,
            table_state: TableState::default(),
            status_msg: None,
            mode: ViewMode::List,
            last_snapshot: None,
        };
        app.rebuild_visible(None);
        app
    }

    fn hidden_count(&self) -> usize {
        self.sessions.iter().filter(|s| s.is_hidden).count()
    }

    fn rebuild_visible(&mut self, keep_real_idx: Option<usize>) {
        let prev_row = self.table_state.selected();
        let mut vis: Vec<usize> = self
            .sessions
            .iter()
            .enumerate()
            .filter_map(|(i, s)| (self.show_hidden || !s.is_hidden).then_some(i))
            .collect();
        if let Some(n) = self.last {
            let live_placeholder = vis
                .last()
                .copied()
                .filter(|&i| self.sessions[i].is_live && self.sessions[i].runs.is_empty());
            if live_placeholder.is_some() {
                vis.pop();
            }
            if vis.len() > n {
                vis = vis.split_off(vis.len() - n);
            }
            if let Some(idx) = live_placeholder {
                vis.push(idx);
            }
        }
        self.visible = vis;

        let vis_sessions: Vec<LogSession> =
            self.visible.iter().map(|&i| self.sessions[i].clone()).collect();
        let vis_stats: Vec<SessionStats> =
            self.visible.iter().map(|&i| self.stats[i].clone()).collect();
        self.summary = AggregateSummary::from_sessions(&vis_sessions, &vis_stats);

        if self.visible.is_empty() {
            self.table_state.select(None);
        } else if let Some(real) = keep_real_idx
            && let Some(pos) = self.visible.iter().position(|&i| i == real)
        {
            self.table_state.select(Some(pos));
        } else if let Some(row) = prev_row {
            self.table_state
                .select(Some(row.min(self.visible.len() - 1)));
        } else {
            self.table_state.select(Some(self.visible.len() - 1));
        }
    }

    fn selected_real_idx(&self) -> Option<usize> {
        let row = self.table_state.selected()?;
        self.visible.get(row).copied()
    }

    fn select_delta(&mut self, delta: isize) {
        if self.visible.is_empty() {
            return;
        }
        let last = self.visible.len() - 1;
        let cur = self.table_state.selected().unwrap_or(last) as isize;
        let next = (cur + delta).clamp(0, last as isize) as usize;
        self.table_state.select(Some(next));
    }

    fn select_first(&mut self) {
        if !self.visible.is_empty() {
            self.table_state.select(Some(0));
        }
    }

    fn select_last(&mut self) {
        if !self.visible.is_empty() {
            self.table_state.select(Some(self.visible.len() - 1));
        }
    }

    fn toggle_hide_selected(&mut self, query: &SessionQuery) {
        let Some(real_idx) = self.selected_real_idx() else {
            return;
        };
        match toggle_session_hidden(&mut self.sessions[real_idx]) {
            Ok(true) => {
                self.status_msg = None;
                let keep = self.show_hidden.then_some(real_idx);
                self.rebuild_visible(keep);
                self.last_snapshot = Some(snapshot_sources(&query.archive_dir, &query.live_log));
            }
            Ok(false) => {
                self.status_msg = Some("Cannot hide live session".to_string());
            }
            Err(e) => {
                self.status_msg = Some(format!("Hide failed: {e}"));
            }
        }
    }

    fn reload(&mut self, query: &SessionQuery, snap: SourceSnapshot) {
        let Ok(mut sessions) = query.load(true, true) else {
            return;
        };
        ensure_live_session(&mut sessions, &query.live_log);
        let was_at_end = self.visible.is_empty()
            || self
                .table_state
                .selected()
                .is_some_and(|row| row + 1 == self.visible.len());
        let selected_start = self.selected_real_idx().map(|i| self.sessions[i].start_dt);

        self.sessions = sessions;
        self.stats = self
            .sessions
            .iter()
            .map(|s| compute_stats(&s.runs))
            .collect();

        let keep_real_idx = if was_at_end {
            self.table_state.select(None);
            None
        } else {
            selected_start.and_then(|dt| self.sessions.iter().position(|s| s.start_dt == dt))
        };
        self.rebuild_visible(keep_real_idx);
        self.last_snapshot = Some(snap);
    }

    fn refresh_if_changed(&mut self, query: &SessionQuery) {
        let snap = snapshot_sources(&query.archive_dir, &query.live_log);
        if self.last_snapshot.as_ref() != Some(&snap) {
            self.reload(query, snap);
        }
    }

    fn toggle_show_hidden(&mut self) {
        let cur = self.selected_real_idx();
        self.show_hidden = !self.show_hidden;
        self.rebuild_visible(cur);
    }

    fn enter_selected(
        &mut self,
        live_log: &Path,
        save_dir: Option<&Path>,
        character: Option<&str>,
        town_afk_ms: Option<i64>,
    ) {
        let Some(idx) = self.selected_real_idx() else {
            return;
        };
        let (live, save_watcher) = if self.sessions[idx].is_live {
            let mut ws = WatchState::with_town_afk_ms(town_afk_ms);
            ws.refresh(live_log, character);
            let sw = save_dir
                .and_then(|dir| LiveWatcher::new(None, Some(dir), character))
                .map(Box::new);
            (Some(Box::new(ws)), sw)
        } else {
            (None, None)
        };
        self.mode = ViewMode::Watch {
            idx,
            live,
            save_watcher,
        };
    }

    fn return_to_list(&mut self, query: &SessionQuery) {
        self.mode = ViewMode::List;
        self.refresh_if_changed(query);
    }
}

pub fn run(
    mut sessions: Vec<LogSession>,
    query: &SessionQuery,
    show_hidden: bool,
    last: Option<usize>,
) -> Result<()> {
    ensure_live_session(&mut sessions, &query.live_log);
    let mut app = BrowserApp::new(sessions, show_hidden, last);
    app.last_snapshot = Some(snapshot_sources(&query.archive_dir, &query.live_log));
    let mut terminal = ratatui::init();
    let res = event_loop(&mut terminal, &mut app, query);
    ratatui::restore();
    res
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut BrowserApp,
    query: &SessionQuery,
) -> Result<()> {
    let live_log = &query.live_log;
    let character = query.character.as_deref();
    let mut watcher = SourceWatcher::new(&query.archive_dir, live_log);
    app.refresh_if_changed(query);
    let mut last_fallback_poll = Instant::now();

    loop {
        let mut fs_changed = watcher.as_mut().is_some_and(SourceWatcher::take_changed);
        if last_fallback_poll.elapsed() >= FALLBACK_POLL_INTERVAL {
            last_fallback_poll = Instant::now();
            fs_changed = true;
        }
        match &mut app.mode {
            ViewMode::List => {
                if fs_changed {
                    app.refresh_if_changed(query);
                }
            }
            ViewMode::Watch {
                live: Some(ws),
                save_watcher,
                ..
            } => {
                if fs_changed {
                    ws.refresh(live_log, character);
                }
                if let Some(sw) = save_watcher.as_mut() {
                    let (_, save_events) = sw.take_events();
                    for (kind, dt) in save_events {
                        ws.record_save_event(kind, dt);
                    }
                }
            }
            ViewMode::Watch { live: None, .. } => {}
        }

        terminal.draw(|f| draw(f, app, live_log, character))?;

        if event::poll(POLL_INTERVAL)?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let ctrl_c =
                key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL);
            if ctrl_c {
                break;
            }

            match app.mode {
                ViewMode::List => {
                    app.status_msg = None;
                    match key.code {
                        KeyCode::Char('q') | KeyCode::Esc => break,
                        KeyCode::Up | KeyCode::Char('k') => app.select_delta(-1),
                        KeyCode::Down | KeyCode::Char('j') => app.select_delta(1),
                        KeyCode::PageUp => app.select_delta(-10),
                        KeyCode::PageDown => app.select_delta(10),
                        KeyCode::Home | KeyCode::Char('g') => app.select_first(),
                        KeyCode::End | KeyCode::Char('G') => app.select_last(),
                        KeyCode::Char('h') => app.toggle_hide_selected(query),
                        KeyCode::Char('a') => app.toggle_show_hidden(),
                        KeyCode::Enter => {
                            app.enter_selected(
                                live_log,
                                query.save_dir.as_deref(),
                                character,
                                query.town_afk_ms,
                            )
                        }
                        _ => {}
                    }
                }
                ViewMode::Watch { .. } => match key.code {
                    KeyCode::Esc | KeyCode::Backspace => app.return_to_list(query),
                    KeyCode::Char('q') => break,
                    _ => {}
                },
            }
        }
    }
    Ok(())
}

fn draw(f: &mut Frame, app: &mut BrowserApp, live_log: &Path, character: Option<&str>) {
    match &app.mode {
        ViewMode::Watch { idx, live, .. } => {
            if let Some(ws) = live {
                watch::draw_session(f, ws.session_start, &ws.runs, live_log, character, true);
            } else {
                let sess = &app.sessions[*idx];
                watch::draw_session(
                    f,
                    Some(sess.start_dt),
                    &sess.runs,
                    &sess.source,
                    character,
                    true,
                );
            }
        }
        ViewMode::List => draw_list(f, app, character),
    }
}

fn rcell(text: impl Into<String>) -> Cell<'static> {
    Cell::from(Text::from(text.into()).alignment(Alignment::Right))
}

fn draw_list(f: &mut Frame, app: &mut BrowserApp, character: Option<&str>) {
    let area = f.area();
    let show_bottom = area.height >= 23;

    let constraints = if show_bottom {
        vec![
            Constraint::Length(3), // KPI strip
            Constraint::Length(3), // Time budget bar
            Constraint::Min(7),    // Sessions table
            Constraint::Length(9), // Breakdown + Distribution
            Constraint::Length(1), // Footer
        ]
    } else {
        vec![
            Constraint::Length(3), // KPI strip
            Constraint::Length(3), // Time budget bar
            Constraint::Min(5),    // Sessions table
            Constraint::Length(1), // Footer
        ]
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints(constraints)
        .split(area);

    draw_aggregate_kpis(f, chunks[0], &app.summary);
    if app.visible.is_empty() {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Time Budget ", Style::default().fg(Color::Gray)));
        let inner = block.inner(chunks[1]);
        f.render_widget(block, chunks[1]);
        let empty_msg = if app.hidden_count() > 0 {
            "No visible sessions (press 'a' to show hidden)"
        } else {
            "Waiting for sessions..."
        };
        f.render_widget(
            Paragraph::new(Span::styled(
                empty_msg,
                Style::default().fg(Color::DarkGray),
            )),
            inner,
        );
    } else {
        watch::draw_budget(f, chunks[1], &app.summary.budget);
    }

    let hidden_cnt = app.hidden_count();
    draw_sessions_table(
        f,
        chunks[2],
        &app.sessions,
        &app.stats,
        &app.visible,
        hidden_cnt,
        app.show_hidden,
        &mut app.table_state,
    );

    let footer_idx = if show_bottom {
        draw_bottom_panels(f, chunks[3], &app.summary);
        4
    } else {
        3
    };

    let char_label = character.unwrap_or("all chars");
    let hidden_info = if hidden_cnt > 0 {
        format!(" • {} hidden", hidden_cnt)
    } else {
        String::new()
    };
    let toggle_hint = if app.show_hidden {
        "a hide hidden"
    } else {
        "a show all"
    };
    let footer = if let Some(msg) = &app.status_msg {
        Paragraph::new(Line::from(vec![
            Span::styled(
                " lk_runs ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(msg.as_str(), Style::default().fg(Color::Yellow)),
        ]))
    } else if area.width < 100 {
        Paragraph::new(Line::from(vec![
            Span::styled(
                " lk_runs ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("[↑/↓ • Enter • h hide • {toggle_hint} • q quit]"),
                Style::default().fg(Color::Gray),
            ),
        ]))
    } else {
        Paragraph::new(Line::from(vec![
            Span::styled(
                " lk_runs ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(
                    "{} • {} sessions{}",
                    char_label,
                    app.summary.sessions,
                    hidden_info
                ),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!(
                    "   [↑/↓ select • Enter inspect • h hide/unhide • {toggle_hint} • q quit]"
                ),
                Style::default().fg(Color::Gray),
            ),
        ]))
    };
    f.render_widget(footer, chunks[footer_idx]);
}

fn draw_aggregate_kpis(f: &mut Frame, area: Rect, s: &AggregateSummary) {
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

    let runs_val = if s.sessions > 0 {
        format!("{} ({} sess)", s.total_runs, s.sessions)
    } else {
        "-".into()
    };

    let active_rph = if s.clean_total_s > 0.0 && !s.all_total.is_empty() {
        Some(s.all_total.len() as f64 / (s.clean_total_s / 3600.0))
    } else {
        None
    };
    let wall_rph = if s.wall_s > 0.0 && s.total_cycles > 0 {
        Some(s.total_cycles as f64 / (s.wall_s / 3600.0))
    } else {
        None
    };
    let pace_val = match (active_rph, wall_rph) {
        (Some(a), Some(w)) => format!("{a:.1}/hr ({w:.0}w)"),
        (Some(a), None) => format!("{a:.1}/hr"),
        (None, Some(w)) => format!("- ({w:.0}w)"),
        _ => "-".into(),
    };

    let med_val = if !s.all_total.is_empty() {
        let m = percentile(&s.all_total, 0.50);
        let p25 = percentile(&s.all_total, 0.25);
        let p75 = percentile(&s.all_total, 0.75);
        format!("{m:.1}s ({p25:.0}-{p75:.0})")
    } else {
        "-".into()
    };

    let best_val = s
        .all_total
        .first()
        .map(|v| format!("{v:.1}s"))
        .unwrap_or_else(|| "-".into());

    let load_val = if !s.all_clean_loads.is_empty() {
        let p10 = percentile(&s.all_clean_loads, 0.10);
        let med = percentile(&s.all_clean_loads, 0.50);
        format!("{p10:.1}s / {med:.1}s")
    } else {
        "-".into()
    };

    let drift = compute_drift(&s.all_chrono_totals);
    let afk_pct = (s.budget.total_s > 0.0)
        .then(|| (100.0 * s.budget.afk_s / s.budget.total_s).clamp(0.0, 100.0));
    let (drift_val, drift_col) = match (drift, afk_pct) {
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

    f.render_widget(watch::kpi_card(" Runs ", runs_val, Color::White), cols[0]);
    f.render_widget(watch::kpi_card(" Pace ", pace_val, Color::Cyan), cols[1]);
    f.render_widget(watch::kpi_card(" Med (IQR) ", med_val, Color::White), cols[2]);
    f.render_widget(watch::kpi_card(" Best PB ", best_val, Color::Green), cols[3]);
    f.render_widget(
        watch::kpi_card(" Load p10/med ", load_val, Color::Cyan),
        cols[4],
    );
    f.render_widget(
        watch::kpi_card(" Drift (AFK%) ", drift_val, drift_col),
        cols[5],
    );
}

#[allow(clippy::too_many_arguments)]
fn draw_sessions_table(
    f: &mut Frame,
    area: Rect,
    sessions: &[LogSession],
    stats: &[SessionStats],
    visible: &[usize],
    hidden_cnt: usize,
    show_hidden: bool,
    table_state: &mut TableState,
) {
    let header = Row::new(vec![
        Cell::from("Start"),
        rcell("Dur"),
        rcell("Runs"),
        rcell("Best"),
        rcell("Med"),
        rcell("p25-p75"),
        rcell("Load(p10)"),
        rcell("InGame"),
        rcell("Run/h"),
        rcell("Wall/h"),
        rcell("AFK%"),
        rcell("Drift"),
    ])
    .style(Style::default().fg(Color::Gray).add_modifier(Modifier::BOLD));

    let mut prev_date: Option<NaiveDate> = None;
    let rows: Vec<Row> = visible
        .iter()
        .map(|&idx| {
            let s = &sessions[idx];
            let st = &stats[idx];
            let start_cell = if s.is_live && s.runs.is_empty() {
                Cell::from("live (waiting)   ●").style(Style::default().fg(Color::Cyan))
            } else {
                let date = s.start_dt.date();
                let start_str = if prev_date == Some(date) {
                    format!("           {}", s.start_dt.format("%H:%M"))
                } else {
                    prev_date = Some(date);
                    s.start_dt.format("%Y-%m-%d %H:%M").to_string()
                };
                if s.is_live {
                    Cell::from(format!("{start_str} ●")).style(Style::default().fg(Color::Cyan))
                } else if s.is_hidden {
                    Cell::from(format!("{start_str} H"))
                        .style(Style::default().fg(Color::DarkGray))
                } else {
                    Cell::from(start_str)
                }
            };

            let dur_cell = if s.runs.is_empty() {
                rcell("-").style(Style::default().fg(Color::DarkGray))
            } else {
                rcell(format_duration(st.active_s.round() as i64))
            };
            let runs_cell = if s.runs.is_empty() {
                rcell("0").style(Style::default().fg(Color::DarkGray))
            } else {
                rcell(s.runs.len().to_string())
            };

            let best_cell = match st.best_s {
                Some(v) => rcell(format!("{v:.1}s")).style(Style::default().fg(Color::Green)),
                None => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let med_cell = match st.med_s {
                Some(v) => rcell(format!("{v:.1}s"))
                    .style(Style::default().add_modifier(Modifier::BOLD)),
                None => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let iqr_cell = match (st.p25_s, st.p75_s) {
                (Some(a), Some(b)) => rcell(format!("{a:.1}-{b:.1}")),
                _ => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let load_cell = match (st.load_med_s, st.load_p10_s) {
                (Some(m), Some(p)) => {
                    rcell(format!("{m:.1}({p:.1})")).style(Style::default().fg(Color::Cyan))
                }
                _ => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let ig_cell = match st.ingame_med_s {
                Some(v) => rcell(format!("{v:.1}s")),
                None => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let rph_cell = if st.rph > 0.0 {
                rcell(format!("{:.1}", st.rph))
            } else {
                rcell("-").style(Style::default().fg(Color::DarkGray))
            };
            let wall_rph_cell = if st.wall_rph > 0.0 {
                rcell(format!("{:.1}", st.wall_rph)).style(Style::default().fg(Color::DarkGray))
            } else {
                rcell("-").style(Style::default().fg(Color::DarkGray))
            };
            let afk_cell = match st.afk_pct {
                Some(p) if p <= 10.0 => {
                    rcell(format!("{p:.0}%")).style(Style::default().fg(Color::Green))
                }
                Some(p) if p > 25.0 => {
                    rcell(format!("{p:.0}%")).style(Style::default().fg(Color::Yellow))
                }
                Some(p) => rcell(format!("{p:.0}%")),
                None => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };
            let drift_cell = match st.drift_s {
                Some(d) if d <= -0.3 => rcell(format_drift_plain(Some(d)))
                    .style(Style::default().fg(Color::Green)),
                Some(d) if d >= 0.5 => rcell(format_drift_plain(Some(d)))
                    .style(Style::default().fg(Color::Yellow)),
                Some(d) => rcell(format_drift_plain(Some(d)))
                    .style(Style::default().fg(Color::DarkGray)),
                None => rcell("-").style(Style::default().fg(Color::DarkGray)),
            };

            Row::new(vec![
                start_cell,
                dur_cell,
                runs_cell,
                best_cell,
                med_cell,
                iqr_cell,
                load_cell,
                ig_cell,
                rph_cell,
                wall_rph_cell,
                afk_cell,
                drift_cell,
            ])
        })
        .collect();

    let shown_hidden = visible.iter().filter(|&&i| sessions[i].is_hidden).count();
    let title = if show_hidden && shown_hidden > 0 {
        format!(" Sessions (all, {shown_hidden} hidden) ")
    } else if !show_hidden && hidden_cnt > 0 {
        format!(" Sessions ({hidden_cnt} hidden — press 'a' to show) ")
    } else {
        " Sessions ".to_string()
    };

    let table = Table::new(
        rows,
        [
            Constraint::Length(18),
            Constraint::Length(9),
            Constraint::Length(5),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(11),
            Constraint::Length(10),
            Constraint::Length(7),
            Constraint::Length(6),
            Constraint::Length(6),
            Constraint::Length(5),
            Constraint::Min(6),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(title, Style::default().fg(Color::Gray))),
    )
    .row_highlight_style(
        Style::default()
            .bg(Color::Indexed(236))
            .add_modifier(Modifier::BOLD),
    )
    .highlight_symbol("▸ ");

    f.render_stateful_widget(table, area, table_state);
}

fn bucket_color(lo: f64) -> Color {
    if lo < 20.0 {
        Color::LightGreen
    } else if lo < 23.0 {
        Color::Green
    } else if lo < 28.0 {
        Color::Cyan
    } else if lo < 32.0 {
        Color::Blue
    } else if lo < 45.0 {
        Color::Yellow
    } else {
        Color::Magenta
    }
}

fn draw_bottom_panels(f: &mut Frame, area: Rect, s: &AggregateSummary) {
    let show_dist = area.width >= 108 && s.clean_total_s > 0.0;
    let (left_area, right_area) = if show_dist {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(area);
        (cols[0], Some(cols[1]))
    } else {
        (area, None)
    };

    let lbl = |t: &'static str| Span::styled(format!("{t:<9}"), Style::default().fg(Color::DarkGray));
    let sep = || Span::styled(" • ", Style::default().fg(Color::DarkGray));

    let mut lines: Vec<Line> = Vec::new();

    // Time row
    let mut time_spans = vec![
        lbl("Time"),
        Span::styled(
            format!("{} active", format_duration(s.active_s.round() as i64)),
            Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
        ),
    ];
    if s.wall_s > 0.0 {
        time_spans.push(sep());
        time_spans.push(Span::styled(
            format!("{} wall", format_duration(s.wall_s.round() as i64)),
            Style::default().fg(Color::Gray),
        ));
    }
    if s.budget.total_s > 0.0 && (s.budget.afk_s >= 1.0 || s.total_afk_count > 0) {
        let afk_pct = (100.0 * s.budget.afk_s / s.budget.total_s).clamp(0.0, 100.0);
        let pct_str = if afk_pct > 0.0 && afk_pct < 1.0 {
            "<1%".to_string()
        } else {
            format!("{afk_pct:.0}%")
        };
        let afk_txt = if s.total_afk_count > 0 {
            format!("{pct_str} afk ({})", s.total_afk_count)
        } else {
            format!("{pct_str} afk")
        };
        time_spans.push(sep());
        time_spans.push(Span::styled(afk_txt, Style::default().fg(Color::Yellow)));
    } else if s.total_afk_count > 0 {
        time_spans.push(sep());
        time_spans.push(Span::styled(
            format!("{} afk", s.total_afk_count),
            Style::default().fg(Color::Yellow),
        ));
    }
    lines.push(Line::from(time_spans));

    // Cycle row (fixed-width cells so Cycle / In-Game / Load align vertically)
    if !s.all_total.is_empty() {
        lines.push(Line::from(vec![
            lbl("Cycle"),
            Span::styled("mean ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", mean(&s.all_total)),
                Style::default().fg(Color::White),
            ),
            sep(),
            Span::styled("p25 ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!("{:4.1}s", percentile(&s.all_total, 0.25))),
            sep(),
            Span::styled("med ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", percentile(&s.all_total, 0.50)),
                Style::default().fg(Color::White).add_modifier(Modifier::BOLD),
            ),
            sep(),
            Span::styled("p75 ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!("{:4.1}s", percentile(&s.all_total, 0.75))),
        ]));
    }

    // In-Game row
    if !s.all_ingame.is_empty() {
        lines.push(Line::from(vec![
            lbl("In-Game"),
            Span::styled("min  ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", s.all_ingame[0]),
                Style::default().fg(Color::Green),
            ),
            sep(),
            Span::styled("p25 ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!("{:4.1}s", percentile(&s.all_ingame, 0.25))),
            sep(),
            Span::styled("med ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", percentile(&s.all_ingame, 0.50)),
                Style::default().fg(Color::White),
            ),
            sep(),
            Span::styled("p75 ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!("{:4.1}s", percentile(&s.all_ingame, 0.75))),
        ]));
    }

    // Load row
    if !s.all_clean_loads.is_empty() {
        lines.push(Line::from(vec![
            lbl("Load"),
            Span::styled("min  ", Style::default().fg(Color::DarkGray)),
            Span::raw(format!("{:4.1}s", s.all_clean_loads[0])),
            sep(),
            Span::styled("p10 ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", percentile(&s.all_clean_loads, 0.10)),
                Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD),
            ),
            sep(),
            Span::styled("med ", Style::default().fg(Color::DarkGray)),
            Span::styled(
                format!("{:4.1}s", percentile(&s.all_clean_loads, 0.50)),
                Style::default().fg(Color::Cyan),
            ),
        ]));
    }

    // Stash row
    if !s.clean_total.is_empty() && !s.stash_total.is_empty() {
        lines.push(Line::from(vec![
            lbl("Stash"),
            Span::styled(
                format!("{} clean", s.clean_total.len()),
                Style::default().fg(Color::Green),
            ),
            Span::styled(
                format!(" ({:.1}s)", percentile(&s.clean_total, 0.50)),
                Style::default().fg(Color::Gray),
            ),
            sep(),
            Span::styled(
                format!("{} stash", s.stash_total.len()),
                Style::default().fg(Color::Magenta),
            ),
            Span::styled(
                format!(" ({:.1}s)", percentile(&s.stash_total, 0.50)),
                Style::default().fg(Color::Gray),
            ),
        ]));
    }

    // Trend sparkline row
    if !s.all_chrono_totals.is_empty() {
        let spark_w = left_area.width.saturating_sub(26).clamp(12, 36) as usize;
        let drift = compute_drift(&s.all_chrono_totals);
        let drift_col = match drift {
            Some(d) if d <= -0.3 => Color::Green,
            Some(d) if d >= 0.5 => Color::Yellow,
            _ => Color::DarkGray,
        };
        lines.push(Line::from(vec![
            lbl("Trend"),
            Span::styled(
                sparkline(&s.all_chrono_totals, spark_w),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw("  "),
            Span::styled(format_drift_plain(drift), Style::default().fg(drift_col)),
        ]));
    }

    let breakdown = Paragraph::new(lines).block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Breakdown ", Style::default().fg(Color::Gray))),
    );
    f.render_widget(breakdown, left_area);

    if let Some(dist_area) = right_area {
        let bar_w = dist_area.width.saturating_sub(24).clamp(6, 24) as usize;
        let dist_lines: Vec<Line> = DIST_BUCKETS
            .iter()
            .filter_map(|&(lo, hi, label)| {
                let cnt = s.all_total.iter().filter(|&&d| d >= lo && d < hi).count();
                if cnt == 0 {
                    return None;
                }
                let pct = 100.0 * cnt as f64 / s.all_total.len() as f64;
                let filled = ((pct / 100.0) * bar_w as f64)
                    .round()
                    .clamp(0.0, bar_w as f64) as usize;
                let empty = bar_w.saturating_sub(filled);
                Some(Line::from(vec![
                    Span::styled(label, Style::default().fg(Color::Gray)),
                    Span::raw(" "),
                    Span::styled("█".repeat(filled), Style::default().fg(bucket_color(lo))),
                    Span::styled("░".repeat(empty), Style::default().fg(Color::DarkGray)),
                    Span::styled(format!(" {:>4}", cnt), Style::default().fg(Color::White)),
                    Span::styled(
                        format!(" ({:4.1}%)", pct),
                        Style::default().fg(Color::DarkGray),
                    ),
                ]))
            })
            .collect();

        let dist_widget = Paragraph::new(dist_lines).block(
            Block::default().borders(Borders::ALL).title(Span::styled(
                " Distribution ",
                Style::default().fg(Color::Gray),
            )),
        );
        f.render_widget(dist_widget, dist_area);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LogRun;
    use chrono::NaiveDate;
    use ratatui::{Terminal, backend::TestBackend};
    use std::path::PathBuf;

    fn sample_session() -> LogSession {
        let base = NaiveDate::from_ymd_opt(2026, 12, 12)
            .unwrap()
            .and_hms_opt(18, 0, 0)
            .unwrap();
        let runs = vec![
            LogRun {
                exit_dt: base,
                total_ms: None,
                load_ms: None,
                ingame_ms: Some(18_000),
                has_stash: false,
                is_menu_afk: false,
                is_town_afk: false,
                is_aborted: false,
            },
            LogRun {
                exit_dt: base + chrono::Duration::seconds(22),
                total_ms: Some(22_000),
                load_ms: Some(4_500),
                ingame_ms: Some(17_500),
                has_stash: false,
                is_menu_afk: false,
                is_town_afk: false,
                is_aborted: false,
            },
            LogRun {
                exit_dt: base + chrono::Duration::seconds(58),
                total_ms: Some(36_000),
                load_ms: Some(18_000),
                ingame_ms: Some(18_000),
                has_stash: false,
                is_menu_afk: true,
                is_town_afk: false,
                is_aborted: false,
            },
        ];
        LogSession {
            start_dt: base,
            end_dt: base + chrono::Duration::seconds(58),
            runs,
            source: PathBuf::from("/tmp/blz-log-test.txt"),
            is_live: false,
            is_hidden: false,
        }
    }

    fn buffer_text(terminal: &Terminal<TestBackend>) -> String {
        let buf = terminal.backend().buffer();
        (0..buf.area.height)
            .map(|y| {
                (0..buf.area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn test_query(archive_dir: PathBuf, live_log: PathBuf) -> SessionQuery {
        SessionQuery {
            archive_dir,
            live_log,
            save_dir: None,
            character: Some("sork".to_string()),
            min_runs: 1,
            days: None,
            since: None,
            until: None,
            town_afk_ms: Some(crate::TOWN_AFK_MS),
        }
    }

    fn sample_log(hour: u32, runs: usize) -> String {
        let mut out = format!(
            "12/12 {hour:02}:00:00.000  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-12 {hour:02}:00:00\n"
        );
        for i in 0..runs {
            let total_s = 10 + i * 25;
            let m = total_s / 60;
            let s = total_s % 60;
            out.push_str(&format!(
                "12/12 {hour:02}:{m:02}:{s:02}.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4\n"
            ));
            out.push_str(&format!(
                "12/12 {hour:02}:{m:02}:{s:02}.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4\n"
            ));
        }
        out
    }

    #[test]
    fn browser_renders_list_and_switches_to_watch_and_back() {
        let mut app = BrowserApp::new(vec![sample_session()], false, None);
        let live_log = PathBuf::from("/tmp/blz-log-nonexistent.txt");
        let query = test_query(PathBuf::from("/tmp/lk_runs_nonexistent_dir"), live_log.clone());
        app.last_snapshot = Some(snapshot_sources(&query.archive_dir, &query.live_log));
        let backend = TestBackend::new(140, 32);
        let mut terminal = Terminal::new(backend).unwrap();

        terminal
            .draw(|f| draw(f, &mut app, &live_log, Some("sork")))
            .unwrap();
        let list_txt = buffer_text(&terminal);
        assert!(list_txt.contains("Sessions"));
        assert!(list_txt.contains("AFK%"));
        assert!(list_txt.contains("Wall/h"));
        assert!(list_txt.contains("Enter inspect"));
        assert!(list_txt.contains("h hide/unhide"));

        app.enter_selected(&live_log, None, Some("sork"), Some(crate::TOWN_AFK_MS));
        terminal
            .draw(|f| draw(f, &mut app, &live_log, Some("sork")))
            .unwrap();
        let watch_txt = buffer_text(&terminal);
        assert!(watch_txt.contains("Drift (AFK%)"));
        assert!(watch_txt.contains("Esc back"));

        app.return_to_list(&query);
        assert!(matches!(app.mode, ViewMode::List));
    }

    #[test]
    fn hide_unhide_and_show_all_renames_file_and_updates_visible() {
        let dir = std::env::temp_dir().join(format!("lk_runs_hide_test_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("blz-log-2026-12-12_180000.txt");
        std::fs::write(&file, "dummy").unwrap();
        let query = test_query(dir.clone(), dir.join("live-blz-log.txt"));

        let mut sess = sample_session();
        sess.source = file.clone();

        let mut app = BrowserApp::new(vec![sess], false, None);
        assert_eq!(app.visible.len(), 1);

        // Hide -> renamed to .hidden and removed from visible list
        app.toggle_hide_selected(&query);
        let hidden_file = dir.join("blz-log-2026-12-12_180000.txt.hidden");
        assert!(!file.exists());
        assert!(hidden_file.exists());
        assert_eq!(app.visible.len(), 0);
        assert_eq!(app.hidden_count(), 1);

        // Show all -> hidden session reappears
        app.toggle_show_hidden();
        assert_eq!(app.visible.len(), 1);

        // Unhide -> renamed back to .txt
        app.toggle_hide_selected(&query);
        assert!(file.exists());
        assert!(!hidden_file.exists());
        assert_eq!(app.hidden_count(), 0);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn list_updates_when_client_reopens_and_preserves_selection() {
        let root = std::env::temp_dir().join(format!("lk_runs_reopen_test_{}", std::process::id()));
        let archive_dir = root.join("archive");
        let live_log = root.join("blz-log.txt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&archive_dir).unwrap();

        // Start with 1 archived session (18:00) and 1 live session (19:00)
        std::fs::write(archive_dir.join("blz-log-2026-12-12_180000.txt"), sample_log(18, 2))
            .unwrap();
        std::fs::write(&live_log, sample_log(19, 2)).unwrap();

        let query = test_query(archive_dir.clone(), live_log.clone());
        let initial = query.load(true, true).unwrap();
        assert_eq!(initial.len(), 2);

        let mut app = BrowserApp::new(initial, false, None);
        app.last_snapshot = Some(snapshot_sources(&archive_dir, &live_log));
        assert_eq!(app.selected_real_idx(), Some(1));
        assert!(app.sessions[1].is_live);

        // Reopen client: 19:00 is archived, live log is truncated to header only (0 runs)
        std::fs::write(archive_dir.join("blz-log-2026-12-12_190000.txt"), sample_log(19, 2))
            .unwrap();
        std::fs::write(&live_log, sample_log(20, 0)).unwrap();

        app.refresh_if_changed(&query);
        // Permanent live row stays at the bottom with 0 runs, and selection follows it
        assert_eq!(app.sessions.len(), 3);
        assert!(!app.sessions[1].is_live);
        assert!(app.sessions[2].is_live);
        assert!(app.sessions[2].runs.is_empty());
        assert_eq!(app.selected_real_idx(), Some(2));
        assert_eq!(app.summary.sessions, 2);

        // Pressing Enter on the 0-run live row opens live watch and populates when run #1 arrives
        app.enter_selected(&live_log, None, Some("sork"), Some(crate::TOWN_AFK_MS));
        std::fs::write(&live_log, sample_log(20, 1)).unwrap();
        if let ViewMode::Watch { live: Some(ws), .. } = &mut app.mode {
            ws.refresh(&live_log, Some("sork"));
            assert_eq!(ws.runs.len(), 1);
        } else {
            panic!("expected live watch mode");
        }
        app.return_to_list(&query);
        assert_eq!(app.sessions.len(), 3);
        assert!(app.sessions[2].is_live);
        assert_eq!(app.sessions[2].runs.len(), 1);
        assert_eq!(app.selected_real_idx(), Some(2));
        assert_eq!(app.summary.sessions, 3);

        // Scroll up to the first session (18:00), then complete more runs in live session
        app.select_first();
        assert_eq!(app.selected_real_idx(), Some(0));
        std::fs::write(&live_log, sample_log(20, 3)).unwrap();

        app.refresh_if_changed(&query);
        assert_eq!(app.sessions[2].runs.len(), 3);
        // Selection stays on the 18:00 session while browsing history
        assert_eq!(app.selected_real_idx(), Some(0));

        // Enter watch on live session, reopen client again, return to list -> archived + new live row
        app.select_last();
        app.enter_selected(&live_log, None, Some("sork"), Some(crate::TOWN_AFK_MS));
        std::fs::write(archive_dir.join("blz-log-2026-12-12_200000.txt"), sample_log(20, 3))
            .unwrap();
        std::fs::write(&live_log, sample_log(21, 1)).unwrap();

        app.return_to_list(&query);
        assert_eq!(app.sessions.len(), 4);
        assert!(!app.sessions[2].is_live);
        assert!(app.sessions[3].is_live);
        assert_eq!(app.selected_real_idx(), Some(3));

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn source_watcher_notifies_on_archive_and_live_changes() {
        let root = std::env::temp_dir().join(format!("lk_runs_watch_test_{}", std::process::id()));
        let archive_dir = root.join("archive");
        let live_log = root.join("blz-log.txt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::write(&live_log, sample_log(18, 1)).unwrap();

        let mut watcher = SourceWatcher::new(&archive_dir, &live_log).expect("watcher");
        let _ = watcher.take_changed();

        // New archived log triggers notification
        std::fs::write(archive_dir.join("blz-log-2026-12-12_180000.txt"), sample_log(18, 1))
            .unwrap();
        assert!(
            watcher.rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "expected notify event for archived log"
        );
        let _ = watcher.take_changed();

        // Updating live log triggers notification
        std::fs::write(&live_log, sample_log(19, 1)).unwrap();
        assert!(
            watcher.rx.recv_timeout(Duration::from_secs(2)).is_ok(),
            "expected notify event for live log"
        );

        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn last_filter_keeps_live_placeholder_without_stealing_a_slot() {
        let mut sessions = vec![sample_session(), sample_session()];
        sessions[1].start_dt = sessions[0].start_dt + chrono::Duration::hours(1);
        ensure_live_session(&mut sessions, Path::new("/tmp/blz-log-nonexistent.txt"));
        assert_eq!(sessions.len(), 3);

        let app = BrowserApp::new(sessions, false, Some(1));
        // --last 1 keeps the 1 most recent real session + the 0-run live placeholder
        assert_eq!(app.visible, vec![1, 2]);
        assert_eq!(app.summary.sessions, 1);
    }

    #[test]
    fn until_filter_is_not_bypassed_by_live_placeholder() {
        let root = std::env::temp_dir().join(format!("lk_runs_until_test_{}", std::process::id()));
        let archive_dir = root.join("archive");
        let live_log = root.join("blz-log.txt");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&archive_dir).unwrap();
        std::fs::write(&live_log, sample_log(19, 2)).unwrap();

        let mut query = test_query(archive_dir, live_log.clone());
        query.until = Some(NaiveDate::from_ymd_opt(2026, 12, 1).unwrap());

        let mut sessions = query.load(true, true).unwrap();
        ensure_live_session(&mut sessions, &live_log);
        assert_eq!(sessions.len(), 1);
        assert!(sessions[0].is_live);
        assert!(sessions[0].runs.is_empty());

        let _ = std::fs::remove_dir_all(&root);
    }
}
