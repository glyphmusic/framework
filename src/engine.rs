//! Glyph Apps audio engine. Native output uses [PlayerController]. Providers
//! implementing [crate::Provider::engine_track] also get PCM playback by default.
//! Only pass trusted paths and authorized URLs to the engine.
use crate::{async_trait, AudioStream, Capabilities, Framework, PcmChunk, ProviderError, Source};
pub use glyph_audio::*;
pub use glyph_protocol::{PlaybackSource, ProviderId, Track};
use std::{collections::VecDeque, path::PathBuf, time::Duration};
use tokio::{sync::mpsc, task::JoinHandle, time::timeout};

/// The original Glyph metadata and playable resource for one SDK source.
#[derive(Clone)]
pub struct EngineTrack {
    pub track: Track,
    pub source: PlaybackSource,
}

impl EngineTrack {
    pub(crate) fn validate(&self, capabilities: Capabilities) -> Result<(), ProviderError> {
        match (&self.source, capabilities) {
            (PlaybackSource::Preview { .. }, Capabilities::Preview)
            | (
                PlaybackSource::Stream { .. } | PlaybackSource::Embed { .. },
                Capabilities::FullPlayback,
            ) => Ok(()),
            _ => Err(ProviderError::Unavailable),
        }
    }

    /// Queue playback on the engine thread. Observe [PlayerController::events]
    /// for output errors and transitions.
    pub fn load(self, player: &PlayerController) {
        player.load(self.track, self.source);
    }

    pub fn preload(self, player: &PlayerController) {
        player.preload_next(self.track, self.source);
    }

    /// Pull stereo PCM at 48 kHz through Glyph's native decoder. Embeds need
    /// the visible player and cannot be decoded into PCM.
    pub fn decode(self) -> Result<Box<dyn AudioStream>, ProviderError> {
        let (url, mime) = match self.source {
            PlaybackSource::Stream { url, mime, .. } => (url, mime),
            PlaybackSource::Preview { url, .. } => (url, None),
            PlaybackSource::Embed { .. } => return Err(ProviderError::Unavailable),
        };
        Ok(Box::new(Decoded::spawn(move || {
            pcm::Pcm::open(&url, mime.as_deref(), RATE).map_err(|_| ProviderError::Unavailable)
        })))
    }
}

/// Search a trusted collection of already resolved Glyph tracks. Use one
/// catalog per provider and capability so local IDs stay unambiguous.
pub struct Catalog {
    id: String,
    capabilities: Capabilities,
    tracks: std::collections::BTreeMap<String, EngineTrack>,
}

impl Catalog {
    pub fn new(
        id: impl Into<String>,
        capabilities: Capabilities,
        tracks: impl IntoIterator<Item = EngineTrack>,
    ) -> Result<Self, ProviderError> {
        let mut items = std::collections::BTreeMap::new();
        for item in tracks {
            item.validate(capabilities)?;
            let key = item.track.id.clone();
            if key.trim().is_empty() || items.insert(key, item).is_some() {
                return Err(ProviderError::Other(
                    "empty or duplicate engine track ID".into(),
                ));
            }
        }
        Ok(Self {
            id: id.into(),
            capabilities,
            tracks: items,
        })
    }
}

#[async_trait]
impl crate::Provider for Catalog {
    fn id(&self) -> &str {
        &self.id
    }

    fn capabilities(&self) -> Capabilities {
        self.capabilities
    }

    async fn search(&self, query: &str) -> Result<Vec<crate::Track>, ProviderError> {
        let query = query.to_lowercase();
        Ok(self
            .tracks
            .values()
            .map(|item| &item.track)
            .filter(|track| {
                let text = format!("{} {}", track.artist, track.title).to_lowercase();
                query.split_whitespace().all(|word| text.contains(word))
            })
            .map(|track| crate::Track {
                id: track.id.clone(),
                title: track.title.clone(),
                artist: track.artist.clone(),
                duration_ms: track.duration_ms,
                isrc: track.isrc.clone(),
            })
            .collect())
    }

    async fn engine_track(&self, id: &str) -> Result<EngineTrack, ProviderError> {
        self.tracks
            .get(id)
            .cloned()
            .ok_or(ProviderError::Unavailable)
    }
}

impl Framework {
    /// Resolve an explicitly selected source for native playback or preloading.
    pub async fn engine_track(&self, source: &Source) -> Result<EngineTrack, ProviderError> {
        let entry = self
            .entries
            .iter()
            .find(|e| e.id == source.provider)
            .ok_or(ProviderError::Unavailable)?;
        let capabilities = entry.provider.capabilities();
        if capabilities == Capabilities::MetadataOnly {
            return Err(ProviderError::Unavailable);
        }
        let item = timeout(
            entry.config.start_timeout,
            entry.provider.engine_track(&source.track_id),
        )
        .await
        .map_err(|_| ProviderError::Timeout)??;
        item.validate(capabilities)?;
        Ok(item)
    }
}

const RATE: u32 = 48_000;
pub(crate) struct Decoded {
    rx: mpsc::Receiver<Vec<i16>>,
    worker: Option<JoinHandle<Result<(), ProviderError>>>,
}

impl Decoded {
    fn spawn(open: impl FnOnce() -> Result<pcm::Pcm, ProviderError> + Send + 'static) -> Self {
        let (tx, rx) = mpsc::channel(3);
        let worker = tokio::task::spawn_blocking(move || {
            let mut decoder = open()?;
            while !tx.is_closed() {
                let mut samples = Vec::with_capacity(4096);
                if decoder.read(&mut samples, 2048) == 0 || tx.blocking_send(samples).is_err() {
                    break;
                }
            }
            Ok(())
        });
        Self {
            rx,
            worker: Some(worker),
        }
    }

    /// Only explicit file commands reach this path. Resolve to an absolute
    /// path before the decoder, which also accepts HTTP URLs.
    pub(crate) async fn file(
        path: PathBuf,
        position: Duration,
    ) -> Result<(Self, Option<Duration>), ProviderError> {
        let (decoder, duration) = tokio::task::spawn_blocking(move || {
            let path = path
                .canonicalize()
                .map_err(|e| ProviderError::Other(e.to_string()))?;
            if !path.is_file() {
                return Err(ProviderError::Unavailable);
            }
            let mut decoder =
                pcm::Pcm::open(path.to_str().ok_or(ProviderError::Unavailable)?, None, RATE)
                    .map_err(|_| ProviderError::InvalidAudio)?;
            let duration = decoder
                .duration()
                .and_then(|d| Duration::try_from_secs_f64(d).ok());
            if !position.is_zero() {
                let landed = decoder
                    .seek(position.as_secs_f64())
                    .map_err(ProviderError::Other)?;
                // Container seeks may land on an earlier packet boundary.
                let mut left =
                    ((position.as_secs_f64() - landed) * f64::from(RATE)).round() as usize;
                let mut scratch = Vec::new();
                while left > 0 {
                    scratch.clear();
                    let n = decoder.read(&mut scratch, left.min(2048));
                    if n == 0 {
                        break;
                    }
                    left -= n;
                }
            }
            Ok((decoder, duration))
        })
        .await
        .map_err(|_| ProviderError::TaskFailed)??;
        Ok((Self::spawn(move || Ok(decoder)), duration))
    }
}

#[async_trait]
impl AudioStream for Decoded {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        if let Some(samples) = self.rx.recv().await {
            return Ok(Some(PcmChunk {
                sample_rate_hz: RATE,
                channels: 2,
                samples,
            }));
        }
        if let Some(worker) = &mut self.worker {
            let result = worker.await;
            self.worker = None;
            result.map_err(|_| ProviderError::TaskFailed)??;
        }
        Ok(None)
    }
}

pub(crate) struct Processing {
    eq: eq::Equalizer,
    analyzer: spectrum::Analyzer,
    recent: VecDeque<f32>,
    pub(crate) bands: [f32; SPECTRUM_BANDS],
}

impl Processing {
    pub(crate) fn new(rate: u32, channels: u16) -> Self {
        Self {
            eq: eq::Equalizer::new(rate, channels),
            analyzer: spectrum::Analyzer::new(),
            recent: VecDeque::with_capacity(spectrum::FFT_SIZE),
            bands: [0.0; SPECTRUM_BANDS],
        }
    }

    pub(crate) fn process(&mut self, mut chunk: PcmChunk) -> PcmChunk {
        for frame in chunk.samples.chunks_exact_mut(usize::from(chunk.channels)) {
            let mut mono = 0.0;
            for sample in frame {
                let value = self.eq.process(f32::from(*sample) / 32768.0);
                *sample = (value * 32768.0).round() as i16;
                mono += value;
            }
            if self.recent.len() == spectrum::FFT_SIZE {
                self.recent.pop_front();
            }
            self.recent.push_back(mono / f32::from(chunk.channels));
        }
        self.bands = self
            .analyzer
            .process(self.recent.make_contiguous(), chunk.sample_rate_hz);
        chunk
    }
}
