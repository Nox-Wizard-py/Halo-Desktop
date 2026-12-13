//! Lyrics provider abstractions, health/rate-limit tracking, and HTTP adapters.

pub mod adapters;
pub mod orchestrator;

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::matching::TrackQuery;
use crate::model::LyricsDocument;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Honest Halo Desktop User-Agent identifying the client to provider APIs.
pub const HALO_USER_AGENT: &str = concat!(
    "Halo-Desktop/",
    env!("CARGO_PKG_VERSION"),
    " (Windows NT; https://github.com/Clash-Projects)"
);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ProviderId {
    LastWave,
    LrcRed,
    LyricsPlus,
    BetterLyrics,
    Lrclib,
    Kugou,
    Custom(&'static str),
}

impl ProviderId {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::LastWave => "lastwave",
            Self::LrcRed => "lrc_red",
            Self::LyricsPlus => "lyrics_plus",
            Self::BetterLyrics => "better_lyrics",
            Self::Lrclib => "lrclib",
            Self::Kugou => "kugou",
            Self::Custom(name) => name,
        }
    }

    pub const fn display_name(self) -> &'static str {
        match self {
            Self::LastWave => "LastWave Lyrics",
            Self::LrcRed => "lrc.red",
            Self::LyricsPlus => "LyricsPlus",
            Self::BetterLyrics => "BetterLyrics",
            Self::Lrclib => "LRCLIB",
            Self::Kugou => "Kugou KRC",
            Self::Custom(name) => name,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderError {
    NotFound,
    RateLimited { retry_after: Duration },
    Timeout,
    Network(String),
    InvalidResponse(String),
    CooldownActive,
}

impl ProviderError {
    pub fn is_transient(&self) -> bool {
        matches!(self, Self::Timeout | Self::Network(_))
    }
}

pub trait LyricsProvider: Send + Sync {
    fn id(&self) -> ProviderId;

    fn base_priority(&self) -> u8;

    fn supports_word_sync(&self) -> bool;

    fn fetch<'a>(
        &'a self,
        query: &'a TrackQuery,
    ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>>;
}

#[derive(Debug, Clone, Default)]
pub struct ProviderHealthSnapshot {
    pub success_count: u64,
    pub not_found_count: u64,
    pub failure_count: u64,
    pub rate_limit_count: u64,
    pub in_cooldown: bool,
}

#[derive(Default)]
struct ProviderHealthEntry {
    success_count: u64,
    not_found_count: u64,
    failure_count: u64,
    rate_limit_count: u64,
    consecutive_failures: u32,
    cooldown_until: Option<Instant>,
}

/// Thread-safe health & rate-limit tracker honoring `Retry-After` windows.
#[derive(Default)]
pub struct ProviderHealthRegistry {
    entries: Mutex<HashMap<&'static str, ProviderHealthEntry>>,
}

impl ProviderHealthRegistry {
    pub fn can_attempt(&self, id: ProviderId, now: Instant) -> bool {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(id.as_str()) else {
            return true;
        };
        entry.cooldown_until.is_none_or(|until| now >= until)
    }

    pub fn record_success(&self, id: ProviderId) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(id.as_str()).or_default();
        entry.success_count += 1;
        entry.consecutive_failures = 0;
        entry.cooldown_until = None;
    }

    pub fn record_not_found(&self, id: ProviderId) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(id.as_str()).or_default();
        entry.not_found_count += 1;
        entry.consecutive_failures = 0;
    }

    pub fn record_error(&self, id: ProviderId, err: &ProviderError, now: Instant) {
        let mut map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = map.entry(id.as_str()).or_default();
        match err {
            ProviderError::RateLimited { retry_after } => {
                entry.rate_limit_count += 1;
                let bounded =
                    (*retry_after).clamp(Duration::from_secs(5), Duration::from_secs(300));
                entry.cooldown_until = Some(now + bounded);
            }
            ProviderError::NotFound | ProviderError::CooldownActive => {}
            ProviderError::Timeout
            | ProviderError::Network(_)
            | ProviderError::InvalidResponse(_) => {
                entry.failure_count += 1;
                entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
                if entry.consecutive_failures >= 4 {
                    entry.cooldown_until = Some(now + Duration::from_secs(30));
                }
            }
        }
    }

    pub fn snapshot(&self, id: ProviderId, now: Instant) -> ProviderHealthSnapshot {
        let map = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = map.get(id.as_str()) else {
            return ProviderHealthSnapshot::default();
        };
        ProviderHealthSnapshot {
            success_count: entry.success_count,
            not_found_count: entry.not_found_count,
            failure_count: entry.failure_count,
            rate_limit_count: entry.rate_limit_count,
            in_cooldown: entry.cooldown_until.is_some_and(|u| now < u),
        }
    }
}

/// Builds the default HTTP client backed by Windows Schannel TLS and HTTP gzip decompression.
pub fn build_default_http_client(timeout: Duration) -> Result<reqwest::Client, reqwest::Error> {
    reqwest::Client::builder()
        .user_agent(HALO_USER_AGENT)
        .timeout(timeout)
        .connect_timeout(Duration::from_secs(4))
        .pool_max_idle_per_host(4)
        .build()
}

/// Builds the default ordered provider roster (all public documented APIs; no HTML scrapers or private tokens).
pub fn default_providers(client: reqwest::Client) -> Vec<Box<dyn LyricsProvider>> {
    vec![
        Box::new(adapters::LastWaveProvider::new(client.clone())),
        Box::new(adapters::LrcRedProvider::new(client.clone())),
        Box::new(adapters::LyricsPlusProvider::new(client.clone())),
        Box::new(adapters::BetterLyricsProvider::new(client.clone())),
        Box::new(adapters::LrclibProvider::new(client.clone())),
        Box::new(adapters::KugouProvider::new(client)),
    ]
}
