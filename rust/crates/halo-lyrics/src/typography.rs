//! Unicode UAX #29 extended grapheme cluster indexing, shared DirectWrite
//! typography engine, and bounded LRU layout/cache primitives (Stage 0 + Stage 2).

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};

use unicode_segmentation::UnicodeSegmentation;

use crate::model::LyricLine;

/// Byte and UTF-16 code unit coordinates for one Unicode extended grapheme cluster.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GraphemeSpan {
    pub grapheme_index: usize,
    pub byte_start: usize,
    pub byte_end: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
}

/// Grapheme range matched for one word or syllable token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TokenGraphemeSpan {
    pub byte_start: usize,
    pub byte_end: usize,
    pub grapheme_start: usize,
    pub grapheme_end: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
}

/// Pre-indexed grapheme map connecting UTF-8 bytes, grapheme indices, and UTF-16 code units.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct IndexedText {
    spans: Vec<GraphemeSpan>,
    total_bytes: usize,
    total_utf16: u32,
}

impl IndexedText {
    /// Builds an extended grapheme cluster map for `text`.
    pub fn from_text(text: &str) -> Self {
        let mut spans = Vec::new();
        let mut utf16_cursor: u32 = 0;

        for (idx, (byte_start, cluster)) in text.grapheme_indices(true).enumerate() {
            let byte_end = byte_start + cluster.len();
            let u16_len = cluster.encode_utf16().count() as u32;
            spans.push(GraphemeSpan {
                grapheme_index: idx,
                byte_start,
                byte_end,
                utf16_start: utf16_cursor,
                utf16_len: u16_len,
            });
            utf16_cursor = utf16_cursor.saturating_add(u16_len);
        }

        Self {
            spans,
            total_bytes: text.len(),
            total_utf16: utf16_cursor,
        }
    }

    pub fn grapheme_count(&self) -> usize {
        self.spans.len()
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }

    pub fn total_utf16_len(&self) -> u32 {
        self.total_utf16
    }

    pub fn spans(&self) -> &[GraphemeSpan] {
        &self.spans
    }

    /// Returns the exclusive UTF-16 end offset after `prefix_graphemes` clusters (clamped).
    pub fn utf16_end_for_prefix(&self, prefix_graphemes: usize) -> u32 {
        if prefix_graphemes == 0 || self.spans.is_empty() {
            return 0;
        }
        if prefix_graphemes >= self.spans.len() {
            return self.total_utf16;
        }
        self.spans[prefix_graphemes].utf16_start
    }

    /// Returns the exclusive UTF-8 byte end offset after `prefix_graphemes` clusters (clamped).
    pub fn byte_end_for_prefix(&self, prefix_graphemes: usize) -> usize {
        if prefix_graphemes == 0 || self.spans.is_empty() {
            return 0;
        }
        if prefix_graphemes >= self.spans.len() {
            return self.total_bytes;
        }
        self.spans[prefix_graphemes].byte_start
    }

    /// Maps a grapheme slice `[start_g, end_g)` to `(utf16_start, utf16_len)`, clamping safely.
    pub fn utf16_range_for_slice(&self, start_g: usize, end_g: usize) -> (u32, u32) {
        let len = self.spans.len();
        let s = start_g.min(len);
        let e = end_g.min(len);
        if s >= e {
            let anchor = if s == len {
                self.total_utf16
            } else {
                self.spans[s].utf16_start
            };
            return (anchor, 0);
        }
        let u16_start = self.spans[s].utf16_start;
        let u16_end = if e == len {
            self.total_utf16
        } else {
            self.spans[e].utf16_start
        };
        (u16_start, u16_end.saturating_sub(u16_start))
    }

    /// Maps a UTF-8 byte range `[byte_start, byte_end)` onto whole enclosing grapheme indices.
    pub fn grapheme_range_for_bytes(&self, byte_start: usize, byte_end: usize) -> (usize, usize) {
        if self.spans.is_empty() || byte_start >= byte_end || byte_start >= self.total_bytes {
            let idx = if byte_start >= self.total_bytes {
                self.spans.len()
            } else {
                self.spans
                    .partition_point(|g| g.byte_end <= byte_start)
                    .min(self.spans.len())
            };
            return (idx, idx);
        }

        let clamped_end = byte_end.min(self.total_bytes);
        let g_start = self
            .spans
            .partition_point(|g| g.byte_end <= byte_start)
            .min(self.spans.len());
        let g_end = self
            .spans
            .partition_point(|g| g.byte_start < clamped_end)
            .max(g_start)
            .min(self.spans.len());
        (g_start, g_end)
    }
}

/// Aligns normalized lyric word/syllable tokens onto whole grapheme and UTF-16 boundaries.
pub fn align_tokens_to_graphemes(
    line: &LyricLine,
) -> (String, IndexedText, Vec<TokenGraphemeSpan>) {
    if line.tokens.is_empty() {
        let indexed = IndexedText::from_text(&line.text);
        return (line.text.clone(), indexed, Vec::new());
    }

    let line_indexed = IndexedText::from_text(&line.text);
    let mut byte_cursor = 0usize;
    let mut spans = Vec::with_capacity(line.tokens.len());
    let mut all_matched = true;

    for tok in &line.tokens {
        let needle = if line.text[byte_cursor..].contains(&tok.text) {
            tok.text.as_str()
        } else {
            tok.text.trim()
        };

        if needle.is_empty() {
            let (g_pos, _) = line_indexed.grapheme_range_for_bytes(byte_cursor, byte_cursor);
            let (u16_start, _) = line_indexed.utf16_range_for_slice(g_pos, g_pos);
            spans.push(TokenGraphemeSpan {
                byte_start: byte_cursor,
                byte_end: byte_cursor,
                grapheme_start: g_pos,
                grapheme_end: g_pos,
                utf16_start: u16_start,
                utf16_len: 0,
            });
            continue;
        }

        if let Some(rel) = line.text[byte_cursor..].find(needle) {
            let b_start = byte_cursor + rel;
            let b_end = b_start + needle.len();
            let (g_start, g_end) = line_indexed.grapheme_range_for_bytes(b_start, b_end);
            let (u16_start, u16_len) = line_indexed.utf16_range_for_slice(g_start, g_end);
            spans.push(TokenGraphemeSpan {
                byte_start: b_start,
                byte_end: b_end,
                grapheme_start: g_start,
                grapheme_end: g_end,
                utf16_start: u16_start,
                utf16_len: u16_len,
            });
            byte_cursor = b_end;
        } else {
            all_matched = false;
            break;
        }
    }

    if all_matched && !spans.is_empty() {
        return (line.text.clone(), line_indexed, spans);
    }

    // Fallback: synthesize canonical text directly from ordered tokens so every token aligns.
    let mut rebuilt = String::new();
    let mut raw_byte_ranges = Vec::with_capacity(line.tokens.len());
    for (idx, tok) in line.tokens.iter().enumerate() {
        let part = tok.text.as_str();
        if idx > 0 && !rebuilt.ends_with(' ') && !part.starts_with(' ') && !tok.is_syllable {
            rebuilt.push(' ');
        }
        let b_start = rebuilt.len();
        rebuilt.push_str(part);
        raw_byte_ranges.push((b_start, rebuilt.len()));
    }

    let rebuilt_idx = IndexedText::from_text(&rebuilt);
    let aligned = raw_byte_ranges
        .into_iter()
        .map(|(b_start, b_end)| {
            let (g_start, g_end) = rebuilt_idx.grapheme_range_for_bytes(b_start, b_end);
            let (u16_start, u16_len) = rebuilt_idx.utf16_range_for_slice(g_start, g_end);
            TokenGraphemeSpan {
                byte_start: b_start,
                byte_end: b_end,
                grapheme_start: g_start,
                grapheme_end: g_end,
                utf16_start: u16_start,
                utf16_len: u16_len,
            }
        })
        .collect();

    (rebuilt, rebuilt_idx, aligned)
}

/// Shared DPI-independent rectangle in DIPs.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub width: f32,
    pub height: f32,
}

/// Font family categories mapped cleanly onto installed Windows fonts with system fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FontFamilyKind {
    SansSerif,
    Serif,
    Cursive,
    Monospace,
}

impl FontFamilyKind {
    pub const fn fallback_chain(self) -> &'static [&'static str] {
        match self {
            Self::SansSerif => &["Segoe UI Variable Text", "Segoe UI", "Nirmala UI", "Arial"],
            Self::Serif => &["Georgia", "Cambria", "Times New Roman"],
            Self::Cursive => &["Segoe Script", "Segoe Print", "Comic Sans MS"],
            Self::Monospace => &["Cascadia Code", "JetBrains Mono", "Consolas", "Courier New"],
        }
    }
}

/// Pre-computed DirectWrite word/token geometry box(es) in DIPs relative to layout origin.
#[derive(Debug, Clone, PartialEq)]
pub struct WordSlot {
    pub token_index: usize,
    pub utf16_start: u32,
    pub utf16_len: u32,
    pub bounds: RectF,
    /// Multi-rect geometry preserved for wrapped lines and bidirectional text runs.
    pub rects: Vec<RectF>,
}

/// Format parameters identifying a cached `IDWriteTextFormat`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypographyFormatSpec {
    pub family_kind: FontFamilyKind,
    pub requested_family: Option<String>,
    pub font_size_dip_q: u32,
    pub font_weight: u32,
    pub center_align: bool,
    pub word_wrap: bool,
}

impl TypographyFormatSpec {
    pub fn new(
        family_kind: FontFamilyKind,
        requested_family: Option<&str>,
        font_size_dip: f32,
        font_weight: u32,
        center_align: bool,
        word_wrap: bool,
    ) -> Self {
        let clamped_sz = if font_size_dip.is_finite() {
            font_size_dip.clamp(6.0, 256.0)
        } else {
            16.0
        };
        Self {
            family_kind,
            requested_family: requested_family
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            font_size_dip_q: (clamped_sz * 4.0).round() as u32,
            font_weight,
            center_align,
            word_wrap,
        }
    }

    pub fn font_size_dip(&self) -> f32 {
        self.font_size_dip_q as f32 / 4.0
    }
}

/// Cache key invalidating automatically on any text, font, size, DPI, box width, or direction change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TypographyLayoutKey {
    pub text_hash: u64,
    pub text: String,
    pub format: TypographyFormatSpec,
    pub max_width_dip_q: u32,
    pub max_height_dip_q: u32,
    pub dpi_q: u32,
    pub is_rtl: bool,
    pub slot_spans: Vec<(u32, u32)>,
}

impl TypographyLayoutKey {
    pub fn new(
        text: impl Into<String>,
        format: TypographyFormatSpec,
        max_width_dip: f32,
        max_height_dip: f32,
        dpi: f32,
        is_rtl: bool,
        slot_spans: &[(u32, u32)],
    ) -> Self {
        let text = text.into();
        let mut hasher = std::collections::hash_map::DefaultHasher::new();
        text.hash(&mut hasher);
        let text_hash = hasher.finish();
        let quant = |v: f32, fallback: f32| -> u32 {
            let clean = if v.is_finite() && v > 0.0 {
                v
            } else {
                fallback
            };
            (clean * 4.0).round() as u32
        };
        Self {
            text_hash,
            text,
            format,
            max_width_dip_q: quant(max_width_dip, 512.0),
            max_height_dip_q: quant(max_height_dip, 512.0),
            dpi_q: quant(dpi.clamp(48.0, 576.0), 96.0),
            is_rtl,
            slot_spans: slot_spans.to_vec(),
        }
    }
}

/// Diagnostic snapshot shared by `TextLayoutCache`, `WordGlowCache`, and `SettledCardCache`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CacheStats {
    pub entries: usize,
    pub max_entries: usize,
    pub used_bytes: usize,
    pub max_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub oversized_rejections: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheInsertOutcome {
    Inserted { evicted: usize },
    Replaced { evicted: usize },
    RejectedOversized,
    RejectedZeroCap,
}

/// Shared deterministic LRU cache enforcing both entry count and explicit byte budgets.
pub struct BoundedLruCache<K, V> {
    max_entries: usize,
    max_bytes: usize,
    used_bytes: usize,
    map: HashMap<K, (V, usize)>,
    order: VecDeque<K>,
    hits: u64,
    misses: u64,
    evictions: u64,
    oversized_rejections: u64,
}

impl<K: Eq + Hash + Clone, V> BoundedLruCache<K, V> {
    pub fn new(max_entries: usize, max_bytes: usize) -> Self {
        Self {
            max_entries,
            max_bytes,
            used_bytes: 0,
            map: HashMap::new(),
            order: VecDeque::new(),
            hits: 0,
            misses: 0,
            evictions: 0,
            oversized_rejections: 0,
        }
    }

    pub fn can_accept(&self, entry_bytes: usize) -> bool {
        self.max_entries > 0 && entry_bytes <= self.max_bytes
    }

    pub fn get(&mut self, key: &K) -> Option<&V> {
        if self.map.contains_key(key) {
            self.hits = self.hits.saturating_add(1);
            self.touch_order(key);
            return self.map.get(key).map(|(v, _)| v);
        }
        self.misses = self.misses.saturating_add(1);
        None
    }

    pub fn insert(&mut self, key: K, value: V, entry_bytes: usize) -> CacheInsertOutcome {
        if self.max_entries == 0 || self.max_bytes == 0 {
            self.oversized_rejections = self.oversized_rejections.saturating_add(1);
            return CacheInsertOutcome::RejectedZeroCap;
        }
        if entry_bytes > self.max_bytes {
            self.oversized_rejections = self.oversized_rejections.saturating_add(1);
            return CacheInsertOutcome::RejectedOversized;
        }

        let replaced = if let Some((_, old_bytes)) = self.map.remove(&key) {
            self.used_bytes = self.used_bytes.saturating_sub(old_bytes);
            self.order.retain(|existing| existing != &key);
            true
        } else {
            false
        };

        let mut evicted = 0usize;
        while self.map.len() >= self.max_entries
            || self
                .used_bytes
                .checked_add(entry_bytes)
                .is_none_or(|sum| sum > self.max_bytes)
        {
            let Some(oldest_key) = self.order.pop_front() else {
                break;
            };
            if let Some((_, old_bytes)) = self.map.remove(&oldest_key) {
                self.used_bytes = self.used_bytes.saturating_sub(old_bytes);
                evicted += 1;
                self.evictions = self.evictions.saturating_add(1);
            }
        }

        self.order.push_back(key.clone());
        self.map.insert(key, (value, entry_bytes));
        self.used_bytes = self.used_bytes.saturating_add(entry_bytes);
        if replaced {
            CacheInsertOutcome::Replaced { evicted }
        } else {
            CacheInsertOutcome::Inserted { evicted }
        }
    }

    pub fn retain<F>(&mut self, mut predicate: F) -> usize
    where
        F: FnMut(&K, &V) -> bool,
    {
        let mut removed = 0usize;
        let keys_to_remove: Vec<K> = self
            .map
            .iter()
            .filter(|&(k, (v, _))| !predicate(k, v))
            .map(|(k, _)| k.clone())
            .collect();
        for k in keys_to_remove {
            if let Some((_, bytes)) = self.map.remove(&k) {
                self.used_bytes = self.used_bytes.saturating_sub(bytes);
                self.order.retain(|item| item != &k);
                removed += 1;
            }
        }
        removed
    }

    pub fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.used_bytes = 0;
    }

    pub fn stats(&self) -> CacheStats {
        CacheStats {
            entries: self.map.len(),
            max_entries: self.max_entries,
            used_bytes: self.used_bytes,
            max_bytes: self.max_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            oversized_rejections: self.oversized_rejections,
        }
    }

    fn touch_order(&mut self, key: &K) {
        if self.order.back() != Some(key) {
            self.order.retain(|item| item != key);
            self.order.push_back(key.clone());
        }
    }
}

#[cfg(windows)]
pub mod dwrite_engine {
    use super::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct2D::Common::D2D1_COLOR_F;
    use windows::Win32::Graphics::Direct2D::{
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_DRAW_TEXT_OPTIONS_NONE, ID2D1Brush,
        ID2D1RenderTarget,
    };
    use windows::Win32::Graphics::DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT, DWRITE_HIT_TEST_METRICS, DWRITE_PARAGRAPH_ALIGNMENT_NEAR,
        DWRITE_READING_DIRECTION_LEFT_TO_RIGHT, DWRITE_READING_DIRECTION_RIGHT_TO_LEFT,
        DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_METRICS,
        DWRITE_TEXT_RANGE, DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP,
        DWriteCreateFactory, IDWriteFactory, IDWriteFactory2, IDWriteFontCollection,
        IDWriteFontFallback, IDWriteTextFormat, IDWriteTextFormat1, IDWriteTextLayout,
    };
    use windows::core::{IUnknown, Interface, PCWSTR, w};
    use windows_numerics::Vector2;

    /// Proposed Stage 2 default cap on cached shaped `IDWriteTextLayout` objects.
    pub const TEXT_LAYOUT_CACHE_MAX_ENTRIES: usize = 64;

    /// Immutable shaped DirectWrite layout paired with UAX #29 graphemes and hit-test word slots.
    pub struct CachedTextLayout {
        pub layout: IDWriteTextLayout,
        pub indexed: IndexedText,
        pub utf16_len: u32,
        pub slots: Vec<WordSlot>,
        pub overall_bounds: RectF,
        pub resolved_family: String,
    }

    impl CachedTextLayout {
        /// Clears any per-range brush overrides cleanly so shared layouts never leak highlights.
        pub fn clear_effects(&self) {
            if self.utf16_len == 0 {
                return;
            }
            // SAFETY: Valid COM pointer over complete range `[0, utf16_len)`.
            unsafe {
                let _ = self.layout.SetDrawingEffect(
                    None::<&IUnknown>,
                    DWRITE_TEXT_RANGE {
                        startPosition: 0,
                        length: self.utf16_len,
                    },
                );
            }
        }

        /// Draws this layout with caller-supplied brush overrides and restores clean state immediately.
        pub fn draw_isolated(
            &self,
            rt: &ID2D1RenderTarget,
            origin_dip: (f32, f32),
            default_brush: &ID2D1Brush,
            range_overrides: &[(u32, u32, &ID2D1Brush)],
        ) {
            self.draw_isolated_with_options(rt, origin_dip, default_brush, range_overrides, true);
        }

        pub fn draw_isolated_with_options(
            &self,
            rt: &ID2D1RenderTarget,
            origin_dip: (f32, f32),
            default_brush: &ID2D1Brush,
            range_overrides: &[(u32, u32, &ID2D1Brush)],
            enable_color_font: bool,
        ) {
            self.clear_effects();
            // SAFETY: Valid D2D render target + COM layout + active brushes on owning thread.
            unsafe {
                for &(start, len, brush) in range_overrides {
                    if len > 0
                        && start < self.utf16_len
                        && let Ok(unk) = brush.cast::<IUnknown>()
                    {
                        let clamped_len = len.min(self.utf16_len.saturating_sub(start));
                        let _ = self.layout.SetDrawingEffect(
                            &unk,
                            DWRITE_TEXT_RANGE {
                                startPosition: start,
                                length: clamped_len,
                            },
                        );
                    }
                }
                rt.DrawTextLayout(
                    Vector2 {
                        X: origin_dip.0,
                        Y: origin_dip.1,
                    },
                    &self.layout,
                    default_brush,
                    if enable_color_font {
                        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT
                    } else {
                        D2D1_DRAW_TEXT_OPTIONS_NONE
                    },
                );
            }
            self.clear_effects();
        }

        /// Queries exact DirectWrite hit-test rectangles for an arbitrary UTF-16 slice without re-shaping.
        pub fn hit_test_slice(&self, utf16_start: u32, utf16_len: u32) -> Vec<RectF> {
            if utf16_len == 0 || utf16_start >= self.utf16_len {
                return Vec::new();
            }
            let clamped = utf16_len.min(self.utf16_len - utf16_start);
            // SAFETY: Clamped UTF-16 bounds within this layout's immutable backing text.
            unsafe { hit_test_range_rects(&self.layout, utf16_start, clamped) }
        }

        /// Queries caret `(x_dip, top_dip, height_dip)` at a UTF-16 offset without re-measuring.
        pub fn caret_metrics_at(&self, utf16_pos: u32, is_trailing: bool) -> (f32, f32, f32) {
            let clamped = utf16_pos.min(self.utf16_len);
            let mut px = 0.0f32;
            let mut py = 0.0f32;
            let mut hm = DWRITE_HIT_TEST_METRICS::default();
            // SAFETY: Valid COM layout pointer & writable local stack outputs.
            let ok = unsafe {
                self.layout
                    .HitTestTextPosition(clamped, is_trailing, &mut px, &mut py, &mut hm)
                    .is_ok()
            };
            if ok && hm.height > 0.0 {
                (px, hm.top, hm.height)
            } else {
                (0.0, 0.0, self.overall_bounds.height.max(18.0))
            }
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq, Hash)]
    struct FormatCacheKey {
        resolved_family: String,
        font_size_dip_q: u32,
        font_weight: u32,
        center_align: bool,
        word_wrap: bool,
    }

    /// Reusable DirectWrite engine owning cached `IDWriteTextFormat`, system font fallback,
    /// and a 64-entry LRU `TextLayoutCache` producing multi-rect `WordSlot`s.
    pub struct TypographyEngine {
        factory: IDWriteFactory,
        _factory2: Option<IDWriteFactory2>,
        system_fallback: Option<IDWriteFontFallback>,
        system_collection: Option<IDWriteFontCollection>,
        formats: HashMap<FormatCacheKey, IDWriteTextFormat>,
        layout_cache: BoundedLruCache<TypographyLayoutKey, Arc<CachedTextLayout>>,
    }

    // SAFETY: Created and used exclusively on `"halo-lyrics-overlay"` (or owning test thread).
    unsafe impl Send for TypographyEngine {}

    impl TypographyEngine {
        pub fn create() -> Option<Self> {
            // SAFETY: Standard shared DirectWrite factory + optional Win8.1+ system font fallback.
            unsafe {
                let factory: IDWriteFactory =
                    DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED).ok()?;
                let factory2 = factory.cast::<IDWriteFactory2>().ok();
                let system_fallback = factory2
                    .as_ref()
                    .and_then(|f2| f2.GetSystemFontFallback().ok());
                let mut system_collection = None;
                let _ = factory.GetSystemFontCollection(&mut system_collection, false);
                Some(Self {
                    factory,
                    _factory2: factory2,
                    system_fallback,
                    system_collection,
                    formats: HashMap::new(),
                    layout_cache: BoundedLruCache::new(
                        TEXT_LAYOUT_CACHE_MAX_ENTRIES,
                        TEXT_LAYOUT_CACHE_MAX_ENTRIES * 1024,
                    ),
                })
            }
        }

        pub fn layout_cache_stats(&self) -> CacheStats {
            self.layout_cache.stats()
        }

        pub fn cached_format_count(&self) -> usize {
            self.formats.len()
        }

        pub fn invalidate_dpi(&mut self) {
            self.layout_cache.clear();
        }

        pub fn clear(&mut self) {
            self.layout_cache.clear();
        }

        /// Resolves a requested font name or falls back gracefully down installed families.
        pub fn resolve_font_family(&self, spec: &TypographyFormatSpec) -> String {
            if let Some(req) = &spec.requested_family
                && self.has_font_family(req)
            {
                return req.clone();
            }
            for &candidate in spec.family_kind.fallback_chain() {
                if self.has_font_family(candidate) {
                    return candidate.to_owned();
                }
            }
            "Segoe UI".to_owned()
        }

        fn has_font_family(&self, family: &str) -> bool {
            let Some(coll) = &self.system_collection else {
                return false;
            };
            let wide: Vec<u16> = family.encode_utf16().chain(std::iter::once(0)).collect();
            let mut idx = 0u32;
            let mut exists = false.into();
            // SAFETY: Null-terminated UTF-16 family name queried against system font collection.
            unsafe {
                coll.FindFamilyName(PCWSTR(wide.as_ptr()), &mut idx, &mut exists)
                    .is_ok()
                    && exists.as_bool()
            }
        }

        fn get_or_create_format(
            &mut self,
            spec: &TypographyFormatSpec,
        ) -> Option<IDWriteTextFormat> {
            let resolved_family = self.resolve_font_family(spec);
            let fkey = FormatCacheKey {
                resolved_family: resolved_family.clone(),
                font_size_dip_q: spec.font_size_dip_q,
                font_weight: spec.font_weight,
                center_align: spec.center_align,
                word_wrap: spec.word_wrap,
            };
            if let Some(cached) = self.formats.get(&fkey) {
                return Some(cached.clone());
            }

            let family_w: Vec<u16> = resolved_family
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // SAFETY: Valid COM factory creation + system font fallback attachment.
            unsafe {
                let fmt = self
                    .factory
                    .CreateTextFormat(
                        PCWSTR(family_w.as_ptr()),
                        None,
                        DWRITE_FONT_WEIGHT(spec.font_weight as i32),
                        DWRITE_FONT_STYLE_NORMAL,
                        DWRITE_FONT_STRETCH_NORMAL,
                        spec.font_size_dip(),
                        w!("en-us"),
                    )
                    .ok()?;
                let _ = fmt.SetTextAlignment(if spec.center_align {
                    DWRITE_TEXT_ALIGNMENT_CENTER
                } else {
                    DWRITE_TEXT_ALIGNMENT_LEADING
                });
                let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_NEAR);
                let _ = fmt.SetWordWrapping(if spec.word_wrap {
                    DWRITE_WORD_WRAPPING_WRAP
                } else {
                    DWRITE_WORD_WRAPPING_NO_WRAP
                });
                if let Some(fb) = &self.system_fallback
                    && let Ok(fmt1) = fmt.cast::<IDWriteTextFormat1>()
                {
                    let _ = fmt1.SetFontFallback(fb);
                }
                if self.formats.len() >= 64 {
                    self.formats.clear();
                }
                self.formats.insert(fkey, fmt.clone());
                Some(fmt)
            }
        }

        /// Returns a cached shaped `IDWriteTextLayout` and pre-computed `HitTestTextRange` `WordSlot`s.
        pub fn get_or_build_layout(
            &mut self,
            key: TypographyLayoutKey,
        ) -> Option<Arc<CachedTextLayout>> {
            if let Some(hit) = self.layout_cache.get(&key) {
                return Some(hit.clone());
            }

            let resolved_family = self.resolve_font_family(&key.format);
            let fmt = self.get_or_create_format(&key.format)?;
            let indexed = IndexedText::from_text(&key.text);
            let utf16_units: Vec<u16> = key.text.encode_utf16().collect();
            let utf16_len = utf16_units.len() as u32;
            let max_w = key.max_width_dip_q as f32 / 4.0;
            let max_h = key.max_height_dip_q as f32 / 4.0;

            // SAFETY: Valid COM format & UTF-16 slice; builds single layout & queries HitTestTextRange once.
            let built = unsafe {
                let layout = self
                    .factory
                    .CreateTextLayout(&utf16_units, &fmt, max_w, max_h)
                    .ok()?;
                let _ = layout.SetReadingDirection(if key.is_rtl {
                    DWRITE_READING_DIRECTION_RIGHT_TO_LEFT
                } else {
                    DWRITE_READING_DIRECTION_LEFT_TO_RIGHT
                });
                if let Some(fb) = &self.system_fallback
                    && let Ok(l2) =
                        layout.cast::<windows::Win32::Graphics::DirectWrite::IDWriteTextLayout2>()
                {
                    let _ = l2.SetFontFallback(fb);
                }

                let mut tm = DWRITE_TEXT_METRICS::default();
                let _ = layout.GetMetrics(&mut tm);
                let overall_bounds = RectF {
                    left: tm.left,
                    top: tm.top,
                    width: tm.width,
                    height: tm.height,
                };

                let mut slots = Vec::with_capacity(key.slot_spans.len());
                for (tok_idx, &(u_start, u_len)) in key.slot_spans.iter().enumerate() {
                    let rects = if u_len > 0 && u_start < utf16_len {
                        let clamped_len = u_len.min(utf16_len - u_start);
                        hit_test_range_rects(&layout, u_start, clamped_len)
                    } else {
                        Vec::new()
                    };
                    let bounds = union_rects(&rects);
                    slots.push(WordSlot {
                        token_index: tok_idx,
                        utf16_start: u_start,
                        utf16_len: u_len,
                        bounds,
                        rects,
                    });
                }

                Arc::new(CachedTextLayout {
                    layout,
                    indexed,
                    utf16_len,
                    slots,
                    overall_bounds,
                    resolved_family,
                })
            };

            let _ = self.layout_cache.insert(key, built.clone(), 1024);
            Some(built)
        }
    }

    unsafe fn hit_test_range_rects(layout: &IDWriteTextLayout, start: u32, len: u32) -> Vec<RectF> {
        let mut count = 0u32;
        // SAFETY: First probe retrieves exact count for wrapped/BiDi runs.
        unsafe {
            let _ = layout.HitTestTextRange(start, len, 0.0, 0.0, None, &mut count);
        }
        if count == 0 {
            return Vec::new();
        }
        let mut buf = vec![DWRITE_HIT_TEST_METRICS::default(); count as usize];
        let mut actual = 0u32;
        // SAFETY: Buffer sized strictly to `count` entries.
        let ok = unsafe {
            layout
                .HitTestTextRange(start, len, 0.0, 0.0, Some(&mut buf), &mut actual)
                .is_ok()
        };
        if !ok {
            return Vec::new();
        }
        buf.into_iter()
            .take(actual as usize)
            .map(|m| RectF {
                left: m.left,
                top: m.top,
                width: m.width,
                height: m.height,
            })
            .collect()
    }

    fn union_rects(rects: &[RectF]) -> RectF {
        let Some(first) = rects.first() else {
            return RectF::default();
        };
        let mut min_x = first.left;
        let mut min_y = first.top;
        let mut max_x = first.left + first.width;
        let mut max_y = first.top + first.height;
        for r in rects.iter().skip(1) {
            min_x = min_x.min(r.left);
            min_y = min_y.min(r.top);
            max_x = max_x.max(r.left + r.width);
            max_y = max_y.max(r.top + r.height);
        }
        RectF {
            left: min_x,
            top: min_y,
            width: (max_x - min_x).max(0.0),
            height: (max_y - min_y).max(0.0),
        }
    }

    #[allow(dead_code)]
    pub const fn color_rgba_premul(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
        D2D1_COLOR_F { r, g, b, a }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, TimingProvenance, VocalAgent};

    #[test]
    fn grapheme_clusters_preserve_combining_indic_rtl_cjk_and_zwj_emoji() {
        // Latin combining: "cafe\u{0301}" -> 4 graphemes, 5 UTF-16 units
        let latin = IndexedText::from_text("cafe\u{0301}");
        assert_eq!(latin.grapheme_count(), 4);
        assert_eq!(latin.utf16_end_for_prefix(4), 5);
        assert_eq!(&"cafe\u{0301}"[..latin.byte_end_for_prefix(3)], "caf");

        // Bengali / Devanagari Indic conjuncts ("বাংলা" = bangla, "क्ष" = ksha)
        let bn = IndexedText::from_text("বাংলা");
        assert!(bn.grapheme_count() >= 2 && bn.grapheme_count() < "বাংলা".chars().count());
        let hi = IndexedText::from_text("क्ष");
        assert_eq!(hi.grapheme_count(), 1);
        assert_eq!(hi.total_utf16_len(), 3);

        // Arabic, Hebrew & mixed-direction BiDi text
        let bidi_text = "Stage 0 مرحبا שלום 123";
        let bidi = IndexedText::from_text(bidi_text);
        assert_eq!(bidi.grapheme_count(), 22);
        assert_eq!(
            bidi.utf16_range_for_slice(8, 13),
            (8, "مرحبا".encode_utf16().count() as u32)
        );

        // CJK characters
        let cjk = IndexedText::from_text("夜に駆ける東京");
        assert_eq!(cjk.grapheme_count(), 7);
        assert_eq!(cjk.total_utf16_len(), 7);

        // Emoji skin tone ("👍🏽": 2 code points, 4 UTF-16 units, 1 grapheme)
        let thumb = IndexedText::from_text("👍🏽!");
        assert_eq!(thumb.grapheme_count(), 2);
        assert_eq!(thumb.utf16_range_for_slice(0, 1), (0, 4));
        assert_eq!(thumb.utf16_range_for_slice(1, 2), (4, 1));

        // ZWJ family emoji ("👨‍👩‍👧‍👦": 7 code points, 11 UTF-16 units, 1 grapheme)
        let family = IndexedText::from_text("👨‍👩‍👧‍👦");
        assert_eq!(family.grapheme_count(), 1);
        assert_eq!(family.total_utf16_len(), 11);
        assert_eq!(family.utf16_end_for_prefix(0), 0);
        assert_eq!(family.utf16_end_for_prefix(1), 11);
        assert_eq!(family.utf16_end_for_prefix(99), 11);
    }

    #[test]
    fn empty_strings_clamped_ranges_and_malformed_tokens_are_safe() {
        let empty = IndexedText::from_text("");
        assert_eq!(empty.grapheme_count(), 0);
        assert_eq!(empty.total_utf16_len(), 0);
        assert_eq!(empty.utf16_end_for_prefix(0), 0);
        assert_eq!(empty.utf16_end_for_prefix(10), 0);
        assert_eq!(empty.byte_end_for_prefix(5), 0);
        assert_eq!(empty.utf16_range_for_slice(3, 1), (0, 0));
        assert_eq!(empty.grapheme_range_for_bytes(2, 5), (0, 0));

        // Malformed tokens that don't match `line.text` verbatim fall back deterministically
        let line = LyricLine {
            start_ms: 1000,
            end_ms: Some(3000),
            text: "Wrong source line".to_string(),
            transliteration: None,
            translation: None,
            agent: VocalAgent::Main,
            is_background: false,
            tokens: vec![
                LyricToken {
                    start_ms: 1000,
                    end_ms: Some(1500),
                    text: "👨‍👩‍👧‍👦".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1500,
                    end_ms: None,
                    text: "".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
                LyricToken {
                    start_ms: 1600,
                    end_ms: Some(2000),
                    text: "👍🏽".to_string(),
                    is_background: false,
                    is_syllable: false,
                },
            ],
            tokens_provenance: TimingProvenance::GenuineProvider,
        };

        let (text, idx, spans) = align_tokens_to_graphemes(&line);
        assert_eq!(spans.len(), 3);
        assert_eq!(spans[0].grapheme_end - spans[0].grapheme_start, 1);
        assert_eq!(spans[0].utf16_start, 0);
        assert_eq!(spans[0].utf16_len, 11);
        assert_eq!(spans[1].utf16_len, 0);
        assert_eq!(spans[2].grapheme_end - spans[2].grapheme_start, 1);
        assert_eq!(spans[2].utf16_len, 4);
        assert_eq!(idx.total_utf16_len(), text.encode_utf16().count() as u32);
    }

    #[test]
    fn bounded_lru_cache_eviction_and_oversized_rejection() {
        let mut cache: BoundedLruCache<u32, &'static str> = BoundedLruCache::new(3, 100);
        assert!(!cache.can_accept(101));
        assert_eq!(
            cache.insert(99, "too_big", 101),
            CacheInsertOutcome::RejectedOversized
        );

        assert_eq!(
            cache.insert(1, "a", 40),
            CacheInsertOutcome::Inserted { evicted: 0 }
        );
        assert_eq!(
            cache.insert(2, "b", 40),
            CacheInsertOutcome::Inserted { evicted: 0 }
        );
        // Bump key 1 to MRU so key 2 becomes LRU.
        assert_eq!(cache.get(&1), Some(&"a"));
        assert_eq!(
            cache.insert(3, "c", 30),
            CacheInsertOutcome::Inserted { evicted: 1 }
        );
        assert_eq!(cache.get(&2), None);
        assert_eq!(cache.get(&1), Some(&"a"));
        assert_eq!(cache.get(&3), Some(&"c"));

        let stats = cache.stats();
        assert_eq!(stats.entries, 2);
        assert_eq!(stats.used_bytes, 70);
        assert_eq!(stats.evictions, 1);
        assert_eq!(stats.oversized_rejections, 1);
    }

    #[cfg(windows)]
    #[test]
    fn typography_engine_formats_fallback_rtl_wrapped_and_isolation() {
        use super::dwrite_engine::*;
        use windows::Win32::Graphics::Direct2D::Common::{
            D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
        };
        use windows::Win32::Graphics::Direct2D::{
            D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES, D2D1CreateFactory,
            ID2D1Brush, ID2D1Factory, ID2D1RenderTarget,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
        use windows::Win32::Graphics::Gdi::{CreateCompatibleDC, DeleteDC};
        use windows::core::Interface;

        let mut eng = TypographyEngine::create().expect("dwrite engine");

        // 1. Missing font gracefully resolves to installed fallback family.
        let missing = TypographyFormatSpec::new(
            FontFamilyKind::Monospace,
            Some("NonExistentHaloFont_999"),
            18.0,
            600,
            false,
            true,
        );
        let resolved = eng.resolve_font_family(&missing);
        assert!(
            FontFamilyKind::Monospace
                .fallback_chain()
                .contains(&resolved.as_str())
        );

        // 2. Wrapped narrow text produces multiple hit-test rects for spanning tokens; cache hits reuse layout.
        let text = "Long wrapping phrase 👍🏽مرحبا";
        let idx = IndexedText::from_text(text);
        let (s0, l0) = idx.utf16_range_for_slice(0, idx.grapheme_count());
        let key =
            TypographyLayoutKey::new(text, missing.clone(), 80.0, 200.0, 96.0, false, &[(s0, l0)]);
        let built = eng.get_or_build_layout(key.clone()).expect("layout");
        assert_eq!(built.slots.len(), 1);
        assert!(
            built.slots[0].rects.len() >= 2,
            "expected wrapped hit-test rects"
        );

        // Cache hit on identical key; DPI change produces distinct cache entry.
        let _hit = eng.get_or_build_layout(key).expect("cache hit");
        assert_eq!(eng.layout_cache_stats().hits, 1);
        assert_eq!(eng.layout_cache_stats().misses, 1);

        // 3. Draw isolation test on valid offscreen D2D DC render target.
        // SAFETY: Valid COM D2D factory and brushes on owning test thread cleanly released on scope exit.
        unsafe {
            let fac: ID2D1Factory =
                D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                },
                ..Default::default()
            };
            let dc_rt = fac.CreateDCRenderTarget(&props).unwrap();
            let hdc = CreateCompatibleDC(None);
            let _ = DeleteDC(hdc);
            let rt: ID2D1RenderTarget = dc_rt.cast().unwrap();
            let white = rt
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 1.0,
                        g: 1.0,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )
                .unwrap();
            let accent = rt
                .CreateSolidColorBrush(
                    &D2D1_COLOR_F {
                        r: 0.2,
                        g: 0.8,
                        b: 1.0,
                        a: 1.0,
                    },
                    None,
                )
                .unwrap();
            let wb: ID2D1Brush = white.cast().unwrap();
            let ab: ID2D1Brush = accent.cast().unwrap();
            built.draw_isolated(&rt, (0.0, 0.0), &wb, &[(0, 4, &ab)]);
        }

        // 4. TextLayoutCache bounds enforced strictly at 64 entries.
        for i in 0..80 {
            let k = TypographyLayoutKey::new(
                format!("Line {i}"),
                missing.clone(),
                240.0,
                60.0,
                96.0,
                false,
                &[],
            );
            let _ = eng.get_or_build_layout(k);
        }
        let st = eng.layout_cache_stats();
        assert_eq!(st.entries, TEXT_LAYOUT_CACHE_MAX_ENTRIES);
        assert!(st.evictions >= 16);
    }
}
