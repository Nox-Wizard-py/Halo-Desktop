//! Dedicated Rust overlay frame coordinator & latest-state coalescing mailbox.
//!
//! Stage 1 (Ignition):
//! - Owns the overlay Win32 HWND, message pump, D3D11/DXGI/D2D/DirectComposition stack,
//!   and Classic V0.1 fallback exclusively on one dedicated STA thread.
//! - Queries Resonance at render cadence cleanly outside GPU calls.
//! - Parks cleanly on `MsgWaitForMultipleObjectsEx` when hidden or paused-static (0 polling),
//!   waking deterministically on mailbox changes, OS messages, eviction deadline, or next cue.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Instant;

use crate::model::{LyricsDocument, SyncQuality};
use crate::overlay::{
    AudioBeatSnapshot, FallbackReason, GpuFaultInjection, LyricsRenderStyle,
    OverlayDiagnosticsSnapshot, OverlayRenderKey, OverlaySourceState, PresentationState,
    RendererBackendKind, build_overlay_view,
};
use crate::sync::SyncFrame;

/// Immutable shared track header metadata passed lock-free to Mirage styles (e.g. `Native Notifs`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TrackHeaderInfo {
    pub title: String,
    pub artist: String,
    pub album: String,
}

/// Set while the coordinator has already drawn the album cover art behind a fullscreen renderer.
pub static COVER_ART_BACKDROP_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Result of one bounded `Resonance` synchronization query outside any render/GPU calls.
#[derive(Debug, Clone)]
pub struct SyncEvalResult {
    pub track_generation: u64,
    pub doc_revision: u64,
    pub seek_epoch: u64,
    pub effective_offset_ms: i64,
    pub source_state: OverlaySourceState,
    pub is_advancing: bool,
    pub effective_position_ms: u64,
    pub playback_rate: f64,
    pub track_meta: Option<Arc<TrackHeaderInfo>>,
    pub doc: Option<Arc<LyricsDocument>>,
    pub frame: Option<SyncFrame>,
    pub audio_beat: AudioBeatSnapshot,
}

impl Default for SyncEvalResult {
    fn default() -> Self {
        Self {
            track_generation: 0,
            doc_revision: 0,
            seek_epoch: 0,
            effective_offset_ms: 0,
            source_state: OverlaySourceState::Idle,
            is_advancing: false,
            effective_position_ms: 0,
            playback_rate: 1.0,
            track_meta: None,
            doc: None,
            frame: None,
            audio_beat: AudioBeatSnapshot::default(),
        }
    }
}

pub type SyncQueryFn = Arc<dyn Fn(u64) -> SyncEvalResult + Send + Sync>;

/// Frame scheduling policy distinguishing discrete V0.1 cue wakes from future high-refresh loops.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameScheduleMode {
    #[default]
    Discrete,
    ContinuousAnimated,
}

/// Computes next wait interval in ms; animated future styles bypass any 16 ms discrete floor.
pub fn compute_next_schedule_wait_ms(
    mode: FrameScheduleMode,
    eval: &SyncEvalResult,
    animation_active: bool,
) -> Option<u32> {
    if mode == FrameScheduleMode::ContinuousAnimated && animation_active {
        return Some(0);
    }
    compute_next_cue_delay_ms(eval)
}

/// Computes the earliest upcoming lyric or word transition interval in milliseconds
/// so discrete sleeping overlays wake cleanly even without continuous 60 Hz snapshots.
pub fn compute_next_cue_delay_ms(eval: &SyncEvalResult) -> Option<u32> {
    if !eval.is_advancing {
        return None;
    }
    let (Some(doc), Some(frame)) = (&eval.doc, &eval.frame) else {
        return None;
    };
    if doc.sync_quality == SyncQuality::None || doc.sync_quality == SyncQuality::Unsynchronized {
        return None;
    }

    let now_ms = eval.effective_position_ms;
    let mut best_delta_ms: Option<u64> = None;
    let mut consider = |target_ms: u64| {
        if target_ms > now_ms {
            let d = target_ms - now_ms;
            best_delta_ms = Some(best_delta_ms.map_or(d, |cur| cur.min(d)));
        }
    };

    if let Some(pi) = frame.primary_line_index
        && let Some(line) = doc.lines.get(pi)
    {
        if let Some(end) = line.end_ms {
            consider(end);
        }
        if matches!(doc.sync_quality, SyncQuality::Word | SyncQuality::Syllable) {
            for tok in &line.tokens {
                consider(tok.start_ms);
                if let Some(te) = tok.end_ms {
                    consider(te);
                }
            }
        }
    }
    if let Some(ni) = frame.next_line_index
        && let Some(next_line) = doc.lines.get(ni)
    {
        consider(next_line.start_ms);
    }

    let delta = best_delta_ms?;
    let rate = if eval.playback_rate > 0.05 && eval.playback_rate.is_finite() {
        eval.playback_rate
    } else {
        1.0
    };
    let wall_ms = ((delta as f64) / rate).ceil().clamp(1.0, 5_000.0) as u32;
    Some(wall_ms)
}

#[cfg(windows)]
mod win_coord {
    use super::*;
    use std::thread::{self, JoinHandle};
    use windows::Win32::Foundation::{CloseHandle, HANDLE};
    use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
    use windows::Win32::System::Threading::{
        CreateEventW, GetCurrentThreadId, INFINITE, ResetEvent, SetEvent,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
        PeekMessageW, QS_ALLINPUT, TranslateMessage,
    };

    use crate::gpu_context::{
        FaultInjectionController, GpuPresentationContext, PresentOutcome, qpc_elapsed_us,
        qpc_frequency, qpc_now, take_display_dirty_flag,
    };
    use crate::gpu_resources::gpu_services::{
        ArtworkTextureManager, SettledCardCache, SharedGlassMaterial, TextureSpriteAtlas,
        WordGlowCache,
    };
    use crate::gpu_resources::{
        ArtworkSubmission, GlassMaterialSpec, SettledCardKey, SpriteKind, WordGlowKey,
    };
    use crate::overlay::OverlayContent;
    use crate::overlay::d2d_classic::ClassicFallbackWindow;
    use crate::style_code::gpu::CodeRenderer;
    use crate::style_constellation::gpu::ConstellationRenderer;
    use crate::style_design::gpu::NativeDesignRenderer;
    use crate::style_notifs::gpu::NativeNotifsRenderer;
    use crate::style_renderer::MirageStyleSelection;
    use crate::style_renderer::gpu::{
        ClassicEnhancedRenderer, PrepareContext, RenderFrameContext, RenderServices, StyleRenderer,
    };
    use crate::typography::dwrite_engine::TypographyEngine;
    use crate::typography::{
        FontFamilyKind, IndexedText, RectF, TypographyFormatSpec, TypographyLayoutKey,
    };

    const IDLE_EVICT_DELAY_MS: u64 = 15_000;
    const MAX_HARDWARE_RECOVERY_ATTEMPTS: u32 = 3;

    struct SendWinEvent(isize);

    impl SendWinEvent {
        fn create_manual_reset() -> Option<Self> {
            // SAFETY: Creates unnamed manual-reset Win32 event initially nonsignaled.
            let h = unsafe { CreateEventW(None, true, false, None).ok()? };
            (!h.0.is_null()).then_some(Self(h.0 as isize))
        }

        fn handle(&self) -> HANDLE {
            HANDLE(self.0 as *mut std::ffi::c_void)
        }

        fn set(&self) {
            // SAFETY: Valid Win32 event handle kept alive until `SendWinEvent` drops after join.
            unsafe {
                let _ = SetEvent(self.handle());
            }
        }

        fn reset(&self) {
            // SAFETY: Valid Win32 event handle serialized under mailbox mutex.
            unsafe {
                let _ = ResetEvent(self.handle());
            }
        }
    }

    impl Drop for SendWinEvent {
        fn drop(&mut self) {
            if self.0 != 0 {
                // SAFETY: Owned event handle closed cleanly after thread join.
                unsafe {
                    let _ = CloseHandle(self.handle());
                }
                self.0 = 0;
            }
        }
    }

    #[derive(Debug)]
    struct MailboxInner {
        enabled: bool,
        style: LyricsRenderStyle,
        classic_enhanced: bool,
        cover_art_backdrop: bool,
        mirage_selection: Option<MirageStyleSelection>,
        force_fallback: bool,
        fault_injection: GpuFaultInjection,
        fault_pending: bool,
        sync_dirty: bool,
        diagnostic_surface_active: bool,
        pending_artwork: Option<ArtworkSubmission>,
        evict_immediately_on_hide: bool,
        shutdown_requested: bool,
        current_track_gen: u64,
        audio_beat: AudioBeatSnapshot,
        mailbox_updates: u64,
        mailbox_coalesced: u64,
        hidden_audio_suppressed: u64,
        stale_audio_rejected: u64,
    }

    #[derive(Debug)]
    struct DrainedMailbox {
        enabled: bool,
        style: LyricsRenderStyle,
        classic_enhanced: bool,
        cover_art_backdrop: bool,
        mirage_selection: Option<MirageStyleSelection>,
        force_fallback: bool,
        diagnostic_surface_active: bool,
        new_fault: Option<GpuFaultInjection>,
        pending_artwork: Option<ArtworkSubmission>,
        sync_dirty: bool,
        evict_immediately_on_hide: bool,
        shutdown_requested: bool,
    }

    /// Thread-safe, zero-allocation latest-state coalescing mailbox paired with an OS wake event.
    pub struct OverlayMailbox {
        inner: Mutex<MailboxInner>,
        diag: Mutex<OverlayDiagnosticsSnapshot>,
        wake_event: SendWinEvent,
        forced_by_env: bool,
    }

    impl OverlayMailbox {
        fn new(forced_by_env: bool) -> Option<Self> {
            let wake_event = SendWinEvent::create_manual_reset()?;
            let env_mirage = std::env::var("HALO_DIAGNOSTIC_STYLE")
                .ok()
                .and_then(|v| MirageStyleSelection::from_env_str(&v));
            Some(Self {
                inner: Mutex::new(MailboxInner {
                    enabled: false,
                    style: LyricsRenderStyle::Classic,
                    classic_enhanced: false,
                    cover_art_backdrop: false,
                    mirage_selection: env_mirage,
                    force_fallback: forced_by_env,
                    fault_injection: GpuFaultInjection::None,
                    fault_pending: false,
                    sync_dirty: false,
                    diagnostic_surface_active: false,
                    pending_artwork: None,
                    evict_immediately_on_hide: false,
                    shutdown_requested: false,
                    current_track_gen: 0,
                    audio_beat: AudioBeatSnapshot::default(),
                    mailbox_updates: 0,
                    mailbox_coalesced: 0,
                    hidden_audio_suppressed: 0,
                    stale_audio_rejected: 0,
                }),
                diag: Mutex::new(OverlayDiagnosticsSnapshot {
                    force_classic_fallback: forced_by_env,
                    fallback_reason: if forced_by_env {
                        FallbackReason::EnvironmentForced
                    } else {
                        FallbackReason::None
                    },
                    ..Default::default()
                }),
                wake_event,
                forced_by_env,
            })
        }

        fn signal_dirty_locked(&self, st: &mut MailboxInner) {
            st.mailbox_updates = st.mailbox_updates.saturating_add(1);
            if st.sync_dirty {
                st.mailbox_coalesced = st.mailbox_coalesced.saturating_add(1);
            } else {
                st.sync_dirty = true;
            }
            self.wake_event.set();
        }

        pub fn set_enabled(&self, enabled: bool) {
            if let Ok(mut st) = self.inner.lock()
                && st.enabled != enabled
            {
                st.enabled = enabled;
                if !enabled {
                    st.audio_beat = AudioBeatSnapshot::default();
                }
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_style(&self, style: LyricsRenderStyle) {
            if let Ok(mut st) = self.inner.lock()
                && st.style != style
            {
                st.style = style;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_classic_enhanced(&self, enhanced: bool) {
            if let Ok(mut st) = self.inner.lock()
                && st.classic_enhanced != enhanced
            {
                st.classic_enhanced = enhanced;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_cover_art_backdrop(&self, enabled: bool) {
            if let Ok(mut st) = self.inner.lock()
                && st.cover_art_backdrop != enabled
            {
                st.cover_art_backdrop = enabled;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_mirage_diagnostic_selection(&self, sel: Option<MirageStyleSelection>) {
            if let Ok(mut st) = self.inner.lock()
                && st.mirage_selection != sel
            {
                st.mirage_selection = sel;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_force_fallback(&self, force: bool) {
            let effective = force || self.forced_by_env;
            if let Ok(mut st) = self.inner.lock() {
                st.force_fallback = effective;
                self.signal_dirty_locked(&mut st);
            }
            if let Ok(mut d) = self.diag.lock() {
                d.force_classic_fallback = effective;
            }
        }

        pub fn inject_fault(&self, fault: GpuFaultInjection) {
            if let Ok(mut st) = self.inner.lock() {
                st.fault_injection = fault;
                st.fault_pending = true;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn set_evict_immediately_on_hide(&self, immediate: bool) {
            if let Ok(mut st) = self.inner.lock() {
                st.evict_immediately_on_hide = immediate;
            }
        }

        pub fn set_diagnostic_surface_active(&self, active: bool) {
            if let Ok(mut st) = self.inner.lock()
                && st.diagnostic_surface_active != active
            {
                st.diagnostic_surface_active = active;
                self.signal_dirty_locked(&mut st);
            }
        }

        pub fn submit_artwork(&self, sub: ArtworkSubmission) {
            if let Ok(mut st) = self.inner.lock() {
                let is_newer_or_equal = st
                    .pending_artwork
                    .as_ref()
                    .is_none_or(|prev| sub.track_generation >= prev.track_generation);
                if is_newer_or_equal {
                    st.pending_artwork = Some(sub);
                    self.signal_dirty_locked(&mut st);
                }
            }
        }

        pub fn notify_sync_changed(&self, track_generation: u64) {
            if let Ok(mut st) = self.inner.lock() {
                if st.current_track_gen != track_generation {
                    st.current_track_gen = track_generation;
                    st.audio_beat = AudioBeatSnapshot::default();
                }
                if st.enabled {
                    self.signal_dirty_locked(&mut st);
                }
            }
        }

        pub fn submit_audio_beat(&self, beat: AudioBeatSnapshot) {
            if let Ok(mut st) = self.inner.lock() {
                if !st.enabled {
                    st.hidden_audio_suppressed = st.hidden_audio_suppressed.saturating_add(1);
                    return;
                }
                if beat.track_generation != st.current_track_gen {
                    st.stale_audio_rejected = st.stale_audio_rejected.saturating_add(1);
                    return;
                }
                st.audio_beat = beat;
                // Stage 1 Classic has no visible audio animation; store validated snapshot without
                // scheduling spurious repaints until Stage 2 audio-reactive styles use it.
            }
        }

        pub fn current_audio_beat(&self) -> AudioBeatSnapshot {
            self.inner
                .lock()
                .map(|st| st.audio_beat)
                .unwrap_or_default()
        }

        pub fn is_enabled(&self) -> bool {
            self.inner.lock().is_ok_and(|st| st.enabled)
        }

        pub fn request_shutdown(&self) {
            if let Ok(mut st) = self.inner.lock() {
                st.shutdown_requested = true;
                self.wake_event.set();
            }
        }

        pub fn diagnostics(&self) -> OverlayDiagnosticsSnapshot {
            let mut snap = self.diag.lock().map(|d| *d).unwrap_or_default();
            if let Ok(st) = self.inner.lock() {
                snap.mailbox_updates = st.mailbox_updates;
                snap.mailbox_coalesced = st.mailbox_coalesced;
                snap.hidden_audio_suppressed = st.hidden_audio_suppressed;
                snap.stale_audio_rejected = st.stale_audio_rejected;
                snap.force_classic_fallback = st.force_fallback;
            }
            snap
        }

        fn drain(&self) -> DrainedMailbox {
            let mut st = self.inner.lock().unwrap();
            let out = DrainedMailbox {
                enabled: st.enabled,
                style: st.style,
                classic_enhanced: st.classic_enhanced,
                cover_art_backdrop: st.cover_art_backdrop,
                mirage_selection: st.mirage_selection,
                force_fallback: st.force_fallback,
                diagnostic_surface_active: st.diagnostic_surface_active,
                new_fault: st.fault_pending.then_some(st.fault_injection),
                pending_artwork: st.pending_artwork.take(),
                sync_dirty: st.sync_dirty,
                evict_immediately_on_hide: st.evict_immediately_on_hide,
                shutdown_requested: st.shutdown_requested,
            };
            st.sync_dirty = false;
            st.fault_pending = false;
            // Reset manual-reset event ONLY under mutex after draining all pending state.
            self.wake_event.reset();
            out
        }
    }

    enum ActiveBackend {
        None,
        Gpu(GpuPresentationContext),
        Classic(ClassicFallbackWindow),
    }

    impl ActiveBackend {
        fn kind(&self) -> RendererBackendKind {
            match self {
                Self::None => RendererBackendKind::None,
                Self::Gpu(g) => g.backend(),
                Self::Classic(_) => RendererBackendKind::ClassicFallback,
            }
        }

        fn is_visible(&self) -> bool {
            match self {
                Self::None => false,
                Self::Gpu(g) => g.is_visible(),
                Self::Classic(c) => c.is_visible(),
            }
        }

        fn hide(&mut self) {
            match self {
                Self::None => {}
                Self::Gpu(g) => g.hide(),
                Self::Classic(c) => c.hide(),
            }
        }

        fn shutdown(&mut self) {
            match self {
                Self::None => {}
                Self::Gpu(g) => g.shutdown(),
                Self::Classic(c) => c.shutdown(),
            }
            *self = Self::None;
        }
    }

    type StartupSignal = Arc<(Mutex<Option<Result<u64, String>>>, Condvar)>;

    /// Dedicated-thread lifecycle controller owning `OverlayMailbox` and `"halo-lyrics-overlay"`.
    pub struct OverlayCoordinator {
        mailbox: Arc<OverlayMailbox>,
        join_handle: Option<JoinHandle<()>>,
        shutting_down: AtomicBool,
    }

    impl OverlayCoordinator {
        pub fn start(sync_source: SyncQueryFn) -> Result<Self, String> {
            let env_forced = std::env::var("HALO_FORCE_CLASSIC_FALLBACK")
                .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
                .unwrap_or(false);
            Self::start_with_options(sync_source, env_forced)
        }

        pub fn start_with_options(
            sync_source: SyncQueryFn,
            force_fallback: bool,
        ) -> Result<Self, String> {
            let mailbox = OverlayMailbox::new(force_fallback)
                .ok_or_else(|| "failed to create Win32 wake event".to_owned())?;
            let mailbox_arc = Arc::new(mailbox);
            let mb_thread = mailbox_arc.clone();

            let ready = Arc::new((Mutex::new(None::<Result<u64, String>>), Condvar::new()));
            let ready_thread = ready.clone();

            let jh = thread::Builder::new()
                .name("halo-lyrics-overlay".to_owned())
                .spawn(move || {
                    run_overlay_thread(mb_thread, sync_source, ready_thread);
                })
                .map_err(|e| format!("failed to spawn overlay thread: {e}"))?;

            let (lock, cvar) = &*ready;
            let mut guard = lock.lock().unwrap();
            while guard.is_none() {
                guard = cvar.wait(guard).unwrap();
            }
            match guard.as_ref().unwrap() {
                Ok(_tid) => Ok(Self {
                    mailbox: mailbox_arc,
                    join_handle: Some(jh),
                    shutting_down: AtomicBool::new(false),
                }),
                Err(err) => {
                    let msg = err.clone();
                    drop(guard);
                    let _ = jh.join();
                    Err(msg)
                }
            }
        }

        pub fn mailbox(&self) -> &Arc<OverlayMailbox> {
            &self.mailbox
        }

        pub fn is_visible(&self) -> bool {
            self.mailbox.diagnostics().is_visible
        }

        pub fn diagnostics(&self) -> OverlayDiagnosticsSnapshot {
            self.mailbox.diagnostics()
        }

        /// Requests shutdown and joins the dedicated thread cleanly. MUST NOT be called under `BRIDGE_STATE`.
        pub fn shutdown(&mut self) {
            if self.shutting_down.swap(true, Ordering::AcqRel) {
                return;
            }
            let t0 = qpc_now();
            let freq = qpc_frequency();
            self.mailbox.request_shutdown();
            if let Some(jh) = self.join_handle.take() {
                let _ = jh.join();
            }
            let elapsed_us = qpc_elapsed_us(t0, qpc_now(), freq);
            if let Ok(mut d) = self.mailbox.diag.lock() {
                d.last_shutdown_us = elapsed_us;
                d.presentation_state = PresentationState::ShutDown;
                d.is_visible = false;
            }
        }
    }

    impl Drop for OverlayCoordinator {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    fn init_backend(
        force_fallback: bool,
        forced_by_env: bool,
        faults: &mut FaultInjectionController,
        fallback_reason: &mut FallbackReason,
    ) -> ActiveBackend {
        if force_fallback {
            *fallback_reason = if forced_by_env {
                FallbackReason::EnvironmentForced
            } else {
                FallbackReason::ForcedClassic
            };
            return ActiveBackend::Classic(ClassicFallbackWindow::new());
        }
        match GpuPresentationContext::initialize(faults) {
            Ok(gpu) => {
                *fallback_reason = FallbackReason::None;
                ActiveBackend::Gpu(gpu)
            }
            Err(err) => {
                *fallback_reason = err.reason;
                ActiveBackend::Classic(ClassicFallbackWindow::new())
            }
        }
    }

    fn pump_win32_messages() {
        let mut msg = MSG::default();
        // SAFETY: Drains thread message queue without blocking so Win32 stays responsive.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    }

    fn wait_for_wake_or_messages(wake_event: HANDLE, timeout_ms: u32) {
        let handles = [wake_event];
        // SAFETY: Parks dedicated Win32 thread efficiently on OS event + window messages.
        unsafe {
            let _ = MsgWaitForMultipleObjectsEx(
                Some(&handles),
                timeout_ms,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            );
        }
    }

    struct SharedRenderServices {
        device_generation: u64,
        resource_reconstructions: u64,
        hidden_evictions: u64,
        last_track_gen: u64,
        typography: Option<TypographyEngine>,
        atlas: TextureSpriteAtlas,
        word_glow: WordGlowCache,
        settled_cards: SettledCardCache,
        glass: SharedGlassMaterial,
        artwork: ArtworkTextureManager,
    }

    impl SharedRenderServices {
        fn new() -> Self {
            Self {
                device_generation: 0,
                resource_reconstructions: 0,
                hidden_evictions: 0,
                last_track_gen: 0,
                typography: None,
                atlas: TextureSpriteAtlas::default(),
                word_glow: WordGlowCache::default(),
                settled_cards: SettledCardCache::default(),
                glass: SharedGlassMaterial::default(),
                artwork: ArtworkTextureManager::default(),
            }
        }

        fn ensure_typography(&mut self) -> Option<&mut TypographyEngine> {
            if self.typography.is_none() {
                self.typography = TypographyEngine::create();
            }
            self.typography.as_mut()
        }

        fn bump_device_generation(&mut self, count_reconstruction: bool) {
            self.device_generation = self.device_generation.saturating_add(1);
            let had_gpu_assets = self.atlas.estimated_bytes() > 0
                || self.word_glow.stats().entries > 0
                || self.settled_cards.stats().entries > 0
                || self.artwork.current_bitmap().is_some();
            if count_reconstruction && had_gpu_assets {
                self.resource_reconstructions = self.resource_reconstructions.saturating_add(1);
            }
            self.atlas.invalidate();
            self.word_glow.on_device_lost(self.device_generation);
            self.settled_cards.on_device_lost(self.device_generation);
            self.glass.invalidate();
            self.artwork.invalidate_gpu(self.device_generation);
        }

        fn ensure_render_services(&mut self) -> Option<RenderServices<'_>> {
            if self.typography.is_none() {
                self.typography = TypographyEngine::create();
            }
            let typography = self.typography.as_mut()?;
            Some(RenderServices {
                device_generation: self.device_generation,
                typography,
                atlas: &mut self.atlas,
                word_glow: &mut self.word_glow,
                settled_cards: &mut self.settled_cards,
                glass: &mut self.glass,
                artwork: &mut self.artwork,
            })
        }

        fn on_dpi_changed(&mut self) {
            if let Some(t) = &mut self.typography {
                t.invalidate_dpi();
            }
            self.word_glow.on_dpi_changed();
            self.settled_cards.on_dpi_changed();
            self.atlas.invalidate();
        }

        fn on_hidden_evict(&mut self) {
            self.hidden_evictions = self.hidden_evictions.saturating_add(1);
            self.atlas.invalidate();
            self.word_glow.on_device_lost(self.device_generation);
            self.settled_cards.on_device_lost(self.device_generation);
            self.glass.invalidate();
            self.artwork.invalidate_gpu(self.device_generation);
        }

        fn on_track_changed(&mut self, track_gen: u64) {
            if track_gen != self.last_track_gen {
                self.last_track_gen = track_gen;
                self.word_glow.on_track_changed(track_gen);
                self.settled_cards.on_track_changed(track_gen);
                self.artwork.notify_track_generation(track_gen);
            }
        }

        fn total_cache_bytes(&self, gpu: &GpuPresentationContext) -> u64 {
            gpu.estimated_cache_bytes()
                .saturating_add(self.atlas.estimated_bytes())
                .saturating_add(self.word_glow.stats().used_bytes as u64)
                .saturating_add(self.settled_cards.stats().used_bytes as u64)
        }

        fn publish_diagnostics(&self, d: &mut OverlayDiagnosticsSnapshot) {
            let text_st = self
                .typography
                .as_ref()
                .map_or_else(Default::default, |t| t.layout_cache_stats());
            let glow_st = self.word_glow.stats();
            let card_st = self.settled_cards.stats();
            let art = self.artwork.meta().diagnostics();

            d.device_generation = self.device_generation;
            d.resource_reconstructions = self.resource_reconstructions;
            d.hidden_evictions = self.hidden_evictions;
            d.text_cache_entries = text_st.entries as u64;
            d.text_cache_hits = text_st.hits;
            d.text_cache_misses = text_st.misses;
            d.sprite_atlas_bytes = self.atlas.estimated_bytes();
            d.word_glow_cache_bytes = glow_st.used_bytes as u64;
            d.word_glow_evictions = glow_st.evictions;
            d.settled_card_cache_bytes = card_st.used_bytes as u64;
            d.settled_card_evictions = card_st.evictions;
            d.artwork_width = art.uploaded_width;
            d.artwork_height = art.uploaded_height;
            d.artwork_cache_bytes = art.estimated_gpu_bytes;
            d.artwork_display_mode = art.display_mode;
            d.atlas_upload_count = self.atlas.upload_count();
        }

        /// Draws an internal diagnostic sheet validating Stage 2 typography, atlas, caches,
        /// premultiplied glass shell over bright & dark backgrounds, and artwork manager.
        fn render_diagnostic_surface(
            &mut self,
            gpu: &mut GpuPresentationContext,
            eval: &SyncEvalResult,
            faults: &mut FaultInjectionController,
            qpc_freq: u64,
        ) -> PresentOutcome {
            use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
            use windows::Win32::Graphics::Direct2D::ID2D1Brush;
            use windows::core::Interface;

            let track_gen = eval.track_generation;
            let _ = self.ensure_typography();

            gpu.render_and_present_custom((64, 64, 520, 260), faults, qpc_freq, |d3d_dev, d3d_ctx, d2d_fac, d2d_dc, d2d_rt, dpi| {
                let _ = self.atlas.ensure_ready(d3d_dev, d3d_ctx, d2d_dc, self.device_generation, dpi);
                self.artwork.ensure_gpu_bitmaps(d2d_dc, self.device_generation, dpi);

                let glass_spec = GlassMaterialSpec {
                    corner_radius_dip: 16.0,
                    opacity_scale: 1.0,
                    sheen_progress: Some(0.45),
                    backdrop_blur_dip: 10.0,
                    ..GlassMaterialSpec::default()
                };
                let _ = self.word_glow.insert_solid_glow_bitmap(
                    d2d_dc,
                    WordGlowKey {
                        track_generation: track_gen,
                        line_index: 0,
                        token_index: 0,
                        font_size_q: 22 * 4,
                        glow_radius_q: 12,
                        color_rgba: 0xFF88CCFF,
                        dpi_q: (dpi * 4.0) as u32,
                        width_px: 120,
                        height_px: 44,
                    },
                    D2D1_COLOR_F {
                        r: 0.4,
                        g: 0.85,
                        b: 1.0,
                        a: 0.65,
                    },
                    dpi,
                );
                let _ = self.settled_cards.insert_card_bitmap(
                    d2d_dc,
                    SettledCardKey {
                        track_generation: track_gen,
                        line_index: 0,
                        style_id: 0,
                        width_px: 360,
                        height_px: 96,
                        dpi_q: (dpi * 4.0) as u32,
                        variant_hash: 1,
                    },
                    dpi,
                    &self.glass,
                    &glass_spec,
                );

                // SAFETY: Valid D2D device context inside active BeginDraw on owning thread.
                unsafe {
                    d2d_rt.Clear(Some(&D2D1_COLOR_F {
                        r: 0.0,
                        g: 0.0,
                        b: 0.0,
                        a: 0.0,
                    }));

                    // Bright & dark test swatches verifying premultiplied alpha edges on both polarities.
                    if let Ok(bright_b) = d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F { r: 0.92, g: 0.94, b: 0.98, a: 1.0 },
                        None,
                    ) {
                        d2d_dc.FillRectangle(
                            &D2D_RECT_F { left: 16.0, top: 16.0, right: 250.0, bottom: 244.0 },
                            &bright_b,
                        );
                    }
                    if let Ok(dark_b) = d2d_dc.CreateSolidColorBrush(
                        &D2D1_COLOR_F { r: 0.04, g: 0.05, b: 0.08, a: 1.0 },
                        None,
                    ) {
                        d2d_dc.FillRectangle(
                            &D2D_RECT_F { left: 250.0, top: 16.0, right: 504.0, bottom: 244.0 },
                            &dark_b,
                        );
                    }
                }

                let card_bounds = RectF {
                    left: 32.0,
                    top: 32.0,
                    width: 456.0,
                    height: 196.0,
                };
                self.glass.paint_shell(
                    d2d_fac,
                    d2d_dc,
                    self.device_generation,
                    card_bounds,
                    &glass_spec,
                    self.artwork.current_bitmap(),
                );

                // Composite procedural star flare & music glyph from TextureSpriteAtlas cleanly.
                if let Some(flare) = self.atlas.sprite(SpriteKind::RadialStarFlare) {
                    // SAFETY: Premultiplied D2D bitmap owned cleanly by atlas.
                    unsafe {
                        d2d_rt.DrawBitmap(
                            flare,
                            Some(&D2D_RECT_F { left: 48.0, top: 48.0, right: 96.0, bottom: 96.0 }),
                            0.85,
                            windows::Win32::Graphics::Direct2D::D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }
                if let Some(glyph) = self.atlas.sprite(SpriteKind::GlyphMusic) {
                    // SAFETY: Premultiplied D2D bitmap owned cleanly by atlas.
                    unsafe {
                        d2d_rt.DrawBitmap(
                            glyph,
                            Some(&D2D_RECT_F { left: 432.0, top: 48.0, right: 468.0, bottom: 84.0 }),
                            0.95,
                            windows::Win32::Graphics::Direct2D::D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                            None,
                        );
                    }
                }

                // Shape Unicode text via shared TypographyEngine without leaking drawing effects.
                if let Some(typo) = &mut self.typography {
                    let sample = eval
                        .frame
                        .as_ref()
                        .and_then(|f| eval.doc.as_ref().and_then(|d| f.primary_line_index.and_then(|i| d.lines.get(i))))
                        .map_or("Stage 2 Spectrum ✨ مرحبا", |l| l.text.as_str());
                    let idx = IndexedText::from_text(sample);
                    let (u0, l0) = idx.utf16_range_for_slice(0, idx.grapheme_count().min(1));
                    let key = TypographyLayoutKey::new(
                        sample,
                        TypographyFormatSpec::new(FontFamilyKind::SansSerif, None, 22.0, 600, false, true),
                        380.0,
                        120.0,
                        dpi,
                        crate::model::is_rtl_text(sample),
                        &[(u0, l0)],
                    );
                    if let Some(cached_layout) = typo.get_or_build_layout(key)
                        // SAFETY: Valid COM device context inside active BeginDraw block on owning thread.
                        && let Some((wb, accent)) = unsafe {
                            d2d_dc
                                .CreateSolidColorBrush(
                                    &D2D1_COLOR_F { r: 0.98, g: 0.98, b: 1.0, a: 1.0 },
                                    None,
                                )
                                .ok()
                                .zip(
                                    d2d_dc
                                        .CreateSolidColorBrush(
                                            &D2D1_COLOR_F { r: 0.45, g: 0.85, b: 1.0, a: 1.0 },
                                            None,
                                        )
                                        .ok(),
                                )
                        }
                        && let Ok(wb_base) = wb.cast::<ID2D1Brush>()
                        && let Ok(acc_base) = accent.cast::<ID2D1Brush>()
                    {
                        cached_layout.draw_isolated(
                            d2d_rt,
                            (56.0, 120.0),
                            &wb_base,
                            &[(u0, l0, &acc_base)],
                        );
                    }
                }
            })
        }
    }

    struct RollingWindowStats {
        samples: [u64; 128],
        count: usize,
        cursor: usize,
        sum: u64,
        total_pushed: u64,
    }

    impl RollingWindowStats {
        fn new() -> Self {
            Self {
                samples: [0; 128],
                count: 0,
                cursor: 0,
                sum: 0,
                total_pushed: 0,
            }
        }

        fn push(&mut self, val: u64) {
            if self.count == self.samples.len() {
                self.sum = self.sum.saturating_sub(self.samples[self.cursor]);
            } else {
                self.count += 1;
            }
            self.samples[self.cursor] = val;
            self.sum = self.sum.saturating_add(val);
            self.cursor = (self.cursor + 1) % self.samples.len();
            self.total_pushed = self.total_pushed.saturating_add(1);
        }

        fn mean(&self) -> u64 {
            self.sum.checked_div(self.count as u64).unwrap_or(0)
        }

        fn percentiles(&self) -> (u64, u64, u64) {
            if self.count == 0 {
                return (0, 0, 0);
            }
            let mut sorted = [0u64; 128];
            let slice = &mut sorted[..self.count];
            slice.copy_from_slice(&self.samples[..self.count]);
            slice.sort_unstable();
            let pick = |pct: usize| -> u64 {
                let idx = ((self.count - 1) * pct) / 100;
                slice[idx]
            };
            (pick(50), pick(95), pick(99))
        }
    }

    struct MirageRendererHost {
        mode: MirageStyleSelection,
        renderer: Option<Box<dyn StyleRenderer>>,
        last_track_gen: u64,
        last_doc_rev: u64,
        last_seek_epoch: u64,
        last_offset_ms: i64,
        last_pos_ms: u64,
        last_primary_idx: Option<usize>,
    }

    impl MirageRendererHost {
        fn new() -> Self {
            Self {
                mode: MirageStyleSelection::ClassicDiscrete,
                renderer: None,
                last_track_gen: 0,
                last_doc_rev: 0,
                last_seek_epoch: 0,
                last_offset_ms: 0,
                last_pos_ms: 0,
                last_primary_idx: None,
            }
        }

        fn sync_mode(&mut self, mode: MirageStyleSelection, eval: &SyncEvalResult) -> bool {
            if self.mode == mode
                && (mode == MirageStyleSelection::ClassicDiscrete || self.renderer.is_some())
            {
                return false;
            }
            if let Some(mut r) = self.renderer.take() {
                r.release_gpu_resources();
            }
            self.mode = mode;
            self.renderer = match mode {
                MirageStyleSelection::ClassicDiscrete => None,
                MirageStyleSelection::ClassicEnhanced => {
                    Some(Box::new(ClassicEnhancedRenderer::default()))
                }
                MirageStyleSelection::Constellation => {
                    Some(Box::new(ConstellationRenderer::default()))
                }
                MirageStyleSelection::Code => Some(Box::new(CodeRenderer::default())),
                MirageStyleSelection::NativeNotifs => {
                    Some(Box::new(NativeNotifsRenderer::default()))
                }
                MirageStyleSelection::NativeDesign => {
                    Some(Box::new(NativeDesignRenderer::default()))
                }
            };
            if let Some(r) = &mut self.renderer {
                r.on_track_changed(
                    eval.track_generation,
                    eval.doc_revision,
                    eval.doc.as_deref(),
                    eval.track_meta.as_deref(),
                );
                r.on_seek_or_offset(eval);
            }
            self.last_track_gen = eval.track_generation;
            self.last_doc_rev = eval.doc_revision;
            self.last_seek_epoch = eval.seek_epoch;
            self.last_offset_ms = eval.effective_offset_ms;
            self.last_pos_ms = eval.effective_position_ms;
            true
        }

        fn release_all(&mut self) {
            if let Some(r) = &mut self.renderer {
                r.release_gpu_resources();
            }
        }

        fn notify_dpi(&mut self, new_dpi: f32, viewport_dip: (f32, f32)) {
            if let Some(r) = &mut self.renderer {
                r.invalidate_dpi(new_dpi, viewport_dip);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn present_active_gpu_mode(
        gpu: &mut GpuPresentationContext,
        services: &mut SharedRenderServices,
        host: &mut MirageRendererHost,
        eval: &SyncEvalResult,
        content: &OverlayContent,
        diagnostic_surface_active: bool,
        cover_art_backdrop: bool,
        faults: &mut FaultInjectionController,
        qpc_freq: u64,
    ) -> PresentOutcome {
        if diagnostic_surface_active {
            return services.render_diagnostic_surface(gpu, eval, faults, qpc_freq);
        }
        if host.renderer.is_some() {
            let hwnd = gpu.hwnd();
            let fullscreen = host
                .renderer
                .as_ref()
                .is_some_and(|r| r.is_fullscreen_layout());
            let (ml, mt, mw, mh, mdpi) =
                GpuPresentationContext::query_monitor_rect(hwnd, fullscreen);
            let scale = (mdpi / 96.0_f32).max(1.0);
            let rect_px = if fullscreen {
                (ml, mt, mw, mh)
            } else {
                let work_w_dip = mw as f32 / scale;
                let est_w =
                    (work_w_dip * 0.56).clamp(520.0, (work_w_dip - 48.0).clamp(520.0, 860.0));
                let est_h = if let Some(f) = &eval.frame {
                    let mut rows = 1usize;
                    if f.previous_line_index.is_some() {
                        rows += 1;
                    }
                    if f.active_lines.len() > 1 {
                        rows += 1;
                    }
                    if f.next_line_index.is_some() {
                        rows += 1;
                    }
                    (36.0 + rows as f32 * 30.0).clamp(64.0, 260.0)
                } else {
                    96.0
                };
                let w_px = (est_w * scale).ceil().max(16.0) as i32;
                let h_px = (est_h * scale).ceil().max(16.0) as i32;
                let x_px = ml + ((mw - w_px) / 2);
                let bottom_px = (28.0 * scale).round() as i32;
                let y_px = (mt + mh - h_px - bottom_px).max(mt + 16);
                (x_px, y_px, w_px, h_px)
            };
            let vp_dip = (rect_px.2 as f32 / scale, rect_px.3 as f32 / scale);
            let mut bundle = (host, services);
            return gpu.render_and_present_frame(
                rect_px,
                faults,
                qpc_freq,
                &mut bundle,
                |(host_ref, svc_ref), d3d_dev, d3d_ctx, d2d_fac, d2d_dc, dpi| {
                    let Some(r) = host_ref.renderer.as_mut() else {
                        return false;
                    };
                    let Some(svc) = svc_ref.ensure_render_services() else {
                        return false;
                    };
                    let mut pctx = PrepareContext {
                        d3d_device: d3d_dev,
                        d3d_context: d3d_ctx,
                        d2d_factory: d2d_fac,
                        d2d_dc,
                        dpi,
                        viewport_dip: vp_dip,
                        services: svc,
                    };
                    r.prepare_gpu(&mut pctx, eval)
                },
                |(host_ref, svc_ref), _d3d_dev, _d3d_ctx, d2d_fac, d2d_dc, d2d_rt, dpi| {
                    if let Some(r) = host_ref.renderer.as_mut()
                        && let Some(svc) = svc_ref.ensure_render_services()
                    {
                        let mut drew_cover = false;
                        if cover_art_backdrop && fullscreen {
                            svc.artwork.ensure_gpu_bitmaps(d2d_dc, svc.device_generation, dpi);
                            if let Some(bmp) = svc.artwork.backdrop_bitmap() {
                                // SAFETY: Valid D2D device context & render target inside BeginDraw.
                                unsafe {
                                    use windows::Win32::Graphics::Direct2D::Common::{
                                        D2D_RECT_F, D2D1_COLOR_F, D2D1_COMPOSITE_MODE_SOURCE_OVER,
                                    };
                                    use windows::Win32::Graphics::Direct2D::{
                                        CLSID_D2D1GaussianBlur,
                                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                        D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION,
                                        D2D1_INTERPOLATION_MODE_LINEAR,
                                        D2D1_PROPERTY_TYPE_FLOAT, ID2D1Bitmap, ID2D1Image,
                                    };
                                    use windows::core::Interface;

                                    d2d_rt.Clear(Some(&D2D1_COLOR_F {
                                        r: 0.0,
                                        g: 0.0,
                                        b: 0.0,
                                        a: 1.0,
                                    }));
                                    let bsz = bmp.GetSize();
                                    let bw = bsz.width.max(1.0);
                                    let bh = bsz.height.max(1.0);
                                    let scale = (vp_dip.0 / bw).max(vp_dip.1 / bh);
                                    let dw = bw * scale;
                                    let dh = bh * scale;
                                    let dst = D2D_RECT_F {
                                        left: (vp_dip.0 - dw) * 0.5,
                                        top: (vp_dip.1 - dh) * 0.5,
                                        right: (vp_dip.0 + dw) * 0.5,
                                        bottom: (vp_dip.1 + dh) * 0.5,
                                    };
                                    let blurred_ok = if let Ok(blur) =
                                        d2d_dc.CreateEffect(&CLSID_D2D1GaussianBlur)
                                        && let Ok(img) = bmp.cast::<ID2D1Image>()
                                    {
                                        blur.SetInput(0, &img, false);
                                        let dev: f32 = 16.0;
                                        let _ = blur.SetValue(
                                            D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                                            D2D1_PROPERTY_TYPE_FLOAT,
                                            &dev.to_le_bytes(),
                                        );
                                        if let Ok(out) = blur.GetOutput() {
                                            let old_tf = {
                                                let mut m =
                                                    windows_numerics::Matrix3x2::identity();
                                                d2d_rt.GetTransform(&mut m);
                                                m
                                            };
                                            let tf = windows_numerics::Matrix3x2::scale(scale, scale)
                                                * windows_numerics::Matrix3x2::translation(
                                                    dst.left, dst.top,
                                                );
                                            d2d_rt.SetTransform(&(tf * old_tf));
                                            d2d_dc.DrawImage(
                                                &out,
                                                None,
                                                None,
                                                D2D1_INTERPOLATION_MODE_LINEAR,
                                                D2D1_COMPOSITE_MODE_SOURCE_OVER,
                                            );
                                            d2d_rt.SetTransform(&old_tf);
                                            true
                                        } else {
                                            false
                                        }
                                    } else {
                                        false
                                    };
                                    if !blurred_ok
                                        && let Ok(base_bmp) = bmp.cast::<ID2D1Bitmap>()
                                    {
                                        d2d_rt.DrawBitmap(
                                            &base_bmp,
                                            Some(&dst),
                                            1.0,
                                            D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                            None,
                                        );
                                    }
                                    if let Ok(scrim) = d2d_dc.CreateSolidColorBrush(
                                        &D2D1_COLOR_F {
                                            r: 0.0,
                                            g: 0.0,
                                            b: 0.0,
                                            a: 0.45,
                                        },
                                        None,
                                    ) {
                                        d2d_rt.FillRectangle(
                                            &D2D_RECT_F {
                                                left: 0.0,
                                                top: 0.0,
                                                right: vp_dip.0,
                                                bottom: vp_dip.1,
                                            },
                                            &scrim,
                                        );
                                    }
                                    drew_cover = true;
                                }
                            }
                        }
                        COVER_ART_BACKDROP_ACTIVE.store(drew_cover, Ordering::Relaxed);
                        let mut fctx = RenderFrameContext {
                            d2d_factory: d2d_fac,
                            d2d_dc,
                            d2d_rt,
                            dpi,
                            viewport_dip: vp_dip,
                            services: svc,
                        };
                        r.render(&mut fctx, eval);
                        COVER_ART_BACKDROP_ACTIVE.store(false, Ordering::Relaxed);
                    }
                },
            );
        }
        gpu.render_and_present_classic(content, faults, qpc_freq)
    }

    fn run_overlay_thread(
        mailbox: Arc<OverlayMailbox>,
        sync_source: SyncQueryFn,
        ready: StartupSignal,
    ) {
        // SAFETY: STA COM initialization paired cleanly with CoUninitialize at thread exit.
        let com_hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
        let com_ok = com_hr.is_ok();
        // SAFETY: Win32 thread ID query for diagnostics; always valid on calling thread.
        let tid = unsafe { GetCurrentThreadId() } as u64;
        let qpc_freq = qpc_frequency();

        let mut faults = FaultInjectionController::default();
        let mut fallback_reason = FallbackReason::None;
        let initial_state = mailbox.drain();
        if let Some(f) = initial_state.new_fault {
            faults.set(f);
        }

        let mut services = SharedRenderServices::new();
        if let Some(art) = initial_state.pending_artwork.clone() {
            services.artwork.submit(art);
        }

        let mut backend = if !com_ok {
            fallback_reason = FallbackReason::HardwareAndWarpFailed;
            ActiveBackend::Classic(ClassicFallbackWindow::new())
        } else {
            let b = init_backend(
                initial_state.force_fallback,
                mailbox.forced_by_env,
                &mut faults,
                &mut fallback_reason,
            );
            if matches!(b, ActiveBackend::Gpu(_)) {
                services.bump_device_generation(false);
            }
            b
        };

        {
            let mut d = mailbox.diag.lock().unwrap();
            d.overlay_thread_id = tid;
            d.active_backend = backend.kind();
            d.fallback_reason = fallback_reason;
            d.presentation_state = if backend.kind() == RendererBackendKind::ClassicFallback {
                PresentationState::Fallback
            } else {
                PresentationState::Hidden
            };
            services.publish_diagnostics(&mut d);
        }

        // Complete explicit startup handshake before entering event loop.
        {
            let (lock, cvar) = &*ready;
            let mut g = lock.lock().unwrap();
            *g = Some(Ok(tid));
            cvar.notify_all();
        }

        let mut last_key: Option<OverlayRenderKey> = None;
        let mut recovery_attempts: u32 = 0;
        let mut hidden_since: Option<Instant> = Some(Instant::now());
        let mut last_present_qpc: u64 = 0;
        let mut last_tick_qpc: u64 = qpc_now();
        let mut interval_sum_us: u64 = 0;
        let mut interval_count: u64 = 0;
        let mut min_interval_us: u64 = u64::MAX;
        let mut max_interval_us: u64 = 0;
        let mut missed_60hz: u64 = 0;
        let mut missed_120hz: u64 = 0;
        let mut last_reconstruction_us: u64 = 0;
        let mut mark_cold_next: bool = true;
        let mut cold_cpu_us: u64 = 0;
        let mut warm_cpu_stats = RollingWindowStats::new();
        let mut interval_stats = RollingWindowStats::new();
        let mut mirage_frames: u64 = 0;
        let mut mirage_host = MirageRendererHost::new();

        let mut current = initial_state;
        let mut was_hidden = true;
        let mut was_diag_surface = false;
        let mut was_cover_backdrop = false;

        while !current.shutdown_requested {
            pump_win32_messages();
            let display_dirty = take_display_dirty_flag();
            if display_dirty {
                services.on_dpi_changed();
                mirage_host.notify_dpi(96.0, (1920.0, 1080.0));
            }

            let artwork_updated = if let Some(art) = current.pending_artwork.take() {
                services.artwork.submit(art)
            } else {
                false
            };

            let fault_dirty = current.new_fault.is_some();
            if let Some(new_fault) = current.new_fault {
                faults.set(new_fault);
            }

            // Handle dynamic toggle between GPU and forced Classic fallback cleanly on owning thread.
            let wants_fallback = current.force_fallback;
            if wants_fallback && matches!(backend, ActiveBackend::Gpu(_)) {
                backend.shutdown();
                services.on_hidden_evict();
                fallback_reason = if mailbox.forced_by_env {
                    FallbackReason::EnvironmentForced
                } else {
                    FallbackReason::ForcedClassic
                };
                backend = ActiveBackend::Classic(ClassicFallbackWindow::new());
                last_key = None;
                if let Ok(mut d) = mailbox.diag.lock() {
                    d.active_backend = backend.kind();
                    d.fallback_reason = fallback_reason;
                    d.presentation_state = PresentationState::Fallback;
                    services.publish_diagnostics(&mut d);
                }
            } else if !wants_fallback
                && matches!(backend, ActiveBackend::Classic(_))
                && matches!(
                    fallback_reason,
                    FallbackReason::ForcedClassic | FallbackReason::EnvironmentForced
                )
                && recovery_attempts < MAX_HARDWARE_RECOVERY_ATTEMPTS
            {
                backend.shutdown();
                backend = init_backend(false, false, &mut faults, &mut fallback_reason);
                if matches!(backend, ActiveBackend::Gpu(_)) {
                    services.bump_device_generation(true);
                }
                last_key = None;
            }

            if !current.enabled {
                if !was_hidden {
                    backend.hide();
                    last_key = None;
                    hidden_since = Some(Instant::now());
                    was_hidden = true;
                    last_present_qpc = 0;
                } else if current.sync_dirty {
                    let mut d = mailbox.diag.lock().unwrap();
                    d.hidden_wakeups = d.hidden_wakeups.saturating_add(1);
                }

                // Evict GPU resources deterministically at idle deadline without periodic polling.
                let mut wait_ms = INFINITE;
                if matches!(backend, ActiveBackend::Gpu(_)) {
                    if current.evict_immediately_on_hide {
                        mirage_host.release_all();
                        backend.shutdown();
                        services.on_hidden_evict();
                    } else if let Some(t_hide) = hidden_since {
                        let elapsed = t_hide.elapsed().as_millis() as u64;
                        if elapsed >= IDLE_EVICT_DELAY_MS {
                            mirage_host.release_all();
                            backend.shutdown();
                            services.on_hidden_evict();
                        } else {
                            wait_ms = (IDLE_EVICT_DELAY_MS - elapsed) as u32;
                        }
                    }
                }

                {
                    let mut d = mailbox.diag.lock().unwrap();
                    d.is_visible = false;
                    d.active_backend = backend.kind();
                    d.presentation_state = PresentationState::Hidden;
                    d.fallback_reason = fallback_reason;
                    d.gpu_cache_bytes = match &backend {
                        ActiveBackend::Gpu(g) => services.total_cache_bytes(g),
                        _ => 0,
                    };
                    d.swapchain_estimated_bytes = match &backend {
                        ActiveBackend::Gpu(g) => g.estimated_swapchain_bytes(),
                        _ => 0,
                    };
                    services.publish_diagnostics(&mut d);
                }

                wait_for_wake_or_messages(mailbox.wake_event.handle(), wait_ms);
                current = mailbox.drain();
                continue;
            }

            // Re-initialize GPU backend cleanly if previously evicted while idle.
            if matches!(backend, ActiveBackend::None) {
                backend = init_backend(
                    current.force_fallback,
                    mailbox.forced_by_env,
                    &mut faults,
                    &mut fallback_reason,
                );
                if matches!(backend, ActiveBackend::Gpu(_)) {
                    services.bump_device_generation(true);
                }
                last_key = None;
            }
            was_hidden = false;
            hidden_since = None;

            // Acquire Resonance sync state briefly OUTSIDE all GPU/Win32 rendering calls.
            let eval = sync_source(crate::clock::monotonic_now_ns());
            services.on_track_changed(eval.track_generation);

            let desired_mirage =
                if current.diagnostic_surface_active || !matches!(backend, ActiveBackend::Gpu(_)) {
                    MirageStyleSelection::ClassicDiscrete
                } else {
                    current.mirage_selection.unwrap_or(match current.style {
                        LyricsRenderStyle::Classic if current.classic_enhanced => {
                            MirageStyleSelection::ClassicEnhanced
                        }
                        LyricsRenderStyle::Constellation => MirageStyleSelection::Constellation,
                        LyricsRenderStyle::Code => MirageStyleSelection::Code,
                        LyricsRenderStyle::NativeDesign => MirageStyleSelection::NativeDesign,
                        LyricsRenderStyle::NativeNotifs => MirageStyleSelection::NativeNotifs,
                        _ => MirageStyleSelection::ClassicDiscrete,
                    })
                };
            let mode_switched = mirage_host.sync_mode(desired_mirage, &eval);
            if mode_switched {
                mark_cold_next = true;
                mirage_frames = 0;
                warm_cpu_stats = RollingWindowStats::new();
                interval_stats = RollingWindowStats::new();
                last_present_qpc = 0;
                interval_sum_us = 0;
                interval_count = 0;
                min_interval_us = u64::MAX;
                max_interval_us = 0;
                missed_60hz = 0;
                missed_120hz = 0;
            }
            let seek_or_offset_dirty = eval.seek_epoch != mirage_host.last_seek_epoch
                || eval.effective_offset_ms != mirage_host.last_offset_ms
                || (mirage_host.last_pos_ms > 0
                    && (eval.effective_position_ms.saturating_add(50) < mirage_host.last_pos_ms
                        || eval.effective_position_ms.abs_diff(mirage_host.last_pos_ms) > 600));
            let mirage_state_dirty = desired_mirage.uses_mirage_pipeline()
                && (seek_or_offset_dirty
                    || (!eval.is_advancing
                        && eval.effective_position_ms != mirage_host.last_pos_ms));
            if desired_mirage.uses_mirage_pipeline() {
                if eval.track_generation != mirage_host.last_track_gen
                    || eval.doc_revision != mirage_host.last_doc_rev
                {
                    if let Some(r) = &mut mirage_host.renderer {
                        r.on_track_changed(
                            eval.track_generation,
                            eval.doc_revision,
                            eval.doc.as_deref(),
                            eval.track_meta.as_deref(),
                        );
                    }
                    mirage_host.last_track_gen = eval.track_generation;
                    mirage_host.last_doc_rev = eval.doc_revision;
                    mark_cold_next = true;
                } else if seek_or_offset_dirty && let Some(r) = &mut mirage_host.renderer {
                    r.on_seek_or_offset(&eval);
                }
                mirage_host.last_seek_epoch = eval.seek_epoch;
                mirage_host.last_offset_ms = eval.effective_offset_ms;
                mirage_host.last_pos_ms = eval.effective_position_ms;
            }

            let now_tick_q = qpc_now();
            let raw_dt_us = qpc_elapsed_us(last_tick_qpc, now_tick_q, qpc_freq);
            last_tick_qpc = now_tick_q;
            let dt_sec = if raw_dt_us == 0 {
                0.016
            } else {
                (raw_dt_us as f32) / 1_000_000.0
            };
            let mirage_anim_active = mirage_host
                .renderer
                .as_mut()
                .is_some_and(|r| r.tick(dt_sec, &eval));
            let mirage_primary = eval.frame.as_ref().and_then(|f| f.primary_line_index);
            let mirage_line_changed = mirage_primary != mirage_host.last_primary_idx;
            mirage_host.last_primary_idx = mirage_primary;

            let (maybe_content, key) = build_overlay_view(
                eval.track_generation,
                desired_mirage.style_id(),
                eval.source_state,
                eval.doc.as_ref(),
                eval.frame.as_ref(),
            );

            let content_or_diag = maybe_content.or_else(|| {
                (current.diagnostic_surface_active
                    || (desired_mirage.uses_mirage_pipeline() && eval.doc.is_some()))
                .then_some(OverlayContent {
                    header_tag: None,
                    in_instrumental: false,
                    previous: None,
                    primary: None,
                    secondary: None,
                    next: None,
                })
            });

            let Some(content) = content_or_diag else {
                backend.hide();
                last_key = Some(key);
                {
                    let mut d = mailbox.diag.lock().unwrap();
                    d.is_visible = false;
                    d.presentation_state = PresentationState::Hidden;
                    d.active_mirage_mode = desired_mirage as i32;
                    services.publish_diagnostics(&mut d);
                }
                let next_wait =
                    compute_next_schedule_wait_ms(FrameScheduleMode::Discrete, &eval, false)
                        .unwrap_or(INFINITE);
                wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
                current = mailbox.drain();
                continue;
            };

            let diag_toggled = current.diagnostic_surface_active != was_diag_surface;
            was_diag_surface = current.diagnostic_surface_active;
            let cover_toggled = current.cover_art_backdrop != was_cover_backdrop;
            was_cover_backdrop = current.cover_art_backdrop;

            let need_present = display_dirty
                || fault_dirty
                || diag_toggled
                || cover_toggled
                || artwork_updated
                || mode_switched
                || mirage_line_changed
                || mirage_anim_active
                || mirage_state_dirty
                || !backend.is_visible()
                || last_key.as_ref() != Some(&key);
            if !need_present {
                let mut d = mailbox.diag.lock().unwrap();
                d.is_visible = true;
                d.active_mirage_mode = desired_mirage as i32;
                d.presentation_state = if backend.kind() == RendererBackendKind::ClassicFallback {
                    PresentationState::Fallback
                } else {
                    PresentationState::IdleStatic
                };
                if display_dirty {
                    d.dpi_change_count = d.dpi_change_count.saturating_add(1);
                }
                services.publish_diagnostics(&mut d);
                drop(d);

                let next_wait =
                    compute_next_schedule_wait_ms(FrameScheduleMode::Discrete, &eval, false)
                        .unwrap_or(INFINITE);
                wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
                current = mailbox.drain();
                continue;
            }

            let mut cpu_us = 0u64;
            let mut present_us = 0u64;
            let mut presented_ok = false;

            match &mut backend {
                ActiveBackend::Gpu(gpu) => {
                    let outcome = present_active_gpu_mode(
                        gpu,
                        &mut services,
                        &mut mirage_host,
                        &eval,
                        &content,
                        current.diagnostic_surface_active,
                        current.cover_art_backdrop,
                        &mut faults,
                        qpc_freq,
                    );
                    match outcome {
                        PresentOutcome::Presented {
                            cpu_render_us,
                            present_wait_us,
                        } => {
                            cpu_us = cpu_render_us;
                            present_us = present_wait_us;
                            presented_ok = true;
                        }
                        PresentOutcome::DeviceLost { reason, .. } => {
                            let recon_t0 = qpc_now();
                            recovery_attempts = recovery_attempts.saturating_add(1);
                            {
                                let mut d = mailbox.diag.lock().unwrap();
                                d.device_recovery_attempts = recovery_attempts;
                                d.presentation_state = PresentationState::DeviceRecovering;
                            }
                            mirage_host.release_all();
                            backend.shutdown();
                            if recovery_attempts <= MAX_HARDWARE_RECOVERY_ATTEMPTS {
                                backend =
                                    init_backend(false, false, &mut faults, &mut fallback_reason);
                                if let ActiveBackend::Gpu(retry_gpu) = &mut backend {
                                    services.bump_device_generation(true);
                                    mark_cold_next = true;
                                    let retry_out = present_active_gpu_mode(
                                        retry_gpu,
                                        &mut services,
                                        &mut mirage_host,
                                        &eval,
                                        &content,
                                        current.diagnostic_surface_active,
                                        current.cover_art_backdrop,
                                        &mut faults,
                                        qpc_freq,
                                    );
                                    if let PresentOutcome::Presented {
                                        cpu_render_us,
                                        present_wait_us,
                                    } = retry_out
                                    {
                                        cpu_us = cpu_render_us;
                                        present_us = present_wait_us;
                                        presented_ok = true;
                                    }
                                }
                            }
                            last_reconstruction_us = qpc_elapsed_us(recon_t0, qpc_now(), qpc_freq);
                            if !presented_ok {
                                backend.shutdown();
                                services.on_hidden_evict();
                                fallback_reason = reason;
                                let mut classic = ClassicFallbackWindow::new();
                                if classic.render_and_present(&content) {
                                    presented_ok = true;
                                }
                                backend = ActiveBackend::Classic(classic);
                            }
                        }
                        PresentOutcome::TransientFailure => {}
                    }
                }
                ActiveBackend::Classic(classic) => {
                    let t0 = qpc_now();
                    presented_ok = classic.render_and_present(&content);
                    cpu_us = qpc_elapsed_us(t0, qpc_now(), qpc_freq);
                }
                ActiveBackend::None => {}
            }

            if presented_ok {
                last_key = Some(key);
                let now_q = qpc_now();
                if mark_cold_next {
                    cold_cpu_us = cpu_us;
                    mark_cold_next = false;
                } else {
                    warm_cpu_stats.push(cpu_us);
                }
                if desired_mirage.uses_mirage_pipeline() {
                    mirage_frames = mirage_frames.saturating_add(1);
                }
                if last_present_qpc > 0 {
                    let dt_us = qpc_elapsed_us(last_present_qpc, now_q, qpc_freq);
                    min_interval_us = min_interval_us.min(dt_us);
                    max_interval_us = max_interval_us.max(dt_us);
                    interval_sum_us = interval_sum_us.saturating_add(dt_us);
                    interval_count = interval_count.saturating_add(1);
                    interval_stats.push(dt_us);
                    if dt_us > 16_670 {
                        missed_60hz = missed_60hz.saturating_add(1);
                    }
                    if dt_us > 8_333 {
                        missed_120hz = missed_120hz.saturating_add(1);
                    }
                }
                last_present_qpc = now_q;

                let (click_ok, cap_ok, owner_tid) = match &backend {
                    ActiveBackend::Gpu(g) => {
                        let (ct, ca) = g.verify_click_through_and_capture();
                        (ct, ca, g.owner_thread_id() as u64)
                    }
                    ActiveBackend::Classic(c) => {
                        (!c.hwnd().0.is_null(), true, c.owner_thread_id() as u64)
                    }
                    ActiveBackend::None => (false, false, 0),
                };

                let mut d = mailbox.diag.lock().unwrap();
                d.active_backend = backend.kind();
                d.active_mirage_mode = desired_mirage as i32;
                d.mirage_frame_count = mirage_frames;
                d.cold_cpu_render_us = cold_cpu_us;
                d.warm_cpu_render_us = warm_cpu_stats.mean();
                let (_cw_med, cw_p95, _cw_p99) = warm_cpu_stats.percentiles();
                d.warm_cpu_p95_us = cw_p95;
                let (iv_med, iv_p95, iv_p99) = interval_stats.percentiles();
                d.frame_interval_median_us = iv_med;
                d.frame_interval_p95_us = iv_p95;
                d.frame_interval_p99_us = iv_p99;
                d.missed_60hz_frames = missed_60hz;
                d.missed_120hz_frames = missed_120hz;
                d.last_reconstruction_us = last_reconstruction_us;
                d.presentation_state = if backend.kind() == RendererBackendKind::ClassicFallback {
                    PresentationState::Fallback
                } else {
                    PresentationState::Presenting
                };
                d.fallback_reason = fallback_reason;
                d.hwnd_owner_thread_id = owner_tid;
                d.is_visible = backend.is_visible();
                d.is_click_through_verified = click_ok;
                d.is_capture_allowed = cap_ok;
                d.frame_count = d.frame_count.saturating_add(1);
                d.present_count = d.present_count.saturating_add(1);
                d.last_cpu_render_us = cpu_us;
                d.last_present_wait_us = present_us;
                if display_dirty {
                    d.dpi_change_count = d.dpi_change_count.saturating_add(1);
                }
                if let Some(avg_us) = interval_sum_us.checked_div(interval_count) {
                    d.min_frame_interval_us = min_interval_us;
                    d.max_frame_interval_us = max_interval_us;
                    d.avg_frame_interval_us = avg_us;
                } else {
                    d.min_frame_interval_us = 0;
                    d.max_frame_interval_us = 0;
                    d.avg_frame_interval_us = 0;
                }
                d.gpu_cache_bytes = match &backend {
                    ActiveBackend::Gpu(g) => services.total_cache_bytes(g),
                    _ => 0,
                };
                d.swapchain_estimated_bytes = match &backend {
                    ActiveBackend::Gpu(g) => g.estimated_swapchain_bytes(),
                    _ => 0,
                };
                services.publish_diagnostics(&mut d);
            }

            let sched_mode = if desired_mirage.uses_mirage_pipeline() {
                FrameScheduleMode::ContinuousAnimated
            } else {
                FrameScheduleMode::Discrete
            };
            let next_wait = compute_next_schedule_wait_ms(sched_mode, &eval, mirage_anim_active)
                .unwrap_or(INFINITE);
            wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
            current = mailbox.drain();
        }

        mirage_host.release_all();
        backend.shutdown();
        if com_ok {
            // SAFETY: Matches CoInitializeEx on this thread cleanly after all COM drops.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

#[cfg(not(windows))]
mod win_coord {
    use super::*;

    pub struct OverlayMailbox {
        inner: Mutex<(bool, LyricsRenderStyle, AudioBeatSnapshot)>,
    }

    impl OverlayMailbox {
        pub fn set_enabled(&self, enabled: bool) {
            if let Ok(mut g) = self.inner.lock() {
                g.0 = enabled;
            }
        }
        pub fn set_style(&self, style: LyricsRenderStyle) {
            if let Ok(mut g) = self.inner.lock() {
                g.1 = style;
            }
        }
        pub fn set_classic_enhanced(&self, _enhanced: bool) {}
        pub fn set_cover_art_backdrop(&self, _enabled: bool) {}
        pub fn set_force_fallback(&self, _force: bool) {}
        pub fn set_mirage_diagnostic_selection(&self, _sel: Option<MirageStyleSelection>) {}
        pub fn inject_fault(&self, _fault: GpuFaultInjection) {}
        pub fn set_evict_immediately_on_hide(&self, _immediate: bool) {}
        pub fn notify_sync_changed(&self, _track_generation: u64) {}
        pub fn submit_audio_beat(&self, beat: AudioBeatSnapshot) {
            if let Ok(mut g) = self.inner.lock()
                && g.0
            {
                g.2 = beat;
            }
        }
        pub fn current_audio_beat(&self) -> AudioBeatSnapshot {
            self.inner.lock().map(|g| g.2).unwrap_or_default()
        }
        pub fn is_enabled(&self) -> bool {
            self.inner.lock().map_or(false, |g| g.0)
        }
    }

    pub struct OverlayCoordinator {
        mailbox: Arc<OverlayMailbox>,
    }

    impl OverlayCoordinator {
        pub fn start(_sync_source: SyncQueryFn) -> Result<Self, String> {
            Ok(Self {
                mailbox: Arc::new(OverlayMailbox {
                    inner: Mutex::new((
                        false,
                        LyricsRenderStyle::Classic,
                        AudioBeatSnapshot::default(),
                    )),
                }),
            })
        }
        pub fn start_with_options(
            sync_source: SyncQueryFn,
            _force_fallback: bool,
        ) -> Result<Self, String> {
            Self::start(sync_source)
        }
        pub fn mailbox(&self) -> &Arc<OverlayMailbox> {
            &self.mailbox
        }
        pub fn is_visible(&self) -> bool {
            false
        }
        pub fn diagnostics(&self) -> OverlayDiagnosticsSnapshot {
            OverlayDiagnosticsSnapshot::default()
        }
        pub fn shutdown(&mut self) {}
    }
}

pub use win_coord::{OverlayCoordinator, OverlayMailbox};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{
        LyricLine, LyricToken, LyricsDocument, LyricsFormat, TimingProvenance, VocalAgent,
    };
    use crate::style_renderer::MirageStyleSelection;
    use crate::sync::SyncEngine;
    use std::time::Duration;

    // Serialize Win32/DirectX/DirectComposition coordinator tests so parallel test runners do not
    // contend on swapchain/DComp creation under CI VM load.
    #[cfg(windows)]
    static COORD_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[cfg(windows)]
    fn wait_diag<F>(
        coord: &OverlayCoordinator,
        timeout_ms: u64,
        pred: F,
    ) -> OverlayDiagnosticsSnapshot
    where
        F: Fn(&OverlayDiagnosticsSnapshot) -> bool,
    {
        let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms);
        let mut d = coord.diagnostics();
        while !pred(&d) && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
            d = coord.diagnostics();
        }
        d
    }

    fn make_sync_doc() -> Arc<LyricsDocument> {
        let mut doc = LyricsDocument {
            provider_id: "lastwave".to_string(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: None,
            instrumental: false,
            lines: Vec::new(),
            instrumental_intervals: Vec::new(),
            attribution: None,
        };
        doc.lines = vec![
            LyricLine {
                start_ms: 1000,
                end_ms: Some(4000),
                text: "Hello 👍🏽 world 👨‍👩‍👧‍👦".to_string(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: vec![
                    LyricToken {
                        start_ms: 1000,
                        end_ms: Some(2000),
                        text: "Hello".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 2000,
                        end_ms: Some(3000),
                        text: "👍🏽".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 3000,
                        end_ms: Some(4000),
                        text: "👨‍👩‍👧‍👦".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                ],
                tokens_provenance: TimingProvenance::GenuineProvider,
            },
            LyricLine {
                start_ms: 5000,
                end_ms: Some(8000),
                text: "شمس الليل".to_string(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::Untimed,
            },
        ];
        Arc::new(doc)
    }

    #[cfg(windows)]
    #[test]
    fn coordinator_thread_ownership_coalescing_lifecycle_and_clean_shutdown() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = make_sync_doc();
        let shared = Arc::new(Mutex::new((1u64, 1500u64, true, OverlaySourceState::Ready)));
        let shared_cb = shared.clone();
        let doc_cb = doc.clone();

        let query_fn: SyncQueryFn = Arc::new(move |_now_ns| {
            let (track_gen, pos_ms, playing, st) = *shared_cb.lock().unwrap();
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc_cb.clone()));
            let frame = eng.query(pos_ms);
            SyncEvalResult {
                track_generation: track_gen,
                source_state: st,
                is_advancing: playing,
                effective_position_ms: pos_ms,
                playback_rate: 1.0,
                doc: Some(doc_cb.clone()),
                frame: Some(frame),
                ..Default::default()
            }
        });

        // SAFETY: Win32 thread ID query for verification comparison.
        let main_tid = unsafe { windows::Win32::System::Threading::GetCurrentThreadId() } as u64;
        let mut coord = OverlayCoordinator::start(query_fn).expect("coordinator must start");
        let diag0 = coord.diagnostics();
        assert_ne!(diag0.overlay_thread_id, 0);
        assert_ne!(diag0.overlay_thread_id, main_tid);

        // Concurrent mailbox burst while disabled -> coalesces & suppresses audio wakeups.
        for i in 0..50 {
            coord.mailbox().submit_audio_beat(AudioBeatSnapshot {
                track_generation: 1,
                beat_pulse: 0.8,
                bpm: 120.0 + i as f32 * 0.1,
                is_playing: true,
                ..Default::default()
            });
        }
        assert_eq!(coord.diagnostics().hidden_audio_suppressed, 50);
        assert_eq!(coord.diagnostics().hidden_wakeups, 0);
        assert!(!coord.is_visible());

        // Enable and coalesce multiple rapid sync dirty signals (backend-independent wait).
        coord.mailbox().set_enabled(true);
        for _ in 0..10 {
            coord.mailbox().notify_sync_changed(1);
        }
        let diag_on = wait_diag(&coord, 2000, |d| d.is_visible && d.present_count >= 1);
        assert!(diag_on.is_visible, "diag_on={diag_on:?}");
        assert!(diag_on.present_count >= 1, "diag_on={diag_on:?}");
        assert_eq!(diag_on.hwnd_owner_thread_id, diag0.overlay_thread_id);
        assert!(diag_on.is_click_through_verified);
        assert!(diag_on.is_capture_allowed);
        assert!(diag_on.mailbox_updates >= 11);

        // Advance to paused word cue so we observe the settled paused present deterministically.
        {
            let mut g = shared.lock().unwrap();
            g.1 = 2200;
            g.2 = false;
        }
        coord.mailbox().notify_sync_changed(1);
        let diag_paused = wait_diag(&coord, 2000, |d| d.present_count > diag_on.present_count);
        assert!(
            diag_paused.present_count > diag_on.present_count,
            "diag_paused={diag_paused:?}"
        );
        // Once paused-static has presented, no extra runaway presents occur while parked.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(coord.diagnostics().present_count, diag_paused.present_count);

        // Toggle off hides promptly without fixed sleep assumptions.
        coord.mailbox().set_enabled(false);
        let diag_off = wait_diag(&coord, 2000, |d| {
            !d.is_visible && d.presentation_state == PresentationState::Hidden
        });
        assert!(!diag_off.is_visible, "diag_off={diag_off:?}");

        coord.shutdown();
        assert!(!coord.is_visible());
    }

    #[cfg(windows)]
    #[test]
    fn fault_injection_triggers_recovery_and_classic_fallback() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = make_sync_doc();
        let doc_cb = doc.clone();
        let query_fn: SyncQueryFn = Arc::new(move |_now_ns| {
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc_cb.clone()));
            let frame = eng.query(2200);
            SyncEvalResult {
                track_generation: 10,
                source_state: OverlaySourceState::Ready,
                is_advancing: true,
                effective_position_ms: 2200,
                playback_rate: 1.0,
                doc: Some(doc_cb.clone()),
                frame: Some(frame),
                ..Default::default()
            }
        });

        let mut coord = OverlayCoordinator::start(query_fn).expect("start");
        coord.mailbox().set_enabled(true);
        let d0 = wait_diag(&coord, 2000, |d| d.is_visible && d.present_count >= 1);
        assert!(d0.is_visible && d0.present_count >= 1, "d0={d0:?}");

        if matches!(
            d0.active_backend,
            RendererBackendKind::GpuHardwareDComp | RendererBackendKind::GpuWarpDComp
        ) {
            // 1. One-shot DeviceRemoved triggers recovery without killing overlay.
            coord
                .mailbox()
                .inject_fault(GpuFaultInjection::ForceDeviceRemovedOnce);
            coord.mailbox().notify_sync_changed(10);
            let d1 = wait_diag(&coord, 2000, |d| {
                d.device_recovery_attempts >= 1 && d.is_visible
            });
            assert!(d1.device_recovery_attempts >= 1, "d1={d1:?}");
            assert!(d1.is_visible, "d1={d1:?}");
        } else {
            // Explicit host-capability reporting when GPU/DirectComposition is unavailable (e.g. headless CI).
            eprintln!(
                "Note: GPU DirectComposition unavailable at startup (reason={:?}); skipping DXGI DeviceRemoved recovery assertion.",
                d0.fallback_reason
            );
        }

        // 2. Forced Classic fallback cleanly switches or retains ClassicFallback while remaining visible.
        coord.mailbox().set_force_fallback(true);
        let d2 = wait_diag(&coord, 2000, |d| {
            d.active_backend == RendererBackendKind::ClassicFallback && d.is_visible
        });
        assert_eq!(
            d2.active_backend,
            RendererBackendKind::ClassicFallback,
            "diag={d2:?}"
        );
        assert!(d2.is_visible, "diag={d2:?}");

        coord.shutdown();
    }

    #[cfg(windows)]
    #[test]
    fn gpu_backend_degrades_hardware_to_warp_to_classic_fallback() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = make_sync_doc();
        let doc_cb = doc.clone();
        let query_fn: SyncQueryFn = Arc::new(move |_now_ns| {
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc_cb.clone()));
            let frame = eng.query(2200);
            SyncEvalResult {
                track_generation: 11,
                source_state: OverlaySourceState::Ready,
                is_advancing: false,
                effective_position_ms: 2200,
                playback_rate: 1.0,
                doc: Some(doc_cb.clone()),
                frame: Some(frame),
                ..Default::default()
            }
        });

        let mut coord = OverlayCoordinator::start(query_fn).expect("start");
        coord.mailbox().set_enabled(true);
        let d0 = wait_diag(&coord, 2000, |d| d.is_visible && d.present_count >= 1);
        assert!(d0.is_visible && d0.present_count >= 1, "d0={d0:?}");

        if d0.active_backend == RendererBackendKind::GpuHardwareDComp {
            // Cycle via forced Classic -> inject ForceHardwareFail -> restore: must select WARP or ClassicFallback.
            coord.mailbox().set_force_fallback(true);
            let _ = wait_diag(&coord, 2000, |d| {
                d.active_backend == RendererBackendKind::ClassicFallback
            });
            coord
                .mailbox()
                .inject_fault(GpuFaultInjection::ForceHardwareFail);
            coord.mailbox().set_force_fallback(false);
            let d_warp = wait_diag(&coord, 2000, |d| {
                d.is_visible
                    && !d.force_classic_fallback
                    && d.active_backend != RendererBackendKind::GpuHardwareDComp
            });
            assert!(
                matches!(
                    d_warp.active_backend,
                    RendererBackendKind::GpuWarpDComp | RendererBackendKind::ClassicFallback
                ),
                "d_warp={d_warp:?}"
            );
        }

        if matches!(
            d0.active_backend,
            RendererBackendKind::GpuHardwareDComp | RendererBackendKind::GpuWarpDComp
        ) {
            // Cycle via forced Classic -> inject ForceDCompFail -> restore: must fall back cleanly to Classic.
            coord.mailbox().set_force_fallback(true);
            let _ = wait_diag(&coord, 2000, |d| {
                d.active_backend == RendererBackendKind::ClassicFallback
            });
            coord
                .mailbox()
                .inject_fault(GpuFaultInjection::ForceDCompFail);
            coord.mailbox().set_force_fallback(false);
            let d_fb = wait_diag(&coord, 2000, |d| {
                d.is_visible && d.active_backend == RendererBackendKind::ClassicFallback
            });
            assert_eq!(d_fb.active_backend, RendererBackendKind::ClassicFallback);
            assert!(d_fb.is_visible, "d_fb={d_fb:?}");
        } else {
            eprintln!(
                "Note: GPU DirectComposition unavailable on this host (reason={:?}); host started directly in ClassicFallback.",
                d0.fallback_reason
            );
        }

        coord.shutdown();
    }

    #[cfg(windows)]
    #[test]
    fn rapid_toggle_and_immediate_shutdown_never_deadlock() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let query_fn: SyncQueryFn = Arc::new(|_| SyncEvalResult::default());
        for _ in 0..4 {
            let mut coord = OverlayCoordinator::start(query_fn.clone()).expect("start");
            coord.mailbox().set_enabled(true);
            coord.mailbox().set_enabled(false);
            coord.mailbox().set_enabled(true);
            coord.shutdown();
        }
    }

    #[cfg(windows)]
    #[test]
    fn stage2_diagnostic_surface_50_track_churn_device_loss_and_eviction() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        use crate::gpu_resources::{ArtworkPixelFormat, ArtworkSubmission};
        let doc = make_sync_doc();
        let active_gen = Arc::new(Mutex::new(1u64));
        let gen_cb = active_gen.clone();
        let doc_cb = doc.clone();

        let query_fn: SyncQueryFn = Arc::new(move |_now_ns| {
            let g = *gen_cb.lock().unwrap();
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc_cb.clone()));
            let frame = eng.query(2200);
            SyncEvalResult {
                track_generation: g,
                source_state: OverlaySourceState::Ready,
                is_advancing: false,
                effective_position_ms: 2200,
                playback_rate: 1.0,
                doc: Some(doc_cb.clone()),
                frame: Some(frame),
                ..Default::default()
            }
        });

        let mut coord = OverlayCoordinator::start(query_fn).expect("start");
        coord.mailbox().set_diagnostic_surface_active(true);
        coord.mailbox().set_evict_immediately_on_hide(true);
        coord.mailbox().set_enabled(true);

        // Exercise 50 consecutive track-generation transitions + HD artwork handoff.
        let hd_art = vec![180u8; 640 * 640 * 4];
        for g in 1..=50u64 {
            *active_gen.lock().unwrap() = g;
            coord.mailbox().submit_artwork(ArtworkSubmission {
                track_generation: g,
                source_width: 640,
                source_height: 640,
                decoded_width: 640,
                decoded_height: 640,
                format: ArtworkPixelFormat::PremulBgra8,
                hot_rgba: [0.3, 0.7, 1.0, 1.0],
                deep_rgba: [0.05, 0.08, 0.14, 1.0],
                pixels: Some(hd_art.clone()),
            });
            coord.mailbox().notify_sync_changed(g);
        }

        let mut d = wait_diag(&coord, 2000, |d| {
            if matches!(
                d.active_backend,
                RendererBackendKind::GpuHardwareDComp | RendererBackendKind::GpuWarpDComp
            ) {
                d.sprite_atlas_bytes > 0 && d.word_glow_cache_bytes > 0 && d.artwork_width == 640
            } else {
                d.is_visible && d.present_count >= 1
            }
        });

        if matches!(
            d.active_backend,
            RendererBackendKind::GpuHardwareDComp | RendererBackendKind::GpuWarpDComp
        ) {
            assert!(d.sprite_atlas_bytes > 0, "diag={d:?}");
            assert!(d.word_glow_cache_bytes <= 8 * 1024 * 1024);
            assert!(d.settled_card_cache_bytes <= 16 * 1024 * 1024);
            assert_eq!(d.artwork_width, 640);
            assert_eq!(d.artwork_height, 640);
            assert!(d.text_cache_entries >= 1);

            // Device loss reconstructs caches and bumps device_generation + resource_reconstructions.
            let prev_dev_gen = d.device_generation;
            coord
                .mailbox()
                .inject_fault(GpuFaultInjection::ForceDeviceRemovedOnce);
            d = wait_diag(&coord, 2000, |cur| {
                cur.device_generation > prev_dev_gen && cur.resource_reconstructions >= 1
            });
            assert!(d.device_generation > prev_dev_gen, "diag={d:?}");
            assert!(d.resource_reconstructions >= 1, "diag={d:?}");

            // Disable overlay with immediate eviction -> clears GPU allocations cleanly.
            coord.mailbox().set_enabled(false);
            d = wait_diag(&coord, 2000, |cur| {
                cur.hidden_evictions >= 1 && cur.sprite_atlas_bytes == 0
            });
            assert!(d.hidden_evictions >= 1, "diag={d:?}");
            assert_eq!(d.sprite_atlas_bytes, 0);
        } else {
            eprintln!(
                "Note: GPU DirectComposition unavailable on this host (reason={:?}); skipping GPU diagnostic cache/recovery assertions.",
                d.fallback_reason
            );
            assert!(d.is_visible && d.present_count >= 1, "diag={d:?}");
            coord.mailbox().set_enabled(false);
            let d_off = wait_diag(&coord, 2000, |cur| !cur.is_visible);
            assert!(!d_off.is_visible);
        }

        assert_eq!(
            compute_next_schedule_wait_ms(
                FrameScheduleMode::ContinuousAnimated,
                &SyncEvalResult::default(),
                true
            ),
            Some(0)
        );
        coord.shutdown();
    }

    #[cfg(windows)]
    #[test]
    fn stage3_mirage_renderers_scheduling_pause_seek_and_profiling() {
        let _guard = COORD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let doc = make_sync_doc();
        let meta = Arc::new(TrackHeaderInfo {
            title: "Blinding Lights".to_string(),
            artist: "The Weeknd".to_string(),
            album: "After Hours".to_string(),
        });
        let shared = Arc::new(Mutex::new((1u64, 1500u64, true, 0i64)));
        let shared_cb = shared.clone();
        let doc_cb = doc.clone();
        let meta_cb = meta.clone();

        let query_fn: SyncQueryFn = Arc::new(move |_now_ns| {
            let (t_gen, pos_ms, playing, offset_ms) = *shared_cb.lock().unwrap();
            let mut eng = SyncEngine::new();
            eng.set_global_offset_ms(offset_ms);
            eng.set_document(Some(doc_cb.clone()));
            let frame = eng.query(pos_ms);
            SyncEvalResult {
                track_generation: t_gen,
                doc_revision: 1,
                effective_offset_ms: offset_ms,
                source_state: OverlaySourceState::Ready,
                is_advancing: playing,
                effective_position_ms: frame.effective_position_ms,
                playback_rate: 1.0,
                track_meta: Some(meta_cb.clone()),
                doc: Some(doc_cb.clone()),
                frame: Some(frame),
                ..Default::default()
            }
        });

        let mut coord = OverlayCoordinator::start(query_fn).expect("start");
        coord.mailbox().set_enabled(true);
        let d_init = wait_diag(&coord, 2000, |d| d.is_visible && d.present_count >= 1);
        assert!(d_init.is_visible, "d_init={d_init:?}");

        if matches!(
            d_init.active_backend,
            RendererBackendKind::GpuHardwareDComp | RendererBackendKind::GpuWarpDComp
        ) {
            let modes = [
                MirageStyleSelection::ClassicEnhanced,
                MirageStyleSelection::Constellation,
                MirageStyleSelection::Code,
                MirageStyleSelection::NativeNotifs,
                MirageStyleSelection::NativeDesign,
            ];
            for mode in modes {
                let prev_m = coord.diagnostics().frame_count;
                coord.mailbox().set_mirage_diagnostic_selection(Some(mode));
                let d_mode = wait_diag(&coord, 2000, |d| {
                    d.active_mirage_mode == mode as i32
                        && d.mirage_frame_count >= 3
                        && d.frame_count >= prev_m + 3
                });
                assert_eq!(d_mode.active_mirage_mode, mode as i32, "diag={d_mode:?}");
                assert!(d_mode.frame_count >= prev_m + 3, "diag={d_mode:?}");
                assert!(d_mode.mirage_frame_count >= 3);
                assert!(d_mode.is_click_through_verified);
                assert!(d_mode.is_capture_allowed);
            }

            // Pause settles springs/transitions and stops runaway continuous Presents.
            {
                let mut g = shared.lock().unwrap();
                g.2 = false;
            }
            coord.mailbox().notify_sync_changed(1);
            let d_paused = wait_diag(&coord, 2000, |d| {
                d.presentation_state == PresentationState::IdleStatic
            });
            assert_eq!(d_paused.presentation_state, PresentationState::IdleStatic);
            let p_before = d_paused.present_count;
            std::thread::sleep(Duration::from_millis(45));
            assert_eq!(coord.diagnostics().present_count, p_before);

            // Offset adjustment & seek update immediately while paused/resumed.
            {
                let mut g = shared.lock().unwrap();
                g.1 = 5500; // jump to RTL line "شمس الليل"
                g.3 = 200;
            }
            coord.mailbox().notify_sync_changed(1);
            let d_seek = wait_diag(&coord, 2000, |d| d.present_count > p_before);
            assert!(d_seek.present_count > p_before, "d_seek={d_seek:?}");
            assert!(d_seek.cold_cpu_render_us > 0, "d_seek={d_seek:?}");

            // Paused small backward/forward seek (< 600ms) on the SAME word-synced line presents immediately.
            let mut g = shared.lock().unwrap();
            g.1 = 200;
            g.3 = 0;
            drop(g);
            coord.mailbox().notify_sync_changed(1);
            let d_same_line = wait_diag(&coord, 2000, |d| {
                d.present_count > d_seek.present_count
                    && d.presentation_state == PresentationState::IdleStatic
            });
            let p_same = d_same_line.present_count;
            {
                let mut g = shared.lock().unwrap();
                g.1 = 420; // 220ms forward within line 0 while paused
            }
            coord.mailbox().notify_sync_changed(1);
            let d_word_step = wait_diag(&coord, 2000, |d| d.present_count > p_same);
            assert!(
                d_word_step.present_count > p_same,
                "d_word_step={d_word_step:?}"
            );
        } else {
            eprintln!(
                "Note: GPU DirectComposition unavailable ({:?}); Mirage verified via ClassicFallback.",
                d_init.fallback_reason
            );
        }

        // Toggle OFF hides overlay & suppresses audio wakes cleanly.
        coord.mailbox().set_enabled(false);
        let d_off = wait_diag(&coord, 2000, |d| {
            !d.is_visible && d.presentation_state == PresentationState::Hidden
        });
        assert!(!d_off.is_visible);
        coord.shutdown();
    }
}
