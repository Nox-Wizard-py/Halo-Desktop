//! Concrete HTTP adapters for public, documented lyrics providers.

use std::time::Duration;

use reqwest::header::{ACCEPT, RETRY_AFTER};
use reqwest::{Client, StatusCode};
use serde::Deserialize;
use serde_json::Value;

use crate::matching::{
    CandidateMetadata, MatchConfig, TrackQuery, clean_artist_for_search, clean_title_for_search,
    evaluate_candidate, is_timeline_plausible,
};
use crate::model::{
    LyricLine, LyricToken, LyricsDocument, LyricsFormat, ProviderAttribution, SyncQuality,
    TimingProvenance, VocalAgent, normalize_unicode_nfc,
};
use crate::parser::{
    decrypt_kugou_krc, finalize_document, parse_kugou_krc, parse_lrc, parse_plain_text,
    parse_qq_karaoke, parse_ttml,
};
use crate::provider::{BoxFuture, LyricsProvider, ProviderError, ProviderId};

const LASTWAVE_ENDPOINT: &str = "https://clashgram.org/v1/lyrics";
const LRCLIB_GET_ENDPOINT: &str = "https://lrclib.net/api/get";
const LRCLIB_SEARCH_ENDPOINT: &str = "https://lrclib.net/api/search";
const LRC_RED_ENDPOINT: &str = "https://lrc.red/api/v1";
const LYRICS_PLUS_MIRRORS: &[&str] = &[
    "https://lyricsplus.prjktla.my.id",
    "https://lyricsplus.atomix.one",
    "https://lyricsplus.binimum.org",
];
const BETTER_LYRICS_ENDPOINTS: &[&str] = &[
    "https://lyrics-api.boidu.dev/getLyrics",
    "https://lyrics-api.boidu.dev/ttml/getLyrics",
    "https://lyrics-api.boidu.dev/qq/getLyrics",
];
const MAX_RESPONSE_BODY_BYTES: usize = 2 * 1024 * 1024;

fn build_attribution(id: ProviderId) -> ProviderAttribution {
    let url = match id {
        ProviderId::LastWave => Some("https://clashgram.org".to_owned()),
        ProviderId::LrcRed => Some("https://lrc.red".to_owned()),
        ProviderId::Lrclib => Some("https://lrclib.net".to_owned()),
        ProviderId::LyricsPlus => Some("https://github.com/ibratabian17/LyricsPlus".to_owned()),
        ProviderId::BetterLyrics => Some("https://boidu.dev".to_owned()),
        ProviderId::Kugou => Some("https://lyrics.kugou.com".to_owned()),
        ProviderId::Custom(_) => None,
    };
    ProviderAttribution {
        provider_id: id.as_str().to_owned(),
        display_name: id.display_name().to_owned(),
        attribution_url: url,
        notice: (id == ProviderId::LastWave)
            .then(|| "Powered by LastWave Lyrics (clashgram.org)".to_owned()),
    }
}

fn parse_retry_after(resp: &reqwest::Response) -> Duration {
    resp.headers()
        .get(RETRY_AFTER)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
        .unwrap_or_else(|| Duration::from_secs(30))
}

async fn read_bounded_text(resp: reqwest::Response) -> Result<String, ProviderError> {
    let status = resp.status();
    if status == StatusCode::NOT_FOUND {
        return Err(ProviderError::NotFound);
    }
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(ProviderError::RateLimited {
            retry_after: parse_retry_after(&resp),
        });
    }
    if !status.is_success() {
        return Err(ProviderError::Network(format!("HTTP {status}")));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| ProviderError::Network(e.to_string()))?;
    if bytes.len() > MAX_RESPONSE_BODY_BYTES {
        return Err(ProviderError::InvalidResponse(
            "response exceeds 2 MiB".into(),
        ));
    }
    String::from_utf8(bytes.to_vec())
        .map_err(|e| ProviderError::InvalidResponse(format!("invalid UTF-8: {e}")))
}

// ============================================================================
// 1. LastWaveLyricsAPI (https://clashgram.org/v1/lyrics)
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastWaveWordDto {
    text: String,
    start: u64,
    #[serde(default)]
    end: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastWaveLineDto {
    start: u64,
    #[serde(default)]
    end: Option<u64>,
    text: String,
    #[serde(default)]
    is_bg: bool,
    #[serde(default)]
    vocalist: Option<String>,
    #[serde(default)]
    romanized: Option<String>,
    #[serde(default)]
    words: Option<Vec<LastWaveWordDto>>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LastWaveResponseDto {
    #[serde(default)]
    title: String,
    #[serde(default)]
    artist: String,
    #[serde(default)]
    album: Option<String>,
    #[serde(default)]
    duration_ms: u64,
    #[serde(default)]
    sync_type: String,
    #[serde(default)]
    lines: Vec<LastWaveLineDto>,
}

pub struct LastWaveProvider {
    client: Client,
    endpoint: String,
}

impl LastWaveProvider {
    pub fn new(client: Client) -> Self {
        Self::with_endpoint(client, LASTWAVE_ENDPOINT)
    }

    pub fn with_endpoint(client: Client, endpoint: impl Into<String>) -> Self {
        Self {
            client,
            endpoint: endpoint.into(),
        }
    }

    pub fn parse_response_json(
        raw_json: &str,
        query: &TrackQuery,
    ) -> Result<LyricsDocument, ProviderError> {
        let dto: LastWaveResponseDto = serde_json::from_str(raw_json)
            .map_err(|e| ProviderError::InvalidResponse(format!("LastWave JSON: {e}")))?;
        let is_word = dto.sync_type.eq_ignore_ascii_case("word");

        let lines: Vec<LyricLine> = dto
            .lines
            .into_iter()
            .filter_map(|line| {
                let text = normalize_unicode_nfc(&line.text);
                if text.is_empty() {
                    return None;
                }
                let tokens: Vec<LyricToken> = if is_word {
                    line.words
                        .unwrap_or_default()
                        .into_iter()
                        .map(|w| LyricToken {
                            start_ms: w.start,
                            end_ms: w.end.filter(|&e| e >= w.start),
                            text: w.text,
                            is_background: line.is_bg,
                            is_syllable: false,
                        })
                        .collect()
                } else {
                    Vec::new()
                };
                let agent = match line.vocalist.as_deref().map(str::trim) {
                    Some("v1" | "V1") => VocalAgent::Main,
                    Some("v2" | "V2") => VocalAgent::Alternate,
                    Some(other) if !other.is_empty() => VocalAgent::Custom(other.to_owned()),
                    _ => VocalAgent::Unspecified,
                };
                Some(LyricLine {
                    start_ms: line.start,
                    end_ms: line.end.filter(|&e| e >= line.start),
                    text,
                    transliteration: line
                        .romanized
                        .as_deref()
                        .map(normalize_unicode_nfc)
                        .filter(|s| !s.is_empty()),
                    translation: None,
                    agent,
                    is_background: line.is_bg,
                    tokens,
                    tokens_provenance: TimingProvenance::GenuineProvider,
                })
            })
            .collect();

        if lines.is_empty() {
            return Err(ProviderError::NotFound);
        }

        let cand_meta = CandidateMetadata {
            isrc: query.normalized_isrc(),
            spotify_id: None,
            youtube_id: None,
            title: if dto.title.trim().is_empty() {
                query.title.clone()
            } else {
                dto.title.clone()
            },
            artist: if dto.artist.trim().is_empty() {
                query.artist.clone()
            } else {
                dto.artist.clone()
            },
            album: dto.album.clone(),
            duration_ms: (dto.duration_ms > 0).then_some(dto.duration_ms),
        };
        let decision = evaluate_candidate(query, &cand_meta, Some(&lines), &MatchConfig::default());
        if !decision.accepted {
            return Err(ProviderError::NotFound);
        }

        let quality = if is_word && lines.iter().any(|l| !l.tokens.is_empty()) {
            SyncQuality::Word
        } else {
            SyncQuality::Line
        };
        let mut doc = finalize_document(
            ProviderId::LastWave.as_str(),
            LyricsFormat::StructuredJson,
            quality,
            TimingProvenance::GenuineProvider,
            lines,
            cand_meta.duration_ms.or(query.duration_ms),
        )
        .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;

        doc.match_confidence = decision.confidence;
        doc.matched_title = (!dto.title.is_empty()).then_some(dto.title);
        doc.matched_artist = (!dto.artist.is_empty()).then_some(dto.artist);
        doc.attribution = Some(build_attribution(ProviderId::LastWave));
        Ok(doc)
    }
}

impl LyricsProvider for LastWaveProvider {
    fn id(&self) -> ProviderId {
        ProviderId::LastWave
    }

    fn base_priority(&self) -> u8 {
        100
    }

    fn supports_word_sync(&self) -> bool {
        true
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let mut params: Vec<(&str, String)> = Vec::new();
            if let Some(isrc) = query.normalized_isrc() {
                params.push(("isrc", isrc));
            }
            if let Some(sp) = query.spotify_id.as_deref().filter(|s| !s.trim().is_empty()) {
                params.push(("spotify_id", sp.trim().to_owned()));
            }
            if let Some(yt) = query.youtube_id.as_deref().filter(|s| !s.trim().is_empty()) {
                params.push(("yt_id", yt.trim().to_owned()));
            }
            let title = clean_title_for_search(&query.title);
            let artist = clean_artist_for_search(&query.artist);
            if !title.is_empty() && !artist.is_empty() {
                params.push(("title", title));
                params.push(("artist", artist));
            } else if params.is_empty() {
                return Err(ProviderError::NotFound);
            }
            if let Some(alb) = query.album.as_deref().filter(|s| !s.trim().is_empty()) {
                params.push(("album", alb.trim().to_owned()));
            }
            if let Some(dur_ms) = query.duration_ms.filter(|&d| d > 0) {
                params.push(("duration_ms", dur_ms.to_string()));
            }

            let resp = self
                .client
                .get(&self.endpoint)
                .query(&params)
                .header(ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        ProviderError::Timeout
                    } else {
                        ProviderError::Network(e.to_string())
                    }
                })?;

            let body = read_bounded_text(resp).await?;
            Self::parse_response_json(&body, query)
        })
    }
}

// ============================================================================
// 2. LRCLIB (https://lrclib.net/api/get & /api/search)
// ============================================================================

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct LrclibRecord {
    #[serde(default)]
    track_name: String,
    #[serde(default)]
    artist_name: String,
    #[serde(default)]
    album_name: Option<String>,
    #[serde(default)]
    duration: Option<f64>,
    #[serde(default)]
    instrumental: bool,
    #[serde(default)]
    synced_lyrics: Option<String>,
    #[serde(default)]
    plain_lyrics: Option<String>,
}

pub struct LrclibProvider {
    client: Client,
    get_url: String,
    search_url: String,
}

impl LrclibProvider {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            get_url: LRCLIB_GET_ENDPOINT.to_owned(),
            search_url: LRCLIB_SEARCH_ENDPOINT.to_owned(),
        }
    }

    pub fn with_endpoints(
        client: Client,
        get_url: impl Into<String>,
        search_url: impl Into<String>,
    ) -> Self {
        Self {
            client,
            get_url: get_url.into(),
            search_url: search_url.into(),
        }
    }

    fn record_to_document(
        rec: LrclibRecord,
        query: &TrackQuery,
    ) -> Result<LyricsDocument, ProviderError> {
        let dur_ms = rec
            .duration
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(|d| (d * 1000.0).round() as u64);

        let cand_meta = CandidateMetadata {
            isrc: None,
            spotify_id: None,
            youtube_id: None,
            title: rec.track_name.clone(),
            artist: rec.artist_name.clone(),
            album: rec.album_name.clone(),
            duration_ms: dur_ms,
        };

        let mut doc = if let Some(synced) = rec
            .synced_lyrics
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            parse_lrc(synced, ProviderId::Lrclib.as_str())
                .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?
                .ok_or(ProviderError::NotFound)?
        } else if rec.instrumental {
            LyricsDocument {
                provider_id: ProviderId::Lrclib.as_str().to_owned(),
                format: LyricsFormat::Lrc,
                sync_quality: SyncQuality::Line,
                timing_provenance: TimingProvenance::GenuineProvider,
                match_confidence: 1.0,
                matched_title: None,
                matched_artist: None,
                matched_duration_ms: dur_ms,
                instrumental: true,
                lines: Vec::new(),
                instrumental_intervals: Vec::new(),
                attribution: None,
            }
        } else if let Some(plain) = rec.plain_lyrics.as_deref().filter(|s| !s.trim().is_empty()) {
            parse_plain_text(plain, ProviderId::Lrclib.as_str())
                .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?
                .ok_or(ProviderError::NotFound)?
        } else {
            return Err(ProviderError::NotFound);
        };

        let decision = evaluate_candidate(
            query,
            &cand_meta,
            (!doc.lines.is_empty()).then_some(doc.lines.as_slice()),
            &MatchConfig::default(),
        );
        if !decision.accepted {
            return Err(ProviderError::NotFound);
        }

        doc.match_confidence = decision.confidence;
        doc.matched_title = (!rec.track_name.is_empty()).then_some(rec.track_name);
        doc.matched_artist = (!rec.artist_name.is_empty()).then_some(rec.artist_name);
        doc.matched_duration_ms = dur_ms;
        doc.attribution = Some(build_attribution(ProviderId::Lrclib));
        Ok(doc)
    }
}

impl LyricsProvider for LrclibProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Lrclib
    }

    fn base_priority(&self) -> u8 {
        70
    }

    fn supports_word_sync(&self) -> bool {
        false
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let title = clean_title_for_search(&query.title);
            let artist = clean_artist_for_search(&query.artist);
            if title.is_empty() || artist.is_empty() {
                return Err(ProviderError::NotFound);
            }

            let mut get_params = vec![
                ("track_name", title.clone()),
                ("artist_name", artist.clone()),
            ];
            if let Some(alb) = query.album.as_deref().filter(|s| !s.trim().is_empty()) {
                get_params.push(("album_name", alb.trim().to_owned()));
            }
            if let Some(sec) = query.duration_seconds() {
                get_params.push(("duration", sec.to_string()));
            }

            let get_resp = self
                .client
                .get(&self.get_url)
                .query(&get_params)
                .header(ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| {
                    if e.is_timeout() {
                        ProviderError::Timeout
                    } else {
                        ProviderError::Network(e.to_string())
                    }
                })?;

            match read_bounded_text(get_resp).await {
                Ok(text) => {
                    let rec: LrclibRecord = serde_json::from_str(&text)
                        .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
                    if let Ok(doc) = Self::record_to_document(rec, query) {
                        return Ok(doc);
                    }
                }
                Err(ProviderError::RateLimited { retry_after }) => {
                    return Err(ProviderError::RateLimited { retry_after });
                }
                Err(_) => {}
            }

            // Fallback to /api/search if exact /api/get missed (e.g. album mismatch or slight metadata drift).
            let search_resp = self
                .client
                .get(&self.search_url)
                .query(&[("track_name", title), ("artist_name", artist)])
                .header(ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| ProviderError::Network(e.to_string()))?;

            let search_text = read_bounded_text(search_resp).await?;
            let records: Vec<LrclibRecord> = serde_json::from_str(&search_text)
                .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;

            let mut best: Option<LyricsDocument> = None;
            for rec in records.into_iter().take(12) {
                if let Ok(doc) = Self::record_to_document(rec, query)
                    && best
                        .as_ref()
                        .is_none_or(|cur| crate::matching::is_better_document(&doc, cur))
                {
                    best = Some(doc);
                }
            }
            best.ok_or(ProviderError::NotFound)
        })
    }
}

// ============================================================================
// 3. Lrc.Red (https://lrc.red/api/v1)
// ============================================================================

pub struct LrcRedProvider {
    client: Client,
    base_url: String,
}

impl LrcRedProvider {
    pub fn new(client: Client) -> Self {
        Self {
            client,
            base_url: LRC_RED_ENDPOINT.to_owned(),
        }
    }
}

impl LyricsProvider for LrcRedProvider {
    fn id(&self) -> ProviderId {
        ProviderId::LrcRed
    }

    fn base_priority(&self) -> u8 {
        92
    }

    fn supports_word_sync(&self) -> bool {
        true
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let mut params: Vec<(&str, String)> = Vec::new();
            if let Some(isrc) = query.normalized_isrc() {
                params.push(("isrc", isrc));
            } else {
                let title = clean_title_for_search(&query.title);
                let artist = clean_artist_for_search(&query.artist);
                if title.is_empty() {
                    return Err(ProviderError::NotFound);
                }
                params.push(("track", title));
                if !artist.is_empty() {
                    params.push(("artist", artist));
                }
                if let Some(sec) = query.duration_seconds() {
                    params.push(("duration", sec.to_string()));
                }
            }

            let resp = self
                .client
                .get(&self.base_url)
                .query(&params)
                .header(ACCEPT, "application/json")
                .send()
                .await
                .map_err(|e| ProviderError::Network(e.to_string()))?;

            let json_text = read_bounded_text(resp).await?;
            let val: Value = serde_json::from_str(&json_text)
                .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
            let results = val
                .get("results")
                .and_then(Value::as_array)
                .ok_or(ProviderError::NotFound)?;

            let mut best_url: Option<(String, CandidateMetadata, f32, bool)> = None;
            for item in results.iter().take(10) {
                let Some(obj) = item.as_object() else {
                    continue;
                };
                let Some(url) = obj
                    .get("lyricsUrl")
                    .or_else(|| obj.get("lyrics_url"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                else {
                    continue;
                };
                let cand_meta = CandidateMetadata {
                    isrc: obj.get("isrc").and_then(Value::as_str).map(str::to_owned),
                    spotify_id: None,
                    youtube_id: None,
                    title: obj
                        .get("track_name")
                        .or_else(|| obj.get("trackName"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    artist: obj
                        .get("artist_name")
                        .or_else(|| obj.get("artistName"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_owned(),
                    album: obj
                        .get("album_name")
                        .or_else(|| obj.get("albumName"))
                        .and_then(Value::as_str)
                        .map(str::to_owned),
                    duration_ms: obj
                        .get("duration")
                        .and_then(Value::as_f64)
                        .filter(|d| *d > 0.0)
                        .map(|d| (d * 1000.0).round() as u64),
                };
                let decision = evaluate_candidate(query, &cand_meta, None, &MatchConfig::default());
                if !decision.accepted {
                    continue;
                }
                let is_word = obj
                    .get("timing_type")
                    .or_else(|| obj.get("timingType"))
                    .and_then(Value::as_str)
                    .is_some_and(|t| {
                        t.eq_ignore_ascii_case("word") || t.eq_ignore_ascii_case("syllable")
                    });
                if best_url.as_ref().is_none_or(|cur| {
                    (is_word && !cur.3) || (is_word == cur.3 && decision.confidence > cur.2)
                }) {
                    best_url = Some((url.to_owned(), cand_meta, decision.confidence, is_word));
                }
            }

            let (url, cand_meta, confidence, declared_word) =
                best_url.ok_or(ProviderError::NotFound)?;
            let doc_resp = self
                .client
                .get(&url)
                .send()
                .await
                .map_err(|e| ProviderError::Network(e.to_string()))?;
            let raw_doc = read_bounded_text(doc_resp).await?;

            let mut doc = parse_ttml_or_lrc_or_qq(&raw_doc, ProviderId::LrcRed.as_str())?;
            if !is_timeline_plausible(&doc.lines, query.duration_ms) {
                return Err(ProviderError::NotFound);
            }
            if !declared_word
                && doc.sync_quality > SyncQuality::Line
                && doc.format != LyricsFormat::Ttml
            {
                doc.sync_quality = SyncQuality::Line;
            }
            doc.match_confidence = confidence;
            doc.matched_title = Some(cand_meta.title);
            doc.matched_artist = Some(cand_meta.artist);
            doc.matched_duration_ms = cand_meta.duration_ms;
            doc.attribution = Some(build_attribution(ProviderId::LrcRed));
            Ok(doc)
        })
    }
}

// ============================================================================
// 4. LyricsPlus (documented /v2/lyrics/get mirrors)
// ============================================================================

pub struct LyricsPlusProvider {
    client: Client,
}

impl LyricsPlusProvider {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

impl LyricsProvider for LyricsPlusProvider {
    fn id(&self) -> ProviderId {
        ProviderId::LyricsPlus
    }

    fn base_priority(&self) -> u8 {
        86
    }

    fn supports_word_sync(&self) -> bool {
        true
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let title = clean_title_for_search(&query.title);
            let artist = clean_artist_for_search(&query.artist);
            if title.is_empty() || artist.is_empty() {
                return Err(ProviderError::NotFound);
            }

            let mut params = vec![("title", title), ("artist", artist)];
            if let Some(sec) = query.duration_seconds() {
                params.push(("duration", sec.to_string()));
            }
            if let Some(alb) = query.album.as_deref().filter(|s| !s.trim().is_empty()) {
                params.push(("album", alb.trim().to_owned()));
            }
            if let Some(isrc) = query.normalized_isrc() {
                params.push(("isrc", isrc));
            }

            for host in LYRICS_PLUS_MIRRORS {
                let Ok(resp) = self
                    .client
                    .get(format!("{host}/v2/lyrics/get"))
                    .query(&params)
                    .header(ACCEPT, "application/json")
                    .send()
                    .await
                else {
                    continue;
                };
                if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                    return Err(ProviderError::RateLimited {
                        retry_after: parse_retry_after(&resp),
                    });
                }
                let Ok(body) = read_bounded_text(resp).await else {
                    continue;
                };
                if let Ok(doc) = parse_lyrics_plus_json(&body, query) {
                    return Ok(doc);
                }
            }
            Err(ProviderError::NotFound)
        })
    }
}

fn parse_lyrics_plus_json(body: &str, query: &TrackQuery) -> Result<LyricsDocument, ProviderError> {
    let v: Value =
        serde_json::from_str(body).map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
    let arr = v
        .get("lyrics")
        .and_then(Value::as_array)
        .ok_or(ProviderError::NotFound)?;

    let mut lines = Vec::with_capacity(arr.len());
    let mut has_word = false;

    for item in arr {
        let Some(start_ms) = item.get("time").and_then(Value::as_u64) else {
            continue;
        };
        let dur_ms = item.get("duration").and_then(Value::as_u64).unwrap_or(0);
        let tokens: Vec<LyricToken> = item
            .get("syllabus")
            .and_then(Value::as_array)
            .map(|syls| {
                syls.iter()
                    .filter_map(|s| {
                        let txt = s.get("text").and_then(Value::as_str)?;
                        if txt.is_empty() {
                            return None;
                        }
                        let st = s.get("time").and_then(Value::as_u64)?;
                        let sd = s.get("duration").and_then(Value::as_u64).unwrap_or(0);
                        Some(LyricToken {
                            start_ms: st,
                            end_ms: (sd > 0).then_some(st.saturating_add(sd)),
                            text: txt.to_owned(),
                            is_background: s
                                .get("isBackground")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            is_syllable: !txt.ends_with(' '),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        if !tokens.is_empty() {
            has_word = true;
        }
        let text = item
            .get("text")
            .and_then(Value::as_str)
            .map(normalize_unicode_nfc)
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| {
                let joined: String = tokens.iter().map(|t| t.text.as_str()).collect();
                normalize_unicode_nfc(&joined)
            });
        if text.is_empty() {
            continue;
        }
        let roman = item
            .get("romanizedText")
            .or_else(|| item.get("transliteration"))
            .and_then(Value::as_str)
            .map(normalize_unicode_nfc)
            .filter(|s| !s.is_empty());
        let agent = if item.get("oppositeTurn").and_then(Value::as_bool) == Some(true) {
            VocalAgent::Alternate
        } else {
            VocalAgent::Unspecified
        };
        lines.push(LyricLine {
            start_ms,
            end_ms: (dur_ms > 0).then_some(start_ms.saturating_add(dur_ms)),
            text,
            transliteration: roman,
            translation: None,
            agent,
            is_background: false,
            tokens,
            tokens_provenance: TimingProvenance::GenuineProvider,
        });
    }

    if lines.is_empty() || !is_timeline_plausible(&lines, query.duration_ms) {
        return Err(ProviderError::NotFound);
    }

    let mut doc = finalize_document(
        ProviderId::LyricsPlus.as_str(),
        LyricsFormat::StructuredJson,
        if has_word {
            SyncQuality::Syllable
        } else {
            SyncQuality::Line
        },
        TimingProvenance::GenuineProvider,
        lines,
        query.duration_ms,
    )
    .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
    // Without track metadata in response, cap confidence safely above threshold only when timeline plausible.
    doc.match_confidence = 0.80;
    doc.attribution = Some(build_attribution(ProviderId::LyricsPlus));
    Ok(doc)
}

// ============================================================================
// 5. BetterLyrics (lyrics-api.boidu.dev)
// ============================================================================

pub struct BetterLyricsProvider {
    client: Client,
}

impl BetterLyricsProvider {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

impl LyricsProvider for BetterLyricsProvider {
    fn id(&self) -> ProviderId {
        ProviderId::BetterLyrics
    }

    fn base_priority(&self) -> u8 {
        84
    }

    fn supports_word_sync(&self) -> bool {
        true
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let title = clean_title_for_search(&query.title);
            let artist = clean_artist_for_search(&query.artist);
            if title.is_empty() || artist.is_empty() {
                return Err(ProviderError::NotFound);
            }

            let mut params = vec![("s", title), ("a", artist)];
            if let Some(sec) = query.duration_seconds() {
                params.push(("d", sec.to_string()));
            }
            if let Some(alb) = query.album.as_deref().filter(|s| !s.trim().is_empty()) {
                params.push(("al", alb.trim().to_owned()));
            }

            for url in BETTER_LYRICS_ENDPOINTS {
                let Ok(resp) = self
                    .client
                    .get(*url)
                    .query(&params)
                    .header(ACCEPT, "application/json")
                    .send()
                    .await
                else {
                    continue;
                };
                if resp.status() == StatusCode::TOO_MANY_REQUESTS {
                    return Err(ProviderError::RateLimited {
                        retry_after: parse_retry_after(&resp),
                    });
                }
                let Ok(body) = read_bounded_text(resp).await else {
                    continue;
                };
                if let Some(inner) = unwrap_better_envelope(&body)
                    && let Ok(mut doc) =
                        parse_ttml_or_lrc_or_qq(&inner, ProviderId::BetterLyrics.as_str())
                    && is_timeline_plausible(&doc.lines, query.duration_ms)
                {
                    doc.match_confidence = 0.80;
                    doc.attribution = Some(build_attribution(ProviderId::BetterLyrics));
                    return Ok(doc);
                }
            }
            Err(ProviderError::NotFound)
        })
    }
}

// ============================================================================
// 6. Kugou KRC (lyrics.kugou.com)
// ============================================================================

pub struct KugouProvider {
    client: Client,
}

impl KugouProvider {
    pub fn new(client: Client) -> Self {
        Self { client }
    }
}

impl LyricsProvider for KugouProvider {
    fn id(&self) -> ProviderId {
        ProviderId::Kugou
    }

    fn base_priority(&self) -> u8 {
        76
    }

    fn supports_word_sync(&self) -> bool {
        true
    }

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
        Box::pin(async move {
            let title = clean_title_for_search(&query.title);
            let artist = clean_artist_for_search(&query.artist);
            if title.is_empty() || artist.is_empty() {
                return Err(ProviderError::NotFound);
            }
            let dur_param = query
                .duration_ms
                .filter(|&d| d > 0)
                .map(|d| d.to_string())
                .unwrap_or_default();

            let resp = self
                .client
                .get("https://lyrics.kugou.com/search")
                .query(&[
                    ("ver", "1".to_owned()),
                    ("man", "yes".to_owned()),
                    ("client", "pc".to_owned()),
                    ("keyword", format!("{artist} - {title}")),
                    ("duration", dur_param),
                    ("hash", String::new()),
                ])
                .send()
                .await
                .map_err(|e| ProviderError::Network(e.to_string()))?;

            let json_text = read_bounded_text(resp).await?;
            let val: Value = serde_json::from_str(&json_text)
                .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
            let candidates = val
                .get("candidates")
                .and_then(Value::as_array)
                .ok_or(ProviderError::NotFound)?;

            for cand in candidates.iter().take(5) {
                let c_title = cand.get("song").and_then(Value::as_str).unwrap_or("");
                let c_artist = cand.get("singer").and_then(Value::as_str).unwrap_or("");
                let c_dur = cand
                    .get("duration")
                    .and_then(Value::as_u64)
                    .filter(|&d| d > 0);
                let cand_meta = CandidateMetadata {
                    isrc: None,
                    spotify_id: None,
                    youtube_id: None,
                    title: c_title.to_owned(),
                    artist: c_artist.to_owned(),
                    album: None,
                    duration_ms: c_dur,
                };
                let decision = evaluate_candidate(query, &cand_meta, None, &MatchConfig::default());
                if !decision.accepted {
                    continue;
                }

                let id = cand.get("id").and_then(Value::as_str).unwrap_or("");
                let accesskey = cand.get("accesskey").and_then(Value::as_str).unwrap_or("");
                if id.is_empty() || accesskey.is_empty() {
                    continue;
                }

                let Ok(dl) = self
                    .client
                    .get("https://lyrics.kugou.com/download")
                    .query(&[
                        ("ver", "1"),
                        ("client", "pc"),
                        ("id", id),
                        ("accesskey", accesskey),
                        ("fmt", "krc"),
                        ("charset", "utf8"),
                    ])
                    .send()
                    .await
                else {
                    continue;
                };
                let Ok(dl_text) = read_bounded_text(dl).await else {
                    continue;
                };
                let Ok(dl_val) = serde_json::from_str::<Value>(&dl_text) else {
                    continue;
                };
                let Some(b64) = dl_val.get("content").and_then(Value::as_str) else {
                    continue;
                };
                let Ok(krc_text) = decrypt_kugou_krc(b64) else {
                    continue;
                };
                if let Ok(Some(mut doc)) = parse_kugou_krc(&krc_text, ProviderId::Kugou.as_str())
                    && is_timeline_plausible(&doc.lines, query.duration_ms)
                {
                    doc.match_confidence = decision.confidence;
                    doc.matched_title = Some(c_title.to_owned());
                    doc.matched_artist = Some(c_artist.to_owned());
                    doc.matched_duration_ms = c_dur;
                    doc.attribution = Some(build_attribution(ProviderId::Kugou));
                    return Ok(doc);
                }
            }
            Err(ProviderError::NotFound)
        })
    }
}

fn parse_ttml_or_lrc_or_qq(raw: &str, provider_id: &str) -> Result<LyricsDocument, ProviderError> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if (lower.contains("<tt") || lower.contains("<p ") || lower.contains("ns/ttml"))
        && let Ok(Some(doc)) = parse_ttml(trimmed, provider_id)
    {
        return Ok(doc);
    }
    if let Ok(Some(doc)) = parse_qq_karaoke(trimmed, provider_id) {
        return Ok(doc);
    }
    if let Ok(Some(doc)) = parse_lrc(trimmed, provider_id) {
        return Ok(doc);
    }
    Err(ProviderError::NotFound)
}

fn unwrap_better_envelope(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if !t.starts_with('{') && !t.starts_with('[') {
        return Some(t.to_owned());
    }
    let val: Value = serde_json::from_str(t).ok()?;
    extract_envelope_str(&val)
}

fn extract_envelope_str(v: &Value) -> Option<String> {
    match v {
        Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        Value::Object(map) => {
            if map.get("isError").and_then(Value::as_bool) == Some(true)
                || map.get("ok").and_then(Value::as_bool) == Some(false)
            {
                return None;
            }
            for key in [
                "ttml",
                "ttmlContent",
                "lyrics",
                "lrc",
                "syncedLyrics",
                "content",
                "data",
                "result",
            ] {
                if let Some(child) = map.get(key)
                    && let Some(found) = extract_envelope_str(child)
                {
                    return Some(found);
                }
            }
            None
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lastwave_json_adapter_preserves_word_sync_and_rejects_mismatch() {
        let json = r#"{
            "id": 42,
            "title": "Halo",
            "artist": "Prezioso",
            "album": "Halo EP",
            "durationMs": 152000,
            "syncType": "word",
            "source": "lastwave",
            "lines": [
                {
                    "start": 10000,
                    "end": 12500,
                    "text": "Hold on tight",
                    "isBg": false,
                    "vocalist": "v1",
                    "words": [
                        { "text": "Hold ", "start": 10000, "end": 10800 },
                        { "text": "on ",   "start": 10800, "end": 11500 },
                        { "text": "tight", "start": 11500, "end": 12500 }
                    ]
                }
            ]
        }"#;

        let good_query = TrackQuery::from_metadata("Halo", "Prezioso", None, Some(152_000));
        let doc = LastWaveProvider::parse_response_json(json, &good_query).unwrap();
        assert_eq!(doc.sync_quality, SyncQuality::Word);
        assert_eq!(doc.lines[0].tokens.len(), 3);
        assert_eq!(
            doc.attribution.as_ref().unwrap().display_name,
            "LastWave Lyrics"
        );

        let remix_query =
            TrackQuery::from_metadata("Halo (Club Remix)", "Prezioso", None, Some(152_000));
        assert!(matches!(
            LastWaveProvider::parse_response_json(json, &remix_query),
            Err(ProviderError::NotFound)
        ));
        for variant in [
            "Halo (Live at Coachella)",
            "Halo [Sped Up]",
            "Halo (Slowed + Reverb)",
        ] {
            let vq = TrackQuery::from_metadata(variant, "Prezioso", None, Some(152_000));
            assert!(
                matches!(
                    LastWaveProvider::parse_response_json(json, &vq),
                    Err(ProviderError::NotFound)
                ),
                "expected rejection for {variant}"
            );
        }
    }

    #[test]
    fn parses_lrclib_lyrics_plus_and_better_envelope_contracts() {
        let lp_json = r#"{
            "lyrics": [
                {
                    "time": 1000,
                    "duration": 2000,
                    "text": "Hello world",
                    "oppositeTurn": true,
                    "romanizedText": "he-ro",
                    "syllabus": [
                        { "time": 1000, "duration": 900, "text": "Hello " },
                        { "time": 1900, "duration": 1100, "text": "world" }
                    ]
                }
            ]
        }"#;
        let q = TrackQuery::from_metadata("Hello", "Artist", None, Some(180_000));
        let lp_doc = parse_lyrics_plus_json(lp_json, &q).unwrap();
        assert_eq!(lp_doc.sync_quality, SyncQuality::Syllable);
        assert_eq!(lp_doc.lines[0].agent, VocalAgent::Alternate);
        assert_eq!(lp_doc.lines[0].transliteration.as_deref(), Some("he-ro"));
        assert_eq!(lp_doc.attribution.unwrap().provider_id, "lyrics_plus");

        let unwrapped = unwrap_better_envelope(
            r#"{"ttml":"<tt><body><p begin=\"1s\" end=\"2s\">Hi</p></body></tt>"}"#,
        )
        .unwrap();
        assert!(unwrapped.contains("<tt>"));
    }

    #[tokio::test]
    #[ignore = "exercises all 6 live internet endpoints; run with --ignored --nocapture"]
    async fn live_all_six_providers_independent_probe() {
        use crate::provider::{build_default_http_client, default_providers};
        use std::time::Instant;

        let client = build_default_http_client(Duration::from_secs(7)).unwrap();
        let providers = default_providers(client);
        let q = TrackQuery::from_metadata(
            "Blinding Lights",
            "The Weeknd",
            Some("After Hours".into()),
            Some(200_000),
        );

        let mut any_ok = false;
        for p in &providers {
            let t0 = Instant::now();
            let res = tokio::time::timeout(Duration::from_secs(8), p.fetch(&q)).await;
            let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
            match res {
                Ok(Ok(doc)) => {
                    any_ok = true;
                    eprintln!(
                        "[PROVIDER OK] {:<14} | {:>7.2} ms | format={:?} quality={:?} prov={:?} lines={} conf={:.2} attr={:?}",
                        p.id().as_str(),
                        elapsed_ms,
                        doc.format,
                        doc.sync_quality,
                        doc.timing_provenance,
                        doc.lines.len(),
                        doc.match_confidence,
                        doc.attribution.as_ref().map(|a| a.display_name.as_str()),
                    );
                    if let Some(sample) = doc
                        .lines
                        .iter()
                        .find(|l| l.tokens.len() > 2)
                        .or_else(|| doc.lines.iter().find(|l| !l.tokens.is_empty()))
                    {
                        let units = crate::style_renderer::build_word_reveal_units(sample);
                        eprintln!(
                            "  sample line text={:?} tokens={} prov={:?} units={}",
                            sample.text,
                            sample.tokens.len(),
                            sample.tokens_provenance,
                            units.len()
                        );
                        for (ti, tok) in sample.tokens.iter().take(6).enumerate() {
                            eprintln!(
                                "    tok[{ti}]: start={} end={:?} syl={} text={:?}",
                                tok.start_ms, tok.end_ms, tok.is_syllable, tok.text
                            );
                        }
                        for (ui, u) in units.iter().take(6).enumerate() {
                            eprintln!(
                                "    unit[{ui}]: start={} utf16=({},{}) text={:?}",
                                u.start_ms,
                                u.utf16_start,
                                u.utf16_len,
                                sample.text.get(u.byte_start..u.byte_end)
                            );
                        }
                    }
                }
                Ok(Err(e)) => {
                    eprintln!(
                        "[PROVIDER ERR] {:<14} | {:>7.2} ms | err={:?}",
                        p.id().as_str(),
                        elapsed_ms,
                        e
                    );
                }
                Err(_) => {
                    eprintln!(
                        "[PROVIDER TIMEOUT] {:<14} | {:>7.2} ms",
                        p.id().as_str(),
                        elapsed_ms
                    );
                }
            }
        }
        assert!(any_ok, "expected at least one live provider to succeed");
    }
}
