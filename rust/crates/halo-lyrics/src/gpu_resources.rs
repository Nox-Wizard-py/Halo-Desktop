//! Shared Stage 2 (Spectrum) GPU rendering services for Halo Desktop:
//! - Procedural premultiplied-alpha sprite & icon atlas (`TextureSpriteAtlas`)
//! - Bounded LRU `WordGlowCache` (8 MiB / 128 entries) and `SettledCardCache` (16 MiB / 12 entries)
//! - Halo-faithful translucent rounded shell (`SharedGlassMaterial`)
//! - Generation-validated HD artwork gating (`ArtworkTextureManager`, `>= 600 px` gate)

use crate::typography::{BoundedLruCache, CacheInsertOutcome, CacheStats};

/// Minimum source edge dimension required for unblurred fullscreen cover display (`Fisheye Visual`).
pub const MIN_SHARP_ARTWORK_DIM: u32 = 600;
/// Maximum uploaded cover dimension per axis (aspect ratio preserved).
pub const MAX_ARTWORK_DIM: u32 = 2048;
/// Hard per-texture decoded/upload byte ceiling (`2048 * 2048 * 4 = 16 MiB`).
pub const MAX_ARTWORK_TEXTURE_BYTES: usize = 2048 * 2048 * 4;
/// Maximum simultaneously retained artwork textures (current + previous cross-fade).
pub const MAX_ARTWORK_SLOTS: usize = 2;

/// Stage 2 proposed budgets for expensive D2D offscreen bitmap caches.
pub const WORD_GLOW_CACHE_MAX_BYTES: usize = 8 * 1024 * 1024;
pub const WORD_GLOW_CACHE_MAX_ENTRIES: usize = 128;
pub const SETTLED_CARD_CACHE_MAX_BYTES: usize = 16 * 1024 * 1024;
pub const SETTLED_CARD_CACHE_MAX_ENTRIES: usize = 12;

/// Checked `width * height * 4` byte count preventing integer wrap on adversarial dimensions.
#[inline]
pub fn checked_bgra_byte_len(width: u32, height: u32) -> Option<usize> {
    (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)
}

/// Converts straight RGBA8 input slice into strictly premultiplied BGRA8 bytes (`B, G, R <= A`).
pub fn convert_rgba_to_premul_bgra(src_rgba: &[u8], width: u32, height: u32) -> Option<Vec<u8>> {
    let expected = checked_bgra_byte_len(width, height)?;
    if src_rgba.len() != expected || expected > MAX_ARTWORK_TEXTURE_BYTES {
        return None;
    }
    let mut out = Vec::with_capacity(expected);
    for px in src_rgba.as_chunks::<4>().0 {
        let a = px[3] as u16;
        let r = ((px[0] as u16 * a + 127) / 255) as u8;
        let g = ((px[1] as u16 * a + 127) / 255) as u8;
        let b = ((px[2] as u16 * a + 127) / 255) as u8;
        out.extend_from_slice(&[b, g, r, px[3]]);
    }
    Some(out)
}

/// Validates that every pixel in a premultiplied BGRA buffer satisfies `B, G, R <= A`.
pub fn verify_premultiplied_bgra(pixels: &[u8]) -> bool {
    pixels.len().is_multiple_of(4)
        && pixels
            .as_chunks::<4>()
            .0
            .iter()
            .all(|px| px[0] <= px[3] && px[1] <= px[3] && px[2] <= px[3])
}

/// Original procedural sprites generated mathematically cleanly (premultiplied BGRA).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(usize)]
pub enum SpriteKind {
    RadialStarFlare = 0,
    SoftGlowMask = 1,
    AmbientParticle = 2,
    RoundedIconBg = 3,
    AppMessages = 4,
    GlyphMusic = 5,
    AppNotes = 6,
    AppMail = 7,
    AppMaps = 8,
    AppMusic = 9,
}

impl SpriteKind {
    pub const COUNT: usize = 10;

    pub const fn size_px(self) -> u32 {
        match self {
            Self::RadialStarFlare => 256,
            Self::SoftGlowMask => 128,
            Self::AmbientParticle => 64,
            Self::RoundedIconBg
            | Self::AppMessages
            | Self::GlyphMusic
            | Self::AppNotes
            | Self::AppMail
            | Self::AppMusic
            | Self::AppMaps => 96,
        }
    }

    pub const fn all() -> [Self; Self::COUNT] {
        [
            Self::RadialStarFlare,
            Self::SoftGlowMask,
            Self::AmbientParticle,
            Self::RoundedIconBg,
            Self::AppMessages,
            Self::GlyphMusic,
            Self::AppNotes,
            Self::AppMail,
            Self::AppMaps,
            Self::AppMusic,
        ]
    }
}

#[inline]
fn premul_pixel(r: f32, g: f32, b: f32, a: f32) -> [u8; 4] {
    let ac = a.clamp(0.0, 1.0);
    let au = (ac * 255.0).round() as u8;
    let conv = |c: f32| -> u8 { ((c.clamp(0.0, 1.0) * (au as f32)).round() as u8).min(au) };
    [conv(b), conv(g), conv(r), au]
}

#[inline]
fn sd_rounded_box(px: f32, py: f32, bx: f32, by: f32, r: f32) -> f32 {
    let qx = px.abs() - bx + r;
    let qy = py.abs() - by + r;
    let out_dist = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    let in_dist = qx.max(qy).min(0.0);
    out_dist + in_dist - r
}

#[inline]
fn sd_segment(px: f32, py: f32, ax: f32, ay: f32, bx: f32, by: f32) -> f32 {
    let pax = px - ax;
    let pay = py - ay;
    let bax = bx - ax;
    let bay = by - ay;
    let denom = (bax * bax + bay * bay).max(1e-6);
    let h = ((pax * bax + pay * bay) / denom).clamp(0.0, 1.0);
    ((pax - bax * h).powi(2) + (pay - bay * h).powi(2)).sqrt()
}

fn app_icon_pixel(kind: SpriteKind, x: f32, y: f32, aa: f32) -> [u8; 4] {
    let mask = |d: f32| (0.5 - d / (2.0 * aa)).clamp(0.0, 1.0);
    let edge = sd_rounded_box(x, y, 1.0, 1.0, 0.48);
    let t = (y + 1.0) * 0.5;
    let (mut color, white) = match kind {
        SpriteKind::AppMessages => {
            let oval = (x.hypot((y + 0.09) * 1.18) - 0.61)
                .min(sd_segment(x, y, -0.24, 0.35, -0.44, 0.51) - 0.065);
            (
                [0.26 - 0.22 * t, 0.95 - 0.19 * t, 0.36 - 0.18 * t],
                mask(oval),
            )
        }
        SpriteKind::AppMusic => {
            let head = |u: f32, v: f32| u.hypot((v + u * 0.28) * 1.21) - 0.195;
            let left =
                head(x + 0.30, y - 0.32).min(sd_segment(x, y, -0.15, 0.30, -0.15, -0.37) - 0.043);
            let right =
                head(x - 0.30, y - 0.19).min(sd_segment(x, y, 0.45, 0.17, 0.45, -0.50) - 0.043);
            let beam = sd_rounded_box(x - 0.15, y + 0.31 + x * 0.22, 0.343, 0.125, 0.042);
            (
                [1.0 - 0.10 * t, 0.27 - 0.19 * t, 0.40 - 0.18 * t],
                mask(left.min(right).min(beam)),
            )
        }
        SpriteKind::AppMail => {
            let body = sd_rounded_box(x, y, 0.65, 0.435, 0.10);
            let fold = sd_segment(x.abs(), y, 0.0, 0.09, 0.65, -0.40) - 0.035;
            let seam = sd_segment(x.abs(), y, 0.13, 0.0, 0.65, 0.40) - 0.017;
            (
                [0.08, 0.65 - 0.23 * t, 1.0],
                mask(body.max(-fold).max(-seam)),
            )
        }
        SpriteKind::AppNotes => {
            let rule = (y - 0.09).abs().min((y - 0.38).abs()).min((y - 0.67).abs());
            let dashed = y + 0.21;
            let line = x.abs() < 0.80
                && (rule < 0.022 || (dashed.abs() < 0.022 && (x * 9.0).fract().abs() < 0.68));
            let paper = if line {
                [0.76, 0.79, 0.82]
            } else {
                [0.99, 0.99, 0.99]
            };
            (if y < -0.36 { [1.0, 0.82, 0.13] } else { paper }, 0.0)
        }
        SpriteKind::AppMaps => {
            let (u, v) = (x - 0.26, y - 0.26);
            let pin = u.hypot(v);
            let mut map = if x < -0.12 && y < -0.16 {
                [0.53, 0.90, 0.57]
            } else if x > 0.18 && y > 0.0 {
                [0.38, 0.71, 1.0]
            } else {
                [0.97, 0.95, 0.91]
            };
            if (x * 0.83 + y - 0.05).abs() < 0.16 {
                map = [1.0, 0.77, 0.20];
            }
            if sd_rounded_box(x + 0.50, y + 0.55, 0.27, 0.20, 0.06) < 0.0 {
                map = [0.07, 0.68, 0.35];
            }
            if pin < 0.43 {
                map = [0.0, 0.48, 1.0];
            }
            let arrow = (u.abs() - 0.12 - v * 0.40).max(v - 0.07 - u.abs() * 0.68);
            (
                map,
                mask((pin - 0.43).abs() - 0.027).max(mask(arrow.max(pin - 0.32))),
            )
        }
        _ => unreachable!(),
    };
    let gloss = 0.28 * (1.0 - t * 2.5).max(0.0) + 0.22 * mask(-edge - 0.025);
    for c in &mut color {
        *c += (1.0 - *c) * white.max(gloss);
    }
    premul_pixel(color[0], color[1], color[2], mask(edge))
}

/// Generates strictly premultiplied BGRA8 CPU pixel data for `kind`.
pub fn generate_procedural_sprite(kind: SpriteKind) -> Vec<u8> {
    let size = kind.size_px();
    let byte_len = checked_bgra_byte_len(size, size).unwrap_or(0);
    let mut out = vec![0u8; byte_len];
    let inv_half = 2.0 / size as f32;
    let aa_px = inv_half * 1.15;

    for y in 0..size {
        for x in 0..size {
            let nx = (x as f32 + 0.5) * inv_half - 1.0;
            let ny = (y as f32 + 0.5) * inv_half - 1.0;
            let r = (nx * nx + ny * ny).sqrt();
            let px = match kind {
                SpriteKind::RadialStarFlare => {
                    let core = (-r * r * 14.0).exp();
                    let spikes_x = (-ny.abs() * 14.0).exp() * (1.0 - nx.abs()).max(0.0).powf(1.8);
                    let spikes_y = (-nx.abs() * 14.0).exp() * (1.0 - ny.abs()).max(0.0).powf(1.8);
                    let halo = (-r * 3.4).exp() * 0.45 * (1.0 - r.clamp(0.0, 1.0));
                    let alpha = (core + 0.72 * (spikes_x + spikes_y) + halo).clamp(0.0, 1.0);
                    premul_pixel(1.0, 0.98, 0.95, alpha)
                }
                SpriteKind::SoftGlowMask => {
                    let falloff = (-r * r * 5.2).exp() * (1.0 - r.clamp(0.0, 1.0)).powf(0.4);
                    premul_pixel(1.0, 1.0, 1.0, falloff)
                }
                SpriteKind::AmbientParticle => {
                    let disc = ((0.55 - r) / (aa_px * 2.5)).clamp(0.0, 1.0);
                    let soft = (-r * r * 4.0).exp() * 0.65;
                    premul_pixel(1.0, 1.0, 1.0, (disc * 0.7 + soft).min(1.0))
                }
                SpriteKind::RoundedIconBg => {
                    let d = sd_rounded_box(nx, ny, 0.84, 0.84, 0.28);
                    let mask = ((aa_px - d) / (2.0 * aa_px)).clamp(0.0, 1.0);
                    let tint = 0.14 + 0.08 * (1.0 - (ny + 1.0) * 0.5);
                    premul_pixel(tint, tint + 0.02, tint + 0.06, mask * 0.88)
                }
                SpriteKind::GlyphMusic => {
                    let d_head = ((nx + 0.16).powi(2) + (ny - 0.30).powi(2)).sqrt() - 0.22;
                    let d_stem = sd_segment(nx, ny, 0.04, 0.30, 0.04, -0.48) - 0.07;
                    let d_flag = sd_segment(nx, ny, 0.04, -0.48, 0.38, -0.32) - 0.07;
                    let d = d_head.min(d_stem).min(d_flag);
                    let mask = ((aa_px - d) / (2.0 * aa_px)).clamp(0.0, 1.0);
                    premul_pixel(1.0, 1.0, 1.0, mask)
                }
                _ => app_icon_pixel(kind, nx, ny, aa_px),
            };
            let idx = ((y * size + x) * 4) as usize;
            out[idx..idx + 4].copy_from_slice(&px);
        }
    }
    out
}

/// Key for LRU-cached per-word glow masks (`WordGlowCache`, max 8 MiB / 128 entries).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct WordGlowKey {
    pub track_generation: u64,
    pub line_index: u32,
    pub token_index: u32,
    pub font_size_q: u32,
    pub glow_radius_q: u32,
    pub color_rgba: u32,
    pub dpi_q: u32,
    pub width_px: u32,
    pub height_px: u32,
}

/// Key for LRU-cached settled notification/widget card bitmaps (`SettledCardCache`, 16 MiB / 12 entries).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SettledCardKey {
    pub track_generation: u64,
    pub line_index: u32,
    pub style_id: i32,
    pub width_px: u32,
    pub height_px: u32,
    pub dpi_q: u32,
    pub variant_hash: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkPixelFormat {
    PremulBgra8 = 0,
    StraightRgba8 = 1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArtworkDisplayMode {
    UnavailablePaletteScrim = 0,
    BelowThresholdPaletteScrim = 1,
    SharpCover = 2,
}

/// CPU-decoded track artwork or palette update delivered asynchronously from C++ watcher.
#[derive(Debug, Clone)]
pub struct ArtworkSubmission {
    pub track_generation: u64,
    pub source_width: u32,
    pub source_height: u32,
    pub decoded_width: u32,
    pub decoded_height: u32,
    pub format: ArtworkPixelFormat,
    pub hot_rgba: [f32; 4],
    pub deep_rgba: [f32; 4],
    pub pixels: Option<Vec<u8>>,
}

#[derive(Debug, Clone)]
pub struct ArtworkCpuSlot {
    pub track_generation: u64,
    pub source_width: u32,
    pub source_height: u32,
    pub width: u32,
    pub height: u32,
    pub premul_bgra: Vec<u8>,
}

/// Computes aspect-preserved dimensions capped cleanly at `MAX_ARTWORK_DIM x MAX_ARTWORK_DIM`.
pub fn clamp_artwork_dimensions(w: u32, h: u32) -> Option<(u32, u32)> {
    if w == 0 || h == 0 {
        return None;
    }
    let max_edge = w.max(h);
    if max_edge <= MAX_ARTWORK_DIM {
        return Some((w, h));
    }
    let scale = MAX_ARTWORK_DIM as f64 / max_edge as f64;
    let cw = ((w as f64 * scale).round() as u32).clamp(1, MAX_ARTWORK_DIM);
    let ch = ((h as f64 * scale).round() as u32).clamp(1, MAX_ARTWORK_DIM);
    Some((cw, ch))
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct ArtworkDiagnostics {
    pub display_mode: i32,
    pub active_generation: u64,
    pub source_width: u32,
    pub source_height: u32,
    pub uploaded_width: u32,
    pub uploaded_height: u32,
    pub estimated_gpu_bytes: u64,
    pub active_slot_count: usize,
    pub stale_rejected_count: u64,
}

/// Generation-gated track artwork manager enforcing the `>= 600 px` crispness threshold,
/// `<= 2048x2048` cap, `<= 2` cross-fade slots, and immediate track-change invalidation.
pub struct ArtworkMetadataState {
    active_track_generation: u64,
    hot_rgba: [f32; 4],
    deep_rgba: [f32; 4],
    mode: ArtworkDisplayMode,
    current_slot: Option<ArtworkCpuSlot>,
    previous_slot: Option<ArtworkCpuSlot>,
    /// Fallback slot for `< 600px` covers used solely by the blurred cover-art backdrop.
    backdrop_slot: Option<ArtworkCpuSlot>,
    stale_rejected_count: u64,
}

impl Default for ArtworkMetadataState {
    fn default() -> Self {
        Self {
            active_track_generation: 0,
            hot_rgba: [0.35, 0.55, 0.95, 1.0],
            deep_rgba: [0.06, 0.08, 0.14, 1.0],
            mode: ArtworkDisplayMode::UnavailablePaletteScrim,
            current_slot: None,
            previous_slot: None,
            backdrop_slot: None,
            stale_rejected_count: 0,
        }
    }
}

impl ArtworkMetadataState {
    /// Clears stale artwork on track change if a newer generation has arrived without cover art.
    pub fn notify_track_generation(&mut self, track_generation: u64) {
        if track_generation > self.active_track_generation {
            self.active_track_generation = track_generation;
            self.previous_slot = self.current_slot.take();
            self.backdrop_slot = None;
            if self.mode == ArtworkDisplayMode::SharpCover {
                self.mode = ArtworkDisplayMode::UnavailablePaletteScrim;
            }
        }
    }

    /// Validates and stages a CPU artwork payload (or records `< 600 px` fallback scrim).
    pub fn submit(&mut self, sub: ArtworkSubmission) -> bool {
        if sub.track_generation < self.active_track_generation || sub.track_generation == 0 {
            self.stale_rejected_count = self.stale_rejected_count.saturating_add(1);
            return false;
        }
        self.active_track_generation = sub.track_generation;
        self.hot_rgba = sub.hot_rgba;
        self.deep_rgba = sub.deep_rgba;

        if sub.source_width.min(sub.source_height) < MIN_SHARP_ARTWORK_DIM {
            self.previous_slot = None;
            self.current_slot = None;
            self.backdrop_slot = Self::decode_backdrop_slot(&sub);
            self.mode = if sub.source_width == 0 || sub.source_height == 0 {
                ArtworkDisplayMode::UnavailablePaletteScrim
            } else {
                ArtworkDisplayMode::BelowThresholdPaletteScrim
            };
            return true;
        }

        let Some(raw) = sub.pixels else {
            self.previous_slot = None;
            self.current_slot = None;
            self.backdrop_slot = None;
            self.mode = ArtworkDisplayMode::UnavailablePaletteScrim;
            return false;
        };
        if sub.decoded_width == 0
            || sub.decoded_height == 0
            || sub.decoded_width > MAX_ARTWORK_DIM
            || sub.decoded_height > MAX_ARTWORK_DIM
        {
            self.stale_rejected_count = self.stale_rejected_count.saturating_add(1);
            return false;
        }
        let Some(expected_len) = checked_bgra_byte_len(sub.decoded_width, sub.decoded_height)
        else {
            self.stale_rejected_count = self.stale_rejected_count.saturating_add(1);
            return false;
        };
        if expected_len > MAX_ARTWORK_TEXTURE_BYTES || raw.len() != expected_len {
            self.stale_rejected_count = self.stale_rejected_count.saturating_add(1);
            return false;
        }

        let premul_bgra = match sub.format {
            ArtworkPixelFormat::PremulBgra8 => raw,
            ArtworkPixelFormat::StraightRgba8 => {
                let Some(conv) =
                    convert_rgba_to_premul_bgra(&raw, sub.decoded_width, sub.decoded_height)
                else {
                    return false;
                };
                conv
            }
        };

        self.previous_slot = self.current_slot.take();
        self.backdrop_slot = None;
        self.current_slot = Some(ArtworkCpuSlot {
            track_generation: sub.track_generation,
            source_width: sub.source_width,
            source_height: sub.source_height,
            width: sub.decoded_width,
            height: sub.decoded_height,
            premul_bgra,
        });
        self.mode = ArtworkDisplayMode::SharpCover;
        true
    }

    fn decode_backdrop_slot(sub: &ArtworkSubmission) -> Option<ArtworkCpuSlot> {
        let raw = sub.pixels.as_ref()?;
        if sub.decoded_width == 0
            || sub.decoded_height == 0
            || sub.decoded_width > MAX_ARTWORK_DIM
            || sub.decoded_height > MAX_ARTWORK_DIM
        {
            return None;
        }
        let expected_len = checked_bgra_byte_len(sub.decoded_width, sub.decoded_height)?;
        if expected_len > MAX_ARTWORK_TEXTURE_BYTES || raw.len() != expected_len {
            return None;
        }
        let premul_bgra = match sub.format {
            ArtworkPixelFormat::PremulBgra8 => raw.clone(),
            ArtworkPixelFormat::StraightRgba8 => {
                convert_rgba_to_premul_bgra(raw, sub.decoded_width, sub.decoded_height)?
            }
        };
        Some(ArtworkCpuSlot {
            track_generation: sub.track_generation,
            source_width: sub.source_width,
            source_height: sub.source_height,
            width: sub.decoded_width,
            height: sub.decoded_height,
            premul_bgra,
        })
    }

    pub fn retire_crossfade_previous(&mut self) {
        self.previous_slot = None;
    }

    pub fn clear_all(&mut self) {
        self.previous_slot = None;
        self.current_slot = None;
        self.backdrop_slot = None;
        self.mode = ArtworkDisplayMode::UnavailablePaletteScrim;
    }

    pub fn diagnostics(&self) -> ArtworkDiagnostics {
        let mut bytes = 0u64;
        let mut count = 0usize;
        if let Some(c) = &self.current_slot {
            bytes += c.premul_bgra.len() as u64;
            count += 1;
        }
        if let Some(p) = &self.previous_slot {
            bytes += p.premul_bgra.len() as u64;
            count += 1;
        }
        let (sw, sh, uw, uh) = self.current_slot.as_ref().map_or((0, 0, 0, 0), |s| {
            (s.source_width, s.source_height, s.width, s.height)
        });
        ArtworkDiagnostics {
            display_mode: self.mode as i32,
            active_generation: self.active_track_generation,
            source_width: sw,
            source_height: sh,
            uploaded_width: uw,
            uploaded_height: uh,
            estimated_gpu_bytes: bytes,
            active_slot_count: count,
            stale_rejected_count: self.stale_rejected_count,
        }
    }

    pub fn palette(&self) -> ([f32; 4], [f32; 4]) {
        (self.hot_rgba, self.deep_rgba)
    }

    pub fn mode(&self) -> ArtworkDisplayMode {
        self.mode
    }

    pub fn current_cpu_slot(&self) -> Option<&ArtworkCpuSlot> {
        self.current_slot.as_ref()
    }

    pub fn previous_cpu_slot(&self) -> Option<&ArtworkCpuSlot> {
        self.previous_slot.as_ref()
    }

    pub fn backdrop_cpu_slot(&self) -> Option<&ArtworkCpuSlot> {
        self.current_slot.as_ref().or(self.backdrop_slot.as_ref())
    }
}

/// Configurable spec for `SharedGlassMaterial` mirroring Halo's dark translucent Media Card aesthetics.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GlassMaterialSpec {
    pub corner_radius_dip: f32,
    pub opacity_scale: f32,
    pub sheen_progress: Option<f32>,
    pub backdrop_blur_dip: f32,
    pub top_tint_rgba: [f32; 4],
    pub bottom_tint_rgba: [f32; 4],
}

impl Default for GlassMaterialSpec {
    fn default() -> Self {
        Self {
            corner_radius_dip: 18.0,
            opacity_scale: 1.0,
            sheen_progress: None,
            backdrop_blur_dip: 14.0,
            // Matches `MediaCardRenderer.cpp` smoked-glass stops
            top_tint_rgba: [0.08, 0.09, 0.13, 0.68],
            bottom_tint_rgba: [0.04, 0.05, 0.08, 0.82],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GlassBackdropMode {
    TranslucentApproximation = 0,
    BlurredBackdrop = 1,
}

#[cfg(windows)]
pub mod gpu_services {
    use super::*;
    use crate::typography::RectF;
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F,
        D2D1_COMPOSITE_MODE_SOURCE_OVER, D2D1_GRADIENT_STOP, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        CLSID_D2D1GaussianBlur, D2D1_BITMAP_OPTIONS_NONE, D2D1_BITMAP_OPTIONS_TARGET,
        D2D1_BITMAP_PROPERTIES1, D2D1_BUFFER_PRECISION_8BPC_UNORM,
        D2D1_COLOR_INTERPOLATION_MODE_PREMULTIPLIED, D2D1_COLOR_SPACE_SRGB,
        D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT, D2D1_EXTEND_MODE_CLAMP,
        D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION, D2D1_INTERPOLATION_MODE_LINEAR,
        D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1, D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES,
        D2D1_PROPERTY_TYPE_FLOAT, D2D1_ROUNDED_RECT, D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE,
        ID2D1Bitmap1, ID2D1Brush, ID2D1DeviceContext, ID2D1Effect, ID2D1Factory1, ID2D1Image,
        ID2D1Layer, ID2D1LinearGradientBrush, ID2D1RenderTarget, ID2D1SolidColorBrush,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_GENERATE_MIPS,
        D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext,
        ID3D11ShaderResourceView, ID3D11Texture2D,
    };
    use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
    use windows::core::Interface;
    use windows_numerics::Vector2;

    pub(crate) fn rgba(rgb: u32, a: f32) -> D2D1_COLOR_F {
        let channel = |n: u32| ((rgb >> n) & 255) as f32 / 255.0;
        D2D1_COLOR_F {
            r: channel(16),
            g: channel(8),
            b: channel(0),
            a,
        }
    }

    pub(crate) fn linear<const N: usize>(
        rt: &ID2D1RenderTarget,
        start: (f32, f32),
        end: (f32, f32),
        colors: [(f32, u32, f32); N],
    ) -> windows::core::Result<ID2D1LinearGradientBrush> {
        let stops = colors.map(|(position, rgb, a)| D2D1_GRADIENT_STOP {
            position,
            color: rgba(rgb, a),
        });
        // SAFETY: Stop values are copied by the render target on its owning thread.
        unsafe {
            let collection = rt.CreateGradientStopCollection(
                &stops,
                windows::Win32::Graphics::Direct2D::D2D1_GAMMA_2_2,
                D2D1_EXTEND_MODE_CLAMP,
            )?;
            rt.CreateLinearGradientBrush(
                &D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                    startPoint: Vector2 {
                        X: start.0,
                        Y: start.1,
                    },
                    endPoint: Vector2 { X: end.0, Y: end.1 },
                },
                None,
                &collection,
            )
        }
    }

    /// Cached GPU texture entry paired with estimated VRAM byte allocation.
    pub struct GpuBitmapEntry {
        pub bitmap: ID2D1Bitmap1,
        pub width_px: u32,
        pub height_px: u32,
    }

    /// Owns procedural D2D bitmaps + mipmapped D3D11 star-flare SRV with zero per-frame uploads.
    pub struct TextureSpriteAtlas {
        d2d_sprites: [Option<ID2D1Bitmap1>; SpriteKind::COUNT],
        star_flare_srv: Option<ID3D11ShaderResourceView>,
        device_generation: u64,
        dpi: f32,
        estimated_bytes: u64,
        upload_count: u64,
    }

    impl Default for TextureSpriteAtlas {
        fn default() -> Self {
            Self {
                d2d_sprites: std::array::from_fn(|_| None),
                star_flare_srv: None,
                device_generation: 0,
                dpi: 96.0,
                estimated_bytes: 0,
                upload_count: 0,
            }
        }
    }

    impl TextureSpriteAtlas {
        pub fn is_ready(&self, device_gen: u64, dpi: f32) -> bool {
            self.device_generation == device_gen
                && (self.dpi - dpi).abs() <= 0.1
                && self.d2d_sprites[SpriteKind::RadialStarFlare as usize].is_some()
        }

        pub fn estimated_bytes(&self) -> u64 {
            self.estimated_bytes
        }

        pub fn upload_count(&self) -> u64 {
            self.upload_count
        }

        pub fn sprite(&self, kind: SpriteKind) -> Option<&ID2D1Bitmap1> {
            self.d2d_sprites[kind as usize].as_ref()
        }

        pub fn star_flare_srv(&self) -> Option<&ID3D11ShaderResourceView> {
            self.star_flare_srv.as_ref()
        }

        pub fn invalidate(&mut self) {
            self.d2d_sprites = std::array::from_fn(|_| None);
            self.star_flare_srv = None;
            self.estimated_bytes = 0;
        }

        /// Uploads all procedural sprites ONCE for `(device_gen, dpi)`; no-op when already warm.
        pub fn ensure_ready(
            &mut self,
            d3d_device: &ID3D11Device,
            d3d_context: &ID3D11DeviceContext,
            d2d_dc: &ID2D1DeviceContext,
            device_gen: u64,
            dpi: f32,
        ) -> bool {
            if self.is_ready(device_gen, dpi) {
                return true;
            }
            self.invalidate();

            let mut total_bytes = 0u64;
            for kind in SpriteKind::all() {
                let sz = kind.size_px();
                let pixels = generate_procedural_sprite(kind);
                let Some(bmp) = create_d2d_bitmap_from_premul_bgra(d2d_dc, sz, sz, &pixels, dpi)
                else {
                    self.invalidate();
                    return false;
                };
                self.d2d_sprites[kind as usize] = Some(bmp);
                total_bytes = total_bytes.saturating_add(pixels.len() as u64);
            }

            // Build mipmapped D3D11 texture + SRV for radial star flare sprite.
            let flare_sz = SpriteKind::RadialStarFlare.size_px();
            let flare_pixels = generate_procedural_sprite(SpriteKind::RadialStarFlare);
            if let Some((srv, mip_bytes)) =
                create_mipmapped_srv(d3d_device, d3d_context, flare_sz, &flare_pixels)
            {
                self.star_flare_srv = Some(srv);
                total_bytes = total_bytes.saturating_add(mip_bytes);
            }

            self.device_generation = device_gen;
            self.dpi = dpi;
            self.estimated_bytes = total_bytes;
            self.upload_count = self.upload_count.saturating_add(1);
            true
        }
    }

    /// Bounded LRU cache for per-word glow bitmaps (`8 MiB`, `128` entries).
    pub struct WordGlowCache {
        cache: BoundedLruCache<WordGlowKey, GpuBitmapEntry>,
        device_generation: u64,
    }

    impl Default for WordGlowCache {
        fn default() -> Self {
            Self {
                cache: BoundedLruCache::new(WORD_GLOW_CACHE_MAX_ENTRIES, WORD_GLOW_CACHE_MAX_BYTES),
                device_generation: 0,
            }
        }
    }

    impl WordGlowCache {
        pub fn stats(&self) -> CacheStats {
            self.cache.stats()
        }

        pub fn on_track_changed(&mut self, active_track_generation: u64) {
            self.cache
                .retain(|k, _| k.track_generation == active_track_generation);
        }

        pub fn on_dpi_changed(&mut self) {
            self.cache.clear();
        }

        pub fn on_device_lost(&mut self, new_device_gen: u64) {
            self.cache.clear();
            self.device_generation = new_device_gen;
        }

        pub fn get(&mut self, key: &WordGlowKey) -> Option<&GpuBitmapEntry> {
            self.cache.get(key)
        }

        /// Returns a cached blurred text-glow bitmap or bakes it via `D2D1GaussianBlur` BEFORE
        /// the caller's main `BeginDraw` block (leaves `d2d_dc` target unbound cleanly on miss).
        #[allow(clippy::too_many_arguments)]
        pub fn get_or_bake_text_glow(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            key: WordGlowKey,
            layout: &crate::typography::dwrite_engine::CachedTextLayout,
            glow_color: D2D1_COLOR_F,
            blur_std_dev: f32,
            pad_dip: f32,
            dpi: f32,
        ) -> Option<(ID2D1Bitmap1, bool)> {
            if let Some(hit) = self.cache.get(&key) {
                return Some((hit.bitmap.clone(), false));
            }
            let bytes = checked_bgra_byte_len(key.width_px, key.height_px)?;
            if !self.cache.can_accept(bytes) {
                return None;
            }
            let src_bmp = bake_d2d_target_bitmap(d2d_dc, key.width_px, key.height_px, dpi, |dc| {
                // SAFETY: Valid active offscreen BeginDraw block inside bake helper.
                unsafe {
                    if let Ok(brush) = dc.CreateSolidColorBrush(&glow_color, None)
                        && let Ok(rt) = dc.cast::<ID2D1RenderTarget>()
                        && let Ok(base_brush) = brush.cast::<ID2D1Brush>()
                    {
                        layout.draw_isolated(
                            &rt,
                            (pad_dip - layout.overall_bounds.left, pad_dip),
                            &base_brush,
                            &[],
                        );
                    }
                }
            })?;

            let blur_opt = if blur_std_dev > 0.25 {
                // SAFETY: Valid COM D2D1DeviceContext on dedicated overlay thread.
                unsafe { d2d_dc.CreateEffect(&CLSID_D2D1GaussianBlur).ok() }
            } else {
                None
            };
            let final_bmp = if let Some(blur) = blur_opt
                && let Some(blurred) =
                    bake_d2d_target_bitmap(d2d_dc, key.width_px, key.height_px, dpi, |dc| {
                        // SAFETY: Runs D2D1 Gaussian blur from `src_bmp` onto offscreen target.
                        unsafe {
                            let src_img: ID2D1Image = src_bmp.cast().unwrap();
                            blur.SetInput(0, &src_img, false);
                            let dev = blur_std_dev.clamp(0.5, 24.0);
                            let _ = blur.SetValue(
                                D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                                D2D1_PROPERTY_TYPE_FLOAT,
                                &dev.to_le_bytes(),
                            );
                            if let Ok(out_img) = blur.GetOutput() {
                                dc.DrawImage(
                                    &out_img,
                                    None,
                                    None,
                                    D2D1_INTERPOLATION_MODE_LINEAR,
                                    D2D1_COMPOSITE_MODE_SOURCE_OVER,
                                );
                            } else {
                                let _ = D2D1_DRAW_TEXT_OPTIONS_ENABLE_COLOR_FONT;
                            }
                        }
                    }) {
                blurred
            } else {
                src_bmp
            };

            let ret = final_bmp.clone();
            let outcome = self.cache.insert(
                key.clone(),
                GpuBitmapEntry {
                    bitmap: final_bmp,
                    width_px: key.width_px,
                    height_px: key.height_px,
                },
                bytes,
            );
            matches!(
                outcome,
                CacheInsertOutcome::Inserted { .. } | CacheInsertOutcome::Replaced { .. }
            )
            .then_some((ret, true))
        }

        /// Allocates and caches a premultiplied D2D glow bitmap without GPU readback,
        /// rejecting entries exceeding the cache byte cap BEFORE allocation.
        pub fn insert_solid_glow_bitmap(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            key: WordGlowKey,
            color: D2D1_COLOR_F,
            dpi: f32,
        ) -> CacheInsertOutcome {
            let Some(bytes) = checked_bgra_byte_len(key.width_px, key.height_px) else {
                return CacheInsertOutcome::RejectedOversized;
            };
            if !self.cache.can_accept(bytes) {
                // Trigger accounting inside BoundedLruCache cleanly without allocating GPU bitmap.
                let mut tmp: Vec<u8> = Vec::new();
                let _ = &mut tmp;
                return self.cache.insert(
                    key,
                    GpuBitmapEntry {
                        // Unreachable due to `entry_bytes > max_bytes`, guarded below:
                        bitmap: match create_empty_glow_target(d2d_dc, 1, 1, color, dpi) {
                            Some(b) => b,
                            None => return CacheInsertOutcome::RejectedOversized,
                        },
                        width_px: 1,
                        height_px: 1,
                    },
                    bytes,
                );
            }
            let Some(bitmap) =
                create_empty_glow_target(d2d_dc, key.width_px, key.height_px, color, dpi)
            else {
                return CacheInsertOutcome::RejectedZeroCap;
            };
            self.cache.insert(
                key.clone(),
                GpuBitmapEntry {
                    bitmap,
                    width_px: key.width_px,
                    height_px: key.height_px,
                },
                bytes,
            )
        }
    }

    /// Bounded LRU cache for settled notification/widget card surfaces (`16 MiB`, `12` entries).
    pub struct SettledCardCache {
        cache: BoundedLruCache<SettledCardKey, GpuBitmapEntry>,
        device_generation: u64,
    }

    impl Default for SettledCardCache {
        fn default() -> Self {
            Self {
                cache: BoundedLruCache::new(
                    SETTLED_CARD_CACHE_MAX_ENTRIES,
                    SETTLED_CARD_CACHE_MAX_BYTES,
                ),
                device_generation: 0,
            }
        }
    }

    impl SettledCardCache {
        pub fn stats(&self) -> CacheStats {
            self.cache.stats()
        }

        pub fn on_track_changed(&mut self, active_track_generation: u64) {
            self.cache
                .retain(|k, _| k.track_generation == active_track_generation);
        }

        pub fn on_dpi_changed(&mut self) {
            self.cache.clear();
        }

        pub fn on_device_lost(&mut self, new_device_gen: u64) {
            self.cache.clear();
            self.device_generation = new_device_gen;
        }

        pub fn get(&mut self, key: &SettledCardKey) -> Option<&GpuBitmapEntry> {
            self.cache.get(key)
        }

        /// Returns cached settled card surface or bakes custom card content BEFORE caller `BeginDraw`.
        /// Caller must rebind its primary swapchain target if `.1 == true`.
        pub fn get_or_bake_custom<F>(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            key: SettledCardKey,
            dpi: f32,
            paint_fn: F,
        ) -> Option<(ID2D1Bitmap1, bool)>
        where
            F: FnOnce(&ID2D1DeviceContext),
        {
            if let Some(hit) = self.cache.get(&key) {
                return Some((hit.bitmap.clone(), false));
            }
            let bytes = checked_bgra_byte_len(key.width_px, key.height_px)?;
            if !self.cache.can_accept(bytes) {
                return None;
            }
            let bmp = bake_d2d_target_bitmap(d2d_dc, key.width_px, key.height_px, dpi, paint_fn)?;
            let ret = bmp.clone();
            let outcome = self.cache.insert(
                key.clone(),
                GpuBitmapEntry {
                    bitmap: bmp,
                    width_px: key.width_px,
                    height_px: key.height_px,
                },
                bytes,
            );
            matches!(
                outcome,
                CacheInsertOutcome::Inserted { .. } | CacheInsertOutcome::Replaced { .. }
            )
            .then_some((ret, true))
        }

        pub fn insert_card_bitmap(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            key: SettledCardKey,
            dpi: f32,
            glass: &SharedGlassMaterial,
            glass_spec: &GlassMaterialSpec,
        ) -> CacheInsertOutcome {
            let Some(bytes) = checked_bgra_byte_len(key.width_px, key.height_px) else {
                return CacheInsertOutcome::RejectedOversized;
            };
            if !self.cache.can_accept(bytes) {
                return CacheInsertOutcome::RejectedOversized;
            }
            let Some(bmp) = bake_settled_card_bitmap(
                d2d_dc,
                key.width_px,
                key.height_px,
                dpi,
                glass,
                glass_spec,
            ) else {
                return CacheInsertOutcome::RejectedZeroCap;
            };
            self.cache.insert(
                key.clone(),
                GpuBitmapEntry {
                    bitmap: bmp,
                    width_px: key.width_px,
                    height_px: key.height_px,
                },
                bytes,
            )
        }
    }

    /// GPU-side glass card painter matching Halo's dark translucent Media Card aesthetics.
    #[derive(Default)]
    pub struct SharedGlassMaterial {
        shadow_brush: Option<ID2D1SolidColorBrush>,
        outer_border_brush: Option<ID2D1SolidColorBrush>,
        blur_effect: Option<ID2D1Effect>,
        layer: Option<ID2D1Layer>,
        device_generation: u64,
    }

    impl SharedGlassMaterial {
        pub fn invalidate(&mut self) {
            self.shadow_brush = None;
            self.outer_border_brush = None;
            self.blur_effect = None;
            self.layer = None;
        }

        fn ensure_brushes(&mut self, d2d_dc: &ID2D1DeviceContext, device_gen: u64) -> bool {
            if self.device_generation == device_gen && self.shadow_brush.is_some() {
                return true;
            }
            self.invalidate();
            // SAFETY: Creates lightweight reusable D2D brushes on owning thread.
            unsafe {
                self.shadow_brush = d2d_dc
                    .CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 0.0,
                            g: 0.0,
                            b: 0.0,
                            a: 0.22,
                        },
                        None,
                    )
                    .ok();
                self.outer_border_brush = d2d_dc
                    .CreateSolidColorBrush(
                        &D2D1_COLOR_F {
                            r: 1.0,
                            g: 1.0,
                            b: 1.0,
                            a: 0.12,
                        },
                        None,
                    )
                    .ok();
                self.blur_effect = d2d_dc.CreateEffect(&CLSID_D2D1GaussianBlur).ok();
                self.layer = d2d_dc.CreateLayer(None).ok();
                self.device_generation = device_gen;
                self.shadow_brush.is_some() && self.outer_border_brush.is_some()
            }
        }

        /// Paints a Halo-matched rounded glass shell into `d2d_dc` inside an active `BeginDraw` block.
        /// Uses blurred backdrop ONLY when caller passes a valid `backdrop_tex` (zero capture).
        pub fn paint_shell(
            &mut self,
            d2d_factory: &ID2D1Factory1,
            d2d_dc: &ID2D1DeviceContext,
            device_gen: u64,
            bounds_dip: RectF,
            spec: &GlassMaterialSpec,
            backdrop_tex: Option<&ID2D1Bitmap1>,
        ) -> GlassBackdropMode {
            if !self.ensure_brushes(d2d_dc, device_gen) {
                return GlassBackdropMode::TranslucentApproximation;
            }

            let op = spec.opacity_scale.clamp(0.0, 1.0);
            if op <= 0.001 || bounds_dip.width <= 1.0 || bounds_dip.height <= 1.0 {
                return GlassBackdropMode::TranslucentApproximation;
            }

            let rect = D2D_RECT_F {
                left: bounds_dip.left,
                top: bounds_dip.top,
                right: bounds_dip.left + bounds_dip.width,
                bottom: bounds_dip.top + bounds_dip.height,
            };
            let rr = D2D1_ROUNDED_RECT {
                rect,
                radiusX: spec.corner_radius_dip,
                radiusY: spec.corner_radius_dip,
            };
            let inner_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.left + 0.5,
                    top: rect.top + 0.5,
                    right: rect.right - 0.5,
                    bottom: rect.bottom - 0.5,
                },
                radiusX: (spec.corner_radius_dip - 0.5).max(1.0),
                radiusY: (spec.corner_radius_dip - 0.5).max(1.0),
            };
            let shadow_rr = D2D1_ROUNDED_RECT {
                rect: D2D_RECT_F {
                    left: rect.left,
                    top: rect.top + 3.0,
                    right: rect.right,
                    bottom: rect.bottom + 3.0,
                },
                radiusX: spec.corner_radius_dip,
                radiusY: spec.corner_radius_dip,
            };

            let mut used_mode = GlassBackdropMode::TranslucentApproximation;

            // SAFETY: All COM brushes and layers live on the owning overlay thread inside active BeginDraw.
            unsafe {
                if let Some(sb) = &self.shadow_brush {
                    d2d_dc.FillRoundedRectangle(&shadow_rr, sb);
                }

                // Optional genuine blurred backdrop (clipped strictly to rounded card geometry).
                if let Some(bg) = backdrop_tex
                    && let Ok(geom) = d2d_factory.CreateRoundedRectangleGeometry(&rr)
                    && let Some(layer) = &self.layer
                    && let Some(blur) = &self.blur_effect
                {
                    let bg_img: ID2D1Image = bg.cast().unwrap();
                    blur.SetInput(0, &bg_img, false);
                    let dev = spec.backdrop_blur_dip.clamp(1.0, 28.0);
                    let _ = blur.SetValue(
                        D2D1_GAUSSIANBLUR_PROP_STANDARD_DEVIATION.0 as u32,
                        D2D1_PROPERTY_TYPE_FLOAT,
                        &dev.to_le_bytes(),
                    );
                    if let Ok(blurred_out) = blur.GetOutput() {
                        let params = D2D1_LAYER_PARAMETERS1 {
                            contentBounds: rect,
                            geometricMask: std::mem::ManuallyDrop::new(Some(geom.into())),
                            maskAntialiasMode:
                                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                            maskTransform: windows_numerics::Matrix3x2::identity(),
                            opacity: op,
                            layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                            ..Default::default()
                        };
                        d2d_dc.PushLayer(&params, layer);
                        d2d_dc.DrawImage(
                            &blurred_out,
                            Some(&Vector2 {
                                X: rect.left,
                                Y: rect.top,
                            }),
                            Some(&D2D_RECT_F {
                                left: 0.0,
                                top: 0.0,
                                right: bounds_dip.width,
                                bottom: bounds_dip.height,
                            }),
                            D2D1_INTERPOLATION_MODE_LINEAR,
                            D2D1_COMPOSITE_MODE_SOURCE_OVER,
                        );
                        d2d_dc.PopLayer();
                        drop(std::mem::ManuallyDrop::into_inner(params.geometricMask));
                        used_mode = GlassBackdropMode::BlurredBackdrop;
                    }
                }

                // Multi-stop vertical translucent smoked-glass base matching MediaCardRenderer.
                if let Some(base_brush) = create_vertical_gradient(
                    d2d_dc,
                    rect.top,
                    rect.bottom,
                    &[
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: D2D1_COLOR_F {
                                r: spec.top_tint_rgba[0],
                                g: spec.top_tint_rgba[1],
                                b: spec.top_tint_rgba[2],
                                a: spec.top_tint_rgba[3] * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: D2D1_COLOR_F {
                                r: spec.bottom_tint_rgba[0],
                                g: spec.bottom_tint_rgba[1],
                                b: spec.bottom_tint_rgba[2],
                                a: spec.bottom_tint_rgba[3] * op,
                            },
                        },
                    ],
                ) {
                    d2d_dc.FillRoundedRectangle(&rr, &base_brush);
                }

                // Overhead subtle sheen highlight matching MediaCardRenderer (0.15 -> 0.03 -> 0.00).
                if let Some(sheen_brush) = create_vertical_gradient(
                    d2d_dc,
                    rect.top,
                    rect.bottom,
                    &[
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.15 * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 0.35,
                            color: D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.03 * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.0,
                            },
                        },
                    ],
                ) {
                    d2d_dc.FillRoundedRectangle(&rr, &sheen_brush);
                }

                // Animated diagonal specular sweep when `sheen_progress` is active in `[0, 1]`.
                if let Some(u_raw) = spec.sheen_progress {
                    let u = u_raw.clamp(0.0, 1.0);
                    let peak_alpha = (std::f32::consts::PI * u).sin().max(0.0) * 0.24 * op;
                    if peak_alpha > 0.002 {
                        let sweep_x = rect.left + (bounds_dip.width + 64.0) * u - 32.0;
                        if let Some(sweep_brush) = create_linear_gradient(
                            d2d_dc,
                            (sweep_x - 36.0, rect.top),
                            (sweep_x + 36.0, rect.bottom),
                            &[
                                D2D1_GRADIENT_STOP {
                                    position: 0.0,
                                    color: D2D1_COLOR_F {
                                        r: 1.0,
                                        g: 1.0,
                                        b: 1.0,
                                        a: 0.0,
                                    },
                                },
                                D2D1_GRADIENT_STOP {
                                    position: 0.5,
                                    color: D2D1_COLOR_F {
                                        r: 1.0,
                                        g: 1.0,
                                        b: 1.0,
                                        a: peak_alpha,
                                    },
                                },
                                D2D1_GRADIENT_STOP {
                                    position: 1.0,
                                    color: D2D1_COLOR_F {
                                        r: 1.0,
                                        g: 1.0,
                                        b: 1.0,
                                        a: 0.0,
                                    },
                                },
                            ],
                        ) {
                            d2d_dc.FillRoundedRectangle(&rr, &sweep_brush);
                        }
                    }
                }

                // 3D inner bevel rim highlight (top white -> bottom dark bevel) + outer rim.
                if let Some(bevel_brush) = create_vertical_gradient(
                    d2d_dc,
                    rect.top,
                    rect.bottom,
                    &[
                        D2D1_GRADIENT_STOP {
                            position: 0.0,
                            color: D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.40 * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 0.25,
                            color: D2D1_COLOR_F {
                                r: 1.0,
                                g: 1.0,
                                b: 1.0,
                                a: 0.14 * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 0.70,
                            color: D2D1_COLOR_F {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a: 0.08 * op,
                            },
                        },
                        D2D1_GRADIENT_STOP {
                            position: 1.0,
                            color: D2D1_COLOR_F {
                                r: 0.0,
                                g: 0.0,
                                b: 0.0,
                                a: 0.45 * op,
                            },
                        },
                    ],
                ) {
                    d2d_dc.DrawRoundedRectangle(&inner_rr, &bevel_brush, 1.0, None);
                }

                if let Some(ob) = &self.outer_border_brush {
                    d2d_dc.DrawRoundedRectangle(&rr, ob, 1.0, None);
                }
            }

            used_mode
        }
    }

    /// Windows GPU artwork manager coupling `ArtworkMetadataState` to D2D `ID2D1Bitmap1` uploads.
    #[derive(Default)]
    pub struct ArtworkTextureManager {
        meta: ArtworkMetadataState,
        current_bmp: Option<ID2D1Bitmap1>,
        previous_bmp: Option<ID2D1Bitmap1>,
        backdrop_bmp: Option<ID2D1Bitmap1>,
        uploaded_gen: u64,
        uploaded_prev_gen: u64,
        uploaded_backdrop_gen: u64,
        device_generation: u64,
    }

    impl ArtworkTextureManager {
        pub fn meta(&self) -> &ArtworkMetadataState {
            &self.meta
        }

        pub fn meta_mut(&mut self) -> &mut ArtworkMetadataState {
            &mut self.meta
        }

        pub fn notify_track_generation(&mut self, track_generation: u64) {
            let old_gen = self.meta.active_track_generation;
            self.meta.notify_track_generation(track_generation);
            if track_generation > old_gen {
                self.previous_bmp = self.current_bmp.take();
                self.backdrop_bmp = None;
                self.uploaded_prev_gen = self.uploaded_gen;
                self.uploaded_gen = 0;
                self.uploaded_backdrop_gen = 0;
            }
        }

        pub fn submit(&mut self, sub: ArtworkSubmission) -> bool {
            let prev_gen = self.meta.current_slot.as_ref().map(|s| s.track_generation);
            let ok = self.meta.submit(sub);
            if ok {
                if self.meta.mode != ArtworkDisplayMode::SharpCover {
                    self.current_bmp = None;
                    self.previous_bmp = None;
                    self.uploaded_gen = 0;
                    self.uploaded_prev_gen = 0;
                    if self.meta.backdrop_slot.is_none() {
                        self.backdrop_bmp = None;
                        self.uploaded_backdrop_gen = 0;
                    }
                } else if prev_gen != self.meta.previous_slot.as_ref().map(|s| s.track_generation) {
                    self.previous_bmp = self.current_bmp.take();
                    self.backdrop_bmp = None;
                    self.uploaded_prev_gen = self.uploaded_gen;
                    self.uploaded_gen = 0;
                    self.uploaded_backdrop_gen = 0;
                }
            }
            ok
        }

        pub fn invalidate_gpu(&mut self, new_device_gen: u64) {
            self.current_bmp = None;
            self.previous_bmp = None;
            self.backdrop_bmp = None;
            self.uploaded_gen = 0;
            self.uploaded_prev_gen = 0;
            self.uploaded_backdrop_gen = 0;
            self.device_generation = new_device_gen;
        }

        pub fn ensure_gpu_bitmaps(
            &mut self,
            d2d_dc: &ID2D1DeviceContext,
            device_gen: u64,
            dpi: f32,
        ) {
            if self.device_generation != device_gen {
                self.invalidate_gpu(device_gen);
            }
            if let Some(slot) = self.meta.current_cpu_slot()
                && (self.current_bmp.is_none() || self.uploaded_gen != slot.track_generation)
            {
                self.current_bmp = create_d2d_bitmap_from_premul_bgra(
                    d2d_dc,
                    slot.width,
                    slot.height,
                    &slot.premul_bgra,
                    dpi,
                );
                self.uploaded_gen = slot.track_generation;
            }
            if let Some(slot) = self.meta.previous_cpu_slot()
                && (self.previous_bmp.is_none() || self.uploaded_prev_gen != slot.track_generation)
            {
                self.previous_bmp = create_d2d_bitmap_from_premul_bgra(
                    d2d_dc,
                    slot.width,
                    slot.height,
                    &slot.premul_bgra,
                    dpi,
                );
                self.uploaded_prev_gen = slot.track_generation;
            }
            if let Some(slot) = self.meta.backdrop_slot.as_ref()
                && (self.backdrop_bmp.is_none() || self.uploaded_backdrop_gen != slot.track_generation)
            {
                self.backdrop_bmp = create_d2d_bitmap_from_premul_bgra(
                    d2d_dc,
                    slot.width,
                    slot.height,
                    &slot.premul_bgra,
                    dpi,
                );
                self.uploaded_backdrop_gen = slot.track_generation;
            }
        }

        pub fn current_bitmap(&self) -> Option<&ID2D1Bitmap1> {
            self.current_bmp.as_ref()
        }

        pub fn backdrop_bitmap(&self) -> Option<&ID2D1Bitmap1> {
            self.current_bmp.as_ref().or(self.backdrop_bmp.as_ref())
        }

        pub fn previous_bitmap(&self) -> Option<&ID2D1Bitmap1> {
            self.previous_bmp.as_ref()
        }

        pub fn palette_colors(&self) -> ([f32; 4], [f32; 4]) {
            (self.meta.hot_rgba, self.meta.deep_rgba)
        }
    }

    /// Bakes content onto an offscreen premultiplied BGRA `ID2D1Bitmap1` BEFORE main `BeginDraw()`.
    /// Leaves `d2d_dc` target unbound cleanly so caller rebinds its swapchain backbuffer.
    pub fn bake_d2d_target_bitmap<F>(
        d2d_dc: &ID2D1DeviceContext,
        width_px: u32,
        height_px: u32,
        dpi: f32,
        paint_fn: F,
    ) -> Option<ID2D1Bitmap1>
    where
        F: FnOnce(&ID2D1DeviceContext),
    {
        if width_px == 0 || height_px == 0 {
            return None;
        }
        let _ = checked_bgra_byte_len(width_px, height_px)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET,
            ..Default::default()
        };
        // SAFETY: Valid D2D1DeviceContext outside any active BeginDraw block on owning thread.
        unsafe {
            let bmp = d2d_dc
                .CreateBitmap(
                    D2D_SIZE_U {
                        width: width_px,
                        height: height_px,
                    },
                    None,
                    0,
                    &props,
                )
                .ok()?;
            let img: ID2D1Image = bmp.cast().ok()?;
            d2d_dc.SetTarget(&img);
            d2d_dc.SetDpi(dpi, dpi);
            d2d_dc.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
            d2d_dc.BeginDraw();
            d2d_dc.Clear(Some(&D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 0.0,
            }));
            paint_fn(d2d_dc);
            let res = d2d_dc.EndDraw(None, None);
            d2d_dc.SetTarget(None);
            res.ok()?;
            Some(bmp)
        }
    }

    fn create_d2d_bitmap_from_premul_bgra(
        d2d_dc: &ID2D1DeviceContext,
        width: u32,
        height: u32,
        pixels: &[u8],
        dpi: f32,
    ) -> Option<ID2D1Bitmap1> {
        let expected = checked_bgra_byte_len(width, height)?;
        if pixels.len() != expected || width == 0 || height == 0 {
            return None;
        }
        let pitch = width.checked_mul(4)?;
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: dpi,
            dpiY: dpi,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            ..Default::default()
        };
        // SAFETY: `pixels.len() == width * height * 4` verified cleanly; D2D copies buffer synchronously.
        unsafe {
            d2d_dc
                .CreateBitmap(
                    D2D_SIZE_U { width, height },
                    Some(pixels.as_ptr().cast()),
                    pitch,
                    &props,
                )
                .ok()
        }
    }

    fn create_mipmapped_srv(
        d3d_device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        size_px: u32,
        pixels: &[u8],
    ) -> Option<(ID3D11ShaderResourceView, u64)> {
        let expected = checked_bgra_byte_len(size_px, size_px)?;
        if pixels.len() != expected {
            return None;
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: size_px,
            Height: size_px,
            MipLevels: 0,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: D3D11_RESOURCE_MISC_GENERATE_MIPS.0 as u32,
        };
        // SAFETY: Valid D3D11 device + mip-enabled texture upload followed by `GenerateMips`.
        unsafe {
            let mut tex: Option<ID3D11Texture2D> = None;
            d3d_device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .ok()?;
            let tex = tex?;
            d3d_context.UpdateSubresource(&tex, 0, None, pixels.as_ptr().cast(), size_px * 4, 0);
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            d3d_device
                .CreateShaderResourceView(&tex, None, Some(&mut srv))
                .ok()?;
            let srv = srv?;
            d3d_context.GenerateMips(&srv);
            // Mip pyramid adds ~1.33x base level footprint estimate.
            Some((srv, (expected as u64 * 4) / 3))
        }
    }

    fn create_empty_glow_target(
        d2d_dc: &ID2D1DeviceContext,
        width: u32,
        height: u32,
        color: D2D1_COLOR_F,
        dpi: f32,
    ) -> Option<ID2D1Bitmap1> {
        let len = checked_bgra_byte_len(width, height)?;
        let mut buf = vec![0u8; len];
        let cx = (width as f32 - 1.0) * 0.5;
        let cy = (height as f32 - 1.0) * 0.5;
        let rx = cx.max(1.0);
        let ry = cy.max(1.0);
        for y in 0..height {
            for x in 0..width {
                let dx = (x as f32 - cx) / rx;
                let dy = (y as f32 - cy) / ry;
                let a = (-(dx * dx + dy * dy) * 3.0).exp() * color.a;
                let px = premul_pixel(color.r, color.g, color.b, a);
                let i = ((y * width + x) * 4) as usize;
                buf[i..i + 4].copy_from_slice(&px);
            }
        }
        create_d2d_bitmap_from_premul_bgra(d2d_dc, width, height, &buf, dpi)
    }

    fn bake_settled_card_bitmap(
        d2d_dc: &ID2D1DeviceContext,
        width_px: u32,
        height_px: u32,
        dpi: f32,
        _glass: &SharedGlassMaterial,
        spec: &GlassMaterialSpec,
    ) -> Option<ID2D1Bitmap1> {
        // Bake premultiplied rounded glass card surface deterministically with zero GPU readbacks.
        let len = checked_bgra_byte_len(width_px, height_px)?;
        let mut pixels = vec![0u8; len];
        let w = width_px as f32;
        let h = height_px as f32;
        let radius = (spec.corner_radius_dip * (dpi / 96.0)).min(w.min(h) * 0.45);
        for y in 0..height_px {
            let t = y as f32 / h.max(1.0);
            let r = spec.top_tint_rgba[0] + (spec.bottom_tint_rgba[0] - spec.top_tint_rgba[0]) * t;
            let g = spec.top_tint_rgba[1] + (spec.bottom_tint_rgba[1] - spec.top_tint_rgba[1]) * t;
            let b = spec.top_tint_rgba[2] + (spec.bottom_tint_rgba[2] - spec.top_tint_rgba[2]) * t;
            let a = (spec.top_tint_rgba[3]
                + (spec.bottom_tint_rgba[3] - spec.top_tint_rgba[3]) * t)
                * spec.opacity_scale;
            for x in 0..width_px {
                let d = sd_rounded_box(
                    x as f32 + 0.5 - w * 0.5,
                    y as f32 + 0.5 - h * 0.5,
                    w * 0.5,
                    h * 0.5,
                    radius,
                );
                let mask = (0.75 - d).clamp(0.0, 1.0);
                let rim = if d.abs() < 1.25 {
                    0.14 * (1.0 - t)
                } else {
                    0.0
                };
                let px = premul_pixel(r + rim, g + rim, b + rim, (a + rim) * mask);
                let i = ((y * width_px + x) * 4) as usize;
                pixels[i..i + 4].copy_from_slice(&px);
            }
        }
        create_d2d_bitmap_from_premul_bgra(d2d_dc, width_px, height_px, &pixels, dpi)
    }

    fn create_vertical_gradient(
        d2d_dc: &ID2D1DeviceContext,
        top: f32,
        bottom: f32,
        stops: &[D2D1_GRADIENT_STOP],
    ) -> Option<ID2D1LinearGradientBrush> {
        create_linear_gradient(d2d_dc, (0.0, top), (0.0, bottom), stops)
    }

    fn create_linear_gradient(
        d2d_dc: &ID2D1DeviceContext,
        start: (f32, f32),
        end: (f32, f32),
        stops: &[D2D1_GRADIENT_STOP],
    ) -> Option<ID2D1LinearGradientBrush> {
        // SAFETY: Valid COM D2D1 device context & gradient stop slice.
        unsafe {
            let coll = d2d_dc
                .CreateGradientStopCollection(
                    stops,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_COLOR_SPACE_SRGB,
                    D2D1_BUFFER_PRECISION_8BPC_UNORM,
                    D2D1_EXTEND_MODE_CLAMP,
                    D2D1_COLOR_INTERPOLATION_MODE_PREMULTIPLIED,
                )
                .ok()?;
            let props = D2D1_LINEAR_GRADIENT_BRUSH_PROPERTIES {
                startPoint: Vector2 {
                    X: start.0,
                    Y: start.1,
                },
                endPoint: Vector2 { X: end.0, Y: end.1 },
            };
            d2d_dc.CreateLinearGradientBrush(&props, None, &coll).ok()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_icons_have_clear_corners_and_distinct_full_color_faces() {
        let mut faces = std::collections::HashSet::new();
        for kind in [
            SpriteKind::AppMessages,
            SpriteKind::AppMusic,
            SpriteKind::AppMail,
            SpriteKind::AppMaps,
            SpriteKind::AppNotes,
        ] {
            let pixels = generate_procedural_sprite(kind);
            assert_eq!(pixels[3], 0);
            assert_eq!(pixels[4 * (48 * 96 + 48) + 3], 255);
            assert!(faces.insert(pixels[4 * (8 * 96 + 48)..4 * (8 * 96 + 49)].to_vec()));
        }
    }

    #[test]
    fn procedural_sprites_have_valid_dimensions_and_premultiplied_alpha() {
        for kind in SpriteKind::all() {
            let sz = kind.size_px();
            let px = generate_procedural_sprite(kind);
            assert_eq!(px.len(), (sz * sz * 4) as usize);
            assert!(
                verify_premultiplied_bgra(&px),
                "premultiplied alpha violation in {:?}",
                kind
            );
        }
        assert!(checked_bgra_byte_len(u32::MAX, u32::MAX).is_none());
    }

    #[test]
    fn artwork_manager_enforces_threshold_caps_premul_and_generation_safety() {
        let mut mgr = ArtworkMetadataState::default();
        mgr.notify_track_generation(10);

        // Stale submission rejected.
        assert!(!mgr.submit(ArtworkSubmission {
            track_generation: 9,
            source_width: 800,
            source_height: 800,
            decoded_width: 800,
            decoded_height: 800,
            format: ArtworkPixelFormat::PremulBgra8,
            hot_rgba: [1.0, 0.2, 0.2, 1.0],
            deep_rgba: [0.1, 0.0, 0.0, 1.0],
            pixels: Some(vec![0; 800 * 800 * 4]),
        }));
        assert_eq!(mgr.diagnostics().stale_rejected_count, 1);

        // Below 600px threshold triggers palette scrim fallback cleanly (never upscaled sharp cover).
        assert!(mgr.submit(ArtworkSubmission {
            track_generation: 10,
            source_width: 256,
            source_height: 256,
            decoded_width: 256,
            decoded_height: 256,
            format: ArtworkPixelFormat::PremulBgra8,
            hot_rgba: [0.9, 0.5, 0.1, 1.0],
            deep_rgba: [0.2, 0.1, 0.05, 1.0],
            pixels: Some(vec![0; 256 * 256 * 4]),
        }));
        assert_eq!(mgr.mode(), ArtworkDisplayMode::BelowThresholdPaletteScrim);
        assert!(mgr.current_cpu_slot().is_none());

        // Straight RGBA8 >= 600px converts cleanly to premultiplied BGRA8 and clamps caps cleanly.
        assert_eq!(clamp_artwork_dimensions(4096, 2048), Some((2048, 1024)));
        let straight = [200u8, 100, 50, 128].repeat(600 * 600);
        assert!(mgr.submit(ArtworkSubmission {
            track_generation: 11,
            source_width: 1200,
            source_height: 1200,
            decoded_width: 600,
            decoded_height: 600,
            format: ArtworkPixelFormat::StraightRgba8,
            hot_rgba: [0.9, 0.5, 0.1, 1.0],
            deep_rgba: [0.2, 0.1, 0.05, 1.0],
            pixels: Some(straight),
        }));
        assert_eq!(mgr.mode(), ArtworkDisplayMode::SharpCover);
        let slot = mgr.current_cpu_slot().unwrap();
        assert!(verify_premultiplied_bgra(&slot.premul_bgra));

        // Retaining <= 2 slots across 50 consecutive track changes never leaks unbounded memory.
        for track_gen in 12..=62 {
            assert!(mgr.submit(ArtworkSubmission {
                track_generation: track_gen,
                source_width: 640,
                source_height: 640,
                decoded_width: 640,
                decoded_height: 640,
                format: ArtworkPixelFormat::PremulBgra8,
                hot_rgba: [0.4, 0.7, 0.9, 1.0],
                deep_rgba: [0.05, 0.1, 0.15, 1.0],
                pixels: Some(vec![20; 640 * 640 * 4]),
            }));
            assert!(mgr.diagnostics().active_slot_count <= MAX_ARTWORK_SLOTS);
        }
    }
}
