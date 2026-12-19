#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Explicit ABI semantic version (Major.Minor).
// Breaking layout/signature changes bump MAJOR; backwards-compatible additions bump MINOR.
#define HALO_BRIDGE_ABI_VERSION_MAJOR 1u
#define HALO_BRIDGE_ABI_VERSION_MINOR 8u
#define HALO_BRIDGE_ABI_VERSION ((HALO_BRIDGE_ABI_VERSION_MAJOR << 16) | HALO_BRIDGE_ABI_VERSION_MINOR)

// Status codes returned across the C ABI (explicit int32_t representation).
typedef enum HaloBridgeStatus {
    HALO_BRIDGE_OK = 0,
    HALO_BRIDGE_ERR_NULL_POINTER = 1,
    HALO_BRIDGE_ERR_INVALID_ARGUMENT = 2,
    HALO_BRIDGE_ERR_INVALID_UTF8 = 3,
    HALO_BRIDGE_ERR_NOT_INITIALIZED = 4,
    HALO_BRIDGE_ERR_ABI_MISMATCH = 5,
    HALO_BRIDGE_ERR_STALE_SNAPSHOT = 6,
    HALO_BRIDGE_ERR_PANIC = 7,
    HALO_BRIDGE_ERR_POISONED = 8
} HaloBridgeStatus;

// Playback state values (explicit int32_t representation).
typedef enum HaloPlaybackStatus {
    HALO_PLAYBACK_UNKNOWN = 0,
    HALO_PLAYBACK_CLOSED = 1,
    HALO_PLAYBACK_OPENED = 2,
    HALO_PLAYBACK_CHANGING = 3,
    HALO_PLAYBACK_STOPPED = 4,
    HALO_PLAYBACK_PLAYING = 5,
    HALO_PLAYBACK_PAUSED = 6
} HaloPlaybackStatus;

// Snapshot field validity bitmask (for HaloPlaybackSnapshot.validity_flags).
typedef enum HaloValidityFlags {
    HALO_VALID_SESSION_ID    = (1u << 0),
    HALO_VALID_TITLE         = (1u << 1),
    HALO_VALID_ARTIST        = (1u << 2),
    HALO_VALID_ALBUM         = (1u << 3),
    HALO_VALID_DURATION      = (1u << 4),
    HALO_VALID_POSITION      = (1u << 5),
    HALO_VALID_PLAYBACK_RATE = (1u << 6),
    HALO_VALID_STATUS        = (1u << 7),
    HALO_VALID_CAN_SEEK      = (1u << 8)
} HaloValidityFlags;

// Event/transition bitmask (for HaloPlaybackSnapshot.event_flags).
typedef enum HaloSnapshotEventFlags {
    HALO_EVENT_NONE               = 0u,
    HALO_EVENT_SESSION_CHANGED    = (1u << 0),
    HALO_EVENT_TRACK_CHANGED      = (1u << 1),
    HALO_EVENT_PLAY_STATE_CHANGED = (1u << 2),
    HALO_EVENT_SEEK_DISCONTINUITY = (1u << 3),
    HALO_EVENT_POSITION_UPDATE    = (1u << 4),
    HALO_EVENT_SESSION_CLEARED    = (1u << 5)
} HaloSnapshotEventFlags;

// Phase 2B Lyrics Engine status codes.
typedef enum HaloLyricsStatus {
    HALO_LYRICS_IDLE = 0,
    HALO_LYRICS_LOADING = 1,
    HALO_LYRICS_READY = 2,
    HALO_LYRICS_INSTRUMENTAL = 3,
    HALO_LYRICS_NOT_FOUND = 4,
    HALO_LYRICS_OFFLINE_MISS = 5,
    HALO_LYRICS_CANCELLED = 6,
    HALO_LYRICS_ERROR = 7
} HaloLyricsStatus;

// Synchronization quality granularity.
typedef enum HaloSyncQuality {
    HALO_SYNC_NONE = 0,
    HALO_SYNC_UNSYNCHRONIZED = 1,
    HALO_SYNC_LINE = 2,
    HALO_SYNC_WORD = 3,
    HALO_SYNC_SYLLABLE = 4
} HaloSyncQuality;

// Playback clock confidence state.
typedef enum HaloClockConfidence {
    HALO_CLOCK_UNAVAILABLE = 0,
    HALO_CLOCK_STALE = 1,
    HALO_CLOCK_INTERPOLATED = 2,
    HALO_CLOCK_AUTHORITATIVE = 3
} HaloClockConfidence;

// Lyrics Rendering Style identifiers (Stage 0 reserves 0..=6; 0=Classic, 1=Constellation, 4=Code, 5=NativeDesign, 6=NativeNotifs enabled).
// Submitting unimplemented IDs 2..=3 or unknown values returns HALO_BRIDGE_ERR_INVALID_ARGUMENT.
typedef enum HaloLyricsStyleKind {
    HALO_LYRICS_STYLE_CLASSIC = 0,
    HALO_LYRICS_STYLE_CONSTELLATION = 1,
    HALO_LYRICS_STYLE_FISHEYE = 2,
    HALO_LYRICS_STYLE_FISHEYE_VISUAL = 3,
    HALO_LYRICS_STYLE_CODE = 4,
    HALO_LYRICS_STYLE_NATIVE_DESIGN = 5,
    HALO_LYRICS_STYLE_NATIVE_NOTIFS = 6
} HaloLyricsStyleKind;

// Format kind for synthetic/testing injection across FFI.
typedef enum HaloLyricsFormatKind {
    HALO_FORMAT_AUTO = 0,
    HALO_FORMAT_PLAIN_TEXT = 1,
    HALO_FORMAT_LRC = 2,
    HALO_FORMAT_TTML = 3,
    HALO_FORMAT_LASTWAVE_JSON = 4
} HaloLyricsFormatKind;

// Borrowed UTF-8 string slice passed from C++ to Rust.
// Ownership: caller retains ownership; pointers are only read synchronously during the FFI call.
// If len == 0, ptr may be NULL or non-NULL (represents empty string).
// If len > 0, ptr must point to at least `len` valid UTF-8 bytes.
typedef struct HaloUtf8Slice {
    const uint8_t* ptr;
    size_t len;
} HaloUtf8Slice;

// Authoritative playback snapshot submitted from C++ (GSMTC) to Rust.
// Units & clock semantics:
// - duration_100ns & position_100ns: 100-nanosecond ticks (1 second = 10,000,000 ticks), matching WinRT TimeSpan.
// - observed_monotonic_ns: process-local monotonic steady_clock timestamp in nanoseconds at snapshot construction.
// - position_anchor_monotonic_ns: monotonic timestamp in nanoseconds when position_100ns was anchored.
// - playback_rate: nominal rate multiplier (valid when > 0.0 and finite, with HALO_VALID_PLAYBACK_RATE set).
typedef struct HaloPlaybackSnapshot {
    uint32_t struct_size;
    uint32_t validity_flags;
    uint32_t event_flags;
    int32_t playback_status;
    uint64_t snapshot_seq;
    uint64_t track_generation;
    uint64_t observed_monotonic_ns;
    uint64_t position_anchor_monotonic_ns;
    int64_t duration_100ns;
    int64_t position_100ns;
    double playback_rate;
    HaloUtf8Slice session_id;
    HaloUtf8Slice title;
    HaloUtf8Slice artist;
    HaloUtf8Slice album;
} HaloPlaybackSnapshot;

// Fixed-size POD diagnostic snapshot copied out to caller-owned memory.
typedef struct HaloBridgeDiagnostics {
    uint32_t struct_size;
    uint32_t abi_version;
    uint8_t initialized;
    uint8_t has_snapshot;
    uint8_t reserved[2];
    int32_t playback_status;
    uint32_t validity_flags;
    uint32_t event_flags;
    uint64_t init_epoch;
    uint64_t snapshots_accepted;
    uint64_t snapshots_rejected_stale;
    uint64_t snapshots_rejected_invalid;
    uint64_t track_change_count;
    uint64_t session_change_count;
    uint64_t seek_discontinuity_count;
    uint64_t last_snapshot_seq;
    uint64_t last_track_generation;
    uint64_t last_observed_monotonic_ns;
    uint64_t last_position_anchor_monotonic_ns;
    int64_t last_duration_100ns;
    int64_t last_position_100ns;
    double last_playback_rate;
} HaloBridgeDiagnostics;

// Fixed-size POD readout combining clock estimation, active lyrics synchronization,
// and orchestration diagnostics (160 bytes, 8-byte aligned).
typedef struct HaloLyricsState {
    uint32_t struct_size;
    int32_t lyrics_status;
    int32_t sync_quality;
    int32_t timing_provenance;
    int32_t clock_confidence;
    int32_t reconcile_mode;
    uint8_t is_advancing;
    uint8_t in_instrumental;
    uint8_t cache_hit;
    uint8_t offline_mode;
    float match_confidence;
    float primary_line_progress;
    float active_token_progress;
    int32_t primary_line_index;
    int32_t previous_line_index;
    int32_t next_line_index;
    int32_t active_token_index;
    uint32_t line_count;
    uint32_t active_line_count;
    uint64_t track_generation;
    uint64_t estimated_position_ms;
    uint64_t effective_position_ms;
    uint64_t authoritative_position_ms;
    uint64_t snapshot_age_ms;
    int64_t clock_correction_ms;
    int64_t global_offset_ms;
    uint64_t requests_started;
    uint64_t requests_cancelled;
    uint64_t stale_results_discarded;
    uint64_t cache_hits;
    uint64_t cache_misses;
} HaloLyricsState;

// POD snapshot mirroring C++ WASAPI `lumn::audio::AudioRenderState` (32 bytes, 4-byte aligned).
// Actual field semantics from `MusicSyncClock::Tick`:
// - phase: monotonically accumulated perimeter shader phase [0.0, +inf), frozen when paused (NOT [0,1) musical beat phase).
// - bloom: transient surge envelope [0.0, 1.0] driven by peak/baseline detector (0.0 when paused or silent).
// - energy: asymmetric fast-attack / smooth-release normalized WASAPI RMS energy envelope [0.0, 1.0].
// - beat_pulse: instantaneous Gaussian beat transient [0.0, 1.0] (0.0 when paused or silent).
// - bpm: smoothed EMA tempo estimate in beats per minute (default 120.0; beat-locked range [30.0, 240.0]).
// - is_playing: 1 when active audio signal & playback run together, 0 when paused or silent >= 1.5s.
typedef struct HaloAudioBeatSnapshot {
    uint32_t struct_size;
    float phase;
    float bloom;
    float energy;
    float beat_pulse;
    float bpm;
    uint8_t is_playing;
    uint8_t reserved[7];
} HaloAudioBeatSnapshot;

// Active Stage 1 overlay renderer backend classification.
typedef enum HaloOverlayBackend {
    HALO_OVERLAY_BACKEND_NONE = 0,
    HALO_OVERLAY_BACKEND_GPU_HARDWARE_DCOMP = 1,
    HALO_OVERLAY_BACKEND_GPU_WARP_DCOMP = 2,
    HALO_OVERLAY_BACKEND_CLASSIC_FALLBACK = 3
} HaloOverlayBackend;

// Presentation state of the dedicated Rust overlay thread.
typedef enum HaloPresentationState {
    HALO_PRESENT_HIDDEN = 0,
    HALO_PRESENT_IDLE_STATIC = 1,
    HALO_PRESENT_PRESENTING = 2,
    HALO_PRESENT_FALLBACK = 3,
    HALO_PRESENT_DEVICE_RECOVERING = 4,
    HALO_PRESENT_SHUT_DOWN = 5
} HaloPresentationState;

// Deterministic fault injection modes (`GpuFaultInjection`) for verification harnesses.
typedef enum HaloOverlayFault {
    HALO_OVERLAY_FAULT_NONE = 0,
    HALO_OVERLAY_FAULT_HARDWARE_FAIL = 1,
    HALO_OVERLAY_FAULT_WARP_FAIL = 2,
    HALO_OVERLAY_FAULT_SWAPCHAIN_FAIL = 3,
    HALO_OVERLAY_FAULT_DCOMP_FAIL = 4,
    HALO_OVERLAY_FAULT_DEVICE_REMOVED_ONCE = 5,
    HALO_OVERLAY_FAULT_DEVICE_REMOVED_PERSISTENT = 6,
    HALO_OVERLAY_FAULT_RESIZE_FAILURE_ONCE = 7
} HaloOverlayFault;

// Fixed-size POD diagnostics reported by the dedicated Rust overlay coordinator (176 bytes, 8-byte aligned).
typedef struct HaloOverlayDiagnostics {
    uint32_t struct_size;
    int32_t active_backend;
    int32_t presentation_state;
    int32_t fallback_reason;
    uint8_t is_visible;
    uint8_t is_click_through_verified;
    uint8_t is_capture_allowed;
    uint8_t force_classic_fallback;
    uint32_t last_fault_injection;
    uint64_t overlay_thread_id;
    uint64_t hwnd_owner_thread_id;
    uint64_t frame_count;
    uint64_t present_count;
    uint64_t last_cpu_render_us;
    uint64_t last_present_wait_us;
    uint64_t min_frame_interval_us;
    uint64_t max_frame_interval_us;
    uint64_t avg_frame_interval_us;
    uint64_t mailbox_updates;
    uint64_t mailbox_coalesced;
    uint64_t hidden_wakeups;
    uint64_t hidden_audio_suppressed;
    uint64_t stale_audio_rejected;
    uint64_t device_recovery_attempts;
    uint64_t dpi_change_count;
    uint64_t gpu_cache_bytes;
    uint64_t swapchain_estimated_bytes;
    uint64_t shutdown_duration_us;
} HaloOverlayDiagnostics;

// Asynchronous decoded GSMTC cover handoff (80 bytes, 8-byte aligned).
// `pixel_format`: 0 = PremulBgra8, 1 = StraightRgba8.
// When `min(source_width, source_height) < 600`, `pixels_ptr`/`pixels_len` may be null/0
// and Rust activates Halo's palette gradient scrim fallback cleanly.
typedef struct HaloArtworkSnapshot {
    uint32_t struct_size;
    uint32_t pixel_format;
    uint64_t track_generation;
    uint32_t source_width;
    uint32_t source_height;
    uint32_t decoded_width;
    uint32_t decoded_height;
    const uint8_t* pixels_ptr;
    size_t pixels_len;
    float hot_rgba[4];
    float deep_rgba[4];
} HaloArtworkSnapshot;

// Stage 2 (Spectrum) internal shared rendering service telemetry (112 bytes, 8-byte aligned).
// Distinguishes explicit cache byte budgets from total driver/swapchain allocations.
typedef struct HaloSpectrumDiagnostics {
    uint32_t struct_size;
    int32_t artwork_display_mode;
    uint32_t artwork_width;
    uint32_t artwork_height;
    uint64_t device_generation;
    uint64_t resource_reconstructions;
    uint64_t hidden_evictions;
    uint64_t text_cache_entries;
    uint64_t text_cache_hits;
    uint64_t text_cache_misses;
    uint64_t sprite_atlas_bytes;
    uint64_t word_glow_cache_bytes;
    uint64_t word_glow_evictions;
    uint64_t settled_card_cache_bytes;
    uint64_t settled_card_evictions;
    uint64_t artwork_cache_bytes;
} HaloSpectrumDiagnostics;

// Stage 3 (Mirage) profiling & style diagnostics (96 bytes, 8-byte aligned).
typedef struct HaloMirageDiagnostics {
    uint32_t struct_size;
    int32_t active_mirage_mode;
    uint64_t mirage_frame_count;
    uint64_t cold_cpu_render_us;
    uint64_t warm_cpu_render_us;
    uint64_t warm_cpu_p95_us;
    uint64_t frame_interval_median_us;
    uint64_t frame_interval_p95_us;
    uint64_t frame_interval_p99_us;
    uint64_t missed_60hz_frames;
    uint64_t missed_120hz_frames;
    uint64_t atlas_upload_count;
    uint64_t last_reconstruction_us;
} HaloMirageDiagnostics;

// Query compiled Rust ABI version ((MAJOR << 16) | MINOR). Thread-safe, lock-free.
uint32_t halo_bridge_abi_version(void);

// Returns shared Windows QPC monotonic clock in nanoseconds.
uint64_t halo_bridge_monotonic_now_ns(void);

// Initialize or verify initialization of the Rust bridge + background lyrics engine.
// Rejects incompatible ABI versions with HALO_BRIDGE_ERR_ABI_MISMATCH.
int32_t halo_bridge_init(uint32_t expected_abi_version);

// Shut down the Rust bridge subsystem, cancel in-flight lookups, join worker threads cleanly.
int32_t halo_bridge_shutdown(void);

// Returns 1 if initialized, 0 otherwise.
uint8_t halo_bridge_is_initialized(void);

// Submit a playback snapshot from authoritative C++ GSMTC state.
// Updates precision clock synchronously and triggers async lyrics retrieval on track change.
int32_t halo_bridge_submit_snapshot(const HaloPlaybackSnapshot* snapshot);

// Retrieve current bridge diagnostic counters and latest stored snapshot scalars.
int32_t halo_bridge_get_diagnostics(HaloBridgeDiagnostics* out_diag);

// Copy latest stored UTF-8 metadata into caller-owned buffers.
int32_t halo_bridge_copy_metadata(
    uint8_t* session_buf, size_t session_cap, size_t* out_session_len,
    uint8_t* title_buf,   size_t title_cap,   size_t* out_title_len,
    uint8_t* artist_buf,  size_t artist_cap,  size_t* out_artist_len,
    uint8_t* album_buf,   size_t album_cap,   size_t* out_album_len
);

// Evaluate playback clock & active lyric synchronization at `now_monotonic_ns` (0 = query QPC).
int32_t halo_bridge_get_lyrics_state(uint64_t now_monotonic_ns, HaloLyricsState* out_state);

// Copy current active provider ID, primary lyric line UTF-8, and active word/syllable UTF-8.
int32_t halo_bridge_copy_lyrics_diagnostics(
    uint64_t now_monotonic_ns,
    uint8_t* provider_buf, size_t provider_cap, size_t* out_provider_len,
    uint8_t* line_buf,     size_t line_cap,     size_t* out_line_len,
    uint8_t* word_buf,     size_t word_cap,     size_t* out_word_len
);

// Configure global lyrics timing offset in milliseconds (+ms = lyrics appear earlier).
int32_t halo_bridge_set_lyrics_offset_ms(int64_t offset_ms);

// Toggle offline-only mode (1 = cache only, 0 = online providers enabled).
int32_t halo_bridge_set_offline_mode(uint8_t offline);

// Inject synthetic lyrics for a track generation (testing & headless verification harness).
int32_t halo_bridge_submit_synthetic_lyrics(
    uint64_t track_generation,
    int32_t format_kind,
    HaloUtf8Slice provider_id,
    HaloUtf8Slice payload
);

// Enable or disable the Rust native lyrics overlay surface (0 = hidden/paused rendering, 1 = active).
int32_t halo_bridge_set_lyrics_enabled(uint8_t enabled);

// Select the active Rust lyrics rendering style (HALO_LYRICS_STYLE_*).
int32_t halo_bridge_set_lyrics_style(int32_t style_kind);

// Enable (`1`) or disable (`0`) Classic Enhanced progressive word glow when `HALO_LYRICS_STYLE_CLASSIC` is selected.
int32_t halo_bridge_set_classic_enhanced(uint8_t enabled);

// Update and render the native Rust lyrics overlay when enabled and synchronized state changed.
int32_t halo_bridge_update_lyrics_overlay(uint64_t now_monotonic_ns);

// Returns 1 if the native Rust lyrics overlay window is currently visible, 0 otherwise.
uint8_t halo_bridge_is_lyrics_overlay_visible(void);

// Submit latest C++ WASAPI AudioRenderState snapshot cleanly (never allocates or wakes hidden overlay).
int32_t halo_bridge_submit_audio_beat(const HaloAudioBeatSnapshot* snapshot);

// Retrieve dedicated Rust overlay thread & DirectComposition diagnostics snapshot.
int32_t halo_bridge_get_overlay_diagnostics(HaloOverlayDiagnostics* out_diag);

// Diagnostic toggle to force Classic V0.1 layered-window fallback (`1`) or allow GPU path (`0`).
int32_t halo_bridge_set_forced_lyrics_fallback(uint8_t force_fallback);

// Diagnostic fault injection (`HALO_OVERLAY_FAULT_*`) for automated GPU device-loss recovery tests.
int32_t halo_bridge_inject_overlay_fault(int32_t fault_kind);

// Submit generation-validated GSMTC decoded artwork or palette scrim metadata asynchronously.
int32_t halo_bridge_submit_track_artwork(const HaloArtworkSnapshot* artwork);

// Retrieve Stage 2 shared typography, sprite atlas, cache, and artwork diagnostics.
int32_t halo_bridge_get_spectrum_diagnostics(HaloSpectrumDiagnostics* out_diag);

// Diagnostic test-surface toggle exercising Stage 2 shared GPU services without exposing a public style.
int32_t halo_bridge_set_spectrum_diagnostic_surface(uint8_t enabled);

// Internal diagnostic override for Stage 3 Mirage styles (`style_id = -1` clears override;
// accepts `0` with `classic_enhanced`, `4` Code, `5` Native Design, `6` Native Notifs).
int32_t halo_bridge_set_mirage_diagnostic_mode(int32_t style_id, uint8_t classic_enhanced);

// Per-provider availability state for the Lyrics Studio provider selector.
typedef enum HaloProviderAvailability {
    HALO_PROVIDER_IDLE = 0,
    HALO_PROVIDER_LOADING = 1,
    HALO_PROVIDER_AVAILABLE = 2,
    HALO_PROVIDER_INSTRUMENTAL = 3,
    HALO_PROVIDER_UNAVAILABLE = 4
} HaloProviderAvailability;

// Fixed-size POD entry describing one configured lyrics provider for the active track (40 bytes).
typedef struct HaloProviderEntry {
    uint8_t provider_id[24];
    int32_t availability;
    int32_t sync_quality;
    uint8_t is_active;
    uint8_t is_preferred;
    uint8_t reserved[6];
} HaloProviderEntry;

// Retrieve Stage 3 Mirage profiling and frame-pacing diagnostics.
int32_t halo_bridge_get_mirage_diagnostics(HaloMirageDiagnostics* out_diag);

// Copy current per-provider availability entries for the active track generation.
int32_t halo_bridge_get_provider_roster(
    HaloProviderEntry* out_entries,
    size_t max_entries,
    size_t* out_count,
    uint8_t* out_is_auto
);

// Select a preferred lyrics provider by UTF-8 ID (empty slice = Auto best-available mode).
int32_t halo_bridge_set_preferred_provider(HaloUtf8Slice provider_id);

// Request a non-disruptive background availability probe for all roster providers on the active track.
int32_t halo_bridge_probe_lyrics_providers(void);

// Enable (1) or disable (0) blurred song cover art behind fullscreen lyrics styles.
int32_t halo_bridge_set_cover_art_backdrop(uint8_t enabled);

#ifdef __cplusplus
}
#endif
