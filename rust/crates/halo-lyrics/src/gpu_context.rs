//! Native Rust GPU Presentation Context (`D3D11 + DXGI + Direct2D 1.1 + DirectComposition`).
//!
//! Owned strictly by the dedicated Rust overlay thread (`FrameCoordinator`).
//! Creates an independent D3D11 hardware (or WARP) device, premultiplied-alpha
//! `DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL` composition swapchain, DirectComposition visual tree,
//! and Direct2D/DirectWrite text pipeline with grayscale antialiasing & color emoji support.

use std::cell::Cell;
use std::mem::size_of;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
    D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device,
    ID2D1DeviceContext, ID2D1Factory1, ID2D1Image, ID2D1RenderTarget,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
#[cfg(debug_assertions)]
use windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_DEBUG;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11BlendState, ID3D11Device, ID3D11DeviceContext,
};
use windows::Win32::Graphics::DirectComposition::{
    DCompositionCreateDevice, IDCompositionDevice, IDCompositionTarget, IDCompositionVisual,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT,
    DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIAdapter, IDXGIDevice,
    IDXGIFactory2, IDXGISurface, IDXGISwapChain1, IDXGISwapChain2,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::Threading::{GetCurrentThreadId, WaitForSingleObjectEx};
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, GWL_EXSTYLE,
    GetWindowDisplayAffinity, GetWindowLongW, HTTRANSPARENT, IDC_ARROW, IsWindowVisible,
    LoadCursorW, MA_NOACTIVATE, RegisterClassExW, SW_HIDE, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOZORDER, SetWindowPos, ShowWindow, WDA_EXCLUDEFROMCAPTURE, WM_DISPLAYCHANGE,
    WM_DPICHANGED, WM_ERASEBKGND, WM_MOUSEACTIVATE, WM_NCHITTEST, WM_SETTINGCHANGE, WNDCLASSEXW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
    WS_EX_TRANSPARENT, WS_POPUP,
};
#[cfg_attr(debug_assertions, allow(unused_imports))]
use windows::core::Error as WinError;
use windows::core::{HRESULT, Interface, PCWSTR, Result as WinResult, w};

use crate::overlay::d2d_classic::{
    ClassicBoxGeometry, ClassicBrushes, ClassicDWriteEngine, PreparedRow, build_classic_geometry,
    paint_classic_to_target,
};
use crate::overlay::{FallbackReason, GpuFaultInjection, OverlayContent, RendererBackendKind};

const GPU_OVERLAY_CLASS_NAME: PCWSTR = w!("HaloGpuLyricsOverlayClass");
static GPU_CLASS_ONCE: std::sync::Once = std::sync::Once::new();

fn register_gpu_overlay_class() {
    GPU_CLASS_ONCE.call_once(|| {
        // SAFETY: Registers shared process window class once cleanly across parallel test threads.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_HREDRAW | CS_VREDRAW,
                lpfnWndProc: Some(gpu_overlay_wnd_proc),
                hInstance: hinst.into(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                lpszClassName: GPU_OVERLAY_CLASS_NAME,
                ..Default::default()
            };
            let _ = RegisterClassExW(&wc);
        }
    });
}
const D2DERR_RECREATE_TARGET_HR: HRESULT = HRESULT(0x8899_000Cu32 as i32);

thread_local! {
    static DISPLAY_DIRTY_FLAG: Cell<bool> = const { Cell::new(false) };
}

pub fn take_display_dirty_flag() -> bool {
    DISPLAY_DIRTY_FLAG.with(|flag| flag.replace(false))
}

unsafe extern "system" fn gpu_overlay_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
        WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
        WM_ERASEBKGND => LRESULT(1),
        WM_DPICHANGED | WM_DISPLAYCHANGE | WM_SETTINGCHANGE => {
            DISPLAY_DIRTY_FLAG.with(|f| f.set(true));
            // SAFETY: Let Win32 perform default DPI/display handling.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        // SAFETY: Forwards unhandled messages to default OS handler.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

pub fn qpc_now() -> u64 {
    let mut counter = 0i64;
    // SAFETY: Valid local stack i64 pointer.
    unsafe {
        let _ = QueryPerformanceCounter(&mut counter);
    }
    counter.max(0) as u64
}

pub fn qpc_elapsed_us(start: u64, end: u64, freq: u64) -> u64 {
    if end <= start || freq == 0 {
        return 0;
    }
    (((end - start) as u128 * 1_000_000u128) / (freq as u128)) as u64
}

pub fn qpc_frequency() -> u64 {
    let mut freq = 0i64;
    // SAFETY: Valid local stack i64 pointer.
    unsafe {
        let _ = QueryPerformanceFrequency(&mut freq);
    }
    freq.max(1) as u64
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PresentOutcome {
    Presented {
        cpu_render_us: u64,
        present_wait_us: u64,
    },
    DeviceLost {
        reason: FallbackReason,
        hr_code: i32,
    },
    TransientFailure,
}

#[derive(Debug)]
pub struct InitFailure {
    pub reason: FallbackReason,
    pub hr_code: i32,
}

/// Fault injector controller consumed cleanly by deterministic recovery unit tests.
#[derive(Debug, Default)]
pub struct FaultInjectionController {
    mode: GpuFaultInjection,
    consumed_oneshot: bool,
}

impl FaultInjectionController {
    pub fn set(&mut self, mode: GpuFaultInjection) {
        self.mode = mode;
        self.consumed_oneshot = false;
    }

    pub fn mode(&self) -> GpuFaultInjection {
        self.mode
    }

    fn take_if(&mut self, expected: GpuFaultInjection) -> bool {
        if self.mode != expected {
            return false;
        }
        match expected {
            GpuFaultInjection::ForceDeviceRemovedOnce
            | GpuFaultInjection::ForceResizeFailureOnce => {
                if self.consumed_oneshot {
                    false
                } else {
                    self.consumed_oneshot = true;
                    true
                }
            }
            _ => true,
        }
    }
}

/// Hardware/WARP Direct3D 11 + DXGI + Direct2D 1.1 + DirectComposition presentation engine.
pub struct GpuPresentationContext {
    hwnd: HWND,
    owner_thread_id: u32,
    backend: RendererBackendKind,
    d3d_device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    _blend_state: ID3D11BlendState,
    swap_chain: IDXGISwapChain1,
    waitable_handle: Option<HANDLE>,
    swapchain_flags: u32,
    dcomp_device: IDCompositionDevice,
    _dcomp_target: IDCompositionTarget,
    _dcomp_visual: IDCompositionVisual,
    d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    d2d_dc: ID2D1DeviceContext,
    d2d_rt: ID2D1RenderTarget,
    d2d_target_bitmap: Option<ID2D1Bitmap1>,
    dwrite: ClassicDWriteEngine,
    brushes: ClassicBrushes,
    width_px: u32,
    height_px: u32,
    dpi: f32,
    has_presented_first_frame: bool,
}

// SAFETY: Exclusively owned, called, resized, and destroyed on the dedicated overlay thread.
unsafe impl Send for GpuPresentationContext {}

impl GpuPresentationContext {
    /// Creates an independent GPU overlay HWND and binds DirectComposition + Direct2D.
    /// Attempts hardware D3D11 + DComp first, then WARP + DComp if any step fails.
    pub fn initialize(faults: &mut FaultInjectionController) -> Result<Self, InitFailure> {
        register_gpu_overlay_class();
        // SAFETY: Executed on dedicated STA Win32 thread; COM/Win32 resources released cleanly on Drop.
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            // HTTRANSPARENT only continues hit testing within the same thread.
            let ex_style = WS_EX_NOREDIRECTIONBITMAP
                | WS_EX_LAYERED
                | WS_EX_TRANSPARENT
                | WS_EX_TOPMOST
                | WS_EX_NOACTIVATE
                | WS_EX_TOOLWINDOW;

            let Ok(hwnd) = CreateWindowExW(
                ex_style,
                GPU_OVERLAY_CLASS_NAME,
                w!("Halo GPU Lyrics"),
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                Some(hinst.into()),
                None,
            ) else {
                return Err(InitFailure {
                    reason: FallbackReason::HardwareAndWarpFailed,
                    hr_code: -1,
                });
            };
            if hwnd.0.is_null() {
                return Err(InitFailure {
                    reason: FallbackReason::HardwareAndWarpFailed,
                    hr_code: -1,
                });
            }

            use windows::Win32::UI::WindowsAndMessaging::{LWA_ALPHA, SetLayeredWindowAttributes};
            if let Err(err) = SetLayeredWindowAttributes(hwnd, Default::default(), 255, LWA_ALPHA) {
                let _ = DestroyWindow(hwnd);
                return Err(InitFailure {
                    reason: FallbackReason::HardwareAndWarpFailed,
                    hr_code: err.code().0,
                });
            }

            let attempts = [
                (
                    D3D_DRIVER_TYPE_HARDWARE,
                    RendererBackendKind::GpuHardwareDComp,
                    faults.take_if(GpuFaultInjection::ForceHardwareFail),
                ),
                (
                    D3D_DRIVER_TYPE_WARP,
                    RendererBackendKind::GpuWarpDComp,
                    faults.take_if(GpuFaultInjection::ForceWarpFail),
                ),
            ];

            let mut last_err = InitFailure {
                reason: FallbackReason::HardwareAndWarpFailed,
                hr_code: DXGI_ERROR_DEVICE_REMOVED.0,
            };

            for (driver, backend, skipped) in attempts {
                if skipped {
                    continue;
                }
                match Self::try_init_pipeline(hwnd, driver, backend, faults) {
                    Ok(mut ctx) => {
                        if let Err(err) = ctx.bind_backbuffer_to_d2d(96.0) {
                            last_err = InitFailure {
                                reason: FallbackReason::SwapchainInitFailed,
                                hr_code: err.code().0,
                            };
                            ctx.hwnd = HWND::default();
                            continue;
                        }
                        return Ok(ctx);
                    }
                    Err(err) => {
                        // Advance through [Hardware, WARP] before giving up to ClassicFallback.
                        last_err = err;
                    }
                }
            }

            let _ = DestroyWindow(hwnd);
            Err(last_err)
        }
    }

    unsafe fn try_init_pipeline(
        hwnd: HWND,
        driver: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
        backend: RendererBackendKind,
        faults: &mut FaultInjectionController,
    ) -> Result<Self, InitFailure> {
        // SAFETY: Valid HWND on owning STA thread; waitable handle closed cleanly on early exit.
        unsafe {
            let (d3d_device, d3d_context) =
                create_single_d3d11_driver(driver).map_err(|hr| InitFailure {
                    reason: FallbackReason::HardwareAndWarpFailed,
                    hr_code: hr.0,
                })?;

            let Ok(blend_state) = create_premultiplied_blend_state(&d3d_device) else {
                return Err(InitFailure {
                    reason: FallbackReason::HardwareAndWarpFailed,
                    hr_code: -1,
                });
            };

            if faults.take_if(GpuFaultInjection::ForceSwapchainFail) {
                return Err(InitFailure {
                    reason: FallbackReason::SwapchainInitFailed,
                    hr_code: DXGI_ERROR_DEVICE_REMOVED.0,
                });
            }

            let dxgi_device: IDXGIDevice = d3d_device.cast().map_err(|e| InitFailure {
                reason: FallbackReason::SwapchainInitFailed,
                hr_code: e.code().0,
            })?;
            let dxgi_adapter: IDXGIAdapter = dxgi_device.GetAdapter().map_err(|e| InitFailure {
                reason: FallbackReason::SwapchainInitFailed,
                hr_code: e.code().0,
            })?;
            let dxgi_factory: IDXGIFactory2 =
                dxgi_adapter.GetParent().map_err(|e| InitFailure {
                    reason: FallbackReason::SwapchainInitFailed,
                    hr_code: e.code().0,
                })?;

            let init_w = 16u32;
            let init_h = 16u32;
            let (swap_chain, swapchain_flags) =
                create_composition_swapchain(&dxgi_factory, &d3d_device, init_w, init_h).map_err(
                    |hr| InitFailure {
                        reason: FallbackReason::SwapchainInitFailed,
                        hr_code: hr.0,
                    },
                )?;

            let waitable_handle = if (swapchain_flags
                & DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32)
                != 0
                && let Ok(sc2) = swap_chain.cast::<IDXGISwapChain2>()
            {
                let _ = sc2.SetMaximumFrameLatency(1);
                let h = sc2.GetFrameLatencyWaitableObject();
                (!h.0.is_null()).then_some(h)
            } else {
                None
            };

            let close_waitable = |wh: Option<HANDLE>| {
                if let Some(h) = wh {
                    let _ = CloseHandle(h);
                }
            };

            if faults.take_if(GpuFaultInjection::ForceDCompFail) {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            }

            let Ok(dcomp_device): Result<IDCompositionDevice, _> =
                DCompositionCreateDevice(&dxgi_device)
            else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Ok(dcomp_target) = dcomp_device.CreateTargetForHwnd(hwnd, true) else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Ok(dcomp_visual) = dcomp_device.CreateVisual() else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            if dcomp_visual.SetContent(&swap_chain).is_err()
                || dcomp_target.SetRoot(&dcomp_visual).is_err()
                || dcomp_device.Commit().is_err()
            {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            }

            let Ok(d2d_factory) =
                D2D1CreateFactory::<ID2D1Factory1>(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)
            else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Ok(d2d_device) = d2d_factory.CreateDevice(&dxgi_device) else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Ok(d2d_dc) = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Ok(d2d_rt) = d2d_dc.cast::<ID2D1RenderTarget>() else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            d2d_dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);

            let Some(brushes) = ClassicBrushes::create(&d2d_rt) else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };
            let Some(dwrite) = ClassicDWriteEngine::create() else {
                close_waitable(waitable_handle);
                return Err(InitFailure {
                    reason: FallbackReason::DirectCompositionFailed,
                    hr_code: -1,
                });
            };

            Ok(Self {
                hwnd,
                owner_thread_id: GetCurrentThreadId(),
                backend,
                d3d_device,
                d3d_context,
                _blend_state: blend_state,
                swap_chain,
                waitable_handle,
                swapchain_flags,
                dcomp_device,
                _dcomp_target: dcomp_target,
                _dcomp_visual: dcomp_visual,
                d2d_factory,
                _d2d_device: d2d_device,
                d2d_dc,
                d2d_rt,
                d2d_target_bitmap: None,
                dwrite,
                brushes,
                width_px: init_w,
                height_px: init_h,
                dpi: 96.0,
                has_presented_first_frame: false,
            })
        }
    }

    pub fn backend(&self) -> RendererBackendKind {
        self.backend
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn owner_thread_id(&self) -> u32 {
        self.owner_thread_id
    }

    pub fn waitable_handle(&self) -> Option<HANDLE> {
        self.waitable_handle
    }

    pub fn d3d_device(&self) -> &ID3D11Device {
        &self.d3d_device
    }

    pub fn d3d_context(&self) -> &ID3D11DeviceContext {
        &self.d3d_context
    }

    pub fn d2d_factory(&self) -> &ID2D1Factory1 {
        &self.d2d_factory
    }

    pub fn d2d_dc(&self) -> &ID2D1DeviceContext {
        &self.d2d_dc
    }

    pub fn d2d_rt(&self) -> &ID2D1RenderTarget {
        &self.d2d_rt
    }

    pub fn dpi(&self) -> f32 {
        self.dpi
    }

    pub fn swapchain_flags(&self) -> u32 {
        self.swapchain_flags
    }

    pub fn is_visible(&self) -> bool {
        if self.hwnd.0.is_null() {
            return false;
        }
        // SAFETY: Checks window visibility on owning thread.
        unsafe { IsWindowVisible(self.hwnd).as_bool() }
    }

    pub fn verify_click_through_and_capture(&self) -> (bool, bool) {
        if self.hwnd.0.is_null() {
            return (false, false);
        }
        // SAFETY: Reads Win32 style flags and display affinity on owned HWND.
        unsafe {
            let ex = GetWindowLongW(self.hwnd, GWL_EXSTYLE) as u32;
            let has_trans = (ex & WS_EX_TRANSPARENT.0) != 0 && (ex & WS_EX_LAYERED.0) != 0;
            let has_noact = (ex & WS_EX_NOACTIVATE.0) != 0;
            let mut affinity = 0u32;
            let capture_ok = if GetWindowDisplayAffinity(self.hwnd, &mut affinity).is_ok() {
                (affinity & WDA_EXCLUDEFROMCAPTURE.0) == 0
            } else {
                true
            };
            (has_trans && has_noact, capture_ok)
        }
    }

    pub fn hide(&mut self) {
        if !self.hwnd.0.is_null() {
            // SAFETY: Hides owned window cleanly without activation.
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
    }

    pub fn estimated_swapchain_bytes(&self) -> u64 {
        2u64 * (self.width_px as u64) * (self.height_px as u64) * 4u64
    }

    /// Classic validation renderer currently allocates 0 atlas/card textures (formats + brushes ~16 KiB).
    pub fn estimated_cache_bytes(&self) -> u64 {
        16 * 1024
    }

    fn bind_backbuffer_to_d2d(&mut self, dpi: f32) -> WinResult<()> {
        // SAFETY: Binds swapchain DXGI backbuffer to Direct2D device context cleanly.
        unsafe {
            self.d2d_dc.SetTarget(None);
            self.d2d_target_bitmap = None;

            let surface: IDXGISurface = self.swap_chain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                dpiX: dpi,
                dpiY: dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                ..Default::default()
            };
            let target = self
                .d2d_dc
                .CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            let img: ID2D1Image = target.cast()?;
            self.d2d_dc.SetTarget(&img);
            self.d2d_rt.SetDpi(dpi, dpi);
            self.d2d_target_bitmap = Some(target);
            self.dpi = dpi;
            Ok(())
        }
    }

    fn resize_if_needed(
        &mut self,
        width_px: i32,
        height_px: i32,
        dpi: f32,
        faults: &mut FaultInjectionController,
    ) -> Result<(), HRESULT> {
        let target_w = width_px.max(16) as u32;
        let target_h = height_px.max(16) as u32;
        let dpi_changed = (dpi - self.dpi).abs() > 0.1;
        if target_w == self.width_px && target_h == self.height_px && !dpi_changed {
            return Ok(());
        }

        if faults.take_if(GpuFaultInjection::ForceResizeFailureOnce) {
            return Err(DXGI_ERROR_DEVICE_RESET);
        }

        // SAFETY: Releases all D2D target references prior to DXGI ResizeBuffers, preserving creation flags.
        unsafe {
            self.d2d_dc.SetTarget(None);
            self.d2d_target_bitmap = None;
            self.d3d_context.ClearState();
            self.d3d_context.Flush();

            self.swap_chain
                .ResizeBuffers(
                    2,
                    target_w,
                    target_h,
                    DXGI_FORMAT_B8G8R8A8_UNORM,
                    windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(
                        self.swapchain_flags as i32,
                    ),
                )
                .map_err(|e| e.code())?;

            self.width_px = target_w;
            self.height_px = target_h;
            self.bind_backbuffer_to_d2d(dpi).map_err(|e| e.code())?;
            let _ = self.dcomp_device.Commit();
        }
        Ok(())
    }

    /// Renders `content` onto the DirectComposition composition swapchain and presents once.
    pub fn render_and_present_classic(
        &mut self,
        content: &OverlayContent,
        faults: &mut FaultInjectionController,
        qpc_freq: u64,
    ) -> PresentOutcome {
        if faults.take_if(GpuFaultInjection::ForceDeviceRemovedOnce)
            || faults.take_if(GpuFaultInjection::ForceDeviceRemovedPersistent)
        {
            return PresentOutcome::DeviceLost {
                reason: FallbackReason::DeviceLostExhausted,
                hr_code: DXGI_ERROR_DEVICE_REMOVED.0,
            };
        }

        // Drain initial waitable latency token BEFORE starting CPU render submission timer.
        let mut waitable_us = 0u64;
        if self.has_presented_first_frame
            && let Some(waitable) = self.waitable_handle
        {
            let wt0 = qpc_now();
            // SAFETY: Non-infinite bounded wait preventing runaway present backlog.
            unsafe {
                let _ = WaitForSingleObjectEx(waitable, 32, false);
            }
            waitable_us = qpc_elapsed_us(wt0, qpc_now(), qpc_freq);
        }

        let cpu_t0 = qpc_now();
        let (geom, rows): (ClassicBoxGeometry, Vec<PreparedRow>) =
            build_classic_geometry(self.hwnd, &self.dwrite, &self.brushes, content);

        if let Err(hr) = self.resize_if_needed(geom.width_px, geom.height_px, geom.dpi, faults) {
            if is_device_lost_hr(hr) {
                return PresentOutcome::DeviceLost {
                    reason: FallbackReason::ResizeExhausted,
                    hr_code: hr.0,
                };
            }
            return PresentOutcome::TransientFailure;
        }

        // SAFETY: All COM pointers are valid and owned exclusively by this dedicated thread.
        unsafe {
            self.d2d_rt.SetDpi(geom.dpi, geom.dpi);
            self.d2d_rt.BeginDraw();
            paint_classic_to_target(&self.d2d_rt, &self.brushes, &geom, &rows);
            if let Err(e) = self.d2d_rt.EndDraw(None, None) {
                if is_device_lost_hr(e.code()) || e.code() == D2DERR_RECREATE_TARGET_HR {
                    return PresentOutcome::DeviceLost {
                        reason: FallbackReason::DeviceLostExhausted,
                        hr_code: e.code().0,
                    };
                }
                return PresentOutcome::TransientFailure;
            }
            let cpu_t1 = qpc_now();

            if !self.is_visible() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            // Keep existing WS_EX_TOPMOST band without re-promoting over Edge Lighting / Media Card every frame.
            let _ = SetWindowPos(
                self.hwnd,
                None,
                geom.dst_x_px,
                geom.dst_y_px,
                geom.width_px,
                geom.height_px,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );

            let present_t0 = qpc_now();
            let hr = self.swap_chain.Present(1, DXGI_PRESENT(0));
            let present_t1 = qpc_now();

            if hr.is_err() && hr != windows::Win32::Foundation::DXGI_STATUS_OCCLUDED {
                if is_device_lost_hr(hr) {
                    return PresentOutcome::DeviceLost {
                        reason: FallbackReason::DeviceLostExhausted,
                        hr_code: hr.0,
                    };
                }
                return PresentOutcome::TransientFailure;
            }
            self.has_presented_first_frame = true;

            PresentOutcome::Presented {
                cpu_render_us: qpc_elapsed_us(cpu_t0, cpu_t1, qpc_freq),
                present_wait_us: waitable_us
                    .saturating_add(qpc_elapsed_us(present_t0, present_t1, qpc_freq)),
            }
        }
    }

    /// Queries the monitor rect (`rcMonitor` when `fullscreen`, `rcWork` otherwise) & DPI for `hwnd`.
    pub fn query_monitor_rect(hwnd: HWND, fullscreen: bool) -> (i32, i32, i32, i32, f32) {
        use windows::Win32::Foundation::POINT;
        use windows::Win32::Graphics::Gdi::{
            GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
            MonitorFromWindow,
        };
        use windows::Win32::UI::HiDpi::GetDpiForWindow;
        // SAFETY: Standard Win32 monitor & DPI queries.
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
                let r = if fullscreen { mi.rcMonitor } else { mi.rcWork };
                (
                    r.left,
                    r.top,
                    (r.right - r.left).max(640),
                    (r.bottom - r.top).max(480),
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

    /// Presents an arbitrary Direct2D surface onto the composition swapchain cleanly for diagnostic
    /// verification and animated Stage 3/4 styles (preserving waitable/resize/device-loss rules).
    pub fn render_and_present_custom<F>(
        &mut self,
        rect_px: (i32, i32, i32, i32),
        faults: &mut FaultInjectionController,
        qpc_freq: u64,
        mut draw_fn: F,
    ) -> PresentOutcome
    where
        F: FnMut(
            &ID3D11Device,
            &ID3D11DeviceContext,
            &ID2D1Factory1,
            &ID2D1DeviceContext,
            &ID2D1RenderTarget,
            f32,
        ),
    {
        let mut unused = ();
        self.render_and_present_frame(
            rect_px,
            faults,
            qpc_freq,
            &mut unused,
            |_, _, _, _, _, _| false,
            |_, d3d_dev, d3d_ctx, d2d_fac, d2d_dc, d2d_rt, dpi| {
                draw_fn(d3d_dev, d3d_ctx, d2d_fac, d2d_dc, d2d_rt, dpi);
            },
        )
    }

    /// Two-phase GPU present supporting offscreen pre-`BeginDraw` resource baking (`prepare_fn`)
    /// followed by swapchain target binding & `BeginDraw/EndDraw` (`draw_fn`).
    pub fn render_and_present_frame<U, P, D>(
        &mut self,
        rect_px: (i32, i32, i32, i32),
        faults: &mut FaultInjectionController,
        qpc_freq: u64,
        user_ctx: &mut U,
        mut prepare_fn: P,
        mut draw_fn: D,
    ) -> PresentOutcome
    where
        P: FnMut(
            &mut U,
            &ID3D11Device,
            &ID3D11DeviceContext,
            &ID2D1Factory1,
            &ID2D1DeviceContext,
            f32,
        ) -> bool,
        D: FnMut(
            &mut U,
            &ID3D11Device,
            &ID3D11DeviceContext,
            &ID2D1Factory1,
            &ID2D1DeviceContext,
            &ID2D1RenderTarget,
            f32,
        ),
    {
        if faults.take_if(GpuFaultInjection::ForceDeviceRemovedOnce)
            || faults.take_if(GpuFaultInjection::ForceDeviceRemovedPersistent)
        {
            return PresentOutcome::DeviceLost {
                reason: FallbackReason::DeviceLostExhausted,
                hr_code: DXGI_ERROR_DEVICE_REMOVED.0,
            };
        }

        let mut waitable_us = 0u64;
        if self.has_presented_first_frame
            && let Some(waitable) = self.waitable_handle
        {
            let wt0 = qpc_now();
            // SAFETY: Non-infinite bounded wait preventing runaway present backlog.
            unsafe {
                let _ = WaitForSingleObjectEx(waitable, 32, false);
            }
            waitable_us = qpc_elapsed_us(wt0, qpc_now(), qpc_freq);
        }

        let cpu_t0 = qpc_now();
        // SAFETY: Queries monitor DPI for owned HWND on dedicated overlay thread.
        let dpi = unsafe { windows::Win32::UI::HiDpi::GetDpiForWindow(self.hwnd) as f32 }.max(96.0);
        let target_w = rect_px.2.max(16);
        let target_h = rect_px.3.max(16);

        if let Err(hr) = self.resize_if_needed(target_w, target_h, dpi, faults) {
            if is_device_lost_hr(hr) {
                return PresentOutcome::DeviceLost {
                    reason: FallbackReason::ResizeExhausted,
                    hr_code: hr.0,
                };
            }
            return PresentOutcome::TransientFailure;
        }

        // Pre-BeginDraw phase permits offscreen `SetTarget` baking (WordGlowCache / SettledCardCache).
        let rebound_needed = prepare_fn(
            user_ctx,
            &self.d3d_device,
            &self.d3d_context,
            &self.d2d_factory,
            &self.d2d_dc,
            dpi,
        );
        if rebound_needed && let Some(target) = &self.d2d_target_bitmap {
            // SAFETY: Reattaches primary composition backbuffer before main BeginDraw().
            unsafe {
                if let Ok(img) = target.cast::<windows::Win32::Graphics::Direct2D::ID2D1Image>() {
                    self.d2d_dc.SetTarget(&img);
                }
            }
        }

        // SAFETY: All COM pointers are owned exclusively by this dedicated thread.
        unsafe {
            self.d2d_rt.SetDpi(dpi, dpi);
            self.d2d_rt.BeginDraw();
            draw_fn(
                user_ctx,
                &self.d3d_device,
                &self.d3d_context,
                &self.d2d_factory,
                &self.d2d_dc,
                &self.d2d_rt,
                dpi,
            );
            if let Err(e) = self.d2d_rt.EndDraw(None, None) {
                if is_device_lost_hr(e.code()) || e.code() == D2DERR_RECREATE_TARGET_HR {
                    return PresentOutcome::DeviceLost {
                        reason: FallbackReason::DeviceLostExhausted,
                        hr_code: e.code().0,
                    };
                }
                return PresentOutcome::TransientFailure;
            }
            let cpu_t1 = qpc_now();

            if !self.is_visible() {
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
            }
            // Keep existing WS_EX_TOPMOST band without re-promoting over Edge Lighting / Media Card every frame.
            let _ = SetWindowPos(
                self.hwnd,
                None,
                rect_px.0,
                rect_px.1,
                target_w,
                target_h,
                SWP_NOACTIVATE | SWP_NOZORDER,
            );

            let present_t0 = qpc_now();
            let hr = self.swap_chain.Present(1, DXGI_PRESENT(0));
            let present_t1 = qpc_now();

            if hr.is_err() && hr != windows::Win32::Foundation::DXGI_STATUS_OCCLUDED {
                if is_device_lost_hr(hr) {
                    return PresentOutcome::DeviceLost {
                        reason: FallbackReason::DeviceLostExhausted,
                        hr_code: hr.0,
                    };
                }
                return PresentOutcome::TransientFailure;
            }
            self.has_presented_first_frame = true;

            PresentOutcome::Presented {
                cpu_render_us: qpc_elapsed_us(cpu_t0, cpu_t1, qpc_freq),
                present_wait_us: waitable_us
                    .saturating_add(qpc_elapsed_us(present_t0, present_t1, qpc_freq)),
            }
        }
    }

    pub fn shutdown(&mut self) {
        self.hide();
        // SAFETY: Deterministic reverse-order teardown strictly on owning thread.
        unsafe {
            self.d2d_dc.SetTarget(None);
            self.d2d_target_bitmap = None;
            self.d3d_context.ClearState();
            self.d3d_context.Flush();
            if let Some(h) = self.waitable_handle.take() {
                let _ = CloseHandle(h);
            }
            if !self.hwnd.0.is_null() && GetCurrentThreadId() == self.owner_thread_id {
                let _ = DestroyWindow(self.hwnd);
                self.hwnd = HWND::default();
            }
        }
    }
}

impl Drop for GpuPresentationContext {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn is_device_lost_hr(hr: HRESULT) -> bool {
    hr == DXGI_ERROR_DEVICE_REMOVED
        || hr == DXGI_ERROR_DEVICE_RESET
        || hr == D2DERR_RECREATE_TARGET_HR
}

unsafe fn create_single_d3d11_driver(
    driver: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
) -> std::result::Result<(ID3D11Device, ID3D11DeviceContext), HRESULT> {
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let mut device = None;
    let mut ctx = None;
    let mut fl = D3D_FEATURE_LEVEL::default();
    let base_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;

    // SAFETY: Creates D3D11 device with BGRA support + debug layer when available in Debug builds.
    #[cfg(debug_assertions)]
    let mut res = unsafe {
        D3D11CreateDevice(
            None,
            driver,
            Default::default(),
            base_flags | D3D11_CREATE_DEVICE_DEBUG,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut fl),
            Some(&mut ctx),
        )
    };
    #[cfg(not(debug_assertions))]
    let mut res = Err(WinError::from(HRESULT(-1)));

    if res.is_err() {
        device = None;
        ctx = None;
        // SAFETY: Falls back cleanly to non-debug D3D11 device creation.
        res = unsafe {
            D3D11CreateDevice(
                None,
                driver,
                Default::default(),
                base_flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut fl),
                Some(&mut ctx),
            )
        };
    }
    res.map_err(|e| e.code())?;
    Ok((device.unwrap(), ctx.unwrap()))
}

unsafe fn create_premultiplied_blend_state(device: &ID3D11Device) -> WinResult<ID3D11BlendState> {
    let mut desc = D3D11_BLEND_DESC::default();
    desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
        BlendEnable: true.into(),
        SrcBlend: D3D11_BLEND_ONE,
        DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOp: D3D11_BLEND_OP_ADD,
        SrcBlendAlpha: D3D11_BLEND_ONE,
        DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
        BlendOpAlpha: D3D11_BLEND_OP_ADD,
        RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
    };
    let mut blend = None;
    // SAFETY: Valid D3D11 device & initialized stack descriptor.
    unsafe {
        device.CreateBlendState(&desc, Some(&mut blend))?;
    }
    Ok(blend.unwrap())
}

unsafe fn create_composition_swapchain(
    factory: &IDXGIFactory2,
    device: &ID3D11Device,
    width: u32,
    height: u32,
) -> Result<(IDXGISwapChain1, u32), HRESULT> {
    let make_desc = |flags: u32| DXGI_SWAP_CHAIN_DESC1 {
        Width: width,
        Height: height,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        Stereo: false.into(),
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
        BufferCount: 2,
        Scaling: DXGI_SCALING_STRETCH,
        SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
        AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
        Flags: flags,
    };

    let waitable_flag = DXGI_SWAP_CHAIN_FLAG_FRAME_LATENCY_WAITABLE_OBJECT.0 as u32;
    let desc_wait = make_desc(waitable_flag);
    // SAFETY: Valid DXGI factory & D3D11 device.
    if let Ok(sc) = unsafe { factory.CreateSwapChainForComposition(device, &desc_wait, None) } {
        return Ok((sc, waitable_flag));
    }

    let desc_plain = make_desc(0);
    // SAFETY: Fallback composition swapchain without waitable latency flag.
    unsafe {
        factory
            .CreateSwapChainForComposition(device, &desc_plain, None)
            .map(|sc| (sc, 0))
            .map_err(|e| e.code())
    }
}
