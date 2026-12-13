//! Halo Desktop C ABI FFI bridge (`halo-bridge`).
//!
//! Phase 2A — Nexus: Provides an explicitly versioned, panic-contained, thread-safe
//! interoperability boundary between the C++20 host application and future Rust subsystems.

use std::mem::size_of;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

/// ABI major version (incremented on breaking layout or signature changes).
pub const HALO_BRIDGE_ABI_VERSION_MAJOR: u32 = 1;
/// ABI minor version (incremented on backwards-compatible additions).
pub const HALO_BRIDGE_ABI_VERSION_MINOR: u32 = 0;
/// Packed ABI version: `(MAJOR << 16) | MINOR`.
pub const HALO_BRIDGE_ABI_VERSION: u32 =
    (HALO_BRIDGE_ABI_VERSION_MAJOR << 16) | HALO_BRIDGE_ABI_VERSION_MINOR;

/// Upper bound on borrowed UTF-8 strings accepted across FFI (64 KiB) to guard against invalid lengths.
const MAX_FFI_STRING_BYTES: usize = 64 * 1024;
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

#[derive(Debug)]
struct BridgeState {
    init_epoch: u64,
    has_snapshot: bool,
    snapshots_accepted: u64,
    snapshots_rejected_stale: u64,
    snapshots_rejected_invalid: u64,
    track_change_count: u64,
    session_change_count: u64,
    seek_discontinuity_count: u64,
    latest: StoredSnapshot,
}

impl BridgeState {
    fn new(init_epoch: u64) -> Self {
        Self {
            init_epoch,
            has_snapshot: false,
            snapshots_accepted: 0,
            snapshots_rejected_stale: 0,
            snapshots_rejected_invalid: 0,
            track_change_count: 0,
            session_change_count: 0,
            seek_discontinuity_count: 0,
            latest: StoredSnapshot::new(),
        }
    }
}

static INIT_EPOCH_COUNTER: AtomicU64 = AtomicU64::new(0);
static BRIDGE_STATE: Mutex<Option<BridgeState>> = Mutex::new(None);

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
    #[allow(clippy::absurd_extreme_comparisons)]
    let minor_ok = minor <= HALO_BRIDGE_ABI_VERSION_MINOR;
    major == HALO_BRIDGE_ABI_VERSION_MAJOR && minor_ok
}

/// Validates and borrows a UTF-8 string slice from an FFI descriptor.
///
/// # Safety
/// If `slice.len > 0`, `slice.ptr` must point to at least `slice.len` readable bytes
/// valid for the duration of this synchronous call.
unsafe fn read_utf8_slice<'a>(slice: HaloUtf8Slice) -> Result<&'a str, HaloBridgeStatus> {
    if slice.len == 0 {
        return Ok("");
    }
    if slice.ptr.is_null() {
        return Err(HaloBridgeStatus::NullPointer);
    }
    if slice.len > MAX_FFI_STRING_BYTES {
        return Err(HaloBridgeStatus::InvalidArgument);
    }
    // SAFETY: Non-null pointer validated, `slice.len` bounded to `MAX_FFI_STRING_BYTES`,
    // and caller contract guarantees buffer validity for the synchronous duration of the call.
    let bytes = unsafe { std::slice::from_raw_parts(slice.ptr, slice.len) };
    std::str::from_utf8(bytes).map_err(|_| HaloBridgeStatus::InvalidUtf8)
}

/// Copies UTF-8 string `src` into caller-provided `dst_buf` up to `dst_cap` bytes and
/// optionally writes full byte length into `out_len`.
///
/// # Safety
/// - If `dst_cap > 0`, `dst_buf` must be non-null and writable for `dst_cap` bytes.
/// - If `out_len` is non-null, it must be properly aligned and writable.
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
            // SAFETY: Non-null `dst_buf` has capacity `dst_cap >= copy_len`; `src_bytes` and `dst_buf` do not overlap.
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

/// Initializes the Rust bridge subsystem if not yet initialized.
///
/// Repeated calls while initialized validate ABI compatibility and succeed idempotently.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_init(expected_abi_version: u32) -> i32 {
    ffi_guard(|| {
        if !check_abi_compatible(expected_abi_version) {
            return HaloBridgeStatus::AbiMismatch;
        }

        let mut guard = match BRIDGE_STATE.lock() {
            Ok(g) => g,
            Err(_) => return HaloBridgeStatus::Poisoned,
        };

        if guard.is_none() {
            let epoch = INIT_EPOCH_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
            *guard = Some(BridgeState::new(epoch));
        }

        HaloBridgeStatus::Ok
    })
}

/// Shuts down the Rust bridge subsystem and releases all owned state.
///
/// Idempotent: calling when already shut down returns `HALO_BRIDGE_OK`.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_shutdown() -> i32 {
    ffi_guard(|| {
        match BRIDGE_STATE.lock() {
            Ok(mut guard) => {
                *guard = None;
                HaloBridgeStatus::Ok
            }
            Err(poisoned) => {
                // Clear poisoned state during explicit shutdown so re-initialization can recover cleanly.
                let mut guard = poisoned.into_inner();
                *guard = None;
                BRIDGE_STATE.clear_poison();
                HaloBridgeStatus::Ok
            }
        }
    })
}

/// Returns `1` if the bridge subsystem is initialized, `0` otherwise.
#[unsafe(no_mangle)]
pub extern "C" fn halo_bridge_is_initialized() -> u8 {
    catch_unwind(AssertUnwindSafe(|| match BRIDGE_STATE.lock() {
        Ok(guard) => u8::from(guard.is_some()),
        Err(_) => 0,
    }))
    .unwrap_or_default()
}

/// Submits a playback snapshot from C++ into the Rust subsystem.
///
/// # Safety
/// - `snapshot` must point to a valid, initialized `HaloPlaybackSnapshot` for the duration of this call.
/// - Any string slice with `len > 0` inside `snapshot` must reference valid UTF-8 memory for this call.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_submit_snapshot(snapshot: *const HaloPlaybackSnapshot) -> i32 {
    ffi_guard(|| {
        if snapshot.is_null() {
            return HaloBridgeStatus::NullPointer;
        }

        // SAFETY: Checked non-null; caller guarantees pointer validity for synchronous call.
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

        // SAFETY: `snap` is valid for this call; `read_utf8_slice` checks null pointers and length bounds.
        let session_str = match unsafe { read_utf8_slice(snap.session_id) } {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };
        // SAFETY: Same lifetime and bounds validation as above.
        let title_str = match unsafe { read_utf8_slice(snap.title) } {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };
        // SAFETY: Same lifetime and bounds validation as above.
        let artist_str = match unsafe { read_utf8_slice(snap.artist) } {
            Ok(s) => s,
            Err(e) => {
                state.snapshots_rejected_invalid += 1;
                return e;
            }
        };
        // SAFETY: Same lifetime and bounds validation as above.
        let album_str = match unsafe { read_utf8_slice(snap.album) } {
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
        if explicit_track_change || metadata_changed {
            state.track_change_count += 1;
        }

        if (snap.event_flags & HALO_EVENT_SEEK_DISCONTINUITY) != 0 {
            state.seek_discontinuity_count += 1;
        }

        // Reuse String capacities without per-call heap reallocation when capacity suffices.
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

        state.has_snapshot = true;
        state.snapshots_accepted += 1;

        HaloBridgeStatus::Ok
    })
}

/// Copies diagnostic counters and scalar fields from the latest snapshot into `out_diag`.
///
/// # Safety
/// `out_diag` must point to a writable `HaloBridgeDiagnostics` with `struct_size` set to
/// `sizeof(HaloBridgeDiagnostics)`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn halo_bridge_get_diagnostics(out_diag: *mut HaloBridgeDiagnostics) -> i32 {
    ffi_guard(|| {
        if out_diag.is_null() {
            return HaloBridgeStatus::NullPointer;
        }

        // SAFETY: Checked non-null; caller guarantees valid aligned `HaloBridgeDiagnostics`.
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
/// - Any non-zero `*_cap` requires its corresponding `*_buf` to be non-null and writable for `*_cap` bytes.
/// - Any non-null `out_*_len` pointer must be aligned and writable.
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

        // SAFETY: Output pointers and capacities checked per `write_utf8_output` safety contract.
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
        // SAFETY: Output pointers and capacities checked per `write_utf8_output` safety contract.
        let s2 =
            unsafe { write_utf8_output(&state.latest.title, title_buf, title_cap, out_title_len) };
        if s2 != HaloBridgeStatus::Ok {
            return s2;
        }
        // SAFETY: Output pointers and capacities checked per `write_utf8_output` safety contract.
        let s3 = unsafe {
            write_utf8_output(&state.latest.artist, artist_buf, artist_cap, out_artist_len)
        };
        if s3 != HaloBridgeStatus::Ok {
            return s3;
        }
        // SAFETY: Output pointers and capacities checked per `write_utf8_output` safety contract.
        unsafe { write_utf8_output(&state.latest.album, album_buf, album_cap, out_album_len) }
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

        // Valid init and idempotent repeat init.
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );
        assert_eq!(halo_bridge_is_initialized(), 1);
        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert_eq!(diag.initialized, 1);
        let epoch1 = diag.init_epoch;

        // Shutdown and re-init cleanly increments epoch.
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

        // Submit play/pause + seek discontinuity snapshot.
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
    fn rejects_invalid_inputs_bad_utf8_and_stale_snapshots() {
        let _guard = TEST_LOCK.lock().unwrap();
        let _ = halo_bridge_shutdown();

        // Submitting before init returns NotInitialized.
        let snap = base_snapshot(1);
        assert_eq!(submit_safe(&snap), HaloBridgeStatus::NotInitialized as i32);

        assert_eq!(
            halo_bridge_init(HALO_BRIDGE_ABI_VERSION),
            HaloBridgeStatus::Ok as i32
        );

        // Null pointer rejection.
        // SAFETY: Deliberately testing null pointer guard.
        let null_submit = unsafe { halo_bridge_submit_snapshot(std::ptr::null()) };
        assert_eq!(null_submit, HaloBridgeStatus::NullPointer as i32);
        // SAFETY: Deliberately testing null pointer guard.
        let null_diag = unsafe { halo_bridge_get_diagnostics(std::ptr::null_mut()) };
        assert_eq!(null_diag, HaloBridgeStatus::NullPointer as i32);

        // Invalid UTF-8 bytes rejection.
        let bad_bytes: [u8; 3] = [0xFF, 0xFE, 0x80];
        let mut bad_utf8 = base_snapshot(1);
        bad_utf8.title = HaloUtf8Slice {
            ptr: bad_bytes.as_ptr(),
            len: bad_bytes.len(),
        };
        assert_eq!(submit_safe(&bad_utf8), HaloBridgeStatus::InvalidUtf8 as i32);

        // Null pointer with non-zero len rejection.
        let mut null_slice = base_snapshot(1);
        null_slice.artist = HaloUtf8Slice {
            ptr: std::ptr::null(),
            len: 5,
        };
        assert_eq!(
            submit_safe(&null_slice),
            HaloBridgeStatus::NullPointer as i32
        );

        // Invalid struct_size & negative position & bad playback rate & seq=0.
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

        // Accept seq=10, then reject stale seq=9 and duplicate seq=10.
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

        let mut snap = base_snapshot(1);
        snap.validity_flags = HALO_VALID_STATUS; // Title/artist/album/duration/pos/rate unavailable
        snap.event_flags = HALO_EVENT_SESSION_CLEARED;
        snap.playback_status = HaloPlaybackStatus::Closed as i32;
        snap.duration_100ns = -1; // Ignored because HALO_VALID_DURATION is unset
        snap.playback_rate = 0.0; // Ignored because HALO_VALID_PLAYBACK_RATE is unset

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

        std::thread::scope(|scope| {
            for t in 0..4u64 {
                scope.spawn(move || {
                    for i in 1..=50u64 {
                        let seq = i + t * 10;
                        let mut snap = base_snapshot(seq);
                        let title = format!("Track-{seq}");
                        snap.title = make_slice(&title);
                        let res = submit_safe(&snap);
                        assert!(
                            res == HaloBridgeStatus::Ok as i32
                                || res == HaloBridgeStatus::StaleSnapshot as i32
                        );
                        let mut diag = HaloBridgeDiagnostics::empty();
                        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
                    }
                });
            }
        });

        let mut diag = HaloBridgeDiagnostics::empty();
        assert_eq!(diag_safe(&mut diag), HaloBridgeStatus::Ok as i32);
        assert!(diag.snapshots_accepted >= 1);
        assert_eq!(halo_bridge_shutdown(), HaloBridgeStatus::Ok as i32);
    }
}
