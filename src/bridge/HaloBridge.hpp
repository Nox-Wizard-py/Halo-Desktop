#pragma once

#ifndef NOMINMAX
#define NOMINMAX
#endif
#ifndef WIN32_LEAN_AND_MEAN
#define WIN32_LEAN_AND_MEAN
#endif

#include <windows.h>
#include <atomic>
#include <chrono>
#include <cstdint>
#include <mutex>
#include <string>

#include "halo_bridge.h"

namespace lumn::media
{
struct MediaTrackInfo;
}

namespace lumn::audio
{
struct AudioRenderState;
}

namespace lumn::bridge
{

// Lightweight playback state payload for C++ -> Rust snapshot submission.
// Deliberately excludes heavy pixel buffers (such as 256x256 RGBA album artwork).
struct PlaybackSnapshotInput
{
    std::wstring sourceApp;
    std::wstring title;
    std::wstring artist;
    std::wstring album;
    bool isPlaying = false;
    bool hasSession = false;
    bool canSeek = false;
    uint64_t trackGeneration = 0;
    int64_t position100ns = 0;
    int64_t duration100ns = 0;
    double playbackRate = 1.0;
    std::chrono::steady_clock::time_point lastUpdatedTime = std::chrono::steady_clock::now();
};

// Thread-safe C++20 wrapper around the versioned `halo-bridge` Rust C ABI.
class HaloBridge
{
public:
    HaloBridge() = default;
    ~HaloBridge();

    HaloBridge(const HaloBridge&) = delete;
    HaloBridge& operator=(const HaloBridge&) = delete;

    static uint32_t QueryAbiVersion() noexcept;
    static uint64_t QueryMonotonicNowNs() noexcept;

    bool Initialize() noexcept;
    void Shutdown() noexcept;
    bool IsInitialized() const noexcept;

    // Converts wide strings into reusable UTF-8 scratch buffers and submits synchronously to Rust.
    // Pass `explicitSeq == 0` to auto-assign the next monotonic snapshot sequence number.
    HaloBridgeStatus SubmitSnapshot(const PlaybackSnapshotInput& input,
                                    uint32_t eventFlags,
                                    uint64_t explicitSeq = 0) noexcept;

    HaloBridgeStatus SubmitTrackInfo(const media::MediaTrackInfo& track,
                                     uint32_t eventFlags,
                                     uint64_t explicitSeq = 0) noexcept;

    // Low-level escape hatch primarily for ABI/boundary verification tests.
    HaloBridgeStatus SubmitRawSnapshot(const HaloPlaybackSnapshot& rawSnapshot) noexcept;

    bool GetDiagnostics(HaloBridgeDiagnostics& outDiag) const noexcept;
    bool CopyMetadataUtf8(std::string& outSession,
                          std::string& outTitle,
                          std::string& outArtist,
                          std::string& outAlbum) const noexcept;

    bool GetLyricsState(HaloLyricsState& outState, uint64_t nowMonotonicNs = 0) const noexcept;
    bool CopyLyricsDiagnosticsUtf8(std::string& outProvider,
                                   std::string& outActiveLine,
                                   std::string& outActiveWord,
                                   uint64_t nowMonotonicNs = 0) const noexcept;
    bool SetLyricsOffsetMs(int64_t offsetMs) noexcept;
    bool SetOfflineMode(bool offline) noexcept;
    bool SetLyricsEnabled(bool enabled) noexcept;
    bool SetLyricsStyle(int32_t styleKind) noexcept;
    bool SetClassicEnhanced(bool enabled) noexcept;
    bool UpdateLyricsOverlay(uint64_t nowMonotonicNs = 0) noexcept;
    bool IsLyricsOverlayVisible() const noexcept;
    bool SubmitAudioBeat(const audio::AudioRenderState& audioState) noexcept;
    bool GetOverlayDiagnostics(HaloOverlayDiagnostics& outDiag) const noexcept;
    bool SetForcedLyricsFallback(bool forceFallback) noexcept;
    bool InjectOverlayFault(HaloOverlayFault faultKind) noexcept;
    HaloBridgeStatus SubmitTrackArtwork(uint64_t trackGeneration,
                                        uint32_t sourceWidth,
                                        uint32_t sourceHeight,
                                        uint32_t decodedWidth,
                                        uint32_t decodedHeight,
                                        uint32_t pixelFormat,
                                        const float (&hotRgba)[4],
                                        const float (&deepRgba)[4],
                                        const uint8_t* pixelsPtr,
                                        size_t pixelsLen) noexcept;
    bool GetSpectrumDiagnostics(HaloSpectrumDiagnostics& outDiag) const noexcept;
    bool SetSpectrumDiagnosticSurface(bool enabled) noexcept;
    bool SetMirageDiagnosticMode(int32_t styleId, bool classicEnhanced = false) noexcept;
    bool GetMirageDiagnostics(HaloMirageDiagnostics& outDiag) const noexcept;
    bool GetProviderRoster(std::vector<HaloProviderEntry>& outEntries, bool& outIsAuto) const noexcept;
    bool SetPreferredProvider(const std::string& providerId) noexcept;
    bool ProbeLyricsProviders() noexcept;
    bool SetCoverArtBackdrop(bool enabled) noexcept;
    HaloBridgeStatus SubmitSyntheticLyrics(uint64_t trackGeneration,
                                           HaloLyricsFormatKind formatKind,
                                           const std::string& providerId,
                                           const std::string& payloadUtf8) noexcept;

    uint64_t GetNextSequencePreview() const noexcept
    {
        return m_nextSeq.load(std::memory_order_relaxed) + 1;
    }

private:
    static uint64_t ToMonotonicNs(std::chrono::steady_clock::time_point tp) noexcept;
    static bool WideToUtf8Reusable(const std::wstring& src, std::string& dst) noexcept;

    mutable std::mutex m_submitMutex;
    std::atomic<uint64_t> m_nextSeq{ 0 };
    bool m_ownsLifecycle = false;

    // Pre-reserved reusable UTF-8 buffers avoid per-update heap allocations across the FFI boundary.
    std::string m_sessionUtf8;
    std::string m_titleUtf8;
    std::string m_artistUtf8;
    std::string m_albumUtf8;
};

} // namespace lumn::bridge
