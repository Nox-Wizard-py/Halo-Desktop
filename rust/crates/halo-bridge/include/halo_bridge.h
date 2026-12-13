#pragma once

#include <stddef.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

// Explicit ABI semantic version (Major.Minor).
// Breaking layout/signature changes bump MAJOR; backwards-compatible additions bump MINOR.
#define HALO_BRIDGE_ABI_VERSION_MAJOR 1u
#define HALO_BRIDGE_ABI_VERSION_MINOR 0u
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

// Query compiled Rust ABI version ((MAJOR << 16) | MINOR). Thread-safe, lock-free.
uint32_t halo_bridge_abi_version(void);

// Initialize or verify initialization of the Rust bridge subsystem.
// Rejects incompatible ABI versions with HALO_BRIDGE_ERR_ABI_MISMATCH.
// Idempotent across repeated calls with matching ABI; re-initializes cleanly after shutdown.
int32_t halo_bridge_init(uint32_t expected_abi_version);

// Shut down the Rust bridge subsystem and release all owned state.
// Safe and idempotent to call multiple times or before init.
int32_t halo_bridge_shutdown(void);

// Returns 1 if initialized, 0 otherwise.
uint8_t halo_bridge_is_initialized(void);

// Submit a playback snapshot from authoritative C++ GSMTC state.
// Copies all valid UTF-8 strings synchronously; never retains caller pointers.
int32_t halo_bridge_submit_snapshot(const HaloPlaybackSnapshot* snapshot);

// Retrieve current bridge diagnostic counters and latest stored snapshot scalars.
int32_t halo_bridge_get_diagnostics(HaloBridgeDiagnostics* out_diag);

// Copy latest stored UTF-8 metadata into caller-owned buffers.
// Any channel may pass NULL buffer / 0 capacity; out_*_len (if non-NULL) always receives full UTF-8 byte length.
int32_t halo_bridge_copy_metadata(
    uint8_t* session_buf, size_t session_cap, size_t* out_session_len,
    uint8_t* title_buf,   size_t title_cap,   size_t* out_title_len,
    uint8_t* artist_buf,  size_t artist_cap,  size_t* out_artist_len,
    uint8_t* album_buf,   size_t album_cap,   size_t* out_album_len
);

#ifdef __cplusplus
}
#endif
