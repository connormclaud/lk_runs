mod browser;
mod watch;

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, Datelike, Duration, Local, NaiveDate, NaiveDateTime, NaiveTime};
use clap::Parser;
use comfy_table::{
    Attribute, Cell, CellAlignment, Color, Table, presets::UTF8_HORIZONTAL_ONLY,
};
use owo_colors::OwoColorize;

pub(crate) const TOWN_AFK_MS: i64 = 120_000;
pub(crate) const MIN_RUN_MS: i64 = 10_000;
const MENU_AFK_MS: i64 = 10_000;
const CLUSTER_WINDOW_MS: i64 = 250;

#[derive(Parser, Debug)]
#[command(
    name = "lk_runs",
    about = "Analyze D2R Lower Kurast run efficiency from blz-log.txt files"
)]
struct Args {
    /// Character name filter (matches all characters if omitted)
    #[arg(long, env = "D2R_CHAR")]
    char: Option<String>,

    /// Directory containing archived blz-log-*.txt files
    #[arg(long, env = "D2R_LOG_ARCHIVE_DIR")]
    log_dir: Option<PathBuf>,

    /// Path to live D2R blz-log.txt
    #[arg(long, env = "D2R_LOG")]
    live_log: Option<PathBuf>,

    /// Path to D2R Saved Games directory (instant Save & Exit detection)
    #[arg(long, env = "D2R_SAVE_DIR")]
    save_dir: Option<PathBuf>,

    /// Disable watching the D2R Saved Games directory (use blz-log.txt only)
    #[arg(long)]
    no_save_watch: bool,

    /// Minimum Save & Exit events per session
    #[arg(long, default_value_t = 1)]
    min_runs: usize,

    /// Exclude runs at or above this many seconds as AFK (0 disables town AFK cap)
    #[arg(long, env = "D2R_AFK_SECS")]
    afk_secs: Option<u64>,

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

    /// Launch live ratatui dashboard tailing blz-log.txt
    #[arg(long)]
    watch: bool,

    /// Print a compact single-line live status for overlays (e.g. MangoHud exec=)
    #[arg(long)]
    hud: bool,

    /// Print plain-text summary instead of launching the interactive TUI
    #[arg(long)]
    plain: bool,

    /// Include hidden sessions (*.txt.hidden)
    #[arg(long, short = 'a')]
    all: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct LogRun {
    pub(crate) exit_dt: NaiveDateTime,
    pub(crate) total_ms: Option<i64>,
    pub(crate) load_ms: Option<i64>,
    pub(crate) ingame_ms: Option<i64>,
    pub(crate) has_stash: bool,
    pub(crate) is_menu_afk: bool,
    pub(crate) is_town_afk: bool,
    pub(crate) is_aborted: bool,
}

impl LogRun {
    pub(crate) fn is_afk(&self) -> bool {
        self.is_menu_afk || self.is_town_afk
    }

    pub(crate) fn is_excluded(&self) -> bool {
        self.is_afk() || self.is_aborted
    }
}

#[derive(Clone, Debug)]
pub(crate) struct LogSession {
    pub(crate) start_dt: NaiveDateTime,
    pub(crate) end_dt: NaiveDateTime,
    pub(crate) runs: Vec<LogRun>,
    pub(crate) source: PathBuf,
    pub(crate) is_live: bool,
    pub(crate) is_hidden: bool,
}

#[derive(Clone, Debug)]
pub(crate) struct SessionStats {
    pub(crate) best_s: Option<f64>,
    pub(crate) med_s: Option<f64>,
    pub(crate) p25_s: Option<f64>,
    pub(crate) p75_s: Option<f64>,
    pub(crate) load_med_s: Option<f64>,
    pub(crate) load_p10_s: Option<f64>,
    pub(crate) afk_count: usize,
    pub(crate) ingame_med_s: Option<f64>,
    pub(crate) active_s: f64,
    pub(crate) wall_s: f64,
    pub(crate) afk_pct: Option<f64>,
    pub(crate) rph: f64,
    pub(crate) wall_rph: f64,
    pub(crate) drift_s: Option<f64>,
}

#[derive(Clone, Debug)]
pub(crate) struct TimeBudget {
    pub(crate) load_s: f64,
    pub(crate) ingame_s: f64,
    pub(crate) afk_s: f64,
    pub(crate) total_s: f64,
}

pub(crate) const DIST_BUCKETS: &[(f64, f64, &str)] = &[
    (0.0, 20.0, " 0-20s "),
    (20.0, 23.0, "20-23s "),
    (23.0, 25.0, "23-25s "),
    (25.0, 28.0, "25-28s "),
    (28.0, 32.0, "28-32s "),
    (32.0, 45.0, "32-45s "),
    (45.0, f64::INFINITY, "45s+   "),
];

pub(crate) struct AggregateSummary {
    pub(crate) total_runs: usize,
    pub(crate) active_cycles: usize,
    pub(crate) total_cycles: usize,
    pub(crate) sessions: usize,
    pub(crate) active_s: f64,
    pub(crate) wall_s: f64,
    pub(crate) clean_total_s: f64,
    pub(crate) all_chrono_totals: Vec<f64>,
    pub(crate) all_total: Vec<f64>,
    pub(crate) all_clean_loads: Vec<f64>,
    pub(crate) all_ingame: Vec<f64>,
    pub(crate) clean_total: Vec<f64>,
    pub(crate) stash_total: Vec<f64>,
    pub(crate) total_afk_count: usize,
    pub(crate) budget: TimeBudget,
}

impl AggregateSummary {
    pub(crate) fn from_sessions(sessions: &[LogSession], stats: &[SessionStats]) -> Self {
        let mut all_runs: Vec<LogRun> = Vec::new();
        let mut all_chrono_totals: Vec<f64> = Vec::new();
        let mut all_clean_loads: Vec<f64> = Vec::new();
        let mut all_ingame: Vec<f64> = Vec::new();
        let mut clean_total: Vec<f64> = Vec::new();
        let mut stash_total: Vec<f64> = Vec::new();
        let mut total_runs = 0usize;
        let mut total_afk_count = 0usize;
        let mut total_cycles = 0usize;
        let mut wall_s = 0.0_f64;

        for (s, st) in sessions.iter().zip(stats.iter()) {
            total_runs += s.runs.len();
            total_afk_count += st.afk_count;
            total_cycles += s.runs.len().saturating_sub(1);
            wall_s += st.wall_s;
            all_runs.extend(s.runs.iter().cloned());

            for r in &s.runs {
                if !r.is_excluded()
                    && let Some(ms) = r.total_ms
                {
                    let sec = ms as f64 / 1000.0;
                    all_chrono_totals.push(sec);
                    if r.has_stash {
                        stash_total.push(sec);
                    } else {
                        clean_total.push(sec);
                    }
                }
                if let Some(ms) = r.load_ms
                    && !r.is_menu_afk
                    && !r.is_aborted
                {
                    all_clean_loads.push(ms as f64 / 1000.0);
                }
                if let Some(ms) = r.ingame_ms
                    && !r.is_town_afk
                    && !r.is_aborted
                {
                    all_ingame.push(ms as f64 / 1000.0);
                }
            }
        }

        let mut all_total = all_chrono_totals.clone();
        all_total.sort_by(|a, b| a.total_cmp(b));
        all_clean_loads.sort_by(|a, b| a.total_cmp(b));
        all_ingame.sort_by(|a, b| a.total_cmp(b));
        clean_total.sort_by(|a, b| a.total_cmp(b));
        stash_total.sort_by(|a, b| a.total_cmp(b));

        let clean_total_s: f64 = all_total.iter().copied().fold(0.0, |a, b| a + b);
        let budget = time_budget(&all_runs);
        let active_s = if budget.total_s > 0.0 {
            budget.load_s + budget.ingame_s
        } else {
            all_ingame.iter().copied().fold(0.0, |a, b| a + b)
        };

        Self {
            total_runs,
            active_cycles: all_total.len(),
            total_cycles,
            sessions: sessions.iter().filter(|s| !s.runs.is_empty()).count(),
            active_s,
            wall_s,
            clean_total_s,
            all_chrono_totals,
            all_total,
            all_clean_loads,
            all_ingame,
            clean_total,
            stash_total,
            total_afk_count,
            budget,
        }
    }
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
}

fn default_config_path() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("lk_runs/config.toml");
    }
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".config/lk_runs/config.toml")
}

#[derive(Default, Debug, PartialEq, Eq)]
struct FileConfig {
    char: Option<String>,
    log_dir: Option<PathBuf>,
    live_log: Option<PathBuf>,
    save_dir: Option<PathBuf>,
    save_watch: Option<bool>,
    afk_secs: Option<u64>,
}

fn expand_tilde(raw: &str, home: Option<&Path>) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(h) = home
    {
        return h.join(rest);
    }
    if raw == "~"
        && let Some(h) = home
    {
        return h.to_path_buf();
    }
    PathBuf::from(raw)
}

fn unquote(s: &str) -> &str {
    let s = s.trim();
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn parse_config_str(content: &str, home: Option<&Path>) -> FileConfig {
    let mut cfg = FileConfig::default();
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let Some((key, val)) = trimmed.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = unquote(val);
        if val.is_empty() {
            continue;
        }
        match key {
            "char" => cfg.char = Some(val.to_string()),
            "log_dir" => cfg.log_dir = Some(expand_tilde(val, home)),
            "live_log" => cfg.live_log = Some(expand_tilde(val, home)),
            "save_dir" => cfg.save_dir = Some(expand_tilde(val, home)),
            "save_watch" => {
                if let Ok(b) = val.parse::<bool>() {
                    cfg.save_watch = Some(b);
                }
            }
            "afk_secs" => {
                if let Ok(s) = val.parse::<u64>() {
                    cfg.afk_secs = Some(s);
                }
            }
            _ => {}
        }
    }
    cfg
}

fn load_file_config() -> FileConfig {
    let path = default_config_path();
    let Ok(content) = fs::read_to_string(path) else {
        return FileConfig::default();
    };
    let home = env::var_os("HOME").map(PathBuf::from);
    parse_config_str(&content, home.as_deref())
}
fn default_live_log_path() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/Steam/steamapps/common/Diablo II Resurrected/blz-log.txt")
}

fn default_save_dir() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/Steam/steamapps/compatdata/2536520/pfx/drive_c/users/steamuser/Saved Games/Diablo II Resurrected")
}

fn default_archive_dir() -> PathBuf {
    if let Some(xdg) = env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return PathBuf::from(xdg).join("lk_runs/logs");
    }
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".local/share/lk_runs/logs")
}

fn parse_mount_name(line: &str) -> Option<&str> {
    let rest = line.split_once("Mounting ")?.1;
    let name = rest.split_once(" at ")?.0;
    (!name.is_empty()).then_some(name)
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

pub(crate) fn resolve_town_afk_ms(afk_secs: Option<u64>) -> Option<i64> {
    match afk_secs {
        Some(0) => None,
        Some(s) => Some(i64::try_from(s).unwrap_or(i64::MAX).saturating_mul(1_000)),
        None => Some(TOWN_AFK_MS),
    }
}

#[cfg(test)]
pub(crate) fn parse_blz_log_str(
    content: &str,
    character: Option<&str>,
    fallback_year: i32,
) -> Option<LogSession> {
    parse_blz_log_str_with_afk(content, character, fallback_year, Some(TOWN_AFK_MS))
}

pub(crate) fn parse_blz_log_str_with_afk(
    content: &str,
    character: Option<&str>,
    fallback_year: i32,
    town_afk_ms: Option<i64>,
) -> Option<LogSession> {
    let mut year = fallback_year;
    let mut session_start: Option<NaiveDateTime> = None;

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

        if !(line.contains("[SaveSystem/4]") && line.contains(" in mode 4")) {
            continue;
        }

        let Some(mut dt) = parse_line_ts(line, year) else {
            continue;
        };
        if let Some(pm) = prev_month
            && pm == 12
            && dt.month() == 1
        {
            year += 1;
            if let Some(next_dt) = parse_line_ts(line, year) {
                dt = next_dt;
            }
        }
        prev_month = Some(dt.month());
        if session_start.is_none() {
            session_start = Some(dt);
        }

        let ms = dt.and_utc().timestamp_millis();
        if let Some(name) = parse_mount_name(line) {
            if name.eq_ignore_ascii_case("Settings") {
                raw_events.push(RawEvent::SaveSettings(dt, ms));
            } else if name.to_ascii_lowercase().contains("sharedstash") {
                raw_events.push(RawEvent::SaveSharedStash(dt, ms));
            } else if character.is_none_or(|c| name.eq_ignore_ascii_case(c)) {
                raw_events.push(RawEvent::SaveChar(dt, ms));
            }
        }
    }

    let mut clusters: Vec<SaveCluster> = Vec::new();
    for ev in raw_events {
        let (dt, ms, is_char, is_settings, is_stash) = match ev {
            RawEvent::SaveChar(dt, ms) => (dt, ms, true, false, false),
            RawEvent::SaveSettings(dt, ms) => (dt, ms, false, true, false),
            RawEvent::SaveSharedStash(dt, ms) => (dt, ms, false, false, true),
        };
        if let Some(c) = clusters.last_mut()
            && ms - c.end_ms <= CLUSTER_WINDOW_MS
        {
            c.end_ms = ms;
            c.has_char |= is_char;
            c.has_settings |= is_settings;
            c.has_shared_stash |= is_stash;
        } else {
            clusters.push(SaveCluster {
                start_ms: ms,
                end_ms: ms,
                start_dt: dt,
                has_char: is_char,
                has_settings: is_settings,
                has_shared_stash: is_stash,
            });
        }
    }

    let mut runs: Vec<LogRun> = Vec::new();
    let mut prev_exit_ms: Option<i64> = None;
    let mut current_enter_ms: Option<i64> = None;
    let mut mid_stash_saves: usize = 0;

    for c in clusters {
        if c.has_char && c.has_settings {
            let exit_ms = c.start_ms;
            let load_anchor =
                current_enter_ms.filter(|&e| prev_exit_ms.is_none_or(|pe| e - pe <= MENU_AFK_MS));

            let total_ms = prev_exit_ms.and_then(|pe| {
                let dt = exit_ms - pe;
                (dt > 0).then_some(dt)
            });
            let load_ms = match (prev_exit_ms, load_anchor) {
                (Some(pe), Some(la)) => {
                    let dt = la - pe;
                    (dt > 0).then_some(dt)
                }
                _ => None,
            };
            let ingame_ms = load_anchor.and_then(|la| {
                let dt = exit_ms - la;
                (dt > 0).then_some(dt)
            });
            let is_menu_afk = load_ms.is_some_and(|l| l > MENU_AFK_MS);
            let is_town_afk = town_afk_ms.is_some_and(|cap| {
                ingame_ms.is_some_and(|ig| ig >= cap)
                    || (load_anchor.is_none() && total_ms.is_some_and(|t| t >= cap))
            });
            let is_aborted = !is_menu_afk
                && !is_town_afk
                && total_ms.is_some_and(|t| t < MIN_RUN_MS);

            runs.push(LogRun {
                exit_dt: c.start_dt,
                total_ms,
                load_ms,
                ingame_ms,
                has_stash: mid_stash_saves > 0,
                is_menu_afk,
                is_town_afk,
                is_aborted,
            });

            prev_exit_ms = Some(exit_ms);
            current_enter_ms = None;
            mid_stash_saves = 0;
        } else {
            if (c.has_char || c.has_shared_stash) && current_enter_ms.is_none() {
                current_enter_ms = Some(c.start_ms);
            }
            if c.has_shared_stash {
                mid_stash_saves += 1;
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
        source: PathBuf::new(),
        is_live: false,
        is_hidden: false,
    })
}

pub(crate) fn toggle_session_hidden(sess: &mut LogSession) -> Result<bool> {
    if sess.is_live {
        return Ok(false);
    }
    let new_path = if sess.is_hidden {
        let Some(name) = sess.source.file_name().and_then(|n| n.to_str()) else {
            return Ok(false);
        };
        let Some(unhidden) = name.strip_suffix(".hidden") else {
            return Ok(false);
        };
        sess.source.with_file_name(unhidden)
    } else {
        let mut os = sess.source.as_os_str().to_os_string();
        os.push(".hidden");
        PathBuf::from(os)
    };
    if new_path.exists() {
        anyhow::bail!("target already exists: {}", new_path.display());
    }
    fs::rename(&sess.source, &new_path).with_context(|| {
        format!(
            "failed renaming {} to {}",
            sess.source.display(),
            new_path.display()
        )
    })?;
    sess.source = new_path;
    sess.is_hidden = !sess.is_hidden;
    Ok(true)
}

pub(crate) struct SessionQuery {
    pub(crate) archive_dir: PathBuf,
    pub(crate) live_log: PathBuf,
    pub(crate) save_dir: Option<PathBuf>,
    pub(crate) character: Option<String>,
    pub(crate) min_runs: usize,
    pub(crate) days: Option<i64>,
    pub(crate) since: Option<NaiveDate>,
    pub(crate) until: Option<NaiveDate>,
    pub(crate) town_afk_ms: Option<i64>,
}

impl SessionQuery {
    pub(crate) fn load(&self, include_hidden: bool, exempt_live_min_runs: bool) -> Result<Vec<LogSession>> {
        let sessions = load_log_sessions(
            &self.archive_dir,
            &self.live_log,
            self.character.as_deref(),
            include_hidden,
            self.town_afk_ms,
        )?;
        let cutoff_dt = self
            .days
            .map(|d| (Local::now() - Duration::days(d)).naive_local());

        Ok(sessions
            .into_iter()
            .filter(|s| (exempt_live_min_runs && s.is_live) || s.runs.len() >= self.min_runs)
            .filter(|s| {
                if let Some(cut) = cutoff_dt
                    && s.start_dt < cut
                {
                    return false;
                }
                let date = s.start_dt.date();
                if let Some(lo) = self.since
                    && date < lo
                {
                    return false;
                }
                if let Some(hi) = self.until
                    && date > hi
                {
                    return false;
                }
                true
            })
            .collect())
    }
}

fn load_log_sessions(
    archive_dir: &Path,
    live_log: &Path,
    character: Option<&str>,
    include_hidden: bool,
    town_afk_ms: Option<i64>,
) -> Result<Vec<LogSession>> {
    let mut paths: Vec<(PathBuf, bool, bool)> = Vec::new();
    let mut hidden_paths: Vec<(PathBuf, bool, bool)> = Vec::new();

    // Check live log first, then visible archives, then hidden archives so
    // live and visible files always win deduplication over hidden copies.
    if live_log.is_file() {
        paths.push((live_log.to_path_buf(), true, false));
    }
    if archive_dir.is_dir() {
        for entry in fs::read_dir(archive_dir)
            .with_context(|| format!("failed reading {}", archive_dir.display()))?
        {
            let entry = entry?;
            let path = entry.path();
            if path.is_file()
                && let Some(name) = path.file_name().and_then(|n| n.to_str())
                && name.starts_with("blz-log")
            {
                if name.ends_with(".txt") {
                    paths.push((path, false, false));
                } else if include_hidden && name.ends_with(".txt.hidden") {
                    hidden_paths.push((path, false, true));
                }
            }
        }
    }
    paths.extend(hidden_paths);

    let fallback_year = Local::now().year();
    let mut sessions: Vec<LogSession> = Vec::new();
    let mut seen_starts: HashSet<NaiveDateTime> = HashSet::new();

    for (path, is_live, is_hidden) in paths {
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        if let Some(mut sess) =
            parse_blz_log_str_with_afk(&content, character, fallback_year, town_afk_ms)
            && seen_starts.insert(sess.start_dt)
        {
            sess.source = path;
            sess.is_live = is_live;
            sess.is_hidden = is_hidden;
            sessions.push(sess);
        }
    }

    sessions.sort_by_key(|s| s.start_dt);
    Ok(sessions)
}

pub(crate) fn percentile(sorted: &[f64], p: f64) -> f64 {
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

pub(crate) fn mean(vals: &[f64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().copied().fold(0.0, |a, b| a + b) / vals.len() as f64
}

pub(crate) fn compute_drift(chronological_totals: &[f64]) -> Option<f64> {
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

pub(crate) fn compute_stats(runs: &[LogRun]) -> SessionStats {
    let mut chrono_totals: Vec<f64> = Vec::new();
    let mut clean_loads: Vec<f64> = Vec::new();
    let mut ingames: Vec<f64> = Vec::new();
    let mut afk_count = 0usize;

    for r in runs {
        if r.is_afk() {
            afk_count += 1;
        } else if !r.is_aborted
            && let Some(ms) = r.total_ms
        {
            chrono_totals.push(ms as f64 / 1000.0);
        }
        if let Some(ms) = r.load_ms
            && !r.is_menu_afk
            && !r.is_aborted
        {
            clean_loads.push(ms as f64 / 1000.0);
        }
        if let Some(ms) = r.ingame_ms
            && !r.is_town_afk
            && !r.is_aborted
        {
            ingames.push(ms as f64 / 1000.0);
        }
    }

    let drift_s = compute_drift(&chrono_totals);

    let mut totals = chrono_totals;
    totals.sort_by(|a, b| a.total_cmp(b));
    clean_loads.sort_by(|a, b| a.total_cmp(b));
    ingames.sort_by(|a, b| a.total_cmp(b));

    let budget = time_budget(runs);
    let clean_total_s: f64 = totals.iter().copied().fold(0.0, |a, b| a + b);

    let active_s: f64 = if budget.total_s > 0.0 {
        budget.load_s + budget.ingame_s
    } else {
        ingames.iter().copied().fold(0.0, |a, b| a + b)
    };

    let wall_s = match (runs.first(), runs.last()) {
        (Some(a), Some(b)) => (b.exit_dt - a.exit_dt).num_milliseconds().max(0) as f64 / 1000.0,
        _ => 0.0,
    };

    let afk_pct = if budget.total_s > 0.0 {
        Some((100.0 * budget.afk_s / budget.total_s).clamp(0.0, 100.0))
    } else {
        None
    };

    let rph = if clean_total_s > 0.0 && !totals.is_empty() {
        totals.len() as f64 / (clean_total_s / 3600.0)
    } else {
        0.0
    };

    let completed_cycles = runs.len().saturating_sub(1);
    let wall_rph = if wall_s > 0.0 && completed_cycles > 0 {
        completed_cycles as f64 / (wall_s / 3600.0)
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
        afk_count,
        ingame_med_s: (!ingames.is_empty()).then(|| percentile(&ingames, 0.50)),
        active_s,
        wall_s,
        afk_pct,
        rph,
        wall_rph,
        drift_s,
    }
}

pub(crate) fn time_budget(runs: &[LogRun]) -> TimeBudget {
    let mut load_s = 0.0_f64;
    let mut ingame_s = 0.0_f64;
    let mut afk_s = 0.0_f64;

    for r in runs {
        if r.is_aborted {
            continue;
        }
        let Some(t_ms) = r.total_ms else {
            continue;
        };
        if let (Some(l_ms), Some(ig_ms)) = (r.load_ms, r.ingame_ms) {
            if r.is_menu_afk {
                afk_s += l_ms as f64 / 1000.0;
            } else {
                load_s += l_ms as f64 / 1000.0;
            }
            if r.is_town_afk {
                afk_s += ig_ms as f64 / 1000.0;
            } else {
                ingame_s += ig_ms as f64 / 1000.0;
            }
        } else if r.is_afk() {
            afk_s += t_ms as f64 / 1000.0;
        } else {
            ingame_s += t_ms as f64 / 1000.0;
        }
    }
    let total_s = load_s + ingame_s + afk_s;
    TimeBudget {
        load_s,
        ingame_s,
        afk_s,
        total_s,
    }
}

pub(crate) fn sparkline(vals: &[f64], max_len: usize) -> String {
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

fn format_budget_bar(b: &TimeBudget, afk_count: usize, width: usize) -> String {
    if b.total_s <= 0.0 {
        return String::new();
    }
    let lp = 100.0 * b.load_s / b.total_s;
    let ip = 100.0 * b.ingame_s / b.total_s;
    let ap = 100.0 * b.afk_s / b.total_s;

    let wl = ((lp / 100.0) * width as f64).round() as usize;
    let wa = (((ap / 100.0) * width as f64).round() as usize).min(width.saturating_sub(wl));
    let wi = width.saturating_sub(wl + wa);

    let afk_label = if b.afk_s >= 1.0 && afk_count > 0 {
        format!(
            "AFK {ap:.0}% ({}, {afk_count} breaks)",
            format_duration(b.afk_s.round() as i64)
        )
    } else if b.afk_s >= 1.0 {
        format!("AFK {ap:.0}% ({})", format_duration(b.afk_s.round() as i64))
    } else {
        format!("AFK {ap:.0}%")
    };

    if b.load_s > 0.0 {
        format!(
            "{}{}{}  {}  {}  {}",
            "█".repeat(wl).cyan(),
            "█".repeat(wi).green(),
            "█".repeat(wa).yellow(),
            format!("Load {lp:.0}%").cyan(),
            format!("InGame {ip:.0}%").green(),
            afk_label.yellow()
        )
    } else {
        format!(
            "{}{}  {}  {}",
            "█".repeat(wi).green(),
            "█".repeat(wa).yellow(),
            format!("Active {ip:.0}%").green(),
            afk_label.yellow()
        )
    }
}

pub(crate) fn format_duration(total_s: i64) -> String {
    let rem = total_s.max(0);
    if rem < 60 {
        return format!("{rem}s");
    }
    let total_m = (rem + 30) / 60;
    let h = total_m / 60;
    let m = total_m % 60;
    if h > 0 {
        format!("{h}h {m:02}m")
    } else {
        format!("{m}m")
    }
}

pub(crate) fn format_compact_ms(ms: Option<i64>) -> String {
    match ms {
        Some(v) if v >= 3_600_000 => {
            let total_m = (v as f64 / 60_000.0).round() as i64;
            format!("{:>6}", format!("{}h{:02}m", total_m / 60, total_m % 60))
        }
        Some(v) if v >= 100_000 => {
            let total_s = (v as f64 / 1000.0).round() as i64;
            format!("{:>6}", format!("{}m{:02}s", total_s / 60, total_s % 60))
        }
        Some(v) => format!("{:5.1}s", v as f64 / 1000.0),
        None => "    -".to_string(),
    }
}

pub(crate) fn format_drift_plain(drift: Option<f64>) -> String {
    match drift {
        Some(d) => format!("{d:+.1}s"),
        None => "-".to_string(),
    }
}

fn format_drift_colored(drift: Option<f64>) -> String {
    match drift {
        Some(d) if d <= -0.3 => format!("{d:+.1}s").green().to_string(),
        Some(d) if d >= 0.5 => format!("{d:+.1}s").yellow().to_string(),
        Some(d) => format!("{d:+.1}s").dimmed().to_string(),
        None => "-".dimmed().to_string(),
    }
}

fn rcell(text: impl Into<String>) -> Cell {
    Cell::new(text.into()).set_alignment(CellAlignment::Right)
}

const HUD_SAVE_CLUSTER_MS: i64 = 500;
const HUD_RECONCILE_TOLERANCE_MS: i64 = 2_000;

fn parse_session_header_dt(content: &str, fallback_year: i32) -> Option<NaiveDateTime> {
    for line in content.lines() {
        if line.contains("[D2Win/2]") && line.contains("BUILD:") {
            let year = parse_header_year(line).unwrap_or(fallback_year);
            if let Some(dt) = parse_line_ts(line, year) {
                return Some(dt);
            }
        }
    }
    None
}

fn file_mtime_local(path: &Path) -> Option<NaiveDateTime> {
    let mtime = fs::metadata(path).ok()?.modified().ok()?;
    Some(DateTime::<Local>::from(mtime).naive_local())
}

fn find_char_save_mtime(save_dir: &Path, character: Option<&str>) -> Option<NaiveDateTime> {
    if let Some(c) = character
        && let Some(dt) = file_mtime_local(&save_dir.join(format!("{c}.d2s")))
    {
        return Some(dt);
    }
    let mut latest: Option<NaiveDateTime> = None;
    for entry in fs::read_dir(save_dir).ok()?.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some((stem, ext)) = name_str.rsplit_once('.') else {
            continue;
        };
        if stem.is_empty() || !ext.eq_ignore_ascii_case("d2s") {
            continue;
        }
        if character.is_some_and(|c| !stem.eq_ignore_ascii_case(c)) {
            continue;
        }
        if let Ok(meta) = entry.metadata()
            && let Ok(mtime) = meta.modified()
        {
            let dt = DateTime::<Local>::from(mtime).naive_local();
            if latest.is_none_or(|prev| dt > prev) {
                latest = Some(dt);
            }
        }
    }
    latest
}

fn probe_pending_save_run(
    save_dir: &Path,
    character: Option<&str>,
    last_log_exit: Option<NaiveDateTime>,
    session_header: Option<NaiveDateTime>,
    town_afk_ms: Option<i64>,
) -> Option<LogRun> {
    let dir = watch::resolve_watch_dir(save_dir)?;
    let settings_dt = file_mtime_local(&dir.join("Settings.json"))?;
    let char_dt = find_char_save_mtime(&dir, character)?;

    let settings_ms = settings_dt.and_utc().timestamp_millis();
    let char_ms = char_dt.and_utc().timestamp_millis();
    if (settings_ms - char_ms).abs() > HUD_SAVE_CLUSTER_MS {
        return None;
    }

    let exit_dt = char_dt.min(settings_dt);
    let exit_ms = exit_dt.and_utc().timestamp_millis();
    if let Some(last_exit) = last_log_exit {
        if exit_ms <= last_exit.and_utc().timestamp_millis() + HUD_RECONCILE_TOLERANCE_MS {
            return None;
        }
    } else if session_header.is_none_or(|hdr| exit_dt < hdr) {
        return None;
    }

    let total_ms = last_log_exit.and_then(|pe| {
        let delta = exit_ms - pe.and_utc().timestamp_millis();
        (delta > 0).then_some(delta)
    });
    let is_town_afk = town_afk_ms.is_some_and(|cap| total_ms.is_some_and(|t| t >= cap));
    let is_aborted = !is_town_afk && total_ms.is_some_and(|t| t < MIN_RUN_MS);
    Some(LogRun {
        exit_dt,
        total_ms,
        load_ms: None,
        ingame_ms: None,
        has_stash: false,
        is_menu_afk: false,
        is_town_afk,
        is_aborted,
    })
}

fn format_hud_line(runs: &[LogRun]) -> String {
    let Some(last) = runs.last() else {
        return "waiting...".to_string();
    };
    let st = compute_stats(runs);
    let mut parts = vec![format!("#{}", runs.len())];

    if let Some(ms) = last.total_ms {
        let tot = format_compact_ms(Some(ms)).trim().to_string();
        if last.is_afk() {
            parts.push(format!("{tot} afk"));
        } else if last.is_aborted {
            parts.push(format!("{tot} abort"));
        } else if let Some(med) = st.med_s {
            let delta = ms as f64 / 1000.0 - med;
            parts.push(format!("{tot} ({delta:+.1}s)"));
        } else {
            parts.push(tot);
        }
    }
    match (st.med_s, st.rph > 0.0) {
        (Some(med), true) => parts.push(format!("{med:.1}s {:.0}/h", st.rph)),
        (Some(med), false) => parts.push(format!("{med:.1}s")),
        (None, true) => parts.push(format!("{:.0}/h", st.rph)),
        (None, false) => {}
    }

    parts.join("  ")
}

fn build_hud_line(
    live_log: &Path,
    save_dir: Option<&Path>,
    character: Option<&str>,
    town_afk_ms: Option<i64>,
) -> String {
    let Ok(content) = fs::read_to_string(live_log) else {
        return "waiting...".to_string();
    };
    let fallback_year = Local::now().year();
    let header_dt = parse_session_header_dt(&content, fallback_year);
    let mut runs = parse_blz_log_str_with_afk(&content, character, fallback_year, town_afk_ms)
        .map(|s| s.runs)
        .unwrap_or_default();

    if let Some(dir) = save_dir
        && let Some(pending) = probe_pending_save_run(
            dir,
            character,
            runs.last().map(|r| r.exit_dt),
            header_dt,
            town_afk_ms,
        )
    {
        runs.push(pending);
    }

    format_hud_line(&runs)
}

fn main() -> Result<()> {
    let args = Args::parse();
    let cfg = load_file_config();

    let live_log = args
        .live_log
        .or(cfg.live_log)
        .unwrap_or_else(default_live_log_path);
    let save_watch = !args.no_save_watch && cfg.save_watch.unwrap_or(true);
    let save_dir = save_watch.then(|| {
        args.save_dir
            .or(cfg.save_dir)
            .unwrap_or_else(default_save_dir)
    });
    let char_opt = args.char.or(cfg.char);
    let character = char_opt.as_deref();
    let town_afk_ms = resolve_town_afk_ms(args.afk_secs.or(cfg.afk_secs));

    if args.watch {
        return watch::run(&live_log, save_dir.as_deref(), character, town_afk_ms);
    }

    if args.hud {
        println!(
            "{}",
            build_hud_line(&live_log, save_dir.as_deref(), character, town_afk_ms)
        );
        return Ok(());
    }

    let archive_dir = args
        .log_dir
        .or(cfg.log_dir)
        .unwrap_or_else(default_archive_dir);
    let interactive = std::io::stdout().is_terminal() && !args.runs && !args.plain;
    let query = SessionQuery {
        archive_dir,
        live_log,
        save_dir,
        character: char_opt,
        min_runs: args.min_runs,
        days: args.days,
        since: args.since,
        until: args.until,
        town_afk_ms,
    };
    let mut filtered = query.load(interactive || args.all, interactive)?;

    if interactive {
        return browser::run(filtered, &query, args.all, args.last);
    }

    if filtered.is_empty() {
        println!("No blz-log sessions matched the given filters.");
        return Ok(());
    }

    if let Some(n) = args.last
        && filtered.len() > n
    {
        filtered = filtered.split_off(filtered.len() - n);
    }

    let stats: Vec<SessionStats> = filtered.iter().map(|s| compute_stats(&s.runs)).collect();
    let summary = AggregateSummary::from_sessions(&filtered, &stats);

    let mut table = Table::new();
    table.load_style(UTF8_HORIZONTAL_ONLY).set_header(vec![
        Cell::new("Start").add_attribute(Attribute::Bold),
        rcell("Dur").add_attribute(Attribute::Bold),
        rcell("Runs").add_attribute(Attribute::Bold),
        rcell("Best").add_attribute(Attribute::Bold),
        rcell("Med").add_attribute(Attribute::Bold),
        rcell("p25-p75").add_attribute(Attribute::Bold),
        rcell("Load(p10)").add_attribute(Attribute::Bold),
        rcell("InGame").add_attribute(Attribute::Bold),
        rcell("Run/h").add_attribute(Attribute::Bold),
        rcell("Wall/h").add_attribute(Attribute::Bold),
        rcell("AFK%").add_attribute(Attribute::Bold),
        rcell("Drift").add_attribute(Attribute::Bold),
    ]);

    let mut prev_date: Option<NaiveDate> = None;

    for (s, st) in filtered.iter().zip(stats.iter()) {

        let date = s.start_dt.date();
        let start_str = if prev_date == Some(date) {
            format!("           {}", s.start_dt.format("%H:%M"))
        } else {
            prev_date = Some(date);
            s.start_dt.format("%Y-%m-%d %H:%M").to_string()
        };
        let start_cell = if s.is_hidden {
            Cell::new(format!("{start_str} [H]")).fg(Color::DarkGrey)
        } else {
            Cell::new(start_str)
        };
        let dur_str = format_duration(st.active_s.round() as i64);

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
            (Some(m), Some(p)) => rcell(format!("{m:.1}({p:.1})")).fg(Color::Cyan),
            _ => rcell("-").fg(Color::DarkGrey),
        };
        let ig_cell = match st.ingame_med_s {
            Some(v) => rcell(format!("{v:.1}s")),
            None => rcell("-").fg(Color::DarkGrey),
        };
        let rph_cell = if st.rph > 0.0 {
            rcell(format!("{:.1}", st.rph))
        } else {
            rcell("-").fg(Color::DarkGrey)
        };
        let wall_rph_cell = if st.wall_rph > 0.0 {
            rcell(format!("{:.1}", st.wall_rph)).fg(Color::DarkGrey)
        } else {
            rcell("-").fg(Color::DarkGrey)
        };
        let afk_cell = match st.afk_pct {
            Some(p) if p <= 10.0 => rcell(format!("{p:.0}%")).fg(Color::Green),
            Some(p) if p > 25.0 => rcell(format!("{p:.0}%")).fg(Color::Yellow),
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
            start_cell,
            rcell(dur_str),
            rcell(s.runs.len().to_string()),
            best_cell,
            med_cell,
            iqr_cell,
            load_cell,
            ig_cell,
            rph_cell,
            wall_rph_cell,
            afk_cell,
            drift_cell,
        ]);
    }

    println!("{table}");

    if args.runs {
        for s in &filtered {
            let st = compute_stats(&s.runs);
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
                let delta = if r.is_excluded() {
                    "    - ".dimmed().to_string()
                } else {
                    match (r.total_ms, st.med_s) {
                        (Some(ms), Some(m)) => {
                            let d = ms as f64 / 1000.0 - m;
                            if d <= -0.5 {
                                format!("{d:+5.1}s").green().to_string()
                            } else if d >= 1.0 {
                                format!("{d:+5.1}s").yellow().to_string()
                            } else {
                                format!("{d:+5.1}s").dimmed().to_string()
                            }
                        }
                        _ => "    - ".dimmed().to_string(),
                    }
                };
                let mut tags = String::new();
                if r.has_stash {
                    tags.push_str(&format!(" {}", "[stash]".magenta()));
                }
                if r.is_afk() {
                    tags.push_str(&format!(" {}", "[afk]".yellow()));
                }
                if r.is_aborted {
                    tags.push_str(&format!(" {}", "[abort]".red()));
                }
                let load_str = if r.is_menu_afk {
                    format_compact_ms(r.load_ms).yellow().to_string()
                } else {
                    format_compact_ms(r.load_ms).cyan().to_string()
                };
                let ig_str = if r.is_town_afk {
                    format_compact_ms(r.ingame_ms).yellow().to_string()
                } else {
                    format_compact_ms(r.ingame_ms)
                };
                println!(
                    "  {:>3}  {}  {} ({})  load={}  ingame={}{}",
                    idx + 1,
                    r.exit_dt.format("%H:%M:%S").to_string().dimmed(),
                    format_compact_ms(r.total_ms).bold(),
                    delta,
                    load_str,
                    ig_str,
                    tags
                );
            }
        }
    }

    if !summary.all_chrono_totals.is_empty()
        || !summary.all_ingame.is_empty()
        || summary.budget.total_s > 0.0
        || summary.total_afk_count > 0
    {
        let wall_pct = if summary.wall_s > 0.0 && summary.budget.total_s > 0.0 {
            format!(
                ", {:.0}% AFK of {} wall",
                (100.0 * summary.budget.afk_s / summary.budget.total_s).clamp(0.0, 100.0),
                format_duration(summary.wall_s.round() as i64)
            )
        } else {
            String::new()
        };

        println!();
        println!(
            "{}",
            format!(
                "Summary: {} active cycles ({} total) across {} sessions ({}{})",
                summary.active_cycles,
                summary.total_cycles,
                summary.sessions,
                format_duration(summary.active_s.round() as i64),
                wall_pct
            )
            .bold()
        );

        if !summary.all_total.is_empty() {
            let active_pace = summary.all_total.len() as f64 / (summary.clean_total_s / 3600.0);
            let wall_pace_str = if summary.wall_s > 0.0 && summary.total_cycles > 0 {
                let wall_pace = summary.total_cycles as f64 / (summary.wall_s / 3600.0);
                format!(" {}", format!("({wall_pace:.1}/hr wall)").dimmed())
            } else {
                String::new()
            };
            println!(
                "  {}  best={}  med={}  mean={:.1}s  p25-p75={:.1}-{:.1}s  pace={}{}",
                "Overall ".bold(),
                format!("{:.1}s", summary.all_total[0]).green().bold(),
                format!("{:.1}s", percentile(&summary.all_total, 0.50)).bold(),
                mean(&summary.all_total),
                percentile(&summary.all_total, 0.25),
                percentile(&summary.all_total, 0.75),
                format!("{active_pace:.1}/hr").bright_cyan(),
                wall_pace_str
            );
        }
        if summary.budget.total_s > 0.0 {
            println!(
                "  {}  {}",
                "Budget  ".bold(),
                format_budget_bar(&summary.budget, summary.total_afk_count, 28)
            );
        }
        if !summary.all_total.is_empty() {
            println!(
                "  {}  {}  drift={}",
                "Trend   ".bold(),
                sparkline(&summary.all_chrono_totals, 32).bright_blue(),
                format_drift_colored(compute_drift(&summary.all_chrono_totals))
            );
        }
        if !summary.all_clean_loads.is_empty() {
            println!(
                "  {}  p10={}  med={}  min={:.1}s",
                "Load    ".bold(),
                format!("{:.1}s", percentile(&summary.all_clean_loads, 0.10))
                    .cyan()
                    .bold(),
                format!("{:.1}s", percentile(&summary.all_clean_loads, 0.50)).cyan(),
                summary.all_clean_loads[0]
            );
        }
        if !summary.all_ingame.is_empty() {
            println!(
                "  {}  min={:.1}s  p25={:.1}s  med={:.1}s  p75={:.1}s",
                "In-Game ".bold(),
                summary.all_ingame[0],
                percentile(&summary.all_ingame, 0.25),
                percentile(&summary.all_ingame, 0.50),
                percentile(&summary.all_ingame, 0.75)
            );
        }
        if !summary.clean_total.is_empty() && !summary.stash_total.is_empty() {
            println!(
                "  {}  clean={} (med {:.1}s)  stash={} (med {:.1}s)",
                "Stash   ".bold(),
                summary.clean_total.len(),
                percentile(&summary.clean_total, 0.50),
                summary.stash_total.len().to_string().magenta(),
                percentile(&summary.stash_total, 0.50)
            );
        }

        if summary.clean_total_s > 0.0 {
            println!("  {}", "Distribution:".bold());
            for &(lo, hi, label) in DIST_BUCKETS {
                let cnt = summary
                    .all_total
                    .iter()
                    .filter(|&&d| d >= lo && d < hi)
                    .count();
                if cnt == 0 {
                    continue;
                }
                let pct = 100.0 * cnt as f64 / summary.all_total.len() as f64;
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
    fn parses_load_ingame_stash_and_ignores_late_midrun_save() {
        let log = "\
12/8 22:21:42.805  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-08 21:21:42
12/8 22:24:12.410  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:12.448  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:19.052  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:36.698  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/path in mode 4
12/8 22:24:39.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:24:39.791  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:56.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:25:12.750  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/8 22:25:12.780  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        let sess = parse_blz_log_str(log, Some("sork"), 2026).expect("session");
        assert_eq!(sess.runs.len(), 3);

        // Run 2: prompt initial save at +6.642s (<= 10s) gives load/ingame split + stash tag.
        let r2 = &sess.runs[1];
        assert_eq!(r2.total_ms, Some(27_340));
        assert_eq!(r2.load_ms, Some(6_642));
        assert!(!r2.is_afk());
        assert!(r2.has_stash);

        // Run 3: mid-run save at +17s (> 10s) is not trusted as load_anchor -> unsplit active cycle.
        let r3 = &sess.runs[2];
        assert_eq!(r3.total_ms, Some(33_000));
        assert_eq!(r3.load_ms, None);
        assert_eq!(r3.ingame_ms, None);
        assert!(!r3.is_afk());
        assert!(!r3.is_aborted);
        assert!(!r3.has_stash);

        let st = compute_stats(&sess.runs);
        assert_eq!(st.afk_count, 0);
        assert_eq!(st.load_p10_s, Some(6.642));
        assert!((st.med_s.unwrap() - 30.17).abs() < 1e-2);

        let b = time_budget(&sess.runs);
        assert!((b.load_s - 6.642).abs() < 1e-3);
        assert!((b.afk_s - 0.0).abs() < 1e-3);
        assert!((b.total_s - st.wall_s).abs() < 1e-3);
    }

    #[test]
    fn tracks_town_afk_with_and_without_load_anchor() {
        let log = "\
12/12 20:00:00.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/12 20:00:00.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/12 20:00:05.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/12 20:00:05.010  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/path in mode 4
12/12 20:02:30.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/12 20:02:30.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/12 20:05:50.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4
12/12 20:05:50.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        let sess = parse_blz_log_str(log, Some("sork"), 2026).expect("session");
        assert_eq!(sess.runs.len(), 3);

        // Run 2: stashed at +5s, exited at +150s -> clean load (5s), town AFK (145s >= 120s)
        let r2 = &sess.runs[1];
        assert_eq!(r2.load_ms, Some(5_000));
        assert_eq!(r2.ingame_ms, Some(145_000));
        assert!(!r2.is_menu_afk);
        assert!(r2.is_town_afk);
        assert!(r2.is_afk());

        // Run 3: 200s with no load_anchor -> town AFK (>= 120s)
        let r3 = &sess.runs[2];
        assert_eq!(r3.load_ms, None);
        assert_eq!(r3.ingame_ms, None);
        assert_eq!(r3.total_ms, Some(200_000));
        assert!(!r3.is_menu_afk);
        assert!(r3.is_town_afk);
        assert!(r3.is_afk());

        let b = time_budget(&sess.runs);
        assert!((b.load_s - 5.0).abs() < 1e-3);
        assert!((b.ingame_s - 0.0).abs() < 1e-3);
        assert!((b.afk_s - 345.0).abs() < 1e-3);
        assert!((b.total_s - 350.0).abs() < 1e-3);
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
        let sess = parse_blz_log_str(log, Some("sork"), 2026).expect("session");
        assert_eq!(sess.runs.len(), 2);
        assert_eq!(sess.runs[1].load_ms, Some(6_000));
        assert_eq!(sess.runs[1].ingame_ms, Some(17_000));
        assert!(!sess.runs[1].has_stash);
    }

    #[test]
    fn auto_detects_any_character_when_unfiltered() {
        let log = "\
12/8 22:24:12.000  [SaveSystem/4] [<>:0]: Mounting MySorc at c:/path in mode 4
12/8 22:24:12.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
12/8 22:24:18.000  [SaveSystem/4] [<>:0]: Mounting MySorc at c:/path in mode 4
12/8 22:24:30.000  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/path in mode 4
12/8 22:24:35.000  [SaveSystem/4] [<>:0]: Mounting MySorc at c:/path in mode 4
12/8 22:24:35.030  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4
";
        let sess = parse_blz_log_str(log, None, 2026).expect("session");
        assert_eq!(sess.runs.len(), 2);
        assert_eq!(sess.runs[1].total_ms, Some(23_000));
        assert!(sess.runs[1].has_stash);

        // Filtering for a different character excludes MySorc
        assert!(parse_blz_log_str(log, Some("OtherChar"), 2026).is_none());
    }

    #[test]
    fn percentiles_and_duration() {
        let v = vec![10.0, 20.0, 30.0, 40.0, 50.0];
        assert_eq!(percentile(&v, 0.5), 30.0);
        assert_eq!(percentile(&v, 0.25), 20.0);
        assert_eq!(percentile(&v, 0.75), 40.0);
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(46), "46s");
        assert_eq!(format_duration(483), "8m");
        assert_eq!(format_duration(7_226), "2h 00m");
        assert_eq!(format_duration(32_232), "8h 57m");
    }

    #[test]
    fn formats_hud_line_for_empty_first_normal_and_afk_runs() {
        assert_eq!(format_hud_line(&[]), "waiting...");

        let base = NaiveDate::from_ymd_opt(2026, 12, 13)
            .unwrap()
            .and_hms_opt(19, 0, 0)
            .unwrap();
        let r1 = LogRun {
            exit_dt: base,
            total_ms: None,
            load_ms: None,
            ingame_ms: None,
            has_stash: false,
            is_menu_afk: false,
            is_town_afk: false,
            is_aborted: false,
        };
        assert_eq!(format_hud_line(std::slice::from_ref(&r1)), "#1");

        let r2 = LogRun {
            exit_dt: base + Duration::milliseconds(20_000),
            total_ms: Some(20_000),
            load_ms: Some(4_000),
            ingame_ms: Some(16_000),
            has_stash: false,
            is_menu_afk: false,
            is_town_afk: false,
            is_aborted: false,
        };
        let r3 = LogRun {
            exit_dt: base + Duration::milliseconds(44_000),
            total_ms: Some(24_000),
            load_ms: Some(4_000),
            ingame_ms: Some(20_000),
            has_stash: false,
            is_menu_afk: false,
            is_town_afk: false,
            is_aborted: false,
        };
        assert_eq!(
            format_hud_line(&[r1.clone(), r2.clone(), r3]),
            "#3  24.0s (+2.0s)  22.0s 164/h"
        );

        let r_afk = LogRun {
            exit_dt: base + Duration::seconds(200),
            total_ms: Some(180_000),
            load_ms: Some(4_000),
            ingame_ms: Some(176_000),
            has_stash: false,
            is_menu_afk: false,
            is_town_afk: true,
            is_aborted: false,
        };
        assert_eq!(
            format_hud_line(&[r1.clone(), r2.clone(), r_afk]),
            "#3  3m00s afk  20.0s 180/h"
        );

        let r_abort = LogRun {
            exit_dt: base + Duration::milliseconds(28_500),
            total_ms: Some(8_500),
            load_ms: None,
            ingame_ms: None,
            has_stash: false,
            is_menu_afk: false,
            is_town_afk: false,
            is_aborted: true,
        };
        assert_eq!(
            format_hud_line(&[r1, r2, r_abort]),
            "#3  8.5s abort  20.0s 180/h"
        );
    }

    #[test]
    fn hud_probes_unflushed_save_dir_and_rejects_stale_saves() {
        let base = std::env::temp_dir().join(format!("lk_runs_hud_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let save_dir = base.join("saves");
        fs::create_dir_all(&save_dir).unwrap();
        let log_path = base.join("blz-log.txt");

        // Write a fresh Save & Exit pair in save_dir (mtime = now).
        fs::write(save_dir.join("sork.d2s"), b"char").unwrap();
        fs::write(save_dir.join("Settings.json"), b"{}").unwrap();

        let now = Local::now().naive_local();
        let prev = now - Duration::seconds(25);
        let log_with_older_run = format!(
            "{}  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time {}\n\
             {}  [SaveSystem/4] [<>:0]: Mounting sork at c:/path in mode 4\n\
             {}  [SaveSystem/4] [<>:0]: Mounting Settings at c:/path in mode 4\n",
            prev.format("%m/%d %H:%M:%S%.3f"),
            prev.format("%Y-%m-%d %H:%M:%S"),
            prev.format("%m/%d %H:%M:%S%.3f"),
            (prev + Duration::milliseconds(30)).format("%m/%d %H:%M:%S%.3f"),
        );
        fs::write(&log_path, &log_with_older_run).unwrap();

        // With save_dir enabled, detects unflushed run #2 immediately.
        let with_save = build_hud_line(&log_path, Some(&save_dir), Some("sork"), Some(TOWN_AFK_MS));
        assert!(with_save.starts_with("#2  "), "got: {with_save}");

        // With save_dir disabled (--no-save-watch), shows only logged run #1.
        let without_save = build_hud_line(&log_path, None, Some("sork"), Some(TOWN_AFK_MS));
        assert_eq!(without_save, "#1");

        // If blz-log.txt already has a newer header and 0 runs (stale saves), don't emit phantom run.
        let future_hdr = now + Duration::seconds(60);
        let fresh_log_no_runs = format!(
            "{}  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time {}\n",
            future_hdr.format("%m/%d %H:%M:%S%.3f"),
            future_hdr.format("%Y-%m-%d %H:%M:%S"),
        );
        fs::write(&log_path, fresh_log_no_runs).unwrap();
        assert_eq!(
            build_hud_line(&log_path, Some(&save_dir), Some("sork"), Some(TOWN_AFK_MS)),
            "waiting..."
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn parses_config_file_with_quotes_and_tilde_expansion() {
        let raw = r#"
# lk_runs config
char = "sork"
save_dir = "~/SynologyDrive/games/Diablo II Resurrected"
live_log = '/tmp/blz-log.txt'
log_dir = ~/custom/logs
save_watch = false
afk_secs = 600
unknown_key = ignored
"#;
        let home = Path::new("/home/vitali");
        let cfg = parse_config_str(raw, Some(home));
        assert_eq!(cfg.char.as_deref(), Some("sork"));
        assert_eq!(
            cfg.save_dir,
            Some(PathBuf::from("/home/vitali/SynologyDrive/games/Diablo II Resurrected"))
        );
        assert_eq!(cfg.live_log, Some(PathBuf::from("/tmp/blz-log.txt")));
        assert_eq!(cfg.log_dir, Some(PathBuf::from("/home/vitali/custom/logs")));
        assert_eq!(cfg.save_watch, Some(false));
        assert_eq!(cfg.afk_secs, Some(600));
    }

    #[test]
    fn flags_aborted_and_short_runs_and_excludes_them_from_stats() {
        let log = "\
12/17 21:00:00.000  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-17 20:00:00
12/17 21:00:10.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:10.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/17 21:00:14.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:30.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:30.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/17 21:00:38.500  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:38.540  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/17 21:00:42.500  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:46.500  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:00:46.540  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/17 21:03:00.000  [SaveSystem/4] [<>:0]: Mounting sork at c:/x in mode 4
12/17 21:03:00.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
";
        let sess = parse_blz_log_str(log, Some("sork"), 2026).expect("parsed");
        assert_eq!(sess.runs.len(), 5);

        // Run #1: session start (no cycle total, not aborted)
        assert!(!sess.runs[0].is_aborted);
        assert!(!sess.runs[0].is_afk());

        // Run #2: normal 20s run (4s load + 16s ingame)
        assert!(!sess.runs[1].is_aborted);
        assert!(!sess.runs[1].is_afk());

        // Run #3: 8.5s exit with no load_anchor -> aborted (< MIN_RUN_MS)
        assert!(sess.runs[2].is_aborted);
        assert!(!sess.runs[2].is_afk());
        assert_eq!(sess.runs[2].load_ms, None);
        assert_eq!(sess.runs[2].ingame_ms, None);

        // Run #4: 8.0s quick abort WITH load_anchor -> aborted (< MIN_RUN_MS)
        assert!(sess.runs[3].is_aborted);
        assert!(!sess.runs[3].is_afk());

        // Run #5: >2m exit with no load_anchor -> AFK (not double-tagged abort)
        assert!(sess.runs[4].is_town_afk);
        assert!(sess.runs[4].is_afk());
        assert!(!sess.runs[4].is_aborted);

        let st = compute_stats(&sess.runs);
        assert_eq!(st.best_s, Some(20.0));
        assert_eq!(st.med_s, Some(20.0));
        assert_eq!(st.load_med_s, Some(4.0));
        assert_eq!(st.ingame_med_s, Some(16.0));
        assert_eq!(st.afk_count, 1);
    }

    #[test]
    fn parses_non_lk_runs_without_mesh_late_saves_and_custom_afk_cap() {
        let log = "\
12/21 03:12:00.000  [D2Win/2] [D:\\jenkins\\CommonMain.cpp:354]: BUILD: 95041 -- UTC Time 2026-12-21 02:12:00
12/21 03:12:10.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:12:10.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/21 03:12:38.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:12:38.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/21 03:13:18.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:15:46.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:15:46.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/21 03:15:59.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:15:59.005  [SaveSystem/4] [<>:0]: Mounting ModernSharedStashSoftCoreV2 at c:/x in mode 4
12/21 03:19:50.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:19:50.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
12/21 03:19:57.000  [SaveSystem/4] [<>:0]: Mounting smite at c:/x in mode 4
12/21 03:19:57.040  [SaveSystem/4] [<>:0]: Mounting Settings at c:/x in mode 4
";
        // With 10-minute AFK cap (600s), the 3 valid cycles count cleanly and the 7s exit aborts.
        let sess = parse_blz_log_str_with_afk(log, Some("smite"), 2026, resolve_town_afk_ms(Some(600)))
            .expect("parsed");
        assert_eq!(sess.runs.len(), 5);

        // Run #2: 28s with no load_anchor -> valid cycle, NOT aborted
        let r2 = &sess.runs[1];
        assert_eq!(r2.total_ms, Some(28_000));
        assert_eq!(r2.load_ms, None);
        assert_eq!(r2.ingame_ms, None);
        assert!(!r2.is_aborted);
        assert!(!r2.is_afk());

        // Run #3: 3m08s with mid-run autosave at +40s -> NOT menu AFK, NOT town AFK (< 600s)
        let r3 = &sess.runs[2];
        assert_eq!(r3.total_ms, Some(188_000));
        assert_eq!(r3.load_ms, None);
        assert_eq!(r3.ingame_ms, None);
        assert!(!r3.is_menu_afk);
        assert!(!r3.is_town_afk);
        assert!(!r3.is_aborted);

        // Run #4: 4m04s with stash save at +13s -> NOT menu AFK, NOT town AFK (< 600s)
        let r4 = &sess.runs[3];
        assert_eq!(r4.total_ms, Some(244_000));
        assert_eq!(r4.load_ms, None);
        assert_eq!(r4.ingame_ms, None);
        assert!(r4.has_stash);
        assert!(!r4.is_menu_afk);
        assert!(!r4.is_town_afk);
        assert!(!r4.is_aborted);

        // Run #5: 7s -> aborted (< MIN_RUN_MS)
        assert!(sess.runs[4].is_aborted);

        // Downstream stats and budget on unsplit runs
        let st = compute_stats(&sess.runs);
        assert_eq!(st.best_s, Some(28.0));
        assert_eq!(st.med_s, Some(188.0));
        assert_eq!(st.load_med_s, None);
        assert_eq!(st.ingame_med_s, None);
        assert_eq!(st.afk_count, 0);
        assert!((st.active_s - 460.0).abs() < 1e-3);
        let b = time_budget(&sess.runs);
        assert_eq!(b.load_s, 0.0);
        assert!((b.ingame_s - 460.0).abs() < 1e-3);
        assert!(format_hud_line(&sess.runs[..4]).contains("4m04s (+56.0s)"));

        // With afk_secs = 0 (None), town AFK is disabled end-to-end while <10s still aborts.
        let no_afk = parse_blz_log_str_with_afk(log, Some("smite"), 2026, resolve_town_afk_ms(Some(0)))
            .expect("parsed");
        assert!(!no_afk.runs[2].is_afk());
        assert!(!no_afk.runs[3].is_afk());
        assert!(no_afk.runs[4].is_aborted);

        // With default 120s cap, runs #3 and #4 are town AFK, while run #2 (28s) is still valid.
        let default_sess = parse_blz_log_str(log, Some("smite"), 2026).expect("parsed");
        assert!(!default_sess.runs[1].is_excluded());
        assert!(default_sess.runs[2].is_town_afk && !default_sess.runs[2].is_menu_afk);
        assert!(default_sess.runs[3].is_town_afk && !default_sess.runs[3].is_menu_afk);
    }
}
