//! Halo Desktop Lyrics Engine (`halo-lyrics`).
//!
//! Phase 2B — Resonance: Renderer-independent domain model, track matching,
//! parsers, multi-provider orchestrator, precision playback clock, cache, and
//! deterministic synchronization engine.

pub mod animation;
pub mod cache;
pub mod clock;
pub mod coordinator;
#[cfg(windows)]
pub mod gpu_context;
pub mod gpu_resources;
pub mod matching;
pub mod model;
pub mod overlay;
pub mod parser;
pub mod provider;
pub mod style_code;
pub mod style_constellation;
pub mod style_design;
pub mod style_notifs;
pub mod style_renderer;
pub mod sync;
pub mod typography;
