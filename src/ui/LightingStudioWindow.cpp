#include "LightingStudioWindow.hpp"
#include "resource.h"
#include <dwmapi.h>
#include <cmath>
#include <algorithm>
#include <cstdio>

namespace
{
constexpr wchar_t LIGHTING_STUDIO_CLASS[] = L"HaloLightingStudioDirect2DClass";
constexpr float PI_F = 3.14159265358979323846f;

D2D1_COLOR_F FloatToD2DColor(const float col[4])
{
    return D2D1::ColorF(col[0], col[1], col[2], col[3]);
}

std::wstring FloatToHex(const float col[4])
{
    int r = std::clamp(static_cast<int>(col[0] * 255.0f + 0.5f), 0, 255);
    int g = std::clamp(static_cast<int>(col[1] * 255.0f + 0.5f), 0, 255);
    int b = std::clamp(static_cast<int>(col[2] * 255.0f + 0.5f), 0, 255);
    wchar_t buf[16] = {};
    swprintf_s(buf, L"#%02X%02X%02X", r, g, b);
    return buf;
}

UINT GetWindowDpi(HWND hWnd)
{
    HMODULE hUser32 = GetModuleHandleW(L"user32.dll");
    if (hUser32)
    {
        using GetDpiForWindowFn = UINT(WINAPI*)(HWND);
        auto fn = reinterpret_cast<GetDpiForWindowFn>(GetProcAddress(hUser32, "GetDpiForWindow"));
        if (fn && hWnd)
        {
            UINT dpi = fn(hWnd);
            if (dpi > 0) return dpi;
        }

        using GetDpiForSystemFn = UINT(WINAPI*)();
        auto fnSys = reinterpret_cast<GetDpiForSystemFn>(GetProcAddress(hUser32, "GetDpiForSystem"));
        if (fnSys)
        {
            UINT dpi = fnSys();
            if (dpi > 0) return dpi;
        }
    }

    HDC hdc = GetDC(nullptr);
    UINT dpi = 96;
    if (hdc)
    {
        dpi = static_cast<UINT>(GetDeviceCaps(hdc, LOGPIXELSY));
        ReleaseDC(nullptr, hdc);
    }
    return dpi > 0 ? dpi : 96;
}

BOOL AdjustWindowRectDpi(LPRECT prc, DWORD dwStyle, BOOL bMenu, DWORD dwExStyle, UINT dpi)
{
    HMODULE hUser32 = GetModuleHandleW(L"user32.dll");
    if (hUser32)
    {
        using AdjustRectFn = BOOL(WINAPI*)(LPRECT, DWORD, BOOL, DWORD, UINT);
        auto fn = reinterpret_cast<AdjustRectFn>(GetProcAddress(hUser32, "AdjustWindowRectExForDpi"));
        if (fn)
        {
            return fn(prc, dwStyle, bMenu, dwExStyle, dpi);
        }
    }
    return AdjustWindowRectEx(prc, dwStyle, bMenu, dwExStyle);
}
} // namespace

namespace lumn::ui
{
namespace
{
struct LyricsStyleChoice
{
    settings::LyricsStyle style;
    bool classicEnhanced;
    const wchar_t* label;
    const wchar_t* description;
    const wchar_t* statusSubtitle;
};

constexpr LyricsStyleChoice kLyricsStyleChoices[] = {
    { settings::LyricsStyle::Classic, false, L"Classic",
      L"Discrete word highlight \u00B7 Zero animation", L"Classic lyrics display active" },
    { settings::LyricsStyle::Classic, true, L"Classic Enhanced",
      L"Progressive word glow \u00B7 Smooth reveal", L"Classic Enhanced display active" },
    { settings::LyricsStyle::Constellation, false, L"Constellation",
      L"Fullscreen floating word stars \u00B7 Connected constellations", L"Constellation fullscreen display active" },
    { settings::LyricsStyle::Code, false, L"Code",
      L"Fullscreen IDE syntax \u00B7 Live cursor typing", L"Code fullscreen display active" },
    { settings::LyricsStyle::NativeDesign, false, L"Native Design",
      L"Fullscreen translucent glass lyric cards", L"Native Design fullscreen display active" },
    { settings::LyricsStyle::NativeNotifs, false, L"Native Notifs",
      L"Fullscreen lock-screen notification stack", L"Native Notifs fullscreen display active" },
};

const LyricsStyleChoice& FindActiveLyricsChoice(const settings::LightingConfig* cfg) noexcept
{
    if (cfg)
    {
        for (const auto& choice : kLyricsStyleChoices)
        {
            if (choice.style == cfg->lyricsStyle && choice.classicEnhanced == cfg->lyricsClassicEnhanced)
            {
                return choice;
            }
        }
        for (const auto& choice : kLyricsStyleChoices)
        {
            if (choice.style == cfg->lyricsStyle)
            {
                return choice;
            }
        }
    }
    return kLyricsStyleChoices[0];
}

constexpr float STYLE_TRACK_X = 24.0f;
constexpr float STYLE_TRACK_W = 392.0f;
constexpr float STYLE_ROW_H   = 30.0f;
constexpr float STYLE_ROW1_Y  = 194.0f;
constexpr float STYLE_ROW2_Y  = 230.0f;
constexpr float SYNC_BTN_Y    = 320.0f;
constexpr float SYNC_BTN_H    = 36.0f;

struct StyleRowSpec
{
    float y;
    int count;
    int startIdx;
};

constexpr StyleRowSpec kStyleRows[2] = {
    { STYLE_ROW1_Y, 3, 0 },
    { STYLE_ROW2_Y, 3, 3 },
};

int HitTestLyricsStyleChoice(float x, float y) noexcept
{
    if (x < STYLE_TRACK_X || x > STYLE_TRACK_X + STYLE_TRACK_W) return -1;
    for (const auto& row : kStyleRows)
    {
        if (y >= row.y && y <= row.y + STYLE_ROW_H)
        {
            const float segW = STYLE_TRACK_W / static_cast<float>(row.count);
            const int col = std::clamp(static_cast<int>((x - STYLE_TRACK_X) / segW), 0, row.count - 1);
            return row.startIdx + col;
        }
    }
    return -1;
}
} // namespace

LightingStudioWindow::LightingStudioWindow() = default;

LightingStudioWindow::~LightingStudioWindow()
{
    Shutdown();
}

void LightingStudioWindow::ScreenPixelToDip(HWND hWnd, LPARAM lParam, float& outX, float& outY) const
{
    float dpiX = 96.0f, dpiY = 96.0f;
    if (m_renderTarget)
    {
        m_renderTarget->GetDpi(&dpiX, &dpiY);
    }
    else
    {
        UINT dpi = GetWindowDpi(hWnd);
        dpiX = dpiY = static_cast<float>(dpi);
    }
    outX = static_cast<float>(static_cast<short>(LOWORD(lParam))) * 96.0f / dpiX;
    outY = static_cast<float>(static_cast<short>(HIWORD(lParam))) * 96.0f / dpiY;
}

bool LightingStudioWindow::Initialize(HINSTANCE hInstance, settings::LightingConfig* config, OnChangedCallback onChanged)
{
    m_hInstance = hInstance;
    m_config = config;
    m_onChanged = std::move(onChanged);

    // Initialize D2D1 & DirectWrite factories
    HRESULT hr = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, m_d2dFactory.GetAddressOf());
    if (FAILED(hr)) return false;

    hr = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED, __uuidof(IDWriteFactory), reinterpret_cast<IUnknown**>(m_dwriteFactory.GetAddressOf()));
    if (FAILED(hr)) return false;

    // Register Win32 Window Class
    HICON hIconBig = LoadIconW(m_hInstance, MAKEINTRESOURCEW(IDI_APP_ICON));
    HICON hIconSm = static_cast<HICON>(LoadImageW(m_hInstance, MAKEINTRESOURCEW(IDI_APP_ICON), IMAGE_ICON, GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR));

    WNDCLASSEXW wc = {};
    wc.cbSize = sizeof(wc);
    wc.lpfnWndProc = WindowProc;
    wc.hInstance = m_hInstance;
    wc.hIcon = hIconBig;
    wc.hIconSm = hIconSm;
    wc.lpszClassName = LIGHTING_STUDIO_CLASS;
    wc.hCursor = LoadCursor(nullptr, IDC_ARROW);
    wc.hbrBackground = nullptr; // Direct2D paints client area

    RegisterClassExW(&wc);

    DWORD style = WS_OVERLAPPED | WS_CAPTION | WS_SYSMENU | WS_MINIMIZEBOX;
    DWORD exStyle = WS_EX_APPWINDOW;

    // Create window initially
    m_hWnd = CreateWindowExW(
        exStyle,
        LIGHTING_STUDIO_CLASS,
        L"Halo Desktop Studio",
        style,
        CW_USEDEFAULT, CW_USEDEFAULT,
        static_cast<int>(DESIGN_WIDTH), static_cast<int>(DESIGN_HEIGHT),
        nullptr, nullptr, m_hInstance, this
    );

    if (!m_hWnd) return false;

    if (hIconBig)
    {
        SendMessageW(m_hWnd, WM_SETICON, ICON_BIG, reinterpret_cast<LPARAM>(hIconBig));
    }
    if (hIconSm)
    {
        SendMessageW(m_hWnd, WM_SETICON, ICON_SMALL, reinterpret_cast<LPARAM>(hIconSm));
    }

    // Determine actual DPI and monitor work area for the newly created window
    UINT dpi = GetWindowDpi(m_hWnd);
    float scale = static_cast<float>(dpi) / 96.0f;

    int clientW = static_cast<int>(DESIGN_WIDTH * scale + 0.5f);
    int clientH = static_cast<int>(DESIGN_HEIGHT * scale + 0.5f);

    RECT wr = { 0, 0, clientW, clientH };
    AdjustWindowRectDpi(&wr, style, FALSE, exStyle, dpi);

    int winW = wr.right - wr.left;
    int winH = wr.bottom - wr.top;

    HMONITOR hMon = MonitorFromWindow(m_hWnd, MONITOR_DEFAULTTOPRIMARY);
    MONITORINFO mi = {};
    mi.cbSize = sizeof(mi);
    if (GetMonitorInfoW(hMon, &mi))
    {
        int workW = mi.rcWork.right - mi.rcWork.left;
        int workH = mi.rcWork.bottom - mi.rcWork.top;
        winW = (std::min)(winW, (std::max)(workW - 16, 320));
        winH = (std::min)(winH, (std::max)(workH - 16, 240));
        int posX = mi.rcWork.left + (std::max)(0, (workW - winW) / 2);
        int posY = mi.rcWork.top + (std::max)(0, (workH - winH) / 2);
        SetWindowPos(m_hWnd, nullptr, posX, posY, winW, winH, SWP_NOZORDER | SWP_NOACTIVATE);
    }
    else
    {
        int posX = (GetSystemMetrics(SM_CXSCREEN) - winW) / 2;
        int posY = (GetSystemMetrics(SM_CYSCREEN) - winH) / 2;
        SetWindowPos(m_hWnd, nullptr, posX, posY, winW, winH, SWP_NOZORDER | SWP_NOACTIVATE);
    }

    // Enable Windows 11 immersive dark mode and rounded window corners
    BOOL useDarkMode = TRUE;
    DwmSetWindowAttribute(m_hWnd, DWMWA_USE_IMMERSIVE_DARK_MODE, &useDarkMode, sizeof(useDarkMode));

    DWM_WINDOW_CORNER_PREFERENCE corner = DWMWCP_ROUND;
    DwmSetWindowAttribute(m_hWnd, DWMWA_WINDOW_CORNER_PREFERENCE, &corner, sizeof(corner));

    m_wheelPixels.resize(WHEEL_SIZE * WHEEL_SIZE);

    return true;
}

void LightingStudioWindow::Shutdown()
{
    DiscardDeviceResources();

    if (m_hWnd)
    {
        DestroyWindow(m_hWnd);
        m_hWnd = nullptr;
    }

    m_dwriteFactory.Reset();
    m_d2dFactory.Reset();
}

void LightingStudioWindow::Show()
{
    if (m_hWnd)
    {
        ShowWindow(m_hWnd, SW_SHOWNORMAL);
        // Promote only Halo Desktop Studio above fullscreen lyrics overlays after showing.
        SetWindowPos(m_hWnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE);
        SetForegroundWindow(m_hWnd);
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::Hide()
{
    if (m_hWnd)
    {
        m_providerMenuOpen = false;
        m_hoveredProviderIdx = -1;
        SetWindowPos(m_hWnd, HWND_NOTOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
        ShowWindow(m_hWnd, SW_HIDE);
    }
}

bool LightingStudioWindow::IsVisible() const
{
    return m_hWnd && IsWindowVisible(m_hWnd);
}

void LightingStudioWindow::SetArtworkPalette(const media::RimPalette& palette)
{
    m_artworkPalette = palette;
    if (IsVisible())
    {
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::SetLyricsPanelState(const LyricsPanelState& state)
{
    bool changed = (m_lyricsState.hasTrack != state.hasTrack) ||
                   (m_lyricsState.trackGeneration != state.trackGeneration) ||
                   (m_lyricsState.lyricsStatus != state.lyricsStatus) ||
                   (m_lyricsState.syncQuality != state.syncQuality) ||
                   (m_lyricsState.cacheHit != state.cacheHit) ||
                   (m_lyricsState.offlineMode != state.offlineMode) ||
                   (m_lyricsState.title != state.title) ||
                   (m_lyricsState.artist != state.artist) ||
                   (m_lyricsState.providerLabel != state.providerLabel) ||
                   (m_lyricsState.isAutoProvider != state.isAutoProvider) ||
                   (m_lyricsState.providers.size() != state.providers.size()) ||
                   (m_lyricsState.artworkWidth != state.artworkWidth);
    if (!changed)
    {
        for (size_t i = 0; i < state.providers.size(); ++i)
        {
            const auto& a = m_lyricsState.providers[i];
            const auto& b = state.providers[i];
            if (a.id != b.id || a.availability != b.availability || a.syncQuality != b.syncQuality ||
                a.isActive != b.isActive || a.isPreferred != b.isPreferred)
            {
                changed = true;
                break;
            }
        }
    }
    if (!changed) return;

    m_lyricsState = state;
    UpdateLyricsArtworkBitmap();
    if (IsVisible())
    {
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::UpdateLyricsArtworkBitmap()
{
    if (!m_renderTarget) return;

    if (m_lyricsState.artworkRGBA.empty() || m_lyricsState.artworkWidth == 0 || m_lyricsState.artworkHeight == 0)
    {
        m_lyricsArtworkBitmap.Reset();
        m_uploadedArtworkGen = 0;
        return;
    }

    const size_t expectedBytes = static_cast<size_t>(m_lyricsState.artworkWidth) * m_lyricsState.artworkHeight * 4;
    if (m_lyricsState.artworkRGBA.size() < expectedBytes)
    {
        return;
    }
    if (m_lyricsArtworkBitmap && m_uploadedArtworkGen == m_lyricsState.trackGeneration && m_lyricsState.trackGeneration != 0)
    {
        return;
    }

    D2D1_BITMAP_PROPERTIES props = D2D1::BitmapProperties(
        D2D1::PixelFormat(DXGI_FORMAT_R8G8B8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED),
        96.0f, 96.0f
    );
    Microsoft::WRL::ComPtr<ID2D1Bitmap> bmp;
    HRESULT hr = m_renderTarget->CreateBitmap(
        D2D1::SizeU(m_lyricsState.artworkWidth, m_lyricsState.artworkHeight),
        m_lyricsState.artworkRGBA.data(),
        m_lyricsState.artworkWidth * 4,
        &props,
        &bmp
    );
    if (SUCCEEDED(hr) && bmp)
    {
        m_lyricsArtworkBitmap = bmp;
        m_uploadedArtworkGen = m_lyricsState.trackGeneration;
    }
}

bool LightingStudioWindow::CreateDeviceResources()
{
    if (m_renderTarget) return true;

    RECT rc = {};
    GetClientRect(m_hWnd, &rc);
    D2D1_SIZE_U size = D2D1::SizeU(rc.right - rc.left, rc.bottom - rc.top);

    UINT dpi = GetWindowDpi(m_hWnd);
    D2D1_RENDER_TARGET_PROPERTIES rtProps = D2D1::RenderTargetProperties(
        D2D1_RENDER_TARGET_TYPE_DEFAULT,
        D2D1::PixelFormat(DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_IGNORE),
        static_cast<float>(dpi),
        static_cast<float>(dpi)
    );

    D2D1_HWND_RENDER_TARGET_PROPERTIES hwndProps = D2D1::HwndRenderTargetProperties(m_hWnd, size);

    HRESULT hr = m_d2dFactory->CreateHwndRenderTarget(rtProps, hwndProps, &m_renderTarget);
    if (FAILED(hr)) return false;

    m_renderTarget->SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_CLEARTYPE);

    hr = m_renderTarget->CreateSolidColorBrush(D2D1::ColorF(1.0f, 1.0f, 1.0f), &m_brushSolid);
    if (FAILED(hr)) return false;

    // Create typography text formats
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 15.0f, L"en-us", &m_tfHeader
    );
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 11.5f, L"en-us", &m_tfSubheader
    );
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 12.0f, L"en-us", &m_tfLabel
    );
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 12.0f, L"en-us", &m_tfLabelCenter
    );
    if (m_tfLabelCenter) m_tfLabelCenter->SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);

    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 10.5f, L"en-us", &m_tfSmall
    );
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 10.5f, L"en-us", &m_tfSmallCenter
    );
    if (m_tfSmallCenter) m_tfSmallCenter->SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);
    m_dwriteFactory->CreateTextFormat(
        L"Consolas", nullptr, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 10.5f, L"en-us", &m_tfMono
    );

    if (m_tfMono) m_tfMono->SetTextAlignment(DWRITE_TEXT_ALIGNMENT_CENTER);

    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 13.5f, L"en-us", &m_tfTrackTitle
    );
    m_dwriteFactory->CreateTextFormat(
        L"Segoe UI", nullptr, DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_STRETCH_NORMAL, 11.5f, L"en-us", &m_tfTrackMeta
    );
    auto configureSingleLineEllipsis = [&](IDWriteTextFormat* tf) {
        if (!tf) return;
        tf->SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        Microsoft::WRL::ComPtr<IDWriteInlineObject> ellipsis;
        if (SUCCEEDED(m_dwriteFactory->CreateEllipsisTrimmingSign(tf, &ellipsis)) && ellipsis)
        {
            DWRITE_TRIMMING trim{ DWRITE_TRIMMING_GRANULARITY_CHARACTER, 0, 0 };
            tf->SetTrimming(&trim, ellipsis.Get());
        }
    };
    configureSingleLineEllipsis(m_tfTrackTitle.Get());
    configureSingleLineEllipsis(m_tfTrackMeta.Get());

    // Create dynamic color wheel bitmap
    D2D1_BITMAP_PROPERTIES bmpProps = D2D1::BitmapProperties(
        D2D1::PixelFormat(DXGI_FORMAT_B8G8R8A8_UNORM, D2D1_ALPHA_MODE_PREMULTIPLIED),
        static_cast<float>(dpi),
        static_cast<float>(dpi)
    );
    hr = m_renderTarget->CreateBitmap(D2D1::SizeU(WHEEL_SIZE, WHEEL_SIZE), bmpProps, &m_wheelBitmap);
    if (FAILED(hr)) return false;

    m_lastWheelBrightness = -1.0f; // Force regeneration
    m_uploadedArtworkGen = 0;
    UpdateLyricsArtworkBitmap();
    return true;
}

void LightingStudioWindow::DiscardDeviceResources()
{
    m_lyricsArtworkBitmap.Reset();
    m_uploadedArtworkGen = 0;
    m_wheelBitmap.Reset();
    m_brushSolid.Reset();
    m_tfTrackMeta.Reset();
    m_tfTrackTitle.Reset();
    m_tfMono.Reset();
    m_tfSmall.Reset();
    m_tfSmallCenter.Reset();
    m_tfLabelCenter.Reset();
    m_tfLabel.Reset();
    m_tfSubheader.Reset();
    m_tfHeader.Reset();
    m_renderTarget.Reset();
}

void LightingStudioWindow::GenerateWheelBitmap(float brightness)
{
    if (!m_wheelBitmap || std::abs(brightness - m_lastWheelBrightness) < 0.005f) return;

    m_lastWheelBrightness = brightness;
    const float cx = WHEEL_SIZE * 0.5f;
    const float cy = WHEEL_SIZE * 0.5f;
    const float R = WHEEL_RADIUS;

    for (uint32_t y = 0; y < WHEEL_SIZE; ++y)
    {
        for (uint32_t x = 0; x < WHEEL_SIZE; ++x)
        {
            float dx = (static_cast<float>(x) + 0.5f) - cx;
            float dy = (static_cast<float>(y) + 0.5f) - cy;
            float dist = std::sqrt(dx * dx + dy * dy);

            if (dist > R + 0.5f)
            {
                m_wheelPixels[y * WHEEL_SIZE + x] = 0x00000000;
            }
            else
            {
                float alpha = std::clamp(R + 0.5f - dist, 0.0f, 1.0f);
                float sat = std::clamp(dist / R, 0.0f, 1.0f);
                float angle = std::atan2(dy, dx);
                if (angle < 0.0f) angle += 2.0f * PI_F;
                float hue = angle / (2.0f * PI_F);

                auto rgb = media::ColorExtractor::HSBtoRGB(hue, sat, brightness);
                float r = rgb.r * alpha;
                float g = rgb.g * alpha;
                float b = rgb.b * alpha;

                uint8_t aByte = static_cast<uint8_t>(std::clamp(alpha * 255.0f + 0.5f, 0.0f, 255.0f));
                uint8_t rByte = static_cast<uint8_t>(std::clamp(r * 255.0f + 0.5f, 0.0f, 255.0f));
                uint8_t gByte = static_cast<uint8_t>(std::clamp(g * 255.0f + 0.5f, 0.0f, 255.0f));
                uint8_t bByte = static_cast<uint8_t>(std::clamp(b * 255.0f + 0.5f, 0.0f, 255.0f));

                m_wheelPixels[y * WHEEL_SIZE + x] = (static_cast<uint32_t>(aByte) << 24) |
                                                    (static_cast<uint32_t>(rByte) << 16) |
                                                    (static_cast<uint32_t>(gByte) << 8)  |
                                                     static_cast<uint32_t>(bByte);
            }
        }
    }

    D2D1_RECT_U destRect = D2D1::RectU(0, 0, WHEEL_SIZE, WHEEL_SIZE);
    m_wheelBitmap->CopyFromMemory(&destRect, m_wheelPixels.data(), WHEEL_SIZE * sizeof(uint32_t));
}

void LightingStudioWindow::SetActiveSection(int section)
{
    if (section >= 0 && section <= 1 && m_currentSection != section)
    {
        m_currentSection = section;
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::SelectCardColorSlot(int index)
{
    if (index >= 0 && index < 3)
    {
        m_cardActiveSlot = index;
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::ResetMediaCardDefaults()
{
    if (!m_config) return;
    m_config->mediaCard.ResetToDefaults();
    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::RenderToggleSwitch(float x, float y, bool enabled)
{
    const float w = 52.0f;
    const float h = 24.0f;
    D2D1_ROUNDED_RECT track = D2D1::RoundedRect(D2D1::RectF(x, y, x + w, y + h), 12.0f, 12.0f);
    if (enabled)
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.133f, 0.773f, 0.369f, 1.0f)); // #22C55E
    }
    else
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.19f, 0.23f, 1.0f));
    }
    m_renderTarget->FillRoundedRectangle(&track, m_brushSolid.Get());

    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, enabled ? 0.18f : 0.12f));
    m_renderTarget->DrawRoundedRectangle(&track, m_brushSolid.Get(), 1.0f);

    float knobX = enabled ? (x + w - 12.0f) : (x + 12.0f);
    D2D1_ELLIPSE knob = D2D1::Ellipse(D2D1::Point2F(knobX, y + 12.0f), 8.5f, 8.5f);
    m_brushSolid->SetColor(D2D1::ColorF(0.98f, 0.98f, 1.0f, enabled ? 1.0f : 0.80f));
    m_renderTarget->FillEllipse(&knob, m_brushSolid.Get());
}

void LightingStudioWindow::RenderLyricsSection()
{
    // Left Header: Lyrics Studio + master toggle
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
    m_renderTarget->DrawText(L"Lyrics Studio", 13, m_tfHeader.Get(), D2D1::RectF(24.0f, 14.0f, 344.0f, 34.0f), m_brushSolid.Get());

    const auto& activeChoice = FindActiveLyricsChoice(m_config);
    m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f, 1.0f));
    const wchar_t* lyricsSub = m_config->lyricsEnabled
        ? activeChoice.statusSubtitle
        : L"Lyrics overlay turned off";
    m_renderTarget->DrawText(lyricsSub, static_cast<UINT32>(wcslen(lyricsSub)), m_tfSubheader.Get(), D2D1::RectF(24.0f, 34.0f, 344.0f, 50.0f), m_brushSolid.Get());

    RenderToggleSwitch(364.0f, 18.0f, m_config->lyricsEnabled);

    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.08f));
    m_renderTarget->DrawLine(D2D1::Point2F(24.0f, 58.0f), D2D1::Point2F(416.0f, 58.0f), m_brushSolid.Get(), 1.0f);

    // Section A: Current Track & Provider Information
    D2D1_ROUNDED_RECT trackCard = D2D1::RoundedRect(D2D1::RectF(24.0f, 68.0f, 416.0f, 154.0f), 10.0f, 10.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.125f, 0.130f, 0.160f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&trackCard, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.22f, 0.23f, 0.28f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&trackCard, m_brushSolid.Get(), 1.0f);

    const D2D1_RECT_F artRect = D2D1::RectF(38.0f, 83.0f, 94.0f, 139.0f);
    const D2D1_ROUNDED_RECT artRounded = D2D1::RoundedRect(artRect, 7.0f, 7.0f);
    if (m_lyricsArtworkBitmap && m_lyricsState.hasTrack)
    {
        Microsoft::WRL::ComPtr<ID2D1RoundedRectangleGeometry> clipGeom;
        if (SUCCEEDED(m_d2dFactory->CreateRoundedRectangleGeometry(&artRounded, &clipGeom)) && clipGeom)
        {
            Microsoft::WRL::ComPtr<ID2D1Layer> clipLayer;
            if (SUCCEEDED(m_renderTarget->CreateLayer(nullptr, &clipLayer)) && clipLayer)
            {
                m_renderTarget->PushLayer(D2D1::LayerParameters(artRect, clipGeom.Get()), clipLayer.Get());
                m_renderTarget->DrawBitmap(m_lyricsArtworkBitmap.Get(), &artRect);
                m_renderTarget->PopLayer();
            }
            else
            {
                m_renderTarget->DrawBitmap(m_lyricsArtworkBitmap.Get(), &artRect);
            }
        }
        m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.14f));
        m_renderTarget->DrawRoundedRectangle(&artRounded, m_brushSolid.Get(), 1.0f);
    }
    else
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.17f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&artRounded, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.45f, 0.47f, 0.55f, 1.0f));
        m_renderTarget->DrawText(L"\u266B", 1, m_tfLabelCenter.Get(), D2D1::RectF(38.0f, 100.0f, 94.0f, 122.0f), m_brushSolid.Get());
    }

    std::wstring displayTitle = (m_lyricsState.hasTrack && !m_lyricsState.title.empty())
        ? m_lyricsState.title
        : L"No active media";
    std::wstring displayArtist = (m_lyricsState.hasTrack && !m_lyricsState.artist.empty())
        ? m_lyricsState.artist
        : L"Play audio in Spotify, Apple Music, or browser";
    std::wstring displayProvider = m_lyricsState.providerLabel.empty()
        ? L"Waiting for Resonance sync"
        : m_lyricsState.providerLabel;

    m_brushSolid->SetColor(D2D1::ColorF(0.98f, 0.98f, 1.0f, 1.0f));
    m_renderTarget->DrawText(
        displayTitle.c_str(), static_cast<UINT32>(displayTitle.size()),
        m_tfTrackTitle.Get(), D2D1::RectF(108.0f, 81.0f, 402.0f, 102.0f), m_brushSolid.Get()
    );

    m_brushSolid->SetColor(D2D1::ColorF(0.68f, 0.70f, 0.77f, 1.0f));
    m_renderTarget->DrawText(
        displayArtist.c_str(), static_cast<UINT32>(displayArtist.size()),
        m_tfTrackMeta.Get(), D2D1::RectF(108.0f, 103.0f, 402.0f, 121.0f), m_brushSolid.Get()
    );

    // Status indicator dot: emerald when Ready/Instrumental, amber when Loading, slate otherwise
    if (m_lyricsState.lyricsStatus == 2 || m_lyricsState.lyricsStatus == 3)
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.133f, 0.773f, 0.369f, 1.0f));
    }
    else if (m_lyricsState.lyricsStatus == 1 || m_lyricsState.lyricsStatus == 6)
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.96f, 0.62f, 0.04f, 1.0f));
    }
    else
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.45f, 0.46f, 0.52f, 1.0f));
    }
    m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(112.0f, 134.0f), 3.5f, 3.5f), m_brushSolid.Get());

    m_brushSolid->SetColor(D2D1::ColorF(0.75f, 0.78f, 0.85f, 1.0f));
    m_renderTarget->DrawText(
        displayProvider.c_str(), static_cast<UINT32>(displayProvider.size()),
        m_tfTrackMeta.Get(), D2D1::RectF(122.0f, 125.0f, 386.0f, 143.0f), m_brushSolid.Get()
    );
    // Subtle chevron marking the provider line as an interactive selector without changing card layout.
    m_brushSolid->SetColor(D2D1::ColorF(0.68f, 0.71f, 0.80f, 0.90f));
    const float chevY = m_providerMenuOpen ? 136.0f : 132.0f;
    const float chevDy = m_providerMenuOpen ? -4.0f : 4.0f;
    m_renderTarget->DrawLine(D2D1::Point2F(392.0f, chevY), D2D1::Point2F(396.0f, chevY + chevDy), m_brushSolid.Get(), 1.4f);
    m_renderTarget->DrawLine(D2D1::Point2F(396.0f, chevY + chevDy), D2D1::Point2F(400.0f, chevY), m_brushSolid.Get(), 1.4f);

    // Section B: Lyrics Animation Style Chooser (2 pill rows matching studio segmented toggles)
    m_brushSolid->SetColor(D2D1::ColorF(0.58f, 0.60f, 0.68f, 1.0f));
    m_renderTarget->DrawText(L"LYRICS ANIMATION", 16, m_tfSmall.Get(), D2D1::RectF(24.0f, 174.0f, 320.0f, 192.0f), m_brushSolid.Get());

    for (const auto& row : kStyleRows)
    {
        D2D1_ROUNDED_RECT trackRect = D2D1::RoundedRect(
            D2D1::RectF(STYLE_TRACK_X, row.y, STYLE_TRACK_X + STYLE_TRACK_W, row.y + STYLE_ROW_H),
            7.0f, 7.0f
        );
        m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.15f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&trackRect, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&trackRect, m_brushSolid.Get(), 1.0f);

        const float innerW = (STYLE_TRACK_W - 4.0f) / static_cast<float>(row.count);
        for (int col = 0; col < row.count; ++col)
        {
            const auto& choice = kLyricsStyleChoices[row.startIdx + col];
            const float segL = STYLE_TRACK_X + 2.0f + static_cast<float>(col) * innerW;
            const bool isSelected = (m_config->lyricsStyle == choice.style && m_config->lyricsClassicEnhanced == choice.classicEnhanced);
            if (isSelected)
            {
                D2D1_ROUNDED_RECT activePill = D2D1::RoundedRect(
                    D2D1::RectF(segL, row.y + 2.0f, segL + innerW, row.y + STYLE_ROW_H - 2.0f),
                    6.0f, 6.0f
                );
                m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
                m_renderTarget->FillRoundedRectangle(&activePill, m_brushSolid.Get());
            }
            m_brushSolid->SetColor(isSelected ? D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f, 1.0f));
            m_renderTarget->DrawText(
                choice.label,
                static_cast<UINT32>(wcslen(choice.label)),
                m_tfLabelCenter.Get(),
                D2D1::RectF(segL, row.y + 6.0f, segL + innerW, row.y + STYLE_ROW_H - 6.0f),
                m_brushSolid.Get()
            );
        }
    }

    // Concise active style description beneath the chooser
    m_brushSolid->SetColor(D2D1::ColorF(0.50f, 0.53f, 0.61f, 1.0f));
    m_renderTarget->DrawText(
        activeChoice.description,
        static_cast<UINT32>(wcslen(activeChoice.description)),
        m_tfSmall.Get(),
        D2D1::RectF(24.0f, 266.0f, 416.0f, 284.0f),
        m_brushSolid.Get()
    );

    // Section C: Timing Sync
    m_brushSolid->SetColor(D2D1::ColorF(0.58f, 0.60f, 0.68f, 1.0f));
    m_renderTarget->DrawText(L"TIMING SYNC", 11, m_tfSmall.Get(), D2D1::RectF(24.0f, 294.0f, 280.0f, 312.0f), m_brushSolid.Get());

    wchar_t offsetBuf[32] = {};
    double offsetSec = static_cast<double>(m_config->lyricsOffsetMs) / 1000.0;
    swprintf_s(offsetBuf, L"%+.2fs", offsetSec);
    m_brushSolid->SetColor(D2D1::ColorF(0.95f, 0.96f, 1.0f, 1.0f));
    m_renderTarget->DrawText(offsetBuf, static_cast<UINT32>(wcslen(offsetBuf)), m_tfMono.Get(), D2D1::RectF(332.0f, 293.0f, 416.0f, 312.0f), m_brushSolid.Get());

    static constexpr const wchar_t* kOffsetLabels[5] = { L"-0.5s", L"-0.1s", L"0.0s", L"+0.1s", L"+0.5s" };
    const float btnW = 72.0f;
    const float btnGap = 8.0f;
    for (int i = 0; i < 5; ++i)
    {
        float bx = 24.0f + static_cast<float>(i) * (btnW + btnGap);
        bool isReset = (i == 2);
        D2D1_ROUNDED_RECT rBtn = D2D1::RoundedRect(D2D1::RectF(bx, SYNC_BTN_Y, bx + btnW, SYNC_BTN_Y + SYNC_BTN_H), 7.0f, 7.0f);
        m_brushSolid->SetColor(isReset ? D2D1::ColorF(0.18f, 0.19f, 0.24f, 1.0f) : D2D1::ColorF(0.14f, 0.15f, 0.19f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&rBtn, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&rBtn, m_brushSolid.Get(), 1.0f);

        m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.94f, 0.98f, 1.0f));
        m_renderTarget->DrawText(kOffsetLabels[i], static_cast<UINT32>(wcslen(kOffsetLabels[i])), m_tfLabelCenter.Get(), D2D1::RectF(bx, SYNC_BTN_Y + 9.0f, bx + btnW, SYNC_BTN_Y + 27.0f), m_brushSolid.Get());
    }

    const wchar_t* syncSub = L"Positive advances lyrics earlier · Negative delays lyrics";
    m_brushSolid->SetColor(D2D1::ColorF(0.45f, 0.47f, 0.55f, 1.0f));
    m_renderTarget->DrawText(syncSub, static_cast<UINT32>(wcslen(syncSub)), m_tfSmall.Get(), D2D1::RectF(24.0f, 366.0f, 416.0f, 384.0f), m_brushSolid.Get());

    // Section D: Fullscreen background toggle (Black vs blurred song cover art)
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.08f));
    m_renderTarget->DrawLine(D2D1::Point2F(24.0f, 396.0f), D2D1::Point2F(416.0f, 396.0f), m_brushSolid.Get(), 1.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.94f, 0.98f, 1.0f));
    m_renderTarget->DrawText(L"Cover Art Background", 20, m_tfLabel.Get(), D2D1::RectF(24.0f, 410.0f, 344.0f, 428.0f), m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.50f, 0.53f, 0.61f, 1.0f));
    const wchar_t* coverSub = m_config->lyricsCoverArtBg
        ? L"Showing song cover art behind fullscreen lyrics"
        : L"Using solid fullscreen background";
    m_renderTarget->DrawText(coverSub, static_cast<UINT32>(wcslen(coverSub)), m_tfSmall.Get(), D2D1::RectF(24.0f, 428.0f, 344.0f, 444.0f), m_brushSolid.Get());
    RenderToggleSwitch(364.0f, 414.0f, m_config->lyricsCoverArtBg);

    // In-place Lyrics Provider dropdown overlay (drawn on top of Lyrics Studio controls when open).
    if (m_providerMenuOpen)
    {
        const int itemCount = 1 + static_cast<int>(m_lyricsState.providers.size());
        constexpr float kMenuL = 106.0f;
        constexpr float kMenuR = 412.0f;
        constexpr float kMenuT = 148.0f;
        constexpr float kRowH = 28.0f;
        const float kMenuB = kMenuT + 8.0f + static_cast<float>(itemCount) * kRowH;

        D2D1_ROUNDED_RECT shadowRect = D2D1::RoundedRect(D2D1::RectF(kMenuL + 2.0f, kMenuT + 4.0f, kMenuR + 2.0f, kMenuB + 4.0f), 9.0f, 9.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.45f));
        m_renderTarget->FillRoundedRectangle(&shadowRect, m_brushSolid.Get());

        D2D1_ROUNDED_RECT menuRect = D2D1::RoundedRect(D2D1::RectF(kMenuL, kMenuT, kMenuR, kMenuB), 9.0f, 9.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.115f, 0.120f, 0.150f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&menuRect, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.27f, 0.29f, 0.36f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&menuRect, m_brushSolid.Get(), 1.0f);

        for (int row = 0; row < itemCount; ++row)
        {
            const float ry = kMenuT + 4.0f + static_cast<float>(row) * kRowH;
            const bool hovered = (m_hoveredProviderIdx == row);
            const bool selected = (row == 0)
                ? m_lyricsState.isAutoProvider
                : (!m_lyricsState.isAutoProvider && m_lyricsState.providers[static_cast<size_t>(row - 1)].isPreferred);
            if (hovered || selected)
            {
                D2D1_ROUNDED_RECT rowBg = D2D1::RoundedRect(D2D1::RectF(kMenuL + 4.0f, ry + 1.0f, kMenuR - 4.0f, ry + kRowH - 1.0f), 5.0f, 5.0f);
                m_brushSolid->SetColor(hovered
                    ? D2D1::ColorF(0.22f, 0.24f, 0.30f, 1.0f)
                    : D2D1::ColorF(0.17f, 0.185f, 0.235f, 1.0f));
                m_renderTarget->FillRoundedRectangle(&rowBg, m_brushSolid.Get());
            }

            if (row == 0)
            {
                m_brushSolid->SetColor(D2D1::ColorF(0.133f, 0.773f, 0.369f, m_lyricsState.isAutoProvider ? 1.0f : 0.45f));
                m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(kMenuL + 16.0f, ry + kRowH * 0.5f), 3.0f, 3.0f), m_brushSolid.Get());
                m_brushSolid->SetColor(D2D1::ColorF(0.97f, 0.98f, 1.0f, 1.0f));
                m_renderTarget->DrawText(L"Auto", 4, m_tfTrackMeta.Get(), D2D1::RectF(kMenuL + 26.0f, ry + 5.0f, kMenuL + 140.0f, ry + kRowH), m_brushSolid.Get());
                const wchar_t* autoSub = m_lyricsState.isAutoProvider ? L"Best available \u2713" : L"Best available";
                m_brushSolid->SetColor(D2D1::ColorF(0.58f, 0.62f, 0.72f, 1.0f));
                m_renderTarget->DrawText(autoSub, static_cast<UINT32>(wcslen(autoSub)), m_tfMono.Get(), D2D1::RectF(kMenuL + 150.0f, ry + 6.0f, kMenuR - 10.0f, ry + kRowH), m_brushSolid.Get());
            }
            else
            {
                const auto& opt = m_lyricsState.providers[static_cast<size_t>(row - 1)];
                if (opt.availability == 2 || opt.availability == 3)
                {
                    m_brushSolid->SetColor(D2D1::ColorF(0.133f, 0.773f, 0.369f, 1.0f));
                }
                else if (opt.availability == 1)
                {
                    m_brushSolid->SetColor(D2D1::ColorF(0.96f, 0.62f, 0.04f, 1.0f));
                }
                else
                {
                    m_brushSolid->SetColor(D2D1::ColorF(0.42f, 0.44f, 0.50f, 1.0f));
                }
                m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(kMenuL + 16.0f, ry + kRowH * 0.5f), 3.0f, 3.0f), m_brushSolid.Get());

                m_brushSolid->SetColor(opt.availability == 4
                    ? D2D1::ColorF(0.55f, 0.57f, 0.63f, 1.0f)
                    : D2D1::ColorF(0.92f, 0.94f, 0.98f, 1.0f));
                m_renderTarget->DrawText(opt.name.c_str(), static_cast<UINT32>(opt.name.size()), m_tfTrackMeta.Get(), D2D1::RectF(kMenuL + 26.0f, ry + 5.0f, kMenuL + 172.0f, ry + kRowH), m_brushSolid.Get());

                const wchar_t* statusTxt = L"Check";
                if (opt.availability == 1) statusTxt = L"Checking...";
                else if (opt.availability == 3) statusTxt = L"Instrumental";
                else if (opt.availability == 4) statusTxt = L"Unavailable";
                else if (opt.availability == 2)
                {
                    switch (opt.syncQuality)
                    {
                    case 4:  statusTxt = L"Syllable"; break;
                    case 3:  statusTxt = L"Word-synced"; break;
                    case 2:  statusTxt = L"Line-synced"; break;
                    case 1:  statusTxt = L"Unsynced"; break;
                    default: statusTxt = L"Available"; break;
                    }
                }
                std::wstring badge = statusTxt;
                if (opt.isActive) badge += L" \u2713";
                m_brushSolid->SetColor(opt.isActive
                    ? D2D1::ColorF(0.35f, 0.85f, 0.55f, 1.0f)
                    : D2D1::ColorF(0.58f, 0.62f, 0.72f, 1.0f));
                m_renderTarget->DrawText(badge.c_str(), static_cast<UINT32>(badge.size()), m_tfMono.Get(), D2D1::RectF(kMenuL + 168.0f, ry + 6.0f, kMenuR - 10.0f, ry + kRowH), m_brushSolid.Get());
            }
        }
    }
}

void LightingStudioWindow::Render()
{
    if (!CreateDeviceResources() || !m_config) return;

    m_renderTarget->BeginDraw();
    m_renderTarget->SetTransform(D2D1::Matrix3x2F::Identity());

    // Dark charcoal foundation background
    m_renderTarget->Clear(D2D1::ColorF(0.090f, 0.090f, 0.105f, 1.0f)); // #17171B

    // Left Column: Lyrics Studio
    RenderLyricsSection();

    // Subtle Center Vertical Divider
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.08f));
    m_renderTarget->DrawLine(D2D1::Point2F(RIGHT_COL_X, 14.0f), D2D1::Point2F(RIGHT_COL_X, DESIGN_HEIGHT - 14.0f), m_brushSolid.Get(), 1.0f);

    // Right Column: Lighting Studio (translated cleanly by RIGHT_COL_X = 440.0f)
    m_renderTarget->SetTransform(D2D1::Matrix3x2F::Translation(RIGHT_COL_X, 0.0f));

    // Header Typography + Edge Lighting master toggle
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
    m_renderTarget->DrawText(L"Lighting Studio", 15, m_tfHeader.Get(), D2D1::RectF(24.0f, 14.0f, 344.0f, 34.0f), m_brushSolid.Get());

    m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f, 1.0f));
    const wchar_t* subTitle = (m_currentSection == 0) ? L"Customize your plasma lighting" : L"Media card material and color appearance";
    m_renderTarget->DrawText(subTitle, static_cast<UINT32>(wcslen(subTitle)), m_tfSubheader.Get(), D2D1::RectF(24.0f, 34.0f, 344.0f, 50.0f), m_brushSolid.Get());

    RenderToggleSwitch(364.0f, 18.0f, m_config->edgeLightingEnabled);

    // Top Section Tabs: [ Plasma Lighting ] [ Media Card ]
    D2D1_ROUNDED_RECT tabTrack = D2D1::RoundedRect(D2D1::RectF(24.0f, 52.0f, 416.0f, 84.0f), 7.0f, 7.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.15f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&tabTrack, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&tabTrack, m_brushSolid.Get(), 1.0f);

    D2D1_ROUNDED_RECT activeTabPill = (m_currentSection == 0)
        ? D2D1::RoundedRect(D2D1::RectF(26.0f, 54.0f, 218.0f, 82.0f), 6.0f, 6.0f)
        : D2D1::RoundedRect(D2D1::RectF(222.0f, 54.0f, 414.0f, 82.0f), 6.0f, 6.0f);

    m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&activeTabPill, m_brushSolid.Get());

    m_brushSolid->SetColor((m_currentSection == 0) ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Plasma Lighting", 15, m_tfLabelCenter.Get(), D2D1::RectF(26.0f, 59.0f, 218.0f, 77.0f), m_brushSolid.Get());

    m_brushSolid->SetColor((m_currentSection == 1) ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Media Card", 10, m_tfLabelCenter.Get(), D2D1::RectF(222.0f, 59.0f, 414.0f, 77.0f), m_brushSolid.Get());

    if (m_currentSection == 0)
    {
        RenderPlasmaSection();
    }
    else
    {
        RenderMediaCardSection();
    }

    m_renderTarget->SetTransform(D2D1::Matrix3x2F::Identity());

    HRESULT hr = m_renderTarget->EndDraw();
    if (hr == D2DERR_RECREATE_TARGET)
    {
        DiscardDeviceResources();
    }
}

void LightingStudioWindow::RenderPlasmaSection()
{
    // Active color retrieval
    float* activeCol = nullptr;
    if (m_config->colorSource == settings::ColorSourceMode::Solid)
    {
        activeCol = m_config->solidColor;
    }
    else if (m_config->colorSource == settings::ColorSourceMode::Mixed)
    {
        activeCol = (m_activeSlot == 0) ? m_config->color1 :
                    (m_activeSlot == 1 ? m_config->color2 : m_config->color3);
    }
    else
    {
        activeCol = m_artworkPalette.hot;
    }
    auto activeHsb = media::ColorExtractor::RGBtoHSB(activeCol[0], activeCol[1], activeCol[2]);

    GenerateWheelBitmap(activeHsb.b);

    // 2. Color Source 3-Mode Segmented Toggle (Artwork, Mixed, Solid)
    D2D1_ROUNDED_RECT segTrack = D2D1::RoundedRect(D2D1::RectF(24.0f, 92.0f, 416.0f, 122.0f), 7.0f, 7.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.15f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&segTrack, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&segTrack, m_brushSolid.Get(), 1.0f);

    bool isArt = (m_config->colorSource == settings::ColorSourceMode::Artwork);
    bool isMix = (m_config->colorSource == settings::ColorSourceMode::Mixed);
    bool isSol = (m_config->colorSource == settings::ColorSourceMode::Solid);

    D2D1_ROUNDED_RECT activePill = isArt
        ? D2D1::RoundedRect(D2D1::RectF(26.0f, 94.0f, 154.0f, 120.0f), 6.0f, 6.0f)
        : (isMix ? D2D1::RoundedRect(D2D1::RectF(156.0f, 94.0f, 284.0f, 120.0f), 6.0f, 6.0f)
                 : D2D1::RoundedRect(D2D1::RectF(286.0f, 94.0f, 414.0f, 120.0f), 6.0f, 6.0f));

    m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&activePill, m_brushSolid.Get());

    // Segment labels
    m_brushSolid->SetColor(isArt ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Artwork", 7, m_tfLabelCenter.Get(), D2D1::RectF(26.0f, 98.0f, 154.0f, 116.0f), m_brushSolid.Get());

    m_brushSolid->SetColor(isMix ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Mixed", 5, m_tfLabelCenter.Get(), D2D1::RectF(156.0f, 98.0f, 284.0f, 116.0f), m_brushSolid.Get());

    m_brushSolid->SetColor(isSol ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Solid", 5, m_tfLabelCenter.Get(), D2D1::RectF(286.0f, 98.0f, 414.0f, 116.0f), m_brushSolid.Get());

    // 3. Palette Slots depending on Mode
    if (isArt)
    {
        D2D1_ROUNDED_RECT infoBox = D2D1::RoundedRect(D2D1::RectF(24.0f, 128.0f, 416.0f, 170.0f), 8.0f, 8.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.12f, 0.12f, 0.14f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&infoBox, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&infoBox, m_brushSolid.Get(), 1.0f);

        const float* artColors[4] = { m_artworkPalette.hot, m_artworkPalette.color2, m_artworkPalette.color3, m_artworkPalette.deep };
        for (int i = 0; i < 4; ++i)
        {
            float dotX = 42.0f + i * 18.0f;
            D2D1_ROUNDED_RECT dot = D2D1::RoundedRect(D2D1::RectF(dotX, 142.0f, dotX + 13.0f, 156.0f), 3.0f, 3.0f);
            m_brushSolid->SetColor(FloatToD2DColor(artColors[i]));
            m_renderTarget->FillRoundedRectangle(&dot, m_brushSolid.Get());
        }

        m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.92f, 0.96f));
        m_renderTarget->DrawText(L"Dynamic Artwork Extraction Active", 33, m_tfLabel.Get(), D2D1::RectF(124.0f, 134.0f, 410.0f, 150.0f), m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f));
        m_renderTarget->DrawText(L"Synchronized with active media playback", 38, m_tfSmall.Get(), D2D1::RectF(124.0f, 150.0f, 410.0f, 166.0f), m_brushSolid.Get());
    }
    else if (isSol)
    {
        D2D1_ROUNDED_RECT slotBox = D2D1::RoundedRect(D2D1::RectF(140.0f, 128.0f, 300.0f, 170.0f), 8.0f, 8.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.19f, 0.23f));
        m_renderTarget->FillRoundedRectangle(&slotBox, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.55f, 1.0f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&slotBox, m_brushSolid.Get(), 1.5f);

        D2D1_ROUNDED_RECT swatch = D2D1::RoundedRect(D2D1::RectF(150.0f, 136.0f, 178.0f, 162.0f), 5.0f, 5.0f);
        m_brushSolid->SetColor(FloatToD2DColor(m_config->solidColor));
        m_renderTarget->FillRoundedRectangle(&swatch, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.40f));
        m_renderTarget->DrawRoundedRectangle(&swatch, m_brushSolid.Get(), 1.0f);

        m_brushSolid->SetColor(D2D1::ColorF(0.95f, 0.95f, 1.0f));
        m_renderTarget->DrawText(L"Solid Color", 11, m_tfLabel.Get(), D2D1::RectF(186.0f, 132.0f, 296.0f, 148.0f), m_brushSolid.Get());

        std::wstring hexStr = FloatToHex(m_config->solidColor);
        m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
        m_renderTarget->DrawText(hexStr.c_str(), static_cast<UINT32>(hexStr.length()), m_tfSmall.Get(), D2D1::RectF(186.0f, 148.0f, 296.0f, 164.0f), m_brushSolid.Get());
    }
    else
    {
        const wchar_t* slotTitles[3] = { L"Color 1", L"Color 2", L"Color 3" };
        const float* slotColors[3] = { m_config->color1, m_config->color2, m_config->color3 };

        for (int i = 0; i < 3; ++i)
        {
            float left = 24.0f + i * 134.0f;
            D2D1_ROUNDED_RECT slotBox = D2D1::RoundedRect(D2D1::RectF(left, 128.0f, left + 124.0f, 170.0f), 8.0f, 8.0f);

            bool isSlotSelected = (i == m_activeSlot);
            m_brushSolid->SetColor(isSlotSelected ? D2D1::ColorF(0.18f, 0.19f, 0.23f) : D2D1::ColorF(0.12f, 0.12f, 0.14f));
            m_renderTarget->FillRoundedRectangle(&slotBox, m_brushSolid.Get());

            m_brushSolid->SetColor(isSlotSelected ? D2D1::ColorF(0.0f, 0.55f, 1.0f, 1.0f) : D2D1::ColorF(0.18f, 0.18f, 0.22f));
            m_renderTarget->DrawRoundedRectangle(&slotBox, m_brushSolid.Get(), isSlotSelected ? 1.5f : 1.0f);

            D2D1_ROUNDED_RECT swatch = D2D1::RoundedRect(D2D1::RectF(left + 8.0f, 136.0f, left + 32.0f, 162.0f), 5.0f, 5.0f);
            m_brushSolid->SetColor(FloatToD2DColor(slotColors[i]));
            m_renderTarget->FillRoundedRectangle(&swatch, m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.40f));
            m_renderTarget->DrawRoundedRectangle(&swatch, m_brushSolid.Get(), 1.0f);

            m_brushSolid->SetColor(D2D1::ColorF(0.95f, 0.95f, 1.0f));
            m_renderTarget->DrawText(slotTitles[i], static_cast<UINT32>(wcslen(slotTitles[i])), m_tfLabel.Get(), D2D1::RectF(left + 38.0f, 132.0f, left + 122.0f, 148.0f), m_brushSolid.Get());

            std::wstring hexStr = FloatToHex(slotColors[i]);
            m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
            m_renderTarget->DrawText(hexStr.c_str(), static_cast<UINT32>(hexStr.length()), m_tfSmall.Get(), D2D1::RectF(left + 38.0f, 148.0f, left + 122.0f, 164.0f), m_brushSolid.Get());
        }
    }

    // 4. Circular Color Wheel
    D2D1_RECT_F wheelDest = D2D1::RectF(
        WHEEL_CENTER_X - WHEEL_RADIUS, WHEEL_CENTER_Y - WHEEL_RADIUS,
        WHEEL_CENTER_X + WHEEL_RADIUS, WHEEL_CENTER_Y + WHEEL_RADIUS
    );
    m_renderTarget->DrawBitmap(m_wheelBitmap.Get(), &wheelDest);

    m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.25f, 0.30f, 0.8f));
    m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(WHEEL_CENTER_X, WHEEL_CENTER_Y), WHEEL_RADIUS + 0.5f, WHEEL_RADIUS + 0.5f), m_brushSolid.Get(), 1.0f);

    float thumbAngle = activeHsb.h * 2.0f * PI_F;
    float thumbDist = activeHsb.s * WHEEL_RADIUS;
    float tx = WHEEL_CENTER_X + thumbDist * std::cos(thumbAngle);
    float ty = WHEEL_CENTER_Y + thumbDist * std::sin(thumbAngle);

    m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.55f));
    m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty + 1.0f), 8.0f, 8.0f), m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
    m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty), 7.0f, 7.0f), m_brushSolid.Get(), 2.0f);
    m_brushSolid->SetColor(FloatToD2DColor(activeCol));
    m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty), 4.5f, 4.5f), m_brushSolid.Get());

    // 5. Brightness Gradient Slider
    D2D1_ROUNDED_RECT briTrack = D2D1::RoundedRect(D2D1::RectF(100.0f, 316.0f, 340.0f, 322.0f), 3.0f, 3.0f);
    auto pureRgb = media::ColorExtractor::HSBtoRGB(activeHsb.h, activeHsb.s, 1.0f);
    D2D1_GRADIENT_STOP stops[2] = {
        { 0.0f, D2D1::ColorF(0.0f, 0.0f, 0.0f, 1.0f) },
        { 1.0f, D2D1::ColorF(pureRgb.r, pureRgb.g, pureRgb.b, 1.0f) }
    };
    Microsoft::WRL::ComPtr<ID2D1GradientStopCollection> stopCollection;
    m_renderTarget->CreateGradientStopCollection(stops, 2, &stopCollection);

    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> briBrush;
    if (stopCollection)
    {
        m_renderTarget->CreateLinearGradientBrush(
            D2D1::LinearGradientBrushProperties(D2D1::Point2F(100.0f, 319.0f), D2D1::Point2F(340.0f, 319.0f)),
            stopCollection.Get(),
            &briBrush
        );
    }
    if (briBrush)
    {
        m_renderTarget->FillRoundedRectangle(&briTrack, briBrush.Get());
    }
    m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.25f, 0.30f, 0.8f));
    m_renderTarget->DrawRoundedRectangle(&briTrack, m_brushSolid.Get(), 1.0f);

    float briThumbX = 100.0f + std::clamp((activeHsb.b - 0.05f) / 0.95f, 0.0f, 1.0f) * 240.0f;
    m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.40f));
    m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 320.0f), 7.5f, 7.5f), m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
    m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 319.0f), 6.5f, 6.5f), m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.3f, 0.3f, 0.35f, 1.0f));
    m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 319.0f), 6.5f, 6.5f), m_brushSolid.Get(), 1.0f);

    // 6. Hex Code Indicator Pill
    D2D1_ROUNDED_RECT hexPill = D2D1::RoundedRect(D2D1::RectF(175.0f, 334.0f, 265.0f, 354.0f), 5.0f, 5.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.16f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&hexPill, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.20f, 0.20f, 0.24f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&hexPill, m_brushSolid.Get(), 1.0f);

    if (isArt)
    {
        m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f, 1.0f));
        m_renderTarget->DrawText(L"Artwork", 7, m_tfMono.Get(), D2D1::RectF(175.0f, 337.0f, 265.0f, 351.0f), m_brushSolid.Get());

        D2D1_ROUNDED_RECT veil = D2D1::RoundedRect(D2D1::RectF(80.0f, 176.0f, 360.0f, 358.0f), 10.0f, 10.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.090f, 0.090f, 0.105f, 0.60f));
        m_renderTarget->FillRoundedRectangle(&veil, m_brushSolid.Get());
    }
    else
    {
        std::wstring hexText = FloatToHex(activeCol);
        m_brushSolid->SetColor(D2D1::ColorF(0.90f, 0.90f, 0.95f, 1.0f));
        m_renderTarget->DrawText(hexText.c_str(), static_cast<UINT32>(hexText.length()), m_tfMono.Get(), D2D1::RectF(175.0f, 337.0f, 265.0f, 351.0f), m_brushSolid.Get());
    }

    // 7. Appearance Card (Thickness, Glow, Speed)
    D2D1_ROUNDED_RECT cardApp = D2D1::RoundedRect(D2D1::RectF(24.0f, 362.0f, 416.0f, 504.0f), 8.0f, 8.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.12f, 0.12f, 0.14f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&cardApp, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.17f, 0.17f, 0.20f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&cardApp, m_brushSolid.Get(), 1.0f);

    struct SliderDesc {
        const wchar_t* name;
        float value;
        float y;
    } sliders[3] = {
        { L"Rim Thickness", m_config->thickness, 372.0f },
        { L"Glow Intensity", m_config->glowIntensity, 416.0f },
        { L"Animation Speed", m_config->animationSpeed, 460.0f }
    };

    for (int i = 0; i < 3; ++i)
    {
        float y = sliders[i].y;
        m_brushSolid->SetColor(D2D1::ColorF(0.85f, 0.85f, 0.90f));
        m_renderTarget->DrawText(sliders[i].name, static_cast<UINT32>(wcslen(sliders[i].name)), m_tfLabel.Get(), D2D1::RectF(38.0f, y, 220.0f, y + 16.0f), m_brushSolid.Get());

        wchar_t valBuf[16] = {};
        swprintf_s(valBuf, L"%.1fx", sliders[i].value);
        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.65f, 1.0f));
        m_renderTarget->DrawText(valBuf, static_cast<UINT32>(wcslen(valBuf)), m_tfMono.Get(), D2D1::RectF(350.0f, y, 402.0f, y + 16.0f), m_brushSolid.Get());

        float trackY = y + 20.0f;
        D2D1_ROUNDED_RECT trk = D2D1::RoundedRect(D2D1::RectF(38.0f, trackY, 402.0f, trackY + 5.0f), 2.5f, 2.5f);
        m_brushSolid->SetColor(D2D1::ColorF(0.19f, 0.19f, 0.23f));
        m_renderTarget->FillRoundedRectangle(&trk, m_brushSolid.Get());

        float normVal = std::clamp((sliders[i].value - 0.2f) / (3.0f - 0.2f), 0.0f, 1.0f);
        float thumbX = 38.0f + normVal * 364.0f;
        D2D1_ROUNDED_RECT fillTrk = D2D1::RoundedRect(D2D1::RectF(38.0f, trackY, thumbX, trackY + 5.0f), 2.5f, 2.5f);
        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.55f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&fillTrk, m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.35f));
        m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(thumbX, trackY + 3.5f), 7.5f, 7.5f), m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f));
        m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(thumbX, trackY + 2.5f), 6.5f, 6.5f), m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.4f, 0.4f, 0.45f));
        m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(thumbX, trackY + 2.5f), 6.5f, 6.5f), m_brushSolid.Get(), 1.0f);
    }

    // 8. Interactive Edge Lighting Blend Slider Capsule
    const float blend = std::clamp(m_config->edgeBlend, 0.0f, 1.0f);
    const float stop1 = 0.18f + 0.34f * blend;
    const float stop2 = 0.45f + 0.40f * blend;

    m_brushSolid->SetColor(D2D1::ColorF(0.65f, 0.65f, 0.70f));
    m_renderTarget->DrawText(L"Edge Lighting Blend", 19, m_tfSmall.Get(), D2D1::RectF(24.0f, 514.0f, 250.0f, 530.0f), m_brushSolid.Get());

    wchar_t blendBuf[16] = {};
    swprintf_s(blendBuf, L"%d%%", static_cast<int>(blend * 100.0f + 0.5f));
    m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.65f, 1.0f));
    m_renderTarget->DrawText(blendBuf, static_cast<UINT32>(wcslen(blendBuf)), m_tfMono.Get(), D2D1::RectF(350.0f, 514.0f, 416.0f, 530.0f), m_brushSolid.Get());

    D2D1_ROUNDED_RECT prevCapsule = D2D1::RoundedRect(D2D1::RectF(24.0f, 530.0f, 416.0f, 554.0f), 12.0f, 12.0f);

    D2D1_GRADIENT_STOP prevStops[4];
    if (isSol)
    {
        prevStops[0] = { 0.00f, FloatToD2DColor(m_config->solidColor) };
        prevStops[1] = { stop1, FloatToD2DColor(m_config->solidColor) };
        prevStops[2] = { stop2, FloatToD2DColor(m_config->solidColor) };
        prevStops[3] = { 1.00f, FloatToD2DColor(m_config->solidColor) };
    }
    else if (isMix)
    {
        prevStops[0] = { 0.00f, D2D1::ColorF(m_config->color2[0] * 0.35f, m_config->color2[1] * 0.35f, m_config->color2[2] * 0.35f, 1.0f) };
        prevStops[1] = { stop1, FloatToD2DColor(m_config->color2) };
        prevStops[2] = { stop2, FloatToD2DColor(m_config->color1) };
        prevStops[3] = { 1.00f, FloatToD2DColor(m_config->color3) };
    }
    else
    {
        prevStops[0] = { 0.00f, FloatToD2DColor(m_artworkPalette.deep) };
        prevStops[1] = { stop1, FloatToD2DColor(m_artworkPalette.color2) };
        prevStops[2] = { stop2, FloatToD2DColor(m_artworkPalette.hot) };
        prevStops[3] = { 1.00f, FloatToD2DColor(m_artworkPalette.color3) };
    }

    Microsoft::WRL::ComPtr<ID2D1GradientStopCollection> prevCollection;
    m_renderTarget->CreateGradientStopCollection(prevStops, 4, &prevCollection);
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> prevBrush;
    if (prevCollection)
    {
        m_renderTarget->CreateLinearGradientBrush(
            D2D1::LinearGradientBrushProperties(D2D1::Point2F(24.0f, 542.0f), D2D1::Point2F(416.0f, 542.0f)),
            prevCollection.Get(),
            &prevBrush
        );
    }
    if (prevBrush)
    {
        m_renderTarget->FillRoundedRectangle(&prevCapsule, prevBrush.Get());
    }

    const float thumbCenter = 49.0f + blend * 342.0f;
    D2D1_ROUNDED_RECT coreAura = D2D1::RoundedRect(D2D1::RectF(thumbCenter - 25.0f, 532.0f, thumbCenter + 25.0f, 552.0f), 10.0f, 10.0f);
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.72f));
    m_renderTarget->FillRoundedRectangle(&coreAura, m_brushSolid.Get());

    m_brushSolid->SetColor(D2D1::ColorF(0.35f, 0.35f, 0.40f, 0.8f));
    m_renderTarget->DrawRoundedRectangle(&prevCapsule, m_brushSolid.Get(), 1.0f);

    // 9. Bottom Actions (Reset Defaults / Close)
    m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
    m_renderTarget->DrawText(L"Reset to Defaults", 17, m_tfLabel.Get(), D2D1::RectF(24.0f, 574.0f, 160.0f, 604.0f), m_brushSolid.Get());

    D2D1_ROUNDED_RECT btnDone = D2D1::RoundedRect(D2D1::RectF(326.0f, 568.0f, 416.0f, 606.0f), 7.0f, 7.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.19f, 0.23f));
    m_renderTarget->FillRoundedRectangle(&btnDone, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.26f, 0.32f));
    m_renderTarget->DrawRoundedRectangle(&btnDone, m_brushSolid.Get(), 1.0f);

    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f));
    m_renderTarget->DrawText(L"Close", 5, m_tfLabelCenter.Get(), D2D1::RectF(326.0f, 577.0f, 416.0f, 597.0f), m_brushSolid.Get());
}

void LightingStudioWindow::RenderMediaCardSection()
{
    // Active Media Card color retrieval for wheel/slider
    float* activeCol = (m_cardActiveSlot == 0) ? m_config->mediaCard.customColor1 :
                       (m_cardActiveSlot == 1 ? m_config->mediaCard.customColor2 : m_config->mediaCard.customColor3);

    auto activeHsb = media::ColorExtractor::RGBtoHSB(activeCol[0], activeCol[1], activeCol[2]);
    GenerateWheelBitmap(activeHsb.b);

    bool isSolid = (m_config->mediaCard.material == settings::CardMaterial::Solid);
    bool isGlass = (m_config->mediaCard.material == settings::CardMaterial::LiquidGlass);
    bool isGlassmorphism = (m_config->mediaCard.material == settings::CardMaterial::Glassmorphism);

    // 1. Card Material Selector Label
    m_brushSolid->SetColor(D2D1::ColorF(0.85f, 0.85f, 0.90f));
    m_renderTarget->DrawText(L"Card Material", 13, m_tfLabel.Get(), D2D1::RectF(24.0f, 92.0f, 416.0f, 108.0f), m_brushSolid.Get());

    // 3-option Segmented Selector: Solid | Liquid Glass | Glassmorphism
    D2D1_ROUNDED_RECT matTrack = D2D1::RoundedRect(D2D1::RectF(24.0f, 110.0f, 416.0f, 142.0f), 7.0f, 7.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.15f, 1.0f));
    m_renderTarget->FillRoundedRectangle(&matTrack, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
    m_renderTarget->DrawRoundedRectangle(&matTrack, m_brushSolid.Get(), 1.0f);

    if (isSolid)
    {
        D2D1_ROUNDED_RECT pill = D2D1::RoundedRect(D2D1::RectF(26.0f, 112.0f, 150.0f, 140.0f), 6.0f, 6.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&pill, m_brushSolid.Get());
    }
    else if (isGlass)
    {
        D2D1_ROUNDED_RECT pill = D2D1::RoundedRect(D2D1::RectF(154.0f, 112.0f, 282.0f, 140.0f), 6.0f, 6.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&pill, m_brushSolid.Get());
    }
    else if (isGlassmorphism)
    {
        D2D1_ROUNDED_RECT pill = D2D1::RoundedRect(D2D1::RectF(286.0f, 112.0f, 414.0f, 140.0f), 6.0f, 6.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&pill, m_brushSolid.Get());
    }

    // Material Option Labels
    m_brushSolid->SetColor(isSolid ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Solid", 5, m_tfLabelCenter.Get(), D2D1::RectF(26.0f, 117.0f, 150.0f, 135.0f), m_brushSolid.Get());

    m_brushSolid->SetColor(isGlass ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Liquid Glass", 12, m_tfLabelCenter.Get(), D2D1::RectF(154.0f, 117.0f, 282.0f, 135.0f), m_brushSolid.Get());

    m_brushSolid->SetColor(isGlassmorphism ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
    m_renderTarget->DrawText(L"Glassmorphism", 13, m_tfLabelCenter.Get(), D2D1::RectF(286.0f, 117.0f, 414.0f, 135.0f), m_brushSolid.Get());

    if (isGlass)
    {
        // Liquid Glass info card
        D2D1_ROUNDED_RECT infoBox = D2D1::RoundedRect(D2D1::RectF(24.0f, 154.0f, 416.0f, 218.0f), 8.0f, 8.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.12f, 0.12f, 0.14f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&infoBox, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&infoBox, m_brushSolid.Get(), 1.0f);

        m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.92f, 0.96f));
        m_renderTarget->DrawText(L"Liquid Glass Material Active", 28, m_tfLabel.Get(), D2D1::RectF(38.0f, 162.0f, 402.0f, 178.0f), m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f));
        m_renderTarget->DrawText(L"Hardware-accelerated real-time backdrop refraction, chromatic dispersion and ambient lighting are active. Switch to Solid above to customize colors.",
            145, m_tfSmall.Get(), D2D1::RectF(38.0f, 180.0f, 402.0f, 212.0f), m_brushSolid.Get());

        // Dimmed color wheel & brightness slider
        D2D1_RECT_F wheelDest = D2D1::RectF(
            WHEEL_CENTER_X - CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y - CARD_WHEEL_RADIUS,
            WHEEL_CENTER_X + CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y + CARD_WHEEL_RADIUS
        );
        m_renderTarget->DrawBitmap(m_wheelBitmap.Get(), &wheelDest);
        D2D1_ROUNDED_RECT veil = D2D1::RoundedRect(D2D1::RectF(80.0f, 256.0f, 360.0f, 436.0f), 10.0f, 10.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.090f, 0.090f, 0.105f, 0.70f));
        m_renderTarget->FillRoundedRectangle(&veil, m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
        m_renderTarget->DrawText(L"Colour customization is active in Solid mode", 44, m_tfSmallCenter.Get(), D2D1::RectF(80.0f, 336.0f, 360.0f, 356.0f), m_brushSolid.Get());
    }
    else if (isGlassmorphism)
    {
        // Glassmorphism info card
        D2D1_ROUNDED_RECT infoBox = D2D1::RoundedRect(D2D1::RectF(24.0f, 154.0f, 416.0f, 218.0f), 8.0f, 8.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.12f, 0.12f, 0.14f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&infoBox, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&infoBox, m_brushSolid.Get(), 1.0f);

        m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.92f, 0.96f));
        m_renderTarget->DrawText(L"Glassmorphism Material Active", 29, m_tfLabel.Get(), D2D1::RectF(38.0f, 162.0f, 402.0f, 178.0f), m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f));
        m_renderTarget->DrawText(L"Frosted translucent surface with real-time backdrop blur, neutral charcoal tint and soft edge depth. Media content remains sharp and unaffected.",
            140, m_tfSmall.Get(), D2D1::RectF(38.0f, 180.0f, 402.0f, 212.0f), m_brushSolid.Get());

        // Dimmed color wheel & brightness slider
        D2D1_RECT_F wheelDest = D2D1::RectF(
            WHEEL_CENTER_X - CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y - CARD_WHEEL_RADIUS,
            WHEEL_CENTER_X + CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y + CARD_WHEEL_RADIUS
        );
        m_renderTarget->DrawBitmap(m_wheelBitmap.Get(), &wheelDest);
        D2D1_ROUNDED_RECT veil = D2D1::RoundedRect(D2D1::RectF(80.0f, 256.0f, 360.0f, 436.0f), 10.0f, 10.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.090f, 0.090f, 0.105f, 0.70f));
        m_renderTarget->FillRoundedRectangle(&veil, m_brushSolid.Get());

        m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
        m_renderTarget->DrawText(L"Frosted backdrop blur active", 28, m_tfSmallCenter.Get(), D2D1::RectF(80.0f, 336.0f, 360.0f, 356.0f), m_brushSolid.Get());
    }
    else
    {
        bool isDyn = (m_config->mediaCard.solidColorMode == settings::SolidColorMode::DynamicArtwork);
        bool isMix = (m_config->mediaCard.solidColorMode == settings::SolidColorMode::MixCustom);

        // 2. Solid Colour Configuration Label
        m_brushSolid->SetColor(D2D1::ColorF(0.85f, 0.85f, 0.90f));
        m_renderTarget->DrawText(L"Solid Colour Configuration", 26, m_tfLabel.Get(), D2D1::RectF(24.0f, 150.0f, 416.0f, 166.0f), m_brushSolid.Get());

        // 2-option Segmented Mode Selector: Dynamic Artwork Colour | Mix Custom Colours
        D2D1_ROUNDED_RECT modeTrack = D2D1::RoundedRect(D2D1::RectF(24.0f, 168.0f, 416.0f, 200.0f), 7.0f, 7.0f);
        m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.15f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&modeTrack, m_brushSolid.Get());
        m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
        m_renderTarget->DrawRoundedRectangle(&modeTrack, m_brushSolid.Get(), 1.0f);

        D2D1_ROUNDED_RECT activeModePill = isDyn
            ? D2D1::RoundedRect(D2D1::RectF(26.0f, 170.0f, 218.0f, 198.0f), 6.0f, 6.0f)
            : D2D1::RoundedRect(D2D1::RectF(222.0f, 170.0f, 414.0f, 198.0f), 6.0f, 6.0f);

        m_brushSolid->SetColor(D2D1::ColorF(0.24f, 0.25f, 0.30f, 1.0f));
        m_renderTarget->FillRoundedRectangle(&activeModePill, m_brushSolid.Get());

        m_brushSolid->SetColor(isDyn ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
        m_renderTarget->DrawText(L"Dynamic Artwork Colour", 22, m_tfLabelCenter.Get(), D2D1::RectF(26.0f, 175.0f, 218.0f, 193.0f), m_brushSolid.Get());

        m_brushSolid->SetColor(isMix ? D2D1::ColorF(1.0f, 1.0f, 1.0f) : D2D1::ColorF(0.55f, 0.55f, 0.60f));
        m_renderTarget->DrawText(L"Mix Custom Colours", 18, m_tfLabelCenter.Get(), D2D1::RectF(222.0f, 175.0f, 414.0f, 193.0f), m_brushSolid.Get());

        if (isDyn)
        {
            // Dynamic Artwork Mode Info Card
            D2D1_ROUNDED_RECT dynCard = D2D1::RoundedRect(D2D1::RectF(24.0f, 206.0f, 416.0f, 248.0f), 8.0f, 8.0f);
            m_brushSolid->SetColor(D2D1::ColorF(0.12f, 0.12f, 0.14f, 1.0f));
            m_renderTarget->FillRoundedRectangle(&dynCard, m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.18f, 0.22f, 1.0f));
            m_renderTarget->DrawRoundedRectangle(&dynCard, m_brushSolid.Get(), 1.0f);

            // Calculate derived M3 container color from artwork hot
            const float* dominant = m_artworkPalette.hot;
            auto hsb = media::ColorExtractor::RGBtoHSB(dominant[0], dominant[1], dominant[2]);
            float sat = std::clamp(hsb.s * 0.40f, 0.08f, 0.30f);
            float bri = 0.11f + (1.0f - sat) * 0.04f;
            auto rgb = media::ColorExtractor::HSBtoRGB(hsb.h, sat, bri);

            D2D1_ROUNDED_RECT dot = D2D1::RoundedRect(D2D1::RectF(38.0f, 218.0f, 54.0f, 234.0f), 4.0f, 4.0f);
            m_brushSolid->SetColor(D2D1::ColorF(rgb.r, rgb.g, rgb.b, 1.0f));
            m_renderTarget->FillRoundedRectangle(&dot, m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.30f));
            m_renderTarget->DrawRoundedRectangle(&dot, m_brushSolid.Get(), 1.0f);

            m_brushSolid->SetColor(D2D1::ColorF(0.92f, 0.92f, 0.96f));
            m_renderTarget->DrawText(L"Dynamic Artwork Tone Active", 27, m_tfLabel.Get(), D2D1::RectF(64.0f, 212.0f, 402.0f, 228.0f), m_brushSolid.Get());

            m_brushSolid->SetColor(D2D1::ColorF(0.55f, 0.55f, 0.60f));
            m_renderTarget->DrawText(L"Material 3 surface container derived with >= 10:1 contrast", 58, m_tfSmall.Get(), D2D1::RectF(64.0f, 228.0f, 402.0f, 244.0f), m_brushSolid.Get());

            // Dimmed wheel & brightness slider
            D2D1_RECT_F wheelDest = D2D1::RectF(
                WHEEL_CENTER_X - CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y - CARD_WHEEL_RADIUS,
                WHEEL_CENTER_X + CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y + CARD_WHEEL_RADIUS
            );
            m_renderTarget->DrawBitmap(m_wheelBitmap.Get(), &wheelDest);
            D2D1_ROUNDED_RECT veil = D2D1::RoundedRect(D2D1::RectF(80.0f, 256.0f, 360.0f, 436.0f), 10.0f, 10.0f);
            m_brushSolid->SetColor(D2D1::ColorF(0.090f, 0.090f, 0.105f, 0.70f));
            m_renderTarget->FillRoundedRectangle(&veil, m_brushSolid.Get());

            m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
            m_renderTarget->DrawText(L"Synchronized with active media playback", 38, m_tfSmallCenter.Get(), D2D1::RectF(80.0f, 336.0f, 360.0f, 356.0f), m_brushSolid.Get());
        }
        else
        {
            // Mix Custom Mode: Row of 3 custom color slots
            const wchar_t* slotTitles[3] = { L"Colour 1", L"Colour 2", L"Colour 3" };
            const float* slotColors[3] = {
                m_config->mediaCard.customColor1,
                m_config->mediaCard.customColor2,
                m_config->mediaCard.customColor3
            };

            for (int i = 0; i < 3; ++i)
            {
                float left = 24.0f + i * 134.0f;
                D2D1_ROUNDED_RECT slotBox = D2D1::RoundedRect(D2D1::RectF(left, 206.0f, left + 124.0f, 248.0f), 8.0f, 8.0f);

                bool isSelected = (i == m_cardActiveSlot);
                m_brushSolid->SetColor(isSelected ? D2D1::ColorF(0.18f, 0.19f, 0.23f) : D2D1::ColorF(0.12f, 0.12f, 0.14f));
                m_renderTarget->FillRoundedRectangle(&slotBox, m_brushSolid.Get());

                m_brushSolid->SetColor(isSelected ? D2D1::ColorF(0.0f, 0.55f, 1.0f, 1.0f) : D2D1::ColorF(0.18f, 0.18f, 0.22f));
                m_renderTarget->DrawRoundedRectangle(&slotBox, m_brushSolid.Get(), isSelected ? 1.5f : 1.0f);

                // Swatch Pill
                D2D1_ROUNDED_RECT swatch = D2D1::RoundedRect(D2D1::RectF(left + 8.0f, 214.0f, left + 30.0f, 236.0f), 5.0f, 5.0f);
                m_brushSolid->SetColor(FloatToD2DColor(slotColors[i]));
                m_renderTarget->FillRoundedRectangle(&swatch, m_brushSolid.Get());
                m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.40f));
                m_renderTarget->DrawRoundedRectangle(&swatch, m_brushSolid.Get(), 1.0f);

                // Title & Hex
                m_brushSolid->SetColor(D2D1::ColorF(0.95f, 0.95f, 1.0f));
                m_renderTarget->DrawText(slotTitles[i], static_cast<UINT32>(wcslen(slotTitles[i])), m_tfLabel.Get(), D2D1::RectF(left + 36.0f, 210.0f, left + 122.0f, 226.0f), m_brushSolid.Get());

                std::wstring hexStr = FloatToHex(slotColors[i]);
                m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
                m_renderTarget->DrawText(hexStr.c_str(), static_cast<UINT32>(hexStr.length()), m_tfSmall.Get(), D2D1::RectF(left + 36.0f, 226.0f, left + 122.0f, 242.0f), m_brushSolid.Get());
            }

            // Interactive Color Wheel
            D2D1_RECT_F wheelDest = D2D1::RectF(
                WHEEL_CENTER_X - CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y - CARD_WHEEL_RADIUS,
                WHEEL_CENTER_X + CARD_WHEEL_RADIUS, CARD_WHEEL_CENTER_Y + CARD_WHEEL_RADIUS
            );
            m_renderTarget->DrawBitmap(m_wheelBitmap.Get(), &wheelDest);

            m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.25f, 0.30f, 0.8f));
            m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(WHEEL_CENTER_X, CARD_WHEEL_CENTER_Y), CARD_WHEEL_RADIUS + 0.5f, CARD_WHEEL_RADIUS + 0.5f), m_brushSolid.Get(), 1.0f);

            // Wheel Thumb
            float thumbAngle = activeHsb.h * 2.0f * PI_F;
            float thumbDist = activeHsb.s * CARD_WHEEL_RADIUS;
            float tx = WHEEL_CENTER_X + thumbDist * std::cos(thumbAngle);
            float ty = CARD_WHEEL_CENTER_Y + thumbDist * std::sin(thumbAngle);

            m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.55f));
            m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty + 1.0f), 8.0f, 8.0f), m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
            m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty), 7.0f, 7.0f), m_brushSolid.Get(), 2.0f);
            m_brushSolid->SetColor(FloatToD2DColor(activeCol));
            m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(tx, ty), 4.5f, 4.5f), m_brushSolid.Get());

            // Brightness Slider
            D2D1_ROUNDED_RECT briTrack = D2D1::RoundedRect(D2D1::RectF(100.0f, 396.0f, 340.0f, 402.0f), 3.0f, 3.0f);
            auto pureRgb = media::ColorExtractor::HSBtoRGB(activeHsb.h, activeHsb.s, 1.0f);
            D2D1_GRADIENT_STOP stops[2] = {
                { 0.0f, D2D1::ColorF(0.0f, 0.0f, 0.0f, 1.0f) },
                { 1.0f, D2D1::ColorF(pureRgb.r, pureRgb.g, pureRgb.b, 1.0f) }
            };
            Microsoft::WRL::ComPtr<ID2D1GradientStopCollection> stopCollection;
            m_renderTarget->CreateGradientStopCollection(stops, 2, &stopCollection);

            Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> briBrush;
            if (stopCollection)
            {
                m_renderTarget->CreateLinearGradientBrush(
                    D2D1::LinearGradientBrushProperties(D2D1::Point2F(100.0f, 399.0f), D2D1::Point2F(340.0f, 399.0f)),
                    stopCollection.Get(),
                    &briBrush
                );
            }
            if (briBrush)
            {
                m_renderTarget->FillRoundedRectangle(&briTrack, briBrush.Get());
            }
            m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.25f, 0.30f, 0.8f));
            m_renderTarget->DrawRoundedRectangle(&briTrack, m_brushSolid.Get(), 1.0f);

            float briThumbX = 100.0f + std::clamp((activeHsb.b - 0.05f) / 0.95f, 0.0f, 1.0f) * 240.0f;
            m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.0f, 0.0f, 0.40f));
            m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 400.0f), 7.5f, 7.5f), m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 1.0f));
            m_renderTarget->FillEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 399.0f), 6.5f, 6.5f), m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(0.3f, 0.3f, 0.35f, 1.0f));
            m_renderTarget->DrawEllipse(D2D1::Ellipse(D2D1::Point2F(briThumbX, 399.0f), 6.5f, 6.5f), m_brushSolid.Get(), 1.0f);

            // Hex Pill
            D2D1_ROUNDED_RECT hexPill = D2D1::RoundedRect(D2D1::RectF(175.0f, 414.0f, 265.0f, 434.0f), 5.0f, 5.0f);
            m_brushSolid->SetColor(D2D1::ColorF(0.13f, 0.13f, 0.16f, 1.0f));
            m_renderTarget->FillRoundedRectangle(&hexPill, m_brushSolid.Get());
            m_brushSolid->SetColor(D2D1::ColorF(0.20f, 0.20f, 0.24f, 1.0f));
            m_renderTarget->DrawRoundedRectangle(&hexPill, m_brushSolid.Get(), 1.0f);

            std::wstring hexText = FloatToHex(activeCol);
            m_brushSolid->SetColor(D2D1::ColorF(0.90f, 0.90f, 0.95f, 1.0f));
            m_renderTarget->DrawText(hexText.c_str(), static_cast<UINT32>(hexText.length()), m_tfMono.Get(), D2D1::RectF(175.0f, 417.0f, 265.0f, 431.0f), m_brushSolid.Get());
        }
    }

    // 4. Live Media Card Preview Capsule
    m_brushSolid->SetColor(D2D1::ColorF(0.65f, 0.65f, 0.70f));
    m_renderTarget->DrawText(L"Media Card Background Preview", 30, m_tfSmall.Get(), D2D1::RectF(24.0f, 444.0f, 250.0f, 460.0f), m_brushSolid.Get());

    D2D1_ROUNDED_RECT prevCard = D2D1::RoundedRect(D2D1::RectF(24.0f, 462.0f, 416.0f, 550.0f), 12.0f, 12.0f);

    if (isSolid)
    {
        if (m_config->mediaCard.solidColorMode == settings::SolidColorMode::DynamicArtwork)
        {
            // Dynamic Artwork container fill
            const float* dominant = m_artworkPalette.hot;
            auto hsb = media::ColorExtractor::RGBtoHSB(dominant[0], dominant[1], dominant[2]);
            float sat = std::clamp(hsb.s * 0.40f, 0.08f, 0.30f);
            float bri = 0.11f + (1.0f - sat) * 0.04f;
            auto rgb = media::ColorExtractor::HSBtoRGB(hsb.h, sat, bri);

            m_brushSolid->SetColor(D2D1::ColorF(rgb.r, rgb.g, rgb.b, 1.0f));
            m_renderTarget->FillRoundedRectangle(&prevCard, m_brushSolid.Get());
        }
        else
        {
            // 3-color custom blend
            D2D1_GRADIENT_STOP stops[3] = {
                { 0.0f, FloatToD2DColor(m_config->mediaCard.customColor1) },
                { 0.5f, FloatToD2DColor(m_config->mediaCard.customColor2) },
                { 1.0f, FloatToD2DColor(m_config->mediaCard.customColor3) }
            };
            Microsoft::WRL::ComPtr<ID2D1GradientStopCollection> stopCollection;
            m_renderTarget->CreateGradientStopCollection(stops, 3, &stopCollection);
            Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> gradBrush;
            if (stopCollection)
            {
                m_renderTarget->CreateLinearGradientBrush(
                    D2D1::LinearGradientBrushProperties(D2D1::Point2F(24.0f, 462.0f), D2D1::Point2F(416.0f, 550.0f)),
                    stopCollection.Get(),
                    &gradBrush
                );
            }
            if (gradBrush)
            {
                m_renderTarget->FillRoundedRectangle(&prevCard, gradBrush.Get());
            }
        }
    }
    else if (isGlass)
    {
        // Liquid Glass replica preview
        m_brushSolid->SetColor(D2D1::ColorF(0.06f, 0.06f, 0.10f, 0.70f));
        m_renderTarget->FillRoundedRectangle(&prevCard, m_brushSolid.Get());

        D2D1_ROUNDED_RECT sheen = D2D1::RoundedRect(D2D1::RectF(25.0f, 463.0f, 415.0f, 500.0f), 11.0f, 11.0f);
        m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.07f));
        m_renderTarget->FillRoundedRectangle(&sheen, m_brushSolid.Get());
    }
    else if (isGlassmorphism)
    {
        // Glassmorphism frosted preview — dark charcoal tint #1B1C1F at 38% opacity; see-through frosted glass
        m_brushSolid->SetColor(D2D1::ColorF(0.108f, 0.110f, 0.122f, 0.38f));
        m_renderTarget->FillRoundedRectangle(&prevCard, m_brushSolid.Get());

        D2D1_ROUNDED_RECT sheen = D2D1::RoundedRect(D2D1::RectF(25.0f, 463.0f, 415.0f, 495.0f), 11.0f, 11.0f);
        m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.04f));
        m_renderTarget->FillRoundedRectangle(&sheen, m_brushSolid.Get());
    }

    // Outer border for preview card
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.12f));
    m_renderTarget->DrawRoundedRectangle(&prevCard, m_brushSolid.Get(), 1.0f);

    // Mini UI mockup inside preview card
    // Mini artwork square at left (48x48)
    D2D1_ROUNDED_RECT miniArt = D2D1::RoundedRect(D2D1::RectF(36.0f, 474.0f, 96.0f, 534.0f), 8.0f, 8.0f);
    m_brushSolid->SetColor(FloatToD2DColor(m_artworkPalette.hot));
    m_renderTarget->FillRoundedRectangle(&miniArt, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.20f));
    m_renderTarget->DrawRoundedRectangle(&miniArt, m_brushSolid.Get(), 1.0f);

    // Mini Title Bar
    D2D1_ROUNDED_RECT barTitle = D2D1::RoundedRect(D2D1::RectF(108.0f, 480.0f, 260.0f, 492.0f), 3.0f, 3.0f);
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.85f));
    m_renderTarget->FillRoundedRectangle(&barTitle, m_brushSolid.Get());

    // Mini Artist Bar
    D2D1_ROUNDED_RECT barArtist = D2D1::RoundedRect(D2D1::RectF(108.0f, 498.0f, 210.0f, 508.0f), 3.0f, 3.0f);
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.40f));
    m_renderTarget->FillRoundedRectangle(&barArtist, m_brushSolid.Get());

    // Mini Seekbar
    D2D1_ROUNDED_RECT miniSeek = D2D1::RoundedRect(D2D1::RectF(108.0f, 518.0f, 400.0f, 522.0f), 2.0f, 2.0f);
    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f, 0.15f));
    m_renderTarget->FillRoundedRectangle(&miniSeek, m_brushSolid.Get());

    D2D1_ROUNDED_RECT miniSeekFill = D2D1::RoundedRect(D2D1::RectF(108.0f, 518.0f, 230.0f, 522.0f), 2.0f, 2.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.0f, 0.65f, 1.0f, 0.90f));
    m_renderTarget->FillRoundedRectangle(&miniSeekFill, m_brushSolid.Get());

    // 5. Bottom Actions: Reset to Default (left) and Close (right)
    m_brushSolid->SetColor(D2D1::ColorF(0.60f, 0.60f, 0.65f));
    m_renderTarget->DrawText(L"Reset to Defaults", 17, m_tfLabel.Get(), D2D1::RectF(24.0f, 574.0f, 160.0f, 604.0f), m_brushSolid.Get());

    D2D1_ROUNDED_RECT btnDone = D2D1::RoundedRect(D2D1::RectF(326.0f, 568.0f, 416.0f, 606.0f), 7.0f, 7.0f);
    m_brushSolid->SetColor(D2D1::ColorF(0.18f, 0.19f, 0.23f));
    m_renderTarget->FillRoundedRectangle(&btnDone, m_brushSolid.Get());
    m_brushSolid->SetColor(D2D1::ColorF(0.25f, 0.26f, 0.32f));
    m_renderTarget->DrawRoundedRectangle(&btnDone, m_brushSolid.Get(), 1.0f);

    m_brushSolid->SetColor(D2D1::ColorF(1.0f, 1.0f, 1.0f));
    m_renderTarget->DrawText(L"Close", 5, m_tfLabelCenter.Get(), D2D1::RectF(326.0f, 577.0f, 416.0f, 597.0f), m_brushSolid.Get());
}

void LightingStudioWindow::UpdateColorFromWheel(float mouseX, float mouseY)
{
    if (!m_config) return;

    float centerY = (m_currentSection == 0) ? WHEEL_CENTER_Y : CARD_WHEEL_CENTER_Y;
    float radius = (m_currentSection == 0) ? WHEEL_RADIUS : CARD_WHEEL_RADIUS;

    float* col = nullptr;
    if (m_currentSection == 0)
    {
        if (m_config->colorSource == settings::ColorSourceMode::Artwork) return;
        col = (m_config->colorSource == settings::ColorSourceMode::Solid)
            ? m_config->solidColor
            : ((m_activeSlot == 0) ? m_config->color1 : (m_activeSlot == 1 ? m_config->color2 : m_config->color3));
    }
    else
    {
        if (m_config->mediaCard.material != settings::CardMaterial::Solid ||
            m_config->mediaCard.solidColorMode != settings::SolidColorMode::MixCustom) return;
        col = (m_cardActiveSlot == 0) ? m_config->mediaCard.customColor1 :
              (m_cardActiveSlot == 1 ? m_config->mediaCard.customColor2 : m_config->mediaCard.customColor3);
    }

    if (!col) return;

    float dx = mouseX - WHEEL_CENTER_X;
    float dy = mouseY - centerY;
    float dist = std::sqrt(dx * dx + dy * dy);

    float sat = std::clamp(dist / radius, 0.0f, 1.0f);
    float angle = std::atan2(dy, dx);
    if (angle < 0.0f) angle += 2.0f * PI_F;
    float hue = angle / (2.0f * PI_F);

    auto hsb = media::ColorExtractor::RGBtoHSB(col[0], col[1], col[2]);
    float bri = (hsb.b < 0.05f) ? 1.0f : hsb.b;

    auto rgb = media::ColorExtractor::HSBtoRGB(hue, sat, bri);
    col[0] = rgb.r;
    col[1] = rgb.g;
    col[2] = rgb.b;
    col[3] = 1.0f;

    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::UpdateBrightnessFromSlider(float mouseX)
{
    if (!m_config) return;

    float* col = nullptr;
    if (m_currentSection == 0)
    {
        if (m_config->colorSource == settings::ColorSourceMode::Artwork) return;
        col = (m_config->colorSource == settings::ColorSourceMode::Solid)
            ? m_config->solidColor
            : ((m_activeSlot == 0) ? m_config->color1 : (m_activeSlot == 1 ? m_config->color2 : m_config->color3));
    }
    else
    {
        if (m_config->mediaCard.material != settings::CardMaterial::Solid ||
            m_config->mediaCard.solidColorMode != settings::SolidColorMode::MixCustom) return;
        col = (m_cardActiveSlot == 0) ? m_config->mediaCard.customColor1 :
              (m_cardActiveSlot == 1 ? m_config->mediaCard.customColor2 : m_config->mediaCard.customColor3);
    }

    if (!col) return;

    float bri = std::clamp((mouseX - 100.0f) / 240.0f, 0.05f, 1.0f);
    auto hsb = media::ColorExtractor::RGBtoHSB(col[0], col[1], col[2]);
    auto rgb = media::ColorExtractor::HSBtoRGB(hsb.h, hsb.s, bri);
    col[0] = rgb.r;
    col[1] = rgb.g;
    col[2] = rgb.b;

    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::UpdateAppearanceSlider(int sliderIndex, float mouseX)
{
    if (!m_config) return;

    float norm = std::clamp((mouseX - 38.0f) / 364.0f, 0.0f, 1.0f);
    float val = 0.2f + norm * (3.0f - 0.2f);

    if (sliderIndex == 0)
    {
        m_config->thickness = val;
    }
    else if (sliderIndex == 1)
    {
        m_config->glowIntensity = val;
    }
    else if (sliderIndex == 2)
    {
        m_config->animationSpeed = val;
    }

    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::UpdateBlendSlider(float mouseX)
{
    if (!m_config) return;

    m_config->edgeBlend = std::clamp((mouseX - 49.0f) / 342.0f, 0.0f, 1.0f);

    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::SelectColorSlot(int index)
{
    if (index >= 0 && index < 3)
    {
        m_activeSlot = index;
        InvalidateRect(m_hWnd, nullptr, FALSE);
    }
}

void LightingStudioWindow::ResetDefaults()
{
    if (!m_config) return;

    auto savedMediaCard          = m_config->mediaCard;
    bool savedLyricsOn           = m_config->lyricsEnabled;
    auto savedLyricsStyle        = m_config->lyricsStyle;
    bool savedLyricsClassicEnh   = m_config->lyricsClassicEnhanced;
    bool savedLyricsCoverArtBg   = m_config->lyricsCoverArtBg;
    int  savedLyricsOffset       = m_config->lyricsOffsetMs;
    bool prevEdgeOn              = m_config->edgeLightingEnabled;

    *m_config = settings::LightingConfig();
    m_config->mediaCard             = savedMediaCard;
    m_config->lyricsEnabled         = savedLyricsOn;
    m_config->lyricsStyle           = savedLyricsStyle;
    m_config->lyricsClassicEnhanced = savedLyricsClassicEnh;
    m_config->lyricsCoverArtBg      = savedLyricsCoverArtBg;
    m_config->lyricsOffsetMs        = savedLyricsOffset;

    if (m_config->edgeLightingEnabled != prevEdgeOn && m_onEdgeLightingToggled)
    {
        m_onEdgeLightingToggled(m_config->edgeLightingEnabled);
    }
    NotifyChanged();
    InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::AdjustLyricsOffsetMs(int deltaMs)
{
    if (!m_config) return;
    m_config->lyricsOffsetMs = std::clamp(m_config->lyricsOffsetMs + deltaMs, -60000, 60000);
    if (m_onLyricsOffsetChanged)
    {
        m_onLyricsOffsetChanged(m_config->lyricsOffsetMs);
    }
    NotifyChanged();
    if (m_hWnd) InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::ResetLyricsOffsetMs()
{
    if (!m_config) return;
    m_config->lyricsOffsetMs = 0;
    if (m_onLyricsOffsetChanged)
    {
        m_onLyricsOffsetChanged(0);
    }
    NotifyChanged();
    if (m_hWnd) InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::ToggleLyricsEnabled()
{
    if (!m_config) return;
    m_config->lyricsEnabled = !m_config->lyricsEnabled;
    if (m_onLyricsToggled)
    {
        m_onLyricsToggled(m_config->lyricsEnabled);
    }
    NotifyChanged();
    if (m_hWnd) InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::ToggleEdgeLightingEnabled()
{
    if (!m_config) return;
    m_config->edgeLightingEnabled = !m_config->edgeLightingEnabled;
    if (m_onEdgeLightingToggled)
    {
        m_onEdgeLightingToggled(m_config->edgeLightingEnabled);
    }
    NotifyChanged();
    if (m_hWnd) InvalidateRect(m_hWnd, nullptr, FALSE);
}

void LightingStudioWindow::SelectLyricsMode(settings::LyricsStyle style, bool classicEnhanced)
{
    if (!m_config) return;
    const auto sanitizedStyle = settings::SanitizeLyricsStyle(static_cast<int32_t>(style));
    const bool sanitizedEnhanced = (sanitizedStyle == settings::LyricsStyle::Classic) && classicEnhanced;
    m_config->lyricsStyle = sanitizedStyle;
    m_config->lyricsClassicEnhanced = sanitizedEnhanced;
    if (m_onLyricsStyleChanged)
    {
        m_onLyricsStyleChanged(m_config->lyricsStyle, m_config->lyricsClassicEnhanced);
    }
    NotifyChanged();
    if (m_hWnd) InvalidateRect(m_hWnd, nullptr, FALSE);
}

bool LightingStudioWindow::IsLeftColumnHandCursor(float x, float y) const
{
    if (m_providerMenuOpen)
    {
        const float kMenuB = 156.0f + static_cast<float>(1 + m_lyricsState.providers.size()) * 28.0f;
        if (x >= 106.0f && x <= 412.0f && y >= 148.0f && y <= kMenuB) return true;
    }
    // Provider dropdown status row inside track info card
    if (x >= 104.0f && x <= 408.0f && y >= 122.0f && y <= 148.0f) return true;
    // Master Lyrics toggle switch
    if (x >= 364.0f && x <= 416.0f && y >= 18.0f && y <= 42.0f) return true;
    // Cover Art Background toggle switch
    if (x >= 364.0f && x <= 416.0f && y >= 414.0f && y <= 438.0f) return true;
    // Lyrics Animation style chooser pill buttons
    if (HitTestLyricsStyleChoice(x, y) >= 0) return true;
    // Timing sync 5 buttons (-0.5s, -0.1s, 0.0s, +0.1s, +0.5s)
    if (y >= SYNC_BTN_Y && y <= SYNC_BTN_Y + SYNC_BTN_H && x >= 24.0f && x <= 416.0f)
    {
        float local = x - 24.0f;
        int idx = static_cast<int>(local / 80.0f);
        float rem = local - static_cast<float>(idx) * 80.0f;
        if (idx >= 0 && idx < 5 && rem <= 72.0f) return true;
    }
    return false;
}

bool LightingStudioWindow::IsRightColumnHandCursor(float lx, float cy) const
{
    // Master Edge Lighting toggle switch
    if (lx >= 364.0f && lx <= 416.0f && cy >= 18.0f && cy <= 42.0f) return true;
    // Section Tabs
    if (cy >= 52.0f && cy <= 84.0f && lx >= 24.0f && lx <= 416.0f) return true;

    if (m_currentSection == 0)
    {
        if (cy >= 92.0f && cy <= 122.0f && lx >= 24.0f && lx <= 416.0f) return true;
        if (cy >= 128.0f && cy <= 170.0f)
        {
            if (m_config && m_config->colorSource == settings::ColorSourceMode::Mixed && lx >= 24.0f && lx <= 416.0f) return true;
            if (m_config && m_config->colorSource == settings::ColorSourceMode::Solid && lx >= 140.0f && lx <= 300.0f) return true;
        }
        if (m_config && m_config->colorSource != settings::ColorSourceMode::Artwork)
        {
            if (std::hypot(lx - WHEEL_CENTER_X, cy - WHEEL_CENTER_Y) <= WHEEL_RADIUS + 6.0f) return true;
            if (cy >= 310.0f && cy <= 330.0f && lx >= 95.0f && lx <= 345.0f) return true;
        }
        if (cy >= 368.0f && cy <= 496.0f && lx >= 32.0f && lx <= 408.0f) return true;
        if (cy >= 528.0f && cy <= 556.0f && lx >= 24.0f && lx <= 416.0f) return true;
    }
    else if (m_currentSection == 1)
    {
        if (cy >= 110.0f && cy <= 142.0f && lx >= 24.0f && lx <= 416.0f) return true;
        if (m_config && m_config->mediaCard.material == settings::CardMaterial::Solid)
        {
            if (cy >= 168.0f && cy <= 200.0f && lx >= 24.0f && lx <= 416.0f) return true;
            if (m_config->mediaCard.solidColorMode == settings::SolidColorMode::MixCustom)
            {
                if (cy >= 206.0f && cy <= 248.0f && lx >= 24.0f && lx <= 416.0f) return true;
                if (std::hypot(lx - WHEEL_CENTER_X, cy - CARD_WHEEL_CENTER_Y) <= CARD_WHEEL_RADIUS + 6.0f) return true;
                if (cy >= 390.0f && cy <= 410.0f && lx >= 95.0f && lx <= 345.0f) return true;
            }
        }
    }

    if (cy >= 566.0f && cy <= 610.0f && ((lx >= 24.0f && lx <= 160.0f) || (lx >= 326.0f && lx <= 416.0f)))
    {
        return true;
    }
    return false;
}

bool LightingStudioWindow::HandleLeftColumnClick(float x, float y)
{
    if (!m_config) return false;

    if (m_providerMenuOpen)
    {
        const int itemCount = 1 + static_cast<int>(m_lyricsState.providers.size());
        constexpr float kMenuL = 106.0f;
        constexpr float kMenuR = 412.0f;
        constexpr float kMenuT = 148.0f;
        constexpr float kRowH = 28.0f;
        const float kMenuB = kMenuT + 8.0f + static_cast<float>(itemCount) * kRowH;
        if (x >= kMenuL && x <= kMenuR && y >= kMenuT && y <= kMenuB)
        {
            const int row = static_cast<int>((y - (kMenuT + 4.0f)) / kRowH);
            if (row >= 0 && row < itemCount)
            {
                const std::string chosenId = (row == 0)
                    ? std::string()
                    : m_lyricsState.providers[static_cast<size_t>(row - 1)].id;
                m_providerMenuOpen = false;
                m_hoveredProviderIdx = -1;
                if (m_onProviderSelected) m_onProviderSelected(chosenId);
                InvalidateRect(m_hWnd, nullptr, FALSE);
                return true;
            }
        }
        m_providerMenuOpen = false;
        m_hoveredProviderIdx = -1;
        InvalidateRect(m_hWnd, nullptr, FALSE);
        // If clicking the provider row itself, leave closed instead of immediately reopening.
        if (x >= 104.0f && x <= 408.0f && y >= 122.0f && y <= 148.0f) return true;
    }

    // Provider dropdown toggle inside track info card
    if (x >= 104.0f && x <= 408.0f && y >= 122.0f && y <= 148.0f)
    {
        m_providerMenuOpen = true;
        m_hoveredProviderIdx = -1;
        if (m_onProviderMenuOpened) m_onProviderMenuOpened();
        InvalidateRect(m_hWnd, nullptr, FALSE);
        return true;
    }

    // Master Lyrics ON/OFF toggle
    if (x >= 364.0f && x <= 416.0f && y >= 18.0f && y <= 42.0f)
    {
        ToggleLyricsEnabled();
        return true;
    }

    // Cover Art Background toggle
    if (x >= 364.0f && x <= 416.0f && y >= 414.0f && y <= 438.0f)
    {
        m_config->lyricsCoverArtBg = !m_config->lyricsCoverArtBg;
        if (m_onCoverArtBgToggled)
        {
            m_onCoverArtBgToggled(m_config->lyricsCoverArtBg);
        }
        NotifyChanged();
        InvalidateRect(m_hWnd, nullptr, FALSE);
        return true;
    }

    // Lyrics Animation style chooser pill buttons
    const int styleIdx = HitTestLyricsStyleChoice(x, y);
    if (styleIdx >= 0 && styleIdx < static_cast<int>(std::size(kLyricsStyleChoices)))
    {
        SelectLyricsMode(kLyricsStyleChoices[styleIdx].style, kLyricsStyleChoices[styleIdx].classicEnhanced);
        return true;
    }

    // Timing Sync 5 buttons
    if (y >= SYNC_BTN_Y && y <= SYNC_BTN_Y + SYNC_BTN_H && x >= 24.0f && x <= 416.0f)
    {
        float local = x - 24.0f;
        int idx = static_cast<int>(local / 80.0f);
        float rem = local - static_cast<float>(idx) * 80.0f;
        if (idx >= 0 && idx < 5 && rem <= 72.0f)
        {
            static constexpr int kDeltas[5] = { -500, -100, 0, 100, 500 };
            if (idx == 2)
            {
                ResetLyricsOffsetMs();
            }
            else
            {
                AdjustLyricsOffsetMs(kDeltas[idx]);
            }
            return true;
        }
    }

    return false;
}

bool LightingStudioWindow::HandleRightColumnClick(float lx, float y)
{
    // Master Edge Lighting ON/OFF toggle
    if (lx >= 364.0f && lx <= 416.0f && y >= 18.0f && y <= 42.0f)
    {
        ToggleEdgeLightingEnabled();
        return true;
    }

    // Section Tabs
    if (y >= 52.0f && y <= 84.0f && lx >= 24.0f && lx <= 416.0f)
    {
        if (lx < 220.0f) SetActiveSection(0);
        else SetActiveSection(1);
        return true;
    }

    if (m_currentSection == 0)
    {
        if (y >= 92.0f && y <= 122.0f && lx >= 24.0f && lx <= 416.0f && m_config)
        {
            if (lx < 155.0f) m_config->colorSource = settings::ColorSourceMode::Artwork;
            else if (lx < 285.0f) m_config->colorSource = settings::ColorSourceMode::Mixed;
            else m_config->colorSource = settings::ColorSourceMode::Solid;
            NotifyChanged();
            InvalidateRect(m_hWnd, nullptr, FALSE);
            return true;
        }

        if (y >= 128.0f && y <= 170.0f && m_config)
        {
            if (m_config->colorSource == settings::ColorSourceMode::Mixed)
            {
                if (lx >= 24.0f && lx <= 148.0f)       { SelectColorSlot(0); return true; }
                else if (lx >= 158.0f && lx <= 282.0f) { SelectColorSlot(1); return true; }
                else if (lx >= 292.0f && lx <= 416.0f) { SelectColorSlot(2); return true; }
            }
            else if (m_config->colorSource == settings::ColorSourceMode::Solid)
            {
                if (lx >= 140.0f && lx <= 300.0f)      { SelectColorSlot(0); return true; }
            }
        }

        if (m_config && m_config->colorSource != settings::ColorSourceMode::Artwork)
        {
            if (std::hypot(lx - WHEEL_CENTER_X, y - WHEEL_CENTER_Y) <= WHEEL_RADIUS + 8.0f)
            {
                m_dragState = DragState::ColorWheel;
                UpdateColorFromWheel(lx, y);
                return true;
            }
            if (y >= 310.0f && y <= 330.0f && lx >= 95.0f && lx <= 345.0f)
            {
                m_dragState = DragState::BrightnessSlider;
                UpdateBrightnessFromSlider(lx);
                return true;
            }
        }

        if (lx >= 32.0f && lx <= 408.0f)
        {
            if (y >= 384.0f && y <= 408.0f)      { m_dragState = DragState::ThicknessSlider; UpdateAppearanceSlider(0, lx); return true; }
            else if (y >= 426.0f && y <= 450.0f) { m_dragState = DragState::GlowSlider;      UpdateAppearanceSlider(1, lx); return true; }
            else if (y >= 468.0f && y <= 492.0f) { m_dragState = DragState::SpeedSlider;     UpdateAppearanceSlider(2, lx); return true; }
        }

        if (lx >= 24.0f && lx <= 416.0f && y >= 528.0f && y <= 556.0f)
        {
            m_dragState = DragState::BlendSlider;
            UpdateBlendSlider(lx);
            return true;
        }

        if (y >= 566.0f && y <= 610.0f && lx >= 24.0f && lx <= 160.0f)
        {
            ResetDefaults();
            return true;
        }
    }
    else if (m_currentSection == 1)
    {
        if (y >= 110.0f && y <= 142.0f && lx >= 24.0f && lx <= 416.0f && m_config)
        {
            if (lx < 152.0f)      m_config->mediaCard.material = settings::CardMaterial::Solid;
            else if (lx < 284.0f) m_config->mediaCard.material = settings::CardMaterial::LiquidGlass;
            else                  m_config->mediaCard.material = settings::CardMaterial::Glassmorphism;
            NotifyChanged();
            InvalidateRect(m_hWnd, nullptr, FALSE);
            return true;
        }

        if (m_config && m_config->mediaCard.material == settings::CardMaterial::Solid)
        {
            if (y >= 168.0f && y <= 200.0f && lx >= 24.0f && lx <= 416.0f)
            {
                if (lx < 220.0f) m_config->mediaCard.solidColorMode = settings::SolidColorMode::DynamicArtwork;
                else m_config->mediaCard.solidColorMode = settings::SolidColorMode::MixCustom;
                NotifyChanged();
                InvalidateRect(m_hWnd, nullptr, FALSE);
                return true;
            }

            if (m_config->mediaCard.solidColorMode == settings::SolidColorMode::MixCustom)
            {
                if (y >= 206.0f && y <= 248.0f)
                {
                    if (lx >= 24.0f && lx <= 148.0f)       { SelectCardColorSlot(0); return true; }
                    else if (lx >= 158.0f && lx <= 282.0f) { SelectCardColorSlot(1); return true; }
                    else if (lx >= 292.0f && lx <= 416.0f) { SelectCardColorSlot(2); return true; }
                }
                if (std::hypot(lx - WHEEL_CENTER_X, y - CARD_WHEEL_CENTER_Y) <= CARD_WHEEL_RADIUS + 8.0f)
                {
                    m_dragState = DragState::ColorWheel;
                    UpdateColorFromWheel(lx, y);
                    return true;
                }
                if (y >= 390.0f && y <= 410.0f && lx >= 95.0f && lx <= 345.0f)
                {
                    m_dragState = DragState::BrightnessSlider;
                    UpdateBrightnessFromSlider(lx);
                    return true;
                }
            }
        }

        if (y >= 566.0f && y <= 610.0f && lx >= 24.0f && lx <= 160.0f)
        {
            ResetMediaCardDefaults();
            return true;
        }
    }

    if (y >= 566.0f && y <= 610.0f && lx >= 326.0f && lx <= 416.0f)
    {
        Hide();
        return true;
    }

    return false;
}

void LightingStudioWindow::NotifyChanged()
{
    if (m_config)
    {
        m_config->Save();
    }
    if (m_onChanged)
    {
        m_onChanged();
    }
}

LRESULT CALLBACK LightingStudioWindow::WindowProc(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam)
{
    LightingStudioWindow* self = nullptr;
    if (uMsg == WM_NCCREATE)
    {
        CREATESTRUCTW* cs = reinterpret_cast<CREATESTRUCTW*>(lParam);
        self = reinterpret_cast<LightingStudioWindow*>(cs->lpCreateParams);
        SetWindowLongPtrW(hWnd, GWLP_USERDATA, reinterpret_cast<LONG_PTR>(self));
    }
    else
    {
        self = reinterpret_cast<LightingStudioWindow*>(GetWindowLongPtrW(hWnd, GWLP_USERDATA));
    }

    if (self)
    {
        return self->HandleMessage(hWnd, uMsg, wParam, lParam);
    }
    return DefWindowProcW(hWnd, uMsg, wParam, lParam);
}

LRESULT LightingStudioWindow::HandleMessage(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam)
{
    switch (uMsg)
    {
    case WM_KEYDOWN:
        if (wParam == VK_ESCAPE)
        {
            if (m_providerMenuOpen)
            {
                m_providerMenuOpen = false;
                m_hoveredProviderIdx = -1;
                InvalidateRect(m_hWnd, nullptr, FALSE);
                return 0;
            }
            Hide();
            return 0;
        }
        break;

    case WM_PAINT:
    {
        PAINTSTRUCT ps;
        BeginPaint(hWnd, &ps);
        Render();
        EndPaint(hWnd, &ps);
        return 0;
    }

    case WM_ERASEBKGND:
        return 1; // Prevent GDI background erase flicker

    case WM_SIZE:
        if (m_renderTarget)
        {
            m_renderTarget->Resize(D2D1::SizeU(LOWORD(lParam), HIWORD(lParam)));
            InvalidateRect(hWnd, nullptr, FALSE);
        }
        return 0;

    case WM_DPICHANGED:
    {
        auto lprc = reinterpret_cast<RECT*>(lParam);
        SetWindowPos(hWnd, nullptr, lprc->left, lprc->top, lprc->right - lprc->left, lprc->bottom - lprc->top, SWP_NOZORDER | SWP_NOACTIVATE);
        if (m_renderTarget)
        {
            float newDpi = static_cast<float>(LOWORD(wParam));
            m_renderTarget->SetDpi(newDpi, newDpi);
            RECT rc = {};
            GetClientRect(hWnd, &rc);
            m_renderTarget->Resize(D2D1::SizeU(rc.right - rc.left, rc.bottom - rc.top));
        }
        InvalidateRect(hWnd, nullptr, FALSE);
        return 0;
    }

    case WM_SETCURSOR:
    {
        POINT pt;
        GetCursorPos(&pt);
        ScreenToClient(hWnd, &pt);

        float dpiX = 96.0f, dpiY = 96.0f;
        if (m_renderTarget) m_renderTarget->GetDpi(&dpiX, &dpiY);
        float cx = static_cast<float>(pt.x) * 96.0f / dpiX;
        float cy = static_cast<float>(pt.y) * 96.0f / dpiY;

        bool isHand = (cx < RIGHT_COL_X)
            ? IsLeftColumnHandCursor(cx, cy)
            : IsRightColumnHandCursor(cx - RIGHT_COL_X, cy);

        SetCursor(LoadCursor(nullptr, isHand ? IDC_HAND : IDC_ARROW));
        return TRUE;
    }

    case WM_LBUTTONDOWN:
    {
        float x = 0.0f, y = 0.0f;
        ScreenPixelToDip(hWnd, lParam, x, y);

        SetCapture(hWnd);

        bool handled = false;
        if (x < RIGHT_COL_X)
        {
            handled = HandleLeftColumnClick(x, y);
        }
        else
        {
            if (m_providerMenuOpen)
            {
                m_providerMenuOpen = false;
                m_hoveredProviderIdx = -1;
                InvalidateRect(m_hWnd, nullptr, FALSE);
            }
            handled = HandleRightColumnClick(x - RIGHT_COL_X, y);
        }
        if (handled)
        {
            return 0;
        }

        // Allow dragging the unified Studio window from header or open background space
        if (y < 52.0f || y > 350.0f || x < RIGHT_COL_X)
        {
            m_dragState = DragState::Window;
            POINT pt = {};
            GetCursorPos(&pt);
            RECT rc = {};
            GetWindowRect(hWnd, &rc);
            m_dragOffset.x = pt.x - rc.left;
            m_dragOffset.y = pt.y - rc.top;
            return 0;
        }

        return 0;
    }

    case WM_MOUSEMOVE:
    {
        float x = 0.0f, y = 0.0f;
        ScreenPixelToDip(hWnd, lParam, x, y);
        float lx = x - RIGHT_COL_X;

        if (m_dragState == DragState::Window)
        {
            POINT pt = {};
            GetCursorPos(&pt);
            SetWindowPos(hWnd, nullptr, pt.x - m_dragOffset.x, pt.y - m_dragOffset.y, 0, 0,
                         SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            return 0;
        }
        else if (m_dragState == DragState::ColorWheel)
        {
            UpdateColorFromWheel(lx, y);
            return 0;
        }
        else if (m_dragState == DragState::BrightnessSlider)
        {
            UpdateBrightnessFromSlider(lx);
            return 0;
        }
        else if (m_dragState == DragState::ThicknessSlider)
        {
            UpdateAppearanceSlider(0, lx);
            return 0;
        }
        else if (m_dragState == DragState::GlowSlider)
        {
            UpdateAppearanceSlider(1, lx);
            return 0;
        }
        else if (m_dragState == DragState::SpeedSlider)
        {
            UpdateAppearanceSlider(2, lx);
            return 0;
        }
        else if (m_dragState == DragState::BlendSlider)
        {
            UpdateBlendSlider(lx);
            return 0;
        }
        if (m_providerMenuOpen)
        {
            const int itemCount = 1 + static_cast<int>(m_lyricsState.providers.size());
            const float kMenuB = 156.0f + static_cast<float>(itemCount) * 28.0f;
            int newHover = -1;
            if (x >= 106.0f && x <= 412.0f && y >= 152.0f && y < kMenuB - 4.0f)
            {
                newHover = static_cast<int>((y - 152.0f) / 28.0f);
                if (newHover < 0 || newHover >= itemCount) newHover = -1;
            }
            if (newHover != m_hoveredProviderIdx)
            {
                m_hoveredProviderIdx = newHover;
                InvalidateRect(m_hWnd, nullptr, FALSE);
            }
        }
        return 0;
    }

    case WM_LBUTTONUP:
        m_dragState = DragState::None;
        ReleaseCapture();
        return 0;

    case WM_CAPTURECHANGED:
        m_dragState = DragState::None;
        return 0;

    case WM_CLOSE:
        // Closing hides the window without quitting Halo Desktop
        Hide();
        return 0;
    }

    return DefWindowProcW(hWnd, uMsg, wParam, lParam);
}

} // namespace lumn::ui
