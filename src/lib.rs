//! Concurrent music search and ranked playback. With the `engine` feature,
//! use `Player` for background playback, queue controls and UI snapshots.
//!
//! Register adapters with [`Framework::register`], iterate [`Search::next`] on
//! a Tokio runtime with time enabled, then pass a [`Hit`] to [`Framework::start`].
#![forbid(unsafe_code)]

#[cfg(feature = "engine")]
pub mod engine;
#[cfg(feature = "online")]
pub mod online;
mod playback;
#[cfg(feature = "engine")]
mod player;
mod search;

use std::{sync::Arc, time::Duration};

pub use async_trait::async_trait;
pub use playback::{AttemptFailure, AudioStream, PcmChunk, Playback, SourceSwitch, StartError};
#[cfg(feature = "engine")]
pub use player::{Embed, Player, PlayerError, PlayerState, QueueItem, Repeat, SearchState, Status};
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
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Track {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Source {
    pub provider: String,
    pub track_id: String,
}

/// One recording in a search. First-seen display text stays stable.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hit {
    pub title: String,
    pub artist: String,
    pub duration_ms: Option<u64>,
    pub isrc: Option<String>,
    pub sources: Vec<Source>,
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
}

#[derive(Default, Clone)]
pub struct Framework {
    entries: Vec<Entry>,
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
        self.entries.sort_by_key(|e| (e.config.priority, e.order));
        true
    }

    pub fn register(
        &mut self,
        provider: impl Provider + 'static,
        config: ProviderConfig,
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
        });
        self.entries.sort_by_key(|entry| entry.config.priority);
        Ok(())
    }
}
