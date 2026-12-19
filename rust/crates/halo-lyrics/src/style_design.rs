//! Substage 3D: Native Design message-bubble & semantic-widget fullscreen/stage renderer.
//!
//! Computes an immutable, deterministic `SongWidgetPlan` once per track/revision, enforces
//! widget spacing & map caps, clamps hero zoom above 3.2 wps, renders procedural map/music/notes
//! widgets using Spectrum sprites, and promotes settled cards cleanly to `SettledCardCache`.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};

use crate::animation::{SpringState, clamp_dt, ease_out_cubic, ease_out_quad, exp_damp};
use crate::coordinator::{SyncEvalResult, TrackHeaderInfo};
use crate::model::{LyricLine, LyricsDocument, VocalAgent};
use crate::overlay::LyricsRenderStyle;

pub const DESIGN_MAX_MAPS_PER_SONG: usize = 4;
pub const DESIGN_MAX_ROUTES_PER_SONG: usize = 2;
pub const DESIGN_MIN_LINES_BETWEEN_WIDGETS: usize = 3;
pub const DESIGN_MIN_LINES_BETWEEN_MAPS: usize = 10;
pub const DESIGN_SPRING_ZETA: f32 = 0.85;
pub const DESIGN_SPRING_OMEGA: f32 = 20.0;
pub const DESIGN_ACTIVE_SCALE: f32 = 1.13;
pub const DESIGN_ENTRY_DISPLACEMENT_DIP: f32 = 8.0;
pub const DESIGN_SPECULAR_SEC: f32 = 0.55;
pub const DESIGN_RAP_WPS_LIMIT: f32 = 3.2;

#[inline]
pub fn design_stage_width_dip(viewport_w_dip: f32) -> f32 {
    if !viewport_w_dip.is_finite() || viewport_w_dip <= 0.0 {
        return 380.0;
    }
    let avail = (viewport_w_dip - 32.0).max(260.0);
    (viewport_w_dip * 0.48).clamp(380.0, 680.0).min(avail)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DesignSlotKind {
    ChatBubble { outgoing: bool },
    MusicWidget,
    NotesWidget,
    WeatherWidget,
    RemindersWidget,
    CityWidget(&'static str),
    RouteWidget,
}

impl DesignSlotKind {
    pub const fn is_widget(self) -> bool {
        !matches!(self, Self::ChatBubble { .. })
    }

    pub const fn is_map(self) -> bool {
        matches!(self, Self::CityWidget(_) | Self::RouteWidget)
    }
}

/// Estimates words per second cleanly for one lyric line (`0.0` when timing unavailable).
pub fn estimate_line_wps(line: &LyricLine) -> f32 {
    let words = line.text.split_whitespace().count();
    if words == 0 {
        return 0.0;
    }
    let dur_ms = line
        .end_ms
        .and_then(|e| e.checked_sub(line.start_ms))
        .unwrap_or(2_500)
        .max(250);
    (words as f32) / (dur_ms as f32 / 1000.0)
}

/// Computes camera hero zoom suppressing aggressive zoom during rapid > 3.2 wps passages.
#[inline]
pub fn compute_hero_zoom_target(is_map: bool, line_wps: f32) -> f32 {
    if is_map && line_wps <= DESIGN_RAP_WPS_LIMIT {
        DESIGN_ACTIVE_SCALE
    } else {
        1.0
    }
}

/// Immutable per-song layout & semantic widget assignment stable across seeks and redraws.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SongWidgetPlan {
    pub track_generation: u64,
    pub doc_revision: u64,
    pub slots: Vec<DesignSlotKind>,
    outgoing: Vec<bool>,
}

fn travel_intent(words: &[&str]) -> bool {
    words.iter().any(|w| {
        matches!(
            *w,
            "drive"
                | "drives"
                | "driving"
                | "drove"
                | "car"
                | "cars"
                | "cruise"
                | "cruising"
                | "highway"
                | "road"
                | "roads"
                | "freeway"
                | "expressway"
                | "motorway"
                | "avenue"
                | "boulevard"
                | "riding"
                | "wheels"
                | "throttle"
                | "speeding"
                | "race"
                | "racing"
                | "drift"
                | "drifting"
                | "mileage"
                | "miles"
                | "flight"
                | "airplane"
                | "aeroplane"
                | "flying"
                | "jet"
                | "journey"
                | "destination"
                | "navigate"
                | "navigating"
                | "route"
                | "gps"
                | "gaddi"
                | "gaadi"
                | "raasta"
                | "rasta"
                | "sadak"
                | "safar"
        )
    }) || words
        .windows(2)
        .any(|p| matches!(p, ["far", "away"] | ["fast", "lane"]))
        || words.windows(3).any(|p| {
            matches!(
                p,
                ["on", "my" | "the", "way"]
                    | ["down", "the", "street"]
                    | ["around", "the", "world"]
            )
        })
}

fn city_in(words: &[&str]) -> Option<&'static str> {
    // shortcut: use a local place vocabulary, extend it when a missed pin is observed.
    for pair in words.windows(2) {
        match pair {
            ["new", "york"] => return Some("New York"),
            ["los", "angeles"] => return Some("Los Angeles"),
            ["san", "francisco"] => return Some("San Francisco"),
            ["las", "vegas"] => return Some("Las Vegas"),
            ["hong", "kong"] => return Some("Hong Kong"),
            ["abu", "dhabi"] => return Some("Abu Dhabi"),
            ["new", "orleans"] => return Some("New Orleans"),
            ["san", "diego"] => return Some("San Diego"),
            ["sao", "paulo"] => return Some("São Paulo"),
            _ => {}
        }
    }
    words.iter().find_map(|word| match *word {
        "nyc" => Some("New York"),
        "vegas" => Some("Las Vegas"),
        "bombay" => Some("Mumbai"),
        "banaras" => Some("Varanasi"),
        "bangalore" => Some("Bengaluru"),
        _ => [
            "London",
            "Paris",
            "Tokyo",
            "Rome",
            "Milan",
            "Berlin",
            "Madrid",
            "Barcelona",
            "Lisbon",
            "Amsterdam",
            "Dublin",
            "Vienna",
            "Prague",
            "Moscow",
            "Istanbul",
            "Toronto",
            "Vancouver",
            "Montreal",
            "Chicago",
            "Brooklyn",
            "Manhattan",
            "Boston",
            "Atlanta",
            "Detroit",
            "Miami",
            "Houston",
            "Memphis",
            "Seattle",
            "Dallas",
            "Denver",
            "Nashville",
            "Austin",
            "California",
            "Hollywood",
            "Compton",
            "Dubai",
            "Cairo",
            "Singapore",
            "Shanghai",
            "Beijing",
            "Bangkok",
            "Seoul",
            "Sydney",
            "Melbourne",
            "Lagos",
            "Manila",
            "Karachi",
            "Lahore",
            "Islamabad",
            "Dhaka",
            "Delhi",
            "Mumbai",
            "Chennai",
            "Kolkata",
            "Bengaluru",
            "Hyderabad",
            "Pune",
            "Chandigarh",
            "Jaipur",
            "Ahmedabad",
            "Lucknow",
            "Agra",
            "Varanasi",
            "Kochi",
            "Indore",
            "Udaipur",
            "Goa",
            "Kerala",
        ]
        .into_iter()
        .find(|city| city.eq_ignore_ascii_case(word)),
    })
}

impl SongWidgetPlan {
    pub fn build(track_gen: u64, doc_rev: u64, doc: &LyricsDocument, _title_hint: &str) -> Self {
        use DesignSlotKind::*;
        let mut slots = Vec::with_capacity(doc.lines.len());
        let mut sides = Vec::with_capacity(doc.lines.len());
        let duet = doc.lines.iter().any(|l| l.agent == VocalAgent::Alternate);
        let mut cities = Vec::new();
        let mut routes = 0;
        let mut last_map = None;
        let mut chats = 0;
        let mut cycle = 0;
        let mut visible = 0usize;
        let mut previous: Option<usize> = None;
        let rotation = [MusicWidget, WeatherWidget, RemindersWidget, NotesWidget];
        for line in &doc.lines {
            if line.text.trim().is_empty() {
                sides.push(false);
                slots.push(ChatBubble { outgoing: false });
                continue;
            }
            let outgoing = match (&line.agent, duet) {
                (VocalAgent::Main, true) => false,
                (VocalAgent::Alternate, _) => true,
                _ => visible.is_multiple_of(2),
            };
            sides.push(outgoing);
            visible += 1;
            let clean = line.text.to_ascii_lowercase();
            let words: Vec<_> = clean
                .split(|c: char| !c.is_alphanumeric())
                .filter(|s| !s.is_empty())
                .collect();
            let city = city_in(&words);
            let repeated = city.is_some_and(|c| cities.contains(&c));
            let can_map = visible > 1
                && !repeated
                && cities.len() + routes < DESIGN_MAX_MAPS_PER_SONG
                && last_map.is_none_or(|n| visible - n >= DESIGN_MIN_LINES_BETWEEN_MAPS);
            let kind = if can_map && let Some(c) = city {
                cities.push(c);
                CityWidget(c)
            } else if can_map && routes < DESIGN_MAX_ROUTES_PER_SONG && travel_intent(&words) {
                routes += 1;
                RouteWidget
            } else if !repeated && chats + 1 >= DESIGN_MIN_LINES_BETWEEN_WIDGETS {
                let selected = if words.iter().any(|w| {
                    matches!(
                        *w,
                        "remember"
                            | "forget"
                            | "today"
                            | "remind"
                            | "tomorrow"
                            | "promise"
                            | "yaad"
                    )
                }) {
                    RemindersWidget
                } else if words.iter().any(|w| {
                    matches!(
                        *w,
                        "thunder"
                            | "rain"
                            | "sky"
                            | "weather"
                            | "sunshine"
                            | "snow"
                            | "moon"
                            | "raining"
                            | "cloudy"
                            | "raat"
                            | "sun"
                            | "baarish"
                            | "wind"
                            | "cold"
                            | "clouds"
                            | "storm"
                            | "night"
                    )
                }) {
                    WeatherWidget
                } else {
                    rotation[cycle % rotation.len()]
                };
                cycle += 1;
                selected
            } else {
                ChatBubble { outgoing }
            };
            if kind.is_map() {
                // Reserve the preceding chat when a travel cue follows a periodic card.
                if chats == 0
                    && let Some(idx) = previous
                {
                    slots[idx] = ChatBubble {
                        outgoing: sides[idx],
                    };
                    cycle -= 1;
                }
                last_map = Some(visible);
            }
            previous = Some(slots.len());
            chats = if kind.is_widget() { 0 } else { chats + 1 };
            slots.push(kind);
        }
        Self {
            track_generation: track_gen,
            doc_revision: doc_rev,
            slots,
            outgoing: sides,
        }
    }
    pub fn slot_for(&self, line_index: usize) -> DesignSlotKind {
        self.slots
            .get(line_index)
            .copied()
            .unwrap_or(DesignSlotKind::ChatBubble { outgoing: false })
    }
}

/// Keeps the latest already-sung non-empty line visible across no-vocal gaps and blank separators.
fn resolved_display_index(doc: &LyricsDocument, frame: &crate::sync::SyncFrame) -> Option<usize> {
    let idx = frame.primary_line_index.or(frame.previous_line_index)?;
    doc.lines
        .get(..=idx)?
        .iter()
        .rposition(|l| !l.text.trim().is_empty())
}

#[cfg(windows)]
pub mod gpu {
    use super::*;
    use crate::gpu_resources::gpu_services::{linear, rgba};
    use crate::gpu_resources::{SettledCardKey, SpriteKind};
    use crate::model::SyncQuality;
    use crate::style_renderer::gpu::{
        PrepareContext, RenderFrameContext, StyleRenderer, draw_whole_word_cached_layout,
    };
    use crate::style_renderer::{
        LineHighlightPlan, WordRevealUnit, build_word_reveal_units, compute_line_highlight_plan,
    };
    use crate::typography::dwrite_engine::CachedTextLayout;
    use crate::typography::{
        FontFamilyKind, TypographyFormatSpec, TypographyLayoutKey, align_tokens_to_graphemes,
    };
    use DesignSlotKind::*;
    use std::sync::Arc;
    use windows::Win32::Graphics::Direct2D::Common::{D2D_RECT_F, D2D1_COLOR_F};
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_BEZIER_SEGMENT, D2D1_FIGURE_BEGIN_FILLED, D2D1_FIGURE_END_CLOSED,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_ELLIPSE,
        D2D1_ROUNDED_RECT, ID2D1Bitmap1, ID2D1Factory1, ID2D1PathGeometry1, ID2D1RenderTarget,
        ID2D1SolidColorBrush,
    };
    use windows_numerics::{Matrix3x2, Vector2};

    fn pt(x: f32, y: f32) -> Vector2 {
        Vector2 { X: x, Y: y }
    }
    fn rect(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
        D2D_RECT_F {
            left,
            top,
            right,
            bottom,
        }
    }
    fn rounded(rect: D2D_RECT_F, r: f32) -> D2D1_ROUNDED_RECT {
        D2D1_ROUNDED_RECT {
            rect,
            radiusX: r,
            radiusY: r,
        }
    }

    fn bubble(
        factory: &ID2D1Factory1,
        w: f32,
        h: f32,
        outgoing: bool,
    ) -> windows::core::Result<ID2D1PathGeometry1> {
        let p = |x, y| pt(if outgoing { w - x } else { x }, y);
        // SAFETY: Close the sink before using the path on the owning D2D thread.
        unsafe {
            let shape = factory.CreatePathGeometry()?;
            let sink = shape.Open()?;
            let curve = |point1, point2, point3| {
                sink.AddBezier(&D2D1_BEZIER_SEGMENT {
                    point1,
                    point2,
                    point3,
                })
            };
            sink.BeginFigure(p(14.0, 0.0), D2D1_FIGURE_BEGIN_FILLED);
            sink.AddLine(p(w - 14.0, 0.0));
            curve(p(w - 4.0, 0.0), p(w, 4.0), p(w, 14.0));
            sink.AddLine(p(w, h - 14.0));
            curve(p(w, h - 4.0), p(w - 4.0, h), p(w - 14.0, h));
            sink.AddLine(p(18.0, h));
            curve(p(15.0, h), p(14.0, h), p(12.0, h - 1.0));
            curve(p(5.0, h + 0.6), p(0.0, h + 0.6), p(-6.0, h));
            curve(p(-1.0, h - 1.0), p(0.0, h - 3.0), p(0.0, h - 10.0));
            sink.AddLine(p(0.0, 14.0));
            curve(p(0.0, 4.0), p(4.0, 0.0), p(14.0, 0.0));
            sink.EndFigure(D2D1_FIGURE_END_CLOSED);
            sink.Close()?;
            Ok(shape)
        }
    }

    fn paint_map(
        rt: &ID2D1RenderTarget,
        ink: &ID2D1SolidColorBrush,
        w: f32,
        progress: f32,
        route: bool,
    ) {
        let h = w * 0.29;
        let p = |x: f32, y: f32| pt(x * w, y * h);
        // SAFETY: Map drawing uses card-relative coordinates inside the current draw pass.
        unsafe {
            let line = |a, b, c, width| {
                ink.SetColor(&rgba(c, 1.0));
                rt.DrawLine(a, b, ink, width, None);
            };
            let dot = |point, r, c, a| {
                ink.SetColor(&rgba(c, a));
                rt.FillEllipse(
                    &D2D1_ELLIPSE {
                        point,
                        radiusX: r,
                        radiusY: r,
                    },
                    ink,
                );
            };
            ink.SetColor(&rgba(0x141821, 1.0));
            rt.FillRoundedRectangle(&rounded(rect(0.0, 0.0, w, h), 16.0), ink);
            rt.FillRectangle(&rect(0.0, h - 18.0, w, h), ink);
            ink.SetColor(&rgba(0x102239, 1.0));
            rt.FillEllipse(
                &D2D1_ELLIPSE {
                    point: p(0.82, 0.29),
                    radiusX: w * 0.17,
                    radiusY: h * 0.24,
                },
                ink,
            );
            ink.SetColor(&rgba(0x112b22, 1.0));
            for (x, y) in [(0.08, 0.18), (0.44, 0.64)] {
                rt.FillRoundedRectangle(
                    &rounded(rect(x * w, y * h, (x + 0.18) * w, (y + 0.24) * h), 6.0),
                    ink,
                );
            }
            ink.SetColor(&rgba(0x1c212c, 1.0));
            for j in 0..5 {
                for i in 0..11 {
                    let x = w * (0.042 + i as f32 * 0.085);
                    let y = h * (0.08 + j as f32 * 0.17);
                    rt.FillRoundedRectangle(
                        &rounded(
                            rect(
                                x,
                                y,
                                x + w * (0.040 + 0.012 * ((i + j) % 3) as f32),
                                y + h * 0.07,
                            ),
                            1.0,
                        ),
                        ink,
                    );
                }
            }
            for i in 0..14 {
                let x = 0.03 + i as f32 * 0.072;
                line(
                    p(x, if i == 0 || i == 13 { 0.12 } else { 0.01 }),
                    p(x - 0.016, 1.0),
                    0x262e3d,
                    0.85,
                );
            }
            for i in 0..7 {
                let y = 0.065 + i as f32 * 0.145;
                line(p(0.007, y), p(0.993, y + 0.03), 0x262e3d, 0.7);
            }
            line(p(0.26, 0.0), p(0.38, 1.0), 0x364258, 2.0);
            line(p(0.72, 0.0), p(0.60, 1.0), 0x364258, 2.0);
            line(p(0.0, 0.28), p(1.0, 0.42), 0x394457, 1.4);
            let path = |t: f32| {
                p(
                    0.11 + 0.76 * t,
                    0.81 - 0.57 * t + 0.021 * (t * std::f32::consts::TAU).sin()
                        - 0.032 * (t * std::f32::consts::PI).sin(),
                )
            };
            let mut prev = p(0.0, 0.78);
            for i in 1..=28 {
                let t = i as f32 / 28.0;
                let next = p(
                    t,
                    0.78 - 0.6 * t + 0.045 * (t * std::f32::consts::TAU).sin(),
                );
                line(prev, next, 0x46536c, 2.2);
                prev = next;
            }
            let dest = if route { path(1.0) } else { p(0.57, 0.62) };
            if route {
                for (color, width, limit) in [
                    (0x133456, 4.0, 1.0),
                    (0x496e9a, 1.0, 1.0),
                    (0x0c456a, 9.0, progress),
                    (0x29ccff, 4.0, progress),
                ] {
                    for i in 0..40 {
                        let t = i as f32 / 40.0;
                        if t >= limit {
                            break;
                        }
                        let end = (t + if width == 1.0 { 0.019 } else { 0.027 }).min(limit);
                        line(path(t), path(end), color, width);
                    }
                }
                let pos = path(progress);
                dot(path(0.0), 4.5, 0x0c456a, 1.0);
                dot(path(0.0), 2.0, 0x29ccff, 1.0);
                let ahead = path(progress + 0.01);
                let angle = (ahead.Y - pos.Y).atan2(ahead.X - pos.X);
                let at = |u: f32, v: f32| {
                    pt(
                        pos.X + u * angle.cos() - v * angle.sin(),
                        pos.Y + u * angle.sin() + v * angle.cos(),
                    )
                };
                for i in 0..10 {
                    let d = i as f32;
                    dot(at(d * 2.5, 0.0), 4.0 + d * 0.64, 0x40ccff, 0.035);
                }
                dot(pos, 12.0, 0x3dc6ff, 0.44);
                dot(pos, 11.0, 0x102c43, 0.78);
                dot(pos, 8.5, 0xffffff, 1.0);
                dot(pos, 7.0, 0x0788ff, 1.0);
                for v in [-1.0, 1.0] {
                    line(at(-3.0, v * 2.6), at(3.7, 0.0), 0xffffff, 1.8);
                }
                line(at(-1.4, 0.0), at(3.5, 0.0), 0xffffff, 2.9);
            }
            let mut pin = dest;
            if !route {
                pin.Y -= 12.0 + (1.0 - ease_out_cubic((progress * 4.0).min(1.0))) * h * 0.20;
                line(pin, pt(pin.X, pin.Y + 12.0), 0xfe4541, 2.0);
            }
            dot(pin, 7.5, 0xff4d43, 0.58);
            dot(pin, 6.5, 0x341e2a, 1.0);
            dot(pin, 4.6, 0xffffff, 1.0);
            dot(pin, 3.5, 0xff4134, 1.0);
            let badge = rounded(rect(8.0, 6.0, 126.0_f32.min(w - 8.0), 24.0), 7.0);
            ink.SetColor(&rgba(0x0b1017, 0.97));
            rt.FillRoundedRectangle(&badge, ink);
            ink.SetColor(&rgba(0x375468, 1.0));
            rt.DrawRoundedRectangle(&badge, ink, 1.0, None);
        }
    }
    struct Card {
        kind: DesignSlotKind,
        x: f32,
        w: f32,
        h: f32,
        text: (f32, f32),
        layout: Arc<CachedTextLayout>,
        heading: Option<Arc<CachedTextLayout>>,
        artist: Option<Arc<CachedTextLayout>>,
        icon: Option<ID2D1Bitmap1>,
        progress: f32,
    }

    impl Card {
        fn paint(&self, rt: &ID2D1RenderTarget, factory: &ID2D1Factory1) {
            let (w, h) = (self.w, self.h);
            let shell = rounded(rect(0.0, 0.0, w, h), 16.0);
            let (from, to) = match self.kind {
                ChatBubble { outgoing: true } => (0x1999ff, 0x006ff5),
                ChatBubble { outgoing: false } => (0x2e2e35, 0x202026),
                MusicWidget => (0xdb294f, 0x430e26),
                WeatherWidget => (0x172d55, 0x0e182e),
                RemindersWidget => (0x1c1d26, 0x1c1d26),
                NotesWidget => (0x1b1b1f, 0x1b1b1f),
                _ => (0x14161e, 0x14161e),
            };
            let end = if self.kind == WeatherWidget {
                (0.0, h)
            } else {
                (w, h * 0.55)
            };
            // SAFETY: The caller has set a local card transform on the current target.
            unsafe {
                let Ok(ink) = rt.CreateSolidColorBrush(&rgba(0xffffff, 0.12), None) else {
                    return;
                };
                let Ok(fill) = linear(rt, (0.0, 0.0), end, [(0.0, from, 1.0), (1.0, to, 1.0)])
                else {
                    return;
                };
                if let ChatBubble { outgoing } = self.kind
                    && let Ok(path) = bubble(factory, w, h, outgoing)
                {
                    rt.FillGeometry(&path, &fill, None);
                    rt.DrawGeometry(&path, &ink, 0.8, None);
                    return;
                }
                rt.FillRoundedRectangle(&shell, &fill);
                let (hx, hy, color) = match self.kind {
                    NotesWidget => {
                        if let Ok(band) = linear(
                            rt,
                            (0.0, 0.0),
                            (w, 0.0),
                            [(0.0, 0xedbd18, 1.0), (1.0, 0xd9a30c, 1.0)],
                        ) {
                            rt.PushAxisAlignedClip(
                                &rect(0.0, 0.0, w, 27.0),
                                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                            );
                            rt.FillRoundedRectangle(&shell, &band);
                            rt.PopAxisAlignedClip();
                        }
                        ink.SetColor(&rgba(0xffffff, 0.095));
                        let mut y = 53.0;
                        while y < h - 5.0 {
                            rt.DrawLine(pt(12.0, y), pt(w - 12.0, y), &ink, 0.75, None);
                            y += 21.0;
                        }
                        (12.0, 5.0, 0x101010)
                    }
                    MusicWidget => {
                        if let Some(icon) = &self.icon {
                            rt.DrawBitmap(
                                icon,
                                Some(&rect(12.0, 10.0, 34.0, 32.0)),
                                1.0,
                                D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                                None,
                            );
                        }
                        ink.SetColor(&rgba(0xffffff, 0.83));
                        if let Some(artist) = &self.artist {
                            rt.PushAxisAlignedClip(
                                &rect(42.0, 0.0, w - 40.0, h),
                                D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                            );
                            artist.draw_isolated(rt, (42.0, 21.0), &ink, &[]);
                            rt.PopAxisAlignedClip();
                        }
                        for i in 0..5 {
                            let x = w - 34.0 + i as f32 * 5.2;
                            let height =
                                8.0 + 5.0 * (self.progress * 28.0 + i as f32 * 1.1).sin().abs();
                            rt.FillRectangle(&rect(x, 27.0 - height, x + 3.0, 27.0), &ink);
                        }
                        (42.0, 8.0, 0xffffff)
                    }
                    WeatherWidget => {
                        for (x, y, r, c) in
                            [(27.0, 21.0, 9.0, 0xf4de8d), (23.0, 18.5, 7.8, 0x1a3158)]
                        {
                            ink.SetColor(&rgba(c, 1.0));
                            rt.FillEllipse(
                                &D2D1_ELLIPSE {
                                    point: pt(w - x, y),
                                    radiusX: r,
                                    radiusY: r,
                                },
                                &ink,
                            );
                        }
                        (14.0, 9.0, 0x9bcaf8)
                    }
                    RemindersWidget => {
                        ink.SetColor(&rgba(0xff9f0a, 0.88));
                        rt.FillEllipse(
                            &D2D1_ELLIPSE {
                                point: pt(20.0, 42.0),
                                radiusX: 6.5,
                                radiusY: 6.5,
                            },
                            &ink,
                        );
                        (14.0, 7.0, 0xff9f0a)
                    }
                    CityWidget(_) | RouteWidget => {
                        paint_map(rt, &ink, w, self.progress, self.kind == RouteWidget);
                        (15.0, 8.0, 0x60caff)
                    }
                    ChatBubble { .. } => return,
                };
                if let Some(header) = &self.heading {
                    ink.SetColor(&rgba(color, 1.0));
                    rt.PushAxisAlignedClip(
                        &rect(
                            hx,
                            0.0,
                            if self.kind == MusicWidget {
                                w - 40.0
                            } else {
                                w
                            },
                            h,
                        ),
                        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    );
                    header.draw_isolated(rt, (hx, hy), &ink, &[]);
                    rt.PopAxisAlignedClip();
                }
                ink.SetColor(&rgba(
                    0xffffff,
                    if self.kind.is_map() { 0.46 } else { 0.22 },
                ));
                rt.DrawRoundedRectangle(&shell, &ink, 1.0, None);
            }
        }
    }

    struct ActiveDesignCard {
        card: Card,
        highlight: LineHighlightPlan,
        word_units: Vec<WordRevealUnit>,
        direction: f32,
        is_held: bool,
    }

    struct SettledDesignCard {
        x_dip: f32,
        w_dip: f32,
        h_dip: f32,
        opacity: f32,
        bitmap: ID2D1Bitmap1,
    }

    /// Substage 3D renderer: iMessage-inspired bubbles + deterministic semantic widget cards.
    pub struct NativeDesignRenderer {
        track_gen: u64,
        doc_rev: u64,
        plan: Option<SongWidgetPlan>,
        last_primary_idx: Option<usize>,
        active_age_sec: f32,
        entry_spring: SpringState,
        hero_zoom: f32,
        stage_w_dip: f32,
        active_card: Option<ActiveDesignCard>,
        settled_cards: Vec<SettledDesignCard>,
    }

    impl Default for NativeDesignRenderer {
        fn default() -> Self {
            Self {
                track_gen: 0,
                doc_rev: 0,
                plan: None,
                last_primary_idx: None,
                active_age_sec: 1.0,
                entry_spring: SpringState::new(0.0),
                hero_zoom: 1.0,
                stage_w_dip: 520.0,
                active_card: None,
                settled_cards: Vec::with_capacity(5),
            }
        }
    }

    impl StyleRenderer for NativeDesignRenderer {
        fn style_id(&self) -> LyricsRenderStyle {
            LyricsRenderStyle::NativeDesign
        }

        fn requires_opaque_fullscreen(&self) -> bool {
            true
        }

        fn is_fullscreen_layout(&self) -> bool {
            true
        }

        fn clear_color(&self) -> D2D1_COLOR_F {
            D2D1_COLOR_F {
                r: 0.0,
                g: 0.0,
                b: 0.0,
                a: 1.0,
            }
        }

        fn on_track_changed(
            &mut self,
            track_gen: u64,
            doc_rev: u64,
            doc: Option<&LyricsDocument>,
            meta: Option<&TrackHeaderInfo>,
        ) {
            self.track_gen = track_gen;
            self.doc_rev = doc_rev;
            let title_hint = meta.map_or("", |m| m.title.as_str());
            self.plan = doc.map(|d| SongWidgetPlan::build(track_gen, doc_rev, d, title_hint));
            self.last_primary_idx = None;
            self.active_age_sec = DESIGN_SPECULAR_SEC;
            self.entry_spring.snap(0.0);
            self.hero_zoom = 1.0;
            self.active_card = None;
            self.settled_cards.clear();
        }

        fn on_seek_or_offset(&mut self, eval: &SyncEvalResult) {
            self.last_primary_idx = eval
                .doc
                .as_ref()
                .zip(eval.frame.as_ref())
                .and_then(|(d, f)| resolved_display_index(d, f));
            self.entry_spring.snap(0.0);
            self.active_age_sec = DESIGN_SPECULAR_SEC;
            self.hero_zoom = 1.0;
        }

        fn tick(&mut self, dt_sec: f32, eval: &SyncEvalResult) -> bool {
            let dt = clamp_dt(dt_sec);
            let cur_primary = eval
                .doc
                .as_ref()
                .zip(eval.frame.as_ref())
                .and_then(|(d, f)| resolved_display_index(d, f));
            if cur_primary != self.last_primary_idx {
                self.last_primary_idx = cur_primary;
                self.entry_spring.value = self
                    .active_card
                    .as_ref()
                    .map_or(DESIGN_ENTRY_DISPLACEMENT_DIP, |a| a.card.h + 18.0);
                self.entry_spring.velocity = 0.0;
                self.active_age_sec = 0.0;
            }

            if !self.entry_spring.is_settled(0.0, 0.15, 0.5) {
                self.entry_spring
                    .step(0.0, DESIGN_SPRING_OMEGA, DESIGN_SPRING_ZETA, dt);
            }
            if self.active_age_sec < DESIGN_SPECULAR_SEC {
                self.active_age_sec = (self.active_age_sec + dt).min(DESIGN_SPECULAR_SEC);
            }

            let (kind, line_wps) = if let (Some(doc), Some(pi), Some(plan)) =
                (eval.doc.as_ref(), cur_primary, self.plan.as_ref())
                && let Some(line) = doc.lines.get(pi)
            {
                (plan.slot_for(pi), estimate_line_wps(line))
            } else {
                (ChatBubble { outgoing: false }, 0.0)
            };
            let zoom_target =
                if kind.is_widget() && !kind.is_map() && line_wps <= DESIGN_RAP_WPS_LIMIT {
                    if kind == NotesWidget || kind == RemindersWidget {
                        1.06
                    } else {
                        1.08
                    }
                } else {
                    compute_hero_zoom_target(kind.is_map(), line_wps)
                };
            self.hero_zoom = exp_damp(self.hero_zoom, zoom_target, 0.18, dt);

            let spring_busy = !self.entry_spring.is_settled(0.0, 0.15, 0.5);
            let sheen_busy = self.active_age_sec < DESIGN_SPECULAR_SEC;
            let zoom_busy = (self.hero_zoom - zoom_target).abs() > 0.002;
            let word_busy = eval.is_advancing
                && eval.frame.as_ref().is_some_and(|f| {
                    (kind.is_map()
                        || kind == MusicWidget
                        || matches!(f.sync_quality, SyncQuality::Word | SyncQuality::Syllable))
                        && !f.in_instrumental
                });
            spring_busy || sheen_busy || zoom_busy || word_busy
        }

        fn prepare_gpu(&mut self, ctx: &mut PrepareContext<'_>, eval: &SyncEvalResult) -> bool {
            let mut rebound = false;
            self.active_card = None;
            self.settled_cards.clear();

            let vw = ctx.viewport_dip.0.max(360.0);
            self.stage_w_dip = design_stage_width_dip(vw);

            let scale = ctx.dpi / 96.0;

            let _ = ctx.services.atlas.ensure_ready(
                ctx.d3d_device,
                ctx.d3d_context,
                ctx.d2d_dc,
                ctx.services.device_generation,
                ctx.dpi,
            );
            let (Some(doc), Some(frame)) = (eval.doc.as_ref(), eval.frame.as_ref()) else {
                return false;
            };
            if self.plan.as_ref().is_none_or(|p| {
                p.track_generation != eval.track_generation || p.doc_revision != eval.doc_revision
            }) {
                self.plan = Some(SongWidgetPlan::build(
                    eval.track_generation,
                    eval.doc_revision,
                    doc,
                    "",
                ));
            }
            let (Some(plan), Some(active)) = (&self.plan, resolved_display_index(doc, frame)) else {
                return false;
            };
            let Some(current) = doc.lines.get(active) else {
                return false;
            };
            let stage = self.stage_w_dip;
            let left = (vw - stage) * 0.5;
            let font_scale = (stage / 614.4).clamp(0.78, 1.12);
            for (back, (idx, line)) in doc.lines[..=active]
                .iter()
                .enumerate()
                .rev()
                .filter(|(_, l)| !l.text.trim().is_empty())
                .take(6)
                .enumerate()
            {
                let kind = plan.slot_for(idx);
                let outgoing = plan.outgoing[idx];
                let width = stage * if kind.is_widget() { 0.557 } else { 0.66 };
                let pad = match kind {
                    RemindersWidget => 34.0,
                    ChatBubble { .. } => 17.0,
                    _ => 14.0,
                };
                let max_text = width - pad - if kind.is_widget() { 14.0 } else { pad };
                let size = if kind.is_widget() { 20.5 } else { 24.0 } * font_scale;
                let (text, _, aligned) = align_tokens_to_graphemes(line);
                let spans: Vec<_> = aligned
                    .iter()
                    .map(|s| (s.utf16_start, s.utf16_len))
                    .collect();
                let Some(layout) =
                    ctx.services
                        .typography
                        .get_or_build_layout(TypographyLayoutKey::new(
                            text,
                            TypographyFormatSpec::new(
                                FontFamilyKind::SansSerif,
                                Some("Segoe UI"),
                                size,
                                400,
                                false,
                                true,
                            ),
                            max_text,
                            ctx.viewport_dip.1,
                            ctx.dpi,
                            line.is_rtl(),
                            &spans,
                        ))
                else {
                    continue;
                };
                let w = if kind.is_widget() {
                    width
                } else {
                    (layout.overall_bounds.width + pad * 2.0).clamp(50.0, width)
                };
                let (top, bottom) = match kind {
                    ChatBubble { .. } => (9.0, 11.0),
                    NotesWidget => (38.0, 20.0),
                    MusicWidget => (41.0, 19.0),
                    RemindersWidget => (32.0, 22.0),
                    WeatherWidget => (33.0, 23.0),
                    CityWidget(_) | RouteWidget => (w * 0.29 + 8.0, 19.0),
                };
                let h = layout.overall_bounds.height + top + bottom;
                let x = if outgoing { left + stage - w } else { left };
                let act = frame.active_lines.iter().find(|a| a.line_index == idx);
                let is_held = act.is_none();
                let progress = if idx == active {
                    if is_held {
                        1.0
                    } else {
                        act.map_or(0.0, |a| a.line_progress.clamp(0.0, 1.0) as f32)
                    }
                } else {
                    0.94
                };
                let mut caption = |text: String, size, weight| {
                    ctx.services
                        .typography
                        .get_or_build_layout(TypographyLayoutKey::new(
                            text,
                            TypographyFormatSpec::new(
                                FontFamilyKind::SansSerif,
                                Some("Segoe UI"),
                                size * font_scale,
                                weight,
                                false,
                                false,
                            ),
                            w - 24.0,
                            22.0,
                            ctx.dpi,
                            false,
                            &[],
                        ))
                };
                let heading = match kind {
                    ChatBubble { .. } => None,
                    NotesWidget => caption("Notes  ·  Lyrics Notebook".into(), 11.5, 700),
                    RemindersWidget => caption("Reminders  ·  Today".into(), 11.5, 700),
                    WeatherWidget => caption("Weather  ·  21° Clear Night".into(), 11.5, 700),
                    MusicWidget => caption(
                        eval.track_meta
                            .as_ref()
                            .map_or_else(|| "Music".into(), |m| m.title.chars().take(23).collect()),
                        11.5,
                        700,
                    ),
                    CityWidget(name) => caption(format!("●  {name}"), 10.0, 500),
                    RouteWidget => caption(
                        if progress >= 0.97 {
                            "Arriving  ·  Live Route".into()
                        } else {
                            format!(
                                "▸  {:.1} mi  ·  Live Route",
                                (1.4 * (1.0 - progress)).max(0.1)
                            )
                        },
                        10.0,
                        400,
                    ),
                };
                let artist = if kind == MusicWidget {
                    eval.track_meta
                        .as_ref()
                        .and_then(|m| caption(m.artist.chars().take(32).collect(), 10.0, 400))
                } else {
                    None
                };
                let icon = if kind == MusicWidget {
                    ctx.services.atlas.sprite(SpriteKind::AppMusic).cloned()
                } else {
                    None
                };
                let card = Card {
                    kind,
                    x,
                    w,
                    h,
                    text: (pad - layout.overall_bounds.left, top),
                    layout,
                    heading,
                    artist,
                    icon,
                    progress,
                };
                if idx == active {
                    let highlight = compute_line_highlight_plan(
                        current,
                        frame.sync_quality,
                        doc.timing_provenance,
                        act,
                    );
                    let word_units = build_word_reveal_units(current);
                    self.active_card = Some(ActiveDesignCard {
                        card,
                        highlight,
                        word_units,
                        direction: if outgoing { 1.0 } else { -1.0 },
                        is_held,
                    });
                    continue;
                }
                let mut hash = DefaultHasher::new();
                line.text.hash(&mut hash);
                kind.hash(&mut hash);
                if kind == MusicWidget
                    && let Some(meta) = &eval.track_meta
                {
                    meta.title.hash(&mut hash);
                    meta.artist.hash(&mut hash);
                }
                let key = SettledCardKey {
                    track_generation: eval.track_generation,
                    line_index: idx as u32,
                    style_id: LyricsRenderStyle::NativeDesign as i32,
                    width_px: ((w + 16.0) * scale).ceil() as u32,
                    height_px: ((h + 2.0) * scale).ceil() as u32,
                    dpi_q: (ctx.dpi * 4.0) as u32,
                    variant_hash: hash.finish() ^ eval.doc_revision.rotate_left(13),
                };
                // Leave transparent space for both tail directions and the rim.
                let (bw, bh) = (key.width_px as f32 / scale, key.height_px as f32 / scale);
                if let Some((bitmap, baked)) =
                    ctx.services
                        .settled_cards
                        .get_or_bake_custom(ctx.d2d_dc, key, ctx.dpi, |dc| {
                            // SAFETY: Restore identity before the next offscreen or primary pass.
                            unsafe {
                                dc.SetTransform(&Matrix3x2::translation(8.0, 1.0));
                                card.paint(dc, ctx.d2d_factory);
                                if let Ok(brush) =
                                    dc.CreateSolidColorBrush(&rgba(0xffffff, 1.0), None)
                                {
                                    card.layout.draw_isolated(dc, card.text, &brush, &[]);
                                }
                                dc.SetTransform(&Matrix3x2::identity());
                            }
                        })
                {
                    rebound |= baked;
                    self.settled_cards.push(SettledDesignCard {
                        x_dip: x - 8.0,
                        w_dip: bw,
                        h_dip: bh,
                        opacity: (1.0 - back as f32 * 0.15).max(0.1),
                        bitmap,
                    });
                }
            }
            rebound
        }

        fn render(&mut self, frame: &mut RenderFrameContext<'_>, eval: &SyncEvalResult) {
            let Some(active) = &self.active_card else {
                if !crate::coordinator::COVER_ART_BACKDROP_ACTIVE
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    // SAFETY: `frame.d2d_rt` is inside an active BeginDraw pass.
                    unsafe {
                        frame.d2d_rt.Clear(Some(&self.clear_color()));
                    }
                }
                return;
            };
            let card = &active.card;
            let rt = frame.d2d_rt;
            let vh = frame.viewport_dip.1;
            let zoom = self.hero_zoom;
            let t = (self.active_age_sec / 0.30).min(1.0);
            let offset = active.direction * (1.0 - ease_out_cubic(t)) * 22.0;
            let edge = if active.direction < 0.0 {
                card.x
            } else {
                card.x + card.w
            };
            let pan = if card.kind.is_map() {
                0.33
            } else if card.kind == WeatherWidget || card.kind == MusicWidget {
                0.45
            } else {
                0.41
            };
            let shift = (zoom - 1.0) * self.stage_w_dip * pan * -active.direction;
            let anchor = if card.kind.is_map() {
                0.755
            } else if card.kind == NotesWidget {
                0.761
            } else {
                0.773
            };
            let bottom = (vh * anchor).max(card.h * zoom + 12.0).min(vh - 12.0);
            let top = bottom - card.h * zoom;
            let tilt = (zoom - 1.0) * -active.direction * 3.2;
            let camera = Matrix3x2::scale_around(zoom, zoom, pt(edge, top))
                * Matrix3x2::rotation_around(tilt, pt(card.x + card.w * 0.5, top))
                * Matrix3x2::translation(shift, 0.0);
            let mut y = top + self.entry_spring.value;
            // SAFETY: All card transformations are reset before returning to the host.
            unsafe {
                if !crate::coordinator::COVER_ART_BACKDROP_ACTIVE
                    .load(std::sync::atomic::Ordering::Relaxed)
                {
                    rt.Clear(Some(&self.clear_color()));
                }
                rt.SetTransform(&camera);
                for sc in &self.settled_cards {
                    y -= sc.h_dip + 16.0;
                    if y + sc.h_dip < 0.0 {
                        break;
                    }
                    let screen_top = top + (y - top) * zoom;
                    let fade = (screen_top / (vh * 0.12)).clamp(0.0, 1.0);
                    rt.DrawBitmap(
                        &sc.bitmap,
                        Some(&rect(sc.x_dip, y, sc.x_dip + sc.w_dip, y + sc.h_dip)),
                        sc.opacity * fade,
                        D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                        None,
                    );
                }
                rt.SetTransform(
                    &(Matrix3x2::translation(
                        card.x + offset,
                        top + self.entry_spring.value * 0.26,
                    ) * camera),
                );
                card.paint(rt, frame.d2d_factory);
                let sweep = self.active_age_sec / DESIGN_SPECULAR_SEC;
                if sweep < 1.0 {
                    let x = (card.w + 180.0) * sweep - 90.0;
                    if let Ok(glint) = linear(
                        rt,
                        (x - 64.0, 0.0),
                        (x + 64.0, 32.0),
                        [
                            (0.0, 0xffffff, 0.0),
                            (0.5, 0xffffff, 0.12),
                            (1.0, 0xffffff, 0.0),
                        ],
                    ) {
                        rt.FillRoundedRectangle(
                            &rounded(rect(0.0, 0.0, card.w, card.h), 16.0),
                            &glint,
                        );
                    }
                }
                let ring = rounded(rect(-4.5, -4.5, card.w + 4.5, card.h + 4.5), 20.0);
                if let Ok(ink) = rt.CreateSolidColorBrush(&rgba(0x6fcaff, 0.27), None) {
                    rt.DrawRoundedRectangle(&ring, &ink, 3.0, None);
                    ink.SetColor(&rgba(0x95d5ff, 0.98));
                    rt.DrawRoundedRectangle(&ring, &ink, 0.9, None);
                }
                let reveal = active.highlight.uses_word_tokens
                    && !active.highlight.timing_inferred
                    && !active.is_held;
                draw_whole_word_cached_layout(
                    rt,
                    frame.d2d_dc,
                    &card.layout,
                    card.text,
                    &active.highlight,
                    &active.word_units,
                    eval.effective_position_ms,
                    rgba(
                        0xffffff,
                        if reveal {
                            0.0
                        } else if active.is_held {
                            1.0
                        } else {
                            0.92
                        },
                    ),
                    rgba(0xffffff, ease_out_quad(t).max(0.5)),
                );
                rt.SetTransform(&Matrix3x2::identity());
            }
        }

        fn invalidate_dpi(&mut self, _new_dpi: f32, _viewport_dip: (f32, f32)) {
            self.active_card = None;
            self.settled_cards.clear();
        }

        fn release_gpu_resources(&mut self) {
            self.active_card = None;
            self.settled_cards.clear();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricToken, LyricsFormat, SyncQuality, TimingProvenance};

    fn make_long_doc(count: usize, token_ms: u64) -> LyricsDocument {
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let start = i as u64 * token_ms * 4;
            let text = if i == 4 {
                "Driving home down the city road"
            } else if i == 18 {
                "Walking down that street way back"
            } else if i == 30 {
                "Another city street far away"
            } else {
                "Standard lyrical line words here"
            };
            let words: Vec<&str> = text.split_whitespace().collect();
            let tokens = words
                .iter()
                .enumerate()
                .map(|(w_i, &w)| LyricToken {
                    start_ms: start + w_i as u64 * token_ms,
                    end_ms: Some(start + (w_i as u64 + 1) * token_ms),
                    text: w.to_string(),
                    is_background: false,
                    is_syllable: false,
                })
                .collect();
            lines.push(LyricLine {
                start_ms: start,
                end_ms: Some(start + words.len() as u64 * token_ms),
                text: text.to_string(),
                transliteration: None,
                translation: None,
                agent: if i % 2 == 0 {
                    VocalAgent::Main
                } else {
                    VocalAgent::Alternate
                },
                is_background: false,
                tokens,
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
        }
        LyricsDocument {
            provider_id: "lastwave".to_string(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: None,
            instrumental: false,
            lines,
            instrumental_intervals: Vec::new(),
            attribution: None,
        }
    }

    #[test]
    fn song_widget_plan_is_immutable_and_enforces_widget_and_map_constraints() {
        let doc = make_long_doc(40, 700);
        let plan_a = SongWidgetPlan::build(9, 1, &doc, "Midnight Drive");
        let plan_b = SongWidgetPlan::build(9, 1, &doc, "Midnight Drive");
        assert_eq!(plan_a, plan_b);

        let widgets: Vec<_> = plan_a
            .slots
            .iter()
            .enumerate()
            .filter(|(_, k)| k.is_widget())
            .collect();
        for pair in widgets.windows(2) {
            let gap = pair[1].0 - pair[0].0;
            assert!(gap >= 3 || (gap == 2 && pair[1].1.is_map()));
        }
        assert_eq!(plan_a.slot_for(4), DesignSlotKind::RouteWidget);
        assert_eq!(plan_a.slot_for(30), DesignSlotKind::RouteWidget);
        assert_eq!(
            plan_a.slots,
            SongWidgetPlan::build(10, 2, &doc, "Other").slots
        );
    }

    #[test]
    fn two_chats_between_regular_cards_even_during_fast_verses() {
        use DesignSlotKind::*;
        let mut doc = make_long_doc(12, 180);
        for l in &mut doc.lines {
            l.text = "scar, driveway, always".into();
        }
        let plan = SongWidgetPlan::build(77, 1, &doc, "Rap");
        let kinds: Vec<_> = plan
            .slots
            .iter()
            .copied()
            .filter(|k| k.is_widget())
            .collect();
        assert_eq!(
            kinds,
            [MusicWidget, WeatherWidget, RemindersWidget, NotesWidget]
        );
        for (idx, kind) in plan.slots.iter().enumerate() {
            assert_eq!(kind.is_widget(), idx % 3 == 2);
        }
        assert_eq!(compute_hero_zoom_target(true, 4.5), 1.0);
        assert_eq!(compute_hero_zoom_target(true, 2.0), DESIGN_ACTIVE_SCALE);
        assert_eq!(design_stage_width_dip(1920.0), 680.0);
        assert_eq!(design_stage_width_dip(320.0), 288.0);
    }

    #[test]
    fn map_limits_and_city_aliases_survive_repeated_lyrics() {
        use DesignSlotKind::*;
        let mut doc = make_long_doc(70, 400);
        for line in &mut doc.lines {
            line.text = "hello".into();
        }
        for (i, word) in [
            (2, "New York!"),
            (4, "Driving"),
            (12, "NYC"),
            (13, "CARS"),
            (23, "on my way"),
            (33, "Drive"),
            (43, "Paris"),
            (53, "Berlin"),
        ] {
            doc.lines[i].text = word.into();
        }
        let plan = SongWidgetPlan::build(1, 1, &doc, "");
        let map_slots: Vec<_> = plan
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| s.is_map())
            .map(|(i, s)| (i, *s))
            .collect();
        assert_eq!(
            map_slots,
            [
                (2, CityWidget("New York")),
                (13, RouteWidget),
                (23, RouteWidget),
                (43, CityWidget("Paris"))
            ]
        );
        assert!(!plan.slot_for(12).is_widget());
        assert!(!plan.slot_for(4).is_widget());
    }

    #[test]
    fn resolved_display_index_holds_last_non_empty_line_during_gaps() {
        let mut doc = make_long_doc(4, 500);
        doc.lines[2].text = "   ".into();
        let mut frame = crate::sync::SyncFrame::empty(0, 0);

        // Pre-intro: no primary or previous line yet.
        assert_eq!(resolved_display_index(&doc, &frame), None);

        // Active line resolves directly.
        frame.primary_line_index = Some(1);
        frame.previous_line_index = Some(0);
        assert_eq!(resolved_display_index(&doc, &frame), Some(1));

        // Mid-song instrumental gap holds previous line.
        frame.primary_line_index = None;
        frame.previous_line_index = Some(1);
        assert_eq!(resolved_display_index(&doc, &frame), Some(1));

        // Blank separator line falls back to the preceding non-empty line.
        frame.primary_line_index = Some(2);
        frame.previous_line_index = Some(1);
        assert_eq!(resolved_display_index(&doc, &frame), Some(1));
    }
}
