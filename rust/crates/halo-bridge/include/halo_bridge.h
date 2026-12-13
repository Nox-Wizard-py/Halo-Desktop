#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Explicit ABI semantic version (Major.Minor).
// Breaking layout/signature changes bump MAJOR; backwards-compatible additions bump MINOR.
#define HALO_BRIDGE_ABI_VERSION_MAJOR 1u
#define HALO_BRIDGE_ABI_VERSION_MINOR 2u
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

// Phase 2C Lyrics Rendering Style identifier.
typedef enum HaloLyricsStyleKind {
    HALO_LYRICS_STYLE_CLASSIC = 0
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

// Update and render the native Rust lyrics overlay when enabled and synchronized state changed.
int32_t halo_bridge_update_lyrics_overlay(uint64_t now_monotonic_ns);

// Returns 1 if the native Rust lyrics overlay window is currently visible, 0 otherwise.
uint8_t halo_bridge_is_lyrics_overlay_visible(void);

#ifdef __cplusplus
}
#endif
