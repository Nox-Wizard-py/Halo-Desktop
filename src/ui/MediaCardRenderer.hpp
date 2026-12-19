#pragma once

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <windows.h>
#include <wrl/client.h>
#include <d3d11.h>
#include <dxgi1_3.h>
#include <dcomp.h>
#include <d2d1_1.h>
#include <dwrite.h>
#include <string>
#include <memory>

#include "../media/MediaSessionWatcher.hpp"
#include "../render/BackdropSampler.hpp"
#include "../settings/LightingSettings.hpp"

namespace lumn::ui
{

struct LiquidGlassConstants
{
    float cardSize[2];          // Physical card dimensions (width, height)
    float margin[2];            // Backdrop sampling margin (e.g. 24.0, 24.0)
    float cornerRadii[4];       // (topLeft, topRight, bottomRight, bottomLeft)
    float refractionHeight;     // Refraction rim thickness in pixels (~22.0 px)
    float refractionAmount;     // Lens displacement magnitude (~ -22.0 px, inward bend)
    float depthEffect;          // Spherical depth contribution (0.0 to 1.0)
    float chromaticAberration;  // Corner chromatic dispersion intensity (~0.40)
    float highlightAngle;       // Specular light direction angle in radians (45 deg)
    float highlightFalloff;     // Specular sharpness exponent (~1.50)
    float vibrancy;             // Backdrop saturation boost (~2.50x)
    float specularStrength;     // Specular highlight opacity (~0.50)
    float highlightColor[4];    // Directional rim light color
    float tintColor[4];         // Base glass body tint (e.g. 0.06, 0.06, 0.10, 0.10)
    float hotColor[4];          // Dynamic hot accent color from OKLab artwork palette
    float deepColor[4];         // Dynamic deep color from OKLab artwork palette
    float frostAmount;          // Frosted blur diffusion radius in pixels (~4.5f * CARD_SCALE)
    float frostOpacity;         // Soft frosted translucent substrate scatter (~0.14f)
    float padding[2];           // 16-byte alignment padding
};

struct GlassmorphismConstants
{
    float cardSize[2];          // Physical card dimensions (width, height)
    float margin[2];            // Backdrop sampling margin
    float cornerRadii[4];       // (topLeft, topRight, bottomRight, bottomLeft)
    float blurRadius;           // Diffusion blur radius in physical pixels (~36.0 px * CARD_SCALE)
    float tintOpacity;          // Neutral dark charcoal surface tint opacity (~0.60)
    float borderOpacity;        // Subtle boundary stroke opacity (~0.22)
    float highlightStrength;    // Broad surface highlight intensity (~0.04)
    float tintColor[4];         // Base dark charcoal surface tint (0.108, 0.110, 0.122, 1.0)
    float padding[4];           // 16-byte alignment padding
};

// Phase REA: Separable Gaussian Blur Constant Buffer (Glassmorphism only)
struct GaussianBlurConstants
{
    float blurDir[2];           // Direction in UV units: (1.0/targetW, 0.0) or (0.0, 1.0/targetH)
    float tapCount;             // Number of bilinear tap pairs (e.g. 8.0)
    float centerWeight;         // Center sample weight w0
    float taps[10][4];          // taps[i][0] = offset (pixels), taps[i][1] = weight, [2]=0, [3]=0
};

enum class CardInteractiveElement
{
    None,
    CardBody,
    Artwork,
    ProgressBar,
    PreviousButton,
    PlayPauseButton,
    NextButton,
    MinimizeButton
};

class MediaCardRenderer
{
public:
    static constexpr uint32_t BASE_CARD_WIDTH = 380;
    static constexpr uint32_t BASE_CARD_HEIGHT = 140;
    static constexpr float CARD_SCALE = 1.8f;
    static constexpr float MIN_CARD_SCALE = 1.0f;
    static constexpr float MAX_CARD_SCALE = 3.0f;
    static constexpr uint32_t CARD_WIDTH = static_cast<uint32_t>(BASE_CARD_WIDTH * CARD_SCALE);   // 684
    static constexpr uint32_t CARD_HEIGHT = static_cast<uint32_t>(BASE_CARD_HEIGHT * CARD_SCALE); // 252

    bool SetCardScale(float scale);
    float GetCardScale() const noexcept { return m_cardScale; }
    uint32_t GetCardWidth() const noexcept { return m_cardWidth; }
    uint32_t GetCardHeight() const noexcept { return m_cardHeight; }

    MediaCardRenderer();
    ~MediaCardRenderer();

    MediaCardRenderer(const MediaCardRenderer&) = delete;
    MediaCardRenderer& operator=(const MediaCardRenderer&) = delete;

    bool Initialize(HWND hWnd);
    void Shutdown();

    // Renders one frame with current track information, hover, scrub state, and effective play state
    void Render(const media::MediaTrackInfo& trackInfo,
                CardInteractiveElement hoveredElement,
                CardInteractiveElement pressedElement,
                bool isScrubbing,
                double scrubFraction,
                double currentTimeSec,
                bool effectiveIsPlaying);

    // Hit testing helper
    CardInteractiveElement HitTest(int x, int y, double& outProgressFraction) const;

    // Phase 4B.1: Liquid Glass Prototype Mode Toggle & Query
    void SetLiquidGlassEnabled(bool enabled) noexcept { m_useLiquidGlass = enabled; }
    bool IsLiquidGlassEnabled() const noexcept { return m_useLiquidGlass; }
    void ToggleLiquidGlass() noexcept { m_useLiquidGlass = !m_useLiquidGlass; }

    // Media Card Appearance System (Solid, Liquid Glass, Mix Custom)
    void SetCardMaterial(settings::CardMaterial material) noexcept { m_cardMaterial = material; }
    settings::CardMaterial GetCardMaterial() const noexcept { return m_cardMaterial; }

    void SetSolidColorMode(settings::SolidColorMode mode) noexcept { m_solidColorMode = mode; }
    settings::SolidColorMode GetSolidColorMode() const noexcept { return m_solidColorMode; }

    void SetGaussianDownsampleRatio(float ratio) noexcept { m_downsampleRatio = (ratio > 0.05f && ratio <= 1.0f) ? ratio : 0.5f; }
    float GetGaussianDownsampleRatio() const noexcept { return m_downsampleRatio; }

    void SetCustomColors(const float c1[4], const float c2[4], const float c3[4]) noexcept
    {
        for (int i = 0; i < 4; ++i)
        {
            m_customColor1[i] = c1[i];
            m_customColor2[i] = c2[i];
            m_customColor3[i] = c3[i];
        }
    }

    // Direct2D geometry and layout boundaries
    static D2D1_RECT_F GetProgressBarRect() noexcept { return D2D1::RectF(136.0f, 68.0f, 364.0f, 84.0f); }
    static D2D1_RECT_F GetPreviousButtonRect() noexcept { return D2D1::RectF(164.0f, 100.0f, 196.0f, 132.0f); }
    static D2D1_RECT_F GetPlayPauseButtonRect() noexcept { return D2D1::RectF(220.0f, 96.0f, 260.0f, 136.0f); }
    static D2D1_RECT_F GetNextButtonRect() noexcept { return D2D1::RectF(284.0f, 100.0f, 316.0f, 132.0f); }
    static D2D1_RECT_F GetMinimizeButtonRect() noexcept { return D2D1::RectF(350.0f, 12.0f, 368.0f, 30.0f); }

private:
    bool CreateDeviceAndSwapChain(HWND hWnd);
    bool CreateDirectComposition(HWND hWnd);
    bool CreateDirect2D();
    bool CreateTextFormats();
    bool CreateLiquidGlassResources();
    bool CreateGlassmorphismResources();
    bool EnsureGaussianIntermediateTextures(uint32_t targetWidth, uint32_t targetHeight);
    static void ComputeBilinearGaussianTaps(float sigma, float* outCenterWeight, float outTaps[10][4], int* outTapCount);

    void RenderLiquidGlassPass(const media::MediaTrackInfo& trackInfo, double currentTimeSec);
    void RenderGlassmorphismPass(double currentTimeSec);
    void RenderSolidPass(const media::MediaTrackInfo& trackInfo);
    void UpdateArtworkBitmap(const media::MediaTrackInfo& trackInfo);
    void UpdateDynamicPaletteBrushes(const media::MediaTrackInfo& trackInfo);
    void DrawPlaceholderArtwork(const D2D1_RECT_F& rect);
    void DrawVectorControls(const media::MediaTrackInfo& trackInfo,
                            CardInteractiveElement hoveredElement,
                            CardInteractiveElement pressedElement,
                            bool effectiveIsPlaying);
    void DrawMinimizeButton(CardInteractiveElement hoveredElement,
                            CardInteractiveElement pressedElement);

    HWND m_hWnd = nullptr;

    // D3D11 & DXGI Swapchain
    Microsoft::WRL::ComPtr<ID3D11Device> m_d3dDevice;
    Microsoft::WRL::ComPtr<ID3D11DeviceContext> m_d3dContext;
    Microsoft::WRL::ComPtr<IDXGISwapChain1> m_swapChain;

    // DirectComposition
    Microsoft::WRL::ComPtr<IDCompositionDevice> m_dcompDevice;
    Microsoft::WRL::ComPtr<IDCompositionTarget> m_dcompTarget;
    Microsoft::WRL::ComPtr<IDCompositionVisual> m_dcompVisual;

    // Direct2D 1.1 & DirectWrite
    Microsoft::WRL::ComPtr<ID2D1Factory1> m_d2dFactory;
    Microsoft::WRL::ComPtr<ID2D1Device> m_d2dDevice;
    Microsoft::WRL::ComPtr<ID2D1DeviceContext> m_d2dContext;
    Microsoft::WRL::ComPtr<ID2D1Bitmap1> m_d2dTargetBitmap;

    Microsoft::WRL::ComPtr<IDWriteFactory> m_dwriteFactory;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_titleFormat;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_artistFormat;
    Microsoft::WRL::ComPtr<IDWriteTextFormat> m_timeFormat;

    // Artwork cache
    Microsoft::WRL::ComPtr<ID2D1Bitmap> m_artworkBitmap;
    Microsoft::WRL::ComPtr<ID2D1BitmapBrush> m_artworkBitmapBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_artworkBackingBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_artworkBorderBrush;
    uint64_t m_artworkGeneration = 0;

    // Brushes
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_cardBgBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_cardBorderBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_textWhiteBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_textSecondaryBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_textMutedBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_progressBgBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_progressFillBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_btnHoverBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_btnPressedBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_btnIconBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_btnDisabledBrush;

    // Glass material brushes & resources
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> m_glassBaseBrush;
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> m_glassSheenBrush;
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> m_glassBevelBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_causticBrush;
    Microsoft::WRL::ComPtr<ID2D1RadialGradientBrush> m_artworkGlowBrush;
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> m_progressGradientBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_cardShadowBrush;
    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_outerBorderTintBrush;

    // Phase 4B.1: Liquid Glass D3D11 Shaders & Resources
    Microsoft::WRL::ComPtr<ID3D11VertexShader> m_liquidVS;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_liquidPS;
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_liquidConstantBuffer;
    Microsoft::WRL::ComPtr<ID3D11SamplerState> m_liquidSampler;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_renderTargetView;
    render::BackdropSampler m_backdropSampler;
    bool m_useLiquidGlass = true;
    float m_dpiScale = 1.0f;
    float m_cardScale = CARD_SCALE;
    uint32_t m_cardWidth = CARD_WIDTH;
    uint32_t m_cardHeight = CARD_HEIGHT;

    // Glassmorphism D3D11 Shaders & Resources (Phase REA: Separable Gaussian)
    Microsoft::WRL::ComPtr<ID3D11VertexShader> m_glassmorphismVS;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_glassmorphismPS;
    Microsoft::WRL::ComPtr<ID3D11PixelShader> m_gaussianBlurPS;
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_glassmorphismConstantBuffer;
    Microsoft::WRL::ComPtr<ID3D11Buffer> m_gaussianConstantBuffer;
    Microsoft::WRL::ComPtr<ID3D11SamplerState> m_glassmorphismSampler;

    // Separable Gaussian Blur intermediate downsampled targets (Glassmorphism only)
    float m_downsampleRatio = 0.5f;
    uint32_t m_downsampleWidth = 0;
    uint32_t m_downsampleHeight = 0;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_gaussianTexA;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_gaussianRTV_A;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_gaussianSRV_A;
    Microsoft::WRL::ComPtr<ID3D11Texture2D> m_gaussianTexB;
    Microsoft::WRL::ComPtr<ID3D11RenderTargetView> m_gaussianRTV_B;
    Microsoft::WRL::ComPtr<ID3D11ShaderResourceView> m_gaussianSRV_B;

    // Smoothed palette colors for fluid glass transitions
    float m_smoothedHot[4] = { 0.20f, 0.85f, 1.00f, 1.00f };
    float m_smoothedDeep[4] = { 0.55f, 0.10f, 0.95f, 1.00f };
    bool m_paletteInitialized = false;

    // Media Card Appearance System State
    settings::CardMaterial m_cardMaterial = settings::CardMaterial::LiquidGlass;
    settings::SolidColorMode m_solidColorMode = settings::SolidColorMode::DynamicArtwork;
    float m_customColor1[4] = { 0.12f, 0.22f, 0.35f, 1.0f };
    float m_customColor2[4] = { 0.18f, 0.12f, 0.28f, 1.0f };
    float m_customColor3[4] = { 0.08f, 0.18f, 0.24f, 1.0f };

    float m_currentSolidColor[4] = { 0.12f, 0.13f, 0.16f, 1.0f };
    bool m_solidColorInitialized = false;

    Microsoft::WRL::ComPtr<ID2D1SolidColorBrush> m_solidFillBrush;
    Microsoft::WRL::ComPtr<ID2D1LinearGradientBrush> m_solidGradientBrush;
};

} // namespace lumn::ui

