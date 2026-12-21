# lk_runs

A CLI and live TUI dashboard for analyzing **Diablo II: Resurrected** offline farming run efficiency (built for Lower Kurast runs, works for any repetitive single-player Save & Exit loop) by passively parsing D2R's own `blz-log.txt` — no memory reading, overlays, or game mods required.

![Live TUI dashboard (lk_runs --watch)](docs/watch-dashboard.jpg)

## Features

- **Passive log parsing**: Reads D2R's `blz-log.txt` to detect Save & Exit cycles, split **Load** vs **In-Game** time, flag **shared stash** visits, and separate **menu pauses** (>10s) from clean load times.
- **Session summary & history**: Colored session table with Best, Median, IQR (`p25-p75`), Load (`med(p10)`), In-Game median, Runs/hr, Active %, Drift, Time Budget bar, sparkline trend, and run-time distribution histogram.
- **Live TUI dashboard (`--watch`)**: Real-time [ratatui](https://ratatui.rs/) dashboard watching `blz-log.txt` and D2R's save directory via `notify` for instant Save & Exit updates (reconciling load/in-game split once `blz-log.txt` flushes), with:
  - KPI strip (Runs, Pace, Median + IQR, Best PB, Load `p10/med`, Drift + Active %)
  - Time Budget bar (Load / In-Game / Pause split)
  - Adaptive whole-session BarChart
  - 10-run rolling median Braille trend chart
  - Multi-column Latest Runs table (newest first) with `★PB`, `stash`, and `pause` tags
- **In-game MangoHud overlay (`--hud`)**: Compact single-line plain-text output for MangoHud's `exec=` hook, with instant save-dir probing so runs appear before `blz-log.txt` flushes.
- **Session archiving (`d2r-launch`)**: Lightweight wrapper script that archives `blz-log.txt` before D2R overwrites it on the next launch.

## Installation

Requires Rust (2024 edition).

```bash
cargo install --path .
```

Or with [just](https://github.com/casey/just) (also installs `d2r-launch` to `~/.local/bin/d2r-launch`):

```bash
just install
```

## Usage

### Batch summary

Analyze the live `blz-log.txt` and any archived logs:

```bash
lk_runs
```

![Session summary output (lk_runs)](docs/session-summary.jpg)

Common filters:

```bash
lk_runs --char MySorc            # Filter to a specific character (matches all if omitted)
lk_runs --last 5                 # Show only the last 5 sessions
lk_runs --days 7                 # Sessions from the last 7 days
lk_runs --since 2026-04-01       # Sessions on or after a date
lk_runs --min-runs 10            # Skip short sessions
lk_runs --runs                   # Print every individual run under each session
```

### Live dashboard

```bash
lk_runs --watch
```

Press `q`, `Esc`, or `Ctrl-C` to exit. Pass `--no-save-watch` to rely on `blz-log.txt` only.

### MangoHud in-game overlay (`--hud`)

Print compact live stats directly inside MangoHud using `exec=` (requires `legacy_layout=false`). Add to `~/.config/MangoHud/wine-D2R.conf`:

```ini
legacy_layout=false
custom_text=LK
exec=:
exec=/home/<user>/.cargo/bin/lk_runs --hud
```

`exec=:` is a shell no-op that skips column 2 so the single `lk_runs --hud` call right-aligns in column 3 (`LK        #23  23.4s (+4.2s)  19.1s 180/h`).

### Archiving logs across sessions (`d2r-launch`)

D2R overwrites `blz-log.txt` each time the game starts. To keep session history, wrap your game launch with `d2r-launch`.

On Steam (Linux), set your D2R **Launch Options** to:

```text
~/.local/bin/d2r-launch %command%
```

Before launching D2R, `d2r-launch` copies any existing `blz-log.txt` into `$D2R_LOG_ARCHIVE_DIR` (default: `${XDG_DATA_HOME:-$HOME/.local/share}/lk_runs/logs`) as `blz-log-YYYY-MM-DD_HHMMSS.txt`.

## Configuration

Settings can be configured via CLI flags, environment variables, or `${XDG_CONFIG_HOME:-~/.config}/lk_runs/config.toml` (CLI flags and env vars take precedence over the config file):

```toml
# ~/.config/lk_runs/config.toml
char = "sork"
save_dir = "~/Saved Games/Diablo II Resurrected"
live_log = "~/.local/share/Steam/steamapps/common/Diablo II Resurrected/blz-log.txt"
log_dir = "~/.local/share/lk_runs/logs"
save_watch = true
```

| Flag | Environment Variable | Config Key | Default |
| --- | --- | --- | --- |
| `--char <NAME>` | `D2R_CHAR` | `char` | All characters (auto-detected) |
| `--live-log <PATH>` | `D2R_LOG` | `live_log` | `~/.local/share/Steam/steamapps/common/Diablo II Resurrected/blz-log.txt` |
| `--log-dir <DIR>` | `D2R_LOG_ARCHIVE_DIR` | `log_dir` | `${XDG_DATA_HOME:-$HOME/.local/share}/lk_runs/logs` |
| `--save-dir <DIR>` | `D2R_SAVE_DIR` | `save_dir` | `~/.local/share/Steam/steamapps/compatdata/2536520/pfx/drive_c/users/steamuser/Saved Games/Diablo II Resurrected` |
| `--no-save-watch` | — | `save_watch = false` | Enabled (`true`) |
| `--afk-secs <SECS>` | `D2R_AFK_SECS` | `afk_secs` | `120` (`0` disables town AFK cap) |

On Windows or Battle.net installs, point `--live-log` / `D2R_LOG` to your D2R installation's `blz-log.txt`.

## How metrics work

- **Cycle boundary**: A run ends on a Save & Exit cluster (character save + `Settings` save within 250ms). Cycles at or above `--afk-secs` (default `120s`, `0` to disable) are excluded as AFK, and cycles under `10s` are flagged as aborted.
- **Load vs In-Game**: When a prompt initial character/stash save occurs within 10s of the previous Save & Exit, load time is measured to that save; otherwise the run is tracked by its full Save & Exit cycle time without fabricating a load/in-game split.
- **Load `p10`**: 10th-percentile clean load time — approximates your hardware's true load floor.
- **Stash**: Runs where a shared stash save (`*SharedStash*`) occurs mid-run are tagged `[stash]` so you can compare clean vs stash-trip medians.
- **Drift**: Difference between the second-half median and first-half median of a session (negative = getting faster, positive = fatigue/slowdown).

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
