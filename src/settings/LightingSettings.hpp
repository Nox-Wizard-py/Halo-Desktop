#pragma once

#include <cstdint>
#include <string>
#include <windows.h>
#include <algorithm>
#include <cmath>

namespace lumn::settings
{

enum class ColorSourceMode : int
{
    Artwork = 0,
    Mixed   = 1,
    Solid   = 2
};

enum class AODMode : int
{
    None      = 0,
    Black     = 1,
    Wallpaper = 2
};

enum class CardMaterial : int
{
    LiquidGlass   = 0,
    Solid         = 1,
    Glassmorphism = 2 // Disabled / Coming Soon
};

enum class SolidColorMode : int
{
    DynamicArtwork = 0,
    MixCustom      = 1
};

enum class LyricsStyle : int
{
    Classic       = 0,
    Constellation = 1,
    // 2..=3 reserved for Fisheye, FisheyeVisual (Stage 4)
    Code          = 4,
    NativeDesign  = 5,
    NativeNotifs  = 6
};

inline bool IsImplementedLyricsStyle(int32_t rawStyle) noexcept
{
    return rawStyle == static_cast<int32_t>(LyricsStyle::Classic)
        || rawStyle == static_cast<int32_t>(LyricsStyle::Constellation)
        || rawStyle == static_cast<int32_t>(LyricsStyle::Code)
        || rawStyle == static_cast<int32_t>(LyricsStyle::NativeDesign)
        || rawStyle == static_cast<int32_t>(LyricsStyle::NativeNotifs);
}

inline LyricsStyle SanitizeLyricsStyle(int32_t rawStyle) noexcept
{
    return IsImplementedLyricsStyle(rawStyle)
        ? static_cast<LyricsStyle>(rawStyle)
        : LyricsStyle::Classic;
}

struct MediaCardConfig
{
    CardMaterial   material       = CardMaterial::LiquidGlass;
    SolidColorMode solidColorMode = SolidColorMode::DynamicArtwork;

    // Custom 3-colour palette for Solid Mix Custom mode (RGBA float [0.0, 1.0])
    // Elegant deep Material 3 tones with great contrast for white text
    float customColor1[4] = { 0.12f, 0.22f, 0.35f, 1.0f }; // Slate Navy
    float customColor2[4] = { 0.18f, 0.12f, 0.28f, 1.0f }; // Deep Indigo
    float customColor3[4] = { 0.08f, 0.18f, 0.24f, 1.0f }; // Midnight Teal
    float scale           = 1.8f; // [1.0, 3.0], default matches historical CARD_SCALE

    void ResetToDefaults()
    {
        material = CardMaterial::LiquidGlass;
        solidColorMode = SolidColorMode::DynamicArtwork;
        customColor1[0] = 0.12f; customColor1[1] = 0.22f; customColor1[2] = 0.35f; customColor1[3] = 1.0f;
        customColor2[0] = 0.18f; customColor2[1] = 0.12f; customColor2[2] = 0.28f; customColor2[3] = 1.0f;
        customColor3[0] = 0.08f; customColor3[1] = 0.18f; customColor3[2] = 0.24f; customColor3[3] = 1.0f;
        scale = 1.8f;
    }

    bool Load(HKEY hParent = nullptr)
    {
        HKEY hKey = nullptr;
        bool shouldClose = false;
        if (hParent)
        {
            if (RegOpenKeyExW(hParent, L"MediaCard", 0, KEY_READ, &hKey) == ERROR_SUCCESS)
            {
                shouldClose = true;
            }
        }
        if (!hKey)
        {
            if (RegOpenKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\MediaCard", 0, KEY_READ, &hKey) == ERROR_SUCCESS)
            {
                shouldClose = true;
            }
        }
        if (!hKey)
        {
            return false;
        }

        DWORD dwVal = 0;
        DWORD dwSize = sizeof(dwVal);
        DWORD dwType = 0;

        if (RegQueryValueExW(hKey, L"Material", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            if (dwVal == 1) material = CardMaterial::Solid;
            else if (dwVal == 2) material = CardMaterial::Glassmorphism;
            else material = CardMaterial::LiquidGlass;
        }

        dwSize = sizeof(dwVal);
        if (RegQueryValueExW(hKey, L"SolidColorMode", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            solidColorMode = (dwVal == 1) ? SolidColorMode::MixCustom : SolidColorMode::DynamicArtwork;
        }

        auto loadCol = [&](const wchar_t* name, float col[4]) {
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hKey, name, nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                col[0] = static_cast<float>((dwVal >> 16) & 0xFF) / 255.0f;
                col[1] = static_cast<float>((dwVal >> 8) & 0xFF) / 255.0f;
                col[2] = static_cast<float>(dwVal & 0xFF) / 255.0f;
                col[3] = 1.0f;
            }
        };

        loadCol(L"CustomColor1", customColor1);
        loadCol(L"CustomColor2", customColor2);
        loadCol(L"CustomColor3", customColor3);

        dwSize = sizeof(dwVal);
        if (RegQueryValueExW(hKey, L"Scale", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            if (dwVal >= 100 && dwVal <= 300)
            {
                scale = static_cast<float>(dwVal) / 100.0f;
            }
        }

        if (shouldClose && hKey) RegCloseKey(hKey);
        return true;
    }

    bool Save(HKEY hParent = nullptr) const
    {
        HKEY hKey = nullptr;
        bool shouldClose = false;
        if (hParent)
        {
            if (RegCreateKeyExW(hParent, L"MediaCard", 0, nullptr, 0, KEY_SET_VALUE, nullptr, &hKey, nullptr) == ERROR_SUCCESS)
            {
                shouldClose = true;
            }
        }
        if (!hKey)
        {
            if (RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\MediaCard", 0, nullptr, 0, KEY_SET_VALUE, nullptr, &hKey, nullptr) == ERROR_SUCCESS)
            {
                shouldClose = true;
            }
        }
        if (!hKey)
        {
            return false;
        }

        DWORD dwMat = static_cast<DWORD>(material);
        RegSetValueExW(hKey, L"Material", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwMat), sizeof(dwMat));

        DWORD dwMode = static_cast<DWORD>(solidColorMode);
        RegSetValueExW(hKey, L"SolidColorMode", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwMode), sizeof(dwMode));

        auto saveCol = [&](const wchar_t* name, const float col[4]) {
            uint32_t r = std::clamp(static_cast<int>(col[0] * 255.0f + 0.5f), 0, 255);
            uint32_t g = std::clamp(static_cast<int>(col[1] * 255.0f + 0.5f), 0, 255);
            uint32_t b = std::clamp(static_cast<int>(col[2] * 255.0f + 0.5f), 0, 255);
            DWORD packed = (r << 16) | (g << 8) | b;
            RegSetValueExW(hKey, name, 0, REG_DWORD, reinterpret_cast<const BYTE*>(&packed), sizeof(packed));
        };

        saveCol(L"CustomColor1", customColor1);
        saveCol(L"CustomColor2", customColor2);
        saveCol(L"CustomColor3", customColor3);

        DWORD dwScale = static_cast<DWORD>(std::clamp(scale * 100.0f + 0.5f, 100.0f, 300.0f));
        RegSetValueExW(hKey, L"Scale", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwScale), sizeof(dwScale));

        if (shouldClose && hKey) RegCloseKey(hKey);
        return true;
    }
};

struct LightingConfig
{
    ColorSourceMode colorSource = ColorSourceMode::Artwork;
    AODMode         aodMode     = AODMode::None;
    MediaCardConfig mediaCard;

    // Mixed mode: 3 independently configurable colors (RGBA float [0.0, 1.0])
    float color1[4] = { 0.00f, 0.82f, 1.00f, 1.00f }; // Color 1: Primary vibrant accent (Cyan #00D2FF)
    float color2[4] = { 0.62f, 0.00f, 1.00f, 1.00f }; // Color 2: Secondary contrasting accent (Purple #9E00FF)
    float color3[4] = { 1.00f, 0.00f, 0.50f, 1.00f }; // Color 3: Tertiary luminous highlight (Magenta/Pink #FF007F)

    // Solid mode: 1 independently configurable solid color (RGBA float [0.0, 1.0])
    float solidColor[4] = { 0.00f, 0.82f, 1.00f, 1.00f }; // Solid Color (Default Cyan #00D2FF)

    // Appearance multipliers
    float thickness      = 1.0f; // [0.2x, 3.0x], default 1.0
    float glowIntensity  = 1.0f; // [0.2x, 3.0x], default 1.0
    float animationSpeed = 1.0f; // [0.2x, 3.0x], default 1.0
    float edgeBlend      = 0.50f; // [0.0, 1.0], default 0.50 (Edge Lighting color gradient balance)

    // Master toggles and Lyrics Studio configuration
    bool        edgeLightingEnabled   = true;
    bool        lyricsEnabled         = true;
    LyricsStyle lyricsStyle           = LyricsStyle::Classic;
    bool        lyricsClassicEnhanced = false;
    bool        lyricsCoverArtBg      = false;
    int         lyricsOffsetMs        = 0; // [-60000, +60000], +ms advances lyrics earlier

    // Registry persistence: HKEY_CURRENT_USER\Software\HaloDesktop\Lighting
    bool Load()
    {
        HKEY hKey = nullptr;
        if (RegOpenKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\Lighting", 0, KEY_READ, &hKey) != ERROR_SUCCESS)
        {
            return false;
        }

        DWORD dwVal = 0;
        DWORD dwSize = sizeof(dwVal);
        DWORD dwType = 0;

        if (RegQueryValueExW(hKey, L"ColorSource", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            if (dwVal == 2)
            {
                colorSource = ColorSourceMode::Solid;
            }
            else if (dwVal == 1)
            {
                colorSource = ColorSourceMode::Mixed;
            }
            else
            {
                colorSource = ColorSourceMode::Artwork;
            }
        }

        dwSize = sizeof(dwVal);
        if (RegQueryValueExW(hKey, L"AODMode", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            if (dwVal == 1)
            {
                aodMode = AODMode::Black;
            }
            else if (dwVal == 2)
            {
                aodMode = AODMode::Wallpaper;
            }
            else
            {
                aodMode = AODMode::None;
            }
        }

        auto loadColor = [&](const wchar_t* name, float col[4]) {
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hKey, name, nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                col[0] = static_cast<float>((dwVal >> 16) & 0xFF) / 255.0f;
                col[1] = static_cast<float>((dwVal >> 8) & 0xFF) / 255.0f;
                col[2] = static_cast<float>(dwVal & 0xFF) / 255.0f;
                col[3] = 1.0f;
            }
        };

        loadColor(L"Color1", color1);
        loadColor(L"Color2", color2);
        loadColor(L"Color3", color3);
        loadColor(L"SolidColor", solidColor);

        auto loadFloatPercent = [&](const wchar_t* name, float& val) {
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hKey, name, nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                if (dwVal >= 20 && dwVal <= 300)
                {
                    val = static_cast<float>(dwVal) / 100.0f;
                }
            }
        };

        loadFloatPercent(L"Thickness", thickness);
        loadFloatPercent(L"GlowIntensity", glowIntensity);
        loadFloatPercent(L"AnimationSpeed", animationSpeed);

        dwSize = sizeof(dwVal);
        if (RegQueryValueExW(hKey, L"EdgeBlend", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            if (dwVal <= 100)
            {
                edgeBlend = static_cast<float>(dwVal) / 100.0f;
            }
        }

        dwSize = sizeof(dwVal);
        if (RegQueryValueExW(hKey, L"EdgeLightingEnabled", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
        {
            edgeLightingEnabled = (dwVal != 0);
        }

        mediaCard.Load(hKey);

        RegCloseKey(hKey);

        HKEY hLyricsKey = nullptr;
        if (RegOpenKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\Lyrics", 0, KEY_READ, &hLyricsKey) == ERROR_SUCCESS)
        {
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hLyricsKey, L"LyricsEnabled", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                lyricsEnabled = (dwVal != 0);
            }
            bool styleWasImplemented = true;
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hLyricsKey, L"LyricsStyle", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                const int32_t rawStyle = static_cast<int32_t>(dwVal);
                styleWasImplemented = IsImplementedLyricsStyle(rawStyle);
                lyricsStyle = SanitizeLyricsStyle(rawStyle);
                if (!styleWasImplemented)
                {
                    lyricsClassicEnhanced = false;
                }
            }
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hLyricsKey, L"LyricsClassicEnhanced", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                lyricsClassicEnhanced = styleWasImplemented && (lyricsStyle == LyricsStyle::Classic) && (dwVal != 0);
            }
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hLyricsKey, L"LyricsCoverArtBg", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                lyricsCoverArtBg = (dwVal != 0);
            }
            dwSize = sizeof(dwVal);
            if (RegQueryValueExW(hLyricsKey, L"LyricsOffsetMs", nullptr, &dwType, reinterpret_cast<LPBYTE>(&dwVal), &dwSize) == ERROR_SUCCESS)
            {
                int32_t signedOffset = static_cast<int32_t>(dwVal);
                lyricsOffsetMs = std::clamp(signedOffset, -60000, 60000);
            }
            RegCloseKey(hLyricsKey);
        }

        return true;
    }

    bool Save() const
    {
        HKEY hKey = nullptr;
        if (RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\Lighting", 0, nullptr, 0, KEY_SET_VALUE, nullptr, &hKey, nullptr) != ERROR_SUCCESS)
        {
            return false;
        }

        DWORD dwVal = static_cast<DWORD>(colorSource);
        RegSetValueExW(hKey, L"ColorSource", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwVal), sizeof(dwVal));

        DWORD dwAod = static_cast<DWORD>(aodMode);
        RegSetValueExW(hKey, L"AODMode", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwAod), sizeof(dwAod));

        auto saveColor = [&](const wchar_t* name, const float col[4]) {
            uint32_t r = std::clamp(static_cast<int>(col[0] * 255.0f + 0.5f), 0, 255);
            uint32_t g = std::clamp(static_cast<int>(col[1] * 255.0f + 0.5f), 0, 255);
            uint32_t b = std::clamp(static_cast<int>(col[2] * 255.0f + 0.5f), 0, 255);
            DWORD packed = (r << 16) | (g << 8) | b;
            RegSetValueExW(hKey, name, 0, REG_DWORD, reinterpret_cast<const BYTE*>(&packed), sizeof(packed));
        };

        saveColor(L"Color1", color1);
        saveColor(L"Color2", color2);
        saveColor(L"Color3", color3);
        saveColor(L"SolidColor", solidColor);

        auto saveFloatPercent = [&](const wchar_t* name, float val) {
            DWORD percent = static_cast<DWORD>(std::clamp(val * 100.0f + 0.5f, 20.0f, 300.0f));
            RegSetValueExW(hKey, name, 0, REG_DWORD, reinterpret_cast<const BYTE*>(&percent), sizeof(percent));
        };

        saveFloatPercent(L"Thickness", thickness);
        saveFloatPercent(L"GlowIntensity", glowIntensity);
        saveFloatPercent(L"AnimationSpeed", animationSpeed);

        DWORD dwBlend = static_cast<DWORD>(std::clamp(edgeBlend * 100.0f + 0.5f, 0.0f, 100.0f));
        RegSetValueExW(hKey, L"EdgeBlend", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwBlend), sizeof(dwBlend));

        DWORD dwEdge = edgeLightingEnabled ? 1u : 0u;
        RegSetValueExW(hKey, L"EdgeLightingEnabled", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwEdge), sizeof(dwEdge));

        mediaCard.Save(hKey);

        RegCloseKey(hKey);

        HKEY hLyricsKey = nullptr;
        if (RegCreateKeyExW(HKEY_CURRENT_USER, L"Software\\HaloDesktop\\Lyrics", 0, nullptr, 0, KEY_SET_VALUE, nullptr, &hLyricsKey, nullptr) == ERROR_SUCCESS)
        {
            DWORD dwLyrics = lyricsEnabled ? 1u : 0u;
            RegSetValueExW(hLyricsKey, L"LyricsEnabled", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwLyrics), sizeof(dwLyrics));

            LyricsStyle persistedStyle = SanitizeLyricsStyle(static_cast<int32_t>(lyricsStyle));
            DWORD dwStyle = static_cast<DWORD>(persistedStyle);
            RegSetValueExW(hLyricsKey, L"LyricsStyle", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwStyle), sizeof(dwStyle));

            DWORD dwEnhanced = (persistedStyle == LyricsStyle::Classic && lyricsClassicEnhanced) ? 1u : 0u;
            RegSetValueExW(hLyricsKey, L"LyricsClassicEnhanced", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwEnhanced), sizeof(dwEnhanced));

            DWORD dwCoverBg = lyricsCoverArtBg ? 1u : 0u;
            RegSetValueExW(hLyricsKey, L"LyricsCoverArtBg", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwCoverBg), sizeof(dwCoverBg));

            DWORD dwOffset = static_cast<DWORD>(static_cast<int32_t>(std::clamp(lyricsOffsetMs, -60000, 60000)));
            RegSetValueExW(hLyricsKey, L"LyricsOffsetMs", 0, REG_DWORD, reinterpret_cast<const BYTE*>(&dwOffset), sizeof(dwOffset));

            RegCloseKey(hLyricsKey);
        }

        return true;
    }
};

} // namespace lumn::settings

