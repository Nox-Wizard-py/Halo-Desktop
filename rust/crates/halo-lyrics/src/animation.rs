//! Renderer-independent animation mathematics for Halo Desktop Stage 2 (Spectrum).
//!
//! Covers bounded delta time, normalized easing, frame-rate-independent damped springs,
//! angle/transform interpolation, deterministic seek/track resets, and sanitized WASAPI
//! beat modulation (strictly preserving Genesis `phase` perimeter semantics).

use crate::overlay::AudioBeatSnapshot;

/// Maximum animation integration step per frame (prevents spring instability after stalls).
pub const MAX_ANIM_DT_SEC: f32 = 0.05;

/// Default playback discontinuity jump threshold triggering immediate cue snap/flush.
pub const DEFAULT_SEEK_SNAP_MS: u64 = 600;

/// Sanitizes an arbitrary QPC frame interval into `[0.0, MAX_ANIM_DT_SEC]` seconds.
#[inline]
pub fn clamp_dt(dt_sec: f32) -> f32 {
    if !dt_sec.is_finite() || dt_sec <= 0.0 {
        0.0
    } else {
        dt_sec.min(MAX_ANIM_DT_SEC)
    }
}

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    if !t.is_finite() {
        return a;
    }
    a + (b - a) * t
}

#[inline]
pub fn smoothstep(edge0: f32, edge1: f32, x: f32) -> f32 {
    if !x.is_finite() || (edge1 - edge0).abs() <= f32::EPSILON {
        return if x >= edge1 { 1.0 } else { 0.0 };
    }
    let t = ((x - edge0) / (edge1 - edge0)).clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub fn ease_in_quad(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    c * c
}

#[inline]
pub fn ease_out_quad(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    let inv = 1.0 - c;
    1.0 - inv * inv
}

#[inline]
pub fn ease_in_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    c * c * c
}

#[inline]
pub fn ease_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    let inv = 1.0 - c;
    1.0 - inv * inv * inv
}

#[inline]
pub fn ease_in_out_cubic(t: f32) -> f32 {
    let c = t.clamp(0.0, 1.0);
    if c < 0.5 {
        4.0 * c * c * c
    } else {
        1.0 - (-2.0 * c + 2.0).powi(3) * 0.5
    }
}

/// Frame-rate-independent exponential smoothing toward `target` with time constant `tau_sec`.
#[inline]
pub fn exp_damp(current: f32, target: f32, tau_sec: f32, dt_sec: f32) -> f32 {
    let dt = clamp_dt(dt_sec);
    if dt <= 0.0 {
        return current;
    }
    if !tau_sec.is_finite() || tau_sec <= 0.0 {
        return target;
    }
    let alpha = 1.0 - (-dt / tau_sec).exp();
    current + (target - current) * alpha
}

/// Shortest-arc angular interpolation in radians.
#[inline]
pub fn lerp_angle_rad(a: f32, b: f32, t: f32) -> f32 {
    if !a.is_finite() || !b.is_finite() || !t.is_finite() {
        return a;
    }
    let tau = std::f32::consts::TAU;
    let diff = (b - a).rem_euclid(tau);
    let signed_diff = if diff > std::f32::consts::PI {
        diff - tau
    } else {
        diff
    };
    a + signed_diff * t.clamp(0.0, 1.0)
}

/// Position, scale, rotation, and opacity state for reusable 2D element animation.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Transform2D {
    pub x: f32,
    pub y: f32,
    pub scale: f32,
    pub rotation_rad: f32,
    pub opacity: f32,
}

impl Default for Transform2D {
    fn default() -> Self {
        Self {
            x: 0.0,
            y: 0.0,
            scale: 1.0,
            rotation_rad: 0.0,
            opacity: 1.0,
        }
    }
}

impl Transform2D {
    pub fn interpolate(self, other: Self, t: f32) -> Self {
        let u = t.clamp(0.0, 1.0);
        Self {
            x: lerp(self.x, other.x, u),
            y: lerp(self.y, other.y, u),
            scale: lerp(self.scale, other.scale, u),
            rotation_rad: lerp_angle_rad(self.rotation_rad, other.rotation_rad, u),
            opacity: lerp(self.opacity, other.opacity, u).clamp(0.0, 1.0),
        }
    }
}

/// Second-order damped harmonic oscillator integrated cleanly with bounded sub-steps.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SpringState {
    pub value: f32,
    pub velocity: f32,
}

impl SpringState {
    pub const fn new(value: f32) -> Self {
        Self {
            value,
            velocity: 0.0,
        }
    }

    pub fn snap(&mut self, value: f32) {
        self.value = if value.is_finite() { value } else { 0.0 };
        self.velocity = 0.0;
    }

    pub fn is_settled(&self, target: f32, value_eps: f32, vel_eps: f32) -> bool {
        (self.value - target).abs() <= value_eps && self.velocity.abs() <= vel_eps
    }

    /// Advances the spring toward `target` using the exact closed-form damped harmonic solution
    /// over clamped `dt` (`<= 0.05 s`), guaranteeing refresh-rate invariance across 30–240+ Hz.
    pub fn step(&mut self, target: f32, omega_rad: f32, zeta: f32, dt_sec: f32) -> f32 {
        if !target.is_finite() {
            return self.value;
        }
        let dt = clamp_dt(dt_sec);
        if dt <= 0.0 {
            return self.value;
        }
        let omega = omega_rad.max(0.0);
        let z = zeta.max(0.0);
        if omega <= f32::EPSILON {
            self.snap(target);
            return self.value;
        }

        let y0 = self.value - target;
        let v0 = self.velocity;

        let (y1, v1) = if z < 1.0 - 1e-4 {
            let wd = omega * (1.0 - z * z).sqrt();
            let decay = (-z * omega * dt).exp();
            let b = (v0 + z * omega * y0) / wd;
            let (s, c) = (wd * dt).sin_cos();
            let y = decay * (y0 * c + b * s);
            let v = decay * ((b * wd - y0 * z * omega) * c - (y0 * wd + b * z * omega) * s);
            (y, v)
        } else if (z - 1.0).abs() <= 1e-4 {
            let decay = (-omega * dt).exp();
            let b = v0 + omega * y0;
            let y = decay * (y0 + b * dt);
            let v = decay * (v0 - omega * b * dt);
            (y, v)
        } else {
            let sq = (z * z - 1.0).sqrt();
            let r1 = -omega * (z - sq);
            let r2 = -omega * (z + sq);
            let c2 = (v0 - r1 * y0) / (r2 - r1);
            let c1 = y0 - c2;
            let e1 = (r1 * dt).exp();
            let e2 = (r2 * dt).exp();
            (c1 * e1 + c2 * e2, c1 * r1 * e1 + c2 * r2 * e2)
        };

        self.value = target + y1;
        self.velocity = v1;
        self.value
    }
}

/// Sanitized audio-reactive modulation derived strictly from WASAPI signals (no synthetic beat).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioModulation {
    pub active: bool,
    pub energy: f32,
    pub bloom: f32,
    pub beat_pulse: f32,
    pub bpm: f32,
}

impl AudioModulation {
    /// Extracts bounded modulation values when `beat.is_playing` is true; ignores perimeter `phase`.
    pub fn from_beat(beat: &AudioBeatSnapshot) -> Self {
        if !beat.is_playing {
            return Self {
                active: false,
                energy: 0.0,
                bloom: 0.0,
                beat_pulse: 0.0,
                bpm: 120.0,
            };
        }
        Self {
            active: true,
            energy: if beat.energy.is_finite() {
                beat.energy.clamp(0.0, 1.0)
            } else {
                0.0
            },
            bloom: if beat.bloom.is_finite() {
                beat.bloom.clamp(0.0, 1.0)
            } else {
                0.0
            },
            beat_pulse: if beat.beat_pulse.is_finite() {
                beat.beat_pulse.clamp(0.0, 1.0)
            } else {
                0.0
            },
            bpm: if beat.bpm.is_finite() && beat.bpm > 0.0 {
                beat.bpm.clamp(30.0, 240.0)
            } else {
                120.0
            },
        }
    }
}

/// Deterministic timeline transition classification for future Stage 3/4 animation state stores.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MotionTransition {
    Steady,
    TrackReset,
    SeekSnap,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct FrameMotionTracker {
    initialized: bool,
    track_generation: u64,
    last_position_ms: u64,
}

impl FrameMotionTracker {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn classify(
        &mut self,
        track_generation: u64,
        position_ms: u64,
        explicit_seek: bool,
    ) -> MotionTransition {
        if !self.initialized || self.track_generation != track_generation {
            self.initialized = true;
            self.track_generation = track_generation;
            self.last_position_ms = position_ms;
            return MotionTransition::TrackReset;
        }
        let delta = position_ms.abs_diff(self.last_position_ms);
        self.last_position_ms = position_ms;
        if explicit_seek || delta > DEFAULT_SEEK_SNAP_MS {
            MotionTransition::SeekSnap
        } else {
            MotionTransition::Steady
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spring_consistency_across_30_to_240_hz_and_hitch_resilience() {
        let simulate_ticks = |hz: u32, ticks: u32| -> f32 {
            let mut s = SpringState::new(-28.0);
            let dt = 1.0 / hz as f32;
            for _ in 0..ticks {
                s.step(0.0, 22.0, 0.72, dt);
            }
            s.value
        };

        // At exact t = 1/6s (5, 10, 20, 24, 40 frames), closed-form integration is rate-invariant.
        let v30 = simulate_ticks(30, 5);
        let v60 = simulate_ticks(60, 10);
        let v120 = simulate_ticks(120, 20);
        let v144 = simulate_ticks(144, 24);
        let v240 = simulate_ticks(240, 40);

        assert!((v30 - v240).abs() < 1e-3, "v30={v30} vs v240={v240}");
        assert!((v60 - v240).abs() < 1e-3, "v60={v60} vs v240={v240}");
        assert!((v120 - v240).abs() < 1e-3, "v120={v120} vs v240={v240}");
        assert!((v144 - v240).abs() < 1e-3, "v144={v144} vs v240={v240}");

        // Settling after 1.0s
        let final_240 = simulate_ticks(240, 240);
        assert!(final_240.abs() < 0.05);

        // Long hitch (2.5s single stall + NaN + negative dt) must never explode.
        let mut s_hitch = SpringState::new(-28.0);
        assert_eq!(s_hitch.step(0.0, 22.0, 0.72, f32::NAN), -28.0);
        assert_eq!(s_hitch.step(0.0, 22.0, 0.72, -0.2), -28.0);
        let after_stall = s_hitch.step(0.0, 22.0, 0.72, 2.5);
        assert!(after_stall.is_finite() && after_stall.abs() <= 28.0);
    }

    #[test]
    fn exp_damp_curves_angles_and_tracker_reset_behave_deterministically() {
        // Exp damping equivalence: two 120Hz half-steps equal one 60Hz step.
        let a_60 = exp_damp(0.0, 100.0, 0.12, 1.0 / 60.0);
        let a_120 = exp_damp(
            exp_damp(0.0, 100.0, 0.12, 1.0 / 120.0),
            100.0,
            0.12,
            1.0 / 120.0,
        );
        assert!((a_60 - a_120).abs() < 1e-4);

        assert_eq!(smoothstep(0.0, 1.0, 0.5), 0.5);
        assert_eq!(ease_out_cubic(1.0), 1.0);
        assert_eq!(ease_in_quad(0.5), 0.25);

        // Shortest-arc angle interpolation across pi wrap.
        let mid = lerp_angle_rad(3.0, -3.0, 0.5);
        assert!(mid.abs() > 3.0);

        let mut tracker = FrameMotionTracker::default();
        assert_eq!(tracker.classify(1, 0, false), MotionTransition::TrackReset);
        assert_eq!(tracker.classify(1, 16, false), MotionTransition::Steady);
        assert_eq!(tracker.classify(1, 5000, false), MotionTransition::SeekSnap);
        assert_eq!(
            tracker.classify(2, 5000, false),
            MotionTransition::TrackReset
        );
    }

    #[test]
    fn audio_modulation_zeros_when_paused_and_never_uses_phase_as_beat() {
        let mut paused = AudioBeatSnapshot {
            track_generation: 5,
            phase: 99.0,
            bloom: 0.9,
            energy: 0.8,
            beat_pulse: 0.7,
            bpm: 128.0,
            is_playing: false,
        };
        let m_paused = AudioModulation::from_beat(&paused);
        assert!(!m_paused.active);
        assert_eq!(m_paused.energy, 0.0);
        assert_eq!(m_paused.beat_pulse, 0.0);

        paused.is_playing = true;
        let m_playing = AudioModulation::from_beat(&paused);
        assert!(m_playing.active);
        assert!((m_playing.energy - 0.8).abs() < 1e-6);
        assert!((m_playing.beat_pulse - 0.7).abs() < 1e-6);
    }
}
