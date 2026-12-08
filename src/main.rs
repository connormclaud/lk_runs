use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Duration as StdDuration;

use anyhow::{Context, Result};
use chrono::{Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use clap::Parser;
use comfy_table::{
    Attribute, Cell, CellAlignment, Color, Table, modifiers::UTF8_ROUND_CORNERS,
    presets::UTF8_FULL_CONDENSED,
};
use owo_colors::OwoColorize;

const MAX_RUN_MS: i64 = 120_000;
const MENU_PAUSE_MS: i64 = 10_000;
const CLUSTER_WINDOW_MS: i64 = 250;

#[derive(Parser, Debug)]
#[command(
    name = "lk_runs",
    about = "Analyze D2R Lower Kurast run efficiency from blz-log.txt files"
)]
struct Args {
    /// Character name (e.g. sork)
    #[arg(long, default_value = "sork")]
    char: String,

    /// Directory containing archived blz-log-*.txt files
    #[arg(long)]
    log_dir: Option<PathBuf>,

    /// Path to live D2R blz-log.txt
    #[arg(long)]
    live_log: Option<PathBuf>,

    /// Minimum Save & Exit events per session
    #[arg(long, default_value_t = 1)]
    min_runs: usize,

    /// Only include sessions from the last N days
    #[arg(long)]
    days: Option<i64>,

    /// Only include sessions on or after YYYY-MM-DD
    #[arg(long)]
    since: Option<NaiveDate>,

    /// Only include sessions on or before YYYY-MM-DD
    #[arg(long)]
    until: Option<NaiveDate>,

    /// Only show the last N matching sessions
    #[arg(long)]
    last: Option<usize>,

    /// Print individual runs under each session
    #[arg(long)]
    runs: bool,

    /// Tail live blz-log.txt and print each run as it completes
    #[arg(long)]
    watch: bool,
}

#[derive(Clone, Debug)]
struct LogRun {
    exit_dt: NaiveDateTime,
    total_ms: Option<i64>,
    load_ms: Option<i64>,
    ingame_ms: Option<i64>,
    has_stash: bool,
    is_menu_pause: bool,
}

#[derive(Clone, Debug)]
struct LogSession {
    start_dt: NaiveDateTime,
    end_dt: NaiveDateTime,
    runs: Vec<LogRun>,
}

#[derive(Clone, Debug)]
struct SessionStats {
    best_s: Option<f64>,
    med_s: Option<f64>,
    p25_s: Option<f64>,
    p75_s: Option<f64>,
    load_med_s: Option<f64>,
    load_p10_s: Option<f64>,
    menu_pauses: usize,
    ingame_med_s: Option<f64>,
    wall_s: f64,
    active_pct: Option<f64>,
    rph: f64,
    drift_s: Option<f64>,
}

#[derive(Clone, Debug)]
struct SaveCluster {
    start_ms: i64,
    end_ms: i64,
    start_dt: NaiveDateTime,
    has_char: bool,
    has_settings: bool,
    has_shared_stash: bool,
}

#[derive(Clone, Debug)]
enum RawEvent {
    SaveChar(NaiveDateTime, i64),
    SaveSettings(NaiveDateTime, i64),
    SaveSharedStash(NaiveDateTime, i64),
    ZoneMesh(i64),
}

fn default_live_log_path() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/Steam/steamapps/common/Diablo II Resurrected/blz-log.txt")
}

fn default_archive_dir() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join("SynologyDrive/games/d2r-logs")
}

fn parse_header_year(line: &str) -> Option<i32> {
    line.split("UTC Time ")
        .nth(1)
        .and_then(|s| s.get(0..4))
        .and_then(|y| y.parse::<i32>().ok())
}

fn parse_line_ts(line: &str, year: i32) -> Option<NaiveDateTime> {
    let mut parts = line.split_whitespace();
    let md = parts.next()?;
    let hms = parts.next()?;

    let (m_str, d_str) = md.split_once('/')?;
    let month: u32 = m_str.parse().ok()?;
    let day: u32 = d_str.parse().ok()?;
    let date = NaiveDate::from_ymd_opt(year, month, day)?;

    let (time_part, ms_part) = hms.split_once('.')?;
    let mut t_iter = time_part.split(':');
    let hour: u32 = t_iter.next()?.parse().ok()?;
    let min: u32 = t_iter.next()?.parse().ok()?;
    let sec: u32 = t_iter.next()?.parse().ok()?;
    let ms: u32 = ms_part.parse().ok()?;
    let time = NaiveTime::from_hms_milli_opt(hour, min, sec, ms)?;

    Some(NaiveDateTime::new(date, time))
}

fn parse_blz_log_str(content: &str, character: &str, fallback_year: i32) -> Option<LogSession> {
    let mut year = fallback_year;
    let mut session_start: Option<NaiveDateTime> = None;

    let mount_char_lower = format!("mounting {character} at ").to_ascii_lowercase();

    let mut raw_events: Vec<RawEvent> = Vec::new();
    let mut prev_month: Option<u32> = None;

    for line in content.lines() {
        if line.contains("[D2Win/2]") && line.contains("BUILD:") {
            if let Some(y) = parse_header_year(line) {
                year = y;
            }
            if let Some(dt) = parse_line_ts(line, year) {
                session_start = Some(dt);
                prev_month = Some(dt.month());
            }
            continue;
        }

        let is_save = line.contains("[SaveSystem/4]") && line.contains(" in mode 4");
        let is_mesh = line.contains("deer_shrine");
        if !is_save && !is_mesh {
            continue;
        }

        let Some(mut dt) = parse_line_ts(line, year) else {
            continue;
        };
        if let Some(pm) = prev_month {
            if pm == 12 && dt.month() == 1 {
                year += 1;
                if let Some(next_dt) = parse_line_ts(line, year) {
                    dt = next_dt;
                }
            }
        }
        prev_month = Some(dt.month());
        if session_start.is_none() {
            session_start = Some(dt);
        }

        let ms = dt.and_utc().timestamp_millis();
        if is_mesh {
            raw_events.push(RawEvent::ZoneMesh(ms));
        } else {
            let lower = line.to_ascii_lowercase();
            if lower.contains(&mount_char_lower) {
                raw_events.push(RawEvent::SaveChar(dt, ms));
            } else if line.contains("Mounting Settings at ") {
                raw_events.push(RawEvent::SaveSettings(dt, ms));
            } else if line.contains("Mounting ModernSharedStash") {
                raw_events.push(RawEvent::SaveSharedStash(dt, ms));
            }
        }
    }

    #[derive(Debug)]
    enum TimelineEvent {
        Save(SaveCluster),
        Mesh(i64),
    }

    let mut timeline: Vec<TimelineEvent> = Vec::new();
    for ev in raw_events {
        match ev {
            RawEvent::ZoneMesh(ms) => {
                let dup = matches!(timeline.last(), Some(TimelineEvent::Mesh(prev)) if ms - prev < 500);
                if !dup {
                    timeline.push(TimelineEvent::Mesh(ms));
                }
            }
            RawEvent::SaveChar(dt, ms)
            | RawEvent::SaveSettings(dt, ms)
            | RawEvent::SaveSharedStash(dt, ms) => {
                let is_char = matches!(ev, RawEvent::SaveChar(_, _));
                let is_settings = matches!(ev, RawEvent::SaveSettings(_, _));
                let is_stash = matches!(ev, RawEvent::SaveSharedStash(_, _));
                let merged = match timeline.last_mut() {
                    Some(TimelineEvent::Save(c)) if ms - c.end_ms <= CLUSTER_WINDOW_MS => {
                        c.end_ms = ms;
                        c.has_char |= is_char;
                        c.has_settings |= is_settings;
                        c.has_shared_stash |= is_stash;
                        true
                    }
                    _ => false,
                };
                if !merged {
                    timeline.push(TimelineEvent::Save(SaveCluster {
                        start_ms: ms,
                        end_ms: ms,
                        start_dt: dt,
                        has_char: is_char,
                        has_settings: is_settings,
                        has_shared_stash: is_stash,
                    }));
                }
            }
        }
    }

    let mut runs: Vec<LogRun> = Vec::new();
    let mut prev_exit_ms: Option<i64> = None;
    let mut current_mesh_ms: Option<i64> = None;
    let mut current_enter_ms: Option<i64> = None;
    let mut mid_stash_saves: usize = 0;

    for ev in timeline {
        match ev {
            TimelineEvent::Mesh(ms) => {
                if current_mesh_ms.is_none() {
                    current_mesh_ms = Some(ms);
                }
            }
            TimelineEvent::Save(c) => {
                if c.has_char && c.has_settings {
                    let exit_ms = c.start_ms;
                    let load_anchor = current_mesh_ms.or(current_enter_ms);

                    let total_ms = prev_exit_ms.and_then(|pe| {
                        let dt = exit_ms - pe;
                        (dt > 0 && dt < MAX_RUN_MS).then_some(dt)
                    });
                    let load_ms = match (prev_exit_ms, load_anchor) {
                        (Some(pe), Some(la)) => {
                            let dt = la - pe;
                            (dt > 0 && dt < MAX_RUN_MS).then_some(dt)
                        }
                        _ => None,
                    };
                    let ingame_ms = load_anchor.and_then(|la| {
                        let dt = exit_ms - la;
                        (dt > 0 && dt < MAX_RUN_MS).then_some(dt)
                    });
                    let is_menu_pause = load_ms.is_some_and(|l| l > MENU_PAUSE_MS);

                    runs.push(LogRun {
                        exit_dt: c.start_dt,
                        total_ms,
                        load_ms,
                        ingame_ms,
                        has_stash: mid_stash_saves > 0,
                        is_menu_pause,
                    });

                    prev_exit_ms = Some(exit_ms);
                    current_mesh_ms = None;
                    current_enter_ms = None;
                    mid_stash_saves = 0;
                } else {
                    if c.has_char && current_enter_ms.is_none() {
                        current_enter_ms = Some(c.start_ms);
                    }
                    if c.has_shared_stash {
                        mid_stash_saves += 1;
                    }
                }
            }
        }
    }

    if runs.is_empty() {
        return None;
    }

    let start_dt = runs.first().map(|r| r.exit_dt).or(session_start)?;
    let end_dt = runs.last().map(|r| r.exit_dt)?;

    Some(LogSession {
        start_dt,
        end_dt,
        runs,
    })
}

fn load_log_sessions(
    archive_dir: &Path,
    live_log: &Path,
    character: &str,
) -> Result<Vec<LogSession>> {
    let mut paths: Vec<PathBuf> = Vec::new();

    if archive_dir.is_dir() {
        for entry in fs::read_dir(archive_dir)
            .with_context(|| format!("failed reading {}", archive_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_file() {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if name.starts_with("blz-log") && name.ends_with(".txt") {
                        paths.push(path);
                    }
                }
            }
        }
    }
    if live_log.is_file() {
        paths.push(live_log.to_path_buf());
    }

    let fallback_year = Local::now().year();
    let mut sessions: Vec<LogSession> = Vec::new();
    let mut seen_starts: HashSet<NaiveDateTime> = HashSet::new();

    for path in paths {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(sess) = parse_blz_log_str(&content, character, fallback_year) {
            if seen_starts.insert(sess.start_dt) {
                sessions.push(sess);
            }
        }
    }

    sessions.sort_by_key(|s| s.start_dt);
    Ok(sessions)
}

fn percentile(sorted: &[f64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let idx = p * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] * (1.0 - frac) + sorted[hi] * frac
}

fn mean(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().copied().fold(0.0, |a, b| a + b) / vals.len() as f64
}

fn compute_drift(chronological_totals: &[f64]) -> Option<f64> {
    if chronological_totals.len() < 4 {
        return None;
    }
    let mid = chronological_totals.len() / 2;
    let mut first = chronological_totals[..mid].to_vec();
    let mut second = chronological_totals[mid..].to_vec();
    first.sort_by(|a, b| a.total_cmp(b));
    second.sort_by(|a, b| a.total_cmp(b));
    Some(percentile(&second, 0.50) - percentile(&first, 0.50))
}

fn compute_stats(runs: &[LogRun]) -> SessionStats {
    let mut chrono_totals: Vec<f64> = Vec::new();
    let mut clean_loads: Vec<f64> = Vec::new();
    let mut ingames: Vec<f64> = Vec::new();
    let mut menu_pauses = 0usize;

    for r in runs {
        if let Some(ms) = r.total_ms {
            chrono_totals.push(ms as f64 / 1000.0);
        }
        if let Some(ms) = r.load_ms {
            if r.is_menu_pause {
                menu_pauses += 1;
            } else {
                clean_loads.push(ms as f64 / 1000.0);
            }
        }
        if let Some(ms) = r.ingame_ms {
            ingames.push(ms as f64 / 1000.0);
        }
    }

    let drift_s = compute_drift(&chrono_totals);

    let mut totals = chrono_totals.clone();
    totals.sort_by(|a, b| a.total_cmp(b));
    clean_loads.sort_by(|a, b| a.total_cmp(b));
    ingames.sort_by(|a, b| a.total_cmp(b));

    let active_s: f64 = if !totals.is_empty() {
        totals.iter().copied().fold(0.0, |a, b| a + b)
    } else {
        ingames.iter().copied().fold(0.0, |a, b| a + b)
    };

    let wall_s = match (runs.first(), runs.last()) {
        (Some(a), Some(b)) => (b.exit_dt - a.exit_dt).num_milliseconds().max(0) as f64 / 1000.0,
        _ => 0.0,
    };

    let active_pct = if wall_s > 0.0 && !totals.is_empty() {
        Some((100.0 * active_s / wall_s).clamp(0.0, 100.0))
    } else {
        None
    };

    let rph = if active_s > 0.0 && !totals.is_empty() {
        totals.len() as f64 / (active_s / 3600.0)
    } else {
        0.0
    };

    SessionStats {
        best_s: totals.first().copied(),
        med_s: (!totals.is_empty()).then(|| percentile(&totals, 0.50)),
        p25_s: (!totals.is_empty()).then(|| percentile(&totals, 0.25)),
        p75_s: (!totals.is_empty()).then(|| percentile(&totals, 0.75)),
        load_med_s: (!clean_loads.is_empty()).then(|| percentile(&clean_loads, 0.50)),
        load_p10_s: (!clean_loads.is_empty()).then(|| percentile(&clean_loads, 0.10)),
        menu_pauses,
        ingame_med_s: (!ingames.is_empty()).then(|| percentile(&ingames, 0.50)),
        wall_s,
        active_pct,
        rph,
        drift_s,
    }
}

fn sparkline(vals: &[f64], max_len: usize) -> String {
    const BLOCKS: [char; 8] = ['▁', '▂', '▃', '▄', '▅', '▆', '▇', '█'];
    if vals.is_empty() {
        return String::new();
    }
    let slice = if vals.len() > max_len {
        &vals[vals.len() - max_len..]
    } else {
        vals
    };
    let mut sorted = slice.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let lo = sorted[0];
    let hi = percentile(&sorted, 0.90).max(lo + 0.5);
    let span = (hi - lo).max(0.1);

    slice
        .iter()
        .map(|&v| {
            let norm = ((v - lo) / span).clamp(0.0, 1.0);
            let idx = (norm * 7.0).round() as usize;
            BLOCKS[idx.min(7)]
        })
        .collect()
}

fn bar(pct: f64, width: usize) -> String {
    let filled = ((pct / 100.0) * width as f64).round().clamp(0.0, width as f64) as usize;
    let mut s = String::with_capacity(width * 3);
    for _ in 0..filled {
        s.push('█');
    }
    for _ in filled..width {
        s.push('░');
    }
    s
}

fn format_duration(total_s: i64) -> String {
    let mut rem = total_s.max(0);
    let d = rem / 86_400;
    rem %= 86_400;
    let h = rem / 3_600;
    rem %= 3_600;
    let m = rem / 60;
    let s = rem % 60;

    let mut out = String::new();
    if d > 0 {
        out.push_str(&format!("{d}d"));
    }
    if h > 0 {
        out.push_str(&format!("{h}h"));
    }
    if m > 0 {
        out.push_str(&format!("{m}m"));
    }
    if s > 0 || out.is_empty() {
        out.push_str(&format!("{s}s"));
    }
    out
}

fn format_opt_sec(ms: Option<i64>) -> String {
    match ms {
        Some(v) => format!("{:5.2}s", v as f64 / 1000.0),
        None => "    - ".to_string(),
    }
}

fn format_drift_plain(drift: Option<f64>) -> String {
    match drift {
        Some(d) => format!("{d:+.1}s"),
        None => "-".to_string(),
    }
}

fn format_drift_colored(drift: Option<f64>) -> String {
    match drift {
        Some(d) if d <= -0.3 => format!("{:>+5.1}s", d).green().to_string(),
        Some(d) if d >= 0.5 => format!("{:>+5.1}s", d).yellow().to_string(),
        Some(d) => format!("{:>+5.1}s", d).dimmed().to_string(),
        None => "    - ".dimmed().to_string(),
    }
}

fn format_watch_line(idx: usize, runs: &[LogRun]) -> String {
    let r = &runs[idx];
    let slice = &runs[..=idx];
    let st = compute_stats(slice);

    let prev_best = runs[..idx]
        .iter()
        .filter_map(|x| x.total_ms)
        .min();
    let is_pb = match (r.total_ms, prev_best) {
        (Some(cur), Some(pb)) => cur < pb,
        _ => false,
    };

    let tot_raw = format_opt_sec(r.total_ms);
    let tot_col = if is_pb {
        tot_raw.bright_green().bold().to_string()
    } else if r.is_menu_pause {
        tot_raw.yellow().to_string()
    } else {
        tot_raw
    };

    let load_raw = format_opt_sec(r.load_ms);
    let load_col = if r.is_menu_pause {
        load_raw.yellow().to_string()
    } else if r.load_ms.is_some() {
        load_raw.cyan().to_string()
    } else {
        load_raw.dimmed().to_string()
    };

    let ig_raw = format_opt_sec(r.ingame_ms);

    let best_col = st
        .best_s
        .map(|v| format!("{v:5.2}s").green().to_string())
        .unwrap_or_else(|| "    - ".dimmed().to_string());
    let med_col = st
        .med_s
        .map(|v| format!("{v:5.2}s").bold().to_string())
        .unwrap_or_else(|| "    - ".dimmed().to_string());
    let iqr_col = match (st.p25_s, st.p75_s) {
        (Some(a), Some(b)) => format!("{a:4.1}-{b:4.1}s"),
        _ => "   -      ".dimmed().to_string(),
    };
    let load_floor = match (st.load_med_s, st.load_p10_s) {
        (Some(m), Some(p)) => format!("{m:4.2}({p:4.2})").cyan().to_string(),
        _ => "    -     ".dimmed().to_string(),
    };

    let recent: Vec<f64> = slice
        .iter()
        .filter_map(|x| x.total_ms.map(|v| v as f64 / 1000.0))
        .collect();
    let spark = sparkline(&recent, 12);

    let mut tags = String::new();
    if is_pb {
        tags.push_str(&format!(" {}", "★PB".bright_green().bold()));
    }
    if r.has_stash {
        tags.push_str(&format!(" {}", "[stash]".magenta()));
    }
    if r.is_menu_pause {
        tags.push_str(&format!(" {}", "[pause]".yellow()));
    }

    format!(
        "{:>3}  {}  {} {} {} │ {} {} {} {} {:>5.1} {} {}{}",
        idx + 1,
        r.exit_dt.format("%H:%M:%S").to_string().dimmed(),
        tot_col,
        load_col,
        ig_raw,
        best_col,
        med_col,
        iqr_col,
        load_floor,
        st.rph,
        format_drift_colored(st.drift_s),
        spark.bright_blue(),
        tags
    )
}

fn watch_live_log(live_log: &Path, character: &str) -> Result<()> {
    println!(
        "{} {} {}",
        "Watching".bold().cyan(),
        live_log.display(),
        format!("(char: {character})").dimmed()
    );
    println!(
        "{}",
        format!(
            "{:>3}  {:<8}  {:>6} {:>6} {:>6} │ {:>6} {:>6} {:>10} {:>10} {:>5} {:>6} {}",
            "#", "Time", "Total", "Load", "InGame", "Best", "Med", "p25-p75", "Load(p10)", "Run/h",
            "Drift", "Trend"
        )
        .bold()
    );
    let _ = io::stdout().flush();

    let mut last_len: Option<u64> = None;
    let mut last_session_start: Option<NaiveDateTime> = None;
    let mut printed_runs: usize = 0;

    loop {
        if let Ok(meta) = fs::metadata(live_log) {
            let len = meta.len();
            if last_len != Some(len) {
                let truncated = last_len.is_some_and(|prev| len < prev);
                last_len = Some(len);

                if let Ok(content) = fs::read_to_string(live_log) {
                    let fallback_year = Local::now().year();
                    if let Some(sess) = parse_blz_log_str(&content, character, fallback_year) {
                        let new_session = truncated
                            || last_session_start.is_some_and(|prev| prev != sess.start_dt);
                        if new_session {
                            println!(
                                "{}",
                                format!(
                                    "─── New session ({}) ───",
                                    sess.start_dt.format("%Y-%m-%d %H:%M")
                                )
                                .dimmed()
                            );
                            printed_runs = 0;
                        }
                        last_session_start = Some(sess.start_dt);

                        if sess.runs.len() > printed_runs {
                            for i in printed_runs..sess.runs.len() {
                                println!("{}", format_watch_line(i, &sess.runs));
                            }
                            let _ = io::stdout().flush();
                            printed_runs = sess.runs.len();
                        }
                    } else if truncated {
                        printed_runs = 0;
                        last_session_start = None;
                    }
                }
            }
        }
        thread::sleep(StdDuration::from_millis(250));
    }
}

fn rcell(text: impl Into<String>) -> Cell {
    Cell::new(text.into()).set_alignment(CellAlignment::Right)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let live_log = args.live_log.unwrap_or_else(default_live_log_path);

    if args.watch {
        return watch_live_log(&live_log, &args.char);
    }

    let archive_dir = args.log_dir.unwrap_or_else(default_archive_dir);
    let sessions = load_log_sessions(&archive_dir, &live_log, &args.char)?;

    let cutoff_dt = args.days.map(|d| (Local::now() - Duration::days(d)).naive_local());

    let mut filtered: Vec<LogSession> = sessions
        .into_iter()
        .filter(|s| s.runs.len() >= args.min_runs)
        .filter(|s| {
            if let Some(cut) = cutoff_dt {
                if s.start_dt < cut {
                    return false;
                }
            }
            let date = s.start_dt.date();
            if let Some(lo) = args.since {
                if date < lo {
                    return false;
                }
            }
            if let Some(hi) = args.until {
                if date > hi {
                    return false;
                }
            }
            true
        })
        .collect();

    if let Some(n) = args.last {
        if filtered.len() > n {
            filtered = filtered.split_off(filtered.len() - n);
        }
    }

    if filtered.is_empty() {
        println!("No blz-log sessions matched the given filters.");
        return Ok(());
    }

    let mut table = Table::new();
    table
        .load_preset(UTF8_FULL_CONDENSED)
        .apply_modifier(UTF8_ROUND_CORNERS)
        .set_header(vec![
            Cell::new("Date").add_attribute(Attribute::Bold),
            Cell::new("Start-End").add_attribute(Attribute::Bold),
            rcell("Runs").add_attribute(Attribute::Bold),
            rcell("Best").add_attribute(Attribute::Bold),
            rcell("Med").add_attribute(Attribute::Bold),
            rcell("p25-p75").add_attribute(Attribute::Bold),
            rcell("Load(p10)").add_attribute(Attribute::Bold),
            rcell("InGame").add_attribute(Attribute::Bold),
            rcell("Run/h").add_attribute(Attribute::Bold),
            rcell("Act%").add_attribute(Attribute::Bold),
            rcell("Drift").add_attribute(Attribute::Bold),
        ]);

    let mut all_chrono_totals: Vec<f64> = Vec::new();
    let mut all_clean_loads: Vec<f64> = Vec::new();
    let mut all_ingame: Vec<f64> = Vec::new();
    let mut clean_total: Vec<f64> = Vec::new();
    let mut stash_total: Vec<f64> = Vec::new();
    let mut total_menu_pauses = 0usize;
    let mut total_wall_s = 0.0_f64;

    for s in &filtered {
        let st = compute_stats(&s.runs);
        total_menu_pauses += st.menu_pauses;
        total_wall_s += st.wall_s;

        for r in &s.runs {
            if let Some(ms) = r.total_ms {
                let sec = ms as f64 / 1000.0;
                all_chrono_totals.push(sec);
                if r.has_stash {
                    stash_total.push(sec);
                } else {
                    clean_total.push(sec);
                }
            }
            if let Some(ms) = r.load_ms {
                if !r.is_menu_pause {
                    all_clean_loads.push(ms as f64 / 1000.0);
                }
            }
            if let Some(ms) = r.ingame_ms {
                all_ingame.push(ms as f64 / 1000.0);
            }
        }

        let best_cell = match st.best_s {
            Some(v) => rcell(format!("{v:.1}s")).fg(Color::Green),
            None => rcell("-").fg(Color::DarkGrey),
        };
        let med_cell = match st.med_s {
            Some(v) => rcell(format!("{v:.1}s")).add_attribute(Attribute::Bold),
            None => rcell("-").fg(Color::DarkGrey),
        };
        let iqr_cell = match (st.p25_s, st.p75_s) {
            (Some(a), Some(b)) => rcell(format!("{a:.1}-{b:.1}")),
            _ => rcell("-").fg(Color::DarkGrey),
        };
        let load_cell = match (st.load_med_s, st.load_p10_s) {
            (Some(m), Some(p)) => {
                let suffix = if st.menu_pauses > 0 {
                    format!(" +{}p", st.menu_pauses)
                } else {
                    String::new()
                };
                rcell(format!("{m:.2}({p:.2}){suffix}")).fg(Color::Cyan)
            }
            _ if st.menu_pauses > 0 => rcell(format!("{}p", st.menu_pauses)).fg(Color::Yellow),
            _ => rcell("-").fg(Color::DarkGrey),
        };
        let ig_cell = match st.ingame_med_s {
            Some(v) => rcell(format!("{v:.2}s")),
            None => rcell("-").fg(Color::DarkGrey),
        };
        let rph_cell = if st.rph > 0.0 {
            rcell(format!("{:.1}", st.rph))
        } else {
            rcell("-").fg(Color::DarkGrey)
        };
        let act_cell = match st.active_pct {
            Some(p) if p >= 90.0 => rcell(format!("{p:.0}%")).fg(Color::Green),
            Some(p) if p < 75.0 => rcell(format!("{p:.0}%")).fg(Color::Yellow),
            Some(p) => rcell(format!("{p:.0}%")),
            None => rcell("-").fg(Color::DarkGrey),
        };
        let drift_cell = match st.drift_s {
            Some(d) if d <= -0.3 => rcell(format_drift_plain(Some(d))).fg(Color::Green),
            Some(d) if d >= 0.5 => rcell(format_drift_plain(Some(d))).fg(Color::Yellow),
            Some(d) => rcell(format_drift_plain(Some(d))).fg(Color::DarkGrey),
            None => rcell("-").fg(Color::DarkGrey),
        };

        table.add_row(vec![
            Cell::new(s.start_dt.format("%Y-%m-%d").to_string()),
            Cell::new(format!(
                "{}-{}",
                s.start_dt.format("%H:%M"),
                s.end_dt.format("%H:%M")
            )),
            rcell(s.runs.len().to_string()),
            best_cell,
            med_cell,
            iqr_cell,
            load_cell,
            ig_cell,
            rph_cell,
            act_cell,
            drift_cell,
        ]);
    }

    println!("{table}");

    if args.runs {
        for s in &filtered {
            println!(
                "\n{}",
                format!(
                    "Runs for {} {}-{}",
                    s.start_dt.format("%Y-%m-%d"),
                    s.start_dt.format("%H:%M"),
                    s.end_dt.format("%H:%M")
                )
                .bold()
            );
            for (idx, r) in s.runs.iter().enumerate() {
                let mut tags = String::new();
                if r.has_stash {
                    tags.push_str(&format!(" {}", "[stash]".magenta()));
                }
                if r.is_menu_pause {
                    tags.push_str(&format!(" {}", "[pause]".yellow()));
                }
                println!(
                    "  {:>3}  {}  total={}  load={}  ingame={}{}",
                    idx + 1,
                    r.exit_dt.format("%H:%M:%S").to_string().dimmed(),
                    format_opt_sec(r.total_ms),
                    format_opt_sec(r.load_ms).cyan(),
                    format_opt_sec(r.ingame_ms),
                    tags
                );
            }
        }
    }

    if !all_chrono_totals.is_empty() || !all_ingame.is_empty() {
        let mut all_total = all_chrono_totals.clone();
        all_total.sort_by(|a, b| a.total_cmp(b));
        all_clean_loads.sort_by(|a, b| a.total_cmp(b));
        all_ingame.sort_by(|a, b| a.total_cmp(b));
        clean_total.sort_by(|a, b| a.total_cmp(b));
        stash_total.sort_by(|a, b| a.total_cmp(b));

        let total_s: f64 = all_total.iter().copied().fold(0.0, |a, b| a + b);
        let wall_pct = if total_wall_s > 0.0 && total_s > 0.0 {
            format!(
                ", {:.0}% active of {} wall",
                (100.0 * total_s / total_wall_s).clamp(0.0, 100.0),
                format_duration(total_wall_s.round() as i64)
            )
        } else {
            String::new()
        };

        println!();
        println!(
            "{}",
            format!(
                "Summary: {} timed cycles across {} sessions ({}{})",
                all_total.len(),
                filtered.len(),
                format_duration(total_s.round() as i64),
                wall_pct
            )
            .bold()
        );

        if !all_total.is_empty() {
            println!(
                "  {}  best={}  med={}  mean={:.2}s  p25-p75={:.1}-{:.1}s  pace={}",
                "Overall ".bold(),
                format!("{:.2}s", all_total[0]).green().bold(),
                format!("{:.2}s", percentile(&all_total, 0.50)).bold(),
                mean(&all_total),
                percentile(&all_total, 0.25),
                percentile(&all_total, 0.75),
                format!("{:.1}/hr", all_total.len() as f64 / (total_s / 3600.0)).bright_cyan()
            );
            println!(
                "  {}  {}  drift={}",
                "Trend   ".bold(),
                sparkline(&all_chrono_totals, 32).bright_blue(),
                format_drift_colored(compute_drift(&all_chrono_totals))
            );
        }
        if !all_clean_loads.is_empty() || total_menu_pauses > 0 {
            let floor_str = if !all_clean_loads.is_empty() {
                format!(
                    "p10={}  med={}  mean={:.2}s  min={:.2}s",
                    format!("{:.2}s", percentile(&all_clean_loads, 0.10)).cyan().bold(),
                    format!("{:.2}s", percentile(&all_clean_loads, 0.50)).cyan(),
                    mean(&all_clean_loads),
                    all_clean_loads[0]
                )
            } else {
                "no clean loads".dimmed().to_string()
            };
            let pause_str = if total_menu_pauses > 0 {
                format!("  {}", format!("({total_menu_pauses} menu pauses >10s)").yellow())
            } else {
                String::new()
            };
            println!("  {}  {}{}", "Load    ".bold(), floor_str, pause_str);
        }
        if !all_ingame.is_empty() {
            println!(
                "  {}  min={:.2}s  p25={:.2}s  med={:.2}s  mean={:.2}s  p75={:.2}s",
                "In-Game ".bold(),
                all_ingame[0],
                percentile(&all_ingame, 0.25),
                percentile(&all_ingame, 0.50),
                mean(&all_ingame),
                percentile(&all_ingame, 0.75)
            );
        }
        if !clean_total.is_empty() && !stash_total.is_empty() {
            println!(
                "  {}  clean={} (med {:.2}s)  stash={} (med {:.2}s)",
                "Stash   ".bold(),
                clean_total.len(),
                percentile(&clean_total, 0.50),
                stash_total.len().to_string().magenta(),
                percentile(&stash_total, 0.50)
            );
        }

        if total_s > 0.0 {
            let buckets: &[(f64, f64, &str)] = &[
                (0.0, 20.0, " 0-20s "),
                (20.0, 23.0, "20-23s "),
                (23.0, 25.0, "23-25s "),
                (25.0, 28.0, "25-28s "),
                (28.0, 32.0, "28-32s "),
                (32.0, 45.0, "32-45s "),
                (45.0, MAX_RUN_MS as f64 / 1000.0, "45-120s"),
            ];
            println!("  {}", "Distribution:".bold());
            for &(lo, hi, label) in buckets {
                let cnt = all_total.iter().filter(|&&d| d >= lo && d < hi).count();
                let pct = 100.0 * cnt as f64 / all_total.len() as f64;
                println!(
                    "    {}  {}  {:>4} ({:4.1}%)",
                    label,
                    bar(pct, 20).bright_blue(),
                    cnt,
                    pct
                );
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_load_ingame_stash_and_menu_pause() {
        let log = "\
12/8 22:21:42.805  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-08 21:21:42
12/8 22:24:12.410  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:12.448  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:18.129  [Render/4] [<>:0]: Mesh vertex format is invalid. Filename: 'deer_shrine'
12/8 22:24:19.052  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:36.698  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/path in mode 4
12/8 22:24:39.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:39.791  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:55.750  [Render/4] [<>:0]: Mesh vertex format is invalid. Filename: 'deer_shrine'
12/8 22:24:56.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:25:12.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:25:12.780  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        let sess = parse_blz_log_str(log, "sork", 2026).expect("session");
        assert_eq!(sess.runs.len(), 3);

        // Run 2: clean load (5.719s) + shared stash
        let r2 = &sess.runs[1];
        assert_eq!(r2.total_ms, Some(27_340));
        assert_eq!(r2.load_ms, Some(5_719));
        assert!(!r2.is_menu_pause);
        assert!(r2.has_stash);

        // Run 3: menu pause (16.000s > 10s), no stash
        let r3 = &sess.runs[2];
        assert_eq!(r3.load_ms, Some(16_000));
        assert!(r3.is_menu_pause);
        assert!(!r3.has_stash);

        let st = compute_stats(&sess.runs);
        assert_eq!(st.menu_pauses, 1);
        assert_eq!(st.load_p10_s, Some(5.719));
    }

    #[test]
    fn computes_drift_and_sparkline() {
        let fast_then_slow = vec![22.0, 23.0, 26.0, 27.0];
        let drift = compute_drift(&fast_then_slow).unwrap();
        assert!((drift - 4.0).abs() < 1e-6);

        let sp = sparkline(&fast_then_slow, 10);
        assert_eq!(sp.chars().count(), 4);
    }

    #[test]
    fn falls_back_to_initial_save_without_mesh() {
        let log = "\
12/8 22:24:12.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:12.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:18.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:35.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:35.030  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        let sess = parse_blz_log_str(log, "sork", 2026).expect("session");
        assert_eq!(sess.runs.len(), 2);
        assert_eq!(sess.runs[1].load_ms, Some(6_000));
        assert_eq!(sess.runs[1].ingame_ms, Some(17_000));
        assert!(!sess.runs[1].has_stash);
    }

    #[test]
    fn percentiles_and_duration() {
        let v = vec![10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(percentile(&v, 0.5), 30.0);
        assert_eq!(percentile(&v, 0.25), 20.0);
        assert_eq!(percentile(&v, 0.75), 40.0);
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(32_232), "8h57m12s");
    }
}
