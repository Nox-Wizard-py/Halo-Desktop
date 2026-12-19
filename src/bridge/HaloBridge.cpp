#include "HaloBridge.hpp"
#include "../audio/MusicSyncClock.hpp"
#include "../media/MediaSessionWatcher.hpp"

#include <algorithm>
#include <cmath>
#include <exception>

namespace lumn::bridge
{

// Compile-time layout invariants between C/C++ ABI header and Rust `#[repr(C)]` definitions.
static_assert(sizeof(HaloUtf8Slice) == 16, "HaloUtf8Slice ABI size mismatch on 64-bit Windows");
static_assert(sizeof(HaloPlaybackSnapshot) == 136, "HaloPlaybackSnapshot ABI size mismatch");
static_assert(alignof(HaloPlaybackSnapshot) == 8, "HaloPlaybackSnapshot ABI alignment mismatch");
static_assert(sizeof(HaloBridgeDiagnostics) == 136, "HaloBridgeDiagnostics ABI size mismatch");
static_assert(alignof(HaloBridgeDiagnostics) == 8, "HaloBridgeDiagnostics ABI alignment mismatch");
static_assert(sizeof(HaloLyricsState) == 160, "HaloLyricsState ABI size mismatch");
static_assert(alignof(HaloLyricsState) == 8, "HaloLyricsState ABI alignment mismatch");
static_assert(sizeof(HaloAudioBeatSnapshot) == 32, "HaloAudioBeatSnapshot ABI size mismatch");
static_assert(alignof(HaloAudioBeatSnapshot) == 4, "HaloAudioBeatSnapshot ABI alignment mismatch");
static_assert(offsetof(HaloAudioBeatSnapshot, struct_size) == 0, "HaloAudioBeatSnapshot.struct_size offset");
static_assert(offsetof(HaloAudioBeatSnapshot, phase) == 4, "HaloAudioBeatSnapshot.phase offset");
static_assert(offsetof(HaloAudioBeatSnapshot, bloom) == 8, "HaloAudioBeatSnapshot.bloom offset");
static_assert(offsetof(HaloAudioBeatSnapshot, energy) == 12, "HaloAudioBeatSnapshot.energy offset");
static_assert(offsetof(HaloAudioBeatSnapshot, beat_pulse) == 16, "HaloAudioBeatSnapshot.beat_pulse offset");
static_assert(offsetof(HaloAudioBeatSnapshot, bpm) == 20, "HaloAudioBeatSnapshot.bpm offset");
static_assert(offsetof(HaloAudioBeatSnapshot, is_playing) == 24, "HaloAudioBeatSnapshot.is_playing offset");
static_assert(offsetof(HaloAudioBeatSnapshot, reserved) == 25, "HaloAudioBeatSnapshot.reserved offset");
static_assert(sizeof(HaloOverlayDiagnostics) == 176, "HaloOverlayDiagnostics ABI size mismatch");
static_assert(alignof(HaloOverlayDiagnostics) == 8, "HaloOverlayDiagnostics ABI alignment mismatch");
static_assert(offsetof(HaloOverlayDiagnostics, overlay_thread_id) == 24, "HaloOverlayDiagnostics thread_id offset");
static_assert(offsetof(HaloOverlayDiagnostics, shutdown_duration_us) == 168, "HaloOverlayDiagnostics shutdown offset");
static_assert(sizeof(HaloArtworkSnapshot) == 80, "HaloArtworkSnapshot ABI size mismatch");
static_assert(alignof(HaloArtworkSnapshot) == 8, "HaloArtworkSnapshot ABI alignment mismatch");
static_assert(offsetof(HaloArtworkSnapshot, pixels_ptr) == 32, "HaloArtworkSnapshot.pixels_ptr offset");
static_assert(offsetof(HaloArtworkSnapshot, deep_rgba) == 64, "HaloArtworkSnapshot.deep_rgba offset");
static_assert(sizeof(HaloSpectrumDiagnostics) == 112, "HaloSpectrumDiagnostics ABI size mismatch");
static_assert(alignof(HaloSpectrumDiagnostics) == 8, "HaloSpectrumDiagnostics ABI alignment mismatch");

HaloBridge::~HaloBridge()
{
    if (m_ownsLifecycle)
    {
        Shutdown();
    }
}

uint32_t HaloBridge::QueryAbiVersion() noexcept
{
    return halo_bridge_abi_version();
}

uint64_t HaloBridge::QueryMonotonicNowNs() noexcept
{
    return halo_bridge_monotonic_now_ns();
}

bool HaloBridge::Initialize() noexcept
{
    std::lock_guard<std::mutex> lock(m_submitMutex);

    if (halo_bridge_abi_version() != HALO_BRIDGE_ABI_VERSION)
    {
        return false;
    }

    int32_t status = halo_bridge_init(HALO_BRIDGE_ABI_VERSION);
    if (status != HALO_BRIDGE_OK)
    {
        return false;
    }

    // Reserve baseline capacity once to avoid steady-state reallocations during track updates.
    try
    {
        if (m_sessionUtf8.capacity() < 64) m_sessionUtf8.reserve(64);
        if (m_titleUtf8.capacity() < 128) m_titleUtf8.reserve(128);
        if (m_artistUtf8.capacity() < 128) m_artistUtf8.reserve(128);
        if (m_albumUtf8.capacity() < 128) m_albumUtf8.reserve(128);
    }
    catch (...)
    {
    }

    m_ownsLifecycle = true;
    return true;
}

void HaloBridge::Shutdown() noexcept
{
    std::lock_guard<std::mutex> lock(m_submitMutex);
    halo_bridge_shutdown();
    m_ownsLifecycle = false;
    m_nextSeq.store(0, std::memory_order_relaxed);
}

bool HaloBridge::IsInitialized() const noexcept
{
    return halo_bridge_is_initialized() != 0;
}

uint64_t HaloBridge::ToMonotonicNs(std::chrono::steady_clock::time_point tp) noexcept
{
    auto ns = std::chrono::duration_cast<std::chrono::nanoseconds>(tp.time_since_epoch()).count();
    return static_cast<uint64_t>(std::max<int64_t>(0, ns));
}

bool HaloBridge::WideToUtf8Reusable(const std::wstring& src, std::string& dst) noexcept
{
    dst.clear();
    if (src.empty())
    {
        return true;
    }

    try
    {
        int required = WideCharToMultiByte(
            CP_UTF8,
            WC_ERR_INVALID_CHARS,
            src.data(),
            static_cast<int>(src.size()),
            nullptr,
            0,
            nullptr,
            nullptr
        );
        if (required <= 0)
        {
            return false;
        }

        dst.resize(static_cast<size_t>(required));
        int written = WideCharToMultiByte(
            CP_UTF8,
            WC_ERR_INVALID_CHARS,
            src.data(),
            static_cast<int>(src.size()),
            dst.data(),
            required,
            nullptr,
            nullptr
        );
        if (written != required)
        {
            dst.clear();
            return false;
        }
        return true;
    }
    catch (...)
    {
        dst.clear();
        return false;
    }
}

HaloBridgeStatus HaloBridge::SubmitSnapshot(const PlaybackSnapshotInput& input,
                                            uint32_t eventFlags,
                                            uint64_t explicitSeq) noexcept
{
    std::lock_guard<std::mutex> lock(m_submitMutex);

    if (!WideToUtf8Reusable(input.sourceApp, m_sessionUtf8) ||
        !WideToUtf8Reusable(input.title, m_titleUtf8) ||
        !WideToUtf8Reusable(input.artist, m_artistUtf8) ||
        !WideToUtf8Reusable(input.album, m_albumUtf8))
    {
        return HALO_BRIDGE_ERR_INVALID_UTF8;
    }

    auto makeSlice = [](const std::string& s) noexcept -> HaloUtf8Slice {
        return HaloUtf8Slice{
            s.empty() ? nullptr : reinterpret_cast<const uint8_t*>(s.data()),
            s.size()
        };
    };

    const bool sessionActive = input.hasSession || !m_sessionUtf8.empty() || !m_titleUtf8.empty();
    const bool cleared = (eventFlags & HALO_EVENT_SESSION_CLEARED) != 0;

    uint32_t validityFlags = HALO_VALID_STATUS;
    if (!cleared)
    {
        if (!m_sessionUtf8.empty()) validityFlags |= HALO_VALID_SESSION_ID;
        if (!m_titleUtf8.empty()) validityFlags |= HALO_VALID_TITLE;
        if (!m_artistUtf8.empty()) validityFlags |= HALO_VALID_ARTIST;
        if (!m_albumUtf8.empty()) validityFlags |= HALO_VALID_ALBUM;
        if (input.duration100ns > 0) validityFlags |= HALO_VALID_DURATION;
        if (sessionActive && input.position100ns >= 0) validityFlags |= HALO_VALID_POSITION;
        if (sessionActive && input.playbackRate > 0.0 && std::isfinite(input.playbackRate))
        {
            validityFlags |= HALO_VALID_PLAYBACK_RATE;
        }
        if (input.canSeek) validityFlags |= HALO_VALID_CAN_SEEK;
    }

    int32_t statusValue = HALO_PLAYBACK_UNKNOWN;
    if (cleared)
    {
        statusValue = HALO_PLAYBACK_CLOSED;
    }
    else if (sessionActive)
    {
        statusValue = input.isPlaying ? HALO_PLAYBACK_PLAYING : HALO_PLAYBACK_PAUSED;
    }

    uint64_t seq = explicitSeq;
    if (seq == 0)
    {
        seq = m_nextSeq.fetch_add(1, std::memory_order_relaxed) + 1;
    }
    else
    {
        uint64_t prev = m_nextSeq.load(std::memory_order_relaxed);
        while (seq > prev && !m_nextSeq.compare_exchange_weak(prev, seq, std::memory_order_relaxed))
        {
        }
    }

    HaloPlaybackSnapshot snap = {};
    snap.struct_size = sizeof(HaloPlaybackSnapshot);
    snap.validity_flags = validityFlags;
    snap.event_flags = eventFlags;
    snap.playback_status = statusValue;
    snap.snapshot_seq = seq;
    snap.track_generation = input.trackGeneration;
    snap.observed_monotonic_ns = ToMonotonicNs(std::chrono::steady_clock::now());
    snap.position_anchor_monotonic_ns = ToMonotonicNs(input.lastUpdatedTime);
    snap.duration_100ns = (validityFlags & HALO_VALID_DURATION) ? input.duration100ns : 0;
    snap.position_100ns = (validityFlags & HALO_VALID_POSITION) ? std::max<int64_t>(0, input.position100ns) : 0;
    snap.playback_rate = (validityFlags & HALO_VALID_PLAYBACK_RATE) ? input.playbackRate : 1.0;
    snap.session_id = makeSlice(m_sessionUtf8);
    snap.title = makeSlice(m_titleUtf8);
    snap.artist = makeSlice(m_artistUtf8);
    snap.album = makeSlice(m_albumUtf8);

    return static_cast<HaloBridgeStatus>(halo_bridge_submit_snapshot(&snap));
}

HaloBridgeStatus HaloBridge::SubmitTrackInfo(const media::MediaTrackInfo& track,
                                             uint32_t eventFlags,
                                             uint64_t explicitSeq) noexcept
{
    try
    {
        PlaybackSnapshotInput input;
        input.sourceApp = track.sourceApp;
        input.title = track.title;
        input.artist = track.artist;
        input.album = track.album;
        input.isPlaying = track.isPlaying;
        input.hasSession = !track.sourceApp.empty() || !track.title.empty();
        input.canSeek = track.canSeek;
        input.trackGeneration = track.generation;
        input.position100ns = track.position100ns;
        input.duration100ns = track.duration100ns;
        input.playbackRate = track.playbackRate;
        input.lastUpdatedTime = track.lastUpdatedTime;
        return SubmitSnapshot(input, eventFlags, explicitSeq);
    }
    catch (...)
    {
        return HALO_BRIDGE_ERR_INVALID_ARGUMENT;
    }
}

HaloBridgeStatus HaloBridge::SubmitRawSnapshot(const HaloPlaybackSnapshot& rawSnapshot) noexcept
{
    return static_cast<HaloBridgeStatus>(halo_bridge_submit_snapshot(&rawSnapshot));
}

bool HaloBridge::GetDiagnostics(HaloBridgeDiagnostics& outDiag) const noexcept
{
    outDiag = {};
    outDiag.struct_size = sizeof(HaloBridgeDiagnostics);
    return halo_bridge_get_diagnostics(&outDiag) == HALO_BRIDGE_OK;
}

bool HaloBridge::CopyMetadataUtf8(std::string& outSession,
                                  std::string& outTitle,
                                  std::string& outArtist,
                                  std::string& outAlbum) const noexcept
{
    try
    {
        size_t sLen = 0, tLen = 0, aLen = 0, alLen = 0;
        int32_t qStatus = halo_bridge_copy_metadata(
            nullptr, 0, &sLen,
            nullptr, 0, &tLen,
            nullptr, 0, &aLen,
            nullptr, 0, &alLen
        );
        if (qStatus != HALO_BRIDGE_OK)
        {
            return false;
        }

        outSession.resize(sLen);
        outTitle.resize(tLen);
        outArtist.resize(aLen);
        outAlbum.resize(alLen);

        int32_t cStatus = halo_bridge_copy_metadata(
            outSession.empty() ? nullptr : reinterpret_cast<uint8_t*>(outSession.data()), outSession.size(), &sLen,
            outTitle.empty() ? nullptr : reinterpret_cast<uint8_t*>(outTitle.data()), outTitle.size(), &tLen,
            outArtist.empty() ? nullptr : reinterpret_cast<uint8_t*>(outArtist.data()), outArtist.size(), &aLen,
            outAlbum.empty() ? nullptr : reinterpret_cast<uint8_t*>(outAlbum.data()), outAlbum.size(), &alLen
        );
        if (cStatus != HALO_BRIDGE_OK)
        {
            return false;
        }

        // Guard against size expansion between query and copy if a concurrent update happened.
        outSession.resize(std::min(outSession.size(), sLen));
        outTitle.resize(std::min(outTitle.size(), tLen));
        outArtist.resize(std::min(outArtist.size(), aLen));
        outAlbum.resize(std::min(outAlbum.size(), alLen));
        return true;
    }
    catch (...)
    {
        return false;
    }
}

bool HaloBridge::GetLyricsState(HaloLyricsState& outState, uint64_t nowMonotonicNs) const noexcept
{
    outState = {};
    outState.struct_size = sizeof(HaloLyricsState);
    return halo_bridge_get_lyrics_state(nowMonotonicNs, &outState) == HALO_BRIDGE_OK;
}

bool HaloBridge::CopyLyricsDiagnosticsUtf8(std::string& outProvider,
                                           std::string& outActiveLine,
                                           std::string& outActiveWord,
                                           uint64_t nowMonotonicNs) const noexcept
{
    try
    {
        size_t pLen = 0, lLen = 0, wLen = 0;
        int32_t qStatus = halo_bridge_copy_lyrics_diagnostics(
            nowMonotonicNs,
            nullptr, 0, &pLen,
            nullptr, 0, &lLen,
            nullptr, 0, &wLen
        );
        if (qStatus != HALO_BRIDGE_OK)
        {
            return false;
        }

        outProvider.resize(pLen);
        outActiveLine.resize(lLen);
        outActiveWord.resize(wLen);

        int32_t cStatus = halo_bridge_copy_lyrics_diagnostics(
            nowMonotonicNs,
            outProvider.empty() ? nullptr : reinterpret_cast<uint8_t*>(outProvider.data()), outProvider.size(), &pLen,
            outActiveLine.empty() ? nullptr : reinterpret_cast<uint8_t*>(outActiveLine.data()), outActiveLine.size(), &lLen,
            outActiveWord.empty() ? nullptr : reinterpret_cast<uint8_t*>(outActiveWord.data()), outActiveWord.size(), &wLen
        );
        if (cStatus != HALO_BRIDGE_OK)
        {
            return false;
        }

        outProvider.resize(std::min(outProvider.size(), pLen));
        outActiveLine.resize(std::min(outActiveLine.size(), lLen));
        outActiveWord.resize(std::min(outActiveWord.size(), wLen));
        return true;
    }
    catch (...)
    {
        return false;
    }
}

bool HaloBridge::SetLyricsOffsetMs(int64_t offsetMs) noexcept
{
    return halo_bridge_set_lyrics_offset_ms(offsetMs) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetOfflineMode(bool offline) noexcept
{
    return halo_bridge_set_offline_mode(offline ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetLyricsEnabled(bool enabled) noexcept
{
    return halo_bridge_set_lyrics_enabled(enabled ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetLyricsStyle(int32_t styleKind) noexcept
{
    return halo_bridge_set_lyrics_style(styleKind) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetClassicEnhanced(bool enabled) noexcept
{
    return halo_bridge_set_classic_enhanced(enabled ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::UpdateLyricsOverlay(uint64_t nowMonotonicNs) noexcept
{
    return halo_bridge_update_lyrics_overlay(nowMonotonicNs) == HALO_BRIDGE_OK;
}

bool HaloBridge::IsLyricsOverlayVisible() const noexcept
{
    return halo_bridge_is_lyrics_overlay_visible() != 0;
}

bool HaloBridge::SubmitAudioBeat(const audio::AudioRenderState& audioState) noexcept
{
    HaloAudioBeatSnapshot snap{};
    snap.struct_size = sizeof(HaloAudioBeatSnapshot);
    snap.phase = std::isfinite(audioState.phase) ? audioState.phase : 0.0f;
    snap.bloom = std::isfinite(audioState.bloom) ? audioState.bloom : 0.0f;
    snap.energy = std::isfinite(audioState.energy) ? audioState.energy : 0.0f;
    snap.beat_pulse = std::isfinite(audioState.beatPulse) ? audioState.beatPulse : 0.0f;
    snap.bpm = std::isfinite(audioState.bpm) ? audioState.bpm : 120.0f;
    snap.is_playing = audioState.isPlaying ? 1u : 0u;
    return halo_bridge_submit_audio_beat(&snap) == HALO_BRIDGE_OK;
}

bool HaloBridge::GetOverlayDiagnostics(HaloOverlayDiagnostics& outDiag) const noexcept
{
    outDiag = {};
    outDiag.struct_size = sizeof(HaloOverlayDiagnostics);
    return halo_bridge_get_overlay_diagnostics(&outDiag) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetForcedLyricsFallback(bool forceFallback) noexcept
{
    return halo_bridge_set_forced_lyrics_fallback(forceFallback ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::InjectOverlayFault(HaloOverlayFault faultKind) noexcept
{
    return halo_bridge_inject_overlay_fault(static_cast<int32_t>(faultKind)) == HALO_BRIDGE_OK;
}

HaloBridgeStatus HaloBridge::SubmitTrackArtwork(uint64_t trackGeneration,
                                                uint32_t sourceWidth,
                                                uint32_t sourceHeight,
                                                uint32_t decodedWidth,
                                                uint32_t decodedHeight,
                                                uint32_t pixelFormat,
                                                const float (&hotRgba)[4],
                                                const float (&deepRgba)[4],
                                                const uint8_t* pixelsPtr,
                                                size_t pixelsLen) noexcept
{
    HaloArtworkSnapshot snap{};
    snap.struct_size = sizeof(HaloArtworkSnapshot);
    snap.pixel_format = pixelFormat;
    snap.track_generation = trackGeneration;
    snap.source_width = sourceWidth;
    snap.source_height = sourceHeight;
    snap.decoded_width = decodedWidth;
    snap.decoded_height = decodedHeight;
    snap.pixels_ptr = pixelsPtr;
    snap.pixels_len = pixelsLen;
    for (int i = 0; i < 4; ++i)
    {
        snap.hot_rgba[i] = std::isfinite(hotRgba[i]) ? hotRgba[i] : 0.0f;
        snap.deep_rgba[i] = std::isfinite(deepRgba[i]) ? deepRgba[i] : 0.0f;
    }
    return static_cast<HaloBridgeStatus>(halo_bridge_submit_track_artwork(&snap));
}

bool HaloBridge::GetSpectrumDiagnostics(HaloSpectrumDiagnostics& outDiag) const noexcept
{
    outDiag = {};
    outDiag.struct_size = sizeof(HaloSpectrumDiagnostics);
    return halo_bridge_get_spectrum_diagnostics(&outDiag) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetSpectrumDiagnosticSurface(bool enabled) noexcept
{
    return halo_bridge_set_spectrum_diagnostic_surface(enabled ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::SetMirageDiagnosticMode(int32_t styleId, bool classicEnhanced) noexcept
{
    return halo_bridge_set_mirage_diagnostic_mode(styleId, classicEnhanced ? 1 : 0) == HALO_BRIDGE_OK;
}

bool HaloBridge::GetMirageDiagnostics(HaloMirageDiagnostics& outDiag) const noexcept
{
    outDiag = {};
    outDiag.struct_size = sizeof(HaloMirageDiagnostics);
    return halo_bridge_get_mirage_diagnostics(&outDiag) == HALO_BRIDGE_OK;
}

bool HaloBridge::GetProviderRoster(std::vector<HaloProviderEntry>& outEntries, bool& outIsAuto) const noexcept
{
    size_t count = 0;
    uint8_t isAuto = 1;
    if (halo_bridge_get_provider_roster(nullptr, 0, &count, &isAuto) != HALO_BRIDGE_OK)
    {
        return false;
    }
    outEntries.assign(count, HaloProviderEntry{});
    if (count > 0 &&
        halo_bridge_get_provider_roster(outEntries.data(), outEntries.size(), &count, &isAuto) != HALO_BRIDGE_OK)
    {
        return false;
    }
    outEntries.resize(count);
    outIsAuto = (isAuto != 0);
    return true;
}

bool HaloBridge::SetPreferredProvider(const std::string& providerId) noexcept
{
    HaloUtf8Slice slice{
        providerId.empty() ? nullptr : reinterpret_cast<const uint8_t*>(providerId.data()),
        providerId.size()
    };
    return halo_bridge_set_preferred_provider(slice) == HALO_BRIDGE_OK;
}

bool HaloBridge::ProbeLyricsProviders() noexcept
{
    return halo_bridge_probe_lyrics_providers() == HALO_BRIDGE_OK;
}

bool HaloBridge::SetCoverArtBackdrop(bool enabled) noexcept
{
    return halo_bridge_set_cover_art_backdrop(enabled ? 1 : 0) == HALO_BRIDGE_OK;
}

HaloBridgeStatus HaloBridge::SubmitSyntheticLyrics(uint64_t trackGeneration,
                                                   HaloLyricsFormatKind formatKind,
                                                   const std::string& providerId,
                                                   const std::string& payloadUtf8) noexcept
{
    HaloUtf8Slice pidSlice{
        providerId.empty() ? nullptr : reinterpret_cast<const uint8_t*>(providerId.data()),
        providerId.size()
    };
    HaloUtf8Slice payloadSlice{
        payloadUtf8.empty() ? nullptr : reinterpret_cast<const uint8_t*>(payloadUtf8.data()),
        payloadUtf8.size()
    };
    return static_cast<HaloBridgeStatus>(halo_bridge_submit_synthetic_lyrics(
        trackGeneration,
        static_cast<int32_t>(formatKind),
        pidSlice,
        payloadSlice
    ));
}

} // namespace lumn::bridge
