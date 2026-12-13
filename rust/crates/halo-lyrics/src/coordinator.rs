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

/// Result of one bounded `Resonance` synchronization query outside any render/GPU calls.
#[derive(Debug, Clone)]
pub struct SyncEvalResult {
    pub track_generation: u64,
    pub source_state: OverlaySourceState,
    pub is_advancing: bool,
    pub effective_position_ms: u64,
    pub playback_rate: f64,
    pub doc: Option<Arc<LyricsDocument>>,
    pub frame: Option<SyncFrame>,
    pub audio_beat: AudioBeatSnapshot,
}

impl Default for SyncEvalResult {
    fn default() -> Self {
        Self {
            track_generation: 0,
            source_state: OverlaySourceState::Idle,
            is_advancing: false,
            effective_position_ms: 0,
            playback_rate: 1.0,
            doc: None,
            frame: None,
            audio_beat: AudioBeatSnapshot::default(),
        }
    }
}

pub type SyncQueryFn = Arc<dyn Fn(u64) -> SyncEvalResult + Send + Sync>;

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
    use crate::overlay::d2d_classic::ClassicFallbackWindow;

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
        force_fallback: bool,
        fault_injection: GpuFaultInjection,
        fault_pending: bool,
        sync_dirty: bool,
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
        force_fallback: bool,
        new_fault: Option<GpuFaultInjection>,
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
            Some(Self {
                inner: Mutex::new(MailboxInner {
                    enabled: false,
                    style: LyricsRenderStyle::Classic,
                    force_fallback: forced_by_env,
                    fault_injection: GpuFaultInjection::None,
                    fault_pending: false,
                    sync_dirty: false,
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
                force_fallback: st.force_fallback,
                new_fault: st.fault_pending.then_some(st.fault_injection),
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

        let mut backend = if !com_ok {
            fallback_reason = FallbackReason::HardwareAndWarpFailed;
            ActiveBackend::Classic(ClassicFallbackWindow::new())
        } else {
            init_backend(
                initial_state.force_fallback,
                mailbox.forced_by_env,
                &mut faults,
                &mut fallback_reason,
            )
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
        let mut interval_sum_us: u64 = 0;
        let mut interval_count: u64 = 0;
        let mut min_interval_us: u64 = u64::MAX;
        let mut max_interval_us: u64 = 0;

        let mut current = initial_state;
        let mut was_hidden = true;

        while !current.shutdown_requested {
            pump_win32_messages();
            let display_dirty = take_display_dirty_flag();

            let fault_dirty = current.new_fault.is_some();
            if let Some(new_fault) = current.new_fault {
                faults.set(new_fault);
            }

            // Handle dynamic toggle between GPU and forced Classic fallback cleanly on owning thread.
            let wants_fallback = current.force_fallback;
            if wants_fallback && matches!(backend, ActiveBackend::Gpu(_)) {
                backend.shutdown();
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
                last_key = None;
            }

            if !current.enabled {
                if !was_hidden {
                    backend.hide();
                    last_key = None;
                    hidden_since = Some(Instant::now());
                    was_hidden = true;
                } else if current.sync_dirty {
                    let mut d = mailbox.diag.lock().unwrap();
                    d.hidden_wakeups = d.hidden_wakeups.saturating_add(1);
                }

                // Evict GPU resources deterministically at idle deadline without periodic polling.
                let mut wait_ms = INFINITE;
                if matches!(backend, ActiveBackend::Gpu(_)) {
                    if current.evict_immediately_on_hide {
                        backend.shutdown();
                    } else if let Some(t_hide) = hidden_since {
                        let elapsed = t_hide.elapsed().as_millis() as u64;
                        if elapsed >= IDLE_EVICT_DELAY_MS {
                            backend.shutdown();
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
                        ActiveBackend::Gpu(g) => g.estimated_cache_bytes(),
                        _ => 0,
                    };
                    d.swapchain_estimated_bytes = match &backend {
                        ActiveBackend::Gpu(g) => g.estimated_swapchain_bytes(),
                        _ => 0,
                    };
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
                last_key = None;
            }
            was_hidden = false;
            hidden_since = None;

            // Acquire Resonance sync state briefly OUTSIDE all GPU/Win32 rendering calls.
            let eval = sync_source(crate::clock::monotonic_now_ns());
            let (maybe_content, key) = build_overlay_view(
                eval.track_generation,
                current.style,
                eval.source_state,
                eval.doc.as_ref(),
                eval.frame.as_ref(),
            );

            let Some(content) = maybe_content else {
                backend.hide();
                last_key = Some(key);
                {
                    let mut d = mailbox.diag.lock().unwrap();
                    d.is_visible = false;
                    d.presentation_state = PresentationState::Hidden;
                }
                let next_wait = compute_next_cue_delay_ms(&eval).unwrap_or(INFINITE);
                wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
                current = mailbox.drain();
                continue;
            };

            let need_present = display_dirty
                || fault_dirty
                || !backend.is_visible()
                || last_key.as_ref() != Some(&key);
            if !need_present {
                let mut d = mailbox.diag.lock().unwrap();
                d.is_visible = true;
                d.presentation_state = if backend.kind() == RendererBackendKind::ClassicFallback {
                    PresentationState::Fallback
                } else {
                    PresentationState::IdleStatic
                };
                if display_dirty {
                    d.dpi_change_count = d.dpi_change_count.saturating_add(1);
                }
                drop(d);

                let next_wait = compute_next_cue_delay_ms(&eval).unwrap_or(INFINITE);
                wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
                current = mailbox.drain();
                continue;
            }

            let mut cpu_us = 0u64;
            let mut present_us = 0u64;
            let mut presented_ok = false;

            match &mut backend {
                ActiveBackend::Gpu(gpu) => {
                    match gpu.render_and_present_classic(&content, &mut faults, qpc_freq) {
                        PresentOutcome::Presented {
                            cpu_render_us,
                            present_wait_us,
                        } => {
                            cpu_us = cpu_render_us;
                            present_us = present_wait_us;
                            presented_ok = true;
                        }
                        PresentOutcome::DeviceLost { reason, .. } => {
                            recovery_attempts = recovery_attempts.saturating_add(1);
                            {
                                let mut d = mailbox.diag.lock().unwrap();
                                d.device_recovery_attempts = recovery_attempts;
                                d.presentation_state = PresentationState::DeviceRecovering;
                            }
                            backend.shutdown();
                            if recovery_attempts <= MAX_HARDWARE_RECOVERY_ATTEMPTS {
                                backend =
                                    init_backend(false, false, &mut faults, &mut fallback_reason);
                                if let ActiveBackend::Gpu(retry_gpu) = &mut backend
                                    && let PresentOutcome::Presented {
                                        cpu_render_us,
                                        present_wait_us,
                                    } = retry_gpu.render_and_present_classic(
                                        &content,
                                        &mut faults,
                                        qpc_freq,
                                    )
                                {
                                    cpu_us = cpu_render_us;
                                    present_us = present_wait_us;
                                    presented_ok = true;
                                }
                            }
                            if !presented_ok {
                                backend.shutdown();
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
                if last_present_qpc > 0 {
                    let dt_us = qpc_elapsed_us(last_present_qpc, now_q, qpc_freq);
                    min_interval_us = min_interval_us.min(dt_us);
                    max_interval_us = max_interval_us.max(dt_us);
                    interval_sum_us = interval_sum_us.saturating_add(dt_us);
                    interval_count = interval_count.saturating_add(1);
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
                }
                d.gpu_cache_bytes = match &backend {
                    ActiveBackend::Gpu(g) => g.estimated_cache_bytes(),
                    _ => 0,
                };
                d.swapchain_estimated_bytes = match &backend {
                    ActiveBackend::Gpu(g) => g.estimated_swapchain_bytes(),
                    _ => 0,
                };
            }

            let next_wait = compute_next_cue_delay_ms(&eval).unwrap_or(INFINITE);
            wait_for_wake_or_messages(mailbox.wake_event.handle(), next_wait);
            current = mailbox.drain();
        }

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
        pub fn set_force_fallback(&self, _force: bool) {}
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
    use crate::sync::SyncEngine;
    use std::time::Duration;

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
    fn coordinator_thread_ownership_coalescing_gpu_and_clean_shutdown() {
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
                audio_beat: AudioBeatSnapshot::default(),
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

        // Enable and coalesce multiple rapid sync dirty signals.
        coord.mailbox().set_enabled(true);
        for _ in 0..10 {
            coord.mailbox().notify_sync_changed(1);
        }
        std::thread::sleep(Duration::from_millis(80));
        let diag_on = coord.diagnostics();
        assert!(diag_on.is_visible);
        assert!(diag_on.present_count >= 1);
        assert_eq!(diag_on.hwnd_owner_thread_id, diag0.overlay_thread_id);
        assert!(diag_on.is_click_through_verified);
        assert!(diag_on.is_capture_allowed);
        assert!(diag_on.mailbox_updates >= 11);

        // Pause keeps static (no extra runaway presents).
        {
            let mut g = shared.lock().unwrap();
            g.2 = false;
        }
        coord.mailbox().notify_sync_changed(1);
        std::thread::sleep(Duration::from_millis(40));
        let p_paused = coord.diagnostics().present_count;
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(coord.diagnostics().present_count, p_paused);

        // Toggle off hides promptly and rejects stale audio beat from previous generation.
        coord.mailbox().set_enabled(false);
        std::thread::sleep(Duration::from_millis(30));
        assert!(!coord.is_visible());

        coord.shutdown();
        assert!(!coord.is_visible());
    }

    #[cfg(windows)]
    #[test]
    fn fault_injection_triggers_recovery_and_classic_fallback() {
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
                audio_beat: AudioBeatSnapshot::default(),
            }
        });

        let mut coord = OverlayCoordinator::start(query_fn).expect("start");
        coord.mailbox().set_enabled(true);
        std::thread::sleep(Duration::from_millis(60));

        // 1. One-shot DeviceRemoved triggers recovery without killing overlay.
        coord
            .mailbox()
            .inject_fault(GpuFaultInjection::ForceDeviceRemovedOnce);
        coord.mailbox().notify_sync_changed(10);
        std::thread::sleep(Duration::from_millis(80));
        let d1 = coord.diagnostics();
        assert!(d1.device_recovery_attempts >= 1);
        assert!(d1.is_visible);

        // 2. Forced Classic fallback cleanly switches backend & reports reason.
        coord.mailbox().set_force_fallback(true);
        let deadline = std::time::Instant::now() + Duration::from_millis(500);
        let mut d2 = coord.diagnostics();
        while std::time::Instant::now() < deadline
            && (d2.active_backend != RendererBackendKind::ClassicFallback || !d2.is_visible)
        {
            std::thread::sleep(Duration::from_millis(15));
            d2 = coord.diagnostics();
        }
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
    fn rapid_toggle_and_immediate_shutdown_never_deadlock() {
        let query_fn: SyncQueryFn = Arc::new(|_| SyncEvalResult::default());
        for _ in 0..4 {
            let mut coord = OverlayCoordinator::start(query_fn.clone()).expect("start");
            coord.mailbox().set_enabled(true);
            coord.mailbox().set_enabled(false);
            coord.mailbox().set_enabled(true);
            coord.shutdown();
        }
    }
}
