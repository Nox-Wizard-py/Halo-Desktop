//! Hardened, untrusted-input-bounded parsers and normalizers for Plain Text,
//! LRC, Enhanced LRC, TTML, QQ Karaoke, and Kugou KRC lyrics.

use std::collections::HashMap;
use std::io::Read;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use flate2::read::ZlibDecoder;
use quick_xml::Reader;
use quick_xml::events::Event;

use crate::model::{
    InstrumentalInterval, LyricLine, LyricToken, LyricsDocument, LyricsFormat, SyncQuality,
    TimingProvenance, VocalAgent, is_untimed_line_set, normalize_unicode_nfc,
};

/// Upper bound on raw provider document bytes accepted for parsing (2 MiB).
pub const MAX_INPUT_BYTES: usize = 2 * 1024 * 1024;
/// Upper bound on parsed lyric lines per document.
pub const MAX_LINES: usize = 5_000;
/// Upper bound on XML element nesting depth for TTML parsing.
pub const MAX_XML_DEPTH: usize = 64;
/// Minimum silent gap between vocal end and next vocal start classified as an instrumental interval.
pub const MIN_INSTRUMENTAL_GAP_MS: u64 = 4_000;
/// Default fallback duration for unclosed lines when no next line or track end exists.
pub const DEFAULT_LAST_LINE_DURATION_MS: u64 = 5_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    InputTooLarge,
    XmlDepthExceeded,
    TooManyLines,
    MalformedXml(String),
    MalformedKrc,
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InputTooLarge => write!(f, "lyrics payload exceeds {MAX_INPUT_BYTES} byte limit"),
            Self::XmlDepthExceeded => write!(f, "TTML XML nesting exceeds {MAX_XML_DEPTH} levels"),
            Self::TooManyLines => write!(f, "lyrics exceed {MAX_LINES} lines"),
            Self::MalformedXml(e) => write!(f, "malformed TTML XML: {e}"),
            Self::MalformedKrc => write!(f, "malformed Kugou KRC payload"),
        }
    }
}

impl std::error::Error for ParseError {}

fn check_input_size(raw: &str) -> Result<(), ParseError> {
    if raw.len() > MAX_INPUT_BYTES {
        Err(ParseError::InputTooLarge)
    } else {
        Ok(())
    }
}

/// Apply signed LRC `[offset:ms]` adjustment to a millisecond timestamp using saturating arithmetic.
/// Convention: positive `[offset:+500]` shifts timestamps +500ms later; negative `-500` shifts earlier.
pub fn apply_offset_ms(ts_ms: u64, offset_ms: i64) -> u64 {
    if offset_ms >= 0 {
        ts_ms.saturating_add(offset_ms as u64)
    } else {
        ts_ms.saturating_sub(offset_ms.unsigned_abs())
    }
}

/// Parses plain untimed text into an `Unsynchronized` [`LyricsDocument`].
pub fn parse_plain_text(
    raw: &str,
    provider_id: &str,
) -> Result<Option<LyricsDocument>, ParseError> {
    check_input_size(raw)?;
    let normalized = normalize_line_endings(raw);
    let mut lines = Vec::new();
    for line in normalized.lines() {
        let cleaned = normalize_unicode_nfc(line);
        if cleaned.is_empty() {
            continue;
        }
        if lines.len() >= MAX_LINES {
            break;
        }
        lines.push(LyricLine {
            start_ms: 0,
            end_ms: None,
            text: cleaned,
            transliteration: None,
            translation: None,
            agent: VocalAgent::Unspecified,
            is_background: false,
            tokens: Vec::new(),
            tokens_provenance: TimingProvenance::Untimed,
        });
    }
    if lines.is_empty() {
        return Ok(None);
    }
    let instrumental = lines.len() == 1 && is_instrumental_marker(&lines[0].text);
    Ok(Some(LyricsDocument {
        provider_id: provider_id.to_owned(),
        format: LyricsFormat::PlainText,
        sync_quality: SyncQuality::Unsynchronized,
        timing_provenance: TimingProvenance::Untimed,
        match_confidence: 1.0,
        matched_title: None,
        matched_artist: None,
        matched_duration_ms: None,
        instrumental,
        lines: if instrumental { Vec::new() } else { lines },
        instrumental_intervals: Vec::new(),
        attribution: None,
    }))
}

/// Parses standard LRC and Enhanced LRC (`<mm:ss.xx>word`) safely.
pub fn parse_lrc(raw: &str, provider_id: &str) -> Result<Option<LyricsDocument>, ParseError> {
    check_input_size(raw)?;
    let normalized = normalize_line_endings(raw);
    if normalized.trim().is_empty() {
        return Ok(None);
    }

    let mut global_offset_ms: i64 = 0;
    let mut instrumental = false;
    let mut parsed_lines: Vec<LyricLine> = Vec::new();
    let mut any_word_sync = false;

    for raw_line in normalized.lines() {
        let line = raw_line.trim();
        if line.is_empty() {
            continue;
        }

        if let Some((tag, val)) = parse_lrc_id_tag(line) {
            if tag.eq_ignore_ascii_case("offset") {
                if let Ok(ms) = val.trim().parse::<i64>() {
                    global_offset_ms = ms;
                }
            } else if tag.eq_ignore_ascii_case("au")
                && val.trim().eq_ignore_ascii_case("instrumental")
            {
                instrumental = true;
            }
            continue;
        }

        let (timestamps, body_after_tags) = extract_leading_or_inline_lrc_timestamps(line);
        if timestamps.is_empty() {
            continue;
        }

        let trimmed_body = body_after_tags.trim();
        if trimmed_body.is_empty() {
            // Blank timestamped cue marks end/instrumental boundary; skip text emission.
            continue;
        }

        let inline_tokens = parse_enhanced_lrc_tokens(trimmed_body, global_offset_ms);
        let (clean_text, tokens, provenance) = if let Some(toks) = inline_tokens {
            any_word_sync = true;
            let joined: String = toks.iter().map(|t| t.text.as_str()).collect();
            let display = normalize_unicode_nfc(&joined);
            (display, toks, TimingProvenance::GenuineProvider)
        } else {
            let clean = normalize_unicode_nfc(trimmed_body);
            (clean, Vec::new(), TimingProvenance::GenuineProvider)
        };

        if clean_text.is_empty() {
            continue;
        }

        for ts in timestamps {
            if parsed_lines.len() >= MAX_LINES {
                return Err(ParseError::TooManyLines);
            }
            let shifted_start = apply_offset_ms(ts, global_offset_ms);
            let shifted_tokens = if tokens.is_empty() {
                Vec::new()
            } else if timestamps_count_gt_one(line) {
                // Rebase token timestamps cleanly for repeated chorus `[t1][t2]` lines.
                let delta = shifted_start as i64 - tokens[0].start_ms as i64;
                tokens
                    .iter()
                    .map(|t| LyricToken {
                        start_ms: apply_offset_ms(t.start_ms, delta),
                        end_ms: t.end_ms.map(|e| apply_offset_ms(e, delta)),
                        text: t.text.clone(),
                        is_background: t.is_background,
                        is_syllable: t.is_syllable,
                    })
                    .collect()
            } else {
                tokens.clone()
            };

            let end_ms = shifted_tokens
                .last()
                .and_then(|t| t.end_ms)
                .filter(|&e| e >= shifted_start);

            parsed_lines.push(LyricLine {
                start_ms: shifted_start,
                end_ms,
                text: clean_text.clone(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Unspecified,
                is_background: is_parenthetical_bg(&clean_text),
                tokens: shifted_tokens,
                tokens_provenance: if tokens.is_empty() {
                    TimingProvenance::GenuineProvider
                } else {
                    provenance
                },
            });
        }
    }

    if instrumental && parsed_lines.is_empty() {
        return Ok(Some(LyricsDocument {
            provider_id: provider_id.to_owned(),
            format: LyricsFormat::Lrc,
            sync_quality: SyncQuality::Line,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: None,
            instrumental: true,
            lines: Vec::new(),
            instrumental_intervals: Vec::new(),
            attribution: None,
        }));
    }

    if parsed_lines.is_empty() {
        return Ok(None);
    }

    finalize_document(
        provider_id,
        if any_word_sync {
            LyricsFormat::EnhancedLrc
        } else {
            LyricsFormat::Lrc
        },
        if any_word_sync {
            SyncQuality::Word
        } else {
            SyncQuality::Line
        },
        TimingProvenance::GenuineProvider,
        parsed_lines,
        None,
    )
    .map(Some)
}

fn timestamps_count_gt_one(line: &str) -> bool {
    let mut count = 0usize;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'['
            && let Some((_, next)) = parse_bracket_timestamp_at(line, i, b'[', b']')
        {
            count += 1;
            if count > 1 {
                return true;
            }
            i = next;
            continue;
        }
        i += 1;
    }
    false
}

/// Parses TTML XML (`ttml`, AMLL TTML, BetterLyrics/LrcRed/Apple-style TTML) safely with depth limits.
pub fn parse_ttml(raw: &str, provider_id: &str) -> Result<Option<LyricsDocument>, ParseError> {
    check_input_size(raw)?;
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }

    let mut reader = Reader::from_str(trimmed);
    reader.config_mut().trim_text(false);

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum SpanRole {
        Normal,
        Background,
        Romanization,
        Translation,
    }

    struct SpanFrame {
        start_ms: Option<u64>,
        end_ms: Option<u64>,
        role: SpanRole,
        text: String,
    }

    let mut depth: usize = 0;
    let mut tick_rate: u64 = 1000;
    let mut body_dur_ms: Option<u64> = None;
    let mut untimed_header = false;
    let mut agents: HashMap<String, VocalAgent> = HashMap::new();
    let mut lines: Vec<LyricLine> = Vec::new();
    let mut has_word_sync = false;

    let mut in_p = false;
    let mut p_start: Option<u64> = None;
    let mut p_end: Option<u64> = None;
    let mut p_is_bg = false;
    let mut p_agent = VocalAgent::Unspecified;
    let mut p_text = String::new();
    let mut p_roman = String::new();
    let mut p_trans = String::new();
    let mut p_tokens: Vec<LyricToken> = Vec::new();
    let mut span_stack: Vec<SpanFrame> = Vec::new();

    let mut buf = Vec::new();
    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                depth = depth.saturating_add(1);
                if depth > MAX_XML_DEPTH {
                    return Err(ParseError::XmlDepthExceeded);
                }
                let raw_name = e.name();
                let local = local_name(raw_name.as_ref());
                match local {
                    b"tt" => {
                        if let Some(tr) =
                            attr_val(e, b"ttp:tickRate").and_then(|v| v.parse::<u64>().ok())
                            && tr > 0
                        {
                            tick_rate = tr;
                        }
                        if attr_val(e, b"itunes:timing")
                            .is_some_and(|v| v.eq_ignore_ascii_case("none"))
                        {
                            untimed_header = true;
                        }
                    }
                    b"agent" => {
                        if let Some(id) = attr_val(e, b"xml:id").or_else(|| attr_val(e, b"id")) {
                            let agent = classify_ttml_agent(
                                &id,
                                attr_val(e, b"type").as_deref(),
                                agents.len(),
                            );
                            agents.entry(id).or_insert(agent);
                        }
                    }
                    b"body" => {
                        if body_dur_ms.is_none() {
                            body_dur_ms =
                                attr_val(e, b"dur").and_then(|v| parse_ttml_time(&v, tick_rate));
                        }
                    }
                    b"p" => {
                        in_p = true;
                        p_start =
                            attr_val(e, b"begin").and_then(|v| parse_ttml_time(&v, tick_rate));
                        p_end = attr_val(e, b"end").and_then(|v| parse_ttml_time(&v, tick_rate));
                        if p_end.is_none()
                            && let (Some(s), Some(d)) = (
                                p_start,
                                attr_val(e, b"dur").and_then(|v| parse_ttml_time(&v, tick_rate)),
                            )
                        {
                            p_end = Some(s.saturating_add(d));
                        }
                        p_is_bg = attr_val(e, b"ttm:role")
                            .or_else(|| attr_val(e, b"role"))
                            .is_some_and(|r| r.eq_ignore_ascii_case("x-bg"));
                        p_agent = attr_val(e, b"ttm:agent")
                            .or_else(|| attr_val(e, b"agent"))
                            .map(|a| resolve_ttml_agent(&a, &agents))
                            .unwrap_or(VocalAgent::Unspecified);
                        p_text.clear();
                        p_roman.clear();
                        p_trans.clear();
                        p_tokens.clear();
                        span_stack.clear();
                    }
                    b"span" if in_p => {
                        let role_val = attr_val(e, b"ttm:role").or_else(|| attr_val(e, b"role"));
                        let role = match role_val.as_deref() {
                            Some(r) if r.eq_ignore_ascii_case("x-bg") => SpanRole::Background,
                            Some(r) if r.eq_ignore_ascii_case("x-roman") => SpanRole::Romanization,
                            Some(r) if r.eq_ignore_ascii_case("x-translation") => {
                                SpanRole::Translation
                            }
                            _ => SpanRole::Normal,
                        };
                        let s_begin =
                            attr_val(e, b"begin").and_then(|v| parse_ttml_time(&v, tick_rate));
                        let mut s_end =
                            attr_val(e, b"end").and_then(|v| parse_ttml_time(&v, tick_rate));
                        if s_end.is_none()
                            && let (Some(sb), Some(sd)) = (
                                s_begin,
                                attr_val(e, b"dur").and_then(|v| parse_ttml_time(&v, tick_rate)),
                            )
                        {
                            s_end = Some(sb.saturating_add(sd));
                        }
                        span_stack.push(SpanFrame {
                            start_ms: s_begin,
                            end_ms: s_end,
                            role,
                            text: String::new(),
                        });
                    }
                    _ => {}
                }
            }
            Ok(Event::Empty(ref e)) => {
                let raw_name = e.name();
                if local_name(raw_name.as_ref()) == b"agent"
                    && let Some(id) = attr_val(e, b"xml:id").or_else(|| attr_val(e, b"id"))
                {
                    let agent =
                        classify_ttml_agent(&id, attr_val(e, b"type").as_deref(), agents.len());
                    agents.entry(id).or_insert(agent);
                }
            }
            Ok(Event::Text(ref e)) => {
                if let Ok(txt) = e.unescape() {
                    if let Some(top) = span_stack.last_mut() {
                        top.text.push_str(&txt);
                    } else if in_p {
                        p_text.push_str(&txt);
                    }
                }
            }
            Ok(Event::End(ref e)) => {
                depth = depth.saturating_sub(1);
                let raw_name = e.name();
                match local_name(raw_name.as_ref()) {
                    b"span" if in_p => {
                        if let Some(frame) = span_stack.pop() {
                            let ancestor_meta = span_stack.iter().any(|f| {
                                matches!(f.role, SpanRole::Romanization | SpanRole::Translation)
                            });
                            let ancestor_bg =
                                span_stack.iter().any(|f| f.role == SpanRole::Background);
                            let in_bg = frame.role == SpanRole::Background || ancestor_bg;
                            match frame.role {
                                SpanRole::Romanization => {
                                    let t = frame.text.trim();
                                    if !t.is_empty() {
                                        if !p_roman.is_empty() {
                                            p_roman.push(' ');
                                        }
                                        p_roman.push_str(t);
                                    }
                                }
                                SpanRole::Translation => {
                                    let t = frame.text.trim();
                                    if !t.is_empty() {
                                        if !p_trans.is_empty() {
                                            p_trans.push(' ');
                                        }
                                        p_trans.push_str(t);
                                    }
                                }
                                SpanRole::Background | SpanRole::Normal => {
                                    if !ancestor_meta && !frame.text.is_empty() {
                                        if frame.role == SpanRole::Background
                                            && span_stack.is_empty()
                                            && p_text.trim().is_empty()
                                        {
                                            p_is_bg = true;
                                        }
                                        p_text.push_str(&frame.text);
                                        if let Some(ws) = frame.start_ms {
                                            let end = frame.end_ms.filter(|&ee| ee >= ws);
                                            p_tokens.push(LyricToken {
                                                start_ms: ws,
                                                end_ms: end,
                                                text: normalize_unicode_nfc_keep_edge_spaces(
                                                    &frame.text,
                                                ),
                                                is_background: in_bg,
                                                is_syllable: !frame.text.ends_with(' ')
                                                    && !frame.text.starts_with(' '),
                                            });
                                        }
                                    }
                                }
                            }
                        }
                    }
                    b"p" if in_p => {
                        in_p = false;
                        if lines.len() >= MAX_LINES {
                            return Err(ParseError::TooManyLines);
                        }
                        let clean = collapse_inner_ws_nfc(&p_text);
                        if !clean.is_empty() {
                            let start_ms = p_start.unwrap_or(0);
                            if !p_tokens.is_empty() {
                                has_word_sync = true;
                            }
                            lines.push(LyricLine {
                                start_ms,
                                end_ms: p_end.filter(|&e| e >= start_ms),
                                text: clean,
                                transliteration: (!p_roman.trim().is_empty())
                                    .then(|| normalize_unicode_nfc(&p_roman)),
                                translation: (!p_trans.trim().is_empty())
                                    .then(|| normalize_unicode_nfc(&p_trans)),
                                agent: p_agent.clone(),
                                is_background: p_is_bg,
                                tokens: std::mem::take(&mut p_tokens),
                                tokens_provenance: TimingProvenance::GenuineProvider,
                            });
                        }
                    }
                    _ => {}
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(ParseError::MalformedXml(err.to_string())),
            _ => {}
        }
        buf.clear();
    }

    if lines.is_empty() {
        return Ok(None);
    }

    let untimed = untimed_header || is_untimed_line_set(&lines);
    if untimed {
        return Ok(Some(LyricsDocument {
            provider_id: provider_id.to_owned(),
            format: LyricsFormat::Ttml,
            sync_quality: SyncQuality::Unsynchronized,
            timing_provenance: TimingProvenance::Untimed,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: body_dur_ms,
            instrumental: false,
            lines,
            instrumental_intervals: Vec::new(),
            attribution: None,
        }));
    }

    let is_syllable = has_word_sync
        && lines
            .iter()
            .flat_map(|l| l.tokens.iter())
            .any(|t| t.is_syllable);
    let quality = if is_syllable {
        SyncQuality::Syllable
    } else if has_word_sync {
        SyncQuality::Word
    } else {
        SyncQuality::Line
    };

    finalize_document(
        provider_id,
        LyricsFormat::Ttml,
        quality,
        TimingProvenance::GenuineProvider,
        lines,
        body_dur_ms,
    )
    .map(Some)
}

/// Parses QQ Karaoke lines: `[lineStartMs,lineDurMs](wordStartMs,wordDurMs[,0])text`.
pub fn parse_qq_karaoke(
    raw: &str,
    provider_id: &str,
) -> Result<Option<LyricsDocument>, ParseError> {
    check_input_size(raw)?;
    let normalized = normalize_line_endings(raw);
    let mut lines = Vec::new();

    for src in normalized.lines() {
        let trimmed = src.trim();
        let Some(rest) = trimmed.strip_prefix('[') else {
            continue;
        };
        let Some(close_idx) = rest.find(']') else {
            continue;
        };
        let header = &rest[..close_idx];
        let body = &rest[close_idx + 1..];
        let mut h_parts = header.split(',');
        let Some(Ok(line_start)) = h_parts.next().map(str::parse::<u64>) else {
            continue;
        };
        let line_dur = h_parts
            .next()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        if h_parts.next().is_some() {
            continue;
        }

        let mut tokens = Vec::new();
        let mut full_text = String::new();
        let mut idx = 0usize;
        while idx < body.len() {
            if body.as_bytes()[idx] == b'('
                && let Some(end_paren_rel) = body[idx + 1..].find(')')
            {
                let end_paren = idx + 1 + end_paren_rel;
                let inner = &body[idx + 1..end_paren];
                let mut parts = inner.split(',');
                if let (Some(Ok(w_start)), Some(Ok(w_dur))) = (
                    parts.next().map(str::parse::<u64>),
                    parts.next().map(str::parse::<u64>),
                ) {
                    let after = &body[end_paren + 1..];
                    let next_paren = after.find('(').unwrap_or(after.len());
                    let tok_text = decode_basic_entities(&after[..next_paren]);
                    full_text.push_str(&tok_text);
                    if !tok_text.is_empty() {
                        tokens.push(LyricToken {
                            start_ms: w_start,
                            end_ms: (w_dur > 0).then_some(w_start.saturating_add(w_dur)),
                            text: normalize_unicode_nfc_keep_edge_spaces(&tok_text),
                            is_background: false,
                            is_syllable: !tok_text.ends_with(' '),
                        });
                    }
                    idx = end_paren + 1 + next_paren;
                    continue;
                }
            }
            if let Some(ch) = body[idx..].chars().next() {
                full_text.push(ch);
                idx += ch.len_utf8();
            } else {
                break;
            }
        }

        let clean = normalize_unicode_nfc(&full_text);
        if clean.is_empty() || tokens.is_empty() {
            continue;
        }
        if lines.len() >= MAX_LINES {
            return Err(ParseError::TooManyLines);
        }
        let start = line_start.min(tokens[0].start_ms);
        let end = (line_dur > 0).then_some(line_start.saturating_add(line_dur));
        lines.push(LyricLine {
            start_ms: start,
            end_ms: end,
            text: clean,
            transliteration: None,
            translation: None,
            agent: VocalAgent::Unspecified,
            is_background: false,
            tokens,
            tokens_provenance: TimingProvenance::GenuineProvider,
        });
    }

    if lines.is_empty() {
        return Ok(None);
    }

    finalize_document(
        provider_id,
        LyricsFormat::QqKaraoke,
        SyncQuality::Syllable,
        TimingProvenance::GenuineProvider,
        lines,
        None,
    )
    .map(Some)
}

/// Decrypts a Base64-encoded Kugou KRC payload (`krc1` 4-byte header + 16-byte XOR key + zlib stream).
pub fn decrypt_kugou_krc(base64_content: &str) -> Result<String, ParseError> {
    const KUGOU_XOR_KEY: [u8; 16] = [
        0x40, 0x47, 0x61, 0x77, 0x5e, 0x32, 0x74, 0x47, 0x51, 0x36, 0x31, 0x2d, 0xce, 0xd2, 0x6e,
        0x69,
    ];
    let raw = BASE64_STANDARD
        .decode(base64_content.trim())
        .map_err(|_| ParseError::MalformedKrc)?;
    if raw.len() <= 4 || raw.len() > MAX_INPUT_BYTES {
        return Err(ParseError::MalformedKrc);
    }
    let xored: Vec<u8> = raw[4..]
        .iter()
        .enumerate()
        .map(|(i, &b)| b ^ KUGOU_XOR_KEY[i % KUGOU_XOR_KEY.len()])
        .collect();
    let decoder = ZlibDecoder::new(xored.as_slice());
    let mut bounded = decoder.take((MAX_INPUT_BYTES + 1) as u64);
    let mut text = String::new();
    bounded
        .read_to_string(&mut text)
        .map_err(|_| ParseError::MalformedKrc)?;
    if text.len() > MAX_INPUT_BYTES {
        return Err(ParseError::InputTooLarge);
    }
    Ok(text)
}

/// Parses decrypted Kugou KRC text (`[startMs,durMs]<offMs,durMs,0>syllable` + optional `[language:base64]`).
pub fn parse_kugou_krc(
    krc_text: &str,
    provider_id: &str,
) -> Result<Option<LyricsDocument>, ParseError> {
    check_input_size(krc_text)?;
    let normalized = normalize_line_endings(krc_text);
    let mut offset_ms: i64 = 0;
    let mut roman_rows: Vec<String> = Vec::new();
    let mut lines: Vec<LyricLine> = Vec::new();

    for raw in normalized.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || !trimmed.starts_with('[') {
            continue;
        }
        if let Some((tag, val)) = parse_lrc_id_tag(trimmed) {
            if tag.eq_ignore_ascii_case("offset")
                && let Ok(ms) = val.trim().parse::<i64>()
            {
                offset_ms = ms;
            } else if tag.eq_ignore_ascii_case("language")
                && let Ok(bytes) = BASE64_STANDARD.decode(val.trim())
                && let Ok(v) = serde_json::from_slice::<serde_json::Value>(&bytes)
                && let Some(contents) = v.get("content").and_then(|c| c.as_array())
                && let Some(row_arr) = contents
                    .iter()
                    .find(|c| c.get("type").and_then(|t| t.as_i64()) == Some(0))
                    .and_then(|c| c.get("lyricContent"))
                    .and_then(|l| l.as_array())
            {
                roman_rows = row_arr
                    .iter()
                    .map(|row| {
                        row.as_array()
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|s| s.as_str())
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .unwrap_or_default()
                    })
                    .collect();
            }
            continue;
        }

        let Some(close) = trimmed.find(']') else {
            continue;
        };
        let hdr = &trimmed[1..close];
        let mut hp = hdr.split(',');
        let (Some(Ok(raw_start)), Some(Ok(line_dur))) = (
            hp.next().map(str::parse::<u64>),
            hp.next().map(str::parse::<u64>),
        ) else {
            continue;
        };
        let line_start = apply_offset_ms(raw_start, offset_ms);
        let body = &trimmed[close + 1..];

        let mut tokens = Vec::new();
        let mut line_text = String::new();
        let mut pos = 0usize;
        while pos < body.len() {
            if body.as_bytes()[pos] == b'<'
                && let Some(end_angle_rel) = body[pos + 1..].find('>')
            {
                let end_angle = pos + 1 + end_angle_rel;
                let tag_body = &body[pos + 1..end_angle];
                let mut sp = tag_body.split(',');
                if let (Some(Ok(syl_off)), Some(Ok(syl_dur))) = (
                    sp.next().map(str::parse::<u64>),
                    sp.next().map(str::parse::<u64>),
                ) {
                    let rest = &body[end_angle + 1..];
                    let next_tag = rest.find('<').unwrap_or(rest.len());
                    let text_piece = &rest[..next_tag];
                    line_text.push_str(text_piece);
                    if !text_piece.trim().is_empty() {
                        let s_start = line_start.saturating_add(syl_off);
                        tokens.push(LyricToken {
                            start_ms: s_start,
                            end_ms: (syl_dur > 0).then_some(s_start.saturating_add(syl_dur)),
                            text: normalize_unicode_nfc_keep_edge_spaces(text_piece),
                            is_background: false,
                            is_syllable: true,
                        });
                    }
                    pos = end_angle + 1 + next_tag;
                    continue;
                }
            }
            if let Some(ch) = body[pos..].chars().next() {
                line_text.push(ch);
                pos += ch.len_utf8();
            } else {
                break;
            }
        }

        let clean = normalize_unicode_nfc(&line_text);
        if clean.is_empty() || tokens.is_empty() {
            continue;
        }
        if lines.len() >= MAX_LINES {
            return Err(ParseError::TooManyLines);
        }
        let roman = roman_rows
            .get(lines.len())
            .map(|r| r.trim())
            .filter(|r| !r.is_empty())
            .map(normalize_unicode_nfc);

        lines.push(LyricLine {
            start_ms: line_start,
            end_ms: (line_dur > 0).then_some(line_start.saturating_add(line_dur)),
            text: clean,
            transliteration: roman,
            translation: None,
            agent: VocalAgent::Unspecified,
            is_background: false,
            tokens,
            tokens_provenance: TimingProvenance::GenuineProvider,
        });
    }

    if lines.is_empty() {
        return Ok(None);
    }

    finalize_document(
        provider_id,
        LyricsFormat::KugouKrc,
        SyncQuality::Syllable,
        TimingProvenance::GenuineProvider,
        lines,
        None,
    )
    .map(Some)
}

/// Normalizes line ordering, fills safe non-destructive missing `end_ms`, filters edge credit lines,
/// and computes genuine instrumental intervals while preserving legitimate overlapping vocals.
pub fn finalize_document(
    provider_id: &str,
    format: LyricsFormat,
    sync_quality: SyncQuality,
    timing_provenance: TimingProvenance,
    mut lines: Vec<LyricLine>,
    duration_ms: Option<u64>,
) -> Result<LyricsDocument, ParseError> {
    if lines.len() > MAX_LINES {
        return Err(ParseError::TooManyLines);
    }

    lines.sort_by_key(|l| l.start_ms);

    // Strip leading/trailing metadata credit banners only if at least one genuine lyric remains.
    let filtered = strip_edge_credit_lines(&lines);
    if !filtered.is_empty() {
        lines = filtered;
    }

    for i in 0..lines.len() {
        // Fill missing token end_ms sequentially from sibling tokens.
        if !lines[i].tokens.is_empty() {
            let line_end_hint = lines[i].end_ms;
            let len = lines[i].tokens.len();
            for j in 0..len {
                if lines[i].tokens[j].end_ms.is_none() {
                    let start = lines[i].tokens[j].start_ms;
                    let inferred_end = if j + 1 < len {
                        lines[i].tokens[j + 1].start_ms.max(start)
                    } else {
                        line_end_hint
                            .filter(|&e| e >= start)
                            .unwrap_or_else(|| start.saturating_add(600))
                    };
                    lines[i].tokens[j].end_ms = Some(inferred_end);
                }
            }
        }

        // Fill missing line end_ms from next distinct start_ms without overwriting overlaps.
        if lines[i].end_ms.is_none() {
            let start = lines[i].start_ms;
            let token_end = lines[i]
                .tokens
                .iter()
                .filter_map(|t| t.end_ms)
                .max()
                .filter(|&e| e >= start);
            let next_distinct = lines[i + 1..]
                .iter()
                .find(|next| next.start_ms > start)
                .map(|next| next.start_ms);
            lines[i].end_ms = match (token_end, next_distinct) {
                (Some(te), Some(nd)) => Some(te.min(nd)),
                (Some(te), None) => Some(te),
                (None, Some(nd)) => Some(nd),
                (None, None) => Some(
                    duration_ms
                        .filter(|&d| d >= start)
                        .unwrap_or_else(|| start.saturating_add(DEFAULT_LAST_LINE_DURATION_MS)),
                ),
            };
        }
    }

    let instrumental_intervals = compute_instrumental_intervals(&lines, duration_ms);

    Ok(LyricsDocument {
        provider_id: provider_id.to_owned(),
        format,
        sync_quality,
        timing_provenance,
        match_confidence: 1.0,
        matched_title: None,
        matched_artist: None,
        matched_duration_ms: duration_ms,
        instrumental: false,
        lines,
        instrumental_intervals,
        attribution: None,
    })
}

fn compute_instrumental_intervals(
    lines: &[LyricLine],
    duration_ms: Option<u64>,
) -> Vec<InstrumentalInterval> {
    if lines.is_empty() {
        return Vec::new();
    }
    let mut intervals = Vec::new();
    if lines[0].start_ms >= MIN_INSTRUMENTAL_GAP_MS.saturating_add(2_000) {
        intervals.push(InstrumentalInterval {
            start_ms: 0,
            end_ms: lines[0].start_ms,
        });
    }

    let mut active_end = lines[0].effective_end_ms(DEFAULT_LAST_LINE_DURATION_MS);
    for line in &lines[1..] {
        if line.start_ms > active_end
            && line.start_ms.saturating_sub(active_end) >= MIN_INSTRUMENTAL_GAP_MS
        {
            intervals.push(InstrumentalInterval {
                start_ms: active_end,
                end_ms: line.start_ms,
            });
        }
        let end = line.effective_end_ms(DEFAULT_LAST_LINE_DURATION_MS);
        active_end = active_end.max(end);
    }

    if let Some(total_dur) = duration_ms
        && total_dur > active_end
        && total_dur.saturating_sub(active_end) >= MIN_INSTRUMENTAL_GAP_MS
    {
        intervals.push(InstrumentalInterval {
            start_ms: active_end,
            end_ms: total_dur,
        });
    }
    intervals
}

fn strip_edge_credit_lines(lines: &[LyricLine]) -> Vec<LyricLine> {
    const CREDIT_PREFIXES: &[&str] = &[
        "lyrics by:",
        "lyricist:",
        "written by:",
        "composed by:",
        "composer:",
        "produced by:",
        "producer:",
        "arranged by:",
        "mixed by:",
        "mastered by:",
        "作词:",
        "作曲:",
        "编曲:",
        "制作人:",
        "词:",
        "曲:",
        "作词：",
        "作曲：",
        "编曲：",
    ];
    let total = lines.len();
    lines
        .iter()
        .enumerate()
        .filter(|(idx, line)| {
            let is_edge = *idx < 4 || *idx + 3 >= total;
            if !is_edge {
                return true;
            }
            let low = line.text.trim().to_ascii_lowercase();
            !CREDIT_PREFIXES.iter().any(|p| low.starts_with(p))
        })
        .map(|(_, line)| line.clone())
        .collect()
}

fn normalize_line_endings(raw: &str) -> String {
    let stripped = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut s = stripped.replace("\r\n", "\n").replace('\r', "\n");
    if s.contains("\\n") && !s.contains('\n') {
        s = s.replace("\\r\\n", "\n").replace("\\n", "\n");
    }
    s
}

fn normalize_unicode_nfc_keep_edge_spaces(text: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    text.nfc().collect()
}

fn collapse_inner_ws_nfc(text: &str) -> String {
    normalize_unicode_nfc_keep_edge_spaces(text)
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_instrumental_marker(text: &str) -> bool {
    matches!(
        text.trim().to_ascii_lowercase().as_str(),
        "instrumental" | "[instrumental]" | "(instrumental)" | "♪" | "♫"
    )
}

fn is_parenthetical_bg(text: &str) -> bool {
    let t = text.trim();
    t.len() >= 3 && t.starts_with('(') && t.ends_with(')')
}

fn parse_lrc_id_tag(line: &str) -> Option<(&str, &str)> {
    let inner = line.strip_prefix('[')?.strip_suffix(']')?;
    let (key, val) = inner.split_once(':')?;
    if !key.is_empty() && key.len() <= 16 && key.chars().all(|c| c.is_ascii_alphabetic()) {
        Some((key, val))
    } else {
        None
    }
}

fn extract_leading_or_inline_lrc_timestamps(line: &str) -> (Vec<u64>, String) {
    let mut timestamps = Vec::new();
    let mut clean = String::with_capacity(line.len());
    let mut i = 0usize;
    while i < line.len() {
        if line.as_bytes()[i] == b'['
            && let Some((ms, next_idx)) = parse_bracket_timestamp_at(line, i, b'[', b']')
        {
            timestamps.push(ms);
            i = next_idx;
            continue;
        }
        if let Some(ch) = line[i..].chars().next() {
            clean.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    (timestamps, clean)
}

fn parse_enhanced_lrc_tokens(body: &str, offset_ms: i64) -> Option<Vec<LyricToken>> {
    let mut marks: Vec<(usize, usize, u64)> = Vec::new();
    let mut i = 0usize;
    while i < body.len() {
        if body.as_bytes()[i] == b'<'
            && let Some((ms, next_idx)) = parse_bracket_timestamp_at(body, i, b'<', b'>')
        {
            marks.push((i, next_idx, apply_offset_ms(ms, offset_ms)));
            i = next_idx;
            continue;
        }
        if let Some(ch) = body[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    if marks.is_empty() {
        return None;
    }

    let mut tokens = Vec::with_capacity(marks.len());
    let mut trailing_end: Option<u64> = None;

    for (idx, &(tag_start, tag_end, start_ms)) in marks.iter().enumerate() {
        if idx == 0 && !body[..tag_start].trim().is_empty() {
            let lead = &body[..tag_start];
            tokens.push(LyricToken {
                start_ms,
                end_ms: Some(start_ms),
                text: normalize_unicode_nfc_keep_edge_spaces(lead),
                is_background: false,
                is_syllable: false,
            });
        }
        let next_start = marks.get(idx + 1).map(|m| m.0).unwrap_or(body.len());
        let slice = &body[tag_end..next_start];
        if !slice.is_empty() {
            tokens.push(LyricToken {
                start_ms,
                end_ms: None,
                text: normalize_unicode_nfc_keep_edge_spaces(slice),
                is_background: false,
                is_syllable: !slice.ends_with(' '),
            });
            trailing_end = None;
        } else if idx + 1 == marks.len() && !tokens.is_empty() {
            trailing_end = Some(start_ms);
        }
    }

    for j in 0..tokens.len().saturating_sub(1) {
        if tokens[j].end_ms.is_none() {
            let next_start = tokens[j + 1].start_ms;
            if next_start >= tokens[j].start_ms {
                tokens[j].end_ms = Some(next_start);
            }
        }
    }
    if let (Some(last), Some(end_ms)) = (tokens.last_mut(), trailing_end)
        && last.end_ms.is_none()
        && end_ms >= last.start_ms
    {
        last.end_ms = Some(end_ms);
    }

    (!tokens.is_empty()).then_some(tokens)
}

/// Parses `[mm:ss.xx]`, `[hh:mm:ss.xxx]`, or `<mm:ss.xx>` starting at byte index `start`.
fn parse_bracket_timestamp_at(s: &str, start: usize, open: u8, close: u8) -> Option<(u64, usize)> {
    let bytes = s.as_bytes();
    if bytes.get(start) != Some(&open) {
        return None;
    }
    let rel_end = bytes[start + 1..].iter().position(|&b| b == close)?;
    let end = start + 1 + rel_end;
    let inner = s[start + 1..end].trim();
    if inner.is_empty() {
        return None;
    }
    let ms = parse_lrc_clock_value(inner)?;
    Some((ms, end + 1))
}

fn parse_lrc_clock_value(inner: &str) -> Option<u64> {
    let parts: Vec<&str> = inner.split(':').collect();
    match parts.len() {
        2 => {
            let mins: u64 = parts[0].trim().parse().ok()?;
            parse_sec_and_frac(parts[1].trim())
                .map(|ms| mins.saturating_mul(60_000).saturating_add(ms))
        }
        3 => {
            // Distinguish `hh:mm:ss.xx` (last part contains '.') vs `mm:ss:cc` (3 integer components).
            if parts[2].contains('.') {
                let hrs: u64 = parts[0].trim().parse().ok()?;
                let mins: u64 = parts[1].trim().parse().ok()?;
                parse_sec_and_frac(parts[2].trim()).map(|ms| {
                    hrs.saturating_mul(3_600_000)
                        .saturating_add(mins.saturating_mul(60_000))
                        .saturating_add(ms)
                })
            } else {
                let mins: u64 = parts[0].trim().parse().ok()?;
                let secs: u64 = parts[1].trim().parse().ok()?;
                let frac_ms = parse_frac_ms(parts[2].trim())?;
                Some(
                    mins.saturating_mul(60_000)
                        .saturating_add(secs.saturating_mul(1_000))
                        .saturating_add(frac_ms),
                )
            }
        }
        _ => None,
    }
}

fn parse_sec_and_frac(s: &str) -> Option<u64> {
    if let Some((sec_str, frac_str)) = s.split_once('.') {
        let secs: u64 = sec_str.parse().ok()?;
        let frac_ms = parse_frac_ms(frac_str)?;
        Some(secs.saturating_mul(1_000).saturating_add(frac_ms))
    } else {
        let secs: u64 = s.parse().ok()?;
        Some(secs.saturating_mul(1_000))
    }
}

fn parse_frac_ms(frac: &str) -> Option<u64> {
    if frac.is_empty() || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    match frac.len() {
        1 => frac.parse::<u64>().ok().map(|v| v * 100),
        2 => frac.parse::<u64>().ok().map(|v| v * 10),
        _ => frac[..3].parse::<u64>().ok(),
    }
}

/// Parses TTML timestamps: `ms`, `s`, `m`, `h`, `t` (ticks), `hh:mm:ss.fff`, `mm:ss.fff`, or float seconds.
pub fn parse_ttml_time(raw: &str, tick_rate: u64) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Some(ms_str) = s.strip_suffix("ms") {
        let v = ms_str.trim().parse::<f64>().ok()?;
        return v.is_finite().then(|| v.max(0.0).round() as u64);
    }
    if let Some(sec_str) = s.strip_suffix('s') {
        let v = sec_str.trim().parse::<f64>().ok()?;
        return v.is_finite().then(|| (v.max(0.0) * 1000.0).round() as u64);
    }
    if let Some(min_str) = s.strip_suffix('m') {
        let v = min_str.trim().parse::<f64>().ok()?;
        return v
            .is_finite()
            .then(|| (v.max(0.0) * 60_000.0).round() as u64);
    }
    if let Some(hr_str) = s.strip_suffix('h') {
        let v = hr_str.trim().parse::<f64>().ok()?;
        return v
            .is_finite()
            .then(|| (v.max(0.0) * 3_600_000.0).round() as u64);
    }
    if let Some(t_str) = s.strip_suffix('t') {
        let ticks = t_str.trim().parse::<f64>().ok()?;
        let rate = tick_rate.max(1) as f64;
        return ticks
            .is_finite()
            .then(|| ((ticks.max(0.0) / rate) * 1000.0).round() as u64);
    }

    let parts: Vec<&str> = s.split(':').collect();
    match parts.len() {
        1 => {
            let v = parts[0].parse::<f64>().ok()?;
            v.is_finite().then(|| (v.max(0.0) * 1000.0).round() as u64)
        }
        2 => {
            let mins = parts[0].parse::<u64>().ok()?;
            let secs = parts[1].parse::<f64>().ok()?;
            secs.is_finite().then(|| {
                mins.saturating_mul(60_000)
                    .saturating_add((secs.max(0.0) * 1000.0).round() as u64)
            })
        }
        3 => {
            let hrs = parts[0].parse::<u64>().ok()?;
            let mins = parts[1].parse::<u64>().ok()?;
            let secs = parts[2].parse::<f64>().ok()?;
            secs.is_finite().then(|| {
                hrs.saturating_mul(3_600_000)
                    .saturating_add(mins.saturating_mul(60_000))
                    .saturating_add((secs.max(0.0) * 1000.0).round() as u64)
            })
        }
        _ => None,
    }
}

fn local_name(raw: &[u8]) -> &[u8] {
    match raw.iter().rposition(|&b| b == b':') {
        Some(idx) => &raw[idx + 1..],
        None => raw,
    }
}

fn attr_val(elem: &quick_xml::events::BytesStart<'_>, key: &[u8]) -> Option<String> {
    let want_prefixed = key.contains(&b':');
    for attr in elem.attributes().flatten() {
        let raw_key = attr.key.as_ref();
        let exact = raw_key == key;
        let local_eq = !want_prefixed && local_name(raw_key) == local_name(key);
        if exact || local_eq {
            return attr.unescape_value().ok().map(|v| v.into_owned());
        }
    }
    None
}

fn classify_ttml_agent(id: &str, kind: Option<&str>, existing_len: usize) -> VocalAgent {
    let low = id.to_ascii_lowercase();
    if low == "v1" || (existing_len == 0 && !low.contains("other")) {
        VocalAgent::Main
    } else if low == "v2" || kind.is_some_and(|k| k.eq_ignore_ascii_case("other")) {
        VocalAgent::Alternate
    } else if low.contains("both") || low.contains("all") {
        VocalAgent::Unison
    } else {
        VocalAgent::Custom(id.to_owned())
    }
}

fn resolve_ttml_agent(id: &str, agents: &HashMap<String, VocalAgent>) -> VocalAgent {
    if let Some(known) = agents.get(id) {
        return known.clone();
    }
    let low = id.to_ascii_lowercase();
    if low == "v1" || low.ends_with("1") {
        VocalAgent::Main
    } else if low == "v2" || low.ends_with("2") {
        VocalAgent::Alternate
    } else if low.contains("both") || low.contains("all") {
        VocalAgent::Unison
    } else {
        VocalAgent::Custom(id.to_owned())
    }
}

fn decode_basic_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_owned();
    }
    s.replace("&nbsp;", " ")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&#39;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_multi_timestamp_out_of_order_and_offset_lrc() {
        let lrc = "\
[ti:Test Song]
[offset:500]
[00:20.00]Second line
[00:10.00][00:30.00]Repeated chorus line
[00:10.00](ooh)
";
        let doc = parse_lrc(lrc, "test").unwrap().unwrap();
        assert_eq!(doc.sync_quality, SyncQuality::Line);
        assert_eq!(doc.lines.len(), 4);
        assert_eq!(doc.lines[0].start_ms, 10_500);
        assert_eq!(doc.lines[1].start_ms, 10_500);
        assert!(doc.lines[1].is_background);
        assert_eq!(doc.lines[2].start_ms, 20_500);
        assert_eq!(doc.lines[3].start_ms, 30_500);
    }

    #[test]
    fn parses_enhanced_lrc_and_trailing_end_tag() {
        let lrc = "[00:05.00]<00:05.00>Hello <00:05.45>world<00:06.10>\n";
        let doc = parse_lrc(lrc, "test").unwrap().unwrap();
        assert_eq!(doc.sync_quality, SyncQuality::Word);
        assert_eq!(doc.timing_provenance, TimingProvenance::GenuineProvider);
        assert_eq!(doc.lines[0].tokens.len(), 2);
        assert_eq!(doc.lines[0].tokens[0].text, "Hello ");
        assert_eq!(doc.lines[0].tokens[0].start_ms, 5_000);
        assert_eq!(doc.lines[0].tokens[0].end_ms, Some(5_450));
        assert_eq!(doc.lines[0].tokens[1].text, "world");
        assert_eq!(doc.lines[0].tokens[1].end_ms, Some(6_100));
    }

    #[test]
    fn parses_ttml_with_duet_bg_roman_translation_and_bounds() {
        let ttml = r#"
<tt xmlns="http://www.w3.org/ns/ttml" xmlns:ttm="http://www.w3.org/ns/ttml#metadata">
  <head><metadata><ttm:agent xml:id="v1" type="person"/><ttm:agent xml:id="v2" type="other"/></metadata></head>
  <body dur="03:00.000">
    <div>
      <p begin="00:10.000" end="00:13.000" ttm:agent="v1">
        <span begin="00:10.000" end="00:11.200">夜に</span><span begin="00:11.200" end="00:13.000">駆ける</span>
        <span ttm:role="x-roman">Yoru ni kakeru</span>
        <span ttm:role="x-translation">Racing into the night</span>
        <span ttm:role="x-bg" begin="00:12.000" end="00:13.500"> (Ah)</span>
      </p>
      <p begin="00:25.000" end="00:28.000" ttm:agent="v2" ttm:role="x-bg">Ooh yeah</p>
    </div>
  </body>
</tt>"#;
        let doc = parse_ttml(ttml, "lastwave").unwrap().unwrap();
        assert_eq!(doc.format, LyricsFormat::Ttml);
        assert_eq!(doc.sync_quality, SyncQuality::Syllable);
        assert_eq!(doc.lines.len(), 2);
        assert_eq!(doc.lines[0].agent, VocalAgent::Main);
        assert_eq!(
            doc.lines[0].transliteration.as_deref(),
            Some("Yoru ni kakeru")
        );
        assert_eq!(
            doc.lines[0].translation.as_deref(),
            Some("Racing into the night")
        );
        assert_eq!(doc.lines[0].tokens.len(), 3);
        assert!(doc.lines[0].tokens[2].is_background);
        assert_eq!(doc.lines[1].agent, VocalAgent::Alternate);
        assert!(doc.lines[1].is_background);
        assert!(!doc.instrumental_intervals.is_empty());
    }

    #[test]
    fn malformed_ttml_and_depth_limit_never_crash() {
        let mut deep = String::new();
        for _ in 0..80 {
            deep.push_str("<p>");
        }
        deep.push_str("hi");
        for _ in 0..80 {
            deep.push_str("</p>");
        }
        assert!(matches!(
            parse_ttml(&deep, "x"),
            Err(ParseError::XmlDepthExceeded)
        ));
        assert!(
            parse_lrc("[99:99:invalid]oops\n[bad", "x")
                .unwrap()
                .is_none()
        );
    }
}
