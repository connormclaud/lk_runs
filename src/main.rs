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

const MAX_RUN_MS: i64 = 120_000;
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
}

#[derive(Clone, Debug)]
struct LogSession {
    start_dt: NaiveDateTime,
    end_dt: NaiveDateTime,
    build: Option<String>,
    runs: Vec<LogRun>,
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

fn parse_build_header(line: &str) -> (Option<String>, Option<i32>) {
    let build = line
        .split("BUILD:")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .map(|s| s.to_string());
    let year = line
        .split("UTC Time ")
        .nth(1)
        .and_then(|s| s.get(0..4))
        .and_then(|y| y.parse::<i32>().ok());
    (build, year)
}

fn parse_line_ts(line: &str, year: i32) -> Option<NaiveDateTime> {
    // Format: "12/8 22:59:12.575  [..."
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
    let mut build: Option<String> = None;
    let mut session_start: Option<NaiveDateTime> = None;

    let mount_char_lower = format!("mounting {character} at ").to_ascii_lowercase();

    let mut raw_events: Vec<RawEvent> = Vec::new();
    let mut prev_month: Option<u32> = None;

    for line in content.lines() {
        if line.contains("[D2Win/2]") && line.contains("BUILD:") {
            let (b, y) = parse_build_header(line);
            if b.is_some() {
                build = b;
            }
            if let Some(y) = y {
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

                    runs.push(LogRun {
                        exit_dt: c.start_dt,
                        total_ms,
                        load_ms,
                        ingame_ms,
                        has_stash: mid_stash_saves > 0,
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
        build,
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

fn format_watch_line(idx: usize, runs: &[LogRun]) -> String {
    let r = &runs[idx];
    let slice = &runs[..=idx];

    let mut totals: Vec<f64> = slice
        .iter()
        .filter_map(|x| x.total_ms.map(|v| v as f64 / 1000.0))
        .collect();
    let mut loads: Vec<f64> = slice
        .iter()
        .filter_map(|x| x.load_ms.map(|v| v as f64 / 1000.0))
        .collect();
    let mut ingames: Vec<f64> = slice
        .iter()
        .filter_map(|x| x.ingame_ms.map(|v| v as f64 / 1000.0))
        .collect();

    totals.sort_by(|a, b| a.total_cmp(b));
    loads.sort_by(|a, b| a.total_cmp(b));
    ingames.sort_by(|a, b| a.total_cmp(b));

    let med_tot = if totals.is_empty() {
        "    - ".to_string()
    } else {
        format!("{:5.2}s", percentile(&totals, 0.50))
    };
    let med_load = if loads.is_empty() {
        "    - ".to_string()
    } else {
        format!("{:5.2}s", percentile(&loads, 0.50))
    };
    let med_ig = if ingames.is_empty() {
        "    - ".to_string()
    } else {
        format!("{:5.2}s", percentile(&ingames, 0.50))
    };
    let total_s: f64 = totals.iter().copied().fold(0.0, |a, b| a + b);
    let rph = if total_s > 0.0 {
        totals.len() as f64 / (total_s / 3600.0)
    } else {
        0.0
    };
    let tag = if r.has_stash { "  [stash]" } else { "" };

    format!(
        "{:>3}  {}  {} {} {} | {} {} {} {:>5.1}{}",
        idx + 1,
        r.exit_dt.format("%H:%M:%S"),
        format_opt_sec(r.total_ms),
        format_opt_sec(r.load_ms),
        format_opt_sec(r.ingame_ms),
        med_tot,
        med_load,
        med_ig,
        rph,
        tag
    )
}

fn watch_live_log(live_log: &Path, character: &str) -> Result<()> {
    println!("Watching {} (char: {character})", live_log.display());
    println!(
        "{:>3}  {:<8}  {:>6} {:>6} {:>6} | {:>6} {:>6} {:>6} {:>5}",
        "#", "Time", "Total", "Load", "InGame", "Med", "Load", "InGame", "Run/h"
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
                                "--- New session ({} build {}) ---",
                                sess.start_dt.format("%Y-%m-%d %H:%M"),
                                sess.build.as_deref().unwrap_or("-")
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

    println!(
        "{:<10} {:<11} {:>4} {:>6} {:>5} {:>5} {:>6} {:>6} {:>6} {:>6}  Build",
        "Date", "Start-End", "Runs", "Dur(m)", "Med", "Mean", "Load", "InGame", "Run/h", "Stash%"
    );

    let mut all_total: Vec<f64> = Vec::new();
    let mut all_load: Vec<f64> = Vec::new();
    let mut all_ingame: Vec<f64> = Vec::new();
    let mut clean_total: Vec<f64> = Vec::new();
    let mut stash_total: Vec<f64> = Vec::new();

    for s in &filtered {
        let mut totals: Vec<f64> = Vec::new();
        let mut loads: Vec<f64> = Vec::new();
        let mut ingames: Vec<f64> = Vec::new();
        let mut stash_cnt = 0usize;

        for r in &s.runs {
            if let Some(ms) = r.total_ms {
                let sec = ms as f64 / 1000.0;
                totals.push(sec);
                all_total.push(sec);
                if r.has_stash {
                    stash_cnt += 1;
                    stash_total.push(sec);
                } else {
                    clean_total.push(sec);
                }
            }
            if let Some(ms) = r.load_ms {
                let sec = ms as f64 / 1000.0;
                loads.push(sec);
                all_load.push(sec);
            }
            if let Some(ms) = r.ingame_ms {
                let sec = ms as f64 / 1000.0;
                ingames.push(sec);
                all_ingame.push(sec);
            }
        }

        totals.sort_by(|a, b| a.total_cmp(b));
        loads.sort_by(|a, b| a.total_cmp(b));
        ingames.sort_by(|a, b| a.total_cmp(b));

        let dur_s: f64 = if !totals.is_empty() {
            totals.iter().copied().fold(0.0, |a, b| a + b)
        } else {
            ingames.iter().copied().fold(0.0, |a, b| a + b)
        };
        let rph = if dur_s > 0.0 && !totals.is_empty() {
            totals.len() as f64 / (dur_s / 3600.0)
        } else {
            0.0
        };
        let stash_pct = if !totals.is_empty() {
            100.0 * stash_cnt as f64 / totals.len() as f64
        } else {
            0.0
        };

        let med_str = if totals.is_empty() {
            "-".to_string()
        } else {
            format!("{:.1}", percentile(&totals, 0.50))
        };
        let mean_str = if totals.is_empty() {
            "-".to_string()
        } else {
            format!("{:.1}", mean(&totals))
        };
        let load_str = if loads.is_empty() {
            "-".to_string()
        } else {
            format!("{:.2}", percentile(&loads, 0.50))
        };
        let ig_str = if ingames.is_empty() {
            "-".to_string()
        } else {
            format!("{:.2}", percentile(&ingames, 0.50))
        };

        println!(
            "{} {}-{} {:>4} {:>6.1} {:>5} {:>5} {:>6} {:>6} {:>6.1} {:>5.0}%  {}",
            s.start_dt.format("%Y-%m-%d"),
            s.start_dt.format("%H:%M"),
            s.end_dt.format("%H:%M"),
            s.runs.len(),
            dur_s / 60.0,
            med_str,
            mean_str,
            load_str,
            ig_str,
            rph,
            stash_pct,
            s.build.as_deref().unwrap_or("-")
        );

        if args.runs {
            for (idx, r) in s.runs.iter().enumerate() {
                let t = r
                    .total_ms
                    .map(|v| format!("{:5.2}s", v as f64 / 1000.0))
                    .unwrap_or_else(|| "    - ".into());
                let l = r
                    .load_ms
                    .map(|v| format!("{:5.2}s", v as f64 / 1000.0))
                    .unwrap_or_else(|| "    - ".into());
                let g = r
                    .ingame_ms
                    .map(|v| format!("{:5.2}s", v as f64 / 1000.0))
                    .unwrap_or_else(|| "    - ".into());
                let tag = if r.has_stash { " [stash]" } else { "" };
                println!(
                    "    #{:>3}  {}  total={}  load={}  ingame={}{}",
                    idx + 1,
                    r.exit_dt.format("%H:%M:%S"),
                    t,
                    l,
                    g,
                    tag
                );
            }
        }
    }

    if !all_total.is_empty() || !all_ingame.is_empty() {
        all_total.sort_by(|a, b| a.total_cmp(b));
        all_load.sort_by(|a, b| a.total_cmp(b));
        all_ingame.sort_by(|a, b| a.total_cmp(b));
        clean_total.sort_by(|a, b| a.total_cmp(b));
        stash_total.sort_by(|a, b| a.total_cmp(b));

        let total_s: f64 = all_total.iter().copied().fold(0.0, |a, b| a + b);
        println!();
        println!(
            "=== Summary: {} timed cycles across {} sessions ({:.1} min, {}) ===",
            all_total.len(),
            filtered.len(),
            total_s / 60.0,
            format_duration(total_s.round() as i64)
        );
        if !all_total.is_empty() {
            println!(
                "  Overall:  median={:.2}s  mean={:.2}s  p25={:.2}s  p75={:.2}s  pace={:.1} runs/hr",
                percentile(&all_total, 0.50),
                mean(&all_total),
                percentile(&all_total, 0.25),
                percentile(&all_total, 0.75),
                all_total.len() as f64 / (total_s / 3600.0)
            );
        }
        if !all_load.is_empty() {
            println!(
                "  Load:     min={:.2}s  p25={:.2}s  median={:.2}s  mean={:.2}s  p75={:.2}s",
                all_load[0],
                percentile(&all_load, 0.25),
                percentile(&all_load, 0.50),
                mean(&all_load),
                percentile(&all_load, 0.75)
            );
        }
        if !all_ingame.is_empty() {
            println!(
                "  In-Game:  min={:.2}s  p25={:.2}s  median={:.2}s  mean={:.2}s  p75={:.2}s",
                all_ingame[0],
                percentile(&all_ingame, 0.25),
                percentile(&all_ingame, 0.50),
                mean(&all_ingame),
                percentile(&all_ingame, 0.75)
            );
        }
        if !clean_total.is_empty() {
            println!(
                "  No-stash: {:>4} ({:4.1}%)  median={:.2}s  mean={:.2}s  p10={:.2}s  p90={:.2}s",
                clean_total.len(),
                100.0 * clean_total.len() as f64 / all_total.len() as f64,
                percentile(&clean_total, 0.50),
                mean(&clean_total),
                percentile(&clean_total, 0.10),
                percentile(&clean_total, 0.90)
            );
        }
        if !stash_total.is_empty() {
            println!(
                "  W/ stash: {:>4} ({:4.1}%)  median={:.2}s  mean={:.2}s",
                stash_total.len(),
                100.0 * stash_total.len() as f64 / all_total.len() as f64,
                percentile(&stash_total, 0.50),
                mean(&stash_total)
            );
        }
        if total_s > 0.0 {
            let buckets: &[(f64, f64, &str, &[(f64, f64, &str)])] = &[
                (0.0, 20.0, "  0- 20s", &[]),
                (
                    20.0,
                    30.0,
                    " 20- 30s",
                    &[
                        (20.0, 23.0, "20-23s"),
                        (23.0, 25.0, "23-25s"),
                        (25.0, 28.0, "25-28s"),
                        (28.0, 30.0, "28-30s"),
                    ],
                ),
                (30.0, 40.0, " 30- 40s", &[]),
                (40.0, 60.0, " 40- 60s", &[]),
                (60.0, MAX_RUN_MS as f64 / 1000.0, " 60-120s", &[]),
            ];
            println!("  Distribution:");
            let print_bucket = |indent: &str, lo: f64, hi: f64, label: &str| {
                let (cnt, sum) = all_total
                    .iter()
                    .filter(|&&d| d >= lo && d < hi)
                    .fold((0usize, 0.0_f64), |(c, s), &d| (c + 1, s + d));
                println!(
                    "{indent}{label}: {:>4} runs ({:4.1}% of runs, {:4.1}% of time)",
                    cnt,
                    100.0 * cnt as f64 / all_total.len() as f64,
                    100.0 * sum / total_s
                );
            };
            for &(lo, hi, label, sub) in buckets {
                print_bucket("    ", lo, hi, label);
                for &(slo, shi, slabel) in sub {
                    print_bucket("        ", slo, shi, slabel);
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_build_load_ingame_and_stash() {
        let log = "\
12/8 22:21:42.805  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-08 21:21:42
12/8 22:21:42.868  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 2
12/8 22:24:12.410  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:12.448  [SaveSystem/4] [<>:0]: Mounting Settings at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:18.129  [Render/4] [<>:0]: Mesh vertex format is invalid. Filename: 'data/hd/objects/shrines_other/deer_shrine/model/fx_cloth_lod0.model'
12/8 22:24:19.052  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:36.698  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:39.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:39.791  [SaveSystem/4] [<>:0]: Mounting Settings at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:44.750  [Render/4] [<>:0]: Mesh vertex format is invalid. Filename: 'deer_shrine'
12/8 22:24:45.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:24:59.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:25:01.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
12/8 22:25:01.780  [SaveSystem/4] [<>:0]: Mounting Settings at c:/users/steamuser/Saved Games/Diablo II Resurrected in mode 4
";
        let sess = parse_blz_log_str(log, "sork", 2026).expect("session");
        assert_eq!(sess.build.as_deref(), Some("95041"));
        assert_eq!(sess.runs.len(), 3);

        assert!(sess.runs[0].total_ms.is_none());

        let r2 = &sess.runs[1];
        assert_eq!(r2.total_ms, Some(27_340));
        assert_eq!(r2.load_ms, Some(5_719));
        assert_eq!(r2.ingame_ms, Some(21_621));
        assert!(r2.has_stash);

        let r3 = &sess.runs[2];
        assert_eq!(r3.total_ms, Some(22_000));
        assert_eq!(r3.load_ms, Some(5_000));
        assert_eq!(r3.ingame_ms, Some(17_000));
        assert!(!r3.has_stash);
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
    fn percentiles_basic() {
        let v = vec![10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(percentile(&v, 0.5), 30.0);
        assert_eq!(percentile(&v, 0.25), 20.0);
        assert_eq!(percentile(&v, 0.75), 40.0);
    }

    #[test]
    fn format_watch_line_shows_running_stats() {
        let dt = NaiveDateTime::parse_from_str("2026-12-08 23:00:11", "%Y-%m-%d %H:%M:%S").unwrap();
        let runs = vec![
            LogRun {
                exit_dt: dt,
                total_ms: None,
                load_ms: None,
                ingame_ms: Some(18_800),
                has_stash: false,
            },
            LogRun {
                exit_dt: dt,
                total_ms: Some(24_000),
                load_ms: Some(5_000),
                ingame_ms: Some(19_000),
                has_stash: true,
            },
        ];
        let line = format_watch_line(1, &runs);
        assert!(line.contains("24.00s"));
        assert!(line.contains("5.00s"));
        assert!(line.contains("19.00s"));
        assert!(line.contains("150.0"));
        assert!(line.contains("[stash]"));
    }

    #[test]
    fn format_duration_units() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(32_232), "8h57m12s");
        assert_eq!(format_duration(86_400 + 5 * 3_600 + 22 * 60 + 30), "1d5h22m30s");
    }
}
