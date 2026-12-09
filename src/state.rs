use anyhow::Result;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

/// The daemon's current phase. Exactly one variant is active at a time, so
/// "blocked" and "on a bathroom break" can no longer disagree across call
/// sites the way independent `Option`/`bool` fields could.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, Default)]
pub enum AppPhase {
    #[default]
    Normal,
    GraceBlocked {
        until: DateTime<Utc>,
    },
    HardLocked {
        until: DateTime<Utc>,
    },
    BathroomBreak {
        until: DateTime<Utc>,
    },
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct AppState {
    #[serde(default)]
    pub phase: AppPhase,
    /// Seconds the browser has been running since the last bathroom break.
    /// Only time with a browser open counts toward the break interval, so a
    /// machine that was off (or idle without a browser) never boots straight
    /// into a break. State files from older versions carry a wall-clock
    /// `next_bathroom_break` instead; serde ignores it and this starts at 0.
    #[serde(default)]
    pub browser_seconds_since_break: u64,
    /// The last time the daemon saw the browser running. A long enough gap
    /// since then (browser closed, machine asleep or off) restarts the count.
    #[serde(default)]
    pub browser_last_seen: Option<DateTime<Utc>>,
    #[serde(default)]
    pub violation_count: u32,
    #[serde(default)]
    pub violation_window_start: Option<DateTime<Utc>>,
}

impl Default for AppState {
    fn default() -> Self {
        AppState {
            phase: AppPhase::Normal,
            browser_seconds_since_break: 0,
            browser_last_seen: None,
            violation_count: 0,
            violation_window_start: None,
        }
    }
}

impl AppState {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        if !path.as_ref().exists() {
            return Ok(AppState::default());
        }

        let content = fs::read_to_string(path)?;
        let state: AppState = serde_json::from_str(&content)?;
        Ok(state)
    }

    /// Loads only if the state file's mtime differs from `last_modified`,
    /// to avoid a read+parse on every daemon tick when nothing changed
    /// since the previous one. Returns `None` when the file is unchanged
    /// (or still absent) and the cached state can keep being used.
    pub fn load_if_changed<P: AsRef<Path>>(
        path: P,
        last_modified: Option<std::time::SystemTime>,
    ) -> Result<Option<(Self, std::time::SystemTime)>> {
        let path = path.as_ref();
        let mtime = match fs::metadata(path).and_then(|m| m.modified()) {
            Ok(mtime) => mtime,
            Err(_) => {
                return if last_modified.is_none() {
                    Ok(Some((
                        AppState::default(),
                        std::time::SystemTime::UNIX_EPOCH,
                    )))
                } else {
                    Ok(None)
                };
            }
        };

        if Some(mtime) == last_modified {
            return Ok(None);
        }

        let content = fs::read_to_string(path)?;
        let state: AppState = serde_json::from_str(&content)?;
        Ok(Some((state, mtime)))
    }

    pub fn save<P: AsRef<Path>>(&self, path: P) -> Result<()> {
        if let Some(parent) = path.as_ref().parent() {
            fs::create_dir_all(parent)?;
        }
        let content = serde_json::to_string_pretty(self)?;
        fs::write(path, content)?;
        Ok(())
    }

    pub fn is_blocked(&self) -> bool {
        match self.phase {
            AppPhase::GraceBlocked { until } | AppPhase::HardLocked { until } => Utc::now() < until,
            _ => false,
        }
    }

    pub fn is_in_bathroom_break(&self) -> bool {
        matches!(self.phase, AppPhase::BathroomBreak { until } if Utc::now() < until)
    }

    /// True while a break is running, or once the browser has been in use for
    /// at least `interval_hours` since the last break.
    pub fn is_bathroom_break_time(&self, interval_hours: u64) -> bool {
        if let AppPhase::BathroomBreak { until } = self.phase {
            return Utc::now() < until;
        }
        self.browser_seconds_since_break >= interval_hours * 3600
    }

    /// Browser-running seconds left before the next break is due.
    pub fn browser_seconds_until_break(&self, interval_hours: u64) -> u64 {
        (interval_hours * 3600).saturating_sub(self.browser_seconds_since_break)
    }

    /// Count `seconds` of browser use toward the next break.
    pub fn add_browser_time(&mut self, seconds: u64) {
        self.browser_seconds_since_break = self.browser_seconds_since_break.saturating_add(seconds);
    }

    pub fn blocked_until(&self) -> Option<DateTime<Utc>> {
        match self.phase {
            AppPhase::GraceBlocked { until } | AppPhase::HardLocked { until } => Some(until),
            _ => None,
        }
    }

    pub fn bathroom_break_until(&self) -> Option<DateTime<Utc>> {
        match self.phase {
            AppPhase::BathroomBreak { until } => Some(until),
            _ => None,
        }
    }

    pub fn block_browser(&mut self, timeout_minutes: u64) {
        self.phase = AppPhase::GraceBlocked {
            until: Utc::now() + chrono::Duration::minutes(timeout_minutes as i64),
        };
    }

    /// Records a blacklist violation and applies grace-retry logic.
    ///
    /// Violations accumulate as long as they keep happening within
    /// `retry_reset_minutes` of the previous one. Within `grace_retries`, only a
    /// short `grace_timeout_minutes` block is applied. Once the count exceeds
    /// `grace_retries`, a `hard_lock_minutes` block is applied instead. The count
    /// is deliberately *not* reset when the hard lock is applied: a further
    /// violation while that block is still active re-applies (extends) it rather
    /// than falling back to a fresh grace window, so waiting out part of a hard
    /// lock and reoffending doesn't downgrade the block. The count only resets
    /// once enough quiet time has passed while not blocked.
    ///
    /// Returns `true` if this violation triggered (or re-applied) the hard lock.
    pub fn record_violation(
        &mut self,
        grace_retries: u32,
        retry_reset_minutes: u64,
        grace_timeout_minutes: u64,
        hard_lock_minutes: u64,
    ) -> bool {
        let now = Utc::now();

        if let Some(last) = self.violation_window_start {
            let elapsed = now - last;
            if elapsed.num_minutes() >= retry_reset_minutes as i64 && !self.is_blocked() {
                self.violation_count = 0;
            }
        }

        self.violation_window_start = Some(now);
        self.violation_count += 1;

        if self.violation_count > grace_retries {
            self.phase = AppPhase::HardLocked {
                until: now + chrono::Duration::minutes(hard_lock_minutes as i64),
            };
            true
        } else {
            self.block_browser(grace_timeout_minutes);
            false
        }
    }

    /// Count one daemon tick of `seconds` toward the next break, but only if a
    /// browser is open and it isn't blocked or on a break. Returns whether any
    /// time was added.
    /// Also remembers `now` as the last time the browser was seen running.
    pub fn record_browser_tick(
        &mut self,
        browser_running: bool,
        seconds: u64,
        now: DateTime<Utc>,
    ) -> bool {
        if browser_running {
            self.browser_last_seen = Some(now);
        }
        if !browser_running || seconds == 0 || self.is_blocked() || self.is_in_bathroom_break() {
            return false;
        }
        self.add_browser_time(seconds);
        true
    }

    /// If the browser hasn't been seen for `reset_minutes` or more (closed, or
    /// the machine asleep or off), that time away counts as a break: the
    /// browser-use count starts over. Returns whether it was reset.
    pub fn reset_break_count_if_away(&mut self, now: DateTime<Utc>, reset_minutes: u64) -> bool {
        let Some(last) = self.browser_last_seen else {
            return false;
        };
        if self.browser_seconds_since_break == 0
            || now - last < chrono::Duration::minutes(reset_minutes as i64)
        {
            return false;
        }
        self.browser_seconds_since_break = 0;
        true
    }

    /// Start a break and restart the browser-use count toward the next one.
    pub fn start_bathroom_break(&mut self, duration_minutes: u64) {
        self.phase = AppPhase::BathroomBreak {
            until: Utc::now() + chrono::Duration::minutes(duration_minutes as i64),
        };
        self.browser_seconds_since_break = 0;
    }

    pub fn end_bathroom_break(&mut self) {
        self.phase = AppPhase::Normal;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use tempfile::NamedTempFile;

    #[test]
    fn test_app_state_default() {
        let state = AppState::default();

        assert_eq!(state.phase, AppPhase::Normal);
        assert!(!state.is_blocked());
        assert!(!state.is_in_bathroom_break());
    }

    #[test]
    fn test_app_state_load_nonexistent_file() {
        let state = AppState::load("/nonexistent/path/state.json").unwrap();

        assert_eq!(state.phase, AppPhase::Normal);
        assert!(!state.is_blocked());
        assert!(!state.is_in_bathroom_break());
        assert_eq!(state.browser_seconds_since_break, 0);
        assert!(!state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_app_state_save_and_load() {
        let temp_file = NamedTempFile::new().unwrap();
        let temp_path = temp_file.path().to_path_buf();

        let original_state = AppState {
            phase: AppPhase::BathroomBreak {
                until: Utc::now() + chrono::Duration::minutes(5),
            },
            ..Default::default()
        };

        original_state.save(&temp_path).unwrap();

        let loaded_state = AppState::load(&temp_path).unwrap();

        assert_eq!(original_state.phase, loaded_state.phase);
        assert_eq!(
            original_state.browser_seconds_since_break,
            loaded_state.browser_seconds_since_break
        );
    }

    #[test]
    fn test_app_state_load_invalid_json() {
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file.write_all(b"invalid json content").unwrap();

        let result = AppState::load(temp_file.path());
        assert!(result.is_err());
    }

    #[test]
    fn test_load_if_changed_skips_unchanged_file() {
        let temp_file = NamedTempFile::new().unwrap();
        let temp_path = temp_file.path().to_path_buf();
        AppState::default().save(&temp_path).unwrap();

        let (_state, mtime) = AppState::load_if_changed(&temp_path, None)
            .unwrap()
            .expect("first load should return Some");

        let second = AppState::load_if_changed(&temp_path, Some(mtime)).unwrap();
        assert!(second.is_none(), "unchanged file should not be reloaded");
    }

    #[test]
    fn test_load_if_changed_reloads_after_write() {
        let temp_file = NamedTempFile::new().unwrap();
        let temp_path = temp_file.path().to_path_buf();
        AppState::default().save(&temp_path).unwrap();

        let (_state, mtime) = AppState::load_if_changed(&temp_path, None)
            .unwrap()
            .expect("first load should return Some");

        std::thread::sleep(std::time::Duration::from_millis(10));
        let mut state = AppState::default();
        state.block_browser(5);
        state.save(&temp_path).unwrap();

        let reloaded = AppState::load_if_changed(&temp_path, Some(mtime)).unwrap();
        assert!(reloaded.is_some(), "changed file should be reloaded");
        assert!(reloaded.unwrap().0.is_blocked());
    }

    #[test]
    fn test_is_blocked_when_not_blocked() {
        let state = AppState::default();
        assert!(!state.is_blocked());
    }

    #[test]
    fn test_is_blocked_when_blocked_future() {
        let state = AppState {
            phase: AppPhase::GraceBlocked {
                until: Utc::now() + chrono::Duration::minutes(10),
            },
            ..Default::default()
        };
        assert!(state.is_blocked());
    }

    #[test]
    fn test_is_blocked_when_blocked_past() {
        let state = AppState {
            phase: AppPhase::GraceBlocked {
                until: Utc::now() - chrono::Duration::minutes(10),
            },
            ..Default::default()
        };
        assert!(!state.is_blocked());
    }

    #[test]
    fn test_block_browser() {
        let mut state = AppState::default();
        assert!(!state.is_blocked());

        state.block_browser(15);
        assert!(state.is_blocked());

        if let Some(blocked_until) = state.blocked_until() {
            let expected_time = Utc::now() + chrono::Duration::minutes(15);
            let time_diff = (blocked_until - expected_time).num_seconds().abs();
            assert!(time_diff < 2); // Allow 2 seconds difference for test execution time
        } else {
            panic!("blocked_until should be set");
        }
    }

    #[test]
    fn test_is_bathroom_break_time_not_in_break() {
        let state = AppState {
            browser_seconds_since_break: 2 * 3600, // Browser used for the whole interval
            phase: AppPhase::Normal,
            ..Default::default()
        };

        assert!(state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_is_bathroom_break_time_future() {
        let state = AppState {
            browser_seconds_since_break: 2 * 3600 - 600, // 10 minutes of browser use to go
            phase: AppPhase::Normal,
            ..Default::default()
        };

        assert!(!state.is_bathroom_break_time(2));
        assert_eq!(state.browser_seconds_until_break(2), 600);
    }

    #[test]
    fn test_is_bathroom_break_time_currently_in_break() {
        let state = AppState {
            phase: AppPhase::BathroomBreak {
                until: Utc::now() + chrono::Duration::minutes(5),
            },
            ..Default::default()
        };

        assert!(state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_is_bathroom_break_time_break_expired() {
        let state = AppState {
            phase: AppPhase::BathroomBreak {
                until: Utc::now() - chrono::Duration::minutes(5),
            },
            ..Default::default()
        };

        assert!(!state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_start_bathroom_break() {
        let mut state = AppState::default();
        assert!(!state.is_in_bathroom_break());
        assert!(state.bathroom_break_until().is_none());

        state.start_bathroom_break(10);

        assert!(state.is_in_bathroom_break());
        assert!(state.bathroom_break_until().is_some());

        if let Some(break_until) = state.bathroom_break_until() {
            let expected_time = Utc::now() + chrono::Duration::minutes(10);
            let time_diff = (break_until - expected_time).num_seconds().abs();
            assert!(time_diff < 2); // Allow 2 seconds difference
        }

        // Starting a break restarts the browser-use count.
        assert_eq!(state.browser_seconds_since_break, 0);
    }

    #[test]
    fn test_start_bathroom_break_resets_browser_time() {
        let mut state = AppState {
            browser_seconds_since_break: 3 * 3600,
            ..Default::default()
        };
        state.start_bathroom_break(5);
        assert_eq!(state.browser_seconds_since_break, 0);
        state.end_bathroom_break();
        assert!(!state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_browser_time_accumulates_to_break() {
        let mut state = AppState::default();
        // 119 one-minute ticks with the browser open: not yet.
        for _ in 0..119 {
            state.add_browser_time(60);
        }
        assert!(!state.is_bathroom_break_time(2));
        assert_eq!(state.browser_seconds_until_break(2), 60);
        state.add_browser_time(60);
        assert!(state.is_bathroom_break_time(2));
        assert_eq!(state.browser_seconds_until_break(2), 0);
    }

    #[test]
    fn test_browser_tick_only_counts_while_browser_running() {
        let mut state = AppState::default();
        // Machine on, no browser: nothing counts, however long.
        for _ in 0..1000 {
            assert!(!state.record_browser_tick(false, 60, Utc::now()));
        }
        assert_eq!(state.browser_seconds_since_break, 0);
        assert!(state.record_browser_tick(true, 60, Utc::now()));
        assert_eq!(state.browser_seconds_since_break, 60);
    }

    #[test]
    fn test_browser_tick_not_counted_while_blocked_or_on_break() {
        let mut state = AppState::default();
        state.block_browser(10);
        assert!(!state.record_browser_tick(true, 60, Utc::now()));
        state.start_bathroom_break(5);
        assert!(!state.record_browser_tick(true, 60, Utc::now()));
        assert_eq!(state.browser_seconds_since_break, 0);
    }

    #[test]
    fn test_long_time_away_resets_break_count() {
        let now = Utc::now();
        let mut state = AppState::default();
        state.record_browser_tick(true, 90 * 60, now - chrono::Duration::minutes(25));
        assert_eq!(state.browser_seconds_since_break, 90 * 60);

        // Back after 25 minutes asleep/closed: the count starts over.
        assert!(state.reset_break_count_if_away(now, 20));
        assert_eq!(state.browser_seconds_since_break, 0);
    }

    #[test]
    fn test_short_time_away_keeps_break_count() {
        let now = Utc::now();
        let mut state = AppState::default();
        state.record_browser_tick(true, 90 * 60, now - chrono::Duration::minutes(19));

        assert!(!state.reset_break_count_if_away(now, 20));
        assert_eq!(state.browser_seconds_since_break, 90 * 60);
    }

    #[test]
    fn test_away_reset_is_exactly_at_threshold() {
        let now = Utc::now();
        let mut state = AppState::default();
        state.record_browser_tick(true, 600, now - chrono::Duration::minutes(20));
        assert!(state.reset_break_count_if_away(now, 20));
    }

    #[test]
    fn test_away_reset_needs_a_last_seen_time() {
        let mut state = AppState {
            browser_seconds_since_break: 600,
            ..Default::default()
        };
        assert!(!state.reset_break_count_if_away(Utc::now(), 20));
        assert_eq!(state.browser_seconds_since_break, 600);
    }

    #[test]
    fn test_browser_tick_updates_last_seen_only_when_running() {
        let now = Utc::now();
        let mut state = AppState::default();
        state.record_browser_tick(false, 60, now);
        assert!(state.browser_last_seen.is_none());
        state.record_browser_tick(true, 60, now);
        assert_eq!(state.browser_last_seen, Some(now));
    }

    #[test]
    fn test_old_state_with_wall_clock_break_does_not_force_break() {
        // A v0.7.0 state file whose wall-clock next break passed overnight.
        let mut temp_file = NamedTempFile::new().unwrap();
        temp_file
            .write_all(
                br#"{"phase":"Normal","next_bathroom_break":"2026-12-08T20:00:00Z","violation_count":0,"violation_window_start":null}"#,
            )
            .unwrap();

        let state = AppState::load(temp_file.path()).unwrap();
        assert_eq!(state.browser_seconds_since_break, 0);
        assert!(!state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_browser_time_survives_save_and_load() {
        let temp_file = NamedTempFile::new().unwrap();
        let mut state = AppState::default();
        state.add_browser_time(5400);
        state.save(temp_file.path()).unwrap();

        let loaded = AppState::load(temp_file.path()).unwrap();
        assert_eq!(loaded.browser_seconds_since_break, 5400);
        assert_eq!(loaded.browser_seconds_until_break(2), 1800);
    }

    #[test]
    fn test_end_bathroom_break() {
        let mut state = AppState {
            phase: AppPhase::BathroomBreak {
                until: Utc::now() + chrono::Duration::minutes(5),
            },
            ..Default::default()
        };

        state.end_bathroom_break();

        assert!(!state.is_in_bathroom_break());
        assert_eq!(state.phase, AppPhase::Normal);
    }

    #[test]
    fn test_default_next_break_is_full_interval_of_browser_use_away() {
        let state = AppState::default();

        assert_eq!(state.phase, AppPhase::Normal);
        assert_eq!(state.browser_seconds_until_break(2), 2 * 3600);
        assert!(!state.is_bathroom_break_time(2));
    }

    #[test]
    fn test_record_violation_within_grace_limit() {
        let mut state = AppState::default();

        // grace_retries = 2: first two violations should not hard-lock
        assert!(!state.record_violation(2, 20, 10, 40));
        assert!(state.is_blocked()); // short grace block still applied
        assert_eq!(state.violation_count, 1);

        assert!(!state.record_violation(2, 20, 10, 40));
        assert_eq!(state.violation_count, 2);
    }

    #[test]
    fn test_record_violation_exceeds_grace_limit() {
        let mut state = AppState::default();

        assert!(!state.record_violation(2, 20, 10, 40));
        assert!(!state.record_violation(2, 20, 10, 40));
        // Third violation exceeds the grace limit of 2 -> hard lock
        assert!(state.record_violation(2, 20, 10, 40));
        assert!(state.is_blocked());
        assert_eq!(state.violation_count, 3);
        assert!(matches!(state.phase, AppPhase::HardLocked { .. }));

        let blocked_until = state.blocked_until().unwrap();
        let expected = Utc::now() + chrono::Duration::minutes(40);
        assert!((blocked_until - expected).num_seconds().abs() < 2);
    }

    #[test]
    fn test_record_violation_during_active_hard_lock_reapplies_lock() {
        let mut state = AppState::default();

        state.record_violation(2, 20, 10, 40);
        state.record_violation(2, 20, 10, 40);
        state.record_violation(2, 20, 10, 40); // triggers hard lock
        let first_blocked_until = state.blocked_until().unwrap();

        // A further violation while still hard-locked should re-apply (extend)
        // the lock rather than resetting to a fresh grace window.
        assert!(state.record_violation(2, 20, 10, 40));
        assert!(state.blocked_until().unwrap() >= first_blocked_until);
        assert_eq!(state.violation_count, 4);
    }

    #[test]
    fn test_record_violation_resets_after_quiet_window() {
        let mut state = AppState::default();

        state.record_violation(2, 20, 10, 40);
        state.record_violation(2, 20, 10, 40);
        assert_eq!(state.violation_count, 2);

        // Simulate the grace block having expired and enough quiet time passing
        state.phase = AppPhase::GraceBlocked {
            until: Utc::now() - chrono::Duration::minutes(1),
        };
        state.violation_window_start = Some(Utc::now() - chrono::Duration::minutes(25));

        // Should be treated as a fresh grace window, not a hard lock
        assert!(!state.record_violation(2, 20, 10, 40));
        assert_eq!(state.violation_count, 1);
    }

    #[test]
    fn test_record_violation_does_not_reset_while_still_blocked() {
        let mut state = AppState::default();

        state.record_violation(2, 20, 10, 40);
        state.record_violation(2, 20, 10, 40);
        state.record_violation(2, 20, 10, 40); // hard lock, count = 3

        // Simulate enough elapsed time for the reset window, but the hard lock
        // is still active -> count must stay pinned, not reset.
        state.violation_window_start = Some(Utc::now() - chrono::Duration::minutes(25));
        assert!(state.is_blocked());

        assert!(state.record_violation(2, 20, 10, 40));
        assert_eq!(state.violation_count, 4);
    }

    #[test]
    fn test_multiple_block_operations() {
        let mut state = AppState::default();

        // First block
        state.block_browser(5);
        let first_block = state.blocked_until().unwrap();

        // Second block (should overwrite)
        state.block_browser(15);
        let second_block = state.blocked_until().unwrap();

        assert!(second_block > first_block);
    }

    #[test]
    fn test_bathroom_break_state_transitions() {
        let mut state = AppState::default();

        // Start break
        state.start_bathroom_break(10);
        assert!(state.is_in_bathroom_break());
        assert!(state.bathroom_break_until().is_some());

        // End break
        state.end_bathroom_break();
        assert!(!state.is_in_bathroom_break());
        assert!(state.bathroom_break_until().is_none());

        // Start another break
        state.start_bathroom_break(5);
        assert!(state.is_in_bathroom_break());
        assert!(state.bathroom_break_until().is_some());
    }
}
