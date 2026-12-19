#pragma once

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <windows.h>
#include <shellapi.h>
#include <memory>
#include <chrono>
#include <functional>

#include "MediaCardRenderer.hpp"
#include "../media/MediaSessionWatcher.hpp"
#include "../settings/LightingSettings.hpp"

namespace lumn::ui
{

class MediaCardWindow
{
public:
    MediaCardWindow();
    ~MediaCardWindow();

    MediaCardWindow(const MediaCardWindow&) = delete;
    MediaCardWindow& operator=(const MediaCardWindow&) = delete;

    bool Initialize(HINSTANCE hInstance, std::shared_ptr<media::MediaSessionWatcher> watcher);
    void Shutdown();

    void Show();
    void Hide();
    void ToggleVisibility();
    bool IsVisible() const noexcept { return m_visible; }

    // Phase 4B.1: Liquid Glass Mode Toggle
    void SetLiquidGlassEnabled(bool enabled) noexcept { m_renderer.SetLiquidGlassEnabled(enabled); }
    bool IsLiquidGlassEnabled() const noexcept { return m_renderer.IsLiquidGlassEnabled(); }
    void ToggleLiquidGlass() noexcept { m_renderer.ToggleLiquidGlass(); }

    // Media Card Appearance System
    void SetCardMaterial(settings::CardMaterial material);
    settings::CardMaterial GetCardMaterial() const noexcept { return m_renderer.GetCardMaterial(); }
    void SetSolidColorMode(settings::SolidColorMode mode) { m_renderer.SetSolidColorMode(mode); }
    void SetCustomColors(const float c1[4], const float c2[4], const float c3[4]) { m_renderer.SetCustomColors(c1, c2, c3); }
    void SetCardScale(float scale);
    void SetOnMaterialChanged(std::function<void(settings::CardMaterial)> callback) { m_onMaterialChanged = std::move(callback); }

    // Renders the media card frame if visible
    void Render(double currentTimeSec);

    // Process Win32 message queue for this window
    bool ProcessMessages();

    HWND GetHandle() const noexcept { return m_hWnd; }

    static constexpr UINT WM_TRAYICON = WM_APP + 1;

    enum TrayCommandId : UINT
    {
        ID_TRAY_TOGGLE_HALO = 2001,
        ID_TRAY_PLAY_PAUSE  = 2002,
        ID_TRAY_PREV        = 2003,
        ID_TRAY_NEXT        = 2004,
        ID_TRAY_SETTINGS    = 2005,
        ID_TRAY_LIGHTING_STUDIO = 2009,
        ID_TRAY_AOD_BLACK       = 2010,
        ID_TRAY_AOD_WALLPAPER   = 2011,
        ID_TRAY_AOD_OFF         = 2012,
        ID_TRAY_MATERIAL_SOLID  = 2013,
        ID_TRAY_MATERIAL_LIQUID_GLASS = 2014,
        ID_TRAY_MATERIAL_GLASSMORPHISM = 2015,
        ID_TRAY_TOGGLE_PLASMA   = 2016,
        ID_TRAY_TOGGLE_LYRICS   = 2017,
        ID_TRAY_STARTUP         = 2006,
        ID_TRAY_ABOUT           = 2007,
        ID_TRAY_QUIT            = 2008
    };

    void SetOnOpenLightingStudio(std::function<void()> callback) { m_onOpenLightingStudio = std::move(callback); }
    void SetOnTogglePlasma(std::function<void()> callback) { m_onTogglePlasma = std::move(callback); }
    void SetPlasmaVisibleChecker(std::function<bool()> callback) { m_plasmaVisibleChecker = std::move(callback); }
    void SetOnToggleLyrics(std::function<void()> callback) { m_onToggleLyrics = std::move(callback); }
    void SetLyricsVisibleChecker(std::function<bool()> callback) { m_lyricsVisibleChecker = std::move(callback); }
    void SetOnAODModeChanged(std::function<void(settings::AODMode)> callback) { m_onAODModeChanged = std::move(callback); }
    void SetAODMode(settings::AODMode mode) noexcept { m_aodMode = mode; }
    settings::AODMode GetAODMode() const noexcept { return m_aodMode; }
    void ShowContextMenu();

    bool IsStartupEnabled() const;
    bool SetStartupEnabled(bool enable);
    std::wstring GetStartupCommand() const;
    void SetOnActivateInstance(std::function<void()> callback) { m_onActivateInstance = std::move(callback); }

private:
    static LRESULT CALLBACK WindowProc(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);
    LRESULT HandleMessage(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);

    bool InitializeTray();
    void RemoveTray();

    HWND m_hWnd = nullptr;
    HINSTANCE m_hInstance = nullptr;
    bool m_visible = false;
    bool m_mouseTracking = false;

    // Windows Notification Area System Tray State
    NOTIFYICONDATAW m_nid = {};
    bool m_trayAdded = false;
    bool m_isMenuOpen = false;
    HICON m_trayIcon = nullptr;
    UINT m_wmTaskbarCreated = 0;

    std::shared_ptr<media::MediaSessionWatcher> m_watcher;
    MediaCardRenderer m_renderer;

    CardInteractiveElement m_hoveredElement = CardInteractiveElement::None;
    CardInteractiveElement m_pressedElement = CardInteractiveElement::None;
    bool m_isScrubbing = false;
    double m_scrubFraction = 0.0;
    bool m_isDraggingCard = false;
    POINT m_dragOffset = { 0, 0 };

    // Optimistic playback state feedback and reconciliation (Phase 4A.1)
    bool m_hasOptimisticState = false;
    bool m_optimisticIsPlaying = false;
    std::chrono::steady_clock::time_point m_optimisticTimestamp{};

    // Optimistic seek state feedback and reconciliation
    bool m_hasOptimisticSeek = false;
    double m_optimisticSeekFraction = 0.0;
    std::chrono::steady_clock::time_point m_optimisticSeekTimestamp{};

    std::function<void()> m_onOpenLightingStudio;
    std::function<void()> m_onTogglePlasma;
    std::function<bool()> m_plasmaVisibleChecker;
    std::function<void()> m_onToggleLyrics;
    std::function<bool()> m_lyricsVisibleChecker;
    std::function<void()> m_onActivateInstance;
    UINT m_wmActivateInstance = 0;
    settings::AODMode m_aodMode = settings::AODMode::None;
    std::function<void(settings::AODMode)> m_onAODModeChanged;
    std::function<void(settings::CardMaterial)> m_onMaterialChanged;
};

} // namespace lumn::ui

