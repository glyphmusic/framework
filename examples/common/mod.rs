//! Fictional catalogs. All audio is an in-memory synthesized mono tone.
use glyph_framework::{
    async_trait, AudioStream, Framework, PcmChunk, Provider, ProviderConfig, ProviderError, Track,
};
use std::time::Duration;
use tokio::time::sleep;

struct Mock {
    name: &'static str,
    track_id: &'static str,
    title: &'static str,
    artist: &'static str,
    search_ms: u64,
    open_ms: u64,
    first_ms: u64,
    stall: bool,
}

pub fn catalogs(stall_preferred: bool) -> Framework {
    let quick = Mock {
        name: "quick",
        track_id: "q7",
        title: "Paper Skies",
        artist: "Renée North",
        search_ms: 10,
        open_ms: 5,
        first_ms: 8,
        stall: false,
    };
    let preferred = Mock {
        name: "preferred",
        track_id: "p42",
        title: "PAPER - SKIES!",
        artist: "Renee  North",
        search_ms: 42,
        open_ms: 7,
        first_ms: 10,
        stall: stall_preferred,
    };
    let mut sdk = Framework::default();
    let preferred_budget = if stall_preferred { 60 } else { 4_000 };
    for (provider, priority, budget_ms) in [(quick, 20, 4_000), (preferred, 10, preferred_budget)] {
        sdk.register(
            provider,
            ProviderConfig {
                priority,
                search_timeout: Duration::from_secs(4),
                start_timeout: Duration::from_millis(budget_ms),
            },
        )
        .unwrap();
    }
    sdk
}

#[async_trait]
impl Provider for Mock {
    fn id(&self) -> &str {
        self.name
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        sleep(Duration::from_millis(self.search_ms)).await;
        if !self.title.to_lowercase().contains(&query.to_lowercase()) {
            return Ok(vec![]);
        }
        Ok(vec![Track {
            id: self.track_id.into(),
            title: self.title.into(),
            artist: self.artist.into(),
            duration_ms: Some(1_000),
            ..Default::default()
        }])
    }

    async fn open(&self, track_id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        if track_id != self.track_id {
            return Err(ProviderError::Unavailable);
        }
        sleep(Duration::from_millis(self.open_ms)).await;
        Ok(Box::new(Tone {
            position: 0,
            first_ms: self.first_ms,
            stall: self.stall,
        }))
    }
}

struct Tone {
    position: u32,
    first_ms: u64,
    stall: bool,
}

#[async_trait]
impl AudioStream for Tone {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        const RATE: u32 = 48_000;
        const FRAMES: u32 = RATE / 100;
        if self.stall {
            return std::future::pending().await;
        }
        if self.position == RATE {
            return Ok(None);
        }
        if self.position == 0 {
            sleep(Duration::from_millis(self.first_ms)).await;
        }
        let samples = (self.position..self.position + FRAMES)
            .map(|i| {
                let phase = std::f64::consts::TAU * 440.0 * i as f64 / RATE as f64;
                (phase.sin() * 2_000.0) as i16
            })
            .collect();
        self.position += FRAMES;
        Ok(Some(PcmChunk {
            sample_rate_hz: RATE,
            channels: 1,
            samples,
        }))
    }
}
