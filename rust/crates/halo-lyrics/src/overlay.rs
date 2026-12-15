//! Native Rust Classic Lyrics Overlay (`Direct2D` + `DirectWrite`).
//!
//! Stage 1 (Ignition): Provides the shared renderer-independent Classic view builder,
//! backend/diagnostic enums, typed DirectWrite + Direct2D Classic painting helpers,
//! and the validated `ClassicFallbackWindow` (`ID2D1DCRenderTarget` + `UpdateLayeredWindow`).

use std::sync::Arc;

use crate::model::{LyricLine, LyricsDocument, SyncQuality};
use crate::sync::{ActiveLineState, SyncFrame};

/// Reserved lyrics rendering style identifiers (Stage 0 / Project Prism).
/// Only `Classic` (`0`) is selectable and implemented in Stage 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum LyricsRenderStyle {
    #[default]
    Classic = 0,
    Constellation = 1,
    Fisheye = 2,
    FisheyeVisual = 3,
    Code = 4,
    NativeDesign = 5,
    NativeNotifs = 6,
}

impl LyricsRenderStyle {
    /// Resolves any reserved identifier `0..=6` regardless of implementation readiness.
    pub fn from_reserved_id(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Classic),
            1 => Some(Self::Constellation),
            2 => Some(Self::Fisheye),
            3 => Some(Self::FisheyeVisual),
            4 => Some(Self::Code),
            5 => Some(Self::NativeDesign),
            6 => Some(Self::NativeNotifs),
            _ => None,
        }
    }

    /// Returns `true` only for styles whose native renderer is complete and production-enabled.
    pub fn is_implemented(self) -> bool {
        matches!(
            self,
            Self::Classic | Self::Code | Self::NativeDesign | Self::NativeNotifs
        )
    }

    /// Accepts production-enabled styles (`0=Classic`, `4=Code`, `5=NativeDesign`, `6=NativeNotifs`),
    /// rejecting reserved unimplemented (`1..=3`) and unknown identifiers cleanly at trust boundaries.
    pub fn from_raw(value: i32) -> Option<Self> {
        Self::from_reserved_id(value).filter(|s| s.is_implemented())
    }
}

/// Active lyrics presentation backend selected by the coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum RendererBackendKind {
    #[default]
    None = 0,
    GpuHardwareDComp = 1,
    GpuWarpDComp = 2,
    ClassicFallback = 3,
}

/// Lifecycle / presentation state of the dedicated overlay coordinator.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum PresentationState {
    #[default]
    Hidden = 0,
    IdleStatic = 1,
    Presenting = 2,
    Fallback = 3,
    DeviceRecovering = 4,
    ShutDown = 5,
}

/// Reason GPU presentation degraded to WARP or `ClassicFallback`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum FallbackReason {
    #[default]
    None = 0,
    ForcedClassic = 1,
    EnvironmentForced = 2,
    HardwareAndWarpFailed = 3,
    SwapchainInitFailed = 4,
    DirectCompositionFailed = 5,
    DeviceLostExhausted = 6,
    ResizeExhausted = 7,
}

/// Deterministic fault injection hooks used by automated Stage 1 recovery tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum GpuFaultInjection {
    #[default]
    None = 0,
    ForceHardwareFail = 1,
    ForceWarpFail = 2,
    ForceSwapchainFail = 3,
    ForceDCompFail = 4,
    ForceDeviceRemovedOnce = 5,
    ForceDeviceRemovedPersistent = 6,
    ForceResizeFailureOnce = 7,
}

impl GpuFaultInjection {
    pub const fn from_raw(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::None),
            1 => Some(Self::ForceHardwareFail),
            2 => Some(Self::ForceWarpFail),
            3 => Some(Self::ForceSwapchainFail),
            4 => Some(Self::ForceDCompFail),
            5 => Some(Self::ForceDeviceRemovedOnce),
            6 => Some(Self::ForceDeviceRemovedPersistent),
            7 => Some(Self::ForceResizeFailureOnce),
            _ => None,
        }
    }
}

/// Sanitized audio-reactivity state mirrored from C++ WASAPI `AudioRenderState`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AudioBeatSnapshot {
    pub track_generation: u64,
    pub phase: f32,
    pub bloom: f32,
    pub energy: f32,
    pub beat_pulse: f32,
    pub bpm: f32,
    pub is_playing: bool,
}

impl Default for AudioBeatSnapshot {
    fn default() -> Self {
        Self {
            track_generation: 0,
            phase: 0.0,
            bloom: 0.0,
            energy: 0.0,
            beat_pulse: 0.0,
            bpm: 120.0,
            is_playing: false,
        }
    }
}

/// Telemetry & lifecycle diagnostics snapshot for Stage 1 verification and logging.
#[derive(Debug, Clone, Copy, Default)]
pub struct OverlayDiagnosticsSnapshot {
    pub active_backend: RendererBackendKind,
    pub presentation_state: PresentationState,
    pub fallback_reason: FallbackReason,
    pub overlay_thread_id: u64,
    pub hwnd_owner_thread_id: u64,
    pub is_visible: bool,
    pub is_click_through_verified: bool,
    pub is_capture_allowed: bool,
    pub force_classic_fallback: bool,
    pub frame_count: u64,
    pub present_count: u64,
    pub min_frame_interval_us: u64,
    pub max_frame_interval_us: u64,
    pub avg_frame_interval_us: u64,
    pub last_cpu_render_us: u64,
    pub last_present_wait_us: u64,
    pub mailbox_updates: u64,
    pub mailbox_coalesced: u64,
    pub hidden_wakeups: u64,
    pub hidden_audio_suppressed: u64,
    pub stale_audio_rejected: u64,
    pub device_recovery_attempts: u32,
    pub dpi_change_count: u32,
    pub gpu_cache_bytes: u64,
    pub swapchain_estimated_bytes: u64,
    pub last_shutdown_us: u64,
    // Stage 2 (Spectrum) shared rendering service counters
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
    pub artwork_width: u32,
    pub artwork_height: u32,
    pub artwork_cache_bytes: u64,
    pub artwork_display_mode: i32,
    // Stage 3 (Mirage) renderer & profiling telemetry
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

/// High-level readiness of the lyrics subsystem mirrored by the overlay.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlaySourceState {
    Idle,
    Loading,
    Ready,
    Instrumental,
    NotFound,
    OfflineMiss,
    Cancelled,
    Error,
}

/// UTF-16 range `(start_position, length)` for direct `IDWriteTextLayout` styling & hit-testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Utf16TokenSpan {
    pub start: u32,
    pub len: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayViewLine {
    pub line_index: i32,
    pub text: String,
    pub is_rtl: bool,
    pub is_background: bool,
    pub token_spans: Vec<Utf16TokenSpan>,
    pub active_token_index: Option<usize>,
}

/// Pure, renderer-independent snapshot of what Classic V0.1 should display right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayContent {
    pub header_tag: Option<String>,
    pub previous: Option<OverlayViewLine>,
    pub primary: Option<OverlayViewLine>,
    pub secondary: Option<OverlayViewLine>,
    pub next: Option<OverlayViewLine>,
    pub in_instrumental: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayRenderKey {
    pub track_generation: u64,
    pub style: LyricsRenderStyle,
    pub source_state: OverlaySourceState,
    pub sync_quality: SyncQuality,
    pub primary_line_index: i32,
    pub secondary_line_index: i32,
    pub previous_line_index: i32,
    pub next_line_index: i32,
    pub active_token_index: i32,
    pub secondary_token_index: i32,
    pub in_instrumental: bool,
    pub unsynced_scroll_anchor: i32,
}

fn contains_rtl_script(text: &str) -> bool {
    for ch in text.chars() {
        let code = ch as u32;
        if (0x0590..=0x08FF).contains(&code) || (0xFB1D..=0xFEFF).contains(&code) {
            return true;
        }
    }
    false
}

/// Aligns word/syllable tokens onto UTF-16 byte boundaries inside `line.text`.
/// If provider token slices don't match `line.text` verbatim, synthesizes aligned text cleanly.
pub fn build_view_line(
    line_index: usize,
    line: &LyricLine,
    sync_quality: SyncQuality,
    active_state: Option<&ActiveLineState>,
) -> OverlayViewLine {
    let use_tokens = !line.tokens.is_empty()
        && matches!(sync_quality, SyncQuality::Word | SyncQuality::Syllable);

    if !use_tokens {
        return OverlayViewLine {
            line_index: line_index as i32,
            text: line.text.clone(),
            is_rtl: line.is_rtl() || contains_rtl_script(&line.text),
            is_background: line.is_background,
            token_spans: Vec::new(),
            active_token_index: None,
        };
    }

    let mut spans = Vec::with_capacity(line.tokens.len());
    let mut byte_cursor = 0usize;
    let mut u16_cursor = 0u32;
    let mut all_matched = true;

    for tok in &line.tokens {
        let needle = if line.text[byte_cursor..].contains(&tok.text) {
            tok.text.as_str()
        } else {
            tok.text.trim()
        };
        if needle.is_empty() {
            spans.push(Utf16TokenSpan {
                start: u16_cursor,
                len: 0,
            });
            continue;
        }
        if let Some(rel) = line.text[byte_cursor..].find(needle) {
            let prefix = &line.text[byte_cursor..byte_cursor + rel];
            u16_cursor += prefix.encode_utf16().count() as u32;
            let len_u16 = needle.encode_utf16().count() as u32;
            spans.push(Utf16TokenSpan {
                start: u16_cursor,
                len: len_u16,
            });
            u16_cursor += len_u16;
            byte_cursor += rel + needle.len();
        } else {
            all_matched = false;
            break;
        }
    }

    let final_text = if all_matched && !spans.is_empty() {
        line.text.clone()
    } else {
        spans.clear();
        let mut rebuilt = String::new();
        let mut u16_pos = 0u32;
        for (idx, tok) in line.tokens.iter().enumerate() {
            let part = tok.text.as_str();
            if idx > 0 && !rebuilt.ends_with(' ') && !part.starts_with(' ') && !tok.is_syllable {
                rebuilt.push(' ');
                u16_pos += 1;
            }
            let len_u16 = part.encode_utf16().count() as u32;
            spans.push(Utf16TokenSpan {
                start: u16_pos,
                len: len_u16,
            });
            rebuilt.push_str(part);
            u16_pos += len_u16;
        }
        rebuilt
    };

    let active_token_index = active_state
        .and_then(|s| s.active_token.as_ref().map(|t| t.token_index))
        .filter(|&idx| idx < spans.len());

    OverlayViewLine {
        line_index: line_index as i32,
        is_rtl: line.is_rtl() || contains_rtl_script(&final_text),
        text: final_text,
        is_background: line.is_background,
        token_spans: spans,
        active_token_index,
    }
}

/// Builds discrete Classic V0.1 lyrics display content from current Resonance state.
/// Returns `(Option<OverlayContent>, OverlayRenderKey)` where `None` hides the overlay.
pub fn build_overlay_view(
    track_generation: u64,
    style: LyricsRenderStyle,
    source_state: OverlaySourceState,
    doc: Option<&Arc<LyricsDocument>>,
    frame: Option<&SyncFrame>,
) -> (Option<OverlayContent>, OverlayRenderKey) {
    let mut key = OverlayRenderKey {
        track_generation,
        style,
        source_state,
        sync_quality: doc.map_or(SyncQuality::None, |d| d.sync_quality),
        primary_line_index: -1,
        secondary_line_index: -1,
        previous_line_index: -1,
        next_line_index: -1,
        active_token_index: -1,
        secondary_token_index: -1,
        in_instrumental: false,
        unsynced_scroll_anchor: -1,
    };

    match source_state {
        OverlaySourceState::Instrumental => {
            key.in_instrumental = true;
            let content = OverlayContent {
                header_tag: None,
                previous: None,
                primary: Some(OverlayViewLine {
                    line_index: -1,
                    text: "\u{266A}  Instrumental".to_string(),
                    is_rtl: false,
                    is_background: false,
                    token_spans: Vec::new(),
                    active_token_index: None,
                }),
                secondary: None,
                next: None,
                in_instrumental: true,
            };
            return (Some(content), key);
        }
        OverlaySourceState::Ready => {}
        _ => return (None, key),
    }

    let (Some(doc), Some(frame)) = (doc, frame) else {
        return (None, key);
    };

    if doc.instrumental {
        key.in_instrumental = true;
        return (
            Some(OverlayContent {
                header_tag: None,
                previous: None,
                primary: Some(OverlayViewLine {
                    line_index: -1,
                    text: "\u{266A}  Instrumental".to_string(),
                    is_rtl: false,
                    is_background: false,
                    token_spans: Vec::new(),
                    active_token_index: None,
                }),
                secondary: None,
                next: None,
                in_instrumental: true,
            }),
            key,
        );
    }

    if doc.lines.is_empty() {
        return (None, key);
    }

    if doc.sync_quality == SyncQuality::Unsynchronized {
        let non_empty: Vec<(usize, &LyricLine)> = doc
            .lines
            .iter()
            .enumerate()
            .filter(|(_, l)| !l.text.trim().is_empty())
            .collect();
        if non_empty.is_empty() {
            return (None, key);
        }
        let anchor = frame.primary_line_index.unwrap_or(0);
        let start = anchor.min(non_empty.len().saturating_sub(1));
        key.unsynced_scroll_anchor = start as i32;
        key.primary_line_index = non_empty[start].0 as i32;

        let primary = Some(build_view_line(
            non_empty[start].0,
            non_empty[start].1,
            SyncQuality::Unsynchronized,
            None,
        ));
        let next = non_empty.get(start + 1).map(|&(idx, l)| {
            key.next_line_index = idx as i32;
            build_view_line(idx, l, SyncQuality::Unsynchronized, None)
        });
        let secondary = non_empty.get(start + 2).map(|&(idx, l)| {
            key.secondary_line_index = idx as i32;
            build_view_line(idx, l, SyncQuality::Unsynchronized, None)
        });

        return (
            Some(OverlayContent {
                header_tag: Some("Unsynchronized lyrics".to_string()),
                previous: None,
                primary,
                secondary,
                next,
                in_instrumental: false,
            }),
            key,
        );
    }

    let previous = frame.previous_line_index.and_then(|idx| {
        doc.lines.get(idx).map(|line| {
            key.previous_line_index = idx as i32;
            build_view_line(idx, line, frame.sync_quality, None)
        })
    });

    if frame.in_instrumental {
        key.in_instrumental = true;
        let next = frame.next_line_index.and_then(|idx| {
            doc.lines.get(idx).map(|line| {
                key.next_line_index = idx as i32;
                build_view_line(idx, line, frame.sync_quality, None)
            })
        });
        return (
            Some(OverlayContent {
                header_tag: None,
                previous,
                primary: Some(OverlayViewLine {
                    line_index: -1,
                    text: "\u{266A}  Instrumental".to_string(),
                    is_rtl: false,
                    is_background: false,
                    token_spans: Vec::new(),
                    active_token_index: None,
                }),
                secondary: None,
                next,
                in_instrumental: true,
            }),
            key,
        );
    }

    let primary = frame.primary_line_index.and_then(|pi| {
        doc.lines.get(pi).map(|line| {
            key.primary_line_index = pi as i32;
            let active_state = frame.active_lines.iter().find(|a| a.line_index == pi);
            let view = build_view_line(pi, line, frame.sync_quality, active_state);
            key.active_token_index = view.active_token_index.map_or(-1, |i| i as i32);
            view
        })
    });

    let secondary = frame
        .active_lines
        .iter()
        .find(|a| Some(a.line_index) != frame.primary_line_index)
        .and_then(|sec_state| {
            doc.lines.get(sec_state.line_index).map(|line| {
                key.secondary_line_index = sec_state.line_index as i32;
                let view = build_view_line(
                    sec_state.line_index,
                    line,
                    frame.sync_quality,
                    Some(sec_state),
                );
                key.secondary_token_index = view.active_token_index.map_or(-1, |i| i as i32);
                view
            })
        });

    let next = frame
        .next_line_index
        .filter(|&ni| ni as i32 != key.secondary_line_index)
        .and_then(|idx| {
            doc.lines.get(idx).map(|line| {
                key.next_line_index = idx as i32;
                build_view_line(idx, line, frame.sync_quality, None)
            })
        });

    if previous.is_none() && primary.is_none() && secondary.is_none() && next.is_none() {
        return (None, key);
    }

    (
        Some(OverlayContent {
            header_tag: None,
            previous,
            primary,
            secondary,
            next,
            in_instrumental: false,
        }),
        key,
    )
}

#[cfg(windows)]
pub mod d2d_classic {
    use super::*;
    use std::mem::size_of;
    use windows::Win32::Foundation::{COLORREF, HWND, POINT, RECT, SIZE};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_RENDER_TARGET_PROPERTIES, D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_ROUNDED_RECT,
        D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Brush, ID2D1DCRenderTarget,
        ID2D1Factory, ID2D1RenderTarget, ID2D1SolidColorBrush,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_EXTRA_BOLD,
        DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_HIT_TEST_METRICS,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_READING_DIRECTION_RIGHT_TO_LEFT,
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_METRICS, DWRITE_TEXT_RANGE,
        DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat,
        IDWriteTextLayout,
    };
    use windows::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, MonitorFromWindow, SelectObject,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT,
        HWND_TOPMOST, IDC_ARROW, IsWindowVisible, LoadCursorW, MA_NOACTIVATE, RegisterClassExW,
        SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        ShowWindow, ULW_ALPHA, UpdateLayeredWindow, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST,
        WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows::core::{IUnknown, Interface, PCWSTR, w};

    #[derive(Debug, Clone, Copy, PartialEq)]
    pub struct ClassicBoxGeometry {
        pub work_left: i32,
        pub work_top: i32,
        pub work_w: i32,
        pub work_h: i32,
        pub dpi: f32,
        pub scale: f32,
        pub box_w_dip: f32,
        pub box_h_dip: f32,
        pub h_pad_dip: f32,
        pub dst_x_px: i32,
        pub dst_y_px: i32,
        pub width_px: i32,
        pub height_px: i32,
    }

    pub struct PreparedRow {
        pub layout: IDWriteTextLayout,
        pub y: f32,
        pub is_primary: bool,
        pub hit_boxes: Vec<DWRITE_HIT_TEST_METRICS>,
    }

    pub struct ClassicDWriteEngine {
        pub factory: IDWriteFactory,
        pub fmt_active: IDWriteTextFormat,
        pub fmt_secondary: IDWriteTextFormat,
        pub fmt_muted: IDWriteTextFormat,
        pub fmt_tag: IDWriteTextFormat,
    }

    impl ClassicDWriteEngine {
        pub fn create() -> Option<Self> {
            // SAFETY: Creates shared DirectWrite factory and exact Classic V0.1 text formats.
            unsafe {
                let factory: IDWriteFactory =
                    DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
                let make_format =
                    |weight: DWRITE_FONT_WEIGHT, size: f32| -> Option<IDWriteTextFormat> {
                        let fmt = factory
                            .CreateTextFormat(
                                w!("Segoe UI"),
                                None,
                                weight,
                                DWRITE_FONT_STYLE_NORMAL,
                                DWRITE_FONT_STRETCH_NORMAL,
                                size,
                                w!("en-us"),
                            )
                            .ok()?;
                        fmt.SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER).ok()?;
                        fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR)
                            .ok()?;
                        fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_WRAP).ok()?;
                        Some(fmt)
                    };

                Some(Self {
                    fmt_active: make_format(DWRITE_FONT_WEIGHT_BOLD, 22.0)?,
                    fmt_secondary: make_format(DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.5)?,
                    fmt_muted: make_format(DWRITE_FONT_WEIGHT_MEDIUM, 14.5)?,
                    fmt_tag: make_format(DWRITE_FONT_WEIGHT_SEMI_BOLD, 11.0)?,
                    factory,
                })
            }
        }

        pub fn create_layout(
            &self,
            text: &str,
            fmt: &IDWriteTextFormat,
            max_width: f32,
            is_rtl: bool,
        ) -> Option<(IDWriteTextLayout, DWRITE_TEXT_METRICS)> {
            let wide: Vec<u16> = text.encode_utf16().collect();
            // SAFETY: Allocates DirectWrite layout over valid UTF-16 slice and queries text metrics.
            unsafe {
                let layout = self
                    .factory
                    .CreateTextLayout(&wide, fmt, max_width, 400.0)
                    .ok()?;
                if is_rtl {
                    let _ = layout.SetReadingDirection(DWRITE_READING_DIRECTION_RIGHT_TO_LEFT);
                }
                let mut metrics = DWRITE_TEXT_METRICS::default();
                layout.GetMetrics(&mut metrics).ok()?;
                Some((layout, metrics))
            }
        }
    }

    pub struct ClassicBrushes {
        pub pill_bg: ID2D1Brush,
        pub pill_border: ID2D1Brush,
        pub muted: ID2D1Brush,
        pub active: ID2D1Brush,
        pub sung: ID2D1Brush,
        pub upcoming: ID2D1Brush,
        pub token_bg: ID2D1Brush,
        pub token_bar: ID2D1Brush,
    }

    impl ClassicBrushes {
        pub fn create(rt: &ID2D1RenderTarget) -> Option<Self> {
            // SAFETY: Allocates immutable solid-color brushes bound cleanly to `rt`.
            unsafe {
                let make_brush = |r: f32, g: f32, b: f32, a: f32| -> Option<ID2D1Brush> {
                    let solid: ID2D1SolidColorBrush = rt
                        .CreateSolidColorBrush(&D2D1_COLOR_F { r, g, b, a }, None)
                        .ok()?;
                    solid.cast::<ID2D1Brush>().ok()
                };

                Some(Self {
                    pill_bg: make_brush(0.055, 0.058, 0.082, 0.78)?,
                    pill_border: make_brush(1.0, 1.0, 1.0, 0.14)?,
                    muted: make_brush(0.76, 0.79, 0.86, 0.56)?,
                    active: make_brush(1.0, 1.0, 1.0, 1.0)?,
                    sung: make_brush(1.0, 1.0, 1.0, 0.90)?,
                    upcoming: make_brush(0.84, 0.87, 0.94, 0.50)?,
                    token_bg: make_brush(0.36, 0.88, 0.92, 0.24)?,
                    token_bar: make_brush(0.36, 0.88, 0.92, 0.95)?,
                })
            }
        }
    }

    fn apply_word_highlighting(
        layout: &IDWriteTextLayout,
        line: &OverlayViewLine,
        brushes: &ClassicBrushes,
    ) -> Vec<DWRITE_HIT_TEST_METRICS> {
        let mut active_boxes = Vec::new();
        let Some(active_idx) = line.active_token_index else {
            return active_boxes;
        };
        // SAFETY: Applies DirectWrite text effects and queries hit boxes on valid UTF-16 token spans.
        unsafe {
            for (idx, span) in line.token_spans.iter().enumerate() {
                if span.len == 0 {
                    continue;
                }
                let range = DWRITE_TEXT_RANGE {
                    startPosition: span.start,
                    length: span.len,
                };
                let brush = if idx < active_idx {
                    &brushes.sung
                } else if idx == active_idx {
                    &brushes.active
                } else {
                    &brushes.upcoming
                };
                if let Ok(unk) = brush.cast::<IUnknown>() {
                    let _ = layout.SetDrawingEffect(&unk, range);
                }
                if idx == active_idx {
                    let _ = layout.SetFontWeight(DWRITE_FONT_WEIGHT_EXTRA_BOLD, range);
                    let mut count = 0u32;
                    let _ =
                        layout.HitTestTextRange(span.start, span.len, 0.0, 0.0, None, &mut count);
                    if count > 0 && count <= 16 {
                        active_boxes.resize(count as usize, DWRITE_HIT_TEST_METRICS::default());
                        let mut actual = 0u32;
                        if layout
                            .HitTestTextRange(
                                span.start,
                                span.len,
                                0.0,
                                0.0,
                                Some(active_boxes.as_mut_slice()),
                                &mut actual,
                            )
                            .is_ok()
                        {
                            active_boxes.truncate(actual as usize);
                        } else {
                            active_boxes.clear();
                        }
                    }
                }
            }
        }
        active_boxes
    }

    /// Queries the active monitor's work area and DPI for overlay placement.
    pub fn query_monitor_metrics(hwnd: HWND) -> (i32, i32, i32, i32, f32) {
        // SAFETY: Queries monitor work area and per-window DPI via standard Win32 APIs.
        unsafe {
            let hmon = if !hwnd.0.is_null() {
                MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY)
            } else {
                MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY)
            };
            let mut mi = MONITORINFO {
                cbSize: size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            let (l, t, w, h) = if GetMonitorInfoW(hmon, &mut mi).as_bool() {
                (
                    mi.rcWork.left,
                    mi.rcWork.top,
                    (mi.rcWork.right - mi.rcWork.left).max(640),
                    (mi.rcWork.bottom - mi.rcWork.top).max(480),
                )
            } else {
                (0, 0, 1920, 1080)
            };
            let dpi = if !hwnd.0.is_null() {
                GetDpiForWindow(hwnd).max(96) as f32
            } else {
                96.0
            };
            (l, t, w, h, dpi)
        }
    }

    /// Builds exact Classic V0.1 row layouts and computes DPI-scaled pill dimensions + placement.
    pub fn build_classic_geometry(
        hwnd: HWND,
        dwrite: &ClassicDWriteEngine,
        brushes: &ClassicBrushes,
        content: &OverlayContent,
    ) -> (ClassicBoxGeometry, Vec<PreparedRow>) {
        let (work_left, work_top, work_w, work_h, dpi) = query_monitor_metrics(hwnd);
        let scale = dpi / 96.0;
        let work_w_dip = (work_w as f32) / scale;
        let work_h_dip = (work_h as f32) / scale;
        let box_w_dip = (work_w_dip * 0.56).clamp(520.0, (work_w_dip - 48.0).min(860.0));
        let h_pad_dip = 28.0f32;
        let v_pad_dip = 16.0f32;
        let text_w_dip = (box_w_dip - h_pad_dip * 2.0).max(240.0);

        let mut rows = Vec::with_capacity(4);
        let mut cursor_y = v_pad_dip;

        if let Some(tag) = &content.header_tag
            && let Some((layout, m)) = dwrite.create_layout(tag, &dwrite.fmt_tag, text_w_dip, false)
        {
            rows.push(PreparedRow {
                layout,
                y: cursor_y,
                is_primary: false,
                hit_boxes: Vec::new(),
            });
            cursor_y += m.height + 6.0;
        }

        if let Some(prev) = &content.previous
            && !prev.text.trim().is_empty()
            && let Some((layout, m)) =
                dwrite.create_layout(&prev.text, &dwrite.fmt_muted, text_w_dip, prev.is_rtl)
        {
            rows.push(PreparedRow {
                layout,
                y: cursor_y,
                is_primary: false,
                hit_boxes: Vec::new(),
            });
            cursor_y += m.height + 6.0;
        }

        if let Some(prim) = &content.primary
            && !prim.text.trim().is_empty()
            && let Some((layout, m)) =
                dwrite.create_layout(&prim.text, &dwrite.fmt_active, text_w_dip, prim.is_rtl)
        {
            let hit_boxes = apply_word_highlighting(&layout, prim, brushes);
            rows.push(PreparedRow {
                layout,
                y: cursor_y,
                is_primary: true,
                hit_boxes,
            });
            cursor_y += m.height + 6.0;
        }

        if let Some(sec) = &content.secondary
            && !sec.text.trim().is_empty()
            && let Some((layout, m)) =
                dwrite.create_layout(&sec.text, &dwrite.fmt_secondary, text_w_dip, sec.is_rtl)
        {
            let hit_boxes = apply_word_highlighting(&layout, sec, brushes);
            rows.push(PreparedRow {
                layout,
                y: cursor_y,
                is_primary: false,
                hit_boxes,
            });
            cursor_y += m.height + 6.0;
        }

        if let Some(next) = &content.next
            && !next.text.trim().is_empty()
            && let Some((layout, m)) =
                dwrite.create_layout(&next.text, &dwrite.fmt_muted, text_w_dip, next.is_rtl)
        {
            rows.push(PreparedRow {
                layout,
                y: cursor_y,
                is_primary: false,
                hit_boxes: Vec::new(),
            });
            cursor_y += m.height;
        }

        let box_h_dip = (cursor_y + v_pad_dip).clamp(64.0, (work_h_dip * 0.42).max(160.0));
        let width_px = (box_w_dip * scale).ceil().max(16.0) as i32;
        let height_px = (box_h_dip * scale).ceil().max(16.0) as i32;
        let dst_x_px = work_left + ((work_w - width_px) / 2);
        let bottom_margin_px = (28.0 * scale).round() as i32;
        let dst_y_px = (work_top + work_h - height_px - bottom_margin_px).max(work_top + 16);

        let geom = ClassicBoxGeometry {
            work_left,
            work_top,
            work_w,
            work_h,
            dpi,
            scale,
            box_w_dip,
            box_h_dip,
            h_pad_dip,
            dst_x_px,
            dst_y_px,
            width_px,
            height_px,
        };
        (geom, rows)
    }

    /// Paints prepared Classic layout rows onto any premultiplied Direct2D render target
    /// (`ID2D1DeviceContext` for GPU DirectComposition or `ID2D1DCRenderTarget` for V0.1 fallback).
    pub fn paint_classic_to_target(
        rt: &ID2D1RenderTarget,
        brushes: &ClassicBrushes,
        geom: &ClassicBoxGeometry,
        rows: &[PreparedRow],
    ) {
        // SAFETY: Caller has called `BeginDraw` on `rt` with valid DPI and target bound.
        unsafe {
            rt.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));

            let pill_rect = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: 1.0,
                    top: 1.0,
                    right: geom.box_w_dip - 1.0,
                    bottom: geom.box_h_dip - 1.0,
                },
                radiusX: 14.0,
                radiusY: 14.0,
            };
            rt.FillRoundedRectangle(&pill_rect, &brushes.pill_bg);
            rt.DrawRoundedRectangle(&pill_rect, &brushes.pill_border, 1.0, None);

            for row in rows {
                for hb in &row.hit_boxes {
                    if hb.width <= 0.5 || hb.height <= 0.5 {
                        continue;
                    }
                    let hl_pill = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: geom.h_pad_dip + hb.left - 4.0,
                            top: row.y + hb.top - 1.0,
                            right: geom.h_pad_dip + hb.left + hb.width + 4.0,
                            bottom: row.y + hb.top + hb.height + 1.0,
                        },
                        radiusX: 5.0,
                        radiusY: 5.0,
                    };
                    rt.FillRoundedRectangle(&hl_pill, &brushes.token_bg);

                    let bar = D2D1_ROUNDED_RECT {
                        rect: D2D_RECT_F {
                            left: geom.h_pad_dip + hb.left - 1.0,
                            top: row.y + hb.top + hb.height - 1.5,
                            right: geom.h_pad_dip + hb.left + hb.width + 1.0,
                            bottom: row.y + hb.top + hb.height + 1.0,
                        },
                        radiusX: 1.2,
                        radiusY: 1.2,
                    };
                    rt.FillRoundedRectangle(&bar, &brushes.token_bar);
                }

                let default_brush = if row.is_primary {
                    &brushes.active
                } else if !row.hit_boxes.is_empty() {
                    &brushes.sung
                } else {
                    &brushes.muted
                };
                rt.DrawTextLayout(
                    windows_numerics::Vector2 {
                        X: geom.h_pad_dip,
                        Y: row.y,
                    },
                    &row.layout,
                    default_brush,
                    D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT,
                );
            }
        }
    }

    unsafe extern "system" fn fallback_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: windows::Win32::Foundation::WPARAM,
        lparam: windows::Win32::Foundation::LPARAM,
    ) -> windows::Win32::Foundation::LRESULT {
        match msg {
            WM_MOUSEACTIVATE => windows::Win32::Foundation::LRESULT(MA_NOACTIVATE as isize),
            WM_NCHITTEST => windows::Win32::Foundation::LRESULT(HTTRANSPARENT as isize),
            WM_ERASEBKGND => windows::Win32::Foundation::LRESULT(1),
            // SAFETY: Forwards unhandled messages to default Win32 handler.
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }

    struct DibSurface {
        hdc: HDC,
        hbmp: HBITMAP,
        old_obj: HGDIOBJ,
        width_px: i32,
        height_px: i32,
    }

    impl DibSurface {
        fn new(width_px: i32, height_px: i32) -> Option<Self> {
            // SAFETY: Allocates top-down 32-bit BGRA DIB section compatible with UpdateLayeredWindow.
            unsafe {
                let hdc = CreateCompatibleDC(None);
                if hdc.0.is_null() {
                    return None;
                }
                let mut bmi = BITMAPINFO::default();
                bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = width_px;
                bmi.bmiHeader.biHeight = -height_px;
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB.0;

                let mut bits = std::ptr::null_mut();
                let Ok(hbmp) =
                    CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0)
                else {
                    let _ = DeleteDC(hdc);
                    return None;
                };
                if hbmp.0.is_null() {
                    let _ = DeleteDC(hdc);
                    return None;
                }
                let old_obj = SelectObject(hdc, HGDIOBJ(hbmp.0));
                Some(Self {
                    hdc,
                    hbmp,
                    old_obj,
                    width_px,
                    height_px,
                })
            }
        }
    }

    impl Drop for DibSurface {
        fn drop(&mut self) {
            // SAFETY: Restores previous GDI object and frees DIB + memory DC.
            unsafe {
                if !self.hdc.0.is_null() {
                    if !self.old_obj.0.is_null() {
                        let _ = SelectObject(self.hdc, self.old_obj);
                    }
                    if !self.hbmp.0.is_null() {
                        let _ = DeleteObject(HGDIOBJ(self.hbmp.0));
                    }
                    let _ = DeleteDC(self.hdc);
                }
            }
        }
    }

    struct ClassicDcResources {
        _d2d_factory: ID2D1Factory,
        dwrite: ClassicDWriteEngine,
        dc_rt: ID2D1DCRenderTarget,
        rt_base: ID2D1RenderTarget,
        brushes: ClassicBrushes,
    }

    impl ClassicDcResources {
        fn create() -> Option<Self> {
            // SAFETY: Creates Direct2D DC render target + grayscale AA + DirectWrite + brushes.
            unsafe {
                let d2d_factory: ID2D1Factory =
                    D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).ok()?;
                let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
                    r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0,
                    dpiY: 96.0,
                    ..Default::default()
                };
                let dc_rt = d2d_factory.CreateDCRenderTarget(&rt_props).ok()?;
                let rt_base: ID2D1RenderTarget = dc_rt.cast().ok()?;
                rt_base.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
                let brushes = ClassicBrushes::create(&rt_base)?;
                let dwrite = ClassicDWriteEngine::create()?;
                Some(Self {
                    _d2d_factory: d2d_factory,
                    dwrite,
                    dc_rt,
                    rt_base,
                    brushes,
                })
            }
        }
    }

    const FALLBACK_CLASS_NAME: PCWSTR = w!("HaloClassicLyricsOverlayClass");
    static FALLBACK_CLASS_ONCE: std::sync::Once = std::sync::Once::new();

    fn register_fallback_class() {
        FALLBACK_CLASS_ONCE.call_once(|| {
            // SAFETY: Registers shared process window class once, preventing multi-thread UnregisterClassW races.
            unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();
                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(fallback_wnd_proc),
                    hInstance: hinst.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                    lpszClassName: FALLBACK_CLASS_NAME,
                    ..Default::default()
                };
                let _ = RegisterClassExW(&wc);
            }
        });
    }

    /// Validated Classic V0.1 layered-window fallback renderer (`ID2D1DCRenderTarget`).
    pub struct ClassicFallbackWindow {
        hwnd: HWND,
        owner_thread_id: u32,
        d2d: Option<ClassicDcResources>,
        dib: Option<DibSurface>,
    }

    // SAFETY: Created, presented, and destroyed strictly on its owning thread.
    unsafe impl Send for ClassicFallbackWindow {}

    impl ClassicFallbackWindow {
        pub fn new() -> Self {
            Self {
                hwnd: HWND::default(),
                owner_thread_id: 0,
                d2d: None,
                dib: None,
            }
        }

        pub fn hwnd(&self) -> HWND {
            self.hwnd
        }

        pub fn owner_thread_id(&self) -> u32 {
            self.owner_thread_id
        }

        pub fn is_visible(&self) -> bool {
            if self.hwnd.0.is_null() {
                return false;
            }
            // SAFETY: Queries Win32 visibility on owned HWND.
            unsafe { IsWindowVisible(self.hwnd).as_bool() }
        }

        pub fn hide(&mut self) {
            if !self.hwnd.0.is_null() {
                // SAFETY: Hides owned layered HWND cleanly without activating.
                unsafe {
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
            }
        }

        pub fn release_surface_buffers(&mut self) {
            self.dib = None;
        }

        pub fn shutdown(&mut self) {
            self.hide();
            self.dib = None;
            self.d2d = None;

            if !self.hwnd.0.is_null() {
                // SAFETY: Enforces strict same-thread HWND destruction.
                unsafe {
                    if GetCurrentThreadId() == self.owner_thread_id {
                        let _ = DestroyWindow(self.hwnd);
                    }
                }
                self.hwnd = HWND::default();
            }
        }

        fn ensure_window(&mut self) -> bool {
            if !self.hwnd.0.is_null() {
                return self.d2d.is_some();
            }
            register_fallback_class();
            // SAFETY: Registers layered non-activating click-through window on current thread.
            unsafe {
                let hinst = GetModuleHandleW(None).unwrap_or_default();

                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;
                let Ok(hwnd) = CreateWindowExW(
                    ex_style,
                    FALLBACK_CLASS_NAME,
                    w!("Halo Classic Lyrics"),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    None,
                    None,
                    Some(hinst.into()),
                    None,
                ) else {
                    return false;
                };
                if hwnd.0.is_null() {
                    return false;
                }
                self.hwnd = hwnd;
                self.owner_thread_id = GetCurrentThreadId();
                self.d2d = ClassicDcResources::create();
                self.d2d.is_some()
            }
        }

        pub fn render_and_present(&mut self, content: &OverlayContent) -> bool {
            if !self.ensure_window() {
                return false;
            }
            let Some(d2d) = self.d2d.as_ref() else {
                return false;
            };
            let (geom, rows) =
                build_classic_geometry(self.hwnd, &d2d.dwrite, &d2d.brushes, content);

            let need_new_dib = self
                .dib
                .as_ref()
                .is_none_or(|d| d.width_px != geom.width_px || d.height_px != geom.height_px);
            if need_new_dib {
                self.dib = DibSurface::new(geom.width_px, geom.height_px);
            }
            let Some(dib) = self.dib.as_ref() else {
                return false;
            };

            let rc_px = RECT {
                left: 0,
                top: 0,
                right: geom.width_px,
                bottom: geom.height_px,
            };

            // SAFETY: Draws Classic rows to offscreen DIB via Direct2D and presents via UpdateLayeredWindow.
            unsafe {
                d2d.rt_base.SetDpi(geom.dpi, geom.dpi);
                if d2d.dc_rt.BindDC(dib.hdc, &rc_px).is_err() {
                    return false;
                }
                d2d.rt_base.BeginDraw();
                paint_classic_to_target(&d2d.rt_base, &d2d.brushes, &geom, &rows);
                if d2d.rt_base.EndDraw(None, None).is_err() {
                    return false;
                }

                let pt_dst = POINT {
                    x: geom.dst_x_px,
                    y: geom.dst_y_px,
                };
                let pt_src = POINT { x: 0, y: 0 };
                let sz_wnd = SIZE {
                    cx: geom.width_px,
                    cy: geom.height_px,
                };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };

                if !self.is_visible() {
                    let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                let _ = SetWindowPos(
                    self.hwnd,
                    Some(HWND_TOPMOST),
                    geom.dst_x_px,
                    geom.dst_y_px,
                    geom.width_px,
                    geom.height_px,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
                let _ = UpdateLayeredWindow(
                    self.hwnd,
                    None,
                    Some(&pt_dst),
                    Some(&sz_wnd),
                    Some(dib.hdc),
                    Some(&pt_src),
                    COLORREF::default(),
                    Some(&blend),
                    ULW_ALPHA,
                );
            }
            true
        }
    }

    impl Drop for ClassicFallbackWindow {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl Default for ClassicFallbackWindow {
        fn default() -> Self {
            Self::new()
        }
    }

    /// Synchronous Classic V0.1 window controller retained for direct unit testing & fallback validation.
    pub struct NativeOverlayWindow {
        fallback: ClassicFallbackWindow,
        last_key: Option<OverlayRenderKey>,
        enabled: bool,
        style: LyricsRenderStyle,
    }

    impl NativeOverlayWindow {
        pub fn new() -> Self {
            Self {
                fallback: ClassicFallbackWindow::new(),
                last_key: None,
                enabled: false,
                style: LyricsRenderStyle::Classic,
            }
        }

        pub fn set_enabled(&mut self, enabled: bool) {
            self.enabled = enabled;
            if !enabled {
                self.hide();
                self.last_key = None;
            }
        }

        pub fn is_enabled(&self) -> bool {
            self.enabled
        }

        pub fn set_style(&mut self, style: LyricsRenderStyle) {
            if self.style != style {
                self.style = style;
                self.last_key = None;
            }
        }

        pub fn style(&self) -> LyricsRenderStyle {
            self.style
        }

        pub fn is_visible(&self) -> bool {
            self.fallback.is_visible()
        }

        pub fn hide(&mut self) {
            self.fallback.hide();
        }

        pub fn shutdown(&mut self) {
            self.last_key = None;
            self.fallback.shutdown();
        }

        pub fn update(
            &mut self,
            track_generation: u64,
            source_state: OverlaySourceState,
            doc: Option<&Arc<LyricsDocument>>,
            frame: Option<&SyncFrame>,
        ) {
            if !self.enabled {
                if self.is_visible() {
                    self.hide();
                }
                return;
            }

            let (maybe_content, key) =
                build_overlay_view(track_generation, self.style, source_state, doc, frame);

            let Some(content) = maybe_content else {
                self.last_key = Some(key);
                if self.is_visible() {
                    self.hide();
                }
                return;
            };

            if self.last_key.as_ref() == Some(&key) && self.is_visible() {
                return;
            }

            if self.fallback.render_and_present(&content) {
                self.last_key = Some(key);
            }
        }
    }

    impl Default for NativeOverlayWindow {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(not(windows))]
pub mod d2d_classic {
    use super::*;

    pub struct NativeOverlayWindow {
        enabled: bool,
        style: LyricsRenderStyle,
    }

    impl NativeOverlayWindow {
        pub fn new() -> Self {
            Self {
                enabled: false,
                style: LyricsRenderStyle::Classic,
            }
        }
        pub fn set_enabled(&mut self, enabled: bool) {
            self.enabled = enabled;
        }
        pub fn is_enabled(&self) -> bool {
            self.enabled
        }
        pub fn set_style(&mut self, style: LyricsRenderStyle) {
            self.style = style;
        }
        pub fn style(&self) -> LyricsRenderStyle {
            self.style
        }
        pub fn is_visible(&self) -> bool {
            false
        }
        pub fn hide(&mut self) {}
        pub fn shutdown(&mut self) {}
        pub fn update(
            &mut self,
            _track_generation: u64,
            _source_state: OverlaySourceState,
            _doc: Option<&Arc<LyricsDocument>>,
            _frame: Option<&SyncFrame>,
        ) {
        }
    }
}

pub use d2d_classic::NativeOverlayWindow;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, LyricsFormat, TimingProvenance, VocalAgent};
    use crate::sync::SyncEngine;

    fn sample_word_doc() -> Arc<LyricsDocument> {
        let mut doc = LyricsDocument {
            provider_id: "test_provider".to_string(),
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
                start_ms: 500,
                end_ms: Some(3000),
                text: "First muted line".to_string(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            },
            LyricLine {
                start_ms: 4000,
                end_ms: Some(8000),
                text: "Shining ✨ night".to_string(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: vec![
                    LyricToken {
                        start_ms: 4000,
                        end_ms: Some(5000),
                        text: "Shining".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 5000,
                        end_ms: Some(6500),
                        text: "✨".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                    LyricToken {
                        start_ms: 6500,
                        end_ms: Some(8000),
                        text: "night".to_string(),
                        is_background: false,
                        is_syllable: false,
                    },
                ],
                tokens_provenance: TimingProvenance::GenuineProvider,
            },
            LyricLine {
                start_ms: 9000,
                end_ms: Some(12000),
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

    #[test]
    fn utf16_token_spans_align_surrogates_and_highlight_instantly() {
        let doc = sample_word_doc();
        let mut engine = SyncEngine::new();
        engine.set_document(Some(doc.clone()));

        let frame = engine.query(5200);
        let (maybe, key) = build_overlay_view(
            7,
            LyricsRenderStyle::Classic,
            OverlaySourceState::Ready,
            Some(&doc),
            Some(&frame),
        );
        let content = maybe.expect("expected active content");
        let primary = content.primary.expect("expected primary line");
        assert_eq!(primary.line_index, 1);
        assert_eq!(primary.active_token_index, Some(1));
        assert_eq!(primary.token_spans.len(), 3);
        assert_eq!(primary.token_spans[0], Utf16TokenSpan { start: 0, len: 7 });
        assert_eq!(primary.token_spans[1], Utf16TokenSpan { start: 8, len: 1 });
        assert_eq!(primary.token_spans[2], Utf16TokenSpan { start: 10, len: 5 });
        assert_eq!(key.active_token_index, 1);

        let next = content.next.expect("expected next line");
        assert!(next.is_rtl, "Arabic line must flag RTL text direction");
    }

    #[test]
    fn hides_when_disabled_or_not_ready_and_shows_instrumental() {
        let (none_idle, _) = build_overlay_view(
            1,
            LyricsRenderStyle::Classic,
            OverlaySourceState::NotFound,
            None,
            None,
        );
        assert!(none_idle.is_none());

        let (inst, key) = build_overlay_view(
            1,
            LyricsRenderStyle::Classic,
            OverlaySourceState::Instrumental,
            None,
            None,
        );
        let c = inst.expect("instrumental cue should display");
        assert!(c.in_instrumental);
        assert!(key.in_instrumental);
        assert!(c.primary.unwrap().text.contains("Instrumental"));
    }

    #[test]
    fn overlay_window_lifecycle_respects_toggle_and_shuts_down_cleanly() {
        let doc = sample_word_doc();
        let mut engine = SyncEngine::new();
        engine.set_document(Some(doc.clone()));
        let frame = engine.query(4500);

        let mut win = NativeOverlayWindow::new();
        assert!(!win.is_enabled());
        assert!(!win.is_visible());

        win.update(1, OverlaySourceState::Ready, Some(&doc), Some(&frame));
        assert!(!win.is_visible());

        win.set_enabled(true);
        win.update(1, OverlaySourceState::Ready, Some(&doc), Some(&frame));
        assert!(win.is_visible());

        win.set_enabled(false);
        assert!(!win.is_visible());

        win.shutdown();
        assert!(!win.is_visible());
    }

    #[test]
    fn style_registry_reserves_seven_ids_but_allows_only_classic() {
        assert_eq!(LyricsRenderStyle::Classic as i32, 0);
        for implemented_id in [0, 4, 5, 6] {
            let parsed = LyricsRenderStyle::from_raw(implemented_id).expect("implemented style");
            assert!(parsed.is_implemented());
            assert_eq!(parsed as i32, implemented_id);
        }
        for reserved_id in 1..=3 {
            let parsed = LyricsRenderStyle::from_reserved_id(reserved_id).expect("reserved id");
            assert!(!parsed.is_implemented());
            assert_eq!(LyricsRenderStyle::from_raw(reserved_id), None);
        }
        assert_eq!(LyricsRenderStyle::from_reserved_id(7), None);
        assert_eq!(LyricsRenderStyle::from_raw(-1), None);
        assert_eq!(LyricsRenderStyle::from_raw(99), None);
    }
}
