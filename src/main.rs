use std::collections::HashMap;
use std::env;
use std::path::PathBuf;

use anyhow::{Context, Result};
use chrono::{DateTime, Duration, Local, NaiveDate, TimeZone};
use clap::Parser;
use rusqlite::{params, Connection, OpenFlags};

#[derive(Parser, Debug)]
#[command(
    name = "lk_runs",
    about = "Analyze D2R Lower Kurast run efficiency from Synology Drive history.sqlite"
)]
struct Args {
    /// Path to Synology Drive history.sqlite
    #[arg(long)]
    db: Option<PathBuf>,

    /// Character name prefix (e.g. sork)
    #[arg(long, default_value = "sork")]
    char: String,

    /// Session split gap in seconds
    #[arg(long, default_value_t = 300)]
    gap: i64,

    /// Minimum Save & Exit events per session
    #[arg(long, default_value_t = 10)]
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
}

#[derive(Clone, Debug)]
struct Cluster {
    start: i64,
    end: i64,
    has_d2s: bool,
    has_ctl: bool,
    maps: u8, // bit 0..3 -> ma0..ma3
}

fn default_db_path() -> PathBuf {
    let home = env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    home.join(".SynologyDrive/data/db/history.sqlite")
}

fn load_events(db_path: &PathBuf, character: &str) -> Result<Vec<(i64, String)>> {
    let uri = format!("file:{}?mode=ro", db_path.display());
    let conn = Connection::open_with_flags(
        &uri,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("failed to open {}", db_path.display()))?;

    let mut stmt = conn.prepare(
        "SELECT update_time, name FROM history_table
         WHERE action = 24 AND name IN (?1, ?2, ?3, ?4, ?5, ?6)
         ORDER BY update_time ASC",
    )?;

    let rows = stmt.query_map(
        params![
            format!("{character}.d2s"),
            format!("{character}.ctl"),
            format!("{character}.ma0"),
            format!("{character}.ma1"),
            format!("{character}.ma2"),
            format!("{character}.ma3"),
        ],
        |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
    )?;

    rows.collect::<rusqlite::Result<Vec<_>>>()
        .context("failed reading history_table rows")
}

fn cluster_events(events: &[(i64, String)], character: &str) -> Vec<Cluster> {
    let d2s = format!("{character}.d2s").to_ascii_lowercase();
    let ctl = format!("{character}.ctl").to_ascii_lowercase();
    let ma: Vec<String> = (0..4)
        .map(|i| format!("{character}.ma{i}").to_ascii_lowercase())
        .collect();

    let mut clusters: Vec<Cluster> = Vec::new();
    for (ts, name) in events {
        let lower = name.to_ascii_lowercase();
        let entry = match clusters.last_mut() {
            Some(c) if *ts - c.end <= 2 => {
                c.end = *ts;
                c
            }
            _ => {
                clusters.push(Cluster {
                    start: *ts,
                    end: *ts,
                    has_d2s: false,
                    has_ctl: false,
                    maps: 0,
                });
                clusters.last_mut().unwrap()
            }
        };

        if lower == d2s {
            entry.has_d2s = true;
        } else if lower == ctl {
            entry.has_ctl = true;
        } else if let Some(bit) = ma.iter().position(|m| m == &lower) {
            entry.maps |= 1 << bit;
        }
    }
    clusters
}

fn local_dt(ts: i64) -> DateTime<Local> {
    Local
        .timestamp_opt(ts, 0)
        .single()
        .unwrap_or_else(Local::now)
}

fn percentile(sorted: &[i64], p: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0] as f64;
    }
    let idx = p * (sorted.len() - 1) as f64;
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - lo as f64;
    sorted[lo] as f64 * (1.0 - frac) + sorted[hi] as f64 * frac
}

fn mean(vals: &[i64]) -> f64 {
    if vals.is_empty() {
        return 0.0;
    }
    vals.iter().sum::<i64>() as f64 / vals.len() as f64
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

fn format_maps(session: &[Cluster]) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    let labels = ["ma0", "ma1", "ma2", "ma3"];
    for c in session {
        if c.maps == 0 {
            *counts.entry("none").or_default() += 1;
        } else {
            for (bit, label) in labels.iter().enumerate() {
                if (c.maps & (1 << bit)) != 0 {
                    *counts.entry(label).or_default() += 1;
                }
            }
        }
    }
    let mut pairs: Vec<(&str, usize)> = counts.into_iter().collect();
    pairs.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    pairs
        .into_iter()
        .take(3)
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join(" ")
}

const MAX_RUN_SECS: i64 = 120;

fn main() -> Result<()> {
    let args = Args::parse();
    let db_path = args.db.unwrap_or_else(default_db_path);
    let events = load_events(&db_path, &args.char)?;
    let clusters = cluster_events(&events, &args.char);

    let exits: Vec<Cluster> = clusters
        .iter()
        .filter(|c| c.has_d2s && c.has_ctl)
        .cloned()
        .collect();
    let mid_ts: Vec<i64> = clusters
        .iter()
        .filter(|c| c.has_d2s && !c.has_ctl)
        .map(|c| c.start)
        .collect();

    if exits.is_empty() {
        println!("No Save & Exit events found for '{}'.", args.char);
        return Ok(());
    }

    let mut sessions: Vec<Vec<Cluster>> = Vec::new();
    for e in exits {
        match sessions.last_mut() {
            Some(s) if e.start - s.last().unwrap().start <= args.gap => s.push(e),
            _ => sessions.push(vec![e]),
        }
    }

    let cutoff_ts = args.days.map(|d| (Local::now() - Duration::days(d)).timestamp());

    let mut filtered: Vec<Vec<Cluster>> = sessions
        .into_iter()
        .filter(|s| s.len() >= args.min_runs)
        .filter(|s| {
            let t0 = s[0].start;
            if let Some(cut) = cutoff_ts {
                if t0 < cut {
                    return false;
                }
            }
            let date = local_dt(t0).date_naive();
            if let Some(since) = args.since {
                if date < since {
                    return false;
                }
            }
            if let Some(until) = args.until {
                if date > until {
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
        println!("No sessions matched the given filters.");
        return Ok(());
    }

    println!(
        "{:<10} {:<11} {:>4} {:>6} {:>5} {:>5} {:>4} {:>4} {:>6} {:>6}  Maps",
        "Date", "Start-End", "Runs", "Dur(m)", "Med", "Mean", "p25", "p75", "Run/h", "Stash%"
    );

    let mut all_deltas: Vec<i64> = Vec::new();
    let mut clean_deltas: Vec<i64> = Vec::new();
    let mut stash_deltas: Vec<i64> = Vec::new();

    for s in &filtered {
        let t0 = s[0].start;
        let t1 = s.last().unwrap().start;
        let mut deltas = Vec::with_capacity(s.len().saturating_sub(1));
        let mut stash_runs = 0usize;

        let mut dropped = 0usize;
        for w in s.windows(2) {
            let (a, b) = (w[0].start, w[1].start);
            let dt = b - a;
            if dt >= MAX_RUN_SECS {
                dropped += 1;
                continue;
            }
            deltas.push(dt);
            all_deltas.push(dt);

            let i0 = mid_ts.partition_point(|&t| t <= a + 2);
            let i1 = mid_ts.partition_point(|&t| t < b - 2);
            if i1 > i0 {
                stash_runs += 1;
                stash_deltas.push(dt);
            } else {
                clean_deltas.push(dt);
            }
        }

        let mut sorted = deltas.clone();
        sorted.sort_unstable();
        let dur_s = deltas.iter().sum::<i64>() as f64;
        let rph = if dur_s > 0.0 {
            deltas.len() as f64 / (dur_s / 3600.0)
        } else {
            0.0
        };
        let stash_pct = if !deltas.is_empty() {
            100.0 * stash_runs as f64 / deltas.len() as f64
        } else {
            0.0
        };

        let dt0 = local_dt(t0);
        let dt1 = local_dt(t1);
        println!(
            "{} {}-{} {:>4} {:>6.1} {:>5.1} {:>5.1} {:>4.0} {:>4.0} {:>6.1} {:>5.0}%  {}",
            dt0.format("%Y-%m-%d"),
            dt0.format("%H:%M"),
            dt1.format("%H:%M"),
            s.len() - dropped,
            dur_s / 60.0,
            percentile(&sorted, 0.50),
            mean(&deltas),
            percentile(&sorted, 0.25),
            percentile(&sorted, 0.75),
            rph,
            stash_pct,
            format_maps(s)
        );
    }

    let total_s: i64 = all_deltas.iter().sum();
    if total_s > 0 {
        all_deltas.sort_unstable();
        clean_deltas.sort_unstable();
        stash_deltas.sort_unstable();

        println!();
        println!(
            "=== Summary: {} completed runs across {} sessions ({:.1} min, {}) ===",
            all_deltas.len(),
            filtered.len(),
            total_s as f64 / 60.0,
            format_duration(total_s)
        );
        println!(
            "  Overall:  median={:.1}s  mean={:.1}s  pace={:.1} runs/hr",
            percentile(&all_deltas, 0.50),
            mean(&all_deltas),
            all_deltas.len() as f64 / (total_s as f64 / 3600.0)
        );
        if !clean_deltas.is_empty() {
            println!(
                "  No-stash: {:>4} ({:4.1}%)  median={:.1}s  mean={:.1}s  p10={:.0}s  p90={:.0}s",
                clean_deltas.len(),
                100.0 * clean_deltas.len() as f64 / all_deltas.len() as f64,
                percentile(&clean_deltas, 0.50),
                mean(&clean_deltas),
                percentile(&clean_deltas, 0.10),
                percentile(&clean_deltas, 0.90)
            );
        }
        if !stash_deltas.is_empty() {
            println!(
                "  W/ stash: {:>4} ({:4.1}%)  median={:.1}s  mean={:.1}s",
                stash_deltas.len(),
                100.0 * stash_deltas.len() as f64 / all_deltas.len() as f64,
                percentile(&stash_deltas, 0.50),
                mean(&stash_deltas)
            );
        }

        let buckets: &[(i64, i64, &str, &[(i64, i64, &str)])] = &[
            (0, 25, "  0- 25s", &[]),
            (
                25,
                35,
                " 25- 35s",
                &[
                    (25, 28, "25-28s"),
                    (28, 30, "28-30s"),
                    (30, 32, "30-32s"),
                    (32, 35, "32-35s"),
                ],
            ),
            (35, 45, " 35- 45s", &[]),
            (45, 60, " 45- 60s", &[]),
            (60, MAX_RUN_SECS, " 60-120s", &[]),
        ];
        println!("  Distribution:");
        let print_bucket = |indent: &str, lo: i64, hi: i64, label: &str| {
            let (cnt, sum) = all_deltas
                .iter()
                .filter(|&&d| d >= lo && d < hi)
                .fold((0usize, 0i64), |(c, s), &d| (c + 1, s + d));
            println!(
                "{indent}{label}: {:>4} runs ({:4.1}% of runs, {:4.1}% of time)",
                cnt,
                100.0 * cnt as f64 / all_deltas.len() as f64,
                100.0 * sum as f64 / total_s as f64
            );
        };
        for &(lo, hi, label, sub) in buckets {
            print_bucket("    ", lo, hi, label);
            for &(slo, shi, slabel) in sub {
                print_bucket("        ", slo, shi, slabel);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clusters_save_and_exit_vs_midgame() {
        let events = vec![
            (100, "sork.d2s".into()),
            (100, "sork.ctl".into()),
            (101, "sork.ma2".into()),
            (112, "sork.d2s".into()),
            (145, "sork.d2s".into()),
            (145, "sork.ctl".into()),
        ];
        let c = cluster_events(&events, "sork");
        assert_eq!(c.len(), 3);
        assert!(c[0].has_d2s && c[0].has_ctl && c[0].maps == (1 << 2));
        assert!(c[1].has_d2s && !c[1].has_ctl && c[1].maps == 0);
        assert!(c[2].has_d2s && c[2].has_ctl);
    }

    #[test]
    fn percentiles_basic() {
        let v = vec![10, 20, 30, 40, 50];
        assert_eq!(percentile(&v, 0.5), 30.0);
        assert_eq!(percentile(&v, 0.25), 20.0);
        assert_eq!(percentile(&v, 0.75), 40.0);
    }

    #[test]
    fn format_duration_units() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(45), "45s");
        assert_eq!(format_duration(32_232), "8h57m12s");
        assert_eq!(format_duration(86_400 + 5 * 3_600 + 22 * 60 + 30), "1d5h22m30s");
    }
}
