#![cfg(windows)]

use halo_lyrics::{
    coordinator::*, gpu_resources::gpu_services::*, model::*, style_code::gpu::CodeRenderer,
    style_design::gpu::*, style_notifs::gpu::*, style_renderer::gpu::*, sync::SyncEngine,
    typography::dwrite_engine::TypographyEngine,
};
use std::sync::Arc;
use windows::{
    Win32::Graphics::{
        Direct2D::*, Direct3D::D3D_DRIVER_TYPE_HARDWARE, Direct3D11::*, Dxgi::IDXGIDevice,
    },
    core::Interface,
};

#[test]
fn surface() {
    std::fs::create_dir_all("../../../build/mirror").unwrap();
    // SAFETY: COM objects stay on this thread. Each mapped BGRA row is copied before Unmap.
    unsafe {
        let (mut dev, mut c) = (None, None);
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut c),
        )
        .unwrap();
        let (device, ctx) = (dev.unwrap(), c.unwrap());
        let factory: ID2D1Factory1 =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let dc = factory
            .CreateDevice(&device.cast::<IDXGIDevice>().unwrap())
            .unwrap()
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .unwrap();
        let viewport_dip = (1280., 800.);
        let dpi = 144.;
        for (idx, file) in [
            (5, "weather"),
            (11, "notes"),
            (13, "route"),
            (24, "city"),
            (6, "notifs"),
        ] {
            let mut doc: LyricsDocument = serde_json::from_value(serde_json::json!({
                "provider_id": "fixture",
                "format": LyricsFormat::EnhancedLrc,
                "sync_quality": SyncQuality::Line,
                "timing_provenance": TimingProvenance::GenuineProvider,
                "match_confidence": 1.0
            }))
            .unwrap();
            let examples = [
                "Evening rehearsal",
                "The first light in the hallway",
                "A few more bars before the next change",
                "A second voice joins the refrain",
                "Two beats and a breath",
                "Under the midnight sky",
                "An open window by the studio",
                "The last seat in the back row",
                "Remember the bridge",
                "Leave a little room for the piano and the strings",
                "One more take",
                "A page for each verse",
                "The lights are fading",
                "Driving home",
                "All the windows open",
            ];
            for i in 0..=idx {
                let t = i as u64 * 4000;
                let text = if i == 24 {
                    "Arriving in Paris"
                } else {
                    examples.get(i).copied().unwrap_or("A few bars of quiet")
                };
                doc.lines.push(LyricLine {
                    start_ms: t,
                    end_ms: Some(t + 4000),
                    text: text.into(),
                    agent: VocalAgent::Main,
                    translation: None,
                    transliteration: None,
                    is_background: false,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::Untimed,
                });
            }
            let doc = Arc::new(doc);
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc.clone()));
            let eval = SyncEvalResult {
                doc: Some(doc.clone()),
                frame: Some(eng.query(idx as u64 * 4000 + 1400)),
                track_meta: Some(Arc::new(TrackHeaderInfo {
                    title: "Evening Sessions".into(),
                    artist: "Studio Six".into(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let mut r: Box<dyn StyleRenderer> = if file == "notifs" {
                Box::<NativeNotifsRenderer>::default()
            } else {
                Box::<NativeDesignRenderer>::default()
            };
            r.on_track_changed(0, 0, Some(&doc), None);
            r.on_seek_or_offset(&eval);
            for _ in 0..90 {
                r.tick(1. / 60., &eval);
            }
            let mut typ = TypographyEngine::create().unwrap();
            let mut atlas = TextureSpriteAtlas::default();
            let mut cache = SettledCardCache::default();
            let mut glow = WordGlowCache::default();
            let mut glass = SharedGlassMaterial::default();
            let mut art = ArtworkTextureManager::default();
            let services = RenderServices {
                device_generation: 1,
                typography: &mut typ,
                atlas: &mut atlas,
                settled_cards: &mut cache,
                word_glow: &mut glow,
                glass: &mut glass,
                artwork: &mut art,
            };
            let mut pc = PrepareContext {
                d3d_device: &device,
                d3d_context: &ctx,
                d2d_factory: &factory,
                d2d_dc: &dc,
                viewport_dip,
                dpi,
                services,
            };
            r.prepare_gpu(&mut pc, &eval);
            let bmp = bake_d2d_target_bitmap(&dc, 1920, 1200, dpi, |dc| {
                r.render(
                    &mut RenderFrameContext {
                        d2d_factory: &factory,
                        d2d_dc: dc,
                        d2d_rt: dc,
                        viewport_dip,
                        dpi,
                        services: pc.services,
                    },
                    &eval,
                )
            })
            .unwrap();
            let read = dc
                .CreateBitmap(
                    bmp.GetPixelSize(),
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: bmp.GetPixelFormat(),
                        dpiX: dpi,
                        dpiY: dpi,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_CANNOT_DRAW
                            | D2D1_BITMAP_OPTIONS_CPU_READ,
                        ..Default::default()
                    },
                )
                .unwrap();
            read.CopyFromBitmap(None, &bmp, None).unwrap();
            let data = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut buf = Vec::new();
            for y in 0..1200 {
                buf.extend_from_slice(std::slice::from_raw_parts(
                    data.bits.add((y * data.pitch) as usize),
                    1920 * 4,
                ));
            }
            read.Unmap().unwrap();
            if file == "notifs" {
                // At x 1130 the blue channel drops from each card into the gap below it.
                let blue = |y: usize| buf[(y * 1920 + 1130) * 4];
                for y in [395, 498, 599, 702, 808, 913] {
                    assert!(blue(y - 4) > blue(y + 4), "missing card edge near y={y}");
                }
            }
            std::fs::write(format!("../../../build/mirror/{file}.bgra"), buf).unwrap();
        }
    }
}

#[test]
fn polish_continuity_and_whole_word() {
    std::fs::create_dir_all("../../../build/mirror/polish").unwrap();
    // SAFETY: COM resources stay strictly on this thread and each mapped CPU bitmap is unmapped before reuse.
    unsafe {
        let (mut dev, mut c) = (None, None);
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut c),
        )
        .unwrap();
        let (device, ctx) = (dev.unwrap(), c.unwrap());
        let factory: ID2D1Factory1 =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let dc = factory
            .CreateDevice(&device.cast::<IDXGIDevice>().unwrap())
            .unwrap()
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .unwrap();
        let viewport_dip = (1280., 800.);
        let dpi = 144.;

        let capture = |r: &mut dyn StyleRenderer,
                       eval: &SyncEvalResult,
                       typ: &mut TypographyEngine,
                       atlas: &mut TextureSpriteAtlas,
                       cache: &mut SettledCardCache,
                       glow: &mut WordGlowCache,
                       glass: &mut SharedGlassMaterial,
                       art: &mut ArtworkTextureManager|
         -> Vec<u8> {
            let mut pc = PrepareContext {
                d3d_device: &device,
                d3d_context: &ctx,
                d2d_factory: &factory,
                d2d_dc: &dc,
                viewport_dip,
                dpi,
                services: RenderServices {
                    device_generation: 1,
                    typography: typ,
                    atlas,
                    settled_cards: cache,
                    word_glow: glow,
                    glass,
                    artwork: art,
                },
            };
            r.prepare_gpu(&mut pc, eval);
            let bmp = bake_d2d_target_bitmap(&dc, 1920, 1200, dpi, |dc_rt| {
                r.render(
                    &mut RenderFrameContext {
                        d2d_factory: &factory,
                        d2d_dc: dc_rt,
                        d2d_rt: dc_rt,
                        viewport_dip,
                        dpi,
                        services: pc.services,
                    },
                    eval,
                )
            })
            .unwrap();
            let read = dc
                .CreateBitmap(
                    bmp.GetPixelSize(),
                    None,
                    0,
                    &D2D1_BITMAP_PROPERTIES1 {
                        pixelFormat: bmp.GetPixelFormat(),
                        dpiX: dpi,
                        dpiY: dpi,
                        bitmapOptions: D2D1_BITMAP_OPTIONS_CANNOT_DRAW
                            | D2D1_BITMAP_OPTIONS_CPU_READ,
                        ..Default::default()
                    },
                )
                .unwrap();
            read.CopyFromBitmap(None, &bmp, None).unwrap();
            let data = read.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut buf = Vec::with_capacity(1920 * 1200 * 4);
            for y in 0..1200 {
                buf.extend_from_slice(std::slice::from_raw_parts(
                    data.bits.add((y * data.pitch) as usize),
                    1920 * 4,
                ));
            }
            read.Unmap().unwrap();
            buf
        };

        let mut typ = TypographyEngine::create().unwrap();
        let mut atlas = TextureSpriteAtlas::default();
        let mut cache = SettledCardCache::default();
        let mut glow = WordGlowCache::default();
        let mut glass = SharedGlassMaterial::default();
        let mut art = ArtworkTextureManager::default();

        // 1. Code style continuity across active lines and 250ms inter-line gap
        let mut code_lines = Vec::new();
        for i in 0..8 {
            let start = i as u64 * 2000 + 250;
            code_lines.push(LyricLine {
                start_ms: start,
                end_ms: Some(start + 1700),
                text: format!("Signal line number {}", i + 1),
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens: Vec::new(),
                tokens_provenance: TimingProvenance::GenuineProvider,
            });
        }
        let code_doc = Arc::new(LyricsDocument {
            provider_id: "polish_code".into(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Line,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: None,
            matched_artist: None,
            matched_duration_ms: None,
            attribution: None,
            instrumental: false,
            instrumental_intervals: Vec::new(),
            lines: code_lines,
        });
        let mut eng_code = SyncEngine::new();
        eng_code.set_document(Some(code_doc.clone()));
        let mut code_r = CodeRenderer::default();
        code_r.on_track_changed(10, 1, Some(&code_doc), None);
        let code_times = [9000u64, 9800, 10050, 10200, 10300, 10420, 10600, 11000];
        let mut init_ev = SyncEvalResult {
            track_generation: 10,
            doc_revision: 1,
            doc: Some(code_doc.clone()),
            frame: Some(eng_code.query(code_times[0])),
            is_advancing: true,
            ..Default::default()
        };
        code_r.on_seek_or_offset(&init_ev);
        for (idx, &t_ms) in code_times.iter().enumerate() {
            init_ev.frame = Some(eng_code.query(t_ms));
            init_ev.effective_position_ms = t_ms;
            code_r.tick(0.033, &init_ev);
            let frame_buf = capture(
                &mut code_r,
                &init_ev,
                &mut typ,
                &mut atlas,
                &mut cache,
                &mut glow,
                &mut glass,
                &mut art,
            );
            let lit_pixels = frame_buf
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 35 || px[1] > 35 || px[2] > 35)
                .count();
            assert!(
                lit_pixels > 400,
                "Code composition blanked at frame={idx} t_ms={t_ms} (lit={lit_pixels})"
            );
            std::fs::write(
                format!("../../../build/mirror/polish/code-{idx:02}.bgra"),
                frame_buf,
            )
            .unwrap();
        }

        // 2. Native Design & Native Notifs whole-word syllable revelation (Beyond / Beyond the / Beyond the horizon)
        let syll_doc = Arc::new(LyricsDocument {
            provider_id: "polish_syll".into(),
            format: LyricsFormat::Ttml,
            sync_quality: SyncQuality::Syllable,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: Some("Horizon".into()),
            matched_artist: Some("Halo Test".into()),
            matched_duration_ms: None,
            attribution: None,
            instrumental: false,
            instrumental_intervals: Vec::new(),
            lines: vec![
                LyricLine {
                    start_ms: 0,
                    end_ms: Some(900),
                    text: "Evening settles".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 1000,
                    end_ms: Some(3200),
                    text: "Beyond the horizon".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: vec![
                        LyricToken {
                            start_ms: 1000,
                            end_ms: Some(1300),
                            text: "Be".into(),
                            is_background: false,
                            is_syllable: true,
                        },
                        LyricToken {
                            start_ms: 1300,
                            end_ms: Some(1650),
                            text: "yond".into(),
                            is_background: false,
                            is_syllable: true,
                        },
                        LyricToken {
                            start_ms: 1700,
                            end_ms: Some(2100),
                            text: "the".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 2200,
                            end_ms: Some(2500),
                            text: "ho".into(),
                            is_background: false,
                            is_syllable: true,
                        },
                        LyricToken {
                            start_ms: 2500,
                            end_ms: Some(2800),
                            text: "ri".into(),
                            is_background: false,
                            is_syllable: true,
                        },
                        LyricToken {
                            start_ms: 2800,
                            end_ms: Some(3200),
                            text: "zon".into(),
                            is_background: false,
                            is_syllable: true,
                        },
                    ],
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
            ],
        });
        let mut eng_syll = SyncEngine::new();
        eng_syll.set_document(Some(syll_doc.clone()));

        let design_meta = Some(Arc::new(TrackHeaderInfo {
            title: "Horizon".into(),
            artist: "Halo Test".into(),
            ..Default::default()
        }));

        for (tag, is_notifs) in [("design", false), ("notifs", true)] {
            let mut r: Box<dyn StyleRenderer> = if is_notifs {
                Box::<NativeNotifsRenderer>::default()
            } else {
                Box::<NativeDesignRenderer>::default()
            };
            r.on_track_changed(20, 1, Some(&syll_doc), design_meta.as_deref());
            let mut ev = SyncEvalResult {
                track_generation: 20,
                doc_revision: 1,
                doc: Some(syll_doc.clone()),
                frame: Some(eng_syll.query(1100)),
                effective_position_ms: 1100,
                track_meta: design_meta.clone(),
                is_advancing: true,
                ..Default::default()
            };
            r.on_seek_or_offset(&ev);
            for _ in 0..90 {
                r.tick(1.0 / 60.0, &ev);
            }
            // Compare pairs at mid-first-syllable vs mid-second-syllable: MUST be 100% pixel-identical!
            // Pair 1: 1100ms ("Be" active) vs 1450ms ("yond" active) -> full word "Beyond" already rendered
            // Pair 2: 2250ms ("ho" active) vs 2950ms ("zon" active) -> full word "horizon" already rendered
            let times = [1100u64, 1450, 1800, 2250, 2950];
            let mut frames = Vec::with_capacity(times.len());
            for (idx, &t_ms) in times.iter().enumerate() {
                ev.frame = Some(eng_syll.query(t_ms));
                ev.effective_position_ms = t_ms;
                let buf = capture(
                    &mut *r, &ev, &mut typ, &mut atlas, &mut cache, &mut glow, &mut glass, &mut art,
                );
                std::fs::write(
                    format!("../../../build/mirror/polish/{tag}-{idx:02}.bgra"),
                    &buf,
                )
                .unwrap();
                frames.push(buf);
            }
            assert_eq!(
                frames[0], frames[1],
                "{tag}: partial syllable/clip leak between 1100ms and 1450ms!"
            );
            assert_eq!(
                frames[3], frames[4],
                "{tag}: partial syllable/clip leak between 2250ms and 2950ms!"
            );
            assert_ne!(
                frames[1], frames[2],
                "{tag}: word 'the' failed to activate at 1800ms!"
            );
            assert_ne!(
                frames[2], frames[3],
                "{tag}: word 'horizon' failed to activate at 2250ms!"
            );
        }

        // 3. Hotfix trailing-space word-sync progression ("Music moves us forward") + backward seek + pause invariance
        let trailing_doc = Arc::new(LyricsDocument {
            provider_id: "polish_hotfix".into(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: Some("Pulse".into()),
            matched_artist: Some("Halo Hotfix".into()),
            matched_duration_ms: None,
            attribution: None,
            instrumental: false,
            instrumental_intervals: Vec::new(),
            lines: vec![
                LyricLine {
                    start_ms: 0,
                    end_ms: Some(90),
                    text: "Intro".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 100,
                    end_ms: Some(2000),
                    text: "Music moves us forward".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: vec![
                        LyricToken {
                            start_ms: 100,
                            end_ms: Some(400),
                            text: "Music ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 400,
                            end_ms: Some(800),
                            text: "moves ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 800,
                            end_ms: Some(1200),
                            text: "us ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 1200,
                            end_ms: Some(2000),
                            text: "forward".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                    ],
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
            ],
        });
        let mut eng_hot = SyncEngine::new();
        eng_hot.set_document(Some(trailing_doc.clone()));
        for (tag, is_notifs) in [("hotfix-design", false), ("hotfix-notifs", true)] {
            let mut r: Box<dyn StyleRenderer> = if is_notifs {
                Box::<NativeNotifsRenderer>::default()
            } else {
                Box::<NativeDesignRenderer>::default()
            };
            r.on_track_changed(30, 1, Some(&trailing_doc), design_meta.as_deref());
            let mut ev = SyncEvalResult {
                track_generation: 30,
                doc_revision: 1,
                doc: Some(trailing_doc.clone()),
                frame: Some(eng_hot.query(100)),
                effective_position_ms: 100,
                track_meta: design_meta.clone(),
                is_advancing: true,
                ..Default::default()
            };
            r.on_seek_or_offset(&ev);
            for _ in 0..90 {
                r.tick(1.0 / 60.0, &ev);
            }
            // Capture 100ms ("Music"), 400ms ("Music moves"), 800ms ("Music moves us"),
            // 1200ms ("Music moves us forward"), then seek back to 400ms and pause at 400ms.
            let probes = [
                (100u64, true),
                (400, true),
                (800, true),
                (1200, true),
                (400, true),
                (400, false),
            ];
            let mut white_counts = Vec::with_capacity(probes.len());
            let mut bufs = Vec::with_capacity(probes.len());
            for (idx, &(t_ms, playing)) in probes.iter().enumerate() {
                ev.frame = Some(eng_hot.query(t_ms));
                ev.effective_position_ms = t_ms;
                ev.is_advancing = playing;
                let buf = capture(
                    &mut *r, &ev, &mut typ, &mut atlas, &mut cache, &mut glow, &mut glass, &mut art,
                );
                let whites = buf
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
                    .count();
                white_counts.push(whites);
                std::fs::write(
                    format!("../../../build/mirror/polish/{tag}-{idx:02}.bgra"),
                    &buf,
                )
                .unwrap();
                bufs.push(buf);
            }
            assert!(
                white_counts[1] > white_counts[0],
                "{tag}: 'moves' did not appear at 400ms ({white_counts:?})"
            );
            assert!(
                white_counts[2] > white_counts[1],
                "{tag}: 'us' did not appear at 800ms ({white_counts:?})"
            );
            assert!(
                white_counts[3] > white_counts[2],
                "{tag}: 'forward' did not appear at 1200ms ({white_counts:?})"
            );
            assert_eq!(bufs[4], bufs[1], "{tag}: backward seek to 400ms mismatch");
            assert_eq!(bufs[5], bufs[1], "{tag}: paused state at 400ms mismatch");
        }

        // 4. Precision exact sequence: "We rise beyond the horizon" + emoji future-alpha check.
        let horizon_doc = Arc::new(LyricsDocument {
            provider_id: "precision_synth".into(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: Some("Precision".into()),
            matched_artist: Some("Halo".into()),
            matched_duration_ms: None,
            attribution: None,
            instrumental: false,
            instrumental_intervals: Vec::new(),
            lines: vec![
                LyricLine {
                    start_ms: 0,
                    end_ms: Some(90),
                    text: "Intro".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: Vec::new(),
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 100,
                    end_ms: Some(2500),
                    text: "We rise beyond the horizon".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: vec![
                        LyricToken {
                            start_ms: 200,
                            end_ms: Some(550),
                            text: "We ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 550,
                            end_ms: Some(900),
                            text: "rise ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 900,
                            end_ms: Some(1250),
                            text: "beyond ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 1250,
                            end_ms: Some(1600),
                            text: "the ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 1600,
                            end_ms: Some(2500),
                            text: "horizon".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                    ],
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
                LyricLine {
                    start_ms: 3000,
                    end_ms: Some(5000),
                    text: "We 🔥 rise ✨ horizon".into(),
                    transliteration: None,
                    translation: None,
                    agent: VocalAgent::Main,
                    is_background: false,
                    tokens: vec![
                        LyricToken {
                            start_ms: 3100,
                            end_ms: Some(3400),
                            text: "We ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 3400,
                            end_ms: Some(3700),
                            text: "🔥 ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 3700,
                            end_ms: Some(4000),
                            text: "rise ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 4000,
                            end_ms: Some(4300),
                            text: "✨ ".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                        LyricToken {
                            start_ms: 4300,
                            end_ms: Some(5000),
                            text: "horizon".into(),
                            is_background: false,
                            is_syllable: false,
                        },
                    ],
                    tokens_provenance: TimingProvenance::GenuineProvider,
                },
            ],
        });
        let mut eng_prec = SyncEngine::new();
        eng_prec.set_document(Some(horizon_doc.clone()));
        for (tag, is_notifs) in [("precision-design", false), ("precision-notifs", true)] {
            let mut r: Box<dyn StyleRenderer> = if is_notifs {
                Box::<NativeNotifsRenderer>::default()
            } else {
                Box::<NativeDesignRenderer>::default()
            };
            r.on_track_changed(31, 1, Some(&horizon_doc), design_meta.as_deref());
            let mut ev = SyncEvalResult {
                track_generation: 31,
                doc_revision: 1,
                doc: Some(horizon_doc.clone()),
                frame: Some(eng_prec.query(120)),
                effective_position_ms: 120,
                track_meta: design_meta.clone(),
                is_advancing: true,
                ..Default::default()
            };
            r.on_seek_or_offset(&ev);
            for _ in 0..90 {
                r.tick(1.0 / 60.0, &ev);
            }
            let times = [120u64, 210, 560, 910, 1260, 1610];
            let mut white_counts = Vec::new();
            let mut card_bounds = Vec::new();
            for (idx, &t_ms) in times.iter().enumerate() {
                ev.frame = Some(eng_prec.query(t_ms));
                ev.effective_position_ms = t_ms;
                let buf = capture(
                    &mut *r, &ev, &mut typ, &mut atlas, &mut cache, &mut glow, &mut glass, &mut art,
                );
                let whites = buf
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
                    .count();
                white_counts.push(whites);
                // Measure bottom card bounding box (`y > 600` for Design, `y in 290..410` for Notifs) to verify constant container dimensions.
                let (ymin, ymax) = if is_notifs {
                    (290usize, 410usize)
                } else {
                    (680usize, 960usize)
                };
                let (mut min_x, mut max_x, mut min_y, mut max_y) = (1920usize, 0usize, ymax, ymin);
                for y in ymin..ymax {
                    for x in 0..1920usize {
                        let p = (y * 1920 + x) * 4;
                        if buf[p] > 28 || buf[p + 1] > 28 || buf[p + 2] > 28 {
                            min_x = min_x.min(x);
                            max_x = max_x.max(x);
                            min_y = min_y.min(y);
                            max_y = max_y.max(y);
                        }
                    }
                }
                card_bounds.push((min_x, max_x, min_y, max_y));
                std::fs::write(
                    format!("../../../build/mirror/polish/{tag}-{idx:02}.bgra"),
                    &buf,
                )
                .unwrap();
            }
            eprintln!("[PRECISION {tag}] white_counts={white_counts:?} bounds={card_bounds:?}");
            for b in &card_bounds[1..] {
                assert_eq!(
                    b, &card_bounds[0],
                    "{tag}: container bbox changed across word steps: {card_bounds:?}"
                );
            }
            for w in white_counts.windows(2) {
                assert!(
                    w[1] > w[0],
                    "{tag}: expected strictly increasing revealed word pixels, got {white_counts:?}"
                );
            }

            // Color emoji future leak check: compare before emoji (t=3150, only "We") vs after emoji (t=3800, "We 🔥 rise")
            let mut ev_e0 = SyncEvalResult {
                track_generation: 31,
                doc_revision: 1,
                doc: Some(horizon_doc.clone()),
                frame: Some(eng_prec.query(3150)),
                effective_position_ms: 3150,
                track_meta: design_meta.clone(),
                is_advancing: true,
                ..Default::default()
            };
            r.on_seek_or_offset(&ev_e0);
            for _ in 0..90 {
                r.tick(1.0 / 60.0, &ev_e0);
            }
            let buf_before_emoji = capture(
                &mut *r, &ev_e0, &mut typ, &mut atlas, &mut cache, &mut glow, &mut glass, &mut art,
            );
            ev_e0.frame = Some(eng_prec.query(3450));
            ev_e0.effective_position_ms = 3450;
            let buf_with_emoji = capture(
                &mut *r, &ev_e0, &mut typ, &mut atlas, &mut cache, &mut glow, &mut glass, &mut art,
            );
            let units_e =
                halo_lyrics::style_renderer::build_word_reveal_units(&horizon_doc.lines[2]);
            eprintln!(
                "[PRECISION {tag}] emoji units={units_e:?} len={}",
                buf_before_emoji.len()
            );
            std::fs::write(
                format!("../../../build/mirror/polish/{tag}-e0.bgra"),
                &buf_before_emoji,
            )
            .unwrap();
            std::fs::write(
                format!("../../../build/mirror/polish/{tag}-e1.bgra"),
                &buf_with_emoji,
            )
            .unwrap();
            let emoji_diff = buf_before_emoji
                .iter()
                .zip(buf_with_emoji.iter())
                .filter(|(a, b)| a.abs_diff(**b) > 20)
                .count();
            eprintln!("[PRECISION {tag}] emoji_diff_bytes={emoji_diff}");
            assert!(
                emoji_diff > 20,
                "{tag}: color emoji may have leaked before its timestamp (diff={emoji_diff})!"
            );
        }
    }
}

#[test]
#[ignore = "fetches live LastWave & LyricsPlus docs and captures hardware D3D11/D2D word progression"]
fn live_provider_whole_word_hardware_capture() {
    use halo_lyrics::matching::TrackQuery;
    use halo_lyrics::provider::adapters::{LastWaveProvider, LyricsPlusProvider};
    use halo_lyrics::provider::{LyricsProvider, build_default_http_client};
    use halo_lyrics::style_renderer::build_word_reveal_units;
    use std::time::Duration;
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Direct2D::{
        D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_CPU_READ, D2D1_BITMAP_PROPERTIES1,
        D2D1_DEVICE_CONTEXT_OPTIONS_NONE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_MAP_OPTIONS_READ,
        D2D1CreateFactory, ID2D1Device, ID2D1Factory1,
    };
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
    use windows::Win32::Graphics::Dxgi::IDXGIDevice;

    let rt_tokio = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let client = build_default_http_client(Duration::from_secs(8)).unwrap();
    let query = TrackQuery::from_metadata(
        "Blinding Lights",
        "The Weeknd",
        Some("After Hours".into()),
        Some(200_000),
    );
    let docs = rt_tokio.block_on(async {
        let lw = LastWaveProvider::new(client.clone())
            .fetch(&query)
            .await
            .unwrap();
        let lp = LyricsPlusProvider::new(client).fetch(&query).await.unwrap();
        [("live-lastwave", lw), ("live-lyricsplus", lp)]
    });

    // SAFETY: Single-threaded D3D11/D2D1 test setup strictly confined to this test thread.
    unsafe {
        let mut dev = None;
        let mut ctx = None;
        if D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&[D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut ctx),
        )
        .is_err()
        {
            return;
        }
        let (dev, ctx) = (dev.unwrap(), ctx.unwrap());
        let dxgi: IDXGIDevice = dev.cast().unwrap();
        let fac: ID2D1Factory1 =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let d2d_dev: ID2D1Device = fac.CreateDevice(&dxgi).unwrap();
        let dc = d2d_dev
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .unwrap();

        let mut typ = TypographyEngine::create().unwrap();
        let mut atlas = TextureSpriteAtlas::default();
        let mut cache = SettledCardCache::default();
        let mut glow = WordGlowCache::default();
        let mut glass = SharedGlassMaterial::default();
        let mut art = ArtworkTextureManager::default();
        let read_bmp = dc
            .CreateBitmap(
                windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
                    width: 1920,
                    height: 1200,
                },
                None,
                0,
                &D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 144.0,
                    dpiY: 144.0,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_CPU_READ | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                },
            )
            .unwrap();

        std::fs::create_dir_all("../../../build/mirror/polish").ok();
        for (prov_tag, doc) in docs {
            let doc = Arc::new(doc);
            let sample_line = doc
                .lines
                .iter()
                .find(|l| l.tokens.len() >= 4)
                .expect("multi-word live line");
            let units = build_word_reveal_units(sample_line);
            assert!(
                units.len() >= 4,
                "{prov_tag}: expected >=4 word units, got {units:?}"
            );
            let meta = Some(Arc::new(TrackHeaderInfo {
                title: "Blinding Lights".into(),
                artist: "The Weeknd".into(),
                album: "After Hours".into(),
            }));
            let mut eng = SyncEngine::new();
            eng.set_document(Some(doc.clone()));
            for (style_tag, is_notifs) in [("design", false), ("notifs", true)] {
                let mut r: Box<dyn StyleRenderer> = if is_notifs {
                    Box::<NativeNotifsRenderer>::default()
                } else {
                    Box::<NativeDesignRenderer>::default()
                };
                r.on_track_changed(40, 1, Some(&doc), meta.as_deref());
                let t0 = units[0].start_ms.saturating_add(1);
                let mut ev = SyncEvalResult {
                    track_generation: 40,
                    doc_revision: 1,
                    doc: Some(doc.clone()),
                    frame: Some(eng.query(t0)),
                    effective_position_ms: t0,
                    track_meta: meta.clone(),
                    is_advancing: true,
                    ..Default::default()
                };
                r.on_seek_or_offset(&ev);
                for _ in 0..90 {
                    r.tick(1.0 / 60.0, &ev);
                }
                let mut white_counts = Vec::new();
                for (ui, u) in units.iter().enumerate() {
                    let t_ms = u.start_ms.saturating_add(1);
                    ev.frame = Some(eng.query(t_ms));
                    ev.effective_position_ms = t_ms;
                    let mut pctx = PrepareContext {
                        d3d_device: &dev,
                        d3d_context: &ctx,
                        d2d_factory: &fac,
                        d2d_dc: &dc,
                        dpi: 144.0,
                        viewport_dip: (1280.0, 800.0),
                        services: RenderServices {
                            device_generation: 1,
                            typography: &mut typ,
                            atlas: &mut atlas,
                            word_glow: &mut glow,
                            settled_cards: &mut cache,
                            glass: &mut glass,
                            artwork: &mut art,
                        },
                    };
                    let _ = r.prepare_gpu(&mut pctx, &ev);
                    let bmp = bake_d2d_target_bitmap(&dc, 1920, 1200, 144.0, |dc_rt| {
                        let mut fctx = RenderFrameContext {
                            d2d_factory: &fac,
                            d2d_dc: &dc,
                            d2d_rt: dc_rt,
                            dpi: 144.0,
                            viewport_dip: (1280.0, 800.0),
                            services: RenderServices {
                                device_generation: 1,
                                typography: &mut typ,
                                atlas: &mut atlas,
                                word_glow: &mut glow,
                                settled_cards: &mut cache,
                                glass: &mut glass,
                                artwork: &mut art,
                            },
                        };
                        r.render(&mut fctx, &ev);
                    })
                    .unwrap();
                    read_bmp.CopyFromBitmap(None, &bmp, None).unwrap();
                    let map = read_bmp.Map(D2D1_MAP_OPTIONS_READ).unwrap();
                    let mut buf = Vec::with_capacity(1920 * 1200 * 4);
                    for y in 0..1200 {
                        let row = std::slice::from_raw_parts(
                            map.bits.add(y * map.pitch as usize),
                            1920 * 4,
                        );
                        buf.extend_from_slice(row);
                    }
                    read_bmp.Unmap().unwrap();
                    let whites = buf
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .filter(|px| px[0] > 235 && px[1] > 235 && px[2] > 235)
                        .count();
                    white_counts.push(whites);
                    std::fs::write(
                        format!("../../../build/mirror/polish/{prov_tag}-{style_tag}-{ui:02}.bgra"),
                        &buf,
                    )
                    .unwrap();
                }
                eprintln!(
                    "[LIVE {prov_tag}/{style_tag}] line={:?} whites={white_counts:?}",
                    sample_line.text
                );
                for w in white_counts.windows(2) {
                    assert!(
                        w[1] > w[0],
                        "{prov_tag}/{style_tag}: non-increasing word pixels {white_counts:?}"
                    );
                }
            }
        }
    }
}

#[test]
fn constellation_fidelity_capture() {
    use halo_lyrics::coordinator::TrackHeaderInfo;
    use halo_lyrics::model::VocalAgent;
    use halo_lyrics::style_constellation::gpu::ConstellationRenderer;
    use windows::Win32::Graphics::Direct2D::Common::{
        D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT,
    };
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;

    std::fs::create_dir_all("../../../build/mirror/constellation").unwrap();
    // SAFETY: D3D11/D2D1 resources stay strictly on this thread; mapped CPU bitmaps are unmapped before reuse.
    unsafe {
        let (mut dev, mut c) = (None, None);
        if D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            Default::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&mut dev),
            None,
            Some(&mut c),
        )
        .is_err()
        {
            return;
        }
        let (device, ctx) = (dev.unwrap(), c.unwrap());
        let factory: ID2D1Factory1 =
            D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None).unwrap();
        let dc = factory
            .CreateDevice(&device.cast::<IDXGIDevice>().unwrap())
            .unwrap()
            .CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)
            .unwrap();
        let viewport_dip = (1280.0, 800.0);
        let dpi = 144.0;
        let mut typ = TypographyEngine::create().unwrap();
        let mut atlas = TextureSpriteAtlas::default();
        let mut cache = SettledCardCache::default();
        let mut glow = WordGlowCache::default();
        let mut glass = SharedGlassMaterial::default();
        let mut art = ArtworkTextureManager::default();
        let read_bmp = dc
            .CreateBitmap(
                windows::Win32::Graphics::Direct2D::Common::D2D_SIZE_U {
                    width: 1920,
                    height: 1200,
                },
                None,
                0,
                &D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: dpi,
                    dpiY: dpi,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_CANNOT_DRAW | D2D1_BITMAP_OPTIONS_CPU_READ,
                    ..Default::default()
                },
            )
            .unwrap();

        let meta = Arc::new(TrackHeaderInfo {
            title: "Reflections".into(),
            artist: "The Neighbourhood".into(),
            album: "Hard To Imagine The Neighbourhood Ever Changing".into(),
        });
        let make_line = |start_ms: u64, end_ms: u64, words: &[(&str, u64, u64)]| -> LyricLine {
            let text = words
                .iter()
                .map(|(w, _, _)| *w)
                .collect::<Vec<_>>()
                .join(" ");
            let tokens = words
                .iter()
                .map(|(w, s, e)| LyricToken {
                    start_ms: *s,
                    end_ms: Some(*e),
                    text: format!("{w} "),
                    is_background: false,
                    is_syllable: false,
                })
                .collect();
            LyricLine {
                start_ms,
                end_ms: Some(end_ms),
                text,
                transliteration: None,
                translation: None,
                agent: VocalAgent::Main,
                is_background: false,
                tokens,
                tokens_provenance: TimingProvenance::GenuineProvider,
            }
        };
        let doc = Arc::new(LyricsDocument {
            provider_id: "constellation_test".into(),
            format: LyricsFormat::EnhancedLrc,
            sync_quality: SyncQuality::Word,
            timing_provenance: TimingProvenance::GenuineProvider,
            match_confidence: 1.0,
            matched_title: Some("Reflections".into()),
            matched_artist: Some("The Neighbourhood".into()),
            matched_duration_ms: Some(244_000),
            attribution: None,
            instrumental: false,
            instrumental_intervals: Vec::new(),
            lines: vec![
                make_line(
                    66_000,
                    69_500,
                    &[
                        ("Where", 66_000, 66_600),
                        ("have", 66_600, 67_100),
                        ("you", 67_100, 67_800),
                        ("been?", 67_800, 69_200),
                    ],
                ),
                make_line(
                    70_000,
                    75_000,
                    &[
                        ("Do", 70_000, 70_500),
                        ("you", 70_500, 71_000),
                        ("know", 71_000, 71_800),
                        ("if", 71_800, 72_200),
                        ("you're", 72_200, 72_900),
                        ("coming", 72_900, 73_700),
                        ("back?", 73_700, 74_800),
                    ],
                ),
            ],
        });

        let mut eng = SyncEngine::new();
        eng.set_document(Some(doc.clone()));
        let mut r = ConstellationRenderer::default();
        r.on_track_changed(77, 1, Some(&doc), Some(&meta));

        let mut render_at = |renderer: &mut ConstellationRenderer,
                             sync_eng: &mut SyncEngine,
                             t_ms: u64,
                             playing: bool,
                             dt: f32,
                             ticks: usize|
         -> Vec<u8> {
            let mut ev = SyncEvalResult {
                track_generation: 77,
                doc_revision: 1,
                is_advancing: playing,
                effective_position_ms: t_ms,
                playback_rate: 1.0,
                track_meta: Some(meta.clone()),
                doc: Some(doc.clone()),
                frame: Some(sync_eng.query(t_ms)),
                ..Default::default()
            };
            ev.audio_beat.energy = 0.65;
            ev.audio_beat.beat_pulse = 0.55;
            ev.audio_beat.bloom = 0.50;
            for _ in 0..ticks {
                renderer.tick(dt, &ev);
            }
            let mut pc = PrepareContext {
                d3d_device: &device,
                d3d_context: &ctx,
                d2d_factory: &factory,
                d2d_dc: &dc,
                viewport_dip,
                dpi,
                services: RenderServices {
                    device_generation: 1,
                    typography: &mut typ,
                    atlas: &mut atlas,
                    settled_cards: &mut cache,
                    word_glow: &mut glow,
                    glass: &mut glass,
                    artwork: &mut art,
                },
            };
            let _ = renderer.prepare_gpu(&mut pc, &ev);
            let bmp = bake_d2d_target_bitmap(&dc, 1920, 1200, dpi, |dc_rt| {
                renderer.render(
                    &mut RenderFrameContext {
                        d2d_factory: &factory,
                        d2d_dc: dc_rt,
                        d2d_rt: dc_rt,
                        viewport_dip,
                        dpi,
                        services: pc.services,
                    },
                    &ev,
                )
            })
            .unwrap();
            read_bmp.CopyFromBitmap(None, &bmp, None).unwrap();
            let data = read_bmp.Map(D2D1_MAP_OPTIONS_READ).unwrap();
            let mut buf = Vec::with_capacity(1920 * 1200 * 4);
            for y in 0..1200 {
                buf.extend_from_slice(std::slice::from_raw_parts(
                    data.bits.add(y * data.pitch as usize),
                    1920 * 4,
                ));
            }
            read_bmp.Unmap().unwrap();
            buf
        };

        // 1. Word-by-word monotonic reveal & zero premature future word reveal:
        let mut bright_counts = Vec::new();
        for (idx, t_ms) in [
            66_200, 66_800, 67_300, 68_100, 70_250, 71_300, 73_200, 74_100,
        ]
        .into_iter()
        .enumerate()
        {
            let buf = render_at(&mut r, &mut eng, t_ms, true, 1.0 / 60.0, 20);
            let bright = buf
                .as_chunks::<4>()
                .0
                .iter()
                .filter(|px| px[0] > 120 || px[1] > 120 || px[2] > 120)
                .count();
            bright_counts.push(bright);
            std::fs::write(
                format!("../../../build/mirror/constellation/step_{idx:02}.bgra"),
                &buf,
            )
            .unwrap();
        }
        for w in bright_counts[..4].windows(2) {
            assert!(
                w[1] > w[0],
                "Constellation must grow node/word pixels monotonically on line 0: {bright_counts:?}"
            );
        }

        // 2. Dark backdrop enabled is pure opaque #000000 (alpha == 255) over desktop, while transparent mode clears to alpha == 0.
        let last_buf = std::fs::read("../../../build/mirror/constellation/step_07.bgra").unwrap();
        let mut corner_alphas: Vec<u8> = (0..1920).map(|x| last_buf[x * 4 + 3]).collect();
        corner_alphas.sort_unstable();
        let median_alpha = corner_alphas[corner_alphas.len() / 2];
        assert_eq!(
            median_alpha, 255,
            "expected opaque #000000 dark backdrop alpha 255, got {median_alpha}"
        );
        assert!(r.requires_opaque_fullscreen());
        r.set_backdrop_enabled(false);
        assert!(!r.requires_opaque_fullscreen());
        let transp_buf = render_at(&mut r, &mut eng, 74_100, false, 1.0 / 60.0, 2);
        let mut transp_alphas: Vec<u8> = (0..1920).map(|x| transp_buf[x * 4 + 3]).collect();
        transp_alphas.sort_unstable();
        assert_eq!(transp_alphas[transp_alphas.len() / 2], 0);
        r.set_backdrop_enabled(true);
        assert!(r.requires_opaque_fullscreen());

        // 3. Pause freezes drift & constellation layout once spring-settled
        let pause_settle = render_at(&mut r, &mut eng, 74_100, false, 1.0 / 60.0, 120);
        let pause_a = render_at(&mut r, &mut eng, 74_100, false, 1.0 / 60.0, 2);
        let pause_b = render_at(&mut r, &mut eng, 74_100, false, 1.0 / 60.0, 30);
        assert!(!pause_settle.is_empty());
        assert_eq!(pause_a, pause_b, "Paused Constellation must freeze motion!");

        // 4. Backward seek hides future nodes immediately
        let ev_seek = SyncEvalResult {
            track_generation: 77,
            doc_revision: 1,
            is_advancing: true,
            effective_position_ms: 66_200,
            playback_rate: 1.0,
            track_meta: Some(meta.clone()),
            doc: Some(doc.clone()),
            frame: Some(eng.query(66_200)),
            ..Default::default()
        };
        r.on_seek_or_offset(&ev_seek);
        let seek_buf = render_at(&mut r, &mut eng, 66_200, true, 1.0 / 60.0, 20);
        let seek_bright = seek_buf
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|px| px[0] > 120 || px[1] > 120 || px[2] > 120)
            .count();
        assert!(
            seek_bright < bright_counts[7],
            "Backward seek must prune later words: seek={seek_bright} vs line1={}",
            bright_counts[7]
        );
    }
}
