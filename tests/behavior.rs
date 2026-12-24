use glyph_framework::{
    async_trait, AudioStream, Framework, PcmChunk, Provider, ProviderConfig, ProviderError,
    RegistrationError, Track,
};
use std::time::Duration;
use tokio::time::{sleep, timeout, Instant};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

fn track(id: &str) -> Track {
    Track {
        id: id.into(),
        artist: "Nörth".into(),
        title: "It's  Quiet!".into(),
        duration_ms: Some(120_000),
        ..Default::default()
    }
}

struct Stub {
    name: &'static str,
    search_ms: u64,
    results: Result<Vec<Track>, ProviderError>,
    open_ms: u64,
    first_ms: u64,
}

fn stub(name: &'static str, delay: u64) -> Stub {
    Stub {
        name,
        search_ms: delay,
        results: Ok(vec![track(name)]),
        open_ms: 2,
        first_ms: 3,
    }
}

fn config(priority: u16) -> ProviderConfig {
    ProviderConfig {
        priority,
        search_timeout: ms(200),
        start_timeout: ms(30),
    }
}

#[async_trait]
impl Provider for Stub {
    fn id(&self) -> &str {
        self.name
    }

    fn capabilities(&self) -> glyph_framework::Capabilities {
        match self.name {
            "preview" => glyph_framework::Capabilities::Preview,
            "metadata" => glyph_framework::Capabilities::MetadataOnly,
            _ => glyph_framework::Capabilities::FullPlayback,
        }
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        assert_eq!(query, "song");
        sleep(ms(self.search_ms)).await;
        self.results.clone()
    }

    async fn open(&self, track_id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        assert!(
            self.results
                .as_ref()
                .unwrap()
                .iter()
                .any(|t| t.id == track_id),
            "wrong provider-local ID"
        );
        sleep(ms(self.open_ms)).await;
        if self.name == "reject" {
            return Err(ProviderError::Unavailable);
        }
        Ok(Box::new(Blocks {
            mode: self.name,
            delay: self.first_ms,
            count: 0,
        }))
    }
}

struct Blocks {
    mode: &'static str,
    delay: u64,
    count: i16,
}

#[async_trait]
impl AudioStream for Blocks {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        sleep(ms(self.delay)).await;
        self.count += 1;
        match self.mode {
            "eof" => return Ok(None),
            "error" => return Err(ProviderError::Other("decode".into())),
            _ if self.count > 2 => return Ok(None),
            _ => {}
        }
        Ok(Some(PcmChunk {
            sample_rate_hz: 48_000,
            channels: if self.mode == "partial" { 2 } else { 1 },
            samples: if self.mode == "empty" {
                vec![]
            } else {
                vec![self.count]
            },
        }))
    }
}

#[test]
fn rejects_ambiguous_registration_and_zero_deadlines() {
    let mut sdk = Framework::default();
    sdk.register(stub("a", 0), config(1)).unwrap();
    for id in ["a", " a ", "  "] {
        assert_eq!(
            sdk.register(stub(id, 0), config(1)),
            Err(RegistrationError::InvalidId)
        );
    }
    let mut bad = config(1);
    bad.start_timeout = Duration::ZERO;
    assert_eq!(
        sdk.register(stub("b", 0), bad),
        Err(RegistrationError::InvalidTimeout)
    );
}

#[tokio::test(start_paused = true)]
async fn starts_in_parallel_then_enriches_the_same_row() {
    let mut sdk = Framework::default();
    let mut slow = stub("slow", 100);
    let mut alternate = track("slow");
    alternate.artist = "  The NO\u{308}RTH feat. Guest ".into();
    alternate.title = "ITS - quiet (Official Audio)".into();
    alternate.duration_ms = Some(123_000);
    slow.results = Ok(vec![alternate.clone(), alternate]);
    sdk.register(slow, config(1)).unwrap();
    sdk.register(stub("fast", 20), config(9)).unwrap();

    let start = Instant::now();
    let mut search = sdk.search("  song  ");
    let early = timeout(ms(25), search.next()).await.unwrap().unwrap();
    assert_eq!(early.provider, "fast");
    assert_eq!(early.changed.unwrap(), [0]);
    assert_eq!(search.hits()[0].sources.len(), 1);
    assert_eq!(
        sdk.start(&search.hits()[0]).await.unwrap().source.provider,
        "fast"
    );

    let late = search.next().await.unwrap();
    assert!(
        start.elapsed() < ms(110),
        "serial execution would take at least 120 ms"
    );
    assert_eq!(late.changed.unwrap(), [0]);
    assert!(search.next().await.is_none());
    assert_eq!(search.hits().len(), 1);
    let hit = &search.hits()[0];
    assert_eq!(hit.sources.len(), 2);
    assert_eq!(hit.artist, "Nörth");
    assert_eq!(sdk.start(hit).await.unwrap().source.provider, "slow");
}

#[tokio::test(start_paused = true)]
async fn empty_and_failed_providers_do_not_hide_late_hits() {
    let mut sdk = Framework::default();
    let mut short = config(1);
    short.search_timeout = ms(12);
    sdk.register(stub("timeout", 100), short).unwrap();
    let mut empty = stub("empty", 1);
    empty.results = Ok(vec![]);
    sdk.register(empty, config(2)).unwrap();
    let mut bad = stub("error", 5);
    bad.results = Err(ProviderError::Unavailable);
    sdk.register(bad, config(3)).unwrap();
    sdk.register(stub("ok", 50), config(4)).unwrap();
    assert!(sdk.search("  ").next().await.is_none());
    let mut search = sdk.search("song");
    assert!(search.next().await.unwrap().changed.unwrap().is_empty());
    assert_eq!(
        search.next().await.unwrap().changed,
        Err(ProviderError::Unavailable)
    );
    let timed_out = search.next().await.unwrap();
    assert_eq!(timed_out.provider, "timeout");
    assert_eq!(timed_out.changed, Err(ProviderError::Timeout));
    assert_eq!(search.next().await.unwrap().changed.unwrap(), [0]);
    assert!(search.next().await.is_none());
}

#[tokio::test(start_paused = true)]
async fn merges_identifiers_but_keeps_conflicts_variants_and_long_edits() {
    let mut base = track("base");
    base.isrc = Some("us-abc-24-00001".into());
    let mut alias = track("alias");
    alias.title = "Different spelling".into();
    alias.isrc = Some("USABC2400001".into());
    let mut conflict = track("conflict");
    conflict.isrc = Some("USABC2400002".into());
    let mut live = track("live");
    live.title.push_str(" (Live)");
    let mut long = track("long");
    long.duration_ms = Some(123_001);
    let mut blank = track("blank");
    blank.title.clear();
    let mut other = blank.clone();
    other.id = "other".into();
    let mut catalog = stub("catalog", 1);
    catalog.results = Ok(vec![
        base,
        alias,
        conflict,
        live,
        long,
        blank,
        other,
        track(""),
    ]);
    let mut sdk = Framework::default();
    sdk.register(catalog, config(1)).unwrap();
    let mut search = sdk.search("song");
    assert_eq!(
        search.next().await.unwrap().changed.unwrap(),
        [0, 1, 2, 3, 4, 5]
    );
    assert_eq!(search.hits()[0].sources.len(), 2);
    assert_eq!(search.hits()[0].isrc.as_deref(), Some("USABC2400001"));
}

async fn merged(sdk: &Framework) -> glyph_framework::Hit {
    let mut search = sdk.search("song");
    while let Some(event) = search.next().await {
        event.changed.unwrap();
    }
    assert_eq!(search.hits().len(), 1);
    search.hits()[0].clone()
}

#[tokio::test(start_paused = true)]
async fn one_budget_covers_open_and_first_audio_then_falls_back() {
    let mut sdk = Framework::default();
    let mut slow = stub("slow", 5);
    slow.open_ms = 20;
    slow.first_ms = 20;
    sdk.register(stub("backup", 1), config(99)).unwrap();
    sdk.register(slow, config(1)).unwrap();
    let hit = merged(&sdk).await;
    let begin = Instant::now();
    let mut playback = sdk.start(&hit).await.unwrap();
    assert_eq!(playback.source.provider, "backup");
    assert_eq!(playback.failed_attempts.len(), 1);
    assert_eq!(playback.failed_attempts[0].source.track_id, "slow");
    assert_eq!(playback.failed_attempts[0].error, ProviderError::Timeout);
    assert!((ms(30)..ms(40)).contains(&playback.opened_after));
    assert!(begin.elapsed() < ms(40));
    let ready = Instant::now();
    assert_eq!(playback.next_chunk().await.unwrap().unwrap().samples, [1]);
    assert!(ready.elapsed().is_zero(), "primed block should be ready");
    assert_eq!(playback.next_chunk().await.unwrap().unwrap().samples, [2]);
    assert!(playback.next_chunk().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn individual_open_deadlines_and_registration_order_break_ties() {
    let mut sdk = Framework::default();
    let mut short = config(1);
    short.start_timeout = ms(5);
    let mut stuck = stub("stuck", 3);
    stuck.open_ms = 100;
    sdk.register(stuck, short).unwrap();
    sdk.register(stub("first", 10), config(2)).unwrap();
    sdk.register(stub("second", 1), config(2)).unwrap();
    let hit = merged(&sdk).await;
    let playback = sdk.start(&hit).await.unwrap();
    assert_eq!(playback.source.provider, "first");
    assert_eq!(playback.failed_attempts[0].error, ProviderError::Timeout);
    assert!(playback.opened_after < ms(12));
}

#[tokio::test(start_paused = true)]
async fn multiple_ids_cannot_multiply_a_providers_deadline() {
    let mut sdk = Framework::default();
    let mut slow = stub("reject", 1);
    slow.results = Ok(vec![track("id1"), track("id2"), track("id3")]);
    slow.open_ms = 20;
    sdk.register(slow, config(1)).unwrap();
    sdk.register(stub("backup", 3), config(2)).unwrap();
    let hit = merged(&sdk).await;
    let playback = sdk.start(&hit).await.unwrap();
    assert_eq!(playback.source.provider, "backup");
    assert!(playback.opened_after < ms(40));
    assert_eq!(playback.failed_attempts.len(), 2);
    assert_eq!(
        playback.failed_attempts[0].error,
        ProviderError::Unavailable
    );
    assert_eq!(playback.failed_attempts[1].error, ProviderError::Timeout);
    assert_eq!(playback.failed_attempts[1].source.track_id, "id2");
}

#[tokio::test(start_paused = true)]
async fn exhausts_ranked_failures_and_returns_diagnostics() {
    let mut sdk = Framework::default();
    for (i, id) in ["reject", "eof", "empty", "partial", "error"]
        .into_iter()
        .enumerate()
    {
        sdk.register(stub(id, 1), config(i as u16)).unwrap();
    }
    let hit = merged(&sdk).await;
    let err = sdk.start(&hit).await.err().unwrap();
    assert_eq!(err.attempts.len(), 5);
    assert_eq!(err.attempts[0].error, ProviderError::Unavailable);
    for attempt in &err.attempts[1..4] {
        assert_eq!(attempt.error, ProviderError::InvalidAudio);
    }
    assert_eq!(err.attempts[4].error, ProviderError::Other("decode".into()));
    assert!(Framework::default()
        .start(&hit)
        .await
        .err()
        .unwrap()
        .attempts
        .is_empty());
}

#[tokio::test(start_paused = true)]
async fn early_failure_waits_for_matching_row_without_replaying_failed_ids() {
    let mut sdk = Framework::default();
    sdk.register(stub("reject", 1), config(1)).unwrap();
    let mut other = stub("unrelated", 10);
    other.results.as_mut().unwrap()[0].title = "Another recording".into();
    sdk.register(other, config(2)).unwrap();
    sdk.register(stub("backup", 40), config(3)).unwrap();
    let mut search = sdk.search("song");
    let row = search.next().await.unwrap().changed.unwrap()[0];
    let playback = sdk.start_from_search(&mut search, row).await.unwrap();
    assert_eq!(playback.source.provider, "backup");
    assert_eq!(playback.failed_attempts.len(), 1);
    assert_eq!(playback.failed_attempts[0].source.provider, "reject");
    assert!(playback.opened_after >= ms(35));
    assert_eq!(search.hits().len(), 2);
}

#[tokio::test(start_paused = true)]
async fn dropping_a_search_cancels_pending_work() {
    use std::sync::Arc;
    struct Waiting(Arc<()>);
    #[async_trait]
    impl Provider for Waiting {
        fn id(&self) -> &str {
            "waiting"
        }
        async fn search(&self, _: &str) -> Result<Vec<Track>, ProviderError> {
            let _guard = self.0.clone();
            std::future::pending().await
        }
        async fn open(&self, _: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
            unreachable!()
        }
    }
    let marker = Arc::new(());
    let mut sdk = Framework::default();
    sdk.register(Waiting(marker.clone()), config(1)).unwrap();
    let search = sdk.search("song");
    drop(sdk);
    sleep(ms(1)).await;
    assert_eq!(Arc::strong_count(&marker), 3);
    drop(search);
    sleep(ms(1)).await;
    assert_eq!(Arc::strong_count(&marker), 1);
}

#[tokio::test(start_paused = true)]
async fn automatic_playback_never_substitutes_a_preview_for_a_recording() {
    let mut sdk = Framework::default();
    for name in ["metadata", "preview", "full"] {
        sdk.register(stub(name, 1), config(1)).unwrap();
    }
    let hit = merged(&sdk).await;
    assert_eq!(sdk.start(&hit).await.unwrap().source.provider, "full");
    let preview = hit
        .sources
        .iter()
        .find(|s| s.provider == "preview")
        .unwrap();
    assert_eq!(sdk.start_exact(preview).await.unwrap().source, *preview);
    let meta = hit
        .sources
        .iter()
        .find(|s| s.provider == "metadata")
        .unwrap();
    assert!(sdk.start_exact(meta).await.is_err());
}

/// Counts searches, so that tests can see when a fallback was asked.
struct Counted(Stub, std::sync::Arc<std::sync::atomic::AtomicUsize>);

#[async_trait]
impl Provider for Counted {
    fn id(&self) -> &str {
        self.0.name
    }
    async fn search(&self, _: &str) -> Result<Vec<Track>, ProviderError> {
        self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.0.search("song").await
    }
    async fn open(&self, id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        self.0.open(id).await
    }
}

#[tokio::test(start_paused = true)]
async fn fallback_is_asked_only_for_missing_songs_and_after_failed_starts() {
    use std::sync::atomic::Ordering::SeqCst;
    for (catalog, title, slow, searched, played) in [
        // The catalog has the song: never asked.
        ("catalog", "Song", 20, 0, "catalog"),
        // Another song came back: asked once the catalog is done.
        ("catalog", "Another recording", 20, 1, "fallback"),
        // The catalog is slow: asked alongside after the head start.
        ("catalog", "Another recording", 5_000, 1, "fallback"),
        // The song is listed but does not play: looked up on start.
        ("reject", "Song", 20, 1, "fallback"),
    ] {
        let asked = std::sync::Arc::default();
        let mut sdk = Framework::default();
        let mut extra = stub("fallback", 5);
        extra.results.as_mut().unwrap()[0].title = "Song".into();
        // Priority zero must not put a fallback in front of a catalog.
        sdk.register_fallback(Counted(extra, std::sync::Arc::clone(&asked)), config(0))
            .unwrap();
        let mut main = stub(catalog, slow);
        main.results.as_mut().unwrap()[0].title = title.into();
        let mut patient = config(1);
        patient.search_timeout = ms(10_000);
        sdk.register(main, patient).unwrap();

        let begin = Instant::now();
        let mut search = sdk.search("song");
        let row = loop {
            search.next().await.expect("song was not found");
            if let Some(row) = search.hits().iter().position(|h| h.title == "Song") {
                break row;
            }
        };
        assert!(begin.elapsed() < ms(900));
        let hit = search.hits()[row].clone();
        let playback = sdk.start(&hit).await.unwrap();
        assert_eq!(playback.source.provider, played);
        while search.next().await.is_some() {}
        assert_eq!(asked.load(SeqCst), searched, "{catalog} {title} {slow}");
    }
}

#[tokio::test(start_paused = true)]
async fn slow_preferred_source_is_overtaken_but_stays_a_backup() {
    let mut sdk = Framework::default();
    let mut slow = stub("slow", 1);
    slow.open_ms = 20_000;
    let mut patient = config(1);
    patient.start_timeout = ms(30_000);
    sdk.register(slow, patient).unwrap();
    sdk.register(stub("quick", 1), config(2)).unwrap();
    let hit = merged(&sdk).await;
    let mut playback = sdk.start(&hit).await.unwrap();
    assert_eq!(playback.source.provider, "quick");
    assert!(playback.opened_after < ms(3_000));
    assert!(playback.failed_attempts.is_empty());
    // "quick" ends long before the known duration. "slow" takes over there.
    while playback.next_chunk().await.is_ok_and(|c| c.is_some()) {}
    assert_eq!(playback.failed_attempts[0].source.provider, "quick");
    assert_eq!(playback.failed_attempts[1].source.provider, "slow");
}

#[tokio::test(start_paused = true)]
async fn a_song_known_only_by_name_plays_from_the_first_matching_provider() {
    let mut sdk = Framework::default();
    // Finds the song, but cannot play it.
    let any_query = |stub| Counted(stub, std::sync::Arc::default());
    sdk.register(any_query(stub("reject", 1)), config(1))
        .unwrap();
    sdk.register(any_query(stub("catalog", 10)), config(2))
        .unwrap();
    sdk.register_fallback(any_query(stub("fallback", 50)), config(3))
        .unwrap();
    let hit = glyph_framework::Hit::song("Nörth", "It's Quiet");
    let playback = sdk.start(&hit).await.unwrap();
    assert_eq!(playback.source.provider, "catalog");
    assert_eq!(playback.failed_attempts[0].source.provider, "reject");
    let other = glyph_framework::Hit::song("Nörth", "Another");
    assert!(sdk.start(&other).await.is_err());
}

struct Info(&'static str, Vec<(&'static str, u64)>, Option<&'static str>);

#[async_trait]
impl glyph_framework::InfoProvider for Info {
    fn id(&self) -> &str {
        self.0
    }
    async fn search_artists(&self, _: &str) -> Result<Vec<glyph_framework::Artist>, ProviderError> {
        let rows = self.1.iter().map(|&(name, fans)| glyph_framework::Artist {
            provider: self.0.into(),
            id: fans.to_string(),
            name: name.into(),
            fans: Some(fans),
            ..Default::default()
        });
        Ok(rows.collect())
    }
    async fn artist_page(
        &self,
        artist: &glyph_framework::Artist,
    ) -> Result<Option<glyph_framework::ArtistPage>, ProviderError> {
        Ok(Some(glyph_framework::ArtistPage {
            artist: artist.clone(),
            ..Default::default()
        }))
    }
    async fn covers(
        &self,
        _: &glyph_framework::Hit,
    ) -> Result<Vec<glyph_framework::Cover>, ProviderError> {
        let url = self.2.ok_or(ProviderError::Unavailable)?;
        Ok(vec![glyph_framework::Cover {
            url: url.into(),
            ..Default::default()
        }])
    }
}

#[tokio::test(start_paused = true)]
async fn artists_match_by_exact_name_and_covers_prefer_artwork_over_video_stills() {
    let mut sdk = Framework::default();
    sdk.register_info(Info("down", vec![], None));
    let artists = vec![("Nörth", 5), ("NORTH", 70), ("North Star", 900)];
    sdk.register_info(Info("info", artists, Some("https://example.org/cover.jpg")));
    let page = sdk.artist("north").await.unwrap().unwrap();
    assert_eq!(page.artist.id, "70");
    assert!(sdk.artist("Nort").await.unwrap().is_none());

    let still = "https://i.ytimg.com/vi/123456789ab/hqdefault.jpg";
    let mut hit = glyph_framework::Hit::song("Nörth", "Song");
    hit.cover_url = Some(still.into());
    let cover = sdk.cover(&hit).await.unwrap().unwrap();
    assert_eq!(cover.url, "https://example.org/cover.jpg");
    let mut offline = Framework::default();
    offline.register_info(Info("down", vec![], None));
    assert_eq!(offline.cover(&hit).await.unwrap().unwrap().url, still);
    hit.cover_url = None;
    assert!(offline.cover(&hit).await.is_err());
}
