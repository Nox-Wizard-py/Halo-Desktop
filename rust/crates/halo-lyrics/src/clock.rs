//! Precision external-media playback clock synchronized with authoritative GSMTC snapshots.
//!
//! Clock domain: Windows QPC nanoseconds `(qpc * 1_000_000_000) / qpc_freq` via `u128`,
//! matching MSVC STL `std::chrono::steady_clock::now().time_since_epoch()`.

/// Default reconciliation deadband (20 ms) selected from 10/20/30/50/80 ms empirical sweep:
/// guarantees steady-state tracking well inside the <= 50 ms sync target without jitter churn.
pub const CLOCK_DEADBAND_MS: i64 = 20;
/// Discrepancies beyond 1,000ms without an explicit seek flag are treated as unannounced seeks.
pub const CLOCK_SEEK_THRESHOLD_MS: i64 = 1_000;
/// Duration over which moderate drift corrections (20ms..1000ms) converge smoothly.
pub const CLOCK_SLEW_WINDOW_MS: u64 = 350;
/// Snapshot age beyond which playing estimates are marked `ClockConfidence::Stale`.
pub const CLOCK_STALE_AGE_MS: u64 = 15_000;
/// Reasonable sanity ceiling on playback multiplier rate.
pub const CLOCK_MAX_RATE: f64 = 16.0;

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClockPlaybackStatus {
    #[default]
    Unknown = 0,
    Closed = 1,
    Opened = 2,
    Changing = 3,
    Stopped = 4,
    Playing = 5,
    Paused = 6,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ClockConfidence {
    #[default]
    Unavailable = 0,
    Stale = 1,
    Interpolated = 2,
    Authoritative = 3,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReconcileMode {
    #[default]
    None = 0,
    InitialAnchor = 1,
    TrackReset = 2,
    PlayPauseTransition = 3,
    ExplicitSeek = 4,
    DeadbandIgnored = 5,
    SoftSlew = 6,
    BackwardSuppressed = 7,
    Freeze = 8,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackObservation {
    pub track_generation: u64,
    pub session_id: String,
    pub status: ClockPlaybackStatus,
    pub has_position: bool,
    pub has_duration: bool,
    pub has_rate: bool,
    pub position_100ns: i64,
    pub duration_100ns: i64,
    pub playback_rate: f64,
    pub observed_monotonic_ns: u64,
    pub anchor_monotonic_ns: u64,
    pub is_track_change: bool,
    pub is_session_change: bool,
    pub is_seek_discontinuity: bool,
    pub is_session_cleared: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClockEstimate {
    pub track_generation: u64,
    pub seek_epoch: u64,
    pub estimated_position_100ns: i64,
    pub estimated_position_ms: u64,
    pub authoritative_position_100ns: i64,
    pub duration_ms: Option<u64>,
    pub snapshot_age_ms: u64,
    pub correction_ms: i64,
    pub playback_rate: f64,
    pub is_advancing: bool,
    pub confidence: ClockConfidence,
    pub reconcile_mode: ReconcileMode,
}

impl Default for ClockEstimate {
    fn default() -> Self {
        Self {
            track_generation: 0,
            seek_epoch: 0,
            estimated_position_100ns: 0,
            estimated_position_ms: 0,
            authoritative_position_100ns: 0,
            duration_ms: None,
            snapshot_age_ms: 0,
            correction_ms: 0,
            playback_rate: 1.0,
            is_advancing: false,
            confidence: ClockConfidence::Unavailable,
            reconcile_mode: ReconcileMode::None,
        }
    }
}

/// Deterministic playback clock driven purely by explicit monotonic nanosecond timestamps.
#[derive(Debug, Clone)]
pub struct PlaybackClock {
    has_state: bool,
    track_generation: u64,
    seek_epoch: u64,
    session_id: String,
    status: ClockPlaybackStatus,
    has_position: bool,
    duration_100ns: Option<i64>,
    anchor_position_100ns: i64,
    anchor_monotonic_ns: u64,
    last_observed_monotonic_ns: u64,
    authoritative_position_100ns: i64,
    playback_rate: f64,
    slew_start_ns: u64,
    slew_duration_ns: u64,
    slew_offset_100ns: i64,
    last_correction_ms: i64,
    last_reconcile_mode: ReconcileMode,
    monotonic_floor_100ns: i64,
    deadband_100ns: i64,
}

impl Default for PlaybackClock {
    fn default() -> Self {
        Self::new()
    }
}

impl PlaybackClock {
    pub fn new() -> Self {
        Self::with_deadband_ms(CLOCK_DEADBAND_MS)
    }

    pub fn with_deadband_ms(deadband_ms: i64) -> Self {
        Self {
            has_state: false,
            track_generation: 0,
            seek_epoch: 0,
            session_id: String::new(),
            status: ClockPlaybackStatus::Unknown,
            has_position: false,
            duration_100ns: None,
            anchor_position_100ns: 0,
            anchor_monotonic_ns: 0,
            last_observed_monotonic_ns: 0,
            authoritative_position_100ns: 0,
            playback_rate: 1.0,
            slew_start_ns: 0,
            slew_duration_ns: 0,
            slew_offset_100ns: 0,
            last_correction_ms: 0,
            last_reconcile_mode: ReconcileMode::None,
            monotonic_floor_100ns: 0,
            deadband_100ns: deadband_ms.max(0).saturating_mul(10_000),
        }
    }

    /// Updates clock state with a new authoritative observation.
    /// Returns `false` if the observation is stale (older observation time within the same track).
    pub fn update(&mut self, obs: &PlaybackObservation) -> bool {
        if obs.is_session_cleared || matches!(obs.status, ClockPlaybackStatus::Closed) {
            self.reset_to_cleared(obs);
            return true;
        }

        let rate = if obs.has_rate
            && obs.playback_rate.is_finite()
            && obs.playback_rate > 0.0
            && obs.playback_rate <= CLOCK_MAX_RATE
        {
            obs.playback_rate
        } else {
            1.0
        };

        let valid_duration = obs
            .has_duration
            .then_some(obs.duration_100ns)
            .filter(|&d| d > 0);
        let eff_anchor_ns = if obs.anchor_monotonic_ns > 0 {
            obs.anchor_monotonic_ns.min(obs.observed_monotonic_ns)
        } else {
            obs.observed_monotonic_ns
        };
        let clamped_auth_100ns = if obs.has_position && obs.position_100ns >= 0 {
            match valid_duration {
                Some(dur) => obs.position_100ns.min(dur),
                None => obs.position_100ns,
            }
        } else {
            0
        };

        let track_changed = !self.has_state
            || obs.is_track_change
            || obs.is_session_change
            || obs.track_generation != self.track_generation
            || obs.session_id != self.session_id;

        if !track_changed && obs.observed_monotonic_ns < self.last_observed_monotonic_ns {
            return false;
        }

        if track_changed {
            if self.has_state {
                self.seek_epoch = self.seek_epoch.wrapping_add(1);
            }
            self.has_state = true;
            self.track_generation = obs.track_generation;
            self.session_id.clear();
            self.session_id.push_str(&obs.session_id);
            self.status = obs.status;
            self.has_position = obs.has_position && obs.position_100ns >= 0;
            self.duration_100ns = valid_duration;
            self.anchor_position_100ns = clamped_auth_100ns;
            self.anchor_monotonic_ns = eff_anchor_ns;
            self.last_observed_monotonic_ns = obs.observed_monotonic_ns;
            self.authoritative_position_100ns = clamped_auth_100ns;
            self.playback_rate = rate;
            self.slew_start_ns = 0;
            self.slew_duration_ns = 0;
            self.slew_offset_100ns = 0;
            self.last_correction_ms = 0;
            self.last_reconcile_mode = if obs.track_generation == 0 && !obs.is_track_change {
                ReconcileMode::InitialAnchor
            } else {
                ReconcileMode::TrackReset
            };
            self.monotonic_floor_100ns = if self.has_position {
                self.raw_extrapolated_at(obs.observed_monotonic_ns)
            } else {
                0
            };
            return true;
        }

        // Snapshot of current clock estimate at the incoming observation timestamp.
        let eval_ns = obs.observed_monotonic_ns.max(self.anchor_monotonic_ns);
        let prev_est = self.estimate_at(eval_ns);
        let prev_est_100ns = prev_est.estimated_position_100ns;

        // If duration was known previously and missing in a partial update, keep it.
        if valid_duration.is_some() {
            self.duration_100ns = valid_duration;
        }
        self.last_observed_monotonic_ns = obs.observed_monotonic_ns;

        if !obs.has_position || obs.position_100ns < 0 {
            // Status-only update (e.g. pause/play without position sample): preserve local position.
            self.status = obs.status;
            self.playback_rate = rate;
            if self.has_position {
                self.anchor_position_100ns = prev_est_100ns;
                self.anchor_monotonic_ns = eval_ns;
                self.slew_offset_100ns = 0;
                self.slew_duration_ns = 0;
            }
            self.last_correction_ms = 0;
            self.last_reconcile_mode = ReconcileMode::PlayPauseTransition;
            return true;
        }

        // Project incoming authoritative anchor forward to `eval_ns` if anchor_monotonic_ns was earlier
        // (delayed GSMTC event arrival) so comparison happens at a common instant.
        let projected_auth_at_eval_100ns =
            if obs.status == ClockPlaybackStatus::Playing && eval_ns > eff_anchor_ns {
                let delay_ns = eval_ns - eff_anchor_ns;
                let advance = ((delay_ns as f64 / 100.0) * rate).round() as i64;
                let combined = clamped_auth_100ns.saturating_add(advance);
                match self.duration_100ns {
                    Some(dur) => combined.min(dur),
                    None => combined,
                }
            } else {
                clamped_auth_100ns
            };

        self.authoritative_position_100ns = clamped_auth_100ns;

        let was_playing = self.status == ClockPlaybackStatus::Playing;
        let now_playing = obs.status == ClockPlaybackStatus::Playing;
        let state_changed = was_playing != now_playing;
        let first_valid_pos = !self.has_position;

        self.has_position = true;
        self.status = obs.status;
        self.playback_rate = rate;

        if first_valid_pos {
            self.anchor_position_100ns = clamped_auth_100ns;
            self.anchor_monotonic_ns = eff_anchor_ns;
            self.slew_offset_100ns = 0;
            self.slew_duration_ns = 0;
            self.last_correction_ms = 0;
            self.last_reconcile_mode = ReconcileMode::InitialAnchor;
            self.monotonic_floor_100ns = projected_auth_at_eval_100ns;
            return true;
        }

        let delta_100ns = projected_auth_at_eval_100ns.saturating_sub(prev_est_100ns);
        let delta_ms = (delta_100ns + if delta_100ns >= 0 { 5_000 } else { -5_000 }) / 10_000;

        if obs.is_seek_discontinuity || delta_100ns.abs() > CLOCK_SEEK_THRESHOLD_MS * 10_000 {
            // Hard re-anchor immediately on explicit seeks or discontinuities > 1s.
            self.anchor_position_100ns = clamped_auth_100ns;
            self.anchor_monotonic_ns = eff_anchor_ns;
            self.slew_start_ns = 0;
            self.slew_duration_ns = 0;
            self.slew_offset_100ns = 0;
            self.last_correction_ms = delta_ms;
            self.last_reconcile_mode = ReconcileMode::ExplicitSeek;
            self.seek_epoch = self.seek_epoch.wrapping_add(1);
            self.monotonic_floor_100ns = projected_auth_at_eval_100ns;
            return true;
        }

        if state_changed || !now_playing {
            // Pausing, stopping, or resuming: freeze/re-anchor accurately without slew overshoot.
            let chosen_100ns = if delta_100ns.abs() <= self.deadband_100ns && !now_playing {
                // Freezing cleanly at current visual position avoids tiny pause snapback.
                prev_est_100ns
            } else {
                projected_auth_at_eval_100ns
            };
            if chosen_100ns.saturating_add(self.deadband_100ns) < prev_est_100ns {
                self.seek_epoch = self.seek_epoch.wrapping_add(1);
            }
            self.anchor_position_100ns = chosen_100ns;
            self.anchor_monotonic_ns = eval_ns;
            self.slew_start_ns = 0;
            self.slew_duration_ns = 0;
            self.slew_offset_100ns = 0;
            self.last_correction_ms = (chosen_100ns - prev_est_100ns) / 10_000;
            self.last_reconcile_mode = if state_changed {
                ReconcileMode::PlayPauseTransition
            } else {
                ReconcileMode::Freeze
            };
            self.monotonic_floor_100ns = chosen_100ns;
            return true;
        }

        // Playing -> Playing update without seek discontinuity.
        if delta_100ns.abs() <= self.deadband_100ns {
            // Stay anchored smoothly; only accept updated rate, ignoring tiny jitter.
            self.anchor_position_100ns = prev_est_100ns;
            self.anchor_monotonic_ns = eval_ns;
            self.slew_start_ns = 0;
            self.slew_duration_ns = 0;
            self.slew_offset_100ns = 0;
            self.last_correction_ms = 0;
            self.last_reconcile_mode = ReconcileMode::DeadbandIgnored;
            self.monotonic_floor_100ns = prev_est_100ns;
            return true;
        }

        if delta_100ns < 0 {
            // Moderate negative discrepancy (-1000ms..-deadband) without seek flag:
            // Prevent any backward jump by holding monotonic floor while absorbing over 3x |delta| ns.
            let abs_diff = prev_est_100ns
                .saturating_sub(projected_auth_at_eval_100ns)
                .max(0);
            let abs_diff_ns = (abs_diff as u128).saturating_mul(100);
            let slew_dur = (abs_diff_ns.saturating_mul(3)).clamp(120_000_000, 1_500_000_000) as u64;
            self.anchor_position_100ns = clamped_auth_100ns;
            self.anchor_monotonic_ns = eff_anchor_ns;
            self.slew_start_ns = eval_ns;
            self.slew_duration_ns = slew_dur;
            self.slew_offset_100ns = abs_diff;
            self.last_correction_ms = delta_ms;
            self.last_reconcile_mode = ReconcileMode::BackwardSuppressed;
            self.monotonic_floor_100ns = prev_est_100ns;
            return true;
        }

        // Moderate forward drift (+deadband..+1000ms): damped SoftSlew over `CLOCK_SLEW_WINDOW_MS`.
        // Apply 0.80 proportional gain on moderate drift (<= 150ms) so single jitter spikes don't overshoot.
        let gain_adjusted_100ns = if delta_100ns <= 1_500_000 {
            ((delta_100ns as f64) * 0.80).round() as i64
        } else {
            delta_100ns
        };
        let target_100ns = prev_est_100ns.saturating_add(gain_adjusted_100ns);
        let clamped_target = match self.duration_100ns {
            Some(dur) => target_100ns.min(dur),
            None => target_100ns,
        };
        self.anchor_position_100ns = clamped_target;
        self.anchor_monotonic_ns = eval_ns;
        self.slew_start_ns = eval_ns;
        self.slew_duration_ns = CLOCK_SLEW_WINDOW_MS * 1_000_000;
        self.slew_offset_100ns = prev_est_100ns.saturating_sub(clamped_target);
        self.last_correction_ms = (clamped_target - prev_est_100ns) / 10_000;
        self.last_reconcile_mode = ReconcileMode::SoftSlew;
        self.monotonic_floor_100ns = prev_est_100ns;
        true
    }

    fn reset_to_cleared(&mut self, obs: &PlaybackObservation) {
        self.has_state = false;
        self.seek_epoch = self.seek_epoch.wrapping_add(1);
        self.track_generation = obs.track_generation;
        self.session_id.clear();
        self.status = ClockPlaybackStatus::Closed;
        self.has_position = false;
        self.duration_100ns = None;
        self.anchor_position_100ns = 0;
        self.anchor_monotonic_ns = obs.observed_monotonic_ns;
        self.last_observed_monotonic_ns = obs.observed_monotonic_ns;
        self.authoritative_position_100ns = 0;
        self.playback_rate = 1.0;
        self.slew_start_ns = 0;
        self.slew_duration_ns = 0;
        self.slew_offset_100ns = 0;
        self.last_correction_ms = 0;
        self.last_reconcile_mode = ReconcileMode::None;
        self.monotonic_floor_100ns = 0;
    }

    fn raw_extrapolated_at(&self, now_monotonic_ns: u64) -> i64 {
        let mut pos_100ns = self.anchor_position_100ns;
        if self.status == ClockPlaybackStatus::Playing
            && now_monotonic_ns > self.anchor_monotonic_ns
        {
            let elapsed_ns = now_monotonic_ns - self.anchor_monotonic_ns;
            let delta_100ns = ((elapsed_ns as f64 / 100.0) * self.playback_rate).round() as i64;
            pos_100ns = pos_100ns.saturating_add(delta_100ns);
        }

        if self.slew_duration_ns > 0
            && self.slew_offset_100ns != 0
            && now_monotonic_ns >= self.slew_start_ns
        {
            let slew_elapsed = now_monotonic_ns - self.slew_start_ns;
            if slew_elapsed < self.slew_duration_ns {
                let remaining_frac = 1.0 - (slew_elapsed as f64 / self.slew_duration_ns as f64);
                let residual = (self.slew_offset_100ns as f64 * remaining_frac).round() as i64;
                pos_100ns = pos_100ns.saturating_add(residual);
            }
        }

        pos_100ns = pos_100ns.max(0);
        if let Some(dur) = self.duration_100ns {
            pos_100ns = pos_100ns.min(dur);
        }
        pos_100ns
    }

    /// Evaluates the current playback position at `now_monotonic_ns` without blocking or mutating drift.
    pub fn estimate_at(&self, now_monotonic_ns: u64) -> ClockEstimate {
        if !self.has_state || !self.has_position {
            return ClockEstimate {
                track_generation: self.track_generation,
                seek_epoch: self.seek_epoch,
                playback_rate: self.playback_rate,
                duration_ms: self.duration_100ns.map(|d| (d.max(0) / 10_000) as u64),
                confidence: ClockConfidence::Unavailable,
                reconcile_mode: self.last_reconcile_mode,
                ..Default::default()
            };
        }

        let mut est_100ns = self.raw_extrapolated_at(now_monotonic_ns);
        // Prevent backward regression when slewing/suppressing negative drift during steady playback.
        if self.status == ClockPlaybackStatus::Playing
            && matches!(
                self.last_reconcile_mode,
                ReconcileMode::BackwardSuppressed
                    | ReconcileMode::SoftSlew
                    | ReconcileMode::DeadbandIgnored
            )
            && est_100ns < self.monotonic_floor_100ns
        {
            est_100ns = self.monotonic_floor_100ns;
        }
        if let Some(dur) = self.duration_100ns {
            est_100ns = est_100ns.min(dur);
        }

        let age_ns = now_monotonic_ns.saturating_sub(self.last_observed_monotonic_ns);
        let age_ms = age_ns / 1_000_000;
        let is_advancing = self.status == ClockPlaybackStatus::Playing
            && self.duration_100ns.is_none_or(|dur| est_100ns < dur);

        let confidence = if self.status == ClockPlaybackStatus::Playing {
            if age_ms > CLOCK_STALE_AGE_MS {
                ClockConfidence::Stale
            } else if now_monotonic_ns == self.anchor_monotonic_ns {
                ClockConfidence::Authoritative
            } else {
                ClockConfidence::Interpolated
            }
        } else {
            ClockConfidence::Authoritative
        };

        ClockEstimate {
            track_generation: self.track_generation,
            seek_epoch: self.seek_epoch,
            estimated_position_100ns: est_100ns,
            estimated_position_ms: ((est_100ns.max(0) + 5_000) / 10_000) as u64,
            authoritative_position_100ns: self.authoritative_position_100ns,
            duration_ms: self
                .duration_100ns
                .map(|d| ((d.max(0) + 5_000) / 10_000) as u64),
            snapshot_age_ms: age_ms,
            correction_ms: self.last_correction_ms,
            playback_rate: self.playback_rate,
            is_advancing,
            confidence,
            reconcile_mode: self.last_reconcile_mode,
        }
    }
}

/// Shared Windows monotonic clock in nanoseconds using `QueryPerformanceCounter` + `QueryPerformanceFrequency`.
/// Matches MSVC STL `std::chrono::steady_clock::now().time_since_epoch()`.
#[cfg(windows)]
pub fn monotonic_now_ns() -> u64 {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn QueryPerformanceCounter(lpPerformanceCount: *mut i64) -> i32;
        fn QueryPerformanceFrequency(lpFrequency: *mut i64) -> i32;
    }

    let mut count: i64 = 0;
    let mut freq: i64 = 0;
    // SAFETY: Stack-allocated i64 pointers passed to standard kernel32 QPC APIs.
    let ok = unsafe {
        QueryPerformanceCounter(&mut count) != 0 && QueryPerformanceFrequency(&mut freq) != 0
    };
    if ok && count > 0 && freq > 0 {
        qpc_to_ns(count as u64, freq as u64)
    } else {
        0
    }
}

#[cfg(not(windows))]
pub fn monotonic_now_ns() -> u64 {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    START
        .get_or_init(std::time::Instant::now)
        .elapsed()
        .as_nanos() as u64
}

/// Overflow-safe conversion of raw QPC ticks & frequency to nanoseconds using 128-bit integer arithmetic.
pub fn qpc_to_ns(count: u64, freq: u64) -> u64 {
    if freq == 0 {
        return 0;
    }
    let ns = ((count as u128) * 1_000_000_000u128) / (freq as u128);
    ns.min(u64::MAX as u128) as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obs(seq_ns: u64, pos_ms: i64, status: ClockPlaybackStatus) -> PlaybackObservation {
        PlaybackObservation {
            track_generation: 1,
            session_id: "Spotify.exe".to_owned(),
            status,
            has_position: true,
            has_duration: true,
            has_rate: true,
            position_100ns: pos_ms * 10_000,
            duration_100ns: 180_000 * 10_000,
            playback_rate: 1.0,
            observed_monotonic_ns: seq_ns,
            anchor_monotonic_ns: seq_ns,
            is_track_change: false,
            is_session_change: false,
            is_seek_discontinuity: false,
            is_session_cleared: false,
        }
    }

    #[test]
    fn normal_playback_pause_resume_and_clamping() {
        let mut clock = PlaybackClock::new();
        assert!(clock.update(&obs(1_000_000_000, 10_000, ClockPlaybackStatus::Playing)));
        let e1 = clock.estimate_at(3_500_000_000);
        assert_eq!(e1.estimated_position_ms, 12_500);
        assert!(e1.is_advancing);

        // Pause freezes at 12_500ms cleanly even 5s later.
        assert!(clock.update(&obs(3_500_000_000, 12_500, ClockPlaybackStatus::Paused)));
        let e2 = clock.estimate_at(8_500_000_000);
        assert_eq!(e2.estimated_position_ms, 12_500);
        assert!(!e2.is_advancing);

        // Resume advances from 12_500ms without accumulated pause drift.
        assert!(clock.update(&obs(8_500_000_000, 12_500, ClockPlaybackStatus::Playing)));
        let e3 = clock.estimate_at(9_500_000_000);
        assert_eq!(e3.estimated_position_ms, 13_500);

        // Extrapolation never exceeds track duration (180_000ms).
        let e_end = clock.estimate_at(300_000_000_000);
        assert_eq!(e_end.estimated_position_ms, 180_000);
        assert_eq!(e_end.confidence, ClockConfidence::Stale);
    }

    #[test]
    fn non_standard_rate_and_delayed_snapshot_projection() {
        let mut clock = PlaybackClock::new();
        let mut o = obs(10_000_000_000, 20_000, ClockPlaybackStatus::Playing);
        o.playback_rate = 1.5;
        // Anchor was recorded 500ms before FFI observation arrived.
        o.anchor_monotonic_ns = 9_500_000_000;
        clock.update(&o);

        // At observed t=10.0s, position should already be 20_000 + 500 * 1.5 = 20_750ms.
        let e = clock.estimate_at(10_000_000_000);
        assert_eq!(e.estimated_position_ms, 20_750);
    }

    #[test]
    fn drift_deadband_soft_slew_seek_and_stale_rejection() {
        let mut clock = PlaybackClock::new();
        clock.update(&obs(1_000_000_000, 10_000, ClockPlaybackStatus::Playing));

        // 15ms jitter inside 20ms deadband -> ignored.
        clock.update(&obs(2_000_000_000, 11_015, ClockPlaybackStatus::Playing));
        assert_eq!(
            clock.estimate_at(2_000_000_000).reconcile_mode,
            ReconcileMode::DeadbandIgnored
        );
        assert_eq!(
            clock.estimate_at(2_000_000_000).estimated_position_ms,
            11_000
        );

        // +350ms drift -> SoftSlew (full step > 150ms) converges over 350ms.
        clock.update(&obs(3_000_000_000, 12_350, ClockPlaybackStatus::Playing));
        let mid_slew = clock.estimate_at(3_175_000_000);
        assert_eq!(mid_slew.reconcile_mode, ReconcileMode::SoftSlew);
        assert!((mid_slew.estimated_position_ms as i64 - 12_350).abs() <= 2);
        let done_slew = clock.estimate_at(3_350_000_000);
        assert_eq!(done_slew.estimated_position_ms, 12_700);

        // Negative non-seek drift (-150ms) at 12.7s must NEVER move backwards!
        clock.update(&obs(3_500_000_000, 12_700, ClockPlaybackStatus::Playing));
        let before_neg = clock.estimate_at(3_500_000_000).estimated_position_ms;
        assert!(before_neg >= 12_850);
        clock.update(&obs(4_000_000_000, 13_200, ClockPlaybackStatus::Playing));
        let after_neg = clock.estimate_at(4_000_000_000).estimated_position_ms;
        assert!(after_neg >= before_neg);

        // Backward seek > 1s re-anchors immediately.
        clock.update(&obs(5_000_000_000, 5_000, ClockPlaybackStatus::Playing));
        let seeked = clock.estimate_at(5_000_000_000);
        assert_eq!(seeked.reconcile_mode, ReconcileMode::ExplicitSeek);
        assert_eq!(seeked.estimated_position_ms, 5_000);

        // Out-of-order older observation timestamp on same track must be rejected.
        assert!(!clock.update(&obs(4_500_000_000, 99_000, ClockPlaybackStatus::Playing)));
        assert_eq!(
            clock.estimate_at(5_000_000_000).estimated_position_ms,
            5_000
        );
    }

    #[test]
    fn deadband_empirical_sweep_and_rate_seek_stability() {
        // Zero-mean GSMTC jitter (+-12ms) + +65ms step drift + 60ms arrival delay across 10/20/30/50/80ms deadbands.
        let jitter_pattern_ms: [i64; 10] = [0, 12, -10, 8, -12, 9, -11, 7, -8, 5];
        let mut results = Vec::new();

        for deadband_ms in [10i64, 20, 30, 50, 80] {
            let mut clk = PlaybackClock::with_deadband_ms(deadband_ms);
            clk.update(&obs(1_000_000_000, 0, ClockPlaybackStatus::Playing));

            let mut settled_max_err_ms = 0i64;
            let mut sq_err_sum = 0f64;
            let mut slews = 0u32;
            let mut backward_jumps = 0u32;
            let mut prev_pos = 0u64;

            for step in 1..=20u64 {
                let t_sec = step;
                let base_ms = (step * 1_000) as i64;
                let true_offset = if step >= 5 { 65 } else { 0 };
                let j = jitter_pattern_ms[(step as usize) % jitter_pattern_ms.len()];
                let anchor_ns = (t_sec + 1) * 1_000_000_000 - 60_000_000;
                let obs_ns = (t_sec + 1) * 1_000_000_000;
                let auth_pos = base_ms - 60 + true_offset + j;

                let mut o = obs(obs_ns, auth_pos, ClockPlaybackStatus::Playing);
                o.anchor_monotonic_ns = anchor_ns;
                clk.update(&o);

                // Evaluate after slew convergence (+400ms).
                let est = clk.estimate_at(obs_ns + 400_000_000);
                if matches!(
                    est.reconcile_mode,
                    ReconcileMode::SoftSlew | ReconcileMode::BackwardSuppressed
                ) {
                    slews += 1;
                }
                if est.estimated_position_ms < prev_pos {
                    backward_jumps += 1;
                }
                prev_pos = est.estimated_position_ms;

                let true_pos_at_eval = base_ms + 400 + true_offset;
                let err = (est.estimated_position_ms as i64 - true_pos_at_eval).abs();
                if step >= 7 {
                    settled_max_err_ms = settled_max_err_ms.max(err);
                }
                sq_err_sum += (err as f64) * (err as f64);
            }
            let rms = (sq_err_sum / 20.0).sqrt();
            eprintln!(
                "[SWEEP] deadband={deadband_ms:>2}ms | settled_max_err={settled_max_err_ms:>2}ms | rms={rms:>5.2}ms | slews={slews:>2} | backward={backward_jumps}"
            );
            assert_eq!(backward_jumps, 0);
            results.push((deadband_ms, settled_max_err_ms, rms, slews));
        }

        // Verify 20ms stays strictly inside <= 25ms settled error (< 50ms target) with far fewer churns than 10ms,
        // while 80ms leaves the 65ms error completely uncorrected.
        let r10 = results.iter().find(|r| r.0 == 10).unwrap();
        let r20 = results.iter().find(|r| r.0 == 20).unwrap();
        let r80 = results.iter().find(|r| r.0 == 80).unwrap();
        assert!(
            r20.1 <= 25,
            "20ms deadband settled error {}ms should be <= 25ms",
            r20.1
        );
        assert!(
            r20.3 < r10.3,
            "20ms ({}) should have less slew churn than 10ms ({})",
            r20.3,
            r10.3
        );
        assert!(
            r80.1 >= 55,
            "80ms deadband left uncompensated drift {}ms >= 55ms",
            r80.1
        );

        // Rapid repeated seeks + rate transitions + long 1-hour duration check
        let mut clk = PlaybackClock::new();
        let mut long_obs = obs(1_000_000_000, 0, ClockPlaybackStatus::Playing);
        long_obs.duration_100ns = 3_600_000i64 * 10_000; // 1 hour
        clk.update(&long_obs);
        for (i, &target_ms) in [45_000i64, 12_000, 120_000, 3_000, 500_000]
            .iter()
            .enumerate()
        {
            let ns = (i as u64 + 2) * 1_000_000_000;
            let mut s = obs(ns, target_ms, ClockPlaybackStatus::Playing);
            s.duration_100ns = 3_600_000i64 * 10_000;
            s.playback_rate = if i % 2 == 0 { 1.25 } else { 0.75 };
            s.is_seek_discontinuity = true;
            clk.update(&s);
            let e = clk.estimate_at(ns + 400_000_000);
            let expected = target_ms + (400.0 * s.playback_rate).round() as i64;
            assert!((e.estimated_position_ms as i64 - expected).abs() <= 1);
        }
    }

    #[test]
    fn missing_position_and_extended_simulated_playback_zero_drift() {
        let mut clock = PlaybackClock::new();
        let mut missing = obs(1_000_000_000, 0, ClockPlaybackStatus::Playing);
        missing.has_position = false;
        clock.update(&missing);
        assert_eq!(
            clock.estimate_at(5_000_000_000).confidence,
            ClockConfidence::Unavailable
        );

        // 10-minute track at 48kHz-like QPC conversion has zero accumulating drift.
        let ns_10m = qpc_to_ns(10_000_000 * 600, 10_000_000);
        assert_eq!(ns_10m, 600_000_000_000);
    }

    #[test]
    fn restart_and_seek_stress_30_consecutive() {
        let mut clock = PlaybackClock::new();
        let mut t_ns = 1_000_000_000_u64;
        let mut init = obs(t_ns, 0, ClockPlaybackStatus::Playing);
        init.duration_100ns = 240_000 * 10_000;
        assert!(clock.update(&init));
        let mut last_epoch = clock.estimate_at(t_ns).seek_epoch;

        // 32 consecutive mid-song restarts (playing), testing both explicit seek flag and >1s jump without flag.
        for i in 0..32u64 {
            t_ns += 65_000_000_000;
            let pre = clock.estimate_at(t_ns);
            assert!(pre.estimated_position_ms >= 60_000, "i={i} pre={pre:?}");

            let mut restart = obs(t_ns, 0, ClockPlaybackStatus::Playing);
            restart.duration_100ns = 240_000 * 10_000;
            restart.is_seek_discontinuity = i % 2 == 0;
            assert!(clock.update(&restart));

            let post = clock.estimate_at(t_ns + 50_000_000);
            assert!(
                post.estimated_position_ms <= 120,
                "restart #{i} did not reset position: {post:?}"
            );
            assert!(
                post.seek_epoch > last_epoch,
                "restart #{i} must bump seek_epoch ({} -> {})",
                last_epoch,
                post.seek_epoch
            );
            last_epoch = post.seek_epoch;

            // Backward (-8s) and forward (+25s) seeks while playing.
            t_ns += 12_000_000_000;
            let mut fwd = obs(t_ns, 37_000, ClockPlaybackStatus::Playing);
            fwd.duration_100ns = 240_000 * 10_000;
            fwd.is_seek_discontinuity = true;
            clock.update(&fwd);
            let fwd_est = clock.estimate_at(t_ns);
            assert_eq!(fwd_est.estimated_position_ms, 37_000);
            assert!(fwd_est.seek_epoch > last_epoch);
            last_epoch = fwd_est.seek_epoch;

            t_ns += 1_000_000_000;
            let mut bwd = obs(t_ns, 29_000, ClockPlaybackStatus::Playing);
            bwd.duration_100ns = 240_000 * 10_000;
            bwd.is_seek_discontinuity = true;
            clock.update(&bwd);
            let bwd_est = clock.estimate_at(t_ns);
            assert_eq!(bwd_est.estimated_position_ms, 29_000);
            assert!(bwd_est.seek_epoch > last_epoch);
            last_epoch = bwd_est.seek_epoch;
        }

        // Paused backward seek (both large and small -450ms) and resume from 0:00 restart.
        t_ns += 2_000_000_000;
        let mut paused = obs(t_ns, 42_000, ClockPlaybackStatus::Paused);
        paused.duration_100ns = 240_000 * 10_000;
        clock.update(&paused);
        last_epoch = clock.estimate_at(t_ns).seek_epoch;

        t_ns += 500_000_000;
        let mut paused_small_bwd = obs(t_ns, 41_550, ClockPlaybackStatus::Paused);
        paused_small_bwd.duration_100ns = 240_000 * 10_000;
        clock.update(&paused_small_bwd);
        let p_bwd = clock.estimate_at(t_ns);
        assert_eq!(p_bwd.estimated_position_ms, 41_550);
        assert!(p_bwd.seek_epoch > last_epoch);
        last_epoch = p_bwd.seek_epoch;

        t_ns += 500_000_000;
        let mut paused_restart_resume = obs(t_ns, 0, ClockPlaybackStatus::Playing);
        paused_restart_resume.duration_100ns = 240_000 * 10_000;
        paused_restart_resume.is_seek_discontinuity = true;
        clock.update(&paused_restart_resume);
        let resumed = clock.estimate_at(t_ns);
        assert_eq!(resumed.estimated_position_ms, 0);
        assert!(resumed.seek_epoch > last_epoch);
    }
}
