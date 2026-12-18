//! Bounded, cancellation-safe, quality-aware multi-provider lyrics orchestrator.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Semaphore, watch};
use tokio::task::JoinSet;

use crate::cache::{CacheLookupOutcome, LyricsCache};
use crate::matching::{TrackQuery, is_better_document};
use crate::model::{LyricsDocument, SyncQuality};
use crate::provider::{LyricsProvider, ProviderError, ProviderHealthRegistry, ProviderId};

#[derive(Debug, Clone)]
pub struct OrchestratorConfig {
    pub overall_deadline: Duration,
    pub per_provider_timeout: Duration,
    pub secondary_wave_delay: Duration,
    pub max_concurrent_requests: usize,
    pub max_transient_retries: u32,
    pub retry_backoff_base: Duration,
    /// Confidence threshold required to accept a word/syllable-synced winner early.
    pub early_win_confidence: f32,
}

impl Default for OrchestratorConfig {
    fn default() -> Self {
        Self {
            overall_deadline: Duration::from_secs(10),
            per_provider_timeout: Duration::from_secs(6),
            secondary_wave_delay: Duration::from_millis(600),
            max_concurrent_requests: 4,
            max_transient_retries: 1,
            retry_backoff_base: Duration::from_millis(200),
            early_win_confidence: 0.78,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RequestOutcome {
    #[default]
    Idle,
    CacheHitMemory,
    CacheHitDisk,
    Fetched,
    PartialUpgrade,
    NotFound,
    OfflineMiss,
    Cancelled,
    TimedOut,
}

#[derive(Debug, Clone)]
pub enum FetchEvent {
    CacheHit {
        generation: u64,
        doc: Arc<LyricsDocument>,
        from_disk: bool,
    },
    Partial {
        generation: u64,
        doc: Arc<LyricsDocument>,
    },
    Completed {
        generation: u64,
        outcome: RequestOutcome,
        doc: Option<Arc<LyricsDocument>>,
        elapsed_ms: u64,
    },
}

#[derive(Default)]
pub struct OrchestratorStats {
    pub requests_started: AtomicU64,
    pub requests_cancelled: AtomicU64,
    pub stale_results_discarded: AtomicU64,
    pub cache_hits_memory: AtomicU64,
    pub cache_hits_disk: AtomicU64,
    pub cache_misses: AtomicU64,
    pub negative_cache_hits: AtomicU64,
}

pub struct LyricsOrchestrator {
    providers: Vec<Arc<dyn LyricsProvider>>,
    health: Arc<ProviderHealthRegistry>,
    cache: Arc<LyricsCache>,
    stats: Arc<OrchestratorStats>,
    config: OrchestratorConfig,
}

impl LyricsOrchestrator {
    pub fn new(
        providers: Vec<Box<dyn LyricsProvider>>,
        cache: Arc<LyricsCache>,
        config: OrchestratorConfig,
    ) -> Self {
        let mut arcs: Vec<Arc<dyn LyricsProvider>> = providers.into_iter().map(Arc::from).collect();
        arcs.sort_by_key(|p| std::cmp::Reverse(p.base_priority()));
        Self {
            providers: arcs,
            health: Arc::new(ProviderHealthRegistry::default()),
            cache,
            stats: Arc::new(OrchestratorStats::default()),
            config,
        }
    }

    pub fn cache(&self) -> &Arc<LyricsCache> {
        &self.cache
    }

    pub fn health(&self) -> &Arc<ProviderHealthRegistry> {
        &self.health
    }

    pub fn stats(&self) -> &Arc<OrchestratorStats> {
        &self.stats
    }

    /// Returns the provider IDs configured on this orchestrator in priority order.
    pub fn provider_ids(&self) -> Vec<ProviderId> {
        self.providers.iter().map(|p| p.id()).collect()
    }

    /// Fetches lyrics directly from a single configured provider with timeout & health tracking.
    pub async fn fetch_single_provider(
        &self,
        provider_id: ProviderId,
        query: &TrackQuery,
        offline_mode: bool,
    ) -> Result<LyricsDocument, ProviderError> {
        if offline_mode {
            return Err(ProviderError::CooldownActive);
        }
        let Some(provider) = self.providers.iter().find(|p| p.id() == provider_id) else {
            return Err(ProviderError::NotFound);
        };
        let res = tokio::time::timeout(self.config.per_provider_timeout, provider.fetch(query))
            .await
            .unwrap_or(Err(ProviderError::Timeout));
        match &res {
            Ok(_) => self.health.record_success(provider_id),
            Err(ProviderError::NotFound) => self.health.record_not_found(provider_id),
            Err(err) => self.health.record_error(provider_id, err, Instant::now()),
        }
        res
    }

    /// Non-disruptively probes all configured providers not in `skip_ids` to populate availability.
    #[allow(clippy::too_many_arguments)]
    pub async fn probe_providers_for_generation<F>(
        &self,
        query: TrackQuery,
        skip_ids: Vec<ProviderId>,
        expected_generation: u64,
        active_generation: Arc<AtomicU64>,
        cancel_rx: watch::Receiver<bool>,
        offline_mode: bool,
        mut on_result: F,
    ) where
        F: FnMut(ProviderId, Result<LyricsDocument, ProviderError>) + Send,
    {
        if offline_mode || query.title.trim().is_empty() {
            return;
        }
        let sem = Arc::new(Semaphore::new(self.config.max_concurrent_requests.max(1)));
        let mut join_set: JoinSet<(ProviderId, Result<LyricsDocument, ProviderError>)> =
            JoinSet::new();

        for provider in &self.providers {
            let pid = provider.id();
            if skip_ids.contains(&pid) {
                continue;
            }
            let p = provider.clone();
            let q = query.clone();
            let health = self.health.clone();
            let sem = sem.clone();
            let timeout = self.config.per_provider_timeout;
            let mut local_cancel = cancel_rx.clone();
            let active_gen = active_generation.clone();
            join_set.spawn(async move {
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (pid, Err(ProviderError::CooldownActive));
                };
                if *local_cancel.borrow()
                    || active_gen.load(Ordering::Acquire) != expected_generation
                {
                    return (pid, Err(ProviderError::CooldownActive));
                }
                let res = tokio::select! {
                    _ = local_cancel.changed() => Err(ProviderError::CooldownActive),
                    r = tokio::time::timeout(timeout, p.fetch(&q)) => {
                        r.unwrap_or(Err(ProviderError::Timeout))
                    }
                };
                match &res {
                    Ok(_) => health.record_success(pid),
                    Err(ProviderError::NotFound) => health.record_not_found(pid),
                    Err(err) => health.record_error(pid, err, Instant::now()),
                }
                (pid, res)
            });
        }

        while let Some(joined) = join_set.join_next().await {
            if *cancel_rx.borrow()
                || active_generation.load(Ordering::Acquire) != expected_generation
            {
                join_set.abort_all();
                return;
            }
            if let Ok((pid, res)) = joined {
                on_result(pid, res);
            }
        }
    }

    /// Resolves lyrics for `query`, stopping early on cancellation, track generation mismatch, or best match.
    #[allow(clippy::too_many_arguments)]
    pub async fn resolve_for_generation<F>(
        &self,
        query: TrackQuery,
        expected_generation: u64,
        active_generation: Arc<AtomicU64>,
        cancel_rx: watch::Receiver<bool>,
        offline_mode: bool,
        force_refresh: bool,
        mut on_event: F,
    ) -> RequestOutcome
    where
        F: FnMut(FetchEvent) + Send,
    {
        let start = Instant::now();
        self.stats.requests_started.fetch_add(1, Ordering::Relaxed);

        let is_stale = || -> bool {
            *cancel_rx.borrow() || active_generation.load(Ordering::Acquire) != expected_generation
        };

        if is_stale() {
            self.stats
                .requests_cancelled
                .fetch_add(1, Ordering::Relaxed);
            return RequestOutcome::Cancelled;
        }

        if query.title.trim().is_empty() && query.normalized_isrc().is_none() {
            on_event(FetchEvent::Completed {
                generation: expected_generation,
                outcome: RequestOutcome::NotFound,
                doc: None,
                elapsed_ms: 0,
            });
            return RequestOutcome::NotFound;
        }

        // 1. Check bounded two-tier cache before touching the network.
        if !force_refresh {
            let lookup = self.cache.get(&query, offline_mode);
            match lookup.outcome {
                CacheLookupOutcome::HitMemory => {
                    self.stats.cache_hits_memory.fetch_add(1, Ordering::Relaxed);
                    if let Some(doc) = lookup.document {
                        if is_stale() {
                            self.stats
                                .stale_results_discarded
                                .fetch_add(1, Ordering::Relaxed);
                            return RequestOutcome::Cancelled;
                        }
                        on_event(FetchEvent::CacheHit {
                            generation: expected_generation,
                            doc: doc.clone(),
                            from_disk: false,
                        });
                        on_event(FetchEvent::Completed {
                            generation: expected_generation,
                            outcome: RequestOutcome::CacheHitMemory,
                            doc: Some(doc),
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                        return RequestOutcome::CacheHitMemory;
                    }
                }
                CacheLookupOutcome::HitDisk => {
                    self.stats.cache_hits_disk.fetch_add(1, Ordering::Relaxed);
                    if let Some(doc) = lookup.document {
                        if is_stale() {
                            self.stats
                                .stale_results_discarded
                                .fetch_add(1, Ordering::Relaxed);
                            return RequestOutcome::Cancelled;
                        }
                        on_event(FetchEvent::CacheHit {
                            generation: expected_generation,
                            doc: doc.clone(),
                            from_disk: true,
                        });
                        on_event(FetchEvent::Completed {
                            generation: expected_generation,
                            outcome: RequestOutcome::CacheHitDisk,
                            doc: Some(doc),
                            elapsed_ms: start.elapsed().as_millis() as u64,
                        });
                        return RequestOutcome::CacheHitDisk;
                    }
                }
                CacheLookupOutcome::NegativeHit => {
                    self.stats
                        .negative_cache_hits
                        .fetch_add(1, Ordering::Relaxed);
                    on_event(FetchEvent::Completed {
                        generation: expected_generation,
                        outcome: RequestOutcome::NotFound,
                        doc: None,
                        elapsed_ms: start.elapsed().as_millis() as u64,
                    });
                    return RequestOutcome::NotFound;
                }
                CacheLookupOutcome::Miss => {
                    self.stats.cache_misses.fetch_add(1, Ordering::Relaxed);
                }
            }
        }

        if offline_mode || self.providers.is_empty() {
            let outcome = if offline_mode {
                RequestOutcome::OfflineMiss
            } else {
                RequestOutcome::NotFound
            };
            on_event(FetchEvent::Completed {
                generation: expected_generation,
                outcome,
                doc: None,
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
            return outcome;
        }

        // 2. Concurrent provider race with bounded concurrency, staged waves, retry, and deadline.
        let sem = Arc::new(Semaphore::new(self.config.max_concurrent_requests.max(1)));
        let mut join_set: JoinSet<(ProviderId, Result<LyricsDocument, ProviderError>)> =
            JoinSet::new();

        for (idx, provider) in self.providers.iter().enumerate() {
            let p = provider.clone();
            let q = query.clone();
            let health = self.health.clone();
            let sem = sem.clone();
            let cfg = self.config.clone();
            let mut local_cancel = cancel_rx.clone();
            let active_gen = active_generation.clone();
            let wave_delay = if idx < 3 {
                Duration::ZERO
            } else {
                cfg.secondary_wave_delay
            };

            join_set.spawn(async move {
                if !wave_delay.is_zero() {
                    tokio::select! {
                        _ = tokio::time::sleep(wave_delay) => {}
                        _ = local_cancel.changed() => {
                            return (p.id(), Err(ProviderError::CooldownActive));
                        }
                    }
                }
                if *local_cancel.borrow()
                    || active_gen.load(Ordering::Acquire) != expected_generation
                {
                    return (p.id(), Err(ProviderError::CooldownActive));
                }

                let Ok(_permit) = sem.acquire_owned().await else {
                    return (p.id(), Err(ProviderError::CooldownActive));
                };

                let pid = p.id();
                if !health.can_attempt(pid, Instant::now()) {
                    return (pid, Err(ProviderError::CooldownActive));
                }

                let max_attempts = cfg.max_transient_retries.saturating_add(1);
                let mut attempt = 0u32;
                loop {
                    attempt += 1;
                    if *local_cancel.borrow()
                        || active_gen.load(Ordering::Acquire) != expected_generation
                    {
                        return (pid, Err(ProviderError::CooldownActive));
                    }

                    let res = tokio::select! {
                        _ = local_cancel.changed() => Err(ProviderError::CooldownActive),
                        r = tokio::time::timeout(cfg.per_provider_timeout, p.fetch(&q)) => {
                            r.unwrap_or(Err(ProviderError::Timeout))
                        }
                    };

                    match &res {
                        Ok(_) => {
                            health.record_success(pid);
                            return (pid, res);
                        }
                        Err(ProviderError::NotFound) => {
                            health.record_not_found(pid);
                            return (pid, res);
                        }
                        Err(err) => {
                            health.record_error(pid, err, Instant::now());
                            if attempt >= max_attempts || !err.is_transient() {
                                return (pid, res);
                            }
                            let backoff = cfg.retry_backoff_base.saturating_mul(attempt);
                            tokio::select! {
                                _ = tokio::time::sleep(backoff) => {}
                                _ = local_cancel.changed() => {
                                    return (pid, Err(ProviderError::CooldownActive));
                                }
                            }
                        }
                    }
                }
            });
        }

        let mut best: Option<Arc<LyricsDocument>> = None;
        let mut timed_out = false;
        let deadline_sleep = tokio::time::sleep(self.config.overall_deadline);
        tokio::pin!(deadline_sleep);
        let mut cancel_watch = cancel_rx.clone();

        loop {
            tokio::select! {
                _ = cancel_watch.changed(), if !*cancel_watch.borrow() => {}
                _ = &mut deadline_sleep => {
                    timed_out = true;
                    break;
                }
                next = join_set.join_next() => {
                    let Some(joined) = next else { break; };
                    if is_stale() {
                        join_set.abort_all();
                        self.stats.stale_results_discarded.fetch_add(1, Ordering::Relaxed);
                        self.stats.requests_cancelled.fetch_add(1, Ordering::Relaxed);
                        return RequestOutcome::Cancelled;
                    }
                    let Ok((_pid, Ok(doc))) = joined else { continue; };
                    if doc.is_empty() {
                        continue;
                    }
                    let replace = best
                        .as_ref()
                        .is_none_or(|cur| is_better_document(&doc, cur));
                    if !replace {
                        continue;
                    }
                    let arc_doc = Arc::new(doc);
                    best = Some(arc_doc.clone());

                    let won_top_tier = matches!(
                        arc_doc.sync_quality,
                        SyncQuality::Word | SyncQuality::Syllable
                    ) && arc_doc.match_confidence >= self.config.early_win_confidence;

                    if won_top_tier {
                        break;
                    }
                    on_event(FetchEvent::Partial {
                        generation: expected_generation,
                        doc: arc_doc,
                    });
                }
            }
            if is_stale() {
                join_set.abort_all();
                self.stats
                    .stale_results_discarded
                    .fetch_add(1, Ordering::Relaxed);
                self.stats
                    .requests_cancelled
                    .fetch_add(1, Ordering::Relaxed);
                return RequestOutcome::Cancelled;
            }
        }

        join_set.abort_all();

        if is_stale() {
            self.stats
                .stale_results_discarded
                .fetch_add(1, Ordering::Relaxed);
            self.stats
                .requests_cancelled
                .fetch_add(1, Ordering::Relaxed);
            return RequestOutcome::Cancelled;
        }

        if let Some(winner) = best {
            self.cache.put(&query, winner.clone());
            let outcome = RequestOutcome::Fetched;
            on_event(FetchEvent::Completed {
                generation: expected_generation,
                outcome,
                doc: Some(winner),
                elapsed_ms: start.elapsed().as_millis() as u64,
            });
            return outcome;
        }

        let outcome = if timed_out {
            RequestOutcome::TimedOut
        } else {
            self.cache.put_negative(&query, "all providers missed");
            RequestOutcome::NotFound
        };
        on_event(FetchEvent::Completed {
            generation: expected_generation,
            outcome,
            doc: None,
            elapsed_ms: start.elapsed().as_millis() as u64,
        });
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{LyricLine, LyricsFormat, TimingProvenance, VocalAgent};
    use crate::provider::BoxFuture;

    struct MockProvider {
        id: ProviderId,
        delay: Duration,
        priority: u8,
        result: Result<LyricsDocument, ProviderError>,
        calls: Arc<AtomicU64>,
    }

    impl LyricsProvider for MockProvider {
        fn id(&self) -> ProviderId {
            self.id
        }
        fn base_priority(&self) -> u8 {
            self.priority
        }
        fn supports_word_sync(&self) -> bool {
            true
        }
        fn fetch<'a>(
            &'a self,
            _query: &'a TrackQuery,
        ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
            Box::pin(async move {
                self.calls.fetch_add(1, Ordering::Relaxed);
                if !self.delay.is_zero() {
                    tokio::time::sleep(self.delay).await;
                }
                self.result.clone()
            })
        }
    }

    fn doc(provider: &str, quality: SyncQuality, conf: f32) -> LyricsDocument {
        LyricsDocument {
            provider_id: provider.to_owned(),
            format: LyricsFormat::Lrc,
            sync_quality: quality,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: conf,
            matched_title: Some("Track".into()),
            matched_artist: Some("Artist".into()),
            matched_duration_ms: Some(180_000),
            instrumental: false,
            lines: vec![LyricLine {
                start_ms: 1_000,
                end_ms: Some(4_000),
                text: "Test lyric".into(),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            }],
            instrumental_intervals: Vec::new(),
            attribution: None,
        }
    }

    #[tokio::test]
    async fn upgrades_fast_line_sync_with_slower_word_sync() {
        let calls_fast = Arc::new(AtomicU64::new(0));
        let calls_word = Arc::new(AtomicU64::new(0));
        let providers: Vec<Box<dyn LyricsProvider>> = vec![
            Box::new(MockProvider {
                id: ProviderId::Lrclib,
                delay: Duration::from_millis(5),
                priority: 70,
                result: Ok(doc("lrclib", SyncQuality::Line, 0.95)),
                calls: calls_fast,
            }),
            Box::new(MockProvider {
                id: ProviderId::LastWave,
                delay: Duration::from_millis(45),
                priority: 100,
                result: Ok(doc("lastwave", SyncQuality::Word, 0.96)),
                calls: calls_word,
            }),
        ];

        let cache = Arc::new(LyricsCache::memory_only());
        let orch = LyricsOrchestrator::new(
            providers,
            cache.clone(),
            OrchestratorConfig {
                secondary_wave_delay: Duration::ZERO,
                ..Default::default()
            },
        );

        let query = TrackQuery::from_metadata("Track", "Artist", None, Some(180_000));
        let active_gen = Arc::new(AtomicU64::new(7));
        let (_tx, rx) = watch::channel(false);
        let mut seen_providers = Vec::new();

        let outcome =
            orch.resolve_for_generation(query.clone(), 7, active_gen, rx, false, false, |ev| {
                match ev {
                    FetchEvent::Partial { doc, .. } => {
                        seen_providers.push(format!("partial:{}", doc.provider_id))
                    }
                    FetchEvent::Completed { doc: Some(d), .. } => {
                        seen_providers.push(format!("final:{}", d.provider_id))
                    }
                    _ => {}
                }
            })
            .await;

        assert_eq!(outcome, RequestOutcome::Fetched);
        assert_eq!(seen_providers, vec!["partial:lrclib", "final:lastwave"]);

        // Second lookup must hit memory cache without calling providers again.
        let mut hit_disk = Some(true);
        let active_gen2 = Arc::new(AtomicU64::new(8));
        let (_tx2, rx2) = watch::channel(false);
        let outcome2 = orch
            .resolve_for_generation(query, 8, active_gen2, rx2, false, false, |ev| {
                if let FetchEvent::CacheHit { from_disk, .. } = ev {
                    hit_disk = Some(from_disk);
                }
            })
            .await;
        assert_eq!(outcome2, RequestOutcome::CacheHitMemory);
        assert_eq!(hit_disk, Some(false));
    }

    #[tokio::test]
    async fn stale_generation_and_cancellation_never_pollute_cache() {
        let calls = Arc::new(AtomicU64::new(0));
        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(MockProvider {
            id: ProviderId::LastWave,
            delay: Duration::from_millis(40),
            priority: 100,
            result: Ok(doc("lastwave", SyncQuality::Word, 0.99)),
            calls,
        })];
        let cache = Arc::new(LyricsCache::memory_only());
        let orch = LyricsOrchestrator::new(providers, cache.clone(), OrchestratorConfig::default());

        let query = TrackQuery::from_metadata("Old Track", "Artist", None, Some(180_000));
        let active_gen = Arc::new(AtomicU64::new(1));
        let (tx, rx) = watch::channel(false);

        let gen_bump = active_gen.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            gen_bump.store(2, Ordering::Release);
            let _ = tx.send(true);
        });

        let mut emitted = false;
        let outcome = orch
            .resolve_for_generation(query.clone(), 1, active_gen, rx, false, false, |_| {
                emitted = true;
            })
            .await;

        assert_eq!(outcome, RequestOutcome::Cancelled);
        assert!(!emitted);
        assert_eq!(cache.get(&query, false).outcome, CacheLookupOutcome::Miss);
        assert!(orch.stats().stale_results_discarded.load(Ordering::Relaxed) >= 1);
    }

    #[tokio::test]
    async fn rate_limit_retry_after_and_timeout_handled_cleanly() {
        struct RateLimitedProvider;
        impl LyricsProvider for RateLimitedProvider {
            fn id(&self) -> ProviderId {
                ProviderId::Lrclib
            }
            fn base_priority(&self) -> u8 {
                90
            }
            fn supports_word_sync(&self) -> bool {
                false
            }
            fn fetch<'a>(
                &'a self,
                _q: &'a TrackQuery,
            ) -> BoxFuture<'a, Result<LyricsDocument, ProviderError>> {
                Box::pin(async {
                    Err(ProviderError::RateLimited {
                        retry_after: Duration::from_secs(60),
                    })
                })
            }
        }

        let providers: Vec<Box<dyn LyricsProvider>> = vec![Box::new(RateLimitedProvider)];
        let cache = Arc::new(LyricsCache::memory_only());
        let orch = LyricsOrchestrator::new(providers, cache, OrchestratorConfig::default());
        let q = TrackQuery::from_metadata("Track", "Artist", None, None);
        let active_gen = Arc::new(AtomicU64::new(1));
        let (_tx, rx) = watch::channel(false);
        let outcome = orch
            .resolve_for_generation(q, 1, active_gen, rx, false, false, |_| {})
            .await;
        assert_eq!(outcome, RequestOutcome::NotFound);
        let health = orch.health().snapshot(ProviderId::Lrclib, Instant::now());
        assert_eq!(health.rate_limit_count, 1);
        assert!(health.in_cooldown);
    }

    #[tokio::test]
    #[ignore = "hits live internet endpoints; run with --ignored --nocapture"]
    async fn live_provider_integration_and_cache_latency() {
        use crate::provider::{build_default_http_client, default_providers};

        let client = build_default_http_client(Duration::from_secs(6)).unwrap();
        let providers = default_providers(client);
        let temp_db =
            std::env::temp_dir().join(format!("halo_live_test_{}.db", std::process::id()));
        let _ = std::fs::remove_file(&temp_db);
        let cache = Arc::new(LyricsCache::open(temp_db.clone()));
        let orch = LyricsOrchestrator::new(providers, cache.clone(), OrchestratorConfig::default());

        let queries = [
            TrackQuery::from_metadata(
                "Wildest Dreams",
                "Taylor Swift",
                Some("1989".into()),
                Some(220_000),
            ),
            TrackQuery::from_metadata(
                "Blinding Lights",
                "The Weeknd",
                Some("After Hours".into()),
                Some(200_000),
            ),
            TrackQuery::from_metadata(
                "夜に駆ける",
                "YOASOBI",
                Some("THE BOOK".into()),
                Some(259_000),
            ),
        ];

        for (idx, q) in queries.iter().enumerate() {
            let track_gen = (idx + 1) as u64;
            let active = Arc::new(AtomicU64::new(track_gen));
            let (_tx, rx) = watch::channel(false);
            let t0 = Instant::now();
            let mut winner: Option<Arc<LyricsDocument>> = None;
            let outcome = orch
                .resolve_for_generation(
                    q.clone(),
                    track_gen,
                    active.clone(),
                    rx,
                    false,
                    false,
                    |ev| {
                        if let FetchEvent::Completed { doc, .. } = ev {
                            winner = doc;
                        }
                    },
                )
                .await;
            let cold_ms = t0.elapsed().as_secs_f64() * 1000.0;
            println!(
                "[LIVE] \"{}\" - \"{}\" => {:?} in {:.2} ms | provider={} quality={:?} lines={} conf={:.2}",
                q.title,
                q.artist,
                outcome,
                cold_ms,
                winner.as_ref().map_or("-", |d| d.provider_id.as_str()),
                winner
                    .as_ref()
                    .map_or(SyncQuality::None, |d| d.sync_quality),
                winner.as_ref().map_or(0, |d| d.lines.len()),
                winner.as_ref().map_or(0.0, |d| d.match_confidence),
            );

            // Second lookup hits in-memory cache cleanly.
            let (_tx2, rx2) = watch::channel(false);
            let t1 = Instant::now();
            let cached_outcome = orch
                .resolve_for_generation(
                    q.clone(),
                    track_gen + 100,
                    Arc::new(AtomicU64::new(track_gen + 100)),
                    rx2,
                    false,
                    false,
                    |_| {},
                )
                .await;
            let warm_us = t1.elapsed().as_secs_f64() * 1_000_000.0;
            println!(
                "[CACHE-WARM] \"{}\" => {:?} in {:.2} us",
                q.title, cached_outcome, warm_us
            );
        }

        let _ = std::fs::remove_file(&temp_db);
    }
}
