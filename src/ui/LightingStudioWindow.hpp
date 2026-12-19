#pragma once

#include <windows.h>
#include <d2d1.h>
#include <dwrite.h>
#include <wrl/client.h>
#include <cstdint>
#include <functional>
#include <string>
#include <vector>
#include "../settings/LightingSettings.hpp"
#include "../media/ColorExtractor.hpp"

namespace lumn::ui
{

struct LyricsProviderOption
{
    std::string  id;
    std::wstring name;
    int32_t      availability = 0; // HALO_PROVIDER_*
    int32_t      syncQuality  = 0; // HALO_SYNC_*
    bool         isActive     = false;
    bool         isPreferred  = false;
};

struct LyricsPanelState
{
    bool         hasTrack        = false;
    uint64_t     trackGeneration = 0;
    std::wstring title;
    std::wstring artist;
    std::wstring providerLabel; // Live Resonance status + sync quality + provider (never hardcoded)
    int32_t      lyricsStatus    = 0; // HALO_LYRICS_*
    int32_t      syncQuality     = 0; // HALO_SYNC_*
    bool         cacheHit        = false;
    bool         offlineMode     = false;
    bool         isAutoProvider  = true;
    std::vector<LyricsProviderOption> providers;
    std::vector<uint8_t> artworkRGBA;
    uint32_t     artworkWidth    = 0;
    uint32_t     artworkHeight   = 0;
};

class LightingStudioWindow
{
public:
    using OnChangedCallback = std::function<void()>;

    LightingStudioWindow();
    ~LightingStudioWindow();

    LightingStudioWindow(const LightingStudioWindow&) = delete;
    LightingStudioWindow& operator=(const LightingStudioWindow&) = delete;

    bool Initialize(HINSTANCE hInstance, settings::LightingConfig* config, OnChangedCallback onChanged);
    void Shutdown();

    void Show();
    void Hide();
    bool IsVisible() const;

    void SetArtworkPalette(const media::RimPalette& palette);
    void SetLyricsPanelState(const LyricsPanelState& state);
    void SetActiveSection(int section);
    void SetOnLyricsToggled(std::function<void(bool)> cb) { m_onLyricsToggled = std::move(cb); }
    void SetOnEdgeLightingToggled(std::function<void(bool)> cb) { m_onEdgeLightingToggled = std::move(cb); }
    void SetOnLyricsOffsetChanged(std::function<void(int)> cb) { m_onLyricsOffsetChanged = std::move(cb); }
    void SetOnLyricsStyleChanged(std::function<void(settings::LyricsStyle, bool)> cb) { m_onLyricsStyleChanged = std::move(cb); }
    void SetOnProviderSelected(std::function<void(const std::string&)> cb) { m_onProviderSelected = std::move(cb); }
    void SetOnProviderMenuOpened(std::function<void()> cb) { m_onProviderMenuOpened = std::move(cb); }
    void SetOnCoverArtBgToggled(std::function<void(bool)> cb) { m_onCoverArtBgToggled = std::move(cb); }

    // Helpers exposed cleanly for automated verification tests
    void AdjustLyricsOffsetMs(int deltaMs);
    void ResetLyricsOffsetMs();
    void ToggleLyricsEnabled();
    void ToggleEdgeLightingEnabled();
    void SelectLyricsMode(settings::LyricsStyle style, bool classicEnhanced = false);

    HWND GetHandle() const noexcept { return m_hWnd; }

private:
    static LRESULT CALLBACK WindowProc(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);
    LRESULT HandleMessage(HWND hWnd, UINT uMsg, WPARAM wParam, LPARAM lParam);

    bool CreateDeviceResources();
    void DiscardDeviceResources();
    void Render();

    void RenderLyricsSection();
    void RenderPlasmaSection();
    void RenderMediaCardSection();
    void RenderColorPickerPopup();
    void RenderToggleSwitch(float x, float y, bool enabled);
    void UpdateLyricsArtworkBitmap();

    float* GetActiveColorPtr() const;
    const wchar_t* GetActiveColorTitle() const;
    bool HandleColorPickerClick(float lx, float y);
    bool IsColorPickerHandCursor(float lx, float y) const;

    bool HandleLeftColumnClick(float x, float y);
    bool HandleRightColumnClick(float lx, float y);
    bool IsLeftColumnHandCursor(float x, float y) const;
    bool IsRightColumnHandCursor(float lx, float y) const;

    void GenerateWheelBitmap(float brightness);
    void UpdateColorFromWheel(float mouseX, float mouseY);
    void UpdateBrightnessFromSlider(float mouseX);
    void UpdateAppearanceSlider(int sliderIndex, float mouseX);
    void UpdateBlendSlider(float mouseX);
    void UpdateCardScaleSlider(float mouseX);
    void SelectColorSlot(int index);
    void SelectCardColorSlot(int index);
    void ResetDefaults();
    void ResetMediaCardDefaults();
    void NotifyChanged();
    void ScreenPixelToDip(HWND hWnd, LPARAM lParam, float& outX, float& outY) const;

    HINSTANCE m_hInstance = nullptr;
    HWND m_hWnd = nullptr;
    settings::LightingConfig* m_config = nullptr;
    OnChangedCallback m_onChanged;
    std::function<void(bool)> m_onLyricsToggled;
    std::function<void(bool)> m_onEdgeLightingToggled;
    std::function<void(int)> m_onLyricsOffsetChanged;
    std::function<void(settings::LyricsStyle, bool)> m_onLyricsStyleChanged;
    std::function<void(const std::string&)> m_onProviderSelected;
    std::function<void()> m_onProviderMenuOpened;
    std::function<void(bool)> m_onCoverArtBgToggled;
    media::RimPalette m_artworkPalette;
    LyricsPanelState m_lyricsState;
    uint64_t m_uploadedArtworkGen = 0;
    bool m_providerMenuOpen = false;
    int m_hoveredProviderIdx = -1;

    // Active Section: 0 = Plasma Lighting, 1 = Media Card Appearance
    int m_currentSection = 0;
    // Active Media Card color slot: 0 = Custom Color 1, 1 = Custom Color 2, 2 = Custom Color 3
    int m_cardActiveSlot = 0;
    bool m_colorPickerOpen = false;

    // Direct2D & DirectWrite COM resources
    Microsoft::WRL::ComPtr<ID2D1Factory> m_d2dFactory;
    Microsoft::WRL::ComPtr<ID2D1HwndRenderTarget> m_renderTarget;
    Microsoft::WRL::ComPtr<IDWriteFactory> m_dwriteFactory;

    // Typography
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfHeader;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfSubheader;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfLabel;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfLabelCenter;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfSmall;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfSmallCenter;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfMono;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfTrackTitle;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_tfTrackMeta;

    // Solid color brush
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_brushSolid;

    // Design-time DIP dimensions (Two-column unified Studio: Left=Lyrics 440, Right=Lighting 440)
    static constexpr float COLUMN_WIDTH  = 440.0f;
    static constexpr float RIGHT_COL_X   = 440.0f;
    static constexpr float DESIGN_WIDTH  = 880.0f;
    static constexpr float DESIGN_HEIGHT = 640.0f;

    // Interactive Color Wheel Bitmap
    static constexpr uint32_t WHEEL_SIZE = 136;
    static constexpr float WHEEL_RADIUS = 60.0f;
    static constexpr float WHEEL_CENTER_X = 220.0f;
    static constexpr float WHEEL_CENTER_Y = 268.0f;

    static constexpr float POPUP_LEFT   = 70.0f;
    static constexpr float POPUP_TOP    = 148.0f;
    static constexpr float POPUP_RIGHT  = 370.0f;
    static constexpr float POPUP_BOTTOM = 414.0f;
    static constexpr float POPUP_BRI_Y  = 344.0f;

    Microsoft::WRL::ComPtr<ID2D1Bitmap> m_wheelBitmap;
    Microsoft::WRL::ComPtr<ID2D1Bitmap> m_lyricsArtworkBitmap;
    std::vector<uint32_t> m_wheelPixels;
    float m_lastWheelBrightness = -1.0f;

    // Active color slot being edited: 0 (Color 1), 1 (Color 2), 2 (Color 3)
    int m_activeSlot = 0;

    enum class DragState
    {
        None,
        Window,
        ColorWheel,
        BrightnessSlider,
        ThicknessSlider,
        GlowSlider,
        SpeedSlider,
        BlendSlider,
        CardScaleSlider
    } m_dragState = DragState::None;

    POINT m_dragOffset = { 0, 0 };
};

} // namespace lumn::ui
