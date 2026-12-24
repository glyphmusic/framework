//! Concurrent music search and ranked playback. With the `engine` feature,
//! use `Player` for background playback, queue controls and UI snapshots.
//!
//! Register adapters with [`Framework::register`], iterate [`Search::next`] on
//! a Tokio runtime with time enabled, then pass a [`Hit`] to [`Framework::start`].
#![forbid(unsafe_code)]

#[cfg(feature = "engine")]
pub mod engine;
mod info;
mod lyrics;
#[cfg(feature = "online")]
pub mod online;
mod playback;
#[cfg(feature = "engine")]
mod player;
mod search;

use std::{sync::Arc, time::Duration};

pub use async_trait::async_trait;
pub use info::{
    image_url, Album, AlbumKind, Artist, ArtistPage, Biography, Cover, ImageSize, InfoProvider,
};
pub use lyrics::{LyricLine, Lyrics, LyricsProvider};
pub use playback::{AttemptFailure, AudioStream, PcmChunk, Playback, SourceSwitch, StartError};
#[cfg(feature = "engine")]
pub use player::{
    Embed, Lookup, LyricsState, Player, PlayerBuilder, PlayerError, PlayerState, Preload,
    QueueItem, Repeat, SearchState, Status,
};
pub use search::{Search, SearchEvent};
use thiserror::Error;

/// SDK version, independent of Glyph Apps.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Only full recordings participate in automatic playback and recovery.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Capabilities {
    MetadataOnly,
    Preview,
    FullPlayback,
}

/// One provider's metadata. IDs are opaque and local to that provider.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    pub provider: String,
    pub track_id: String,
}

/// One recording in a search. First-seen display text stays stable.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub artist: String,
    pub album: Option<String>,
    pub cover_url: Option<String>,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    pub sources: Vec<Source>,
}

impl Hit {
    /// A song known only by name, such as from a playlist or library. Its audio
    /// is looked up with all providers on playback.
    pub fn song(artist: impl Into<String>, title: impl Into<String>) -> Self {
        Self {
            title: title.into(),
            artist: artist.into(),
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ProviderError {
    #[error("provider deadline exceeded")]
    Timeout,
    #[error("source unavailable")]
    Unavailable,
    #[error("provider requested a pause of {0:?}")]
    RetryAfter(Duration),
    #[error("missing or malformed PCM audio")]
    InvalidAudio,
    #[error("audio ended before the expected track end")]
    Truncated,
    #[error("replacement stream has a different sample rate or channel count")]
    IncompatibleFormat,
    #[error("search task terminated unexpectedly")]
    TaskFailed,
    #[error("{0}")]
    Other(String),
}

/// Implement only for authorized catalogs and media. Operations must yield
/// to the runtime and tolerate cancellation by dropping the pending future.
#[async_trait]
pub trait Provider: Send + Sync {
    fn id(&self) -> &str;
    fn capabilities(&self) -> Capabilities {
        Capabilities::FullPlayback
    }
    /// Zero-based pages. Single-page providers only need to implement search.
    async fn search_page(&self, query: &str, page: usize) -> Result<Vec<Track>, ProviderError> {
        if page == 0 {
            self.search(query).await
        } else {
            Ok(Vec::new())
        }
    }
    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError>;
    /// Resolve a trusted provider-local ID for the Glyph player. Never treat a
    /// caller-supplied ID as a file path or URL.
    #[cfg(feature = "engine")]
    async fn engine_track(&self, _track_id: &str) -> Result<engine::EngineTrack, ProviderError> {
        Err(ProviderError::Unavailable)
    }

    /// Official widget for this ID. The managed player shows it only after
    /// every audio source of a recording has failed.
    #[cfg(feature = "engine")]
    fn embed(&self, _track_id: &str) -> Option<Embed> {
        None
    }

    /// Lyrics for one of this provider's songs. None if it has no text.
    async fn lyrics(&self, _track_id: &str) -> Result<Option<Lyrics>, ProviderError> {
        Ok(None)
    }

    /// A stream opened from this ID failed. Drop cached links so that the next
    /// open resolves the ID again.
    fn stream_failed(&self, _track_id: &str) {}

    async fn open(&self, _track_id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        #[cfg(feature = "engine")]
        {
            let item = self.engine_track(_track_id).await?;
            item.validate(self.capabilities())?;
            item.decode()
        }
        #[cfg(not(feature = "engine"))]
        Err(ProviderError::Unavailable)
    }
}

#[derive(Clone, Copy, Debug)]
pub struct ProviderConfig {
    /// Lower values play first. Registration order breaks ties.
    pub priority: u16,
    pub search_timeout: Duration,
    /// One deadline for opening and receiving the first PCM block, shared
    /// across all of this provider's candidate IDs in a call to start.
    pub start_timeout: Duration,
}

impl Default for ProviderConfig {
    fn default() -> Self {
        Self {
            priority: 100,
            search_timeout: Duration::from_secs(4),
            start_timeout: Duration::from_secs(8),
        }
    }
}

#[derive(Debug, PartialEq, Eq, Error)]
pub enum RegistrationError {
    #[error("provider ID must be nonempty and unique")]
    InvalidId,
    #[error("timeouts must be positive")]
    InvalidTimeout,
}

#[derive(Clone)]
struct Entry {
    order: usize,
    id: String,
    provider: Arc<dyn Provider>,
    config: ProviderConfig,
    fallback: bool,
}

#[derive(Default, Clone)]
pub struct Framework {
    entries: Vec<Entry>,
    lyrics: Vec<Arc<dyn LyricsProvider>>,
    info: Vec<Arc<dyn InfoProvider>>,
}

impl Framework {
    /// Inspect a source before offering it in a playback picker.
    pub fn capabilities(&self, id: &str) -> Option<Capabilities> {
        self.entries
            .iter()
            .find(|e| e.id == id)
            .map(|e| e.provider.capabilities())
    }

    /// Reorder future playback attempts. Existing streams keep their backup order.
    pub fn set_priority(&mut self, id: &str, priority: u16) -> bool {
        let Some(entry) = self.entries.iter_mut().find(|e| e.id == id) else {
            return false;
        };
        entry.config.priority = priority;
        self.sort();
        true
    }

    /// Fallbacks rank behind every regular provider, whatever their priority.
    fn sort(&mut self) {
        self.entries
            .sort_by_key(|e| (e.fallback, e.config.priority, e.order));
    }

    pub fn register(
        &mut self,
        provider: impl Provider + 'static,
        config: ProviderConfig,
    ) -> Result<(), RegistrationError> {
        self.add(provider, config, false)
    }

    /// Register a provider for songs the regular providers do not have. A
    /// search asks it only while no playable hit matches the query, once the
    /// others have finished or taken 800 ms. Playback also looks a recording
    /// up here after all of its known sources failed to start.
    pub fn register_fallback(
        &mut self,
        provider: impl Provider + 'static,
        config: ProviderConfig,
    ) -> Result<(), RegistrationError> {
        self.add(provider, config, true)
    }

    fn add(
        &mut self,
        provider: impl Provider + 'static,
        config: ProviderConfig,
        fallback: bool,
    ) -> Result<(), RegistrationError> {
        let id = provider.id().trim().to_owned();
        if id.is_empty() || self.entries.iter().any(|entry| entry.id == id) {
            return Err(RegistrationError::InvalidId);
        }
        if config.search_timeout.is_zero() || config.start_timeout.is_zero() {
            return Err(RegistrationError::InvalidTimeout);
        }
        self.entries.push(Entry {
            order: self.entries.len(),
            id,
            provider: Arc::new(provider),
            config,
            fallback,
        });
        self.sort();
        Ok(())
    }
}
