mod background;
mod browser;
mod config;
mod filter;
mod state;
mod window_monitor;

use chrono::{DateTime, Local, Utc};
use clap::Parser;
use log::{debug, error, info, warn};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write as _;
use std::path::Path;
use std::time::Instant;
use tokio::signal::unix::{SignalKind, signal};
use tokio::time::{Duration, sleep};

use background::BackgroundManager;
use browser::BrowserManager;
use config::Config;
use filter::Filter;
use state::{AppPhase, AppState};
use window_monitor::WindowMonitor;

fn init_logging(log_level: &str, log_file: &str) -> anyhow::Result<()> {
    let level_filter = log_level.parse().unwrap_or(log::LevelFilter::Warn);

    if let Some(parent) = Path::new(log_file).parent() {
        fs::create_dir_all(parent)?;
    }

    let file = fern::log_file(log_file)?;

    fern::Dispatch::new()
        .format(|out, message, record| {
            out.finish(format_args!(
                "[{}] [{}] {}",
                chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                record.level(),
                message
            ))
        })
        .level(level_filter)
        .chain(std::io::stderr())
        .chain(file)
        .apply()?;

    Ok(())
}

/// Background wallpaper state used to avoid redundant feh calls.
#[derive(PartialEq)]
enum BgMode {
    Normal,
    Blocked,
    Break,
}

#[derive(Parser)]
#[command(
    name = "Inappropriate Video Handler",
    version,
    about = "Monitors window titles and manages browser access"
)]
struct Cli {
    /// Sets the config file to use
    #[arg(short, long, value_name = "FILE", default_value = "config.yaml")]
    config: String,

    /// Start browser with configured URL
    #[arg(long)]
    start_browser: bool,

    /// Log verbosity level
    #[arg(
        long,
        value_name = "LEVEL",
        value_parser = ["error", "warn", "info", "debug", "trace"],
        default_value = "info"
    )]
    log_level: String,
}

fn record_titles(titles_file: &str, titles: &[String]) -> anyhow::Result<()> {
    let mut existing: BTreeSet<String> = BTreeSet::new();

    if let Ok(content) = fs::read_to_string(titles_file) {
        for line in content.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                existing.insert(trimmed.to_string());
            }
        }
    }

    let before = existing.len();
    existing.extend(titles.iter().cloned());

    if existing.len() != before {
        if let Some(parent) = Path::new(titles_file).parent() {
            fs::create_dir_all(parent)?;
        }
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(titles_file)?;
        for title in &existing {
            writeln!(file, "{}", title)?;
        }
    }

    Ok(())
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    let config = match Config::load(&cli.config) {
        Ok(config) => config,
        Err(e) => {
            eprintln!("Failed to load config ({}), using defaults", e);
            Config::default()
        }
    };

    if let Err(e) = init_logging(&cli.log_level, &config.files.log_file) {
        eprintln!("Failed to initialise logger: {}", e);
    }

    info!("Config loaded from '{}'", cli.config);
    debug!("  browser.executable = '{}'", config.browser.executable);
    debug!("  browser.args = {:?}", config.browser.args);
    debug!("  browser.process_name = '{}'", config.browser.process_name);
    debug!("  browser.url = '{}'", config.browser.url);
    debug!(
        "  monitoring.check_frequency_seconds = {}",
        config.monitoring.check_frequency_seconds
    );
    debug!(
        "  timeouts.blacklist_timeout_minutes = {}",
        config.timeouts.blacklist_timeout_minutes
    );
    debug!(
        "  timeouts.grace_retries = {}",
        config.timeouts.grace_retries
    );
    debug!(
        "  timeouts.hard_lock_minutes = {}",
        config.timeouts.hard_lock_minutes
    );
    debug!(
        "  timeouts.retry_reset_minutes = {}",
        config.timeouts.retry_reset_minutes
    );
    debug!(
        "  timeouts.bathroom_break_reset_minutes = {}",
        config.timeouts.bathroom_break_reset_minutes
    );
    debug!(
        "  timeouts.bathroom_break_minutes = {}",
        config.timeouts.bathroom_break_minutes
    );
    debug!(
        "  timeouts.bathroom_break_interval_hours = {}",
        config.timeouts.bathroom_break_interval_hours
    );
    debug!("  files.blacklist = '{}'", config.files.blacklist);
    debug!("  files.whitelist = '{}'", config.files.whitelist);
    debug!("  files.state_file = '{}'", config.files.state_file);
    debug!("  files.log_file = '{}'", config.files.log_file);
    debug!("  files.titles_file = '{}'", config.files.titles_file);

    info!("Mode: start_browser={}", cli.start_browser);

    if cli.start_browser {
        if let Err(e) = handle_start_browser(&config).await {
            error!("Error starting browser: {}", e);
        }
    } else if let Err(e) = run_daemon(&config).await {
        error!("Error running daemon: {}", e);
    }
}

async fn handle_start_browser(config: &Config) -> anyhow::Result<()> {
    info!("Loading state from '{}'", config.files.state_file);
    let mut state = AppState::load(&config.files.state_file)?;

    info!(
        "State loaded: blocked={} in_bathroom_break={} violation_count={}",
        state.is_blocked(),
        state.is_in_bathroom_break(),
        state.violation_count
    );
    debug!(
        "  browser_seconds_since_break = {}",
        state.browser_seconds_since_break
    );
    if let Some(until) = state.blocked_until() {
        debug!("  blocked_until = {}", local_time(until));
    }
    if let Some(until) = state.bathroom_break_until() {
        debug!("  bathroom_break_until = {}", local_time(until));
    }

    let bg = BackgroundManager::new();
    let browser_manager = BrowserManager::new(
        config.browser.executable.clone(),
        config.browser.process_name.clone(),
    )
    .with_args(config.browser.args.clone());

    if state.is_blocked() {
        println!("Browser is currently blocked");
        if let Some(until) = state.blocked_until() {
            info!("Browser blocked until {}", local_time(until));
        }
        browser_manager.kill_browser_processes().await?;
        bg.set_blocked_background(&config.backgrounds.blocked)?;
        return Ok(());
    }

    // Only browser-running time (counted by the daemon) moves this toward a
    // break, so a fresh login after the machine was off doesn't start with one.
    if state.reset_break_count_if_away(Utc::now(), config.timeouts.bathroom_break_reset_minutes) {
        info!(
            "Away from the browser for {}+ minutes; bathroom break count reset",
            config.timeouts.bathroom_break_reset_minutes
        );
        state.save(&config.files.state_file)?;
    }
    if state.is_bathroom_break_time(config.timeouts.bathroom_break_interval_hours) {
        if !matches!(state.phase, AppPhase::BathroomBreak { .. }) {
            info!(
                "Starting bathroom break: duration={}m interval={}h",
                config.timeouts.bathroom_break_minutes,
                config.timeouts.bathroom_break_interval_hours
            );
            browser_manager.kill_browser_processes().await?;
            state.start_bathroom_break(config.timeouts.bathroom_break_minutes);
            state.save(&config.files.state_file)?;
        }

        if let AppPhase::BathroomBreak { until } = state.phase {
            if Utc::now() < until {
                println!("It's bathroom break time");
                info!("Bathroom break active until {}", local_time(until));
                browser_manager.kill_browser_processes().await?;
                bg.set_bathroom_break_background(&config.backgrounds.bathroom_break)?;
                return Ok(());
            } else {
                info!("Bathroom break expired, ending break");
                state.end_bathroom_break();
                state.save(&config.files.state_file)?;
            }
        }
    }

    bg.set_normal_background(&config.backgrounds.normal)?;

    // Reset the violation counter only if the configured quiet window has elapsed
    // since the last violation — not unconditionally on every browser start.
    if state.violation_count > 0 {
        let quiet_elapsed = state.violation_window_start.is_none_or(|last| {
            (Utc::now() - last).num_minutes() >= config.timeouts.retry_reset_minutes as i64
        });
        if quiet_elapsed {
            info!(
                "Resetting violation count ({} -> 0) after {} minutes quiet",
                state.violation_count, config.timeouts.retry_reset_minutes
            );
            state.violation_count = 0;
            state.violation_window_start = None;
            state.save(&config.files.state_file)?;
        }
    }

    info!(
        "Starting browser: executable='{}' args={:?} url='{}'",
        config.browser.executable, config.browser.args, config.browser.url
    );

    match browser_manager.start_browser(&config.browser.url) {
        Ok(_) => {
            println!("Browser started successfully");
            info!("Browser started successfully");
        }
        Err(e) => error!("Failed to start browser: {}", e),
    }

    Ok(())
}

/// Format a timestamp in local time, the same way as the log line prefix,
/// so times inside messages line up with when they were logged.
fn local_time(t: DateTime<Utc>) -> String {
    t.with_timezone(&Local)
        .format("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// Start the browser again once a bathroom break is over, using the configured
/// executable, args and URL (the same launch `--start-browser` does).
///
/// Nothing is started if the browser is blocked, if another break has already
/// begun, or if a browser is already running (for example one started by hand
/// or at login), so a second window is never opened. Returns whether a browser
/// was started.
fn relaunch_browser_after_break(
    state: &AppState,
    browser_manager: &BrowserManager,
    url: &str,
) -> bool {
    if state.is_blocked() || state.is_in_bathroom_break() {
        info!("Break over but browser is blocked or a new break began; not relaunching");
        return false;
    }
    if browser_manager.has_running_processes() {
        info!("Break over and browser already running; not relaunching");
        return false;
    }

    info!("Bathroom break over, relaunching browser at '{}'", url);
    match browser_manager.start_browser(url) {
        Ok(mut child) => {
            println!("Browser restarted after bathroom break");
            // Reap the launcher when it exits so it doesn't linger as a zombie.
            std::thread::spawn(move || {
                let _ = child.wait();
            });
            true
        }
        Err(e) => {
            error!("Failed to relaunch browser after bathroom break: {}", e);
            false
        }
    }
}

async fn run_daemon(config: &Config) -> anyhow::Result<()> {
    info!("Initialising window monitor");
    let window_monitor = WindowMonitor::new()?;

    info!(
        "Loading filter patterns from '{}' (blacklist) and '{}' (whitelist)",
        config.files.blacklist, config.files.whitelist
    );
    let filter = Filter::new(&config.files.blacklist, &config.files.whitelist)?;

    info!(
        "Filter loaded: {} blacklist pattern(s), {} whitelist pattern(s)",
        filter.blacklist_len(),
        filter.whitelist_len()
    );

    let browser_manager = BrowserManager::new(
        config.browser.executable.clone(),
        config.browser.process_name.clone(),
    )
    .with_args(config.browser.args.clone());

    let mut sigterm = signal(SignalKind::terminate())?;
    let bg = BackgroundManager::new();

    println!("Starting daemon mode...");
    info!("Daemon started");

    let mut current_bg: Option<BgMode> = None;
    // Cache of the last state we read, keyed by the state file's mtime, so an
    // unchanged file doesn't get re-read and re-parsed on every tick. Anything
    // external (e.g. a `--start-browser` invocation) that writes the file
    // changes its mtime and is picked up on the next tick regardless.
    let mut cached: Option<(AppState, std::time::SystemTime)> = None;
    let mut last_tick: Option<Instant> = None;
    // A tick never counts for more than two check periods of browser time.
    let max_tick_secs = config.monitoring.check_frequency_seconds.max(1) * 2;

    loop {
        debug!("--- daemon tick ---");
        let mut state =
            match AppState::load_if_changed(&config.files.state_file, cached.map(|(_, m)| m))? {
                Some((state, _)) => state,
                None => {
                    cached
                        .expect("cache is populated whenever load_if_changed can return None")
                        .0
                }
            };
        let mut state_dirty = false;

        debug!(
            "State: blocked={} in_bathroom_break={} violation_count={} browser_secs_since_break={}",
            state.is_blocked(),
            state.is_in_bathroom_break(),
            state.violation_count,
            state.browser_seconds_since_break
        );

        // Count browser-running time toward the next break. Time is measured
        // with a monotonic clock between ticks (which doesn't advance during
        // suspend) and capped, so a sleep/resume or a stalled tick can't add a
        // big jump. The first tick after start adds nothing.
        let tick_now = Instant::now();
        let tick_secs = last_tick
            .map(|t| tick_now.duration_since(t).as_secs())
            .unwrap_or(0)
            .min(max_tick_secs);
        last_tick = Some(tick_now);
        let browser_pids = browser_manager.get_pids();
        let browser_running = !browser_pids.is_empty();

        // End any expired bathroom break first so the rest of the loop sees clean state,
        // then bring the browser back the same way `--start-browser` would.
        let mut break_just_ended = false;
        if let AppPhase::BathroomBreak { until } = state.phase
            && Utc::now() >= until
        {
            info!("Bathroom break expired at {}", local_time(until));
            println!("Bathroom break ended");
            state.end_bathroom_break();
            state_dirty = true;
            break_just_ended = true;
        }

        // Check window titles for violations — skipped during a bathroom break since
        // the browser should not be running and the user should be away from the screen.
        if !state.is_in_bathroom_break() {
            if let Ok(titles) = window_monitor.get_browser_window_titles(&browser_pids) {
                if !titles.is_empty() {
                    info!(
                        "Checking {} browser window title(s) against filter",
                        titles.len()
                    );
                    if let Err(e) = record_titles(&config.files.titles_file, &titles) {
                        warn!("Failed to record window titles: {}", e);
                    }
                }

                if let Some((matched_title, matched_pattern)) =
                    filter.find_blacklisted_title(&titles)
                {
                    warn!(
                        "Blacklist hit: title='{}' matched pattern='{}'",
                        matched_title, matched_pattern
                    );
                    browser_manager.kill_browser_processes().await?;

                    let hard_locked = state.record_violation(
                        config.timeouts.grace_retries,
                        config.timeouts.retry_reset_minutes,
                        config.timeouts.blacklist_timeout_minutes,
                        config.timeouts.hard_lock_minutes,
                    );

                    if hard_locked {
                        warn!(
                            "Grace retries exhausted ({} violations) — hard locking for {} minutes",
                            state.violation_count, config.timeouts.hard_lock_minutes
                        );
                        println!(
                            "Blacklisted content detected — grace retries exhausted, hard locking for {} minutes",
                            config.timeouts.hard_lock_minutes
                        );
                    } else {
                        warn!(
                            "Grace retry {}/{} — browser killed, blocking for {} minute(s)",
                            state.violation_count,
                            config.timeouts.grace_retries,
                            config.timeouts.blacklist_timeout_minutes
                        );
                        println!(
                            "Blacklisted content detected — grace retry {}/{}, browser killed",
                            state.violation_count, config.timeouts.grace_retries
                        );
                    }
                    state_dirty = true;
                }
            }

            // Proactively reset the violation counter once enough quiet time has passed.
            // This handles the case where no further violations occur after the reset window.
            if !state.is_blocked()
                && let Some(last) = state.violation_window_start
                && (Utc::now() - last).num_minutes() >= config.timeouts.retry_reset_minutes as i64
                && state.violation_count > 0
            {
                info!(
                    "Resetting violation count ({} -> 0) after {} minutes quiet",
                    state.violation_count, config.timeouts.retry_reset_minutes
                );
                state.violation_count = 0;
                state.violation_window_start = None;
                state_dirty = true;
            }
        }

        if browser_running
            && state
                .reset_break_count_if_away(Utc::now(), config.timeouts.bathroom_break_reset_minutes)
        {
            info!(
                "Browser back after {}+ minutes away; bathroom break count reset",
                config.timeouts.bathroom_break_reset_minutes
            );
            state_dirty = true;
        }
        if state.record_browser_tick(browser_running, tick_secs, Utc::now()) {
            state_dirty = true;
            debug!(
                "Browser in use: {}s until next bathroom break",
                state.browser_seconds_until_break(config.timeouts.bathroom_break_interval_hours)
            );
        }

        // Initiate a scheduled bathroom break once the browser has been in use for
        // the whole interval — never while no browser is open, and not during a
        // cooldown block, to keep the two states distinct.
        if browser_running
            && !state.is_blocked()
            && !state.is_in_bathroom_break()
            && state.is_bathroom_break_time(config.timeouts.bathroom_break_interval_hours)
        {
            info!(
                "Bathroom break: duration={}m next_interval={}h",
                config.timeouts.bathroom_break_minutes,
                config.timeouts.bathroom_break_interval_hours
            );
            println!("Initiating bathroom break");
            browser_manager.kill_browser_processes().await?;
            state.start_bathroom_break(config.timeouts.bathroom_break_minutes);
            state_dirty = true;
        }

        if state_dirty {
            state.save(&config.files.state_file)?;
        }

        if break_just_ended {
            // Sync the wallpaper before the browser appears so the break image
            // isn't left showing behind it.
            if current_bg.as_ref() != Some(&BgMode::Normal) && !state.is_blocked() {
                bg.set_normal_background(&config.backgrounds.normal)?;
                current_bg = Some(BgMode::Normal);
            }
            relaunch_browser_after_break(&state, &browser_manager, &config.browser.url);
        }

        // Remember what's now on disk (whichever tick wrote it) so an unchanged
        // file can be skipped on the next iteration instead of re-read.
        cached = fs::metadata(&config.files.state_file)
            .and_then(|m| m.modified())
            .ok()
            .map(|mtime| (state, mtime));

        // Sync background to current state; only call feh when the mode actually changes.
        let new_bg = if state.is_in_bathroom_break() {
            BgMode::Break
        } else if state.is_blocked() {
            BgMode::Blocked
        } else {
            BgMode::Normal
        };
        if current_bg.as_ref() != Some(&new_bg) {
            match new_bg {
                BgMode::Normal => bg.set_normal_background(&config.backgrounds.normal)?,
                BgMode::Blocked => bg.set_blocked_background(&config.backgrounds.blocked)?,
                BgMode::Break => {
                    bg.set_bathroom_break_background(&config.backgrounds.bathroom_break)?
                }
            }
            current_bg = Some(new_bg);
        }

        debug!(
            "Sleeping {} second(s) until next check",
            config.monitoring.check_frequency_seconds
        );
        tokio::select! {
            _ = sleep(Duration::from_secs(config.monitoring.check_frequency_seconds)) => {}
            _ = sigterm.recv() => {
                println!("Received SIGTERM, shutting down");
                info!("Daemon stopped via SIGTERM");
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use state::AppPhase;

    /// A manager whose "browser" is `sh` writing its argv to `out`, and whose
    /// process name matches nothing, so it never looks already running.
    fn recording_manager(out: &Path) -> BrowserManager {
        BrowserManager::new(
            "sh".to_string(),
            "nonexistent-browser-process-12345".to_string(),
        )
        .with_args(vec![
            "-c".to_string(),
            format!("printf '%s\\n' \"$@\" > '{}'", out.display()),
            "fake-browser".to_string(),
            "--profile-directory=Default".to_string(),
            "--disable-session-crashed-bubble".to_string(),
        ])
    }

    fn wait_for_file(path: &Path) -> String {
        for _ in 0..100 {
            if let Ok(s) = fs::read_to_string(path)
                && !s.is_empty()
            {
                return s;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        panic!("browser was not launched");
    }

    #[test]
    fn test_local_time_matches_log_prefix_format() {
        let t = Utc::now();
        let expected = t
            .with_timezone(&Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string();
        assert_eq!(local_time(t), expected);
        assert!(!local_time(t).contains("UTC"));
    }

    #[test]
    fn test_relaunch_after_break_starts_browser_with_configured_args() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv.txt");
        let mut state = AppState {
            phase: AppPhase::BathroomBreak {
                until: Utc::now() - chrono::Duration::seconds(1),
            },
            ..Default::default()
        };
        state.end_bathroom_break();

        assert!(relaunch_browser_after_break(
            &state,
            &recording_manager(&out),
            "https://www.youtube.com"
        ));
        assert_eq!(
            wait_for_file(&out),
            "--profile-directory=Default\n--disable-session-crashed-bubble\nhttps://www.youtube.com\n"
        );
    }

    #[test]
    fn test_relaunch_after_break_skipped_when_blocked() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv.txt");
        let mut state = AppState::default();
        state.block_browser(10);

        assert!(!relaunch_browser_after_break(
            &state,
            &recording_manager(&out),
            "https://www.youtube.com"
        ));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert!(!out.exists());
    }

    #[test]
    fn test_relaunch_after_break_skipped_when_new_break_started() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv.txt");
        let mut state = AppState::default();
        state.start_bathroom_break(5);

        assert!(!relaunch_browser_after_break(
            &state,
            &recording_manager(&out),
            "https://www.youtube.com"
        ));
        assert!(!out.exists());
    }

    #[test]
    fn test_relaunch_after_break_skipped_when_browser_already_running() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("argv.txt");
        // Match this very test binary with pgrep so the
        // "browser" looks like it is already running.
        let me = std::env::current_exe().unwrap();
        let name = me.file_name().unwrap().to_string_lossy().to_string();
        let manager = BrowserManager::new("sh".to_string(), name)
            .with_args(vec!["-c".to_string(), format!("touch '{}'", out.display())]);

        assert!(!relaunch_browser_after_break(
            &AppState::default(),
            &manager,
            "https://www.youtube.com"
        ));
        assert!(!out.exists());
    }
}
