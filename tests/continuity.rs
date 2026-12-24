use glyph_framework::{
    async_trait, AudioStream, Framework, PcmChunk, Provider, ProviderConfig, ProviderError, Track,
};
use std::time::Duration;

struct Source(&'static str, u16, usize);
struct Frames {
    id: &'static str,
    block: usize,
    frame: usize,
}

#[async_trait]
impl Provider for Source {
    fn id(&self) -> &str {
        self.0
    }
    async fn search(&self, _: &str) -> Result<Vec<Track>, ProviderError> {
        tokio::time::sleep(Duration::from_millis(self.1.into())).await;
        Ok(vec![Track {
            id: self.0.into(),
            artist: "artist".into(),
            title: "title".into(),
            duration_ms: Some(4_000),
            ..Default::default()
        }])
    }
    async fn open(&self, _: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        Ok(Box::new(Frames {
            id: self.0,
            block: self.2,
            frame: 0,
        }))
    }
}

#[async_trait]
impl AudioStream for Frames {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        match (self.id, self.frame) {
            ("stalled", 7) => return std::future::pending().await,
            ("premature", 15) | (_, 40) => return Ok(None),
            ("failed", 14) => return Err(ProviderError::Unavailable),
            _ => {}
        }
        let end = (self.frame + self.block).min(40);
        let samples = (self.frame..end)
            .flat_map(|i| [i as i16, -(i as i16)])
            .collect();
        self.frame = end;
        Ok(Some(PcmChunk {
            sample_rate_hz: if self.id == "wrong" { 11 } else { 10 },
            channels: 2,
            samples,
        }))
    }
}

fn framework(inputs: &[(&'static str, u16, usize)]) -> Framework {
    let mut sdk = Framework::default();
    for (priority, &(name, delay, block)) in inputs.iter().enumerate() {
        sdk.register(
            Source(name, delay, block),
            ProviderConfig {
                priority: priority as u16,
                start_timeout: Duration::from_millis(20),
                ..Default::default()
            },
        )
        .unwrap();
    }
    sdk
}

async fn verify_pcm(p: &mut glyph_framework::Playback) {
    let mut pcm = vec![];
    while let Some(block) = p.next_chunk().await.unwrap() {
        pcm.extend(block.samples);
        assert_eq!(p.position_frames() * 2, pcm.len() as u64);
    }
    assert_eq!(pcm, (0i16..40).flat_map(|i| [i, -i]).collect::<Vec<_>>());
    assert_eq!(p.position(), Duration::from_secs(4));
    assert!(p.next_chunk().await.unwrap().is_none());
}

#[tokio::test(start_paused = true)]
async fn mid_song_stall_can_recover_from_a_late_search_result() {
    let sdk = framework(&[("stalled", 1, 7), ("wrong", 30, 8), ("good", 40, 4)]);
    let mut search = sdk.search("title");
    let row = search.next().await.unwrap().changed.unwrap()[0];
    let mut play = sdk.start_following(search, row).await.unwrap();
    verify_pcm(&mut play).await;
    assert_eq!(play.switches.len(), 1);
    assert_eq!(play.switches[0].cause, ProviderError::Timeout);
    assert_eq!(play.switches[0].frame, 7);
    assert_eq!(play.source.provider, "good");
    assert_eq!(
        play.failed_attempts[1].error,
        ProviderError::IncompatibleFormat
    );
}

#[tokio::test(start_paused = true)]
async fn warm_and_cold_handoffs_preserve_exact_stereo_frames_across_two_failures() {
    for warm in [false, true] {
        let sdk = framework(&[
            ("failed", 3, 7),
            ("premature", 2, 5),
            ("good", 1, 3),
            ("unused", 4, 8),
        ]);
        let mut search = sdk.search("title");
        while search.next().await.is_some() {}
        let mut play = sdk.start(&search.hits()[0]).await.unwrap();
        #[cfg(feature = "engine")]
        play.enable_processing();
        if warm {
            play.enable_standby();
        }
        verify_pcm(&mut play).await;
        assert_eq!(play.switches.len(), 2);
        assert_eq!(play.switches[0].frame, 14);
        assert_eq!(play.switches[1].frame, 15);
        assert_eq!(play.switches[1].cause, ProviderError::Truncated);
        assert_eq!(play.source.provider, "good");
    }
}

/// Breaks at frame 13 on the first open only, like an expired link.
struct Expiring(std::sync::Mutex<usize>);
struct Once(Frames, bool);

#[async_trait]
impl Provider for Expiring {
    fn id(&self) -> &str {
        "only"
    }
    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        Source("only", 1, 1).search(query).await
    }
    async fn open(&self, _: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        let mut opened = self.0.lock().unwrap();
        *opened += 1;
        let frames = Frames {
            id: "only",
            block: 1,
            frame: 0,
        };
        Ok(Box::new(Once(frames, *opened == 1)))
    }
}

#[async_trait]
impl AudioStream for Once {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        if self.1 && self.0.frame == 13 {
            return Err(ProviderError::Unavailable);
        }
        self.0.next_chunk().await
    }
}

#[tokio::test(start_paused = true)]
async fn a_lone_source_is_opened_again_without_losing_or_repeating_frames() {
    let mut sdk = Framework::default();
    sdk.register(Expiring(Default::default()), ProviderConfig::default())
        .unwrap();
    let mut search = sdk.search("title");
    while search.next().await.is_some() {}
    let mut play = sdk.start(&search.hits()[0]).await.unwrap();
    verify_pcm(&mut play).await;
    assert_eq!(play.switches.len(), 1);
    assert_eq!(play.switches[0].frame, 13);
    assert_eq!(play.switches[0].from, play.switches[0].to);
}
