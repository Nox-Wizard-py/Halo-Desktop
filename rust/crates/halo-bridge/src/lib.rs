//! Halo Desktop C ABI FFI bridge (`halo-bridge`).
//!
//! Phase 2A — Nexus + Phase 2B — Resonance:
//! Provides an explicitly versioned, panic-contained, thread-safe C ABI boundary between the
//! C++20 host application and the native Rust `halo-lyrics` retrieval, clock, and sync engine.

use std::collections::HashMap;
use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use halo_lyrics::cache::LyricsCache;
use halo_lyrics::clock::{
    ClockConfidence, ClockPlaybackStatus, PlaybackClock, PlaybackObservation, monotonic_now_ns,
};
use halo_lyrics::coordinator::{
    OverlayCoordinator, OverlayMailbox, SyncEvalResult, SyncQueryFn, TrackHeaderInfo,
};
use halo_lyrics::gpu_resources::{
    ArtworkPixelFormat, ArtworkSubmission, MAX_ARTWORK_DIM, MAX_ARTWORK_TEXTURE_BYTES,
    checked_bgra_byte_len,
};
use halo_lyrics::matching::{TrackQuery, is_better_document};
use halo_lyrics::model::{LyricsDocument, SyncQuality};
use halo_lyrics::overlay::{
    AudioBeatSnapshot as OverlayAudioBeatSnapshot, GpuFaultInjection, LyricsRenderStyle,
    OverlayDiagnosticsSnapshot, OverlaySourceState,
};
use halo_lyrics::parser::{parse_lrc, parse_plain_text, parse_ttml};
use halo_lyrics::provider::adapters::LastWaveProvider;
use halo_lyrics::provider::orchestrator::{
    FetchEvent, LyricsOrchestrator, OrchestratorConfig, OrchestratorStats, RequestOutcome,
};
use halo_lyrics::provider::{
    ProviderError, ProviderId, build_default_http_client, default_providers,
};
use halo_lyrics::style_renderer::MirageStyleSelection;
use halo_lyrics::sync::SyncEngine;
use tokio::sync::watch;

/// ABI major version (incremented on breaking layout or signature changes).
pub const HALO_BRIDGE_ABI_VERSION_MAJOR: u32 = 1;
/// ABI minor version (incremented on backwards-compatible additions).
pub const HALO_BRIDGE_ABI_VERSION_MINOR: u32 = 8;
/// Packed ABI version: `(MAJOR << 16) | MINOR`.
pub const HALO_BRIDGE_ABI_VERSION: u32 =
    (HALO_BRIDGE_ABI_VERSION_MAJOR << 16) | HALO_BRIDGE_ABI_VERSION_MINOR;

/// Upper bound on borrowed UTF-8 strings accepted across FFI (64 KiB; 2 MiB for synthetic fixtures).
const MAX_FFI_STRING_BYTES: usize = 64 * 1024;
const MAX_SYNTHETIC_BYTES: usize = 2 * 1024 * 1024;
/// Upper sanity bound on playback rate.
const MAX_PLAYBACK_RATE: f64 = 16.0;

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaloBridgeStatus {
    Ok = 0,
    NullPointer = 1,
    InvalidArgument = 2,
    InvalidUtf8 = 3,
    NotInitialized = 4,
    AbiMismatch = 5,
    StaleSnapshot = 6,
    Panic = 7,
    Poisoned = 8,
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HaloPlaybackStatus {
    Unknown = 0,
    Closed = 1,
    Opened = 2,
    Changing = 3,
    Stopped = 4,
    Playing = 5,
    Paused = 6,
}

impl HaloPlaybackStatus {
    fn from_raw(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Unknown),
            1 => Some(Self::Closed),
            2 => Some(Self::Opened),
            3 => Some(Self::Changing),
            4 => Some(Self::Stopped),
            5 => Some(Self::Playing),
            6 => Some(Self::Paused),
            _ => None,
        }
    }

    fn to_clock_status(self) -> ClockPlaybackStatus {
        match self {
            Self::Unknown => ClockPlaybackStatus::Unknown,
            Self::Closed => ClockPlaybackStatus::Closed,
            Self::Opened => ClockPlaybackStatus::Opened,
            Self::Changing => ClockPlaybackStatus::Changing,
            Self::Stopped => ClockPlaybackStatus::Stopped,
            Self::Playing => ClockPlaybackStatus::Playing,
            Self::Paused => ClockPlaybackStatus::Paused,
        }
    }
}

#[repr(i32)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum HaloLyricsStatus {
    #[default]
    Idle = 0,
    Loading = 1,
    Ready = 2,
    Instrumental = 3,
    NotFound = 4,
    OfflineMiss = 5,
    Cancelled = 6,
    Error = 7,
}

pub const HALO_VALID_SESSION_ID: u32 = 1 << 0;
pub const HALO_VALID_TITLE: u32 = 1 << 1;
pub const HALO_VALID_ARTIST: u32 = 1 << 2;
pub const HALO_VALID_ALBUM: u32 = 1 << 3;
pub const HALO_VALID_DURATION: u32 = 1 << 4;
pub const HALO_VALID_POSITION: u32 = 1 << 5;
pub const HALO_VALID_PLAYBACK_RATE: u32 = 1 << 6;
pub const HALO_VALID_STATUS: u32 = 1 << 7;
pub const HALO_VALID_CAN_SEEK: u32 = 1 << 8;
const ALL_VALID_MASK: u32 = (1 << 9) - 1;

pub const HALO_EVENT_NONE: u32 = 0;
pub const HALO_EVENT_SESSION_CHANGED: u32 = 1 << 0;
pub const HALO_EVENT_TRACK_CHANGED: u32 = 1 << 1;
pub const HALO_EVENT_PLAY_STATE_CHANGED: u32 = 1 << 2;
pub const HALO_EVENT_SEEK_DISCONTINUITY: u32 = 1 << 3;
pub const HALO_EVENT_POSITION_UPDATE: u32 = 1 << 4;
pub const HALO_EVENT_SESSION_CLEARED: u32 = 1 << 5;
const ALL_EVENT_MASK: u32 = (1 << 6) - 1;

/// Borrowed UTF-8 byte slice across the C ABI.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloUtf8Slice {
    pub ptr: *const u8,
    pub len: usize,
}

impl Default for HaloUtf8Slice {
    fn default() -> Self {
        Self {
            ptr: std::ptr::null(),
            len: 0,
        }
    }
}

/// Authoritative playback snapshot transmitted synchronously from C++.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloPlaybackSnapshot {
    pub struct_size: u32,
    pub validity_flags: u32,
    pub event_flags: u32,
    pub playback_status: i32,
    pub snapshot_seq: u64,
    pub track_generation: u64,
    pub observed_monotonic_ns: u64,
    pub position_anchor_monotonic_ns: u64,
    pub duration_100ns: i64,
    pub position_100ns: i64,
    pub playback_rate: f64,
    pub session_id: HaloUtf8Slice,
    pub title: HaloUtf8Slice,
    pub artist: HaloUtf8Slice,
    pub album: HaloUtf8Slice,
}

/// Fixed-size diagnostic readout copied into caller-owned memory.
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloBridgeDiagnostics {
    pub struct_size: u32,
    pub abi_version: u32,
    pub initialized: u8,
    pub has_snapshot: u8,
    pub reserved: [u8; 2],
    pub playback_status: i32,
    pub validity_flags: u32,
    pub event_flags: u32,
    pub init_epoch: u64,
    pub snapshots_accepted: u64,
    pub snapshots_rejected_stale: u64,
    pub snapshots_rejected_invalid: u64,
    pub track_change_count: u64,
    pub session_change_count: u64,
    pub seek_discontinuity_count: u64,
    pub last_snapshot_seq: u64,
    pub last_track_generation: u64,
    pub last_observed_monotonic_ns: u64,
    pub last_position_anchor_monotonic_ns: u64,
    pub last_duration_100ns: i64,
    pub last_position_100ns: i64,
    pub last_playback_rate: f64,
}

impl HaloBridgeDiagnostics {
    fn empty() -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            abi_version: HALO_BRIDGE_ABI_VERSION,
            initialized: 0,
            has_snapshot: 0,
            reserved: [0; 2],
            playback_status: HaloPlaybackStatus::Unknown as i32,
            validity_flags: 0,
            event_flags: 0,
            init_epoch: 0,
            snapshots_accepted: 0,
            snapshots_rejected_stale: 0,
            snapshots_rejected_invalid: 0,
            track_change_count: 0,
            session_change_count: 0,
            seek_discontinuity_count: 0,
            last_snapshot_seq: 0,
            last_track_generation: 0,
            last_observed_monotonic_ns: 0,
            last_position_anchor_monotonic_ns: 0,
            last_duration_100ns: 0,
            last_position_100ns: 0,
            last_playback_rate: 1.0,
        }
    }
}

/// Fixed-size Phase 2B clock + lyrics synchronization state readout (160 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloLyricsState {
    pub struct_size: u32,
    pub lyrics_status: i32,
    pub sync_quality: i32,
    pub timing_provenance: i32,
    pub clock_confidence: i32,
    pub reconcile_mode: i32,
    pub is_advancing: u8,
    pub in_instrumental: u8,
    pub cache_hit: u8,
    pub offline_mode: u8,
    pub match_confidence: f32,
    pub primary_line_progress: f32,
    pub active_token_progress: f32,
    pub primary_line_index: i32,
    pub previous_line_index: i32,
    pub next_line_index: i32,
    pub active_token_index: i32,
    pub line_count: u32,
    pub active_line_count: u32,
    pub track_generation: u64,
    pub estimated_position_ms: u64,
    pub effective_position_ms: u64,
    pub authoritative_position_ms: u64,
    pub snapshot_age_ms: u64,
    pub clock_correction_ms: i64,
    pub global_offset_ms: i64,
    pub requests_started: u64,
    pub requests_cancelled: u64,
    pub stale_results_discarded: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
}

/// C ABI audio-reactivity snapshot mirroring `lumn::audio::AudioRenderState` (32 bytes).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloAudioBeatSnapshot {
    pub struct_size: u32,
    pub phase: f32,
    pub bloom: f32,
    pub energy: f32,
    pub beat_pulse: f32,
    pub bpm: f32,
    pub is_playing: u8,
    pub reserved: [u8; 7],
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct AudioBeatState {
    phase: f32,
    bloom: f32,
    energy: f32,
    beat_pulse: f32,
    bpm: f32,
    is_playing: bool,
}

impl Default for AudioBeatState {
    fn default() -> Self {
        Self {
            phase: 0.0,
            bloom: 0.0,
            energy: 0.0,
            beat_pulse: 0.0,
            bpm: 120.0,
            is_playing: false,
        }
    }
}

impl AudioBeatState {
    fn from_ffi(raw: &HaloAudioBeatSnapshot) -> Option<Self> {
        if !raw.phase.is_finite()
            || !raw.bloom.is_finite()
            || !raw.energy.is_finite()
            || !raw.beat_pulse.is_finite()
            || !raw.bpm.is_finite()
        {
            return None;
        }
        Some(Self {
            phase: raw.phase.max(0.0),
            bloom: raw.bloom.clamp(0.0, 1.0),
            energy: raw.energy.clamp(0.0, 1.0),
            beat_pulse: raw.beat_pulse.clamp(0.0, 1.0),
            bpm: if raw.bpm > 0.0 {
                raw.bpm.clamp(30.0, 240.0)
            } else {
                120.0
            },
            is_playing: raw.is_playing != 0,
        })
    }

    fn to_overlay_snapshot(self, track_generation: u64) -> OverlayAudioBeatSnapshot {
        OverlayAudioBeatSnapshot {
            track_generation,
            phase: self.phase,
            bloom: self.bloom,
            energy: self.energy,
            beat_pulse: self.beat_pulse,
            bpm: self.bpm,
            is_playing: self.is_playing,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloOverlayDiagnostics {
    pub struct_size: u32,
    pub active_backend: i32,
    pub presentation_state: i32,
    pub fallback_reason: i32,
    pub is_visible: u8,
    pub is_click_through_verified: u8,
    pub is_capture_allowed: u8,
    pub force_classic_fallback: u8,
    pub last_fault_injection: u32,
    pub overlay_thread_id: u64,
    pub hwnd_owner_thread_id: u64,
    pub frame_count: u64,
    pub present_count: u64,
    pub last_cpu_render_us: u64,
    pub last_present_wait_us: u64,
    pub min_frame_interval_us: u64,
    pub max_frame_interval_us: u64,
    pub avg_frame_interval_us: u64,
    pub mailbox_updates: u64,
    pub mailbox_coalesced: u64,
    pub hidden_wakeups: u64,
    pub hidden_audio_suppressed: u64,
    pub stale_audio_rejected: u64,
    pub device_recovery_attempts: u64,
    pub dpi_change_count: u64,
    pub gpu_cache_bytes: u64,
    pub swapchain_estimated_bytes: u64,
    pub shutdown_duration_us: u64,
}

impl HaloOverlayDiagnostics {
    fn from_snapshot(s: &OverlayDiagnosticsSnapshot) -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            active_backend: s.active_backend as i32,
            presentation_state: s.presentation_state as i32,
            fallback_reason: s.fallback_reason as i32,
            is_visible: u8::from(s.is_visible),
            is_click_through_verified: u8::from(s.is_click_through_verified),
            is_capture_allowed: u8::from(s.is_capture_allowed),
            force_classic_fallback: u8::from(s.force_classic_fallback),
            last_fault_injection: 0,
            overlay_thread_id: s.overlay_thread_id,
            hwnd_owner_thread_id: s.hwnd_owner_thread_id,
            frame_count: s.frame_count,
            present_count: s.present_count,
            last_cpu_render_us: s.last_cpu_render_us,
            last_present_wait_us: s.last_present_wait_us,
            min_frame_interval_us: s.min_frame_interval_us,
            max_frame_interval_us: s.max_frame_interval_us,
            avg_frame_interval_us: s.avg_frame_interval_us,
            mailbox_updates: s.mailbox_updates,
            mailbox_coalesced: s.mailbox_coalesced,
            hidden_wakeups: s.hidden_wakeups,
            hidden_audio_suppressed: s.hidden_audio_suppressed,
            stale_audio_rejected: s.stale_audio_rejected,
            device_recovery_attempts: u64::from(s.device_recovery_attempts),
            dpi_change_count: u64::from(s.dpi_change_count),
            gpu_cache_bytes: s.gpu_cache_bytes,
            swapchain_estimated_bytes: s.swapchain_estimated_bytes,
            shutdown_duration_us: s.last_shutdown_us,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloArtworkSnapshot {
    pub struct_size: u32,
    pub pixel_format: u32,
    pub track_generation: u64,
    pub source_width: u32,
    pub source_height: u32,
    pub decoded_width: u32,
    pub decoded_height: u32,
    pub pixels_ptr: *const u8,
    pub pixels_len: usize,
    pub hot_rgba: [f32; 4],
    pub deep_rgba: [f32; 4],
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HaloSpectrumDiagnostics {
    pub struct_size: u32,
    pub artwork_display_mode: i32,
    pub artwork_width: u32,
    pub artwork_height: u32,
    pub device_generation: u64,
    pub resource_reconstructions: u64,
    pub hidden_evictions: u64,
    pub text_cache_entries: u64,
    pub text_cache_hits: u64,
    pub text_cache_misses: u64,
    pub sprite_atlas_bytes: u64,
    pub word_glow_cache_bytes: u64,
    pub word_glow_evictions: u64,
    pub settled_card_cache_bytes: u64,
    pub settled_card_evictions: u64,
    pub artwork_cache_bytes: u64,
}

impl HaloSpectrumDiagnostics {
    fn from_snapshot(s: &OverlayDiagnosticsSnapshot) -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            artwork_display_mode: s.artwork_display_mode,
            artwork_width: s.artwork_width,
            artwork_height: s.artwork_height,
            device_generation: s.device_generation,
            resource_reconstructions: s.resource_reconstructions,
            hidden_evictions: s.hidden_evictions,
            text_cache_entries: s.text_cache_entries,
            text_cache_hits: s.text_cache_hits,
            text_cache_misses: s.text_cache_misses,
            sprite_atlas_bytes: s.sprite_atlas_bytes,
            word_glow_cache_bytes: s.word_glow_cache_bytes,
            word_glow_evictions: s.word_glow_evictions,
            settled_card_cache_bytes: s.settled_card_cache_bytes,
            settled_card_evictions: s.settled_card_evictions,
            artwork_cache_bytes: s.artwork_cache_bytes,
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
pub struct HaloMirageDiagnostics {
    pub struct_size: u32,
    pub active_mirage_mode: i32,
    pub mirage_frame_count: u64,
    pub cold_cpu_render_us: u64,
    pub warm_cpu_render_us: u64,
    pub warm_cpu_p95_us: u64,
    pub frame_interval_median_us: u64,
    pub frame_interval_p95_us: u64,
    pub frame_interval_p99_us: u64,
    pub missed_60hz_frames: u64,
    pub missed_120hz_frames: u64,
    pub atlas_upload_count: u64,
    pub last_reconstruction_us: u64,
}

impl HaloMirageDiagnostics {
    fn from_snapshot(s: &OverlayDiagnosticsSnapshot) -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            active_mirage_mode: s.active_mirage_mode,
            mirage_frame_count: s.mirage_frame_count,
            cold_cpu_render_us: s.cold_cpu_render_us,
            warm_cpu_render_us: s.warm_cpu_render_us,
            warm_cpu_p95_us: s.warm_cpu_p95_us,
            frame_interval_median_us: s.frame_interval_median_us,
            frame_interval_p95_us: s.frame_interval_p95_us,
            frame_interval_p99_us: s.frame_interval_p99_us,
            missed_60hz_frames: s.missed_60hz_frames,
            missed_120hz_frames: s.missed_120hz_frames,
            atlas_upload_count: s.atlas_upload_count,
            last_reconstruction_us: s.last_reconstruction_us,
        }
    }
}

impl HaloLyricsState {
    fn empty() -> Self {
        Self {
            struct_size: size_of::<Self>() as u32,
            lyrics_status: HaloLyricsStatus::Idle as i32,
            sync_quality: 0,
            timing_provenance: 0,
            clock_confidence: ClockConfidence::Unavailable as i32,
            reconcile_mode: 0,
            is_advancing: 0,
            in_instrumental: 0,
            cache_hit: 0,
            offline_mode: 0,
            match_confidence: 0.0,
            primary_line_progress: 0.0,
            active_token_progress: 0.0,
            primary_line_index: -1,
            previous_line_index: -1,
            next_line_index: -1,
            active_token_index: -1,
            line_count: 0,
            active_line_count: 0,
            track_generation: 0,
            estimated_position_ms: 0,
            effective_position_ms: 0,
            authoritative_position_ms: 0,
            snapshot_age_ms: 0,
            clock_correction_ms: 0,
            global_offset_ms: 0,
            requests_started: 0,
            requests_cancelled: 0,
            stale_results_discarded: 0,
            cache_hits: 0,
            cache_misses: 0,
        }
    }
}

#[derive(Debug)]
struct StoredSnapshot {
    validity_flags: u32,
    event_flags: u32,
    playback_status: HaloPlaybackStatus,
    snapshot_seq: u64,
    track_generation: u64,
    observed_monotonic_ns: u64,
    position_anchor_monotonic_ns: u64,
    duration_100ns: i64,
    position_100ns: i64,
    playback_rate: f64,
    session_id: String,
    title: String,
    artist: String,
    album: String,
}

impl StoredSnapshot {
    fn new() -> Self {
        Self {
            validity_flags: 0,
            event_flags: 0,
            playback_status: HaloPlaybackStatus::Unknown,
            snapshot_seq: 0,
            track_generation: 0,
            observed_monotonic_ns: 0,
            position_anchor_monotonic_ns: 0,
            duration_100ns: 0,
            position_100ns: 0,
            playback_rate: 1.0,
            session_id: String::with_capacity(64),
            title: String::with_capacity(128),
            artist: String::with_capacity(128),
            album: String::with_capacity(128),
        }
    }
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct HaloProviderEntry {
    pub provider_id: [u8; 24],
    pub availability: i32,
    pub sync_quality: i32,
    pub is_active: u8,
    pub is_preferred: u8,
    pub reserved: [u8; 6],
}

const HALO_PROVIDER_IDLE: i32 = 0;
const HALO_PROVIDER_LOADING: i32 = 1;
const HALO_PROVIDER_AVAILABLE: i32 = 2;
const HALO_PROVIDER_INSTRUMENTAL: i32 = 3;
const HALO_PROVIDER_UNAVAILABLE: i32 = 4;

const ROSTER_PROVIDERS: [ProviderId; 6] = [
    ProviderId::LastWave,
    ProviderId::LrcRed,
    ProviderId::LyricsPlus,
    ProviderId::BetterLyrics,
    ProviderId::Lrclib,
    ProviderId::Kugou,
];

fn parse_provider_id(id: &str) -> Option<ProviderId> {
    ROSTER_PROVIDERS.into_iter().find(|p| p.as_str() == id)
}

#[derive(Clone)]
struct ProviderCacheEntry {
    availability: i32,
    sync_quality: i32,
    doc: Option<Arc<LyricsDocument>>,
    from_cache: bool,
}

#[derive(Clone)]
enum LookupKind {
    AutoResolve,
    FetchSingle(ProviderId),
}

#[derive(Clone)]
struct PendingLookup {
    generation: u64,
    query: TrackQuery,
    offline_mode: bool,
    kind: LookupKind,
}

#[derive(Clone)]
struct PendingProbe {
    generation: u64,
    query: TrackQuery,
    skip_ids: Vec<ProviderId>,
    offline_mode: bool,
}

struct WorkerHandle {
    lookup_tx: watch::Sender<Option<PendingLookup>>,
    probe_tx: watch::Sender<Option<PendingProbe>>,
    shutdown_tx: watch::Sender<bool>,
    join_handle: Option<JoinHandle<()>>,
}

impl WorkerHandle {
    fn spawn(
        init_epoch: u64,
        active_generation: Arc<AtomicU64>,
        stats: Arc<OrchestratorStats>,
    ) -> Self {
        let (lookup_tx, mut lookup_rx) = watch::channel::<Option<PendingLookup>>(None);
        let (probe_tx, mut probe_rx) = watch::channel::<Option<PendingProbe>>(None);
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let join_handle = thread::Builder::new()
            .name("halo-lyrics-worker".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };

                rt.block_on(async move {
                    let mut orchestrator: Option<Arc<LyricsOrchestrator>> = None;
                    let mut active_probe: Option<(
                        watch::Sender<bool>,
                        tokio::task::JoinHandle<()>,
                    )> = None;

                    let ensure_orch =
                        |slot: &mut Option<Arc<LyricsOrchestrator>>| -> Arc<LyricsOrchestrator> {
                            slot.get_or_insert_with(|| {
                                let cache = match LyricsCache::default_persistent_path() {
                                    Some(path) => Arc::new(LyricsCache::open(path)),
                                    None => Arc::new(LyricsCache::memory_only()),
                                };
                                let providers = build_default_http_client(Duration::from_secs(6))
                                    .map(default_providers)
                                    .unwrap_or_default();
                                Arc::new(LyricsOrchestrator::new(
                                    providers,
                                    cache,
                                    OrchestratorConfig::default(),
                                ))
                            })
                            .clone()
                        };

                    loop {
                        // Coalesced single-slot watch: shutdown always wins immediately (`biased;`).
                        tokio::select! {
                            biased;
                            _ = shutdown_rx.changed(), if *shutdown_rx.borrow() => {
                                if let Some((tx, h)) = active_probe.take() {
                                    let _ = tx.send(true);
                                    h.abort();
                                }
                                break;
                            }
                            res = probe_rx.changed() => {
                                if res.is_err() {
                                    break;
                                }
                                let Some(probe) = probe_rx.borrow_and_update().clone() else {
                                    continue;
                                };
                                if let Some((tx, h)) = active_probe.take() {
                                    let _ = tx.send(true);
                                    h.abort();
                                }
                                if active_generation.load(Ordering::Acquire) != probe.generation {
                                    continue;
                                }
                                let orch_arc = ensure_orch(&mut orchestrator);
                                let (p_cancel_tx, p_cancel_rx) = watch::channel(false);
                                let active_clone = active_generation.clone();
                                let handle = tokio::spawn(async move {
                                    orch_arc
                                        .probe_providers_for_generation(
                                            probe.query,
                                            probe.skip_ids,
                                            probe.generation,
                                            active_clone,
                                            p_cancel_rx,
                                            probe.offline_mode,
                                            |pid, result| {
                                                apply_provider_result(
                                                    init_epoch,
                                                    probe.generation,
                                                    pid,
                                                    result,
                                                    false,
                                                );
                                            },
                                        )
                                        .await;
                                });
                                active_probe = Some((p_cancel_tx, handle));
                                continue;
                            }
                            res = lookup_rx.changed() => {
                                if res.is_err() {
                                    break;
                                }
                            }
                        }

                        if *shutdown_rx.borrow() {
                            break;
                        }

                        let Some(pending) = lookup_rx.borrow_and_update().clone() else {
                            continue;
                        };
                        if active_generation.load(Ordering::Acquire) != pending.generation {
                            stats.requests_cancelled.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        let orch_arc = ensure_orch(&mut orchestrator);
                        let (req_cancel_tx, req_cancel_rx) = watch::channel(false);
                        let orch_ref: &LyricsOrchestrator = &orch_arc;
                        let active_clone = active_generation.clone();
                        let mut shut_clone = shutdown_rx.clone();
                        let mut lookup_interrupt = lookup_rx.clone();

                        match pending.kind {
                            LookupKind::AutoResolve => {
                                tokio::pin! {
                                    let resolve_fut = orch_ref.resolve_for_generation(
                                        pending.query,
                                        pending.generation,
                                        active_clone,
                                        req_cancel_rx,
                                        pending.offline_mode,
                                        false,
                                        |ev| apply_fetch_event(init_epoch, ev),
                                    );
                                }
                                loop {
                                    tokio::select! {
                                        biased;
                                        _ = shut_clone.changed(), if *shut_clone.borrow() => {
                                            let _ = req_cancel_tx.send(true);
                                            break;
                                        }
                                        _ = &mut resolve_fut => break,
                                        changed = lookup_interrupt.changed() => {
                                            if changed.is_ok() {
                                                let _ = req_cancel_tx.send(true);
                                            }
                                        }
                                    }
                                }
                            }
                            LookupKind::FetchSingle(pid) => {
                                tokio::pin! {
                                    let single_fut = orch_ref.fetch_single_provider(
                                        pid,
                                        &pending.query,
                                        pending.offline_mode,
                                    );
                                }
                                tokio::select! {
                                    biased;
                                    _ = shut_clone.changed(), if *shut_clone.borrow() => {}
                                    res = &mut single_fut => {
                                        apply_provider_result(
                                            init_epoch,
                                            pending.generation,
                                            pid,
                                            res,
                                            true,
                                        );
                                    }
                                    changed = lookup_interrupt.changed() => {
                                        let _ = changed;
                                    }
                                }
                            }
                        }

                        stats.requests_started.store(
                            orch_ref.stats().requests_started.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        stats.requests_cancelled.store(
                            orch_ref.stats().requests_cancelled.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        stats.stale_results_discarded.store(
                            orch_ref
                                .stats()
                                .stale_results_discarded
                                .load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        stats.cache_hits_memory.store(
                            orch_ref.stats().cache_hits_memory.load(Ordering::Relaxed)
                                + orch_ref.stats().cache_hits_disk.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                        stats.cache_misses.store(
                            orch_ref.stats().cache_misses.load(Ordering::Relaxed),
                            Ordering::Relaxed,
                        );
                    }
                });
            })
            .ok();

        Self {
            lookup_tx,
            probe_tx,
            shutdown_tx,
            join_handle,
        }
    }
}

struct BridgeState {
    init_epoch: u64,
    has_snapshot: bool,
    snapshots_accepted: u64,
    snapshots_rejected_stale: u64,
    snapshots_rejected_invalid: u64,
    track_change_count: u64,
    session_change_count: u64,
    seek_discontinuity_count: u64,
    offline_mode: bool,
    preferred_provider: Option<String>,
    last_query: Option<TrackQuery>,
    provider_entries: HashMap<String, ProviderCacheEntry>,
    lyrics_status: HaloLyricsStatus,
    cache_hit: bool,
    active_generation: Arc<AtomicU64>,
    document_generation: u64,
    doc_revision: u64,
    track_header: Option<Arc<TrackHeaderInfo>>,
    latest: StoredSnapshot,
    clock: PlaybackClock,
    sync_engine: SyncEngine,
    mailbox: Arc<OverlayMailbox>,
    overlay: Option<OverlayCoordinator>,
    audio_beat: AudioBeatState,
    stats: Arc<OrchestratorStats>,
    worker: Option<WorkerHandle>,
}

impl BridgeState {
    fn new(init_epoch: u64, overlay: OverlayCoordinator) -> Self {
        let active_generation = Arc::new(AtomicU64::new(0));
        let stats = Arc::new(OrchestratorStats::default());
        let worker = WorkerHandle::spawn(init_epoch, active_generation.clone(), stats.clone());
        let mailbox = overlay.mailbox().clone();
        Self {
            init_epoch,
            has_snapshot: false,
            snapshots_accepted: 0,
            snapshots_rejected_stale: 0,
            snapshots_rejected_invalid: 0,
            track_change_count: 0,
            session_change_count: 0,
            seek_discontinuity_count: 0,
            offline_mode: false,
            preferred_provider: None,
            last_query: None,
            provider_entries: HashMap::new(),
            lyrics_status: HaloLyricsStatus::Idle,
            cache_hit: false,
            active_generation,
            document_generation: 0,
            doc_revision: 0,
            track_header: None,
            latest: StoredSnapshot::new(),
            clock: PlaybackClock::new(),
            sync_engine: SyncEngine::new(),
            mailbox,
            overlay: Some(overlay),
            audio_beat: AudioBeatState::default(),
            stats,
            worker: Some(worker),
        }
    }
}

static INIT_EPOCH_COUNTER: AtomicU64 = AtomicU64::new(0);
static INIT_LIFECYCLE_LOCK: Mutex<()> = Mutex::new(());
static BRIDGE_STATE: Mutex<Option<BridgeState>> = Mutex::new(None);

fn query_overlay_sync_eval(expected_epoch: u64, now_ns: u64) -> SyncEvalResult {
    let (eval, mailbox_opt) = {
        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return SyncEvalResult::default(),
        };
        let Some(state) = guard.as_mut() else {
            return SyncEvalResult::default();
        };
        if state.init_epoch != expected_epoch {
            return SyncEvalResult::default();
        }
        let query_ns = if now_ns == 0 {
            monotonic_now_ns()
        } else {
            now_ns
        };
        let est = state.clock.estimate_at(query_ns);
        let active_gen = state.active_generation.load(Ordering::Acquire);
        let source_state = map_overlay_source_state(state.lyrics_status);
        let (doc, frame) = if state.document_generation == active_gen
            && let Some(doc) = state.sync_engine.document().cloned()
        {
            let frame = state.sync_engine.query(est.estimated_position_ms);
            (Some(doc), Some(frame))
        } else {
            (None, None)
        };
        let effective_ms = frame.as_ref().map_or_else(
            || state.sync_engine.apply_offset(est.estimated_position_ms),
            |f| f.effective_position_ms,
        );
        let eval = SyncEvalResult {
            track_generation: active_gen,
            doc_revision: state.doc_revision,
            seek_epoch: est.seek_epoch,
            effective_offset_ms: state.sync_engine.total_offset_ms(),
            source_state,
            is_advancing: est.is_advancing,
            effective_position_ms: effective_ms,
            playback_rate: state.latest.playback_rate,
            track_meta: state.track_header.clone(),
            doc,
            frame,
            audio_beat: OverlayAudioBeatSnapshot::default(),
        };
        (eval, Some(state.mailbox.clone()))
    };
    let mut out = eval;
    if let Some(mb) = mailbox_opt {
        let beat = mb.current_audio_beat();
        if beat.track_generation == out.track_generation {
            out.audio_beat = beat;
        }
    }
    out
}

fn apply_fetch_event(expected_epoch: u64, event: FetchEvent) {
    let notify_mailbox: (Arc<OverlayMailbox>, u64);
    {
        let Ok(mut guard) = BRIDGE_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.init_epoch != expected_epoch {
            return;
        }

        let current_gen = state.active_generation.load(Ordering::Acquire);
        match event {
            FetchEvent::CacheHit {
                generation,
                doc,
                from_disk: _,
            } => {
                if generation != current_gen {
                    state
                        .stats
                        .stale_results_discarded
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                install_lyrics_document(state, generation, doc, true);
                notify_mailbox = (state.mailbox.clone(), generation);
            }
            FetchEvent::Partial { generation, doc } => {
                if generation != current_gen {
                    state
                        .stats
                        .stale_results_discarded
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                install_lyrics_document(state, generation, doc, false);
                notify_mailbox = (state.mailbox.clone(), generation);
            }
            FetchEvent::Completed {
                generation,
                outcome,
                doc,
                elapsed_ms: _,
            } => {
                if generation != current_gen {
                    state
                        .stats
                        .stale_results_discarded
                        .fetch_add(1, Ordering::Relaxed);
                    return;
                }
                if let Some(d) = doc {
                    let from_cache = matches!(
                        outcome,
                        RequestOutcome::CacheHitMemory | RequestOutcome::CacheHitDisk
                    );
                    install_lyrics_document(state, generation, d, from_cache);
                } else if state.document_generation != generation
                    || !matches!(
                        state.lyrics_status,
                        HaloLyricsStatus::Ready | HaloLyricsStatus::Instrumental
                    )
                {
                    state.cache_hit = false;
                    state.lyrics_status = match outcome {
                        RequestOutcome::OfflineMiss => HaloLyricsStatus::OfflineMiss,
                        RequestOutcome::Cancelled => HaloLyricsStatus::Cancelled,
                        RequestOutcome::TimedOut => HaloLyricsStatus::Error,
                        _ => HaloLyricsStatus::NotFound,
                    };
                }
                notify_mailbox = (state.mailbox.clone(), generation);
            }
        }
    }
    notify_mailbox.0.notify_sync_changed(notify_mailbox.1);
}

fn apply_provider_result(
    expected_epoch: u64,
    generation: u64,
    provider_id: ProviderId,
    result: Result<LyricsDocument, ProviderError>,
    explicit_selection: bool,
) {
    let mut notify_mailbox: Option<(Arc<OverlayMailbox>, u64)> = None;
    {
        let Ok(mut guard) = BRIDGE_STATE.lock() else {
            return;
        };
        let Some(state) = guard.as_mut() else {
            return;
        };
        if state.init_epoch != expected_epoch
            || state.active_generation.load(Ordering::Acquire) != generation
        {
            return;
        }
        let pid_str = provider_id.as_str();
        match result {
            Ok(doc) if !doc.is_empty() => {
                let arc_doc = Arc::new(doc);
                let avail = if arc_doc.instrumental {
                    HALO_PROVIDER_INSTRUMENTAL
                } else {
                    HALO_PROVIDER_AVAILABLE
                };
                state.provider_entries.insert(
                    pid_str.to_owned(),
                    ProviderCacheEntry {
                        availability: avail,
                        sync_quality: arc_doc.sync_quality as i32,
                        doc: Some(arc_doc.clone()),
                        from_cache: false,
                    },
                );
                let should_install = match state.preferred_provider.as_deref() {
                    Some(pref) => pref == pid_str,
                    None => {
                        explicit_selection
                            || state.document_generation != generation
                            || state
                                .sync_engine
                                .document()
                                .is_none_or(|cur| is_better_document(&arc_doc, cur))
                    }
                };
                if should_install {
                    install_lyrics_document(state, generation, arc_doc, false);
                    notify_mailbox = Some((state.mailbox.clone(), generation));
                }
            }
            _ => {
                state.provider_entries.insert(
                    pid_str.to_owned(),
                    ProviderCacheEntry {
                        availability: HALO_PROVIDER_UNAVAILABLE,
                        sync_quality: SyncQuality::None as i32,
                        doc: None,
                        from_cache: false,
                    },
                );
                if explicit_selection && state.preferred_provider.as_deref() == Some(pid_str) {
                    state.document_generation = 0;
                    state.sync_engine.clear();
                    state.cache_hit = false;
                    state.lyrics_status = HaloLyricsStatus::NotFound;
                    notify_mailbox = Some((state.mailbox.clone(), generation));
                }
            }
        }
    }
    if let Some((mb, g)) = notify_mailbox {
        mb.notify_sync_changed(g);
    }
}

fn install_lyrics_document(
    state: &mut BridgeState,
    generation: u64,
    doc: Arc<LyricsDocument>,
    cache_hit: bool,
) {
    let avail = if doc.instrumental {
        HALO_PROVIDER_INSTRUMENTAL
    } else {
        HALO_PROVIDER_AVAILABLE
    };
    state.provider_entries.insert(
        doc.provider_id.clone(),
        ProviderCacheEntry {
            availability: avail,
            sync_quality: doc.sync_quality as i32,
            doc: Some(doc.clone()),
            from_cache: cache_hit,
        },
    );
    if let Some(pref) = state.preferred_provider.as_deref()
        && pref != doc.provider_id
        && state.document_generation == generation
    {
        // Keep the user's explicit provider active when an auto/background result arrives.
        return;
    }
    state.document_generation = generation;
    state.doc_revision = state.doc_revision.saturating_add(1);
    state.cache_hit = cache_hit;
    state.lyrics_status = if doc.instrumental {
        HaloLyricsStatus::Instrumental
    } else {
        HaloLyricsStatus::Ready
    };
    state.sync_engine.set_document(Some(doc));
}

fn ffi_guard<F>(f: F) -> i32
where
    F: FnOnce() -> HaloBridgeStatus,
{
    match catch_unwind(AssertUnwindSafe(f)) {
        Ok(status) => status as i32,
        Err(_) => HaloBridgeStatus::Panic as i32,
    }
}

fn check_abi_compatible(expected_abi_version: u32) -> bool {
    let major = expected_abi_version >> 16;
    let minor = expected_abi_version & 0xFFFF;
    major == HALO_BRIDGE_ABI_VERSION_MAJOR && minor <= HALO_BRIDGE_ABI_VERSION_MINOR
}

unsafe fn read_utf8_slice_bounded<'a>(
    slice: HaloUtf8Slice,
    max_bytes: usize,
) -> Result<&'a str, HaloBridgeStatus> {
    if slice.len == 0 {
        return Ok("");
    }
    if slice.ptr.is_null() {
        return Err(HaloBridgeStatus::NullPointer);
    }
    if slice.len > max_bytes {
        return Err(HaloBridgeStatus::InvalidArgument);
    }
    // SAFETY: Non-null pointer validated, `slice.len <= max_bytes`, valid for synchronous call.
    let bytes = unsafe { std::slice::from_raw_parts(slice.ptr, slice.len) };
    std::str::from_utf8(bytes).map_err(|_| HaloBridgeStatus::InvalidUtf8)
}

unsafe fn write_utf8_output(
    src: &str,
    dst_buf: *mut u8,
    dst_cap: usize,
    out_len: *mut usize,
) -> HaloBridgeStatus {
    let src_bytes = src.as_bytes();
    if !out_len.is_null() {
        // SAFETY: Caller contract guarantees `out_len` is valid and writable when non-null.
        unsafe { *out_len = src_bytes.len() };
    }
    if dst_cap > 0 {
        if dst_buf.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        let copy_len = src_bytes.len().min(dst_cap);
        if copy_len > 0 {
            // SAFETY: Non-null buffer checked and non-overlapping copy of `copy_len` bytes.
            unsafe {
                std::ptr::copy_nonoverlapping(src_bytes.as_ptr(), dst_buf, copy_len);
            }
        }
    }
    HaloBridgeStatus::Ok
}

/// Returns the packed ABI version `((MAJOR << 16) | MINOR)`.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_abi_version() -> u32 {
    HALO_BRIDGE_ABI_VERSION
}

/// Returns shared Windows QPC monotonic clock in nanoseconds.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_monotonic_now_ns() -> u64 {
    monotonic_now_ns()
}

/// Initializes the Rust bridge subsystem and background lyrics runtime if not yet initialized.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_init(expected_abi_version: u32) -> i32 {
    ffi_guard(|| {
        if !check_abi_compatible(expected_abi_version) {
            return HaloBridgeStatus::AbiMismatch;
        }

        let _lifecycle_guard = match INIT_LIFECYCLE_LOCK.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        {
            let guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            if guard.is_some() {
                return HaloBridgeStatus::Ok;
            }
        }

        let epoch = INIT_EPOCH_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
        let query_cb: SyncQueryFn = Arc::new(move |now_ns| query_overlay_sync_eval(epoch, now_ns));
        let Ok(coord) = OverlayCoordinator::start(query_cb) else {
            return HaloBridgeStatus::Poisoned;
        };

        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => {
                let mut coord = coord;
                coord.shutdown();
                return HaloBridgeStatus::Poisoned;
            }
        };
        if guard.is_none() {
            *guard = Some(BridgeState::new(epoch, coord));
        } else {
            drop(guard);
            let mut coord = coord;
            coord.shutdown();
        }

        HaloBridgeStatus::Ok
    })
}

/// Shuts down the Rust bridge subsystem, cancels active tasks, and joins worker + overlay threads outside locks.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_shutdown() -> i32 {
    ffi_guard(|| {
        let _lifecycle_guard = match INIT_LIFECYCLE_LOCK.lock() {
            Ok(g) => g,
            Err(poisoned) => poisoned.into_inner(),
        };

        let mut worker: Option<WorkerHandle> = None;
        let mut overlay: Option<OverlayCoordinator> = None;
        match BRIDGE_STATE.lock() {
            Ok(mut guard) => {
                if let Some(mut state) = guard.take() {
                    overlay = state.overlay.take();
                    worker = state.worker.take();
                }
            }
            Err(poisoned) => {
                let mut guard = poisoned.into_inner();
                if let Some(mut state) = guard.take() {
                    overlay = state.overlay.take();
                    worker = state.worker.take();
                }
                BRIDGE_STATE.clear_poison();
            }
        }

        // Shutdown dedicated Win32/DX overlay thread OUTSIDE BRIDGE_STATE to guarantee zero deadlocks.
        if let Some(mut coord) = overlay {
            coord.shutdown();
        }
        if let Some(mut handle) = worker {
            let _ = handle.shutdown_tx.send(true);
            let _ = handle.lookup_tx.send(None);
            if let Some(jh) = handle.join_handle.take() {
                let _ = jh.join();
            }
        }
        HaloBridgeStatus::Ok
    })
}

/// Returns `1` if initialized, `0` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_is_initialized() -> u8 {
    catch_unwind(AssertUnwindSafe(|| match BRIDGE_STATE.lock() {
        Ok(guard) => u8::from(guard.is_some()),
        Err(_) => 0,
    }))
    .unwrap_or_default()
}

/// Submits an authoritative playback snapshot from C++ into the Rust engine.
///
/// # Safety
/// - `snapshot` must point to a valid, initialized `HaloPlaybackSnapshot` for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_submit_snapshot(snapshot: *const HaloPlaybackSnapshot) -> i32 {
    ffi_guard(|| {
        if snapshot.is_null() {
            return HaloBridgeStatus::NullPointer;
        }

        // SAFETY: Validated non-null pointer for synchronous call lifetime.
        let snap = unsafe { &*snapshot };

        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };

        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };

        if snap.struct_size != size_of::<HaloPlaybackSnapshot>() as u32 {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        }

        if (snap.validity_flags & !ALL_VALID_MASK) != 0
            || (snap.event_flags & !ALL_EVENT_MASK) != 0
            || snap.snapshot_seq == 0
        {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        }

        let Some(status) = HaloPlaybackStatus::from_raw(snap.playback_status) else {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        };

        if (snap.validity_flags & HALO_VALID_DURATION) != 0 && snap.duration_100ns < 0 {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        }
        if (snap.validity_flags & HALO_VALID_POSITION) != 0 && snap.position_100ns < 0 {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        }
        if (snap.validity_flags & HALO_VALID_PLAYBACK_RATE) != 0
            && (!snap.playback_rate.is_finite()
                || snap.playback_rate <= 0.0
                || snap.playback_rate > MAX_PLAYBACK_RATE)
        {
            state.snapshots_rejected_invalid += 1;
            return HaloBridgeStatus::InvalidArgument;
        }

        // SAFETY: Valid slices bounded by `MAX_FFI_STRING_BYTES` for call duration.
        let session_str =
            match unsafe { read_utf8_slice_bounded(snap.session_id, MAX_FFI_STRING_BYTES) } {
                Ok(s) => s,
                Err(e) => {
                    state.snapshots_rejected_invalid += 1;
                    return e;
                }
            };
        // SAFETY: Same synchronous validity contract.
        let title_str = match unsafe { read_utf8_slice_bounded(snap.title, MAX_FFI_STRING_BYTES) } {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };
        // SAFETY: Same synchronous validity contract.
        let artist_str = match unsafe { read_utf8_slice_bounded(snap.artist, MAX_FFI_STRING_BYTES) }
        {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };
        // SAFETY: Same synchronous validity contract.
        let album_str = match unsafe { read_utf8_slice_bounded(snap.album, MAX_FFI_STRING_BYTES) } {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };

        if state.has_snapshot && snap.snapshot_seq <= state.latest.snapshot_seq {
            state.snapshots_rejected_stale += 1;
            return HaloBridgeStatus::StaleSnapshot;
        }

        let explicit_session_change = (snap.event_flags & HALO_EVENT_SESSION_CHANGED) != 0;
        let implicit_session_change = state.has_snapshot && state.latest.session_id != session_str;
        if explicit_session_change || implicit_session_change {
            state.session_change_count += 1;
        }

        let is_session_cleared = (snap.event_flags & HALO_EVENT_SESSION_CLEARED) != 0;
        let explicit_track_change = (snap.event_flags & HALO_EVENT_TRACK_CHANGED) != 0;
        let metadata_changed = !is_session_cleared
            && (!state.has_snapshot
                || state.latest.session_id != session_str
                || state.latest.title != title_str
                || state.latest.artist != artist_str
                || state.latest.album != album_str);
        let track_changed = explicit_track_change || metadata_changed;
        if track_changed {
            state.track_change_count += 1;
        }

        if (snap.event_flags & HALO_EVENT_SEEK_DISCONTINUITY) != 0 {
            state.seek_discontinuity_count += 1;
        }

        state.latest.session_id.clear();
        state.latest.session_id.push_str(session_str);
        state.latest.title.clear();
        state.latest.title.push_str(title_str);
        state.latest.artist.clear();
        state.latest.artist.push_str(artist_str);
        state.latest.album.clear();
        state.latest.album.push_str(album_str);

        state.latest.validity_flags = snap.validity_flags;
        state.latest.event_flags = snap.event_flags;
        state.latest.playback_status = status;
        state.latest.snapshot_seq = snap.snapshot_seq;
        state.latest.track_generation = snap.track_generation;
        state.latest.observed_monotonic_ns = snap.observed_monotonic_ns;
        state.latest.position_anchor_monotonic_ns = snap.position_anchor_monotonic_ns;
        state.latest.duration_100ns = snap.duration_100ns;
        state.latest.position_100ns = snap.position_100ns;
        state.latest.playback_rate = if (snap.validity_flags & HALO_VALID_PLAYBACK_RATE) != 0 {
            snap.playback_rate
        } else {
            1.0
        };

        if track_changed || state.track_header.is_none() {
            state.track_header = Some(Arc::new(TrackHeaderInfo {
                title: state.latest.title.clone(),
                artist: state.latest.artist.clone(),
                album: state.latest.album.clone(),
            }));
        }

        state.has_snapshot = true;
        state.snapshots_accepted += 1;

        let effective_gen = snap.track_generation;
        let obs = PlaybackObservation {
            track_generation: effective_gen,
            session_id: state.latest.session_id.clone(),
            status: status.to_clock_status(),
            has_position: (snap.validity_flags & HALO_VALID_POSITION) != 0,
            has_duration: (snap.validity_flags & HALO_VALID_DURATION) != 0,
            has_rate: (snap.validity_flags & HALO_VALID_PLAYBACK_RATE) != 0,
            position_100ns: snap.position_100ns,
            duration_100ns: snap.duration_100ns,
            playback_rate: state.latest.playback_rate,
            observed_monotonic_ns: snap.observed_monotonic_ns,
            anchor_monotonic_ns: snap.position_anchor_monotonic_ns,
            is_track_change: track_changed,
            is_session_change: explicit_session_change || implicit_session_change,
            is_seek_discontinuity: (snap.event_flags & HALO_EVENT_SEEK_DISCONTINUITY) != 0,
            is_session_cleared,
        };
        state.clock.update(&obs);

        if is_session_cleared {
            state
                .active_generation
                .store(effective_gen, Ordering::Release);
            state.document_generation = 0;
            state.last_query = None;
            state.provider_entries.clear();
            state.sync_engine.clear();
            state.lyrics_status = HaloLyricsStatus::Idle;
            state.cache_hit = false;
        } else if track_changed {
            state
                .active_generation
                .store(effective_gen, Ordering::Release);
            state.document_generation = 0;
            state.provider_entries.clear();
            state.sync_engine.clear();
            state.cache_hit = false;

            let duration_ms = ((snap.validity_flags & HALO_VALID_DURATION) != 0
                && snap.duration_100ns > 0)
                .then_some((snap.duration_100ns / 10_000) as u64);
            let mut query = TrackQuery::from_metadata(
                &state.latest.title,
                &state.latest.artist,
                (!state.latest.album.is_empty()).then(|| state.latest.album.clone()),
                duration_ms,
            );
            query.session_id =
                (!state.latest.session_id.is_empty()).then(|| state.latest.session_id.clone());
            query.track_generation = effective_gen;
            state.last_query = Some(query.clone());

            if !query.title.trim().is_empty() {
                state.lyrics_status = HaloLyricsStatus::Loading;
                let kind = state
                    .preferred_provider
                    .as_deref()
                    .and_then(parse_provider_id)
                    .map_or(LookupKind::AutoResolve, LookupKind::FetchSingle);
                if let Some(worker) = state.worker.as_ref() {
                    let _ = worker.lookup_tx.send(Some(PendingLookup {
                        generation: effective_gen,
                        query,
                        offline_mode: state.offline_mode,
                        kind,
                    }));
                }
            } else {
                state.lyrics_status = HaloLyricsStatus::Idle;
            }
        }

        let mailbox = state.mailbox.clone();
        drop(guard);
        mailbox.notify_sync_changed(effective_gen);
        HaloBridgeStatus::Ok
    })
}

/// Copies diagnostic counters and scalar fields from the latest snapshot into `out_diag`.
///
/// # Safety
/// `out_diag` must point to a writable `HaloBridgeDiagnostics` with `struct_size` set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_diagnostics(out_diag: *mut HaloBridgeDiagnostics) -> i32 {
    ffi_guard(|| {
        if out_diag.is_null() {
            return HaloBridgeStatus::NullPointer;
        }

        // SAFETY: Validated non-null writable destination struct.
        let out = unsafe { &mut *out_diag };
        if out.struct_size != size_of::<HaloBridgeDiagnostics>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }

        let guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };

        *out = HaloBridgeDiagnostics::empty();
        if let Some(state) = guard.as_ref() {
            out.initialized = 1;
            out.has_snapshot = u8::from(state.has_snapshot);
            out.init_epoch = state.init_epoch;
            out.snapshots_accepted = state.snapshots_accepted;
            out.snapshots_rejected_stale = state.snapshots_rejected_stale;
            out.snapshots_rejected_invalid = state.snapshots_rejected_invalid;
            out.track_change_count = state.track_change_count;
            out.session_change_count = state.session_change_count;
            out.seek_discontinuity_count = state.seek_discontinuity_count;

            if state.has_snapshot {
                out.playback_status = state.latest.playback_status as i32;
                out.validity_flags = state.latest.validity_flags;
                out.event_flags = state.latest.event_flags;
                out.last_snapshot_seq = state.latest.snapshot_seq;
                out.last_track_generation = state.latest.track_generation;
                out.last_observed_monotonic_ns = state.latest.observed_monotonic_ns;
                out.last_position_anchor_monotonic_ns = state.latest.position_anchor_monotonic_ns;
                out.last_duration_100ns = state.latest.duration_100ns;
                out.last_position_100ns = state.latest.position_100ns;
                out.last_playback_rate = state.latest.playback_rate;
            }
        }

        HaloBridgeStatus::Ok
    })
}

/// Copies stored UTF-8 metadata strings into caller-owned buffers.
///
/// # Safety
/// Caller buffers with non-zero capacities must be writable; `out_*_len` must be valid if non-null.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_copy_metadata(
    session_buf: *mut u8,
    session_cap: usize,
    out_session_len: *mut usize,
    title_buf: *mut u8,
    title_cap: usize,
    out_title_len: *mut usize,
    artist_buf: *mut u8,
    artist_cap: usize,
    out_artist_len: *mut usize,
    album_buf: *mut u8,
    album_cap: usize,
    out_album_len: *mut usize,
) -> i32 {
    ffi_guard(|| {
        let guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };

        let Some(state) = guard.as_ref() else {
            return HaloBridgeStatus::NotInitialized;
        };

        // SAFETY: Output pointers checked per `write_utf8_output` contract.
        let s1 = unsafe {
            write_utf8_output(
                &state.latest.session_id,
                session_buf,
                session_cap,
                out_session_len,
            )
        };
        if s1 != HaloBridgeStatus::Ok {
            return s1;
        }
        // SAFETY: Output pointers checked per `write_utf8_output` contract.
        let s2 =
            unsafe { write_utf8_output(&state.latest.title, title_buf, title_cap, out_title_len) };
        if s2 != HaloBridgeStatus::Ok {
            return s2;
        }
        // SAFETY: Output pointers checked per `write_utf8_output` contract.
        let s3 = unsafe {
            write_utf8_output(&state.latest.artist, artist_buf, artist_cap, out_artist_len)
        };
        if s3 != HaloBridgeStatus::Ok {
            return s3;
        }
        // SAFETY: Output pointers checked per `write_utf8_output` contract.
        unsafe { write_utf8_output(&state.latest.album, album_buf, album_cap, out_album_len) }
    })
}

/// Evaluates clock estimation and deterministic active lyrics state at `now_monotonic_ns`.
///
/// # Safety
/// `out_state` must point to a writable `HaloLyricsState` with `struct_size == sizeof(HaloLyricsState)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_lyrics_state(
    now_monotonic_ns: u64,
    out_state: *mut HaloLyricsState,
) -> i32 {
    ffi_guard(|| {
        if out_state.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Validated non-null writable destination struct.
        let out = unsafe { &mut *out_state };
        if out.struct_size != size_of::<HaloLyricsState>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }

        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };

        let query_ns = if now_monotonic_ns == 0 {
            monotonic_now_ns()
        } else {
            now_monotonic_ns
        };
        let est = state.clock.estimate_at(query_ns);
        let active_gen = state.active_generation.load(Ordering::Acquire);

        *out = HaloLyricsState::empty();
        out.lyrics_status = state.lyrics_status as i32;
        out.clock_confidence = est.confidence as i32;
        out.reconcile_mode = est.reconcile_mode as i32;
        out.is_advancing = u8::from(est.is_advancing);
        out.cache_hit = u8::from(state.cache_hit);
        out.offline_mode = u8::from(state.offline_mode);
        out.track_generation = active_gen;
        out.estimated_position_ms = est.estimated_position_ms;
        out.authoritative_position_ms = (est.authoritative_position_100ns.max(0) / 10_000) as u64;
        out.snapshot_age_ms = est.snapshot_age_ms;
        out.clock_correction_ms = est.correction_ms;
        out.global_offset_ms = state.sync_engine.global_offset_ms();
        out.effective_position_ms = state.sync_engine.apply_offset(est.estimated_position_ms);

        out.requests_started = state.stats.requests_started.load(Ordering::Relaxed);
        out.requests_cancelled = state.stats.requests_cancelled.load(Ordering::Relaxed);
        out.stale_results_discarded = state.stats.stale_results_discarded.load(Ordering::Relaxed);
        out.cache_hits = state.stats.cache_hits_memory.load(Ordering::Relaxed)
            + state.stats.cache_hits_disk.load(Ordering::Relaxed);
        out.cache_misses = state.stats.cache_misses.load(Ordering::Relaxed);

        if state.document_generation == active_gen
            && let Some(doc) = state.sync_engine.document().cloned()
        {
            out.sync_quality = doc.sync_quality as i32;
            out.timing_provenance = doc.timing_provenance as i32;
            out.match_confidence = doc.match_confidence;
            out.line_count = doc.lines.len() as u32;

            let frame = state.sync_engine.query(est.estimated_position_ms);
            out.effective_position_ms = frame.effective_position_ms;
            out.in_instrumental = u8::from(frame.in_instrumental);
            out.active_line_count = frame.active_lines.len() as u32;
            out.primary_line_index = frame.primary_line_index.map_or(-1, |i| i as i32);
            out.previous_line_index = frame.previous_line_index.map_or(-1, |i| i as i32);
            out.next_line_index = frame.next_line_index.map_or(-1, |i| i as i32);

            if let Some(primary) = frame
                .primary_line_index
                .and_then(|pi| frame.active_lines.iter().find(|a| a.line_index == pi))
            {
                out.primary_line_progress = primary.line_progress as f32;
                if let Some(tok) = &primary.active_token {
                    out.active_token_index = tok.token_index as i32;
                    out.active_token_progress = tok.progress as f32;
                }
            }
        }

        HaloBridgeStatus::Ok
    })
}

/// Copies active provider ID, primary lyric line, and active word/syllable UTF-8 strings.
///
/// # Safety
/// Caller buffers and output length pointers must respect `write_utf8_output` safety contract.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_copy_lyrics_diagnostics(
    now_monotonic_ns: u64,
    provider_buf: *mut u8,
    provider_cap: usize,
    out_provider_len: *mut usize,
    line_buf: *mut u8,
    line_cap: usize,
    out_line_len: *mut usize,
    word_buf: *mut u8,
    word_cap: usize,
    out_word_len: *mut usize,
) -> i32 {
    ffi_guard(|| {
        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };

        let query_ns = if now_monotonic_ns == 0 {
            monotonic_now_ns()
        } else {
            now_monotonic_ns
        };
        let est = state.clock.estimate_at(query_ns);
        let active_gen = state.active_generation.load(Ordering::Acquire);

        let mut provider_str = String::new();
        let mut line_str = String::new();
        let mut word_str = String::new();

        if state.document_generation == active_gen
            && let Some(doc) = state.sync_engine.document().cloned()
        {
            provider_str = doc.provider_id.clone();
            let frame = state.sync_engine.query(est.estimated_position_ms);
            if let Some(pi) = frame.primary_line_index
                && let Some(line) = doc.lines.get(pi)
            {
                line_str = line.text.clone();
                if let Some(active) = frame.active_lines.iter().find(|a| a.line_index == pi)
                    && let Some(tok_state) = &active.active_token
                    && let Some(tok) = line.tokens.get(tok_state.token_index)
                {
                    word_str = tok.text.clone();
                }
            }
        }

        // SAFETY: Output pointers validated inside `write_utf8_output`.
        let s1 = unsafe {
            write_utf8_output(&provider_str, provider_buf, provider_cap, out_provider_len)
        };
        if s1 != HaloBridgeStatus::Ok {
            return s1;
        }
        // SAFETY: Output pointers validated inside `write_utf8_output`.
        let s2 = unsafe { write_utf8_output(&line_str, line_buf, line_cap, out_line_len) };
        if s2 != HaloBridgeStatus::Ok {
            return s2;
        }
        // SAFETY: Output pointers validated inside `write_utf8_output`.
        unsafe { write_utf8_output(&word_str, word_buf, word_cap, out_word_len) }
    })
}

/// Sets global lyrics synchronization offset in milliseconds (`+ms` advances lyrics earlier).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_lyrics_offset_ms(offset_ms: i64) -> i32 {
    ffi_guard(|| {
        let (mailbox, active_gen) = {
            let mut guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(state) = guard.as_mut() else {
                return HaloBridgeStatus::NotInitialized;
            };
            state.sync_engine.set_global_offset_ms(offset_ms);
            (
                state.mailbox.clone(),
                state.active_generation.load(Ordering::Acquire),
            )
        };
        mailbox.notify_sync_changed(active_gen);
        HaloBridgeStatus::Ok
    })
}

/// Enables or disables offline-only mode (`1` = cache only, `0` = online providers).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_offline_mode(offline: u8) -> i32 {
    ffi_guard(|| {
        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };
        state.offline_mode = offline != 0;
        HaloBridgeStatus::Ok
    })
}

/// Parses and installs synthetic lyrics for `track_generation` across the C ABI (testing harness).
///
/// # Safety
/// `provider_id` and `payload` slices must reference valid UTF-8 buffers for this synchronous call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_submit_synthetic_lyrics(
    track_generation: u64,
    format_kind: i32,
    provider_id: HaloUtf8Slice,
    payload: HaloUtf8Slice,
) -> i32 {
    ffi_guard(|| {
        // SAFETY: Validated synchronously bounded UTF-8 slices.
        let pid = match unsafe { read_utf8_slice_bounded(provider_id, MAX_FFI_STRING_BYTES) } {
            Ok(s) if !s.is_empty() => s,
            Ok(_) => "synthetic",
            Err(e) => return e,
        };
        // SAFETY: Validated synchronously bounded UTF-8 slices.
        let text = match unsafe { read_utf8_slice_bounded(payload, MAX_SYNTHETIC_BYTES) } {
            Ok(s) => s,
            Err(e) => return e,
        };

        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };

        let active_gen = state.active_generation.load(Ordering::Acquire);
        if track_generation != active_gen {
            state
                .stats
                .stale_results_discarded
                .fetch_add(1, Ordering::Relaxed);
            return HaloBridgeStatus::StaleSnapshot;
        }

        let query = TrackQuery::from_metadata(
            &state.latest.title,
            &state.latest.artist,
            (!state.latest.album.is_empty()).then(|| state.latest.album.clone()),
            (state.latest.duration_100ns > 0)
                .then_some((state.latest.duration_100ns / 10_000) as u64),
        );

        let parsed_doc: Option<LyricsDocument> = match format_kind {
            1 => parse_plain_text(text, pid).ok().flatten(),
            2 => parse_lrc(text, pid).ok().flatten(),
            3 => parse_ttml(text, pid).ok().flatten(),
            4 => LastWaveProvider::parse_response_json(text, &query).ok(),
            _ => {
                if text.trim_start().starts_with('{') {
                    LastWaveProvider::parse_response_json(text, &query).ok()
                } else if text.contains("<tt") || text.contains("<p ") {
                    parse_ttml(text, pid).ok().flatten()
                } else {
                    parse_lrc(text, pid).ok().flatten()
                }
            }
        };

        let Some(doc) = parsed_doc else {
            return HaloBridgeStatus::InvalidArgument;
        };
        install_lyrics_document(state, track_generation, Arc::new(doc), false);
        let mailbox = state.mailbox.clone();
        drop(guard);
        mailbox.notify_sync_changed(track_generation);
        HaloBridgeStatus::Ok
    })
}

fn map_overlay_source_state(status: HaloLyricsStatus) -> OverlaySourceState {
    match status {
        HaloLyricsStatus::Idle => OverlaySourceState::Idle,
        HaloLyricsStatus::Loading => OverlaySourceState::Loading,
        HaloLyricsStatus::Ready => OverlaySourceState::Ready,
        HaloLyricsStatus::Instrumental => OverlaySourceState::Instrumental,
        HaloLyricsStatus::NotFound => OverlaySourceState::NotFound,
        HaloLyricsStatus::OfflineMiss => OverlaySourceState::OfflineMiss,
        HaloLyricsStatus::Cancelled => OverlaySourceState::Cancelled,
        HaloLyricsStatus::Error => OverlaySourceState::Error,
    }
}

/// Enables or disables the Rust native lyrics overlay (`0` = hidden immediately, `1` = active).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_lyrics_enabled(enabled: u8) -> i32 {
    ffi_guard(|| {
        let mailbox = {
            let guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(state) = guard.as_ref() else {
                return HaloBridgeStatus::NotInitialized;
            };
            state.mailbox.clone()
        };
        mailbox.set_enabled(enabled != 0);
        HaloBridgeStatus::Ok
    })
}

/// Selects the active lyrics overlay visual style (`HALO_LYRICS_STYLE_*`).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_lyrics_style(style_kind: i32) -> i32 {
    ffi_guard(|| {
        let Some(style) = LyricsRenderStyle::from_raw(style_kind) else {
            return HaloBridgeStatus::InvalidArgument;
        };
        let mailbox = {
            let guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(state) = guard.as_ref() else {
                return HaloBridgeStatus::NotInitialized;
            };
            state.mailbox.clone()
        };
        mailbox.set_style(style);
        HaloBridgeStatus::Ok
    })
}

/// Enables (`1`) or disables (`0`) Classic Enhanced progressive word glow when
/// `LyricsRenderStyle::Classic` (`0`) is selected in production.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_classic_enhanced(enabled: u8) -> i32 {
    ffi_guard(|| {
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.set_classic_enhanced(enabled != 0);
        HaloBridgeStatus::Ok
    })
}

/// Enables (`1`) or disables (`0`) blurred song cover art behind fullscreen lyrics styles.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_cover_art_backdrop(enabled: u8) -> i32 {
    ffi_guard(|| {
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.set_cover_art_backdrop(enabled != 0);
        HaloBridgeStatus::Ok
    })
}

/// Legacy compatibility tick; the dedicated Rust overlay thread renders autonomously at render cadence.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_update_lyrics_overlay(_now_monotonic_ns: u64) -> i32 {
    ffi_guard(|| match BRIDGE_STATE.lock() {
        Ok(guard) => {
            if guard.is_some() {
                HaloBridgeStatus::Ok
            } else {
                HaloBridgeStatus::NotInitialized
            }
        }
        Err(_) => HaloBridgeStatus::Poisoned,
    })
}

/// Returns `1` if the native Rust lyrics overlay window is currently visible, `0` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_is_lyrics_overlay_visible() -> u8 {
    catch_unwind(AssertUnwindSafe(|| {
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(guard) => guard.as_ref().map(|s| s.mailbox.clone()),
            Err(_) => return 0,
        };
        mailbox.map_or(0, |mb| u8::from(mb.diagnostics().is_visible))
    }))
    .unwrap_or_default()
}

/// Submits C++ WASAPI `AudioRenderState` scalars across FFI without allocating or waking hidden overlays.
///
/// # Safety
/// - `snapshot` must be either null (rejected with `NullPointer`) or point to a valid, aligned
///   `HaloAudioBeatSnapshot` readable for `sizeof::<HaloAudioBeatSnapshot>()` bytes during this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_submit_audio_beat(
    snapshot: *const HaloAudioBeatSnapshot,
) -> i32 {
    ffi_guard(|| {
        if snapshot.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Checked non-null; caller guarantees valid aligned POD struct for this call.
        let raw = unsafe { &*snapshot };
        if raw.struct_size != size_of::<HaloAudioBeatSnapshot>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }
        let Some(sanitized) = AudioBeatState::from_ffi(raw) else {
            return HaloBridgeStatus::InvalidArgument;
        };

        let (mailbox, active_gen) = {
            let mut guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(state) = guard.as_mut() else {
                return HaloBridgeStatus::NotInitialized;
            };
            state.audio_beat = sanitized;
            (
                state.mailbox.clone(),
                state.active_generation.load(Ordering::Acquire),
            )
        };
        mailbox.submit_audio_beat(sanitized.to_overlay_snapshot(active_gen));
        HaloBridgeStatus::Ok
    })
}

/// Copies dedicated overlay coordinator diagnostics into `out_diag`.
///
/// # Safety
/// `out_diag` must point to a writable `HaloOverlayDiagnostics` with `struct_size` set.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_overlay_diagnostics(
    out_diag: *mut HaloOverlayDiagnostics,
) -> i32 {
    ffi_guard(|| {
        if out_diag.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Validated non-null writable destination pointer.
        let out = unsafe { &mut *out_diag };
        if out.struct_size != size_of::<HaloOverlayDiagnostics>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }

        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        *out = HaloOverlayDiagnostics::from_snapshot(&mailbox.diagnostics());
        HaloBridgeStatus::Ok
    })
}

/// Diagnostic toggle to force Classic V0.1 fallback (`1`) or permit GPU presentation (`0`).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_forced_lyrics_fallback(force_fallback: u8) -> i32 {
    ffi_guard(|| {
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.set_force_fallback(force_fallback != 0);
        HaloBridgeStatus::Ok
    })
}

/// Diagnostic fault injector (`HALO_OVERLAY_FAULT_*`) for automated GPU recovery tests.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_inject_overlay_fault(fault_kind: i32) -> i32 {
    ffi_guard(|| {
        let Some(fault) = GpuFaultInjection::from_raw(fault_kind) else {
            return HaloBridgeStatus::InvalidArgument;
        };
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.inject_fault(fault);
        HaloBridgeStatus::Ok
    })
}

/// Submits generation-validated GSMTC artwork or palette fallback across C ABI synchronously.
///
/// # Safety
/// - `artwork` must be non-null and readable for `sizeof::<HaloArtworkSnapshot>()`.
/// - When `artwork.pixels_len > 0`, `artwork.pixels_ptr` must be non-null and valid for
///   `artwork.pixels_len` bytes during this call (copied cleanly onto owned Rust heap if eligible).
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_submit_track_artwork(
    artwork: *const HaloArtworkSnapshot,
) -> i32 {
    ffi_guard(|| {
        if artwork.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Validated non-null caller pointer for synchronous read.
        let raw = unsafe { &*artwork };
        if raw.struct_size != size_of::<HaloArtworkSnapshot>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }
        let fmt = match raw.pixel_format {
            0 => ArtworkPixelFormat::PremulBgra8,
            1 => ArtworkPixelFormat::StraightRgba8,
            _ => return HaloBridgeStatus::InvalidArgument,
        };
        if !raw.hot_rgba.iter().all(|v| v.is_finite())
            || !raw.deep_rgba.iter().all(|v| v.is_finite())
        {
            return HaloBridgeStatus::InvalidArgument;
        }

        let (mailbox, active_gen) = {
            let guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(s) = guard.as_ref() else {
                return HaloBridgeStatus::NotInitialized;
            };
            (
                s.mailbox.clone(),
                s.active_generation.load(Ordering::Acquire),
            )
        };

        if raw.track_generation == 0 || raw.track_generation < active_gen {
            return HaloBridgeStatus::StaleSnapshot;
        }

        let pixels = if raw.pixels_len > 0 {
            if raw.pixels_ptr.is_null() {
                return HaloBridgeStatus::NullPointer;
            }
            if raw.decoded_width == 0
                || raw.decoded_height == 0
                || raw.decoded_width > MAX_ARTWORK_DIM
                || raw.decoded_height > MAX_ARTWORK_DIM
            {
                return HaloBridgeStatus::InvalidArgument;
            }
            let Some(expected) = checked_bgra_byte_len(raw.decoded_width, raw.decoded_height)
            else {
                return HaloBridgeStatus::InvalidArgument;
            };
            if expected > MAX_ARTWORK_TEXTURE_BYTES || raw.pixels_len != expected {
                return HaloBridgeStatus::InvalidArgument;
            }
            // SAFETY: Validated non-null slice of `raw.pixels_len` bytes for synchronous copy.
            // Pass <600px pixels through so the blurred cover-art backdrop can use them;
            // ArtworkMetadataState still enforces MIN_SHARP_ARTWORK_DIM for SharpCover.
            let slice = unsafe { std::slice::from_raw_parts(raw.pixels_ptr, raw.pixels_len) };
            Some(slice.to_vec())
        } else {
            None
        };

        mailbox.submit_artwork(ArtworkSubmission {
            track_generation: raw.track_generation,
            source_width: raw.source_width,
            source_height: raw.source_height,
            decoded_width: raw.decoded_width,
            decoded_height: raw.decoded_height,
            format: fmt,
            hot_rgba: raw.hot_rgba,
            deep_rgba: raw.deep_rgba,
            pixels,
        });
        HaloBridgeStatus::Ok
    })
}

/// Copies Stage 2 shared typography, sprite atlas, LRU cache, and artwork diagnostics into `out_diag`.
///
/// # Safety
/// `out_diag` must point to a writable `HaloSpectrumDiagnostics` with `struct_size` initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_spectrum_diagnostics(
    out_diag: *mut HaloSpectrumDiagnostics,
) -> i32 {
    ffi_guard(|| {
        if out_diag.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Validated non-null caller pointer.
        let out = unsafe { &mut *out_diag };
        if out.struct_size != size_of::<HaloSpectrumDiagnostics>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        *out = HaloSpectrumDiagnostics::from_snapshot(&mailbox.diagnostics());
        HaloBridgeStatus::Ok
    })
}

/// Enables/disables the internal Stage 2 GPU diagnostic test surface (`1` = active, `0` = normal).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_spectrum_diagnostic_surface(enabled: u8) -> i32 {
    ffi_guard(|| {
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.set_diagnostic_surface_active(enabled != 0);
        HaloBridgeStatus::Ok
    })
}

/// Internal diagnostic selection for Stage 3 Mirage styles (`style_id = -1` clears override).
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_set_mirage_diagnostic_mode(
    style_id: i32,
    classic_enhanced: u8,
) -> i32 {
    ffi_guard(|| {
        let selection = if style_id < 0 {
            None
        } else {
            let Some(sel) =
                MirageStyleSelection::from_diagnostic_args(style_id, classic_enhanced != 0)
            else {
                return HaloBridgeStatus::InvalidArgument;
            };
            Some(sel)
        };
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        mailbox.set_mirage_diagnostic_selection(selection);
        HaloBridgeStatus::Ok
    })
}

/// Copies Stage 3 Mirage profiling and frame-pacing telemetry into `out_diag`.
///
/// # Safety
/// `out_diag` must point to a writable `HaloMirageDiagnostics` with `struct_size` initialized.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_mirage_diagnostics(
    out_diag: *mut HaloMirageDiagnostics,
) -> i32 {
    ffi_guard(|| {
        if out_diag.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        // SAFETY: Validated non-null caller pointer.
        let out = unsafe { &mut *out_diag };
        if out.struct_size != size_of::<HaloMirageDiagnostics>() as u32 {
            return HaloBridgeStatus::InvalidArgument;
        }
        let mailbox = match BRIDGE_STATE.lock() {
            Ok(g) => match g.as_ref() {
                Some(s) => s.mailbox.clone(),
                None => return HaloBridgeStatus::NotInitialized,
            },
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        *out = HaloMirageDiagnostics::from_snapshot(&mailbox.diagnostics());
        HaloBridgeStatus::Ok
    })
}

/// Copies the canonical lyrics provider roster and current track availability into `out_entries`.
///
/// # Safety
/// If `out_entries` is non-null, it must be writable for at least `max_entries` items.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_provider_roster(
    out_entries: *mut HaloProviderEntry,
    max_entries: usize,
    out_count: *mut usize,
    out_is_auto: *mut u8,
) -> i32 {
    ffi_guard(|| {
        if out_count.is_null() {
            return HaloBridgeStatus::NullPointer;
        }
        let guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_ref() else {
            return HaloBridgeStatus::NotInitialized;
        };
        // SAFETY: Validated non-null output pointer.
        unsafe { *out_count = ROSTER_PROVIDERS.len() };
        if !out_is_auto.is_null() {
            // SAFETY: Non-null optional caller pointer.
            unsafe { *out_is_auto = u8::from(state.preferred_provider.is_none()) };
        }
        if out_entries.is_null() || max_entries == 0 {
            return HaloBridgeStatus::Ok;
        }
        let active_pid = state
            .sync_engine
            .document()
            .map(|d| d.provider_id.as_str())
            .unwrap_or("");
        let pref_pid = state.preferred_provider.as_deref().unwrap_or("");
        let count = ROSTER_PROVIDERS.len().min(max_entries);
        // SAFETY: Caller guarantees `out_entries` is writable for `max_entries` elements.
        let dst = unsafe { std::slice::from_raw_parts_mut(out_entries, count) };
        for (i, pid) in ROSTER_PROVIDERS.iter().take(count).enumerate() {
            let id_str = pid.as_str();
            let mut id_buf = [0u8; 24];
            let n = id_str.len().min(23);
            id_buf[..n].copy_from_slice(&id_str.as_bytes()[..n]);
            let (availability, sync_quality) = state
                .provider_entries
                .get(id_str)
                .map_or((HALO_PROVIDER_IDLE, SyncQuality::None as i32), |e| {
                    (e.availability, e.sync_quality)
                });
            dst[i] = HaloProviderEntry {
                provider_id: id_buf,
                availability,
                sync_quality,
                is_active: u8::from(active_pid == id_str),
                is_preferred: u8::from(!pref_pid.is_empty() && pref_pid == id_str),
                reserved: [0u8; 6],
            };
        }
        HaloBridgeStatus::Ok
    })
}

/// Switches the preferred lyrics provider (empty slice selects `Auto` best-available mode).
///
/// # Safety
/// `provider_id.ptr` must be valid for `provider_id.len` bytes if `len > 0`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_set_preferred_provider(provider_id: HaloUtf8Slice) -> i32 {
    ffi_guard(|| {
        // SAFETY: Bounded UTF-8 read for synchronous FFI call duration.
        let id_str = match unsafe { read_utf8_slice_bounded(provider_id, 64) } {
            Ok(s) => s.trim(),
            Err(e) => return e,
        };
        let selected = if id_str.is_empty() {
            None
        } else {
            let Some(pid) = parse_provider_id(id_str) else {
                return HaloBridgeStatus::InvalidArgument;
            };
            Some(pid)
        };

        let notify_mailbox = {
            let mut guard = match BRIDGE_STATE.lock() {
                Ok(g) => g,
                Err(_) => return HaloBridgeStatus::Poisoned,
            };
            let Some(state) = guard.as_mut() else {
                return HaloBridgeStatus::NotInitialized;
            };
            let active_gen = state.active_generation.load(Ordering::Acquire);
            state.preferred_provider = selected.map(|p| p.as_str().to_owned());

            match selected {
                None => {
                    let best = state
                        .provider_entries
                        .values()
                        .filter_map(|e| e.doc.as_ref().map(|d| (d, e.from_cache)))
                        .max_by(|a, b| {
                            if is_better_document(a.0, b.0) {
                                std::cmp::Ordering::Greater
                            } else if is_better_document(b.0, a.0) {
                                std::cmp::Ordering::Less
                            } else {
                                std::cmp::Ordering::Equal
                            }
                        })
                        .map(|(d, c)| (d.clone(), c));
                    if let Some((doc, from_cache)) = best {
                        install_lyrics_document(state, active_gen, doc, from_cache);
                    } else if let Some(q) = state.last_query.clone()
                        && !q.title.trim().is_empty()
                    {
                        state.lyrics_status = HaloLyricsStatus::Loading;
                        if let Some(worker) = state.worker.as_ref() {
                            let _ = worker.lookup_tx.send(Some(PendingLookup {
                                generation: active_gen,
                                query: q,
                                offline_mode: state.offline_mode,
                                kind: LookupKind::AutoResolve,
                            }));
                        }
                    }
                }
                Some(pid) => {
                    let key = pid.as_str().to_owned();
                    let cached = state
                        .provider_entries
                        .get(&key)
                        .and_then(|e| e.doc.clone().map(|d| (d, e.from_cache)));
                    if let Some((doc, from_cache)) = cached {
                        install_lyrics_document(state, active_gen, doc, from_cache);
                    } else if state
                        .provider_entries
                        .get(&key)
                        .is_some_and(|e| e.availability == HALO_PROVIDER_UNAVAILABLE)
                    {
                        state.document_generation = 0;
                        state.sync_engine.clear();
                        state.cache_hit = false;
                        state.lyrics_status = HaloLyricsStatus::NotFound;
                    } else if let Some(q) = state.last_query.clone()
                        && !q.title.trim().is_empty()
                    {
                        state.provider_entries.insert(
                            key,
                            ProviderCacheEntry {
                                availability: HALO_PROVIDER_LOADING,
                                sync_quality: SyncQuality::None as i32,
                                doc: None,
                                from_cache: false,
                            },
                        );
                        state.lyrics_status = HaloLyricsStatus::Loading;
                        if let Some(worker) = state.worker.as_ref() {
                            let _ = worker.lookup_tx.send(Some(PendingLookup {
                                generation: active_gen,
                                query: q,
                                offline_mode: state.offline_mode,
                                kind: LookupKind::FetchSingle(pid),
                            }));
                        }
                    }
                }
            }
            (state.mailbox.clone(), active_gen)
        };
        notify_mailbox.0.notify_sync_changed(notify_mailbox.1);
        HaloBridgeStatus::Ok
    })
}

/// Triggers a non-disruptive background probe of uncached roster providers for the active track.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_probe_lyrics_providers() -> i32 {
    ffi_guard(|| {
        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };
        let Some(state) = guard.as_mut() else {
            return HaloBridgeStatus::NotInitialized;
        };
        if state.offline_mode {
            return HaloBridgeStatus::Ok;
        }
        let Some(query) = state.last_query.clone() else {
            return HaloBridgeStatus::Ok;
        };
        if query.title.trim().is_empty() {
            return HaloBridgeStatus::Ok;
        }
        let active_gen = state.active_generation.load(Ordering::Acquire);
        let mut skip_ids = Vec::new();
        for pid in ROSTER_PROVIDERS {
            let key = pid.as_str();
            let settled_or_loading = state.provider_entries.get(key).is_some_and(|e| {
                matches!(
                    e.availability,
                    HALO_PROVIDER_AVAILABLE
                        | HALO_PROVIDER_INSTRUMENTAL
                        | HALO_PROVIDER_UNAVAILABLE
                        | HALO_PROVIDER_LOADING
                )
            });
            if settled_or_loading {
                skip_ids.push(pid);
            } else {
                state.provider_entries.insert(
                    key.to_owned(),
                    ProviderCacheEntry {
                        availability: HALO_PROVIDER_LOADING,
                        sync_quality: SyncQuality::None as i32,
                        doc: None,
                        from_cache: false,
                    },
                );
            }
        }
        if skip_ids.len() == ROSTER_PROVIDERS.len() {
            return HaloBridgeStatus::Ok;
        }
        if let Some(worker) = state.worker.as_ref() {
            let _ = worker.probe_tx.send(Some(PendingProbe {
                generation: active_gen,
                query,
                skip_ids,
                offline_mode: state.offline_mode,
            }));
        }
        HaloBridgeStatus::Ok
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Serializes global FFI tests because `BRIDGE_STATE` is process-global singleton state.
    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn make_slice(s: &str) -> HaloUtf8Slice {
        HaloUtf8Slice {
            ptr: if s.is_empty() {
                std::ptr::null()
            } else {
                s.as_ptr()
            },
            len: s.len(),
        }
    }

    fn base_snapshot(seq: u64) -> HaloPlaybackSnapshot {
        HaloPlaybackSnapshot {
            struct_size: size_of::<HaloPlaybackSnapshot>() as u32,
            validity_flags: HALO_VALID_SESSION_ID
                | HALO_VALID_TITLE
                | HALO_VALID_ARTIST
                | HALO_VALID_ALBUM
                | HALO_VALID_DURATION
                | HALO_VALID_POSITION
                | HALO_VALID_PLAYBACK_RATE
                | HALO_VALID_STATUS,
            event_flags: HALO_EVENT_TRACK_CHANGED,
            playback_status: HaloPlaybackStatus::Playing as i32,
            snapshot_seq: seq,
            track_generation: 1,
            observed_monotonic_ns: 1_000_000_000,
            position_anchor_monotonic_ns: 995_000_000,
            duration_100ns: 180 * 10_000_000,
            position_100ns: 12 * 10_000_000,
            playback_rate: 1.0,
            session_id: HaloUtf8Slice::default(),
            title: HaloUtf8Slice::default(),
            artist: HaloUtf8Slice::default(),
            album: HaloUtf8Slice::default(),
        }
    }

    fn submit_safe(snap: &HaloPlaybackSnapshot) -> i32 {
        // SAFETY: `snap` is a valid shared reference; callers pass valid UTF-8 slices for test lifetime.
        unsafe { halo_bridge_submit_snapshot(snap) }
    }

    fn diag_safe(diag: &mut HaloBridgeDiagnostics) -> i32 {
        // SAFETY: `diag` is a valid aligned mutable reference.
        unsafe { halo_bridge_get_diagnostics(diag) }
    }

    #[test]
    fn abi_version_and_repeated_init_shutdown() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();

        assert_eq!(halo_bridge_abi_version(), HALO_BRIDGE_ABI_VERSION);
        assert_eq!(halo_bridge_is_initialized(), 0);

        // Incompatible major version must be rejected.
        assert_eq!(
            halo_bridge_init(2u32 << 16),
            HaloBridgeStatus::AbiMismatch as i32
        );
        assert_eq!(halo_bridge_is_initialized(), 0);

        // Backwards-compatible v1.0 minor check succeeds.
        assert_eq!(halo_bridge_init(1u32 << 16), HaloBridgeStatus::Ok as i32);
        assert_eq!(halo_bridge_is_initialized(), 1);
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert_eq!(diag.initialized, 1);
        let epoch1 = diag.init_epoch;

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
        assert_eq!(halo_bridge_is_initialized(), 0);
        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);

        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert!(diag.init_epoch > epoch1);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn snapshot_transfer_utf8_unicode_and_counters() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        let session = "Spotify.exe";
        let title = "夜に駆ける (Racing into the Night) ♪";
        let artist = "YOASOBI • 幾田りら";
        let album = "THE BOOK — 東京";

        let mut snap = base_snapshot(1);
        snap.session_id = make_slice(session);
        snap.title = make_slice(title);
        snap.artist = make_slice(artist);
        snap.album = make_slice(album);
        snap.event_flags = HALO_EVENT_SESSION_CHANGED | HALO_EVENT_TRACK_CHANGED;

        assert_eq!(submit_safe(&snap), HaloBridgeStatus::Ok as i32);

        let mut snap2 = base_snapshot(2);
        snap2.session_id = make_slice(session);
        snap2.title = make_slice(title);
        snap2.artist = make_slice(artist);
        snap2.album = make_slice(album);
        snap2.playback_status = HaloPlaybackStatus::Paused as i32;
        snap2.event_flags = HALO_EVENT_PLAY_STATE_CHANGED | HALO_EVENT_SEEK_DISCONTINUITY;
        snap2.position_100ns = 90 * 10_000_000;
        assert_eq!(submit_safe(&snap2), HaloBridgeStatus::Ok as i32);

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert_eq!(diag.has_snapshot, 1);
        assert_eq!(diag.snapshots_accepted, 2);
        assert_eq!(diag.session_change_count, 1);
        assert_eq!(diag.track_change_count, 1);
        assert_eq!(diag.seek_discontinuity_count, 1);
        assert_eq!(diag.playback_status, HaloPlaybackStatus::Paused as i32);
        assert_eq!(diag.last_position_100ns, 90 * 10_000_000);

        let mut s_buf = [0u8; 64];
        let mut t_buf = [0u8; 128];
        let mut a_buf = [0u8; 128];
        let mut al_buf = [0u8; 128];
        let (mut s_len, mut t_len, mut a_len, mut al_len) = (0usize, 0usize, 0usize, 0usize);

        // SAFETY: Writable stack buffers with accurate sizes and aligned length pointers.
        let copy_res = unsafe {
            halo_bridge_copy_metadata(
                s_buf.as_mut_ptr(),
                s_buf.len(),
                &mut s_len,
                t_buf.as_mut_ptr(),
                t_buf.len(),
                &mut t_len,
                a_buf.as_mut_ptr(),
                a_buf.len(),
                &mut a_len,
                al_buf.as_mut_ptr(),
                al_buf.len(),
                &mut al_len,
            )
        };
        assert_eq!(copy_res, HaloBridgeStatus::Ok as i32);

        assert_eq!(std::str::from_utf8(&s_buf[..s_len]).unwrap(), session);
        assert_eq!(std::str::from_utf8(&t_buf[..t_len]).unwrap(), title);
        assert_eq!(std::str::from_utf8(&a_buf[..a_len]).unwrap(), artist);
        assert_eq!(std::str::from_utf8(&al_buf[..al_len]).unwrap(), album);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn phase2b_synthetic_lyrics_sync_and_stale_generation_rejection() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        let mut snap = base_snapshot(1);
        snap.track_generation = 42;
        snap.observed_monotonic_ns = 1_000_000_000;
        snap.position_anchor_monotonic_ns = 1_000_000_000;
        snap.position_100ns = 5_000 * 10_000; // 5.0s
        snap.title = make_slice("Test Track");
        snap.artist = make_slice("Test Artist");
        assert_eq!(submit_safe(&snap), HaloBridgeStatus::Ok as i32);

        let lrc = "[00:05.00]<00:05.00>Alpha <00:06.00>Beta<00:08.00>\n";
        // Stale generation (41 != 42) must be rejected cleanly.
        // SAFETY: Valid test slices.
        let stale_res = unsafe {
            halo_bridge_submit_synthetic_lyrics(41, 2, make_slice("lrc_test"), make_slice(lrc))
        };
        assert_eq!(stale_res, HaloBridgeStatus::StaleSnapshot as i32);

        // Matching generation 42 succeeds.
        // SAFETY: Valid test slices.
        let ok_res = unsafe {
            halo_bridge_submit_synthetic_lyrics(42, 2, make_slice("lrc_test"), make_slice(lrc))
        };
        assert_eq!(ok_res, HaloBridgeStatus::Ok as i32);

        // Query at t = 2.5s after anchor -> estimated pos = 6.5s -> active line 0, token 1 ("Beta").
        let mut lstate = HaloLyricsState::empty();
        // SAFETY: Valid writable pointer.
        // SAFETY: Valid writable pointer to test stack `HaloLyricsState`.
        let g_res = unsafe { halo_bridge_get_lyrics_state(2_500_000_000, &mut lstate) };
        assert_eq!(g_res, HaloBridgeStatus::Ok as i32);
        assert_eq!(lstate.lyrics_status, HaloLyricsStatus::Ready as i32);
        assert_eq!(
            lstate.sync_quality,
            halo_lyrics::model::SyncQuality::Word as i32
        );
        assert_eq!(lstate.estimated_position_ms, 6_500);
        assert_eq!(lstate.primary_line_index, 0);
        assert_eq!(lstate.active_token_index, 1);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn rejects_invalid_inputs_bad_utf8_and_stale_snapshots() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();

        let snap = base_snapshot(1);
        assert_eq!(submit_safe(&snap), HaloBridgeStatus::NotInitialized as i32);

        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        // SAFETY: Deliberately testing null pointer guard.
        let null_submit = unsafe { halo_bridge_submit_snapshot(std::ptr::null()) };
        assert_eq!(null_submit, HaloBridgeStatus::NullPointer as i32);
        // SAFETY: Deliberately testing null pointer guard.
        let null_diag = unsafe { halo_bridge_get_diagnostics(std::ptr::null_mut()) };
        assert_eq!(null_diag, HaloBridgeStatus::NullPointer as i32);

        let bad_bytes: [u8; 3] = [0xFF, 0xFE, 0x80];
        let mut bad_utf8 = base_snapshot(1);
        bad_utf8.title = HaloUtf8Slice {
            ptr: bad_bytes.as_ptr(),
            len: bad_bytes.len(),
        };
        assert_eq!(submit_safe(&bad_utf8), HaloBridgeStatus::InvalidUtf8 as i32);

        let mut null_slice = base_snapshot(1);
        null_slice.artist = HaloUtf8Slice {
            ptr: std::ptr::null(),
            len: 5,
        };
        assert_eq!(
            submit_safe(&null_slice),
            HaloBridgeStatus::NullPointer as i32
        );

        let mut bad_size = base_snapshot(1);
        bad_size.struct_size = 4;
        assert_eq!(
            submit_safe(&bad_size),
            HaloBridgeStatus::InvalidArgument as i32
        );

        let mut bad_rate = base_snapshot(1);
        bad_rate.playback_rate = f64::NAN;
        assert_eq!(
            submit_safe(&bad_rate),
            HaloBridgeStatus::InvalidArgument as i32
        );

        let mut bad_seq = base_snapshot(0);
        bad_seq.event_flags = HALO_EVENT_NONE;
        assert_eq!(
            submit_safe(&bad_seq),
            HaloBridgeStatus::InvalidArgument as i32
        );

        let ok_snap = base_snapshot(10);
        assert_eq!(submit_safe(&ok_snap), HaloBridgeStatus::Ok as i32);

        let stale_snap = base_snapshot(9);
        assert_eq!(
            submit_safe(&stale_snap),
            HaloBridgeStatus::StaleSnapshot as i32
        );
        assert_eq!(
            submit_safe(&ok_snap),
            HaloBridgeStatus::StaleSnapshot as i32
        );

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert_eq!(diag.snapshots_accepted, 1);
        assert_eq!(diag.snapshots_rejected_stale, 2);
        assert_eq!(diag.snapshots_rejected_invalid, 5);
        assert_eq!(diag.last_snapshot_seq, 10);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn empty_and_unavailable_metadata_handled_gracefully() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        let mut snap = base_snapshot(1);
        snap.validity_flags = HALO_VALID_STATUS;
        snap.event_flags = HALO_EVENT_SESSION_CLEARED;
        snap.playback_status = HaloPlaybackStatus::Closed as i32;
        snap.duration_100ns = -1;
        snap.playback_rate = 0.0;

        assert_eq!(submit_safe(&snap), HaloBridgeStatus::Ok as i32);

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert_eq!(diag.validity_flags, HALO_VALID_STATUS);
        assert_eq!(diag.last_playback_rate, 1.0);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn panic_containment_returns_err_panic() {
        let _guard = TEST_LOCK.lock().unwrap();
        let code = ffi_guard(|| -> HaloBridgeStatus {
            panic!("synthetic panic inside FFI boundary");
        });
        assert_eq!(code, HaloBridgeStatus::Panic as i32);
    }

    #[test]
    fn concurrent_submissions_and_diagnostics_reads_are_race_free() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        std::thread::scope(|scope| {
            for t in 0..4u64 {
                scope.spawn(move || {
                    for i in 1..=50u64 {
                        let seq = i + t * 10;
                        let mut snap = base_snapshot(seq);
                        snap.track_generation = seq;
                        let title = format!("Track-{seq}");
                        snap.title = make_slice(&title);
                        let res = submit_safe(&snap);
                        assert!(
                            res == HaloBridgeStatus::Ok as i32
                                || res == HaloBridgeStatus::StaleSnapshot as i32
                        );
                        let mut diag = HaloBridgeDiagnostics::empty();
                        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
                        let mut lstate = HaloLyricsState::empty();
                        // SAFETY: Valid writable stack struct.
                        let lr = unsafe { halo_bridge_get_lyrics_state(0, &mut lstate) };
                        assert_eq!(lr, HaloBridgeStatus::Ok as i32);
                    }
                });
            }
        });

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert!(diag.snapshots_accepted >= 1);
        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn rapid_track_burst_coalesces_and_shutdown_is_not_starved() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        let start = std::time::Instant::now();
        for i in 1..=1_000u64 {
            let mut snap = base_snapshot(i);
            snap.track_generation = i;
            let title = format!("Burst Track #{i}");
            snap.title = make_slice(&title);
            snap.artist = make_slice("Stress Artist");
            assert_eq!(submit_safe(&snap), HaloBridgeStatus::Ok as i32);
        }

        // Shutdown must complete rapidly without starving behind obsolete bursts.
        let shut_t0 = std::time::Instant::now();
        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
        let shut_ms = shut_t0.elapsed().as_millis();
        assert!(
            shut_ms < 1_000,
            "shutdown stalled under burst: {shut_ms} ms"
        );
        assert!(start.elapsed().as_secs_f64() < 2.0);
    }

    #[test]
    fn ffi_classic_overlay_toggle_style_and_shutdown() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 0);
        assert_eq!(
            halo_bridge_set_lyrics_style(99),
            HaloBridgeStatus::InvalidArgument as i32
        );
        assert_eq!(halo_bridge_set_lyrics_style(0), HaloBridgeStatus::Ok as i32);

        let mut snap = base_snapshot(1);
        snap.track_generation = 42;
        snap.position_100ns = 20_000_000; // 2.0s
        snap.playback_status = HaloPlaybackStatus::Paused as i32;
        assert_eq!(submit_safe(&snap), HaloBridgeStatus::Ok as i32);

        let lrc = "[00:01.00]<00:01.00>Hello <00:01.50>world\n[00:05.00]Next line";
        let pid = make_slice("lrclib");
        let pay = make_slice(lrc);
        // SAFETY: Slices reference live local literals during synchronous FFI call.
        let sr = unsafe { halo_bridge_submit_synthetic_lyrics(42, 2, pid, pay) };
        assert_eq!(sr, HaloBridgeStatus::Ok as i32);

        assert_eq!(
            halo_bridge_update_lyrics_overlay(0),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 0);

        assert_eq!(
            halo_bridge_set_lyrics_enabled(1),
            HaloBridgeStatus::Ok as i32
        );
        let on_deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while halo_bridge_is_lyrics_overlay_visible() == 0
            && std::time::Instant::now() < on_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 1);

        assert_eq!(
            halo_bridge_set_lyrics_enabled(0),
            HaloBridgeStatus::Ok as i32
        );
        let off_deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while halo_bridge_is_lyrics_overlay_visible() != 0
            && std::time::Instant::now() < off_deadline
        {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 0);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 0);
    }

    #[test]
    fn audio_beat_abi_layout_validation_and_reserved_styles() {
        use std::mem::{align_of, offset_of};

        assert_eq!(size_of::<HaloAudioBeatSnapshot>(), 32);
        assert_eq!(align_of::<HaloAudioBeatSnapshot>(), 4);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, struct_size), 0);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, phase), 4);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, bloom), 8);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, energy), 12);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, beat_pulse), 16);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, bpm), 20);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, is_playing), 24);
        assert_eq!(offset_of!(HaloAudioBeatSnapshot, reserved), 25);

        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        // Reserved unimplemented styles 2..=3 must be rejected; implemented styles 0, 1, 4, 5, 6 succeed.
        for reserved_id in 2..=3 {
            assert_eq!(
                halo_bridge_set_lyrics_style(reserved_id),
                HaloBridgeStatus::InvalidArgument as i32
            );
        }
        for implemented_id in [0, 1, 4, 5, 6] {
            assert_eq!(
                halo_bridge_set_lyrics_style(implemented_id),
                HaloBridgeStatus::Ok as i32
            );
        }
        assert_eq!(
            halo_bridge_set_classic_enhanced(1),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_classic_enhanced(0),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_lyrics_style(0), HaloBridgeStatus::Ok as i32);
        for implemented_id in [0, 1, 4, 5, 6] {
            assert_eq!(
                halo_bridge_set_lyrics_style(implemented_id),
                HaloBridgeStatus::Ok as i32
            );
        }
        assert_eq!(
            halo_bridge_set_classic_enhanced(1),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_classic_enhanced(0),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_lyrics_style(0), HaloBridgeStatus::Ok as i32);

        // Null / size mismatch / non-finite floats must be rejected safely.
        // SAFETY: Explicit null pointer test.
        let res_null = unsafe { halo_bridge_submit_audio_beat(std::ptr::null()) };
        assert_eq!(res_null, HaloBridgeStatus::NullPointer as i32);

        let valid_beat = HaloAudioBeatSnapshot {
            struct_size: size_of::<HaloAudioBeatSnapshot>() as u32,
            phase: 12.5,
            bloom: 0.75,
            energy: 0.62,
            beat_pulse: 0.91,
            bpm: 128.0,
            is_playing: 1,
            reserved: [0; 7],
        };
        let mut wrong_size = valid_beat;
        wrong_size.struct_size = 8;
        // SAFETY: Valid stack struct reference.
        let res_wrong = unsafe { halo_bridge_submit_audio_beat(&wrong_size) };
        assert_eq!(res_wrong, HaloBridgeStatus::InvalidArgument as i32);

        for bad_val in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            let mut bad_beat = valid_beat;
            bad_beat.beat_pulse = bad_val;
            // SAFETY: Valid stack struct reference.
            let res_bad = unsafe { halo_bridge_submit_audio_beat(&bad_beat) };
            assert_eq!(res_bad, HaloBridgeStatus::InvalidArgument as i32);
        }

        // Valid beat accepted silently while overlay stays disabled & hidden.
        // SAFETY: Valid stack struct reference.
        let res_ok = unsafe { halo_bridge_submit_audio_beat(&valid_beat) };
        assert_eq!(res_ok, HaloBridgeStatus::Ok as i32);
        assert_eq!(halo_bridge_is_lyrics_overlay_visible(), 0);
        {
            let guard = BRIDGE_STATE.lock().unwrap();
            let s = guard.as_ref().unwrap();
            assert!(s.audio_beat.is_playing);
            assert!((s.audio_beat.bpm - 128.0).abs() < f32::EPSILON);
            assert!((s.audio_beat.phase - 12.5).abs() < f32::EPSILON);
        }

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn stage1_overlay_abi_thread_ownership_fault_recovery_and_stale_audio_rejection() {
        use std::mem::{align_of, offset_of};

        assert_eq!(size_of::<HaloOverlayDiagnostics>(), 176);
        assert_eq!(align_of::<HaloOverlayDiagnostics>(), 8);
        assert_eq!(offset_of!(HaloOverlayDiagnostics, overlay_thread_id), 24);
        assert_eq!(
            offset_of!(HaloOverlayDiagnostics, shutdown_duration_us),
            168
        );

        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        let now = monotonic_now_ns();
        let mut snap = base_snapshot(1);
        snap.track_generation = 42;
        snap.observed_monotonic_ns = now;
        snap.position_anchor_monotonic_ns = now;
        snap.position_100ns = 1_500 * 10_000;
        assert_eq!(
            // SAFETY: Valid stack snapshot reference for synchronous FFI call.
            unsafe { halo_bridge_submit_snapshot(&snap) },
            HaloBridgeStatus::Ok as i32
        );
        let lrc = "[00:01.00]Hello <00:02.00>GPU <00:04.00>World\n[00:06.00]Next Line";
        assert_eq!(
            // SAFETY: Valid UTF-8 slices for synchronous FFI call.
            unsafe {
                halo_bridge_submit_synthetic_lyrics(42, 2, make_slice("lastwave"), make_slice(lrc))
            },
            HaloBridgeStatus::Ok as i32
        );

        assert_eq!(
            halo_bridge_set_lyrics_enabled(1),
            HaloBridgeStatus::Ok as i32
        );

        // Submit audio beat while visible, then inject one-shot device loss via C ABI (5 = ForceDeviceRemovedOnce).
        let valid_audio = HaloAudioBeatSnapshot {
            struct_size: size_of::<HaloAudioBeatSnapshot>() as u32,
            phase: 1.0,
            bloom: 0.4,
            energy: 0.5,
            beat_pulse: 0.8,
            bpm: 120.0,
            is_playing: 1,
            reserved: [0; 7],
        };
        assert_eq!(
            // SAFETY: Valid stack audio beat snapshot reference.
            unsafe { halo_bridge_submit_audio_beat(&valid_audio) },
            HaloBridgeStatus::Ok as i32
        );

        let mut diag =
            HaloOverlayDiagnostics::from_snapshot(&OverlayDiagnosticsSnapshot::default());
        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while std::time::Instant::now() < deadline {
            assert_eq!(
                // SAFETY: Valid writable stack diagnostics struct pointer.
                unsafe { halo_bridge_get_overlay_diagnostics(&mut diag) },
                HaloBridgeStatus::Ok as i32
            );
            if diag.present_count >= 1 && diag.is_visible == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        assert_ne!(diag.overlay_thread_id, 0);
        assert_eq!(diag.hwnd_owner_thread_id, diag.overlay_thread_id);
        assert_eq!(diag.is_visible, 1);
        assert_eq!(diag.is_click_through_verified, 1);
        assert_eq!(diag.is_capture_allowed, 1);
        assert!(matches!(diag.active_backend, 1..=3));

        if matches!(diag.active_backend, 1 | 2) {
            // Inject one-shot device loss via C ABI and verify recovery.
            assert_eq!(
                halo_bridge_inject_overlay_fault(5),
                HaloBridgeStatus::Ok as i32
            );
            let rec_deadline = std::time::Instant::now() + Duration::from_millis(2000);
            while std::time::Instant::now() < rec_deadline {
                assert_eq!(
                    // SAFETY: Valid writable stack diagnostics struct pointer.
                    unsafe { halo_bridge_get_overlay_diagnostics(&mut diag) },
                    HaloBridgeStatus::Ok as i32
                );
                if diag.device_recovery_attempts >= 1 && diag.is_visible == 1 {
                    break;
                }
                thread::sleep(Duration::from_millis(15));
            }
            assert!(diag.device_recovery_attempts >= 1);
        } else {
            eprintln!(
                "Note: GPU DirectComposition unavailable on this host (backend={}, reason={}); skipping DXGI device-removal C ABI recovery check.",
                diag.active_backend, diag.fallback_reason
            );
        }

        // Forced Classic fallback via C ABI switches or preserves backend cleanly.
        assert_eq!(
            halo_bridge_set_forced_lyrics_fallback(1),
            HaloBridgeStatus::Ok as i32
        );
        let fb_deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while std::time::Instant::now() < fb_deadline {
            assert_eq!(
                // SAFETY: Valid writable stack diagnostics struct pointer.
                unsafe { halo_bridge_get_overlay_diagnostics(&mut diag) },
                HaloBridgeStatus::Ok as i32
            );
            if diag.active_backend == 3 && diag.is_visible == 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(diag.active_backend, 3);
        assert_eq!(diag.is_visible, 1);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn stage2_spectrum_abi_artwork_gating_and_diagnostics() {
        use std::mem::{align_of, offset_of};

        assert_eq!(size_of::<HaloArtworkSnapshot>(), 80);
        assert_eq!(align_of::<HaloArtworkSnapshot>(), 8);
        assert_eq!(offset_of!(HaloArtworkSnapshot, pixels_ptr), 32);
        assert_eq!(offset_of!(HaloArtworkSnapshot, deep_rgba), 64);
        assert_eq!(size_of::<HaloSpectrumDiagnostics>(), 112);
        assert_eq!(align_of::<HaloSpectrumDiagnostics>(), 8);

        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        let now = monotonic_now_ns();
        let mut snap = base_snapshot(1);
        snap.track_generation = 100;
        snap.observed_monotonic_ns = now;
        snap.position_anchor_monotonic_ns = now;
        assert_eq!(
            // SAFETY: Valid stack snapshot.
            unsafe { halo_bridge_submit_snapshot(&snap) },
            HaloBridgeStatus::Ok as i32
        );

        // Stale artwork (gen 99 < 100) rejected.
        let small = vec![120u8; 256 * 256 * 4];
        let stale_art = HaloArtworkSnapshot {
            struct_size: size_of::<HaloArtworkSnapshot>() as u32,
            pixel_format: 0,
            track_generation: 99,
            source_width: 800,
            source_height: 800,
            decoded_width: 256,
            decoded_height: 256,
            pixels_ptr: small.as_ptr(),
            pixels_len: small.len(),
            hot_rgba: [1.0, 0.3, 0.2, 1.0],
            deep_rgba: [0.1, 0.05, 0.05, 1.0],
        };
        assert_eq!(
            // SAFETY: Valid stack struct & pixel slice.
            unsafe { halo_bridge_submit_track_artwork(&stale_art) },
            HaloBridgeStatus::StaleSnapshot as i32
        );

        // < 600px artwork triggers palette scrim without uploading HD texture.
        let below_thresh = HaloArtworkSnapshot {
            track_generation: 100,
            source_width: 256,
            source_height: 256,
            ..stale_art
        };
        assert_eq!(
            // SAFETY: Valid stack struct & pixel slice.
            unsafe { halo_bridge_submit_track_artwork(&below_thresh) },
            HaloBridgeStatus::Ok as i32
        );

        // Diagnostic test surface exercises typography, atlas, glow, card cache & glass shell.
        assert_eq!(
            halo_bridge_set_spectrum_diagnostic_surface(1),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_lyrics_enabled(1),
            HaloBridgeStatus::Ok as i32
        );

        let mut ov = HaloOverlayDiagnostics::from_snapshot(&OverlayDiagnosticsSnapshot::default());
        let mut spec =
            HaloSpectrumDiagnostics::from_snapshot(&OverlayDiagnosticsSnapshot::default());
        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while std::time::Instant::now() < deadline {
            assert_eq!(
                // SAFETY: Valid stack diagnostics struct.
                unsafe { halo_bridge_get_overlay_diagnostics(&mut ov) },
                HaloBridgeStatus::Ok as i32
            );
            assert_eq!(
                // SAFETY: Valid stack diagnostics struct.
                unsafe { halo_bridge_get_spectrum_diagnostics(&mut spec) },
                HaloBridgeStatus::Ok as i32
            );
            let gpu_ready = matches!(ov.active_backend, 1 | 2)
                && spec.sprite_atlas_bytes > 0
                && spec.word_glow_cache_bytes > 0;
            let fb_ready = ov.active_backend == 3 && ov.present_count >= 1 && ov.is_visible == 1;
            if gpu_ready || fb_ready {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }
        assert_eq!(ov.is_visible, 1);
        assert!(ov.present_count >= 1);
        if matches!(ov.active_backend, 1 | 2) {
            assert!(spec.sprite_atlas_bytes > 0, "spec={spec:?}");
            assert_eq!(spec.artwork_display_mode, 1); // BelowThresholdPaletteScrim
            assert_eq!(spec.artwork_width, 0);
        } else {
            eprintln!(
                "Note: GPU DirectComposition unavailable on this host (backend={}, reason={}); skipping GPU sprite atlas/glow cache assertion.",
                ov.active_backend, ov.fallback_reason
            );
        }

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn stage3_mirage_abi_styles_pause_seek_and_profiling() {
        use std::mem::{align_of, offset_of};

        assert_eq!(size_of::<HaloMirageDiagnostics>(), 96);
        assert_eq!(align_of::<HaloMirageDiagnostics>(), 8);
        assert_eq!(offset_of!(HaloMirageDiagnostics, active_mirage_mode), 4);
        assert_eq!(
            offset_of!(HaloMirageDiagnostics, last_reconstruction_us),
            88
        );

        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        // Public selector accepts implemented styles (0, 1, 4, 5, 6) and rejects reserved 2..=3.
        for unimpl_id in 2..=3 {
            assert_eq!(
                halo_bridge_set_lyrics_style(unimpl_id),
                HaloBridgeStatus::InvalidArgument as i32
            );
        }
        for impl_id in [0, 1, 4, 5, 6] {
            assert_eq!(
                halo_bridge_set_lyrics_style(impl_id),
                HaloBridgeStatus::Ok as i32
            );
        }
        assert_eq!(
            halo_bridge_set_classic_enhanced(1),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_classic_enhanced(0),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_lyrics_style(0), HaloBridgeStatus::Ok as i32);
        for impl_id in [0, 1, 4, 5, 6] {
            assert_eq!(
                halo_bridge_set_lyrics_style(impl_id),
                HaloBridgeStatus::Ok as i32
            );
        }
        assert_eq!(
            halo_bridge_set_classic_enhanced(1),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_classic_enhanced(0),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_lyrics_style(0), HaloBridgeStatus::Ok as i32);

        // Diagnostic selector accepts 0 (classic/enhanced), 1 (Constellation), 4 (Code), 5 (NativeDesign), 6 (NativeNotifs),
        // and rejects reserved GPU-shader IDs 2..=3 cleanly.
        for bad_diag in [2, 3, 99] {
            assert_eq!(
                halo_bridge_set_mirage_diagnostic_mode(bad_diag, 0),
                HaloBridgeStatus::InvalidArgument as i32
            );
        }

        let now = monotonic_now_ns();
        let mut snap = base_snapshot(1);
        snap.track_generation = 300;
        snap.observed_monotonic_ns = now;
        snap.position_anchor_monotonic_ns = now;
        snap.position_100ns = 1_500 * 10_000;
        assert_eq!(
            // SAFETY: Valid stack snapshot reference.
            unsafe { halo_bridge_submit_snapshot(&snap) },
            HaloBridgeStatus::Ok as i32
        );

        let lrc = "[00:01.00]<00:01.00>Hello <00:01.50>👍🏽 <00:02.00>👨‍👩‍👧‍👦\n[00:04.00]مرحبا بالعالم\n[00:07.00]Driving down the city road";
        assert_eq!(
            // SAFETY: Valid UTF-8 slices for synchronous FFI call.
            unsafe {
                halo_bridge_submit_synthetic_lyrics(300, 2, make_slice("lastwave"), make_slice(lrc))
            },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            halo_bridge_set_lyrics_enabled(1),
            HaloBridgeStatus::Ok as i32
        );

        let mut ov = HaloOverlayDiagnostics::from_snapshot(&OverlayDiagnosticsSnapshot::default());
        let deadline = std::time::Instant::now() + Duration::from_millis(2000);
        while std::time::Instant::now() < deadline {
            assert_eq!(
                // SAFETY: Valid stack struct pointer.
                unsafe { halo_bridge_get_overlay_diagnostics(&mut ov) },
                HaloBridgeStatus::Ok as i32
            );
            if ov.is_visible == 1 && ov.present_count >= 1 {
                break;
            }
            thread::sleep(Duration::from_millis(15));
        }

        let mut mirage =
            HaloMirageDiagnostics::from_snapshot(&OverlayDiagnosticsSnapshot::default());
        if matches!(ov.active_backend, 1 | 2) {
            for (style_id, enhanced, expected_mode) in [
                (0, 1u8, 1i32),
                (1, 0u8, 7i32),
                (4, 0u8, 4i32),
                (6, 0u8, 6i32),
                (5, 0u8, 5i32),
            ] {
                let base_frames = if mirage.active_mirage_mode == expected_mode {
                    mirage.mirage_frame_count
                } else {
                    0
                };
                assert_eq!(
                    halo_bridge_set_mirage_diagnostic_mode(style_id, enhanced),
                    HaloBridgeStatus::Ok as i32
                );
                let m_deadline = std::time::Instant::now() + Duration::from_millis(2000);
                while std::time::Instant::now() < m_deadline {
                    assert_eq!(
                        // SAFETY: Valid stack struct pointer.
                        unsafe { halo_bridge_get_mirage_diagnostics(&mut mirage) },
                        HaloBridgeStatus::Ok as i32
                    );
                    if mirage.active_mirage_mode == expected_mode
                        && mirage.mirage_frame_count >= base_frames + 3
                    {
                        break;
                    }
                    thread::sleep(Duration::from_millis(15));
                }
                assert_eq!(mirage.active_mirage_mode, expected_mode);
                assert!(
                    mirage.mirage_frame_count >= base_frames + 3,
                    "mirage={mirage:?}"
                );
            }
            assert!(mirage.cold_cpu_render_us > 0, "mirage={mirage:?}");
        }

        assert_eq!(
            halo_bridge_set_mirage_diagnostic_mode(-1, 0),
            HaloBridgeStatus::Ok as i32
        );

        // Phase 2D.4.1C: 30+ consecutive mid-song restarts back to 0:00 (same track_generation)
        // plus backward/forward & paused seeks must immediately reset position and Constellation state.
        assert_eq!(halo_bridge_set_lyrics_style(1), HaloBridgeStatus::Ok as i32);
        let mut seq = snap.snapshot_seq;
        let mut base_t = monotonic_now_ns();
        for restart_idx in 0..32u64 {
            seq += 1;
            base_t += 200_000_000;
            snap.snapshot_seq = seq;
            snap.playback_status = HaloPlaybackStatus::Playing as i32;
            snap.position_100ns = 55_000 * 10_000;
            snap.observed_monotonic_ns = base_t;
            snap.position_anchor_monotonic_ns = base_t;
            snap.event_flags = HALO_EVENT_SEEK_DISCONTINUITY | HALO_EVENT_POSITION_UPDATE;
            assert_eq!(
                // SAFETY: Valid stack snapshot reference.
                unsafe { halo_bridge_submit_snapshot(&snap) },
                HaloBridgeStatus::Ok as i32
            );

            seq += 1;
            base_t += 50_000_000;
            snap.snapshot_seq = seq;
            snap.playback_status = HaloPlaybackStatus::Playing as i32;
            snap.position_100ns = 0;
            snap.observed_monotonic_ns = base_t;
            snap.position_anchor_monotonic_ns = base_t;
            snap.event_flags = if restart_idx % 2 == 0 {
                HALO_EVENT_SEEK_DISCONTINUITY | HALO_EVENT_POSITION_UPDATE
            } else {
                HALO_EVENT_POSITION_UPDATE
            };
            assert_eq!(
                // SAFETY: Valid stack snapshot reference.
                unsafe { halo_bridge_submit_snapshot(&snap) },
                HaloBridgeStatus::Ok as i32
            );
            let eval_restart = query_overlay_sync_eval(
                {
                    let guard = BRIDGE_STATE.lock().unwrap();
                    guard.as_ref().unwrap().init_epoch
                },
                base_t,
            );
            assert!(
                eval_restart.effective_position_ms <= 500,
                "restart #{restart_idx} failed to reset position: {}",
                eval_restart.effective_position_ms
            );
        }

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }

    #[test]
    fn provider_roster_selection_and_auto_switching() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_set_offline_mode(1), HaloBridgeStatus::Ok as i32);

        let now = monotonic_now_ns();
        let mut snap = base_snapshot(1);
        snap.track_generation = 700;
        snap.observed_monotonic_ns = now;
        snap.position_anchor_monotonic_ns = now;
        assert_eq!(
            // SAFETY: Valid stack snapshot reference.
            unsafe { halo_bridge_submit_snapshot(&snap) },
            HaloBridgeStatus::Ok as i32
        );

        let line_lrc = "[00:01.00]Line synced text";
        let word_lrc = "[00:01.00]<00:01.00>Word <00:01.50>synced <00:02.00>text";
        assert_eq!(
            // SAFETY: Valid UTF-8 slices for synchronous call.
            unsafe {
                halo_bridge_submit_synthetic_lyrics(
                    700,
                    2,
                    make_slice("lrclib"),
                    make_slice(line_lrc),
                )
            },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            // SAFETY: Valid UTF-8 slices for synchronous call.
            unsafe {
                halo_bridge_submit_synthetic_lyrics(
                    700,
                    2,
                    make_slice("lastwave"),
                    make_slice(word_lrc),
                )
            },
            HaloBridgeStatus::Ok as i32
        );

        let mut entries = [HaloProviderEntry {
            provider_id: [0u8; 24],
            availability: 0,
            sync_quality: 0,
            is_active: 0,
            is_preferred: 0,
            reserved: [0u8; 6],
        }; 6];
        let mut count = 0usize;
        let mut is_auto = 0u8;
        assert_eq!(
            // SAFETY: Writable array for 6 entries and valid scalar output pointers.
            unsafe {
                halo_bridge_get_provider_roster(entries.as_mut_ptr(), 6, &mut count, &mut is_auto)
            },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(count, 6);
        assert_eq!(is_auto, 1);

        // Unknown provider ID rejects cleanly.
        assert_eq!(
            // SAFETY: Valid UTF-8 slice.
            unsafe { halo_bridge_set_preferred_provider(make_slice("not_a_provider")) },
            HaloBridgeStatus::InvalidArgument as i32
        );

        // Switching to cached `lrclib` activates line-synced LRCLIB immediately.
        assert_eq!(
            // SAFETY: Valid UTF-8 slice.
            unsafe { halo_bridge_set_preferred_provider(make_slice("lrclib")) },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            // SAFETY: Writable array for 6 entries.
            unsafe {
                halo_bridge_get_provider_roster(entries.as_mut_ptr(), 6, &mut count, &mut is_auto)
            },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(is_auto, 0);
        let lrclib_entry = entries
            .iter()
            .find(|e| e.provider_id.starts_with(b"lrclib\0"))
            .unwrap();
        assert_eq!(lrclib_entry.is_active, 1);
        assert_eq!(lrclib_entry.is_preferred, 1);
        assert_eq!(lrclib_entry.availability, HALO_PROVIDER_AVAILABLE);
        assert_eq!(lrclib_entry.sync_quality, SyncQuality::Line as i32);

        // Switching back to Auto restores best available (word-synced `lastwave`).
        assert_eq!(
            // SAFETY: Valid empty slice.
            unsafe { halo_bridge_set_preferred_provider(make_slice("")) },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(
            // SAFETY: Writable array for 6 entries.
            unsafe {
                halo_bridge_get_provider_roster(entries.as_mut_ptr(), 6, &mut count, &mut is_auto)
            },
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(is_auto, 1);
        let lw_entry = entries
            .iter()
            .find(|e| e.provider_id.starts_with(b"lastwave\0"))
            .unwrap();
        assert_eq!(lw_entry.is_active, 1);
        assert_eq!(lw_entry.sync_quality, SyncQuality::Word as i32);

        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }
}
