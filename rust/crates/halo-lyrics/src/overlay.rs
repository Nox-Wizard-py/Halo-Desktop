//! Native Rust Classic V0.1 Lyrics Overlay (`Direct2D` + `DirectWrite`).
//!
//! Renders discrete, zero-animation desktop lyrics synchronized directly by
//! `halo_lyrics::sync::SyncEngine` onto a click-through, non-activating
//! `WS_EX_LAYERED` Win32 overlay window via `ID2D1DCRenderTarget` + `UpdateLayeredWindow`.

use std::sync::Arc;

use crate::model::{LyricLine, LyricsDocument, SyncQuality};
use crate::sync::{ActiveLineState, SyncFrame};

/// Extensible lyrics rendering style selector (Phase 2C.0 supports Classic only).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(i32)]
pub enum LyricsRenderStyle {
    #[default]
    Classic = 0,
}

impl LyricsRenderStyle {
    pub fn from_raw(value: i32) -> Option<Self> {
        match value {
            0 => Some(Self::Classic),
            _ => None,
        }
    }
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
mod win_impl {
    use super::*;
    use std::ffi::c_void;
    use std::mem::size_of;
    use std::ptr::null_mut;

    use windows_sys::Win32::Foundation::{
        COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM,
    };
    use windows_sys::Win32::Graphics::Gdi::{
        AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION,
        CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject,
        GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ, MONITOR_DEFAULTTOPRIMARY, MONITORINFO,
        MonitorFromPoint, SelectObject,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, HTTRANSPARENT,
        HWND_TOPMOST, IDC_ARROW, IsWindowVisible, LoadCursorW, MA_NOACTIVATE, RegisterClassExW,
        SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos,
        ShowWindow, ULW_ALPHA, UnregisterClassW, UpdateLayeredWindow, WM_ERASEBKGND,
        WM_MOUSEACTIVATE, WM_NCHITTEST, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE,
        WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    };
    use windows_sys::core::BOOL;

    type Hresult = i32;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    const IID_ID2D1_FACTORY: Guid = Guid {
        data1: 0x0615_2247,
        data2: 0x6F50,
        data3: 0x465A,
        data4: [0x92, 0x45, 0x11, 0x8B, 0xFD, 0x3B, 0x60, 0x07],
    };

    const IID_IDWRITE_FACTORY: Guid = Guid {
        data1: 0xB859_EE5A,
        data2: 0xD838,
        data3: 0x4B5B,
        data4: [0xA2, 0xE8, 0x1A, 0xDC, 0x7D, 0x93, 0xDB, 0x48],
    };

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1ColorF {
        r: f32,
        g: f32,
        b: f32,
        a: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1Point2F {
        x: f32,
        y: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1RectF {
        left: f32,
        top: f32,
        right: f32,
        bottom: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1RoundedRect {
        rect: D2D1RectF,
        radius_x: f32,
        radius_y: f32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1PixelFormat {
        format: u32,     // DXGI_FORMAT_B8G8R8A8_UNORM = 87
        alpha_mode: u32, // D2D1_ALPHA_MODE_PREMULTIPLIED = 1
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct D2D1RenderTargetProperties {
        rt_type: u32, // DEFAULT = 0
        pixel_format: D2D1PixelFormat,
        dpi_x: f32,
        dpi_y: f32,
        usage: u32,
        min_level: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct DWriteTextRange {
        start_position: u32,
        length: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DWriteTextMetrics {
        left: f32,
        top: f32,
        width: f32,
        width_including_trailing_whitespace: f32,
        height: f32,
        layout_width: f32,
        layout_height: f32,
        max_bidi_reordering_depth: u32,
        line_count: u32,
    }

    #[repr(C)]
    #[derive(Clone, Copy, Default)]
    struct DWriteHitTestMetrics {
        text_position: u32,
        length: u32,
        left: f32,
        top: f32,
        width: f32,
        height: f32,
        bidi_level: u32,
        is_text: BOOL,
        is_trimmed: BOOL,
    }

    #[link(name = "d2d1")]
    unsafe extern "system" {
        fn D2D1CreateFactory(
            factory_type: u32,
            riid: *const Guid,
            factory_options: *const c_void,
            factory: *mut *mut c_void,
        ) -> Hresult;
    }

    #[link(name = "dwrite")]
    unsafe extern "system" {
        fn DWriteCreateFactory(
            factory_type: u32,
            iid: *const Guid,
            factory: *mut *mut c_void,
        ) -> Hresult;
    }

    struct ComPtr {
        ptr: *mut c_void,
    }

    impl ComPtr {
        fn new(ptr: *mut c_void) -> Option<Self> {
            if ptr.is_null() {
                None
            } else {
                Some(Self { ptr })
            }
        }

        fn as_ptr(&self) -> *mut c_void {
            self.ptr
        }

        unsafe fn vtbl_slot(&self, index: usize) -> *const c_void {
            // SAFETY: Valid COM object starts with vtable pointer at offset 0.
            unsafe {
                let vtbl = *(self.ptr as *const *const *const c_void);
                *vtbl.add(index)
            }
        }
    }

    impl Drop for ComPtr {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: `Release` is slot 2 of `IUnknown` on every COM object.
                unsafe {
                    let release_fn: extern "system" fn(*mut c_void) -> u32 =
                        std::mem::transmute(self.vtbl_slot(2));
                    release_fn(self.ptr);
                }
                self.ptr = null_mut();
            }
        }
    }

    // Verified Windows SDK COM vtable indices (IUnknown occupies slots 0..3).
    mod vtbl {
        // ID2D1Factory (+3 IUnknown)
        pub const D2D_CREATE_DC_RT: usize = 3 + 13;

        // ID2D1RenderTarget (+3 IUnknown + 1 ID2D1Resource)
        pub const RT_CREATE_SOLID_BRUSH: usize = 4 + 4;
        pub const RT_DRAW_ROUNDED_RECT: usize = 4 + 14;
        pub const RT_FILL_ROUNDED_RECT: usize = 4 + 15;
        pub const RT_DRAW_TEXT_LAYOUT: usize = 4 + 24;
        pub const RT_SET_TEXT_AA_MODE: usize = 4 + 30;
        pub const RT_CLEAR: usize = 4 + 43;
        pub const RT_BEGIN_DRAW: usize = 4 + 44;
        pub const RT_END_DRAW: usize = 4 + 45;
        pub const RT_SET_DPI: usize = 4 + 47;

        // ID2D1DCRenderTarget (+3 IUnknown + 1 Resource + 53 RenderTarget)
        pub const DC_RT_BIND_DC: usize = 4 + 53;

        // ID2D1SolidColorBrush (+3 IUnknown + 1 Resource + 4 Brush)
        pub const BRUSH_SET_COLOR: usize = 8;

        // IDWriteFactory (+3 IUnknown)
        pub const DW_CREATE_TEXT_FORMAT: usize = 3 + 12;
        pub const DW_CREATE_TEXT_LAYOUT: usize = 3 + 15;

        // IDWriteTextFormat (+3 IUnknown)
        pub const FMT_SET_TEXT_ALIGN: usize = 3;
        pub const FMT_SET_PARA_ALIGN: usize = 3 + 1;
        pub const FMT_SET_WORD_WRAPPING: usize = 3 + 2;
        pub const FMT_SET_READING_DIR: usize = 3 + 3;

        // IDWriteTextLayout (+3 IUnknown + 25 IDWriteTextFormat)
        pub const LAY_SET_FONT_WEIGHT: usize = 28 + 4;
        pub const LAY_SET_DRAWING_EFFECT: usize = 28 + 10;
        pub const LAY_GET_METRICS: usize = 28 + 32;
        pub const LAY_HIT_TEST_TEXT_RANGE: usize = 28 + 38;
    }

    fn utf16_null(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    unsafe extern "system" fn overlay_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_MOUSEACTIVATE => MA_NOACTIVATE as LRESULT,
            WM_NCHITTEST => HTTRANSPARENT as LRESULT,
            WM_ERASEBKGND => 1,
            // SAFETY: Forward remaining window messages to default OS handler.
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
            if width_px <= 0 || height_px <= 0 {
                return None;
            }
            // SAFETY: Allocates top-down 32bpp DIB backed by memory DC.
            unsafe {
                let hdc = CreateCompatibleDC(null_mut());
                if hdc.is_null() {
                    return None;
                }
                let mut bmi: BITMAPINFO = std::mem::zeroed();
                bmi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
                bmi.bmiHeader.biWidth = width_px;
                bmi.bmiHeader.biHeight = -height_px;
                bmi.bmiHeader.biPlanes = 1;
                bmi.bmiHeader.biBitCount = 32;
                bmi.bmiHeader.biCompression = BI_RGB;

                let mut bits: *mut c_void = null_mut();
                let hbmp = CreateDIBSection(hdc, &bmi, DIB_RGB_COLORS, &mut bits, null_mut(), 0);
                if hbmp.is_null() {
                    DeleteDC(hdc);
                    return None;
                }
                let old_obj = SelectObject(hdc, hbmp as HGDIOBJ);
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
            // SAFETY: Restores previous GDI object and releases DIB + memory DC.
            unsafe {
                if !self.hdc.is_null() {
                    if !self.old_obj.is_null() {
                        SelectObject(self.hdc, self.old_obj);
                    }
                    if !self.hbmp.is_null() {
                        DeleteObject(self.hbmp as HGDIOBJ);
                    }
                    DeleteDC(self.hdc);
                }
            }
        }
    }

    struct D2dResources {
        _d2d_factory: ComPtr,
        dwrite_factory: ComPtr,
        dc_rt: ComPtr,
        brush_pill_bg: ComPtr,
        brush_pill_border: ComPtr,
        brush_muted: ComPtr,
        brush_active: ComPtr,
        brush_sung: ComPtr,
        brush_upcoming: ComPtr,
        brush_token_bg: ComPtr,
        brush_token_bar: ComPtr,
        fmt_active: ComPtr,
        fmt_secondary: ComPtr,
        fmt_muted: ComPtr,
        fmt_tag: ComPtr,
    }

    impl D2dResources {
        fn create() -> Option<Self> {
            // SAFETY: Initializes Direct2D + DirectWrite factories, DC render target, brushes, and text formats.
            unsafe {
                let mut d2d_raw: *mut c_void = null_mut();
                if D2D1CreateFactory(0, &IID_ID2D1_FACTORY, null_mut(), &mut d2d_raw) < 0 {
                    return None;
                }
                let d2d_factory = ComPtr::new(d2d_raw)?;

                let mut dw_raw: *mut c_void = null_mut();
                if DWriteCreateFactory(0, &IID_IDWRITE_FACTORY, &mut dw_raw) < 0 {
                    return None;
                }
                let dwrite_factory = ComPtr::new(dw_raw)?;

                let rt_props = D2D1RenderTargetProperties {
                    rt_type: 0,
                    pixel_format: D2D1PixelFormat {
                        format: 87,    // DXGI_FORMAT_B8G8R8A8_UNORM
                        alpha_mode: 1, // D2D1_ALPHA_MODE_PREMULTIPLIED
                    },
                    dpi_x: 96.0,
                    dpi_y: 96.0,
                    usage: 0,
                    min_level: 0,
                };
                let mut dc_rt_raw: *mut c_void = null_mut();
                let create_dc_rt: extern "system" fn(
                    *mut c_void,
                    *const D2D1RenderTargetProperties,
                    *mut *mut c_void,
                ) -> Hresult = std::mem::transmute(d2d_factory.vtbl_slot(vtbl::D2D_CREATE_DC_RT));
                if create_dc_rt(d2d_factory.as_ptr(), &rt_props, &mut dc_rt_raw) < 0 {
                    return None;
                }
                let dc_rt = ComPtr::new(dc_rt_raw)?;

                let set_aa: extern "system" fn(*mut c_void, u32) =
                    std::mem::transmute(dc_rt.vtbl_slot(vtbl::RT_SET_TEXT_AA_MODE));
                set_aa(dc_rt.as_ptr(), 2); // D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE (transparent alpha safe)

                let make_brush = |r: f32, g: f32, b: f32, a: f32| -> Option<ComPtr> {
                    let color = D2D1ColorF { r, g, b, a };
                    let mut raw: *mut c_void = null_mut();
                    let create_brush: extern "system" fn(
                        *mut c_void,
                        *const D2D1ColorF,
                        *const c_void,
                        *mut *mut c_void,
                    ) -> Hresult =
                        std::mem::transmute(dc_rt.vtbl_slot(vtbl::RT_CREATE_SOLID_BRUSH));
                    if create_brush(dc_rt.as_ptr(), &color, null_mut(), &mut raw) < 0 {
                        return None;
                    }
                    ComPtr::new(raw)
                };

                let brush_pill_bg = make_brush(0.055, 0.058, 0.082, 0.78)?;
                let brush_pill_border = make_brush(1.0, 1.0, 1.0, 0.14)?;
                let brush_muted = make_brush(0.76, 0.79, 0.86, 0.56)?;
                let brush_active = make_brush(1.0, 1.0, 1.0, 1.0)?;
                let brush_sung = make_brush(1.0, 1.0, 1.0, 0.90)?;
                let brush_upcoming = make_brush(0.84, 0.87, 0.94, 0.50)?;
                let brush_token_bg = make_brush(0.36, 0.88, 0.92, 0.24)?;
                let brush_token_bar = make_brush(0.36, 0.88, 0.92, 0.95)?;

                let family = utf16_null("Segoe UI");
                let locale = utf16_null("en-us");
                let make_format = |weight: u32, size: f32| -> Option<ComPtr> {
                    let mut raw: *mut c_void = null_mut();
                    let create_fmt: extern "system" fn(
                        *mut c_void,
                        *const u16,
                        *mut c_void,
                        u32,
                        u32,
                        u32,
                        f32,
                        *const u16,
                        *mut *mut c_void,
                    ) -> Hresult =
                        std::mem::transmute(dwrite_factory.vtbl_slot(vtbl::DW_CREATE_TEXT_FORMAT));
                    if create_fmt(
                        dwrite_factory.as_ptr(),
                        family.as_ptr(),
                        null_mut(),
                        weight,
                        0, // NORMAL style
                        5, // NORMAL stretch
                        size,
                        locale.as_ptr(),
                        &mut raw,
                    ) < 0
                    {
                        return None;
                    }
                    let fmt = ComPtr::new(raw)?;
                    let set_align: extern "system" fn(*mut c_void, u32) -> Hresult =
                        std::mem::transmute(fmt.vtbl_slot(vtbl::FMT_SET_TEXT_ALIGN));
                    set_align(fmt.as_ptr(), 2); // DWRITE_TEXT_ALIGNMENT_CENTER
                    let set_para: extern "system" fn(*mut c_void, u32) -> Hresult =
                        std::mem::transmute(fmt.vtbl_slot(vtbl::FMT_SET_PARA_ALIGN));
                    set_para(fmt.as_ptr(), 0); // DWRITE_PARAGRAPH_ALIGNMENT_NEAR
                    let set_wrap: extern "system" fn(*mut c_void, u32) -> Hresult =
                        std::mem::transmute(fmt.vtbl_slot(vtbl::FMT_SET_WORD_WRAPPING));
                    set_wrap(fmt.as_ptr(), 0); // DWRITE_WORD_WRAPPING_WRAP
                    Some(fmt)
                };

                let fmt_active = make_format(700, 22.0)?;
                let fmt_secondary = make_format(600, 15.5)?;
                let fmt_muted = make_format(500, 14.5)?;
                let fmt_tag = make_format(600, 11.0)?;

                Some(Self {
                    _d2d_factory: d2d_factory,
                    dwrite_factory,
                    dc_rt,
                    brush_pill_bg,
                    brush_pill_border,
                    brush_muted,
                    brush_active,
                    brush_sung,
                    brush_upcoming,
                    brush_token_bg,
                    brush_token_bar,
                    fmt_active,
                    fmt_secondary,
                    fmt_muted,
                    fmt_tag,
                })
            }
        }

        fn create_layout(
            &self,
            text: &str,
            fmt: &ComPtr,
            max_width: f32,
            is_rtl: bool,
        ) -> Option<(ComPtr, DWriteTextMetrics)> {
            let wide: Vec<u16> = text.encode_utf16().collect();
            // SAFETY: Creates DirectWrite text layout for UTF-16 slice and queries metrics.
            unsafe {
                let mut raw: *mut c_void = null_mut();
                let create_lay: extern "system" fn(
                    *mut c_void,
                    *const u16,
                    u32,
                    *mut c_void,
                    f32,
                    f32,
                    *mut *mut c_void,
                ) -> Hresult =
                    std::mem::transmute(self.dwrite_factory.vtbl_slot(vtbl::DW_CREATE_TEXT_LAYOUT));
                if create_lay(
                    self.dwrite_factory.as_ptr(),
                    wide.as_ptr(),
                    wide.len() as u32,
                    fmt.as_ptr(),
                    max_width,
                    400.0,
                    &mut raw,
                ) < 0
                {
                    return None;
                }
                let layout = ComPtr::new(raw)?;

                if is_rtl {
                    let set_dir: extern "system" fn(*mut c_void, u32) -> Hresult =
                        std::mem::transmute(layout.vtbl_slot(vtbl::FMT_SET_READING_DIR));
                    let _ = set_dir(layout.as_ptr(), 1); // DWRITE_READING_DIRECTION_RIGHT_TO_LEFT
                }

                let mut metrics = DWriteTextMetrics::default();
                let get_metrics: extern "system" fn(
                    *mut c_void,
                    *mut DWriteTextMetrics,
                ) -> Hresult = std::mem::transmute(layout.vtbl_slot(vtbl::LAY_GET_METRICS));
                if get_metrics(layout.as_ptr(), &mut metrics) < 0 {
                    return None;
                }
                Some((layout, metrics))
            }
        }

        fn apply_word_highlighting(
            &self,
            layout: &ComPtr,
            line: &OverlayViewLine,
        ) -> Vec<DWriteHitTestMetrics> {
            let mut active_boxes = Vec::new();
            let Some(active_idx) = line.active_token_index else {
                return active_boxes;
            };
            // SAFETY: Styles token spans with COM brushes on `IDWriteTextLayout` and fetches hit boxes.
            unsafe {
                let set_eff: extern "system" fn(
                    *mut c_void,
                    *mut c_void,
                    DWriteTextRange,
                ) -> Hresult = std::mem::transmute(layout.vtbl_slot(vtbl::LAY_SET_DRAWING_EFFECT));
                let set_weight: extern "system" fn(*mut c_void, u32, DWriteTextRange) -> Hresult =
                    std::mem::transmute(layout.vtbl_slot(vtbl::LAY_SET_FONT_WEIGHT));

                for (idx, span) in line.token_spans.iter().enumerate() {
                    if span.len == 0 {
                        continue;
                    }
                    let range = DWriteTextRange {
                        start_position: span.start,
                        length: span.len,
                    };
                    let brush_ptr = if idx < active_idx {
                        self.brush_sung.as_ptr()
                    } else if idx == active_idx {
                        self.brush_active.as_ptr()
                    } else {
                        self.brush_upcoming.as_ptr()
                    };
                    let _ = set_eff(layout.as_ptr(), brush_ptr, range);
                    if idx == active_idx {
                        let _ = set_weight(layout.as_ptr(), 800, range);
                        let active_span = *span;
                        let hit_fn: extern "system" fn(
                            *mut c_void,
                            u32,
                            u32,
                            f32,
                            f32,
                            *mut DWriteHitTestMetrics,
                            u32,
                            *mut u32,
                        ) -> Hresult =
                            std::mem::transmute(layout.vtbl_slot(vtbl::LAY_HIT_TEST_TEXT_RANGE));
                        let mut count = 0u32;
                        let _ = hit_fn(
                            layout.as_ptr(),
                            active_span.start,
                            active_span.len,
                            0.0,
                            0.0,
                            null_mut(),
                            0,
                            &mut count,
                        );
                        if count > 0 && count <= 16 {
                            active_boxes.resize(count as usize, DWriteHitTestMetrics::default());
                            let mut actual = 0u32;
                            if hit_fn(
                                layout.as_ptr(),
                                active_span.start,
                                active_span.len,
                                0.0,
                                0.0,
                                active_boxes.as_mut_ptr(),
                                count,
                                &mut actual,
                            ) < 0
                            {
                                active_boxes.clear();
                            } else {
                                active_boxes.truncate(actual as usize);
                            }
                        }
                    }
                }
            }
            active_boxes
        }
    }

    pub struct NativeOverlayWindow {
        hwnd: HWND,
        class_atom: u16,
        owner_thread_id: u32,
        d2d: Option<D2dResources>,
        dib: Option<DibSurface>,
        last_key: Option<OverlayRenderKey>,
        enabled: bool,
        style: LyricsRenderStyle,
    }

    // All Win32/Direct2D calls are serialized under `BRIDGE_STATE` mutex and guarded by `owner_thread_id` for destruction.
    // SAFETY: Internal state mutates only synchronously from FFI host calls on the owning UI thread.
    unsafe impl Send for NativeOverlayWindow {}

    const OVERLAY_CLASS_NAME: &str = "HaloClassicLyricsOverlayClass";

    impl NativeOverlayWindow {
        pub fn new() -> Self {
            Self {
                hwnd: null_mut(),
                class_atom: 0,
                owner_thread_id: 0,
                d2d: None,
                dib: None,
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
            if self.hwnd.is_null() {
                return false;
            }
            // SAFETY: Queries Win32 window visibility for owned `hwnd`.
            unsafe { IsWindowVisible(self.hwnd) != 0 }
        }

        pub fn hide(&mut self) {
            if !self.hwnd.is_null() {
                // SAFETY: Hides owned layered window without activating or destroying.
                unsafe {
                    ShowWindow(self.hwnd, SW_HIDE);
                }
            }
        }

        pub fn shutdown(&mut self) {
            self.hide();
            self.dib = None;
            self.d2d = None;
            self.last_key = None;

            if !self.hwnd.is_null() {
                // SAFETY: DestroyWindow must run on owning thread; avoid cross-thread UB on mismatch.
                unsafe {
                    if GetCurrentThreadId() == self.owner_thread_id {
                        DestroyWindow(self.hwnd);
                        if self.class_atom != 0 {
                            let cls = utf16_null(OVERLAY_CLASS_NAME);
                            let hinst = GetModuleHandleW(null_mut());
                            UnregisterClassW(cls.as_ptr(), hinst);
                            self.class_atom = 0;
                        }
                    }
                }
                self.hwnd = null_mut();
            }
        }

        fn ensure_window(&mut self) -> bool {
            if !self.hwnd.is_null() {
                return self.d2d.is_some();
            }
            // SAFETY: Registers layered non-activating click-through overlay window class & creates HWND.
            unsafe {
                let hinst = GetModuleHandleW(null_mut());
                let cls = utf16_null(OVERLAY_CLASS_NAME);
                let title = utf16_null("Halo Classic Lyrics");

                let wc = WNDCLASSEXW {
                    cbSize: size_of::<WNDCLASSEXW>() as u32,
                    style: CS_HREDRAW | CS_VREDRAW,
                    lpfnWndProc: Some(overlay_wnd_proc),
                    cbClsExtra: 0,
                    cbWndExtra: 0,
                    hInstance: hinst,
                    hIcon: null_mut(),
                    hCursor: LoadCursorW(null_mut(), IDC_ARROW),
                    hbrBackground: null_mut(),
                    lpszMenuName: null_mut(),
                    lpszClassName: cls.as_ptr(),
                    hIconSm: null_mut(),
                };
                self.class_atom = RegisterClassExW(&wc);

                let ex_style = WS_EX_LAYERED
                    | WS_EX_TRANSPARENT
                    | WS_EX_TOPMOST
                    | WS_EX_NOACTIVATE
                    | WS_EX_TOOLWINDOW;
                let hwnd = CreateWindowExW(
                    ex_style,
                    cls.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    1,
                    1,
                    null_mut(),
                    null_mut(),
                    hinst,
                    null_mut(),
                );
                if hwnd.is_null() {
                    return false;
                }
                self.hwnd = hwnd;
                self.owner_thread_id = GetCurrentThreadId();
                self.d2d = D2dResources::create();
                self.d2d.is_some()
            }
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

            if !self.ensure_window() {
                return;
            }

            self.render_and_present(&content);
            self.last_key = Some(key);
        }

        fn render_and_present(&mut self, content: &OverlayContent) {
            // Query primary monitor work area for responsive overlay placement above taskbar.
            let (work_left, work_top, work_w, work_h, dpi) = {
                // SAFETY: Queries monitor info & DPI for the overlay window.
                unsafe {
                    let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
                    let mut mi: MONITORINFO = std::mem::zeroed();
                    mi.cbSize = size_of::<MONITORINFO>() as u32;
                    let (l, t, w, h) = if GetMonitorInfoW(hmon, &mut mi) != 0 {
                        (
                            mi.rcWork.left,
                            mi.rcWork.top,
                            (mi.rcWork.right - mi.rcWork.left).max(640),
                            (mi.rcWork.bottom - mi.rcWork.top).max(480),
                        )
                    } else {
                        (0, 0, 1920, 1080)
                    };
                    let d = GetDpiForWindow(self.hwnd).max(96) as f32;
                    (l, t, w, h, d)
                }
            };

            let scale = dpi / 96.0;
            let work_w_dip = (work_w as f32) / scale;
            let work_h_dip = (work_h as f32) / scale;
            let box_w_dip = (work_w_dip * 0.56).clamp(520.0, (work_w_dip - 48.0).min(860.0));
            let h_pad_dip = 28.0f32;
            let v_pad_dip = 16.0f32;
            let text_w_dip = (box_w_dip - h_pad_dip * 2.0).max(240.0);

            let Some(d2d) = self.d2d.as_ref() else {
                return;
            };

            struct RowLayout {
                layout: ComPtr,
                y: f32,
                is_primary: bool,
                hit_boxes: Vec<DWriteHitTestMetrics>,
            }

            let mut rows: Vec<RowLayout> = Vec::with_capacity(4);
            let mut cursor_y = v_pad_dip;

            if let Some(tag) = &content.header_tag
                && let Some((layout, m)) = d2d.create_layout(tag, &d2d.fmt_tag, text_w_dip, false)
            {
                rows.push(RowLayout {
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
                    d2d.create_layout(&prev.text, &d2d.fmt_muted, text_w_dip, prev.is_rtl)
            {
                rows.push(RowLayout {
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
                    d2d.create_layout(&prim.text, &d2d.fmt_active, text_w_dip, prim.is_rtl)
            {
                let hit_boxes = d2d.apply_word_highlighting(&layout, prim);
                rows.push(RowLayout {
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
                    d2d.create_layout(&sec.text, &d2d.fmt_secondary, text_w_dip, sec.is_rtl)
            {
                let hit_boxes = d2d.apply_word_highlighting(&layout, sec);
                rows.push(RowLayout {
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
                    d2d.create_layout(&next.text, &d2d.fmt_muted, text_w_dip, next.is_rtl)
            {
                rows.push(RowLayout {
                    layout,
                    y: cursor_y,
                    is_primary: false,
                    hit_boxes: Vec::new(),
                });
                cursor_y += m.height;
            }

            let box_h_dip = (cursor_y + v_pad_dip).clamp(64.0, (work_h_dip * 0.42).max(160.0));
            let w_px = (box_w_dip * scale).ceil().max(16.0) as i32;
            let h_px = (box_h_dip * scale).ceil().max(16.0) as i32;

            let need_new_dib = self
                .dib
                .as_ref()
                .is_none_or(|d| d.width_px != w_px || d.height_px != h_px);
            if need_new_dib {
                self.dib = DibSurface::new(w_px, h_px);
            }
            let Some(dib) = self.dib.as_ref() else {
                return;
            };

            let rc_px = RECT {
                left: 0,
                top: 0,
                right: w_px,
                bottom: h_px,
            };

            // SAFETY: Draws text layouts via Direct2D DC target onto DIB and composites with `UpdateLayeredWindow`.
            unsafe {
                let set_dpi: extern "system" fn(*mut c_void, f32, f32) =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_SET_DPI));
                set_dpi(d2d.dc_rt.as_ptr(), dpi, dpi);

                let bind_dc: extern "system" fn(*mut c_void, HDC, *const RECT) -> Hresult =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::DC_RT_BIND_DC));
                if bind_dc(d2d.dc_rt.as_ptr(), dib.hdc, &rc_px) < 0 {
                    return;
                }

                let begin_draw: extern "system" fn(*mut c_void) =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_BEGIN_DRAW));
                begin_draw(d2d.dc_rt.as_ptr());

                let clear: extern "system" fn(*mut c_void, *const D2D1ColorF) =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_CLEAR));
                let transparent = D2D1ColorF {
                    r: 0.0,
                    g: 0.0,
                    b: 0.0,
                    a: 0.0,
                };
                clear(d2d.dc_rt.as_ptr(), &transparent);

                let pill_rect = D2D1RoundedRect {
                    rect: D2D1RectF {
                        left: 1.0,
                        top: 1.0,
                        right: box_w_dip - 1.0,
                        bottom: box_h_dip - 1.0,
                    },
                    radius_x: 14.0,
                    radius_y: 14.0,
                };
                let fill_rr: extern "system" fn(*mut c_void, *const D2D1RoundedRect, *mut c_void) =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_FILL_ROUNDED_RECT));
                fill_rr(d2d.dc_rt.as_ptr(), &pill_rect, d2d.brush_pill_bg.as_ptr());

                let draw_rr: extern "system" fn(
                    *mut c_void,
                    *const D2D1RoundedRect,
                    *mut c_void,
                    f32,
                    *mut c_void,
                ) = std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_DRAW_ROUNDED_RECT));
                draw_rr(
                    d2d.dc_rt.as_ptr(),
                    &pill_rect,
                    d2d.brush_pill_border.as_ptr(),
                    1.0,
                    null_mut(),
                );

                let draw_layout: extern "system" fn(
                    *mut c_void,
                    D2D1Point2F,
                    *mut c_void,
                    *mut c_void,
                    u32,
                ) = std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_DRAW_TEXT_LAYOUT));

                for row in &rows {
                    // Draw discrete active word/syllable highlight boxes first so white glyph stays sharp on top.
                    for hb in &row.hit_boxes {
                        if hb.width <= 0.5 || hb.height <= 0.5 {
                            continue;
                        }
                        let hl_pill = D2D1RoundedRect {
                            rect: D2D1RectF {
                                left: h_pad_dip + hb.left - 4.0,
                                top: row.y + hb.top - 1.0,
                                right: h_pad_dip + hb.left + hb.width + 4.0,
                                bottom: row.y + hb.top + hb.height + 1.0,
                            },
                            radius_x: 5.0,
                            radius_y: 5.0,
                        };
                        fill_rr(d2d.dc_rt.as_ptr(), &hl_pill, d2d.brush_token_bg.as_ptr());

                        let bar = D2D1RoundedRect {
                            rect: D2D1RectF {
                                left: h_pad_dip + hb.left - 1.0,
                                top: row.y + hb.top + hb.height - 1.5,
                                right: h_pad_dip + hb.left + hb.width + 1.0,
                                bottom: row.y + hb.top + hb.height + 1.0,
                            },
                            radius_x: 1.2,
                            radius_y: 1.2,
                        };
                        fill_rr(d2d.dc_rt.as_ptr(), &bar, d2d.brush_token_bar.as_ptr());
                    }

                    let default_brush = if row.is_primary {
                        d2d.brush_active.as_ptr()
                    } else if !row.hit_boxes.is_empty() {
                        d2d.brush_sung.as_ptr()
                    } else {
                        d2d.brush_muted.as_ptr()
                    };
                    draw_layout(
                        d2d.dc_rt.as_ptr(),
                        D2D1Point2F {
                            x: h_pad_dip,
                            y: row.y,
                        },
                        row.layout.as_ptr(),
                        default_brush,
                        0, // D2D1_DRAW_TEXT_OPTIONS_NONE
                    );
                }

                let end_draw: extern "system" fn(*mut c_void, *mut u64, *mut u64) -> Hresult =
                    std::mem::transmute(d2d.dc_rt.vtbl_slot(vtbl::RT_END_DRAW));
                if end_draw(d2d.dc_rt.as_ptr(), null_mut(), null_mut()) < 0 {
                    return;
                }

                let dst_x = work_left + ((work_w - w_px) / 2);
                let bottom_margin_px = (28.0 * scale).round() as i32;
                let dst_y = (work_top + work_h - h_px - bottom_margin_px).max(work_top + 16);

                let pt_dst = POINT { x: dst_x, y: dst_y };
                let pt_src = POINT { x: 0, y: 0 };
                let sz_wnd = SIZE { cx: w_px, cy: h_px };
                let blend = BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                };

                if !self.is_visible() {
                    ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                }
                SetWindowPos(
                    self.hwnd,
                    HWND_TOPMOST,
                    dst_x,
                    dst_y,
                    w_px,
                    h_px,
                    SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                );
                UpdateLayeredWindow(
                    self.hwnd,
                    null_mut(),
                    &pt_dst,
                    &sz_wnd,
                    dib.hdc,
                    &pt_src,
                    COLORREF::default(),
                    &blend,
                    ULW_ALPHA,
                );

                // Suppress unused warning on helper vtbl slot if color changes aren't dynamic yet
                let _ = vtbl::BRUSH_SET_COLOR;
            }
        }
    }

    impl Drop for NativeOverlayWindow {
        fn drop(&mut self) {
            self.shutdown();
        }
    }

    impl Default for NativeOverlayWindow {
        fn default() -> Self {
            Self::new()
        }
    }
}

#[cfg(not(windows))]
mod win_impl {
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

pub use win_impl::NativeOverlayWindow;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, LyricsDocument, LyricsFormat, TimingProvenance, VocalAgent};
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
                start_ms: 1000,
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
        // "Shining" = 7 UTF-16 units, space = 1, "✨" = 1 UTF-16 unit, space = 1, "night" = 5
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

        // Calling update while disabled stays hidden with zero rendered window
        win.update(1, OverlaySourceState::Ready, Some(&doc), Some(&frame));
        assert!(!win.is_visible());

        // Enabling displays overlay cleanly; disabling hides immediately
        win.set_enabled(true);
        win.update(1, OverlaySourceState::Ready, Some(&doc), Some(&frame));
        assert!(win.is_visible());

        win.set_enabled(false);
        assert!(!win.is_visible());

        win.shutdown();
        assert!(!win.is_visible());
    }
}
