#pragma once

#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <functional>
#include <cstdint>

namespace lumn::platform
{

enum class EscDismissTarget
{
    None = 0,
    AOD,
    Studio,
    MediaCard,
    Lyrics,
    EdgeLighting
};

// Priority: AOD/Studio UI outside effects, then Media Card -> Lyrics Overlay -> Edge Lighting.
inline EscDismissTarget ResolveEscDismissTarget(
    bool aodActive,
    bool studioVisible,
    bool mediaCardVisible,
    bool lyricsVisible,
    bool edgeLightingVisible) noexcept
{
    if (aodActive) return EscDismissTarget::AOD;
    if (studioVisible) return EscDismissTarget::Studio;
    if (mediaCardVisible) return EscDismissTarget::MediaCard;
    if (lyricsVisible) return EscDismissTarget::Lyrics;
    if (edgeLightingVisible) return EscDismissTarget::EdgeLighting;
    return EscDismissTarget::None;
}

// Returns true when another visible WS_EX_TOPMOST window in this process sits above `hwnd`.
inline bool HasOwnTopmostWindowAbove(HWND hwnd, HWND allowedAbove = nullptr) noexcept
{
    if (!hwnd || !IsWindowVisible(hwnd)) return false;
    const DWORD selfPid = GetCurrentProcessId();
    for (HWND prev = GetWindow(hwnd, GW_HWNDPREV); prev; prev = GetWindow(prev, GW_HWNDPREV))
    {
        if (prev == allowedAbove || !IsWindowVisible(prev)) continue;
        if ((GetWindowLongW(prev, GWL_EXSTYLE) & WS_EX_TOPMOST) == 0) continue;
        DWORD pid = 0;
        GetWindowThreadProcessId(prev, &pid);
        if (pid == selfPid) return true;
    }
    return false;
}

// Keep Halo topmost stack ordered bottom-to-top: Fullscreen Lyrics/AOD < Media Card < Edge Lighting < Studio (when open).
inline void MaintainOverlayTopmostOrder(HWND mediaCardHwnd, HWND plasmaHwnd, HWND studioHwnd = nullptr) noexcept
{
    if (HasOwnTopmostWindowAbove(mediaCardHwnd, plasmaHwnd) &&
        (studioHwnd == nullptr || HasOwnTopmostWindowAbove(mediaCardHwnd, studioHwnd)))
    {
        SetWindowPos(mediaCardHwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    if (HasOwnTopmostWindowAbove(plasmaHwnd, studioHwnd))
    {
        SetWindowPos(plasmaHwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
    // Only promote Studio above fullscreen lyrics when Studio is actually open; never steal focus.
    if (studioHwnd && IsWindowVisible(studioHwnd) && HasOwnTopmostWindowAbove(studioHwnd))
    {
        SetWindowPos(studioHwnd, HWND_TOPMOST, 0, 0, 0, 0, SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE);
    }
}

class Window
{
public:
    using ResizeCallback = std::function<void(uint32_t width, uint32_t height)>;
    using EscapeCallback = std::function<bool()>;

    Window();
    ~Window();

    Window(const Window&) = delete;
    Window& operator=(const Window&) = delete;

    bool Initialize(HINSTANCE hInstance, ResizeCallback onResize, bool startVisible = true);
    void SetOnEscape(EscapeCallback onEscape) { m_onEscape = std::move(onEscape); }
    void Shutdown();

    bool ProcessMessages();

    void Show();
    void Hide();
    void ToggleVisibility();
    bool IsVisible() const noexcept;

    void SetEscapeHotkeyManagedByApp(bool managed) noexcept { m_escHotkeyManagedByApp = managed; }
    void SetEscapeHotkeyActive(bool active) noexcept;
    bool IsEscapeHotkeyRegistered() const noexcept { return m_escHotkeyRegistered; }

    HWND GetHandle() const noexcept { return m_hwnd; }
    uint32_t GetWidth() const noexcept { return m_width; }
    uint32_t GetHeight() const noexcept { return m_height; }
    bool IsRunning() const noexcept { return m_running; }

private:
    static LRESULT CALLBACK WindowProc(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);
    LRESULT HandleMessage(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);

    void QueryPrimaryMonitorBounds(int& x, int& y, uint32_t& w, uint32_t& h);
    void UpdateDimensions(uint32_t newWidth, uint32_t newHeight);

    HWND m_hwnd = nullptr;
    HINSTANCE m_hInstance = nullptr;
    uint32_t m_width = 0;
    uint32_t m_height = 0;
    bool m_running = false;
    bool m_escHotkeyManagedByApp = false;
    bool m_escHotkeyRegistered = false;
    ResizeCallback m_onResize;
    EscapeCallback m_onEscape;

    static constexpr int HOTKEY_ID_ESC = 1001;
    static constexpr int HOTKEY_ID_CTRL_SHIFT_Q = 1002;
};

} // namespace lumn::platform

