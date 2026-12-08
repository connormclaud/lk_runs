use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::Result;
use chrono::{Datelike, Local, NaiveDateTime};
use ratatui::{
    Frame,
    crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers},
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Bar, BarChart, BarGroup, Block, Borders, Cell, Paragraph, Row, Table},
};

use crate::{LogRun, TimeBudget, compute_stats, parse_blz_log_str, time_budget};

struct WatchState {
    session_start: Option<NaiveDateTime>,
    runs: Vec<LogRun>,
    last_len: Option<u64>,
}

impl WatchState {
    fn new() -> Self {
        Self {
            session_start: None,
            runs: Vec::new(),
            last_len: None,
        }
    }

    fn refresh(&mut self, live_log: &Path, character: &str) {
        let Ok(meta) = fs::metadata(live_log) else {
            return;
        };
        let len = meta.len();
        if self.last_len == Some(len) {
            return;
        }
        let truncated = self.last_len.is_some_and(|prev| len < prev);
        self.last_len = Some(len);

        let Ok(content) = fs::read_to_string(live_log) else {
            return;
        };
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

pub fn run(live_log: &Path, character: &str) -> Result<()> {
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
    character: &str,
) -> Result<()> {
    loop {
        state.refresh(live_log, character);
        terminal.draw(|f| draw(f, state, live_log, character))?;

        if event::poll(Duration::from_millis(250))? {
            if let Event::Key(key) = event::read()? {
                if key.kind == KeyEventKind::Press {
                    let quit = matches!(key.code, KeyCode::Char('q') | KeyCode::Esc)
                        || (key.code == KeyCode::Char('c')
                            && key.modifiers.contains(KeyModifiers::CONTROL));
                    if quit {
                        break;
                    }
                }
            }
        }
    }
    Ok(())
}

fn draw(f: &mut Frame, state: &WatchState, live_log: &Path, character: &str) {
    let area = f.area();
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(3), // KPI strip
            Constraint::Length(3), // Time budget bar
            Constraint::Min(9),    // BarChart
            Constraint::Min(8),    // Recent runs table
            Constraint::Length(1), // Footer
        ])
        .split(area);

    let st = compute_stats(&state.runs);
    let budget = time_budget(&state.runs);

    draw_kpis(f, rows[0], &state.runs, &st);
    draw_budget(f, rows[1], &budget);
    draw_chart(f, rows[2], &state.runs, st.med_s, st.best_s);
    draw_runs_table(f, rows[3], &state.runs, st.med_s, st.best_s);

    let sess_str = state
        .session_start
        .map(|d| d.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| "waiting for runs...".to_string());
    let footer = Paragraph::new(Line::from(vec![
        Span::styled(" lk_runs ", Style::default().fg(Color::Cyan).add_modifier(Modifier::BOLD)),
        Span::styled(
            format!("{} • {} • {}", character, sess_str, live_log.display()),
            Style::default().fg(Color::DarkGray),
        ),
        Span::styled("   [q / Ctrl-C to quit]", Style::default().fg(Color::Gray)),
    ]));
    f.render_widget(footer, rows[4]);
}

fn kpi_card(title: &str, value: String, color: Color) -> Paragraph<'_> {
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

    let runs_val = format!("{}", runs.len());
    let pace_val = if st.rph > 0.0 {
        format!("{:.1}/hr", st.rph)
    } else {
        "-".into()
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
    let (drift_val, drift_col) = match (st.drift_s, st.active_pct) {
        (Some(d), Some(act)) => {
            let c = if d <= -0.3 {
                Color::Green
            } else if d >= 0.5 {
                Color::Yellow
            } else {
                Color::Gray
            };
            (format!("{d:+.1}s ({act:.0}%)"), c)
        }
        (None, Some(act)) => (format!("- ({act:.0}%)"), Color::Gray),
        _ => ("-".into(), Color::DarkGray),
    };

    f.render_widget(kpi_card(" Runs ", runs_val, Color::White), cols[0]);
    f.render_widget(kpi_card(" Pace ", pace_val, Color::Cyan), cols[1]);
    f.render_widget(kpi_card(" Med (IQR) ", med_val, Color::White), cols[2]);
    f.render_widget(kpi_card(" Best PB ", best_val, Color::Green), cols[3]);
    f.render_widget(kpi_card(" Load p10/med ", load_val, Color::Cyan), cols[4]);
    f.render_widget(kpi_card(" Drift (Act%) ", drift_val, drift_col), cols[5]);
}

fn draw_budget(f: &mut Frame, area: Rect, b: &TimeBudget) {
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
    let pause_pct = 100.0 * b.pause_s / b.total_s;

    let label = format!(
        " Load {:.0}% | InGame {:.0}% | Pause {:.0}%",
        load_pct, ig_pct, pause_pct
    );
    let bar_w = inner.width.saturating_sub(label.len() as u16 + 1) as usize;

    let w_load = ((load_pct / 100.0) * bar_w as f64).round() as usize;
    let w_pause = ((pause_pct / 100.0) * bar_w as f64).round() as usize;
    let w_ig = bar_w.saturating_sub(w_load + w_pause);

    let line = Line::from(vec![
        Span::styled("█".repeat(w_load), Style::default().fg(Color::Cyan)),
        Span::styled("█".repeat(w_ig), Style::default().fg(Color::Green)),
        Span::styled("█".repeat(w_pause), Style::default().fg(Color::Yellow)),
        Span::styled(format!(" Load {:.0}%", load_pct), Style::default().fg(Color::Cyan)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("InGame {:.0}%", ig_pct), Style::default().fg(Color::Green)),
        Span::styled(" | ", Style::default().fg(Color::DarkGray)),
        Span::styled(format!("Pause {:.0}%", pause_pct), Style::default().fg(Color::Yellow)),
    ]);
    f.render_widget(Paragraph::new(line), inner);
}

fn draw_chart(
    f: &mut Frame,
    area: Rect,
    runs: &[LogRun],
    med_s: Option<f64>,
    best_s: Option<f64>,
) {
    let title = match med_s {
        Some(m) => format!(" Recent Runs (s) — median {m:.1}s "),
        None => " Recent Runs (s) ".to_string(),
    };

    let timed: Vec<(usize, &LogRun, f64)> = runs
        .iter()
        .enumerate()
        .filter_map(|(i, r)| r.total_ms.map(|ms| (i + 1, r, ms as f64 / 1000.0)))
        .collect();

    let bar_width: u16 = 3;
    let bar_gap: u16 = 1;
    let max_bars = ((area.width.saturating_sub(2)) / (bar_width + bar_gap)).max(1) as usize;
    let start = timed.len().saturating_sub(max_bars);

    let bars: Vec<Bar> = timed[start..]
        .iter()
        .map(|(num, r, sec)| {
            let is_pb = best_s.is_some_and(|b| (*sec - b).abs() < 0.05);
            let color = if is_pb {
                Color::LightGreen
            } else if r.is_menu_pause {
                Color::Yellow
            } else if r.has_stash {
                Color::Magenta
            } else if med_s.is_some_and(|m| *sec <= m) {
                Color::Green
            } else {
                Color::Cyan
            };
            Bar::default()
                .value((sec * 10.0).round() as u64)
                .label(Line::from(format!("{num}")))
                .text_value(format!("{:.0}", sec))
                .style(Style::default().fg(color))
        })
        .collect();

    let chart = BarChart::default()
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(Span::styled(title, Style::default().fg(Color::Gray))),
        )
        .data(BarGroup::default().bars(&bars))
        .bar_width(bar_width)
        .bar_gap(bar_gap)
        .value_style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD));

    f.render_widget(chart, area);
}

fn draw_runs_table(
    f: &mut Frame,
    area: Rect,
    runs: &[LogRun],
    med_s: Option<f64>,
    best_s: Option<f64>,
) {
    let max_rows = area.height.saturating_sub(3) as usize;
    let rows: Vec<Row> = runs
        .iter()
        .enumerate()
        .rev()
        .take(max_rows)
        .map(|(idx, r)| {
            let tot = r
                .total_ms
                .map(|v| format!("{:5.1}s", v as f64 / 1000.0))
                .unwrap_or_else(|| "    -".into());
            let (delta_str, delta_col) = match (r.total_ms, med_s) {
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
            };
            let load = r
                .load_ms
                .map(|v| format!("{:5.1}s", v as f64 / 1000.0))
                .unwrap_or_else(|| "    -".into());
            let ig = r
                .ingame_ms
                .map(|v| format!("{:5.1}s", v as f64 / 1000.0))
                .unwrap_or_else(|| "    -".into());

            let is_pb = match (r.total_ms, best_s) {
                (Some(ms), Some(b)) => (ms as f64 / 1000.0 - b).abs() < 0.05,
                _ => false,
            };
            let mut tags = Vec::new();
            if is_pb {
                tags.push("★PB");
            }
            if r.has_stash {
                tags.push("stash");
            }
            if r.is_menu_pause {
                tags.push("pause");
            }
            let tag_str = tags.join(" ");
            let tag_col = if is_pb {
                Color::LightGreen
            } else if r.has_stash {
                Color::Magenta
            } else if r.is_menu_pause {
                Color::Yellow
            } else {
                Color::DarkGray
            };

            let load_col = if r.is_menu_pause {
                Color::Yellow
            } else {
                Color::Cyan
            };

            Row::new(vec![
                Cell::from(format!("#{}", idx + 1)).style(Style::default().fg(Color::DarkGray)),
                Cell::from(r.exit_dt.format("%H:%M:%S").to_string())
                    .style(Style::default().fg(Color::Gray)),
                Cell::from(tot).style(Style::default().fg(Color::White).add_modifier(Modifier::BOLD)),
                Cell::from(delta_str).style(Style::default().fg(delta_col)),
                Cell::from(load).style(Style::default().fg(load_col)),
                Cell::from(ig),
                Cell::from(tag_str).style(Style::default().fg(tag_col)),
            ])
        })
        .collect();

    let header = Row::new(vec!["#", "Time", "Total", "Δ Med", "Load", "InGame", "Tags"])
        .style(Style::default().fg(Color::Gray).add_modifier(Modifier::BOLD));

    let table = Table::new(
        rows,
        [
            Constraint::Length(5),
            Constraint::Length(9),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Length(7),
            Constraint::Min(10),
        ],
    )
    .header(header)
    .block(
        Block::default()
            .borders(Borders::ALL)
            .title(Span::styled(" Latest Runs (newest first) ", Style::default().fg(Color::Gray))),
    );

    f.render_widget(table, area);
}
