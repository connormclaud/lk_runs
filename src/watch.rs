use std::fs;
use std::path::Path;
use std::time::{Duration, SystemTime};

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDateTime};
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
    LogRun, TimeBudget, compute_stats, format_compact_ms, format_duration, parse_blz_log_str,
    time_budget,
};

pub(crate) struct WatchState {
    pub(crate) session_start: Option<NaiveDateTime>,
    pub(crate) runs: Vec<LogRun>,
    last_stamp: Option<(u64, Option<SystemTime>)>,
}

impl WatchState {
    pub(crate) fn new() -> Self {
        Self {
            session_start: None,
            runs: Vec::new(),
            last_stamp: None,
        }
    }

    pub(crate) fn refresh(&mut self, live_log: &Path, character: Option<&str>) {
        let Ok(meta) = fs::metadata(live_log) else {
            if self.last_stamp.is_some() {
                self.session_start = None;
                self.runs.clear();
                self.last_stamp = None;
            }
            return;
        };
        let len = meta.len();
        let stamp = (len, meta.modified().ok());
        if self.last_stamp == Some(stamp) {
            return;
        }
        let truncated = self.last_stamp.is_some_and(|(prev_len, _)| len < prev_len);

        let Ok(content) = fs::read_to_string(live_log) else {
            return;
        };
        self.last_stamp = Some(stamp);
        let fallback_year = Local::now().year();
        if let Some(sess) = parse_blz_log_str(&content, character, fallback_year) {
            self.session_start = Some(sess.start_dt);
            self.runs = sess.runs;
        } else if truncated {
            self.session_start = None;
            self.runs.clear();
        }
    }
}

pub fn run(live_log: &Path, character: Option<&str>) -> Result<()> {
    let mut state = WatchState::new();
    state.refresh(live_log, character);

    let mut terminal = ratatui::init();
    let res = event_loop(&mut terminal, &mut state, live_log, character);
    ratatui::restore();
    res
}

fn event_loop(
    terminal: &mut ratatui::DefaultTerminal,
    state: &mut WatchState,
    live_log: &Path,
    character: Option<&str>,
) -> Result<()> {
    loop {
        state.refresh(live_log, character);
        terminal.draw(|f| draw(f, state, live_log, character))?;

        if event::poll(Duration::from_millis(250))?
            && let Event::Key(key) = event::read()?
            && key.kind == KeyEventKind::Press
        {
            let quit = matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                || (key.code == KeyCode::Char('c')
                    && key.modifiers.contains(KeyModifiers::CONTROL));
            if quit {
                break;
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
    let label = format!(" Load {:.0}% | InGame {:.0}% | {}", load_pct, ig_pct, afk_txt);
    let bar_w = inner.width.saturating_sub(label.len() as u16 + 1) as usize;

    let w_load = ((load_pct / 100.0) * bar_w as f64).round() as usize;
    let w_afk = (((afk_pct / 100.0) * bar_w as f64).round() as usize).min(bar_w.saturating_sub(w_load));
    let w_ig = bar_w.saturating_sub(w_load + w_afk);

    let line = Line::from(vec![
        Span::styled("█".repeat(w_load), Style::default().fg(Color::Cyan)),
        Span::styled("█".repeat(w_ig), Style::default().fg(Color::Green)),
        Span::styled("█".repeat(w_afk), Style::default().fg(Color::Yellow)),
        Span::styled(format!(" Load {:.0}%", load_pct), Style::default().fg(Color::Cyan)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("InGame {:.0}%", ig_pct), Style::default().fg(Color::Green)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(afk_txt, Style::default().fg(Color::Yellow)),
    ]);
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
            (!r.is_afk())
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
            (!r.is_afk())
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
    let (delta_str, delta_col) = if r.is_afk() {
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

    let is_pb = if r.is_afk() {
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
    let tag_str = tags.join(" ");
    let tag_col = if is_pb {
        Color::LightGreen
    } else if r.is_afk() {
        Color::Yellow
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
                Constraint::Length(6),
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
}
