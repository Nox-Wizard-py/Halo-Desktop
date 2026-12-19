#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif
#ifndef NOMINMAX
#define NOMINMAX
#endif

#include <windows.h>
#include <shellapi.h>
#include <shobjidl.h>
#include <iostream>
#include <fstream>
#include <string>
#include <cmath>

#pragma comment(lib, "shell32.lib")

#include "resource.h"
#include "platform/Window.hpp"
#include "render/D3D11Renderer.hpp"
#include "audio/MusicSyncClock.hpp"
#include "audio/WasapiLoopback.hpp"
#include "media/MediaSessionWatcher.hpp"
#include "ui/MediaCardWindow.hpp"
#include "settings/LightingSettings.hpp"
#include "ui/LightingStudioWindow.hpp"
#include "ui/AODWindow.hpp"
#include "bridge/HaloBridge.hpp"

namespace
{
std::wstring Utf8ToWide(const std::string& utf8)
{
    if (utf8.empty()) return {};
    int needed = MultiByteToWideChar(CP_UTF8, 0, utf8.data(), static_cast<int>(utf8.size()), nullptr, 0);
    if (needed <= 0) return {};
    std::wstring out(static_cast<size_t>(needed), L'\0');
    MultiByteToWideChar(CP_UTF8, 0, utf8.data(), static_cast<int>(utf8.size()), out.data(), needed);
    return out;
}

std::wstring FriendlyProviderName(const std::string& providerId)
{
    if (providerId.empty()) return {};
    if (providerId == "lastwave" || providerId == "lastwave_lyrics_api" || providerId == "lastwave_api")
        return L"LastWave Lyrics";
    if (providerId == "lrclib") return L"LRCLIB";
    if (providerId == "better_lyrics" || providerId == "betterlyrics") return L"BetterLyrics";
    if (providerId == "lrc_red" || providerId == "lrcred") return L"lrc.red";
    if (providerId == "lyrics_plus" || providerId == "lyricsplus") return L"LyricsPlus";
    if (providerId == "kugou") return L"Kugou";
    return Utf8ToWide(providerId);
}

std::wstring FormatLyricsProviderLabel(bool hasTrack, const HaloLyricsState& lstate, const std::string& providerId)
{
    if (!hasTrack)
    {
        return L"Waiting for active media session";
    }
    std::wstring prov = FriendlyProviderName(providerId);
    switch (lstate.lyrics_status)
    {
    case HALO_LYRICS_LOADING:
        return L"Searching providers...";
    case HALO_LYRICS_READY:
    {
        const wchar_t* quality = L"Synced";
        switch (lstate.sync_quality)
        {
        case HALO_SYNC_SYLLABLE:       quality = L"Syllable-synced"; break;
        case HALO_SYNC_WORD:           quality = L"Word-synced"; break;
        case HALO_SYNC_LINE:           quality = L"Line-synced"; break;
        case HALO_SYNC_UNSYNCHRONIZED: quality = L"Unsynchronized"; break;
        default: break;
        }
        std::wstring label = quality;
        if (!prov.empty())
        {
            label += L" · " + prov;
        }
        if (lstate.cache_hit) label += L" · Cached";
        if (lstate.offline_mode) label += L" · Offline";
        return label;
    }
    case HALO_LYRICS_INSTRUMENTAL:
        return prov.empty() ? L"Instrumental track" : (L"Instrumental · " + prov);
    case HALO_LYRICS_OFFLINE_MISS:
        return L"Offline · No cached lyrics";
    case HALO_LYRICS_NOT_FOUND:
        return L"No lyrics available";
    case HALO_LYRICS_CANCELLED:
        return L"Updating track lookup...";
    case HALO_LYRICS_ERROR:
        return L"Provider lookup unavailable";
    default:
        return L"Resonance idle";
    }
}
} // namespace

int WINAPI wWinMain(HINSTANCE hInstance, HINSTANCE /*hPrevInstance*/, PWSTR /*pCmdLine*/, int /*nCmdShow*/)
{
    // Establish explicit Application User Model ID for Windows taskbar identity and window grouping
    SetCurrentProcessExplicitAppUserModelID(L"Halo.Desktop.App");

    // Single-instance enforcement via named mutex
    const wchar_t* const SINGLE_INSTANCE_MUTEX_NAME = L"Local\\HaloDesktop_SingleInstance_Mutex_9F8D3B";
    const wchar_t* const ACTIVATE_INSTANCE_MSG_NAME = L"HaloDesktop_ActivateInstance_9F8D3B";

    UINT wmActivateInstance = RegisterWindowMessageW(ACTIVATE_INSTANCE_MSG_NAME);

    HANDLE hSingleInstanceMutex = CreateMutexW(nullptr, TRUE, SINGLE_INSTANCE_MUTEX_NAME);
    if (GetLastError() == ERROR_ALREADY_EXISTS)
    {
        // An active instance is already running; signal it to reveal itself and exit cleanly
        // Only broadcast activation if this launch was not requested to be silent/background
        bool isSilentSecondary = (wcsstr(GetCommandLineW(), L"--background") != nullptr ||
                                  wcsstr(GetCommandLineW(), L"-b") != nullptr);
        if (!isSilentSecondary)
        {
            PostMessageW(HWND_BROADCAST, wmActivateInstance, 0, 0);
        }
        if (hSingleInstanceMutex)
        {
            CloseHandle(hSingleInstanceMutex);
        }
        return 0;
    }

    // Ensure thread is attached to the interactive "default" desktop if launched from an isolated runner/sandbox
    HDESK hCurrentDesk = GetThreadDesktop(GetCurrentThreadId());
    char deskName[128] = {};
    if (GetUserObjectInformationA(hCurrentDesk, UOI_NAME, deskName, sizeof(deskName), nullptr))
    {
        if (_stricmp(deskName, "default") != 0)
        {
            HDESK hDefault = OpenDesktopA("default", 0, FALSE, GENERIC_ALL);
            if (hDefault)
            {
                SetThreadDesktop(hDefault);
                CloseDesktop(hDefault);
            }
        }
    }

    std::ofstream logFile("lumn_debug.log", std::ios::app);
    logFile << std::unitbuf;
    logFile << "[Halo] Launched. Raw command line: " << GetCommandLineA() << "\n";

    // Parse command-line arguments using standard GetCommandLineW
    float testExitAfter = -1.0f; // < 0 means run continuously
    float customCornerRadius = 0.0f; // Windows default rectangular
    float customThickness = 1.0f;
    bool showCard = true; // Phase 4A Floating Media Card enabled by default
    bool useLiquidGlass = true; // Phase 4B.1 Liquid Glass prototype enabled by default
    int forcedCorner = -1; // -1 = Random (normal operation), 0..3 = Deterministic corner override
    bool backgroundMode = false;
    lumn::settings::AODMode cliAodMode = lumn::settings::AODMode::None;

    int argc = 0;
    LPWSTR* argv = CommandLineToArgvW(GetCommandLineW(), &argc);
    if (argv)
    {
        logFile << "[Halo] Argc = " << argc << "\n";
        for (int i = 0; i < argc; ++i)
        {
            char argBuf[512] = { 0 };
            WideCharToMultiByte(CP_UTF8, 0, argv[i], -1, argBuf, sizeof(argBuf), nullptr, nullptr);
            logFile << "  arg[" << i << "] = " << argBuf << "\n";
        }

        for (int i = 1; i < argc; ++i)
        {
            std::wstring arg = argv[i];
            if ((arg == L"--test-exit-after" || arg == L"-t") && i + 1 < argc)
            {
                testExitAfter = std::stof(argv[++i]);
                logFile << "[Halo] Parsed testExitAfter = " << testExitAfter << "\n";
            }
            else if (arg == L"--background" || arg == L"-b")
            {
                backgroundMode = true;
                logFile << "[Halo] Silent background startup mode enabled.\n";
            }
            else if (arg == L"--corner-radius" && i + 1 < argc)
            {
                customCornerRadius = std::stof(argv[++i]);
            }
            else if (arg == L"--thickness" && i + 1 < argc)
            {
                customThickness = std::stof(argv[++i]);
            }
            else if (arg == L"--hide-card")
            {
                showCard = false;
            }
            else if (arg == L"--show-card")
            {
                showCard = true;
            }
            else if (arg == L"--procedural-glass" || arg == L"--fallback-glass")
            {
                useLiquidGlass = false;
            }
            else if (arg == L"--liquid-glass")
            {
                useLiquidGlass = true;
            }
            else if (arg == L"--corner" && i + 1 < argc)
            {
                forcedCorner = std::stoi(argv[++i]);
                logFile << "[Halo] Deterministic forced corner = " << forcedCorner << "\n";
            }
            else if (arg == L"--aod-black")
            {
                cliAodMode = lumn::settings::AODMode::Black;
                logFile << "[Halo] Initial AOD mode set to Black via CLI.\n";
            }
            else if (arg == L"--aod-wallpaper")
            {
                cliAodMode = lumn::settings::AODMode::Wallpaper;
                logFile << "[Halo] Initial AOD mode set to Wallpaper via CLI.\n";
            }
        }
        LocalFree(argv);
    }
    if (backgroundMode)
    {
        showCard = false;
    }
    logFile.flush();

    lumn::platform::Window window;
    lumn::render::D3D11Renderer renderer;

    // Load persisted lighting studio configuration
    lumn::settings::LightingConfig lightingConfig;
    lightingConfig.Load();

    if (customCornerRadius > 0.0f)
    {
        renderer.SetCornerRadius(customCornerRadius);
    }
    if (customThickness != 1.0f)
    {
        lightingConfig.thickness = customThickness;
    }
    renderer.SetThickness(lightingConfig.thickness);
    renderer.SetGlowMultiplier(lightingConfig.glowIntensity);

    const bool startEdgeVisible = !backgroundMode && lightingConfig.edgeLightingEnabled;
    logFile << "[Halo] Initializing window (startVisible=" << (startEdgeVisible ? "true" : "false") << ")..." << std::endl;
    bool initWindow = window.Initialize(hInstance, [&renderer](uint32_t width, uint32_t height) {
        renderer.Resize(width, height);
    }, /*startVisible=*/startEdgeVisible);

    logFile << "[Halo] window.Initialize returned: " << initWindow << std::endl;
    if (!initWindow)
    {
        logFile << "[Halo] ERROR: window.Initialize failed." << std::endl;
        return 1;
    }

    logFile << "[Halo] Initializing renderer with size " << window.GetWidth() << "x" << window.GetHeight() << "..." << std::endl;
    std::wstring shaderPath = L"plasmaRim.hlsl";
    bool initRenderer = renderer.Initialize(window.GetHandle(), window.GetWidth(), window.GetHeight(), shaderPath);
    logFile << "[Halo] renderer.Initialize returned: " << initRenderer << std::endl;
    if (!initRenderer)
    {
        logFile << "[Halo] ERROR: renderer.Initialize failed." << std::endl;
        return 1;
    }

    // Initialize Phase 2 MusicSyncClock & WASAPI Loopback Capture
    auto clock = std::make_shared<lumn::audio::MusicSyncClock>();
    lumn::audio::WasapiLoopback wasapi;
    bool wasapiStarted = wasapi.Start(clock);
    logFile << "[Halo] WASAPI audio capture started: " << wasapiStarted << std::endl;

    // Initialize Phase 2A Rust Bridge Subsystem (Nexus)
    lumn::bridge::HaloBridge rustBridge;
    bool rustBridgeInitialized = rustBridge.Initialize();
    logFile << "[Halo] Rust bridge initialized: " << rustBridgeInitialized
            << " (ABI v" << (lumn::bridge::HaloBridge::QueryAbiVersion() >> 16)
            << "." << (lumn::bridge::HaloBridge::QueryAbiVersion() & 0xFFFF) << ")" << std::endl;
    bool lyricsSessionAllowed = !backgroundMode;
    if (rustBridgeInitialized)
    {
        rustBridge.SetLyricsStyle(static_cast<int32_t>(lightingConfig.lyricsStyle));
        rustBridge.SetClassicEnhanced(lightingConfig.lyricsClassicEnhanced);
        rustBridge.SetCoverArtBackdrop(lightingConfig.lyricsCoverArtBg);
        rustBridge.SetLyricsOffsetMs(lightingConfig.lyricsOffsetMs);
        rustBridge.SetLyricsEnabled(lyricsSessionAllowed && lightingConfig.lyricsEnabled);
    }

    // Initialize Phase 3 GSMTC Media Session Watcher & Artwork Extractor
    auto mediaWatcher = std::make_shared<lumn::media::MediaSessionWatcher>();
    if (rustBridgeInitialized)
    {
        mediaWatcher->SetOnStateChanged([&rustBridge](const lumn::media::PlaybackStateSnapshot& snap, uint32_t eventFlags) {
            lumn::bridge::PlaybackSnapshotInput input;
            input.sourceApp = snap.sourceApp;
            input.title = snap.title;
            input.artist = snap.artist;
            input.album = snap.album;
            input.isPlaying = snap.isPlaying;
            input.hasSession = snap.hasSession;
            input.canSeek = snap.canSeek;
            input.trackGeneration = snap.generation;
            input.position100ns = snap.position100ns;
            input.duration100ns = snap.duration100ns;
            input.playbackRate = snap.playbackRate;
            input.lastUpdatedTime = snap.lastUpdatedTime;

            uint32_t abiFlags = HALO_EVENT_NONE;
            if (eventFlags & lumn::media::PlaybackEventSessionChanged)    abiFlags |= HALO_EVENT_SESSION_CHANGED;
            if (eventFlags & lumn::media::PlaybackEventTrackChanged)      abiFlags |= HALO_EVENT_TRACK_CHANGED;
            if (eventFlags & lumn::media::PlaybackEventPlayStateChanged)  abiFlags |= HALO_EVENT_PLAY_STATE_CHANGED;
            if (eventFlags & lumn::media::PlaybackEventSeekDiscontinuity) abiFlags |= HALO_EVENT_SEEK_DISCONTINUITY;
            if (eventFlags & lumn::media::PlaybackEventPositionUpdate)    abiFlags |= HALO_EVENT_POSITION_UPDATE;
            if (eventFlags & lumn::media::PlaybackEventSessionCleared)    abiFlags |= HALO_EVENT_SESSION_CLEARED;

            rustBridge.SubmitSnapshot(input, abiFlags);
        });
        mediaWatcher->SetOnArtworkReady([&rustBridge](
            uint64_t trackGen,
            uint32_t srcW,
            uint32_t srcH,
            uint32_t decW,
            uint32_t decH,
            const lumn::media::RimPalette& pal,
            const std::vector<uint8_t>& pbgraPixels
        ) {
            rustBridge.SubmitTrackArtwork(
                trackGen,
                srcW,
                srcH,
                decW,
                decH,
                0u,
                pal.hot,
                pal.deep,
                pbgraPixels.empty() ? nullptr : pbgraPixels.data(),
                pbgraPixels.size()
            );
        });
    }
    bool mediaStarted = mediaWatcher->Start();
    logFile << "[Halo] GSMTC media session watcher started: " << mediaStarted << std::endl;

    // Initialize Phase 4A Floating Media Card Window
    lumn::ui::MediaCardWindow mediaCard;
    bool cardInitialized = mediaCard.Initialize(hInstance, mediaWatcher);
    logFile << "[Halo] MediaCardWindow.Initialize returned: " << cardInitialized << std::endl;
    if (cardInitialized)
    {
        mediaCard.SetLiquidGlassEnabled(useLiquidGlass);
        mediaCard.SetCardMaterial(lightingConfig.mediaCard.material);
        mediaCard.SetSolidColorMode(lightingConfig.mediaCard.solidColorMode);
        mediaCard.SetCustomColors(lightingConfig.mediaCard.customColor1,
                                  lightingConfig.mediaCard.customColor2,
                                  lightingConfig.mediaCard.customColor3);
        mediaCard.SetCardScale(lightingConfig.mediaCard.scale);
        logFile << "[Halo] MediaCardWindow liquid glass mode: " << (useLiquidGlass ? "ENABLED" : "DISABLED (Fallback Glass)") << std::endl;
        if (showCard)
        {
            mediaCard.Show();
            logFile << "[Halo] MediaCardWindow shown (Ctrl+Shift+M toggles visibility, Ctrl+Shift+G toggles glass mode)." << std::endl;
        }
    }

    // Initialize Lighting Studio Settings Window
    lumn::ui::LightingStudioWindow lightingStudio;
    lightingStudio.Initialize(hInstance, &lightingConfig, [&renderer, &lightingConfig, &mediaCard]() {
        renderer.SetThickness(lightingConfig.thickness);
        renderer.SetGlowMultiplier(lightingConfig.glowIntensity);
        mediaCard.SetCardMaterial(lightingConfig.mediaCard.material);
        mediaCard.SetSolidColorMode(lightingConfig.mediaCard.solidColorMode);
        mediaCard.SetCustomColors(lightingConfig.mediaCard.customColor1,
                                  lightingConfig.mediaCard.customColor2,
                                  lightingConfig.mediaCard.customColor3);
        mediaCard.SetCardScale(lightingConfig.mediaCard.scale);
    });

    mediaCard.SetOnMaterialChanged([&lightingConfig](lumn::settings::CardMaterial mat) {
        lightingConfig.mediaCard.material = mat;
        lightingConfig.mediaCard.Save();
    });

    mediaCard.SetOnOpenLightingStudio([&lightingStudio]() {
        lightingStudio.Show();
    });

    // Initialize Always-On Display (AOD) Presentation Layer
    lumn::ui::AODWindow aodWindow;
    bool aodInitialized = aodWindow.Initialize(hInstance, window.GetHandle(), mediaCard.GetHandle());
    logFile << "[Halo] AODWindow.Initialize returned: " << aodInitialized << std::endl;

    auto updateAODMode = [&](lumn::settings::AODMode newMode) {
        aodWindow.SetMode(newMode);
        mediaCard.SetAODMode(newMode);
        lightingConfig.aodMode = newMode;
        lightingConfig.Save();
        logFile << "[Halo] AOD mode updated to: " << static_cast<int>(newMode) << std::endl;
    };

    mediaCard.SetOnAODModeChanged([updateAODMode](lumn::settings::AODMode mode) {
        updateAODMode(mode);
    });

    aodWindow.SetOnModeChanged([&mediaCard, &lightingConfig, &logFile](lumn::settings::AODMode mode) {
        mediaCard.SetAODMode(mode);
        lightingConfig.aodMode = mode;
        lightingConfig.Save();
        logFile << "[Halo] AODWindow dismissed/changed mode to: " << static_cast<int>(mode) << std::endl;
    });

    aodWindow.SetOnContextMenu([&mediaCard]() {
        mediaCard.ShowContextMenu();
    });

    // Master toggle helpers keeping Studio toggles, tray menu, Window visibility, and Rust overlay synchronized
    auto setEdgeLighting = [&](bool enabled) {
        lightingConfig.edgeLightingEnabled = enabled;
        lightingConfig.Save();
        if (enabled)
        {
            if (!window.IsVisible())
            {
                window.Show();
                renderer.TriggerActivationAnimation(forcedCorner);
            }
        }
        else
        {
            if (window.IsVisible())
            {
                window.Hide();
            }
        }
        if (lightingStudio.IsVisible() && lightingStudio.GetHandle())
        {
            InvalidateRect(lightingStudio.GetHandle(), nullptr, FALSE);
        }
    };

    auto setLyricsEnabled = [&](bool enabled) {
        lyricsSessionAllowed = true;
        lightingConfig.lyricsEnabled = enabled;
        lightingConfig.Save();
        if (rustBridgeInitialized)
        {
            rustBridge.SetLyricsEnabled(enabled);
            rustBridge.UpdateLyricsOverlay();
        }
        if (lightingStudio.IsVisible() && lightingStudio.GetHandle())
        {
            InvalidateRect(lightingStudio.GetHandle(), nullptr, FALSE);
        }
    };

    lightingStudio.SetOnEdgeLightingToggled([setEdgeLighting](bool enabled) {
        setEdgeLighting(enabled);
    });
    lightingStudio.SetOnLyricsToggled([setLyricsEnabled](bool enabled) {
        setLyricsEnabled(enabled);
    });
    lightingStudio.SetOnLyricsOffsetChanged([&rustBridge, rustBridgeInitialized](int offsetMs) {
        if (rustBridgeInitialized)
        {
            rustBridge.SetLyricsOffsetMs(offsetMs);
            rustBridge.UpdateLyricsOverlay();
        }
    });
    lightingStudio.SetOnLyricsStyleChanged([&rustBridge, rustBridgeInitialized](lumn::settings::LyricsStyle style, bool classicEnhanced) {
        if (rustBridgeInitialized)
        {
            rustBridge.SetLyricsStyle(static_cast<int32_t>(style));
            rustBridge.SetClassicEnhanced(classicEnhanced);
            rustBridge.UpdateLyricsOverlay();
        }
    });
    lightingStudio.SetOnProviderMenuOpened([&rustBridge, rustBridgeInitialized]() {
        if (rustBridgeInitialized)
        {
            rustBridge.ProbeLyricsProviders();
        }
    });
    lightingStudio.SetOnProviderSelected([&rustBridge, rustBridgeInitialized](const std::string& providerId) {
        if (rustBridgeInitialized)
        {
            rustBridge.SetPreferredProvider(providerId);
            rustBridge.UpdateLyricsOverlay();
        }
    });
    lightingStudio.SetOnCoverArtBgToggled([&rustBridge, rustBridgeInitialized](bool enabled) {
        if (rustBridgeInitialized)
        {
            rustBridge.SetCoverArtBackdrop(enabled);
            rustBridge.UpdateLyricsOverlay();
        }
    });

    auto syncEscapeHotkey = [&]() {
        const bool lyricsVisible = rustBridgeInitialized && lightingConfig.lyricsEnabled && lyricsSessionAllowed;
        const bool anyVisible = aodWindow.IsActive()
            || lightingStudio.IsVisible()
            || mediaCard.IsVisible()
            || lyricsVisible
            || window.IsVisible();
        window.SetEscapeHotkeyActive(anyVisible);
    };

    // Unified ESC Key Dismissal Routing:
    // Fixed priority: AOD -> Studio -> 1. Media Card -> 2. Lyrics Overlay -> 3. Edge Lighting.
    // One physical press dismisses at most one visible effect; Halo stays running in tray.
    window.SetEscapeHotkeyManagedByApp(true);
    syncEscapeHotkey();
    window.SetOnEscape([&]() -> bool {
        const bool lyricsVisible = rustBridgeInitialized && lightingConfig.lyricsEnabled && lyricsSessionAllowed;
        switch (lumn::platform::ResolveEscDismissTarget(
            aodWindow.IsActive(),
            lightingStudio.IsVisible(),
            mediaCard.IsVisible(),
            lyricsVisible,
            window.IsVisible()))
        {
        case lumn::platform::EscDismissTarget::AOD:
            updateAODMode(lumn::settings::AODMode::None);
            break;
        case lumn::platform::EscDismissTarget::Studio:
            lightingStudio.Hide();
            break;
        case lumn::platform::EscDismissTarget::MediaCard:
            mediaCard.Hide();
            break;
        case lumn::platform::EscDismissTarget::Lyrics:
            setLyricsEnabled(false);
            break;
        case lumn::platform::EscDismissTarget::EdgeLighting:
            setEdgeLighting(false);
            break;
        case lumn::platform::EscDismissTarget::None:
            break;
        }
        syncEscapeHotkey();
        return true; // Interface dismissed; application remains running in tray
    });

    // Tray Menu toggle for Plasma Rim Overlay and Lyrics Overlay
    mediaCard.SetOnTogglePlasma([&window, setEdgeLighting]() {
        setEdgeLighting(!window.IsVisible());
    });
    mediaCard.SetPlasmaVisibleChecker([&window]() {
        return window.IsVisible();
    });
    mediaCard.SetOnToggleLyrics([&lightingConfig, &lyricsSessionAllowed, setLyricsEnabled]() {
        const bool currentlyVisible = lightingConfig.lyricsEnabled && lyricsSessionAllowed;
        setLyricsEnabled(!currentlyVisible);
    });
    mediaCard.SetLyricsVisibleChecker([&lightingConfig, &lyricsSessionAllowed]() {
        return lightingConfig.lyricsEnabled && lyricsSessionAllowed;
    });

    // Single-instance manual activation: reveal Media Card and Plasma Rim (when enabled)
    mediaCard.SetOnActivateInstance([&window, &renderer, &lightingConfig, &rustBridge, rustBridgeInitialized, &lyricsSessionAllowed, forcedCorner]() {
        lyricsSessionAllowed = true;
        if (lightingConfig.edgeLightingEnabled && !window.IsVisible())
        {
            window.Show();
            renderer.TriggerActivationAnimation(forcedCorner);
        }
        if (rustBridgeInitialized && lightingConfig.lyricsEnabled)
        {
            rustBridge.SetLyricsEnabled(true);
            rustBridge.UpdateLyricsOverlay();
        }
    });

    if (cliAodMode != lumn::settings::AODMode::None)
    {
        updateAODMode(cliAodMode);
    }

    // High-resolution timer setup
    LARGE_INTEGER frequency, startTime, currentTime;
    QueryPerformanceFrequency(&frequency);
    QueryPerformanceCounter(&startTime);

    // Trigger initial activation reveal animation right as render loop begins (only if Edge Lighting is visible)
    if (startEdgeVisible)
    {
        renderer.TriggerActivationAnimation(forcedCorner);
    }

    // Animation & message loop
    logFile << "[Halo] Entering animation loop. IsRunning=" << window.IsRunning() << " testExitAfter=" << testExitAfter << std::endl;

    uint32_t frameCount = 0;
    double lastElapsedSeconds = 0.0;
    double accumulatedAnimTime = 0.0;
    int32_t lastLoggedLyricsStatus = -1;
    uint64_t lastLoggedLyricsGen = 0;
    int32_t lastLoggedLineIdx = -1;
    bool logLyricsTicks = (wcsstr(GetCommandLineW(), L"--lyrics-diag") != nullptr);

    bool appRunning = true;
    while (appRunning)
    {
        if (!window.ProcessMessages())
        {
            logFile << "[Halo] ProcessMessages returned false (WM_QUIT), exiting loop." << std::endl;
            appRunning = false;
            break;
        }

        // Pump media card and AOD window messages
        mediaCard.ProcessMessages();
        aodWindow.ProcessMessages();

        QueryPerformanceCounter(&currentTime);
        double elapsedSeconds = static_cast<double>(currentTime.QuadPart - startTime.QuadPart) / frequency.QuadPart;
        float timeSec = static_cast<float>(elapsedSeconds);

        double dt = (lastElapsedSeconds > 0.0) ? std::clamp(elapsedSeconds - lastElapsedSeconds, 0.0, 0.10) : 0.016;
        lastElapsedSeconds = elapsedSeconds;

        // Optional automated timeout exit
        if (testExitAfter > 0.0f && timeSec >= testExitAfter)
        {
            logFile << "[Halo] testExitAfter reached (" << timeSec << "s >= " << testExitAfter << "s). Exiting cleanly." << std::endl;
            break;
        }

        // Low-power background wait when visual surfaces and lyrics are disabled
        const bool lyricsActive = rustBridgeInitialized && lightingConfig.lyricsEnabled && lyricsSessionAllowed;
        const bool studioOpen = lightingStudio.IsVisible();
        const bool hasVisibleUI = window.IsVisible() || mediaCard.IsVisible() || studioOpen || aodWindow.IsActive() || lyricsActive;
        window.SetEscapeHotkeyActive(hasVisibleUI);
        if (!hasVisibleUI)
        {
            MsgWaitForMultipleObjectsEx(0, nullptr, 50, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            continue;
        }

        // Query current media session track and target palette with generation tracking
        auto trackInfo = mediaWatcher->GetCurrentTrackInfo();

        if (studioOpen)
        {
            lightingStudio.SetArtworkPalette(trackInfo.palette);
            lumn::ui::LyricsPanelState panelState;
            panelState.hasTrack = !trackInfo.title.empty() || !trackInfo.sourceApp.empty();
            panelState.trackGeneration = trackInfo.generation;
            panelState.title = trackInfo.title;
            panelState.artist = trackInfo.artist;
            panelState.artworkRGBA = trackInfo.cardArtworkRGBA;
            panelState.artworkWidth = trackInfo.cardArtworkWidth;
            panelState.artworkHeight = trackInfo.cardArtworkHeight;
            if (rustBridgeInitialized)
            {
                HaloLyricsState panelLyrics{};
                if (rustBridge.GetLyricsState(panelLyrics))
                {
                    std::string provUtf8, lineTxt, wordTxt;
                    rustBridge.CopyLyricsDiagnosticsUtf8(provUtf8, lineTxt, wordTxt);
                    panelState.lyricsStatus = panelLyrics.lyrics_status;
                    panelState.syncQuality = panelLyrics.sync_quality;
                    panelState.cacheHit = (panelLyrics.cache_hit != 0);
                    panelState.offlineMode = (panelLyrics.offline_mode != 0);
                    panelState.providerLabel = FormatLyricsProviderLabel(panelState.hasTrack, panelLyrics, provUtf8);
                    std::vector<HaloProviderEntry> roster;
                    bool isAuto = true;
                    if (rustBridge.GetProviderRoster(roster, isAuto))
                    {
                        panelState.isAutoProvider = isAuto;
                        panelState.providers.reserve(roster.size());
                        for (const auto& entry : roster)
                        {
                            const char* idPtr = reinterpret_cast<const char*>(entry.provider_id);
                            std::string pid(idPtr, strnlen(idPtr, sizeof(entry.provider_id)));
                            panelState.providers.push_back(lumn::ui::LyricsProviderOption{
                                pid,
                                FriendlyProviderName(pid),
                                entry.availability,
                                entry.sync_quality,
                                entry.is_active != 0,
                                entry.is_preferred != 0
                            });
                        }
                    }
                }
            }
            else
            {
                panelState.providerLabel = L"Lyrics engine offline";
            }
            lightingStudio.SetLyricsPanelState(panelState);
        }

        // Playback-aware animation freezing: advance continuous wave time only while actively playing
        float speedMultiplier = std::clamp(lightingConfig.animationSpeed, 0.2f, 3.0f);
        if (trackInfo.isPlaying)
        {
            accumulatedAnimTime += dt * speedMultiplier;
        }
        float animTime = static_cast<float>(accumulatedAnimTime);

        const float blendSlider = std::clamp(lightingConfig.edgeBlend, 0.0f, 1.0f);
        // Upload palette to renderer (Artwork, Mixed, or Solid)
        if (lightingConfig.colorSource == lumn::settings::ColorSourceMode::Solid)
        {
            // Solid mode: uniform single color across the entire perimeter (no blending with other colors)
            renderer.SetTargetPalette(
                lightingConfig.solidColor,
                lightingConfig.solidColor,
                lightingConfig.solidColor,
                lightingConfig.solidColor,
                blendSlider,
                0
            );
        }
        else if (lightingConfig.colorSource == lumn::settings::ColorSourceMode::Mixed)
        {
            // Mixed mode: smooth interpolation between Color 2 -> Color 1 -> Color 3
            float deep[4] = {
                lightingConfig.color2[0] * 0.35f,
                lightingConfig.color2[1] * 0.35f,
                lightingConfig.color2[2] * 0.35f,
                1.0f
            };
            renderer.SetTargetPalette(
                lightingConfig.color1,
                deep,
                lightingConfig.color2,
                lightingConfig.color3,
                blendSlider,
                0
            );
        }
        else
        {
            // Map 0.50 -> extracted artwork balance while letting 0.0/1.0 sweep the full range.
            const float artBal = std::clamp(trackInfo.palette.balance, 0.0f, 1.0f);
            const float effectiveBalance = (blendSlider <= 0.5f)
                ? (artBal * (blendSlider * 2.0f))
                : (artBal + (1.0f - artBal) * ((blendSlider - 0.5f) * 2.0f));
            renderer.SetTargetPalette(
                trackInfo.palette.hot,
                trackInfo.palette.deep,
                trackInfo.palette.color2,
                trackInfo.palette.color3,
                effectiveBalance,
                trackInfo.generation
            );
        }

        // Audio clock synchronizes phase (preserves phase across speed changes and freezes when paused)
        lumn::audio::AudioRenderState audioState = clock->Tick(elapsedSeconds, trackInfo.isPlaying, speedMultiplier);

        // Render pass-through rim lighting overlay ONLY if window is visible
        if (window.IsVisible())
        {
            renderer.Render(animTime, audioState.phase, audioState.bloom, audioState.energy, audioState.beatPulse);
        }

        // Render interactive floating media card ONLY if media card is visible
        if (mediaCard.IsVisible())
        {
            mediaCard.Render(timeSec);
        }

        // Synchronize native Rust Classic V0.1 overlay & WASAPI beat snapshot only while lyrics are active
        if (lyricsActive)
        {
            rustBridge.SubmitAudioBeat(audioState);
            rustBridge.UpdateLyricsOverlay();
            // Avoid tight CPU spinning when neither Edge Plasma (D3D VSync) nor Media Card is rendering
            if (!window.IsVisible() && !mediaCard.IsVisible())
            {
                MsgWaitForMultipleObjectsEx(0, nullptr, 16, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
        }

        // Keep Edge Lighting above Media Card/fullscreen lyrics, and keep Halo Studio above fullscreen lyrics when open
        lumn::platform::MaintainOverlayTopmostOrder(mediaCard.GetHandle(), window.GetHandle(), lightingStudio.GetHandle());

        // Phase 2B headless diagnostic trace (logs transitions or `--lyrics-diag` active lines).
        if (rustBridgeInitialized)
        {
            HaloLyricsState lstate{};
            if (rustBridge.GetLyricsState(lstate))
            {
                bool transition = (lstate.track_generation != lastLoggedLyricsGen) ||
                                  (lstate.lyrics_status != lastLoggedLyricsStatus);
                bool lineChanged = logLyricsTicks &&
                                   (lstate.lyrics_status == HALO_LYRICS_READY) &&
                                   (lstate.primary_line_index != lastLoggedLineIdx);
                if (transition || lineChanged)
                {
                    lastLoggedLyricsGen = lstate.track_generation;
                    lastLoggedLyricsStatus = lstate.lyrics_status;
                    lastLoggedLineIdx = lstate.primary_line_index;
                    std::string prov, lineTxt, wordTxt;
                    rustBridge.CopyLyricsDiagnosticsUtf8(prov, lineTxt, wordTxt);
                    logFile << "[Halo][Lyrics][Gen " << lstate.track_generation
                            << "] status=" << lstate.lyrics_status
                            << " quality=" << lstate.sync_quality
                            << " provider=" << (prov.empty() ? "-" : prov)
                            << " conf=" << lstate.match_confidence
                            << " cache=" << static_cast<int>(lstate.cache_hit)
                            << " posMs=" << lstate.estimated_position_ms
                            << " line=" << lstate.primary_line_index
                            << " lines=" << lstate.line_count;
                    if (!lineTxt.empty()) logFile << " text=\"" << lineTxt << "\"";
                    if (!wordTxt.empty()) logFile << " word=\"" << wordTxt << "\"";
                    logFile << "\n";
                }
            }
        }

        frameCount++;
    }

    logFile << "[Halo] Exited animation loop after " << frameCount << " frames. Shutting down." << std::endl;
    logFile.close();

    aodWindow.Shutdown();
    lightingStudio.Shutdown();
    mediaCard.Shutdown();
    mediaWatcher->Stop();
    rustBridge.Shutdown();
    wasapi.Stop();
    renderer.Shutdown();
    window.Shutdown();

    if (hSingleInstanceMutex)
    {
        ReleaseMutex(hSingleInstanceMutex);
        CloseHandle(hSingleInstanceMutex);
    }

    return 0;
}
