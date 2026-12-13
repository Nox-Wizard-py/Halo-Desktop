//! Track identity hierarchy, recording version disambiguation, and duration plausibility checks.

use std::collections::BTreeSet;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::model::{LyricLine, LyricsDocument};

/// Bitmask of recording version markers detected in track metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct VersionMarkers(pub u32);

impl VersionMarkers {
    pub const NONE: u32 = 0;
    pub const LIVE: u32 = 1 << 0;
    pub const REMIX: u32 = 1 << 1;
    pub const ACOUSTIC: u32 = 1 << 2;
    pub const REMASTER: u32 = 1 << 3;
    pub const INSTRUMENTAL: u32 = 1 << 4;
    pub const COVER: u32 = 1 << 5;
    pub const SPED_UP: u32 = 1 << 6;
    pub const SLOWED: u32 = 1 << 7;
    pub const EXPLICIT: u32 = 1 << 8;
    pub const CLEAN: u32 = 1 << 9;
    pub const KARAOKE: u32 = 1 << 10;
    pub const ACAPPELLA: u32 = 1 << 11;
    pub const DEMO: u32 = 1 << 12;
    pub const RADIO_EDIT: u32 = 1 << 13;

    /// Recording-altering tags whose mismatch must hard-reject a candidate.
    pub const STRICT_RECORDING_MASK: u32 = Self::LIVE
        | Self::REMIX
        | Self::ACOUSTIC
        | Self::INSTRUMENTAL
        | Self::COVER
        | Self::SPED_UP
        | Self::SLOWED
        | Self::KARAOKE
        | Self::ACAPPELLA
        | Self::DEMO;

    pub fn has(self, flag: u32) -> bool {
        (self.0 & flag) != 0
    }

    pub fn strict_bits(self) -> u32 {
        self.0 & Self::STRICT_RECORDING_MASK
    }
}

/// Ordered track identifiers available for resolution (GSMTC typically populates title/artist/album/duration).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TrackQuery {
    pub isrc: Option<String>,
    pub provider_recording_id: Option<(String, String)>,
    pub spotify_id: Option<String>,
    pub youtube_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
    pub session_id: Option<String>,
    pub track_generation: u64,
}

impl TrackQuery {
    pub fn from_metadata(
        title: impl Into<String>,
        artist: impl Into<String>,
        album: Option<String>,
        duration_ms: Option<u64>,
    ) -> Self {
        Self {
            title: title.into(),
            artist: artist.into(),
            album: album.and_then(|a| {
                let t = a.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_owned())
                }
            }),
            duration_ms: duration_ms.filter(|&d| d > 0),
            ..Default::default()
        }
    }

    pub fn normalized_isrc(&self) -> Option<String> {
        self.isrc.as_deref().and_then(parse_valid_isrc)
    }

    pub fn duration_seconds(&self) -> Option<i64> {
        self.duration_ms
            .filter(|&ms| ms > 0)
            .map(|ms| ((ms + 500) / 1000) as i64)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateMetadata {
    pub isrc: Option<String>,
    pub spotify_id: Option<String>,
    pub youtube_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub duration_ms: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct MatchConfig {
    pub min_confidence: f32,
    pub max_duration_diff_ms: u64,
    pub strict_explicit_clean: bool,
    pub allow_remaster_fallback: bool,
}

impl Default for MatchConfig {
    fn default() -> Self {
        Self {
            min_confidence: 0.72,
            max_duration_diff_ms: 15_000,
            strict_explicit_clean: false,
            allow_remaster_fallback: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectReason {
    EmptyQuery,
    VersionMismatch,
    TitleMismatch,
    ArtistMismatch,
    DurationMismatch,
    TimelineSpanMismatch,
    LowConfidence,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MatchDecision {
    pub accepted: bool,
    pub confidence: f32,
    pub reject_reason: Option<RejectReason>,
    pub query_versions: VersionMarkers,
    pub candidate_versions: VersionMarkers,
}

pub fn parse_valid_isrc(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .chars()
        .filter(|&c| c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let b = cleaned.as_bytes();
    if b.len() == 12
        && b[..2].iter().all(u8::is_ascii_uppercase)
        && b[2..5]
            .iter()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && b[5..].iter().all(u8::is_ascii_digit)
    {
        Some(cleaned)
    } else {
        None
    }
}

/// Extract recording version markers from title and optional album string.
pub fn extract_version_markers(title: &str, album: Option<&str>) -> VersionMarkers {
    let mut segments = Vec::new();
    collect_delimited_segments(title, '(', ')', &mut segments);
    collect_delimited_segments(title, '[', ']', &mut segments);
    if let Some(tail) = trailing_dash_segment(title) {
        segments.push(tail);
    }
    if let Some(alb) = album {
        collect_delimited_segments(alb, '(', ')', &mut segments);
        collect_delimited_segments(alb, '[', ']', &mut segments);
    }
    // Also inspect whole lowercase title for bare version suffixes like "Song - Live" or "Song Slowed".
    segments.push(title.to_owned());

    let mut mask = 0u32;
    for seg in segments {
        let low = format!(" {} ", fold_diacritics_lower(&seg));
        if contains_word(&low, "live")
            || contains_word(&low, "unplugged")
            || contains_word(&low, "concert")
        {
            mask |= VersionMarkers::LIVE;
        }
        if contains_word(&low, "remix")
            || contains_word(&low, "club mix")
            || contains_word(&low, "dj mix")
            || contains_word(&low, "extended mix")
            || contains_word(&low, "vip mix")
        {
            mask |= VersionMarkers::REMIX;
        }
        if contains_word(&low, "acoustic") || contains_word(&low, "stripped") {
            mask |= VersionMarkers::ACOUSTIC;
        }
        if contains_word(&low, "remaster") || contains_word(&low, "remastered") {
            mask |= VersionMarkers::REMASTER;
        }
        if contains_word(&low, "instrumental") || contains_word(&low, "minus one") {
            mask |= VersionMarkers::INSTRUMENTAL;
        }
        if contains_word(&low, "cover") || contains_word(&low, "tribute") {
            mask |= VersionMarkers::COVER;
        }
        if contains_word(&low, "sped up")
            || contains_word(&low, "speed up")
            || contains_word(&low, "spedup")
            || contains_word(&low, "nightcore")
        {
            mask |= VersionMarkers::SPED_UP;
        }
        if contains_word(&low, "slowed") || contains_word(&low, "reverb") {
            mask |= VersionMarkers::SLOWED;
        }
        if contains_word(&low, "explicit") {
            mask |= VersionMarkers::EXPLICIT;
        }
        if contains_word(&low, "clean") {
            mask |= VersionMarkers::CLEAN;
        }
        if contains_word(&low, "karaoke") {
            mask |= VersionMarkers::KARAOKE;
        }
        if contains_word(&low, "acapella") || contains_word(&low, "a cappella") {
            mask |= VersionMarkers::ACAPPELLA;
        }
        if contains_word(&low, "demo") {
            mask |= VersionMarkers::DEMO;
        }
        if contains_word(&low, "radio edit") {
            mask |= VersionMarkers::RADIO_EDIT;
        }
    }
    VersionMarkers(mask)
}

fn collect_delimited_segments(input: &str, open: char, close: char, out: &mut Vec<String>) {
    let mut start = None;
    for (idx, ch) in input.char_indices() {
        if ch == open && start.is_none() {
            start = Some(idx + ch.len_utf8());
        } else if ch == close
            && let Some(s) = start.take()
            && s <= idx
        {
            out.push(input[s..idx].to_owned());
        }
    }
}

fn trailing_dash_segment(input: &str) -> Option<String> {
    for sep in [" - ", " – ", " — ", ": "] {
        if let Some((_, tail)) = input.rsplit_once(sep) {
            let trimmed = tail.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_owned());
            }
        }
    }
    None
}

fn contains_word(padded_lower: &str, needle: &str) -> bool {
    let mut search_from = 0usize;
    while let Some(rel) = padded_lower[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let before_ok = padded_lower[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        let after_ok = padded_lower[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_alphanumeric());
        if before_ok && after_ok {
            return true;
        }
        search_from = start + 1;
    }
    false
}

/// Fold diacritics (NFKD without combining marks), lowercase, normalize punctuation.
pub fn fold_diacritics_lower(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.nfkd() {
        if is_combining_mark(ch) {
            continue;
        }
        let mapped = match ch {
            '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}' | '`' | '\'' => continue,
            '\u{201C}' | '\u{201D}' | '"' | '\u{2013}' | '\u{2014}' | '\u{2212}' | '-' => ' ',
            other => other,
        };
        for lc in mapped.to_lowercase() {
            if lc.is_alphanumeric() {
                out.push(lc);
                prev_space = false;
            } else if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Clean title for provider search queries while preserving genuine version markers (remix/live/acoustic/etc.).
pub fn clean_title_for_search(title: &str) -> String {
    let without_brackets = strip_noise_brackets(title, false);
    let stripped = strip_feat_tail(&without_brackets);
    let trimmed = stripped.trim();
    if trimmed.is_empty() {
        title.trim().to_owned()
    } else {
        collapse_spaces(trimmed)
    }
}

/// Normalized comparison form stripping all packaging & featured-artist clutter.
pub fn normalize_title_for_match(title: &str) -> String {
    let without_brackets = strip_noise_brackets(title, true);
    let no_feat = strip_feat_tail(&without_brackets);
    fold_diacritics_lower(&no_feat)
}

/// Clean artist name (removes YouTube "- Topic" and featured qualifiers).
pub fn clean_artist_for_search(artist: &str) -> String {
    let trimmed = artist.trim();
    let no_topic = trimmed
        .strip_suffix(" - Topic")
        .or_else(|| trimmed.strip_suffix("- Topic"))
        .unwrap_or(trimmed);
    let without_brackets = strip_noise_brackets(no_topic, true);
    let no_feat = strip_feat_tail(&without_brackets);
    let result = collapse_spaces(no_feat.trim());
    if result.is_empty() {
        trimmed.to_owned()
    } else {
        result
    }
}

pub fn normalize_artist_entities(artist: &str) -> BTreeSet<String> {
    let cleaned = clean_artist_for_search(artist);
    let mut set = BTreeSet::new();
    let full = fold_diacritics_lower(&cleaned);
    if !full.is_empty() {
        set.insert(full);
    }
    // Split common multi-artist delimiters.
    for token_group in cleaned.split([',', '&', '/', ';', '+']) {
        let mut norm = fold_diacritics_lower(token_group);
        for sep in [" feat ", " ft ", " featuring ", " with ", " vs ", " x "] {
            norm = norm.replace(sep, "|");
        }
        for part in norm.split('|') {
            let p = part.trim();
            if !p.is_empty() {
                set.insert(p.to_owned());
            }
        }
    }
    set
}

fn strip_noise_brackets(input: &str, strip_version_tags: bool) -> String {
    const NOISE_KEYWORDS: &[&str] = &[
        "official",
        "video",
        "audio",
        "lyric",
        "visualizer",
        "visualiser",
        "hd",
        "hq",
        "4k",
        "1080p",
        "feat",
        "ft",
        "featuring",
        "deluxe",
        "bonus",
        "explicit",
        "clean",
        "album version",
        "single version",
        "from the",
    ];
    let mut out = String::with_capacity(input.len());
    let chars: Vec<(usize, char)> = input.char_indices().collect();
    let mut i = 0;
    while i < chars.len() {
        let (_, ch) = chars[i];
        if ch == '(' || ch == '[' {
            let close = if ch == '(' { ')' } else { ']' };
            let mut j = i + 1;
            while j < chars.len() && chars[j].1 != close {
                j += 1;
            }
            if j < chars.len() {
                let inner_start = chars[i].0 + ch.len_utf8();
                let inner_end = chars[j].0;
                let inner = &input[inner_start..inner_end];
                let inner_low = format!(" {} ", fold_diacritics_lower(inner));
                let has_noise = NOISE_KEYWORDS.iter().any(|k| contains_word(&inner_low, k));
                let version_markers = extract_version_markers(inner, None);
                let has_strict_version = version_markers.strict_bits() != 0;
                let should_strip = if has_strict_version {
                    strip_version_tags
                } else {
                    has_noise || strip_version_tags
                };
                if should_strip {
                    out.push(' ');
                    i = j + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn strip_feat_tail(input: &str) -> String {
    let lower = input.to_ascii_lowercase();
    for marker in [" feat.", " feat ", " ft.", " ft ", " featuring "] {
        if let Some(pos) = lower.find(marker) {
            return input[..pos].to_owned();
        }
    }
    input.to_owned()
}

fn collapse_spaces(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Symmetric token Jaccard similarity in `[0.0, 1.0]`.
pub fn token_jaccard_similarity(a: &str, b: &str) -> f32 {
    if a == b && !a.is_empty() {
        return 1.0;
    }
    let a_tokens: BTreeSet<&str> = a.split_whitespace().collect();
    let b_tokens: BTreeSet<&str> = b.split_whitespace().collect();
    if a_tokens.is_empty() || b_tokens.is_empty() {
        return 0.0;
    }
    let intersection = a_tokens.intersection(&b_tokens).count() as f32;
    let union = a_tokens.union(&b_tokens).count() as f32;
    if union <= 0.0 {
        0.0
    } else {
        intersection / union
    }
}

/// Checks duration plausibility between query and candidate metadata duration (if both present).
pub fn is_duration_plausible(
    query_ms: Option<u64>,
    cand_ms: Option<u64>,
    max_diff_ms: u64,
) -> bool {
    let (Some(q), Some(c)) = (query_ms.filter(|&v| v > 0), cand_ms.filter(|&v| v > 0)) else {
        return true;
    };
    let diff = q.abs_diff(c);
    if diff <= max_diff_ms {
        return true;
    }
    // Allow slightly wider tolerance for long progressive/classical tracks, still <= 12%.
    diff <= 30_000 && (diff as f64 / q as f64) <= 0.12
}

/// Checks parsed lyrics timeline span plausibility against authoritative track duration.
pub fn is_timeline_plausible(lines: &[LyricLine], query_duration_ms: Option<u64>) -> bool {
    let Some(expected_ms) = query_duration_ms.filter(|&d| d >= 45_000) else {
        return true;
    };
    if lines.len() < 3 {
        return true;
    }
    let max_end_ms = lines
        .iter()
        .map(|line| {
            let token_max = line
                .tokens
                .iter()
                .map(|t| t.end_ms.unwrap_or(t.start_ms))
                .max()
                .unwrap_or(0);
            line.end_ms.unwrap_or(line.start_ms).max(token_max)
        })
        .max()
        .unwrap_or(0);
    if max_end_ms == 0 {
        return true;
    }
    // Reject timelines that run > 45s past track end or end too early (< 35% of long tracks).
    if max_end_ms > expected_ms.saturating_add(45_000) {
        return false;
    }
    if (max_end_ms as f64) < (expected_ms as f64) * 0.35
        && expected_ms.saturating_sub(max_end_ms) > 90_000
    {
        return false;
    }
    true
}

/// Evaluates whether a candidate recording matches the query and computes `[0.0, 1.0]` confidence.
pub fn evaluate_candidate(
    query: &TrackQuery,
    candidate: &CandidateMetadata,
    timeline_lines: Option<&[LyricLine]>,
    config: &MatchConfig,
) -> MatchDecision {
    let query_versions = extract_version_markers(&query.title, query.album.as_deref());
    let candidate_versions = extract_version_markers(&candidate.title, candidate.album.as_deref());

    if query.title.trim().is_empty() && query.normalized_isrc().is_none() {
        return MatchDecision {
            accepted: false,
            confidence: 0.0,
            reject_reason: Some(RejectReason::EmptyQuery),
            query_versions,
            candidate_versions,
        };
    }

    // 1. Recording version compatibility must hold even if identifiers or word-sync exist.
    if query_versions.strict_bits() != candidate_versions.strict_bits() {
        return MatchDecision {
            accepted: false,
            confidence: 0.0,
            reject_reason: Some(RejectReason::VersionMismatch),
            query_versions,
            candidate_versions,
        };
    }

    if config.strict_explicit_clean
        && (query_versions.has(VersionMarkers::EXPLICIT)
            != candidate_versions.has(VersionMarkers::EXPLICIT)
            || query_versions.has(VersionMarkers::CLEAN)
                != candidate_versions.has(VersionMarkers::CLEAN))
    {
        return MatchDecision {
            accepted: false,
            confidence: 0.0,
            reject_reason: Some(RejectReason::VersionMismatch),
            query_versions,
            candidate_versions,
        };
    }

    // 2. Duration plausibility check.
    if !is_duration_plausible(
        query.duration_ms,
        candidate.duration_ms,
        config.max_duration_diff_ms,
    ) {
        return MatchDecision {
            accepted: false,
            confidence: 0.0,
            reject_reason: Some(RejectReason::DurationMismatch),
            query_versions,
            candidate_versions,
        };
    }
    if let Some(lines) = timeline_lines
        && !is_timeline_plausible(lines, query.duration_ms)
    {
        return MatchDecision {
            accepted: false,
            confidence: 0.0,
            reject_reason: Some(RejectReason::TimelineSpanMismatch),
            query_versions,
            candidate_versions,
        };
    }

    // 3. Strong external identifier fast-path when verified.
    if let (Some(q_isrc), Some(c_isrc)) = (
        query.normalized_isrc(),
        candidate.isrc.as_deref().and_then(parse_valid_isrc),
    ) && q_isrc == c_isrc
    {
        return MatchDecision {
            accepted: true,
            confidence: 1.0,
            reject_reason: None,
            query_versions,
            candidate_versions,
        };
    }
    if let (Some(q_sp), Some(c_sp)) = (&query.spotify_id, &candidate.spotify_id)
        && !q_sp.is_empty()
        && q_sp == c_sp
    {
        return MatchDecision {
            accepted: true,
            confidence: 0.98,
            reject_reason: None,
            query_versions,
            candidate_versions,
        };
    }
    if let (Some(q_yt), Some(c_yt)) = (&query.youtube_id, &candidate.youtube_id)
        && !q_yt.is_empty()
        && q_yt == c_yt
    {
        return MatchDecision {
            accepted: true,
            confidence: 0.96,
            reject_reason: None,
            query_versions,
            candidate_versions,
        };
    }

    // 4. Normalized metadata matching.
    let q_title = normalize_title_for_match(&query.title);
    let c_title = normalize_title_for_match(&candidate.title);
    let title_sim = if !q_title.is_empty() && q_title == c_title {
        1.0
    } else if !q_title.is_empty()
        && !c_title.is_empty()
        && (q_title.contains(&c_title) || c_title.contains(&q_title))
    {
        let min_len = q_title.chars().count().min(c_title.chars().count()) as f32;
        let max_len = q_title.chars().count().max(c_title.chars().count()) as f32;
        (min_len / max_len).max(token_jaccard_similarity(&q_title, &c_title))
    } else {
        token_jaccard_similarity(&q_title, &c_title)
    };

    if title_sim < 0.65 {
        return MatchDecision {
            accepted: false,
            confidence: title_sim * 0.5,
            reject_reason: Some(RejectReason::TitleMismatch),
            query_versions,
            candidate_versions,
        };
    }

    let artist_sim = if query.artist.trim().is_empty() || candidate.artist.trim().is_empty() {
        if query.artist.trim().is_empty() && candidate.artist.trim().is_empty() {
            0.8
        } else {
            0.35
        }
    } else {
        let q_ents = normalize_artist_entities(&query.artist);
        let c_ents = normalize_artist_entities(&candidate.artist);
        if !q_ents.is_disjoint(&c_ents) {
            1.0
        } else {
            let q_a = fold_diacritics_lower(&clean_artist_for_search(&query.artist));
            let c_a = fold_diacritics_lower(&clean_artist_for_search(&candidate.artist));
            token_jaccard_similarity(&q_a, &c_a)
        }
    };

    if !query.artist.trim().is_empty() && artist_sim < 0.55 {
        return MatchDecision {
            accepted: false,
            confidence: (title_sim * 0.5 + artist_sim * 0.5).clamp(0.0, 1.0),
            reject_reason: Some(RejectReason::ArtistMismatch),
            query_versions,
            candidate_versions,
        };
    }

    let duration_score = match (query.duration_ms, candidate.duration_ms) {
        (Some(q), Some(c)) if q > 0 && c > 0 => {
            let diff = q.abs_diff(c);
            if diff <= 2_000 {
                1.0
            } else if diff <= 5_000 {
                0.92
            } else if diff <= 10_000 {
                0.82
            } else {
                0.68
            }
        }
        _ => 0.85,
    };

    let mut score = (title_sim * 0.45) + (artist_sim * 0.35) + (duration_score * 0.20);

    // Non-strict version differences slightly adjust score instead of false acceptance/rejection.
    if query_versions.has(VersionMarkers::REMASTER)
        != candidate_versions.has(VersionMarkers::REMASTER)
    {
        if config.allow_remaster_fallback {
            score -= 0.04;
        } else {
            return MatchDecision {
                accepted: false,
                confidence: 0.0,
                reject_reason: Some(RejectReason::VersionMismatch),
                query_versions,
                candidate_versions,
            };
        }
    }
    if let (Some(qa), Some(ca)) = (&query.album, &candidate.album) {
        let qn = fold_diacritics_lower(qa);
        let cn = fold_diacritics_lower(ca);
        if !qn.is_empty() && qn == cn {
            score = (score + 0.03).min(1.0);
        }
    }

    let confidence = score.clamp(0.0, 1.0);
    let accepted = confidence >= config.min_confidence;
    MatchDecision {
        accepted,
        confidence,
        reject_reason: (!accepted).then_some(RejectReason::LowConfidence),
        query_versions,
        candidate_versions,
    }
}

/// Returns `true` when candidate A should be preferred over candidate B for Halo.
/// A higher-confidence line-synced match beats an uncertain/wrong word-synced match.
pub fn is_better_document(candidate: &LyricsDocument, current: &LyricsDocument) -> bool {
    if candidate.instrumental != current.instrumental {
        // Non-instrumental lyrics beat instrumental unless both empty.
        return !candidate.instrumental && !candidate.lines.is_empty();
    }
    let cand_confident = candidate.match_confidence >= 0.78;
    let cur_confident = current.match_confidence >= 0.78;
    if cand_confident != cur_confident {
        return cand_confident;
    }
    if candidate.sync_quality != current.sync_quality {
        return candidate.sync_quality > current.sync_quality;
    }
    if (candidate.match_confidence - current.match_confidence).abs() > 0.05 {
        return candidate.match_confidence > current.match_confidence;
    }
    candidate.lines.len() > current.lines.len()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejects_wrong_recording_versions_even_with_matching_title() {
        let query = TrackQuery::from_metadata("Blinding Lights", "The Weeknd", None, Some(200_000));
        let remix = CandidateMetadata {
            isrc: None,
            spotify_id: None,
            youtube_id: None,
            title: "Blinding Lights (Chromatics Remix)".to_owned(),
            artist: "The Weeknd".to_owned(),
            album: None,
            duration_ms: Some(200_000),
        };
        let decision = evaluate_candidate(&query, &remix, None, &MatchConfig::default());
        assert!(!decision.accepted);
        assert_eq!(decision.reject_reason, Some(RejectReason::VersionMismatch));

        for variant in [
            "Blinding Lights (Live)",
            "Blinding Lights - Acoustic",
            "Blinding Lights [Instrumental]",
            "Blinding Lights (Sped Up)",
            "Blinding Lights (Slowed + Reverb)",
            "Blinding Lights (Cover)",
        ] {
            let cand = CandidateMetadata {
                title: variant.to_owned(),
                ..remix.clone()
            };
            let d = evaluate_candidate(&query, &cand, None, &MatchConfig::default());
            assert!(!d.accepted, "expected rejection for {variant}");
        }
    }

    #[test]
    fn rejects_duration_mismatch_and_accepts_matched_unicode() {
        let query = TrackQuery::from_metadata(
            "夜に駆ける (Official Audio)",
            "YOASOBI",
            Some("THE BOOK".to_owned()),
            Some(261_000),
        );
        let bad_dur = CandidateMetadata {
            isrc: None,
            spotify_id: None,
            youtube_id: None,
            title: "夜に駆ける".to_owned(),
            artist: "YOASOBI".to_owned(),
            album: Some("THE BOOK".to_owned()),
            duration_ms: Some(120_000),
        };
        let d1 = evaluate_candidate(&query, &bad_dur, None, &MatchConfig::default());
        assert!(!d1.accepted);
        assert_eq!(d1.reject_reason, Some(RejectReason::DurationMismatch));

        let good = CandidateMetadata {
            duration_ms: Some(262_500),
            ..bad_dur
        };
        let d2 = evaluate_candidate(&query, &good, None, &MatchConfig::default());
        assert!(d2.accepted);
        assert!(d2.confidence >= 0.90);
    }
}
