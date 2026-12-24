use super::{Command, Player};
use crate::{Album, Artist, ArtistPage, Cover, Framework, Hit, Lyrics, ProviderError};
use std::{
    future::Future,
    sync::{Arc, OnceLock},
    time::Duration,
};
use tokio::sync::watch;

/// A result that arrives in the background. Keep it in your view and call
/// `get` on each render, or await `ready`. Dropping it cancels the work.
pub struct Lookup<T> {
    value: Arc<OnceLock<Result<T, ProviderError>>>,
    done: watch::Receiver<()>,
}

impl<T> Lookup<T> {
    /// None while the lookup is still running.
    pub fn get(&self) -> Option<&Result<T, ProviderError>> {
        if self.value.get().is_none() && self.done.has_changed().is_err() {
            // Ended without a result, or the player is gone.
            return Some(self.value.get_or_init(|| Err(ProviderError::TaskFailed)));
        }
        self.value.get()
    }

    pub async fn ready(&mut self) -> &Result<T, ProviderError> {
        while self.done.changed().await.is_ok() {}
        self.value.get_or_init(|| Err(ProviderError::TaskFailed))
    }

    /// Block this thread. For command line tools, not for UI threads.
    pub fn wait(&self) -> &Result<T, ProviderError> {
        loop {
            if let Some(result) = self.get() {
                return result;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

impl Player {
    /// Run any request of the [`Framework`] without an async runtime.
    pub fn lookup<T, F>(&self, work: impl FnOnce(Framework) -> F + Send + 'static) -> Lookup<T>
    where
        T: Send + Sync + 'static,
        F: Future<Output = Result<T, ProviderError>> + Send + 'static,
    {
        let value = Arc::new(OnceLock::new());
        let (tx, done) = watch::channel(());
        let slot = value.clone();
        self.send(Command::Run(Box::new(move |sdk| {
            Box::pin(async move {
                tokio::select! {
                    result = work(sdk) => {
                        let _ = slot.set(result);
                    }
                    _ = tx.closed() => {}
                }
                drop(tx);
            })
        })));
        Lookup { value, done }
    }

    pub fn find_artists(&self, query: impl Into<String>) -> Lookup<Vec<Artist>> {
        let query = query.into();
        self.lookup(|sdk| async move { sdk.search_artists(&query).await })
    }

    pub fn find_albums(&self, query: impl Into<String>) -> Lookup<Vec<Album>> {
        let query = query.into();
        self.lookup(|sdk| async move { sdk.search_albums(&query).await })
    }

    /// The page of the artist with exactly this name, if there is one.
    pub fn artist(&self, name: impl Into<String>) -> Lookup<Option<ArtistPage>> {
        let name = name.into();
        self.lookup(|sdk| async move { sdk.artist(&name).await })
    }

    /// Open a result of [`Player::find_artists`] or a related artist.
    pub fn artist_page(&self, artist: &Artist) -> Lookup<ArtistPage> {
        let artist = artist.clone();
        self.lookup(|sdk| async move { sdk.artist_page(&artist).await })
    }

    /// Pass the songs to [`Player::play_queue`] to play the album.
    pub fn album_songs(&self, album: &Album) -> Lookup<Vec<Hit>> {
        let album = album.clone();
        self.lookup(|sdk| async move { sdk.album_songs(&album).await })
    }

    /// Every cover found for this song, for example for a cover picker.
    pub fn find_covers(&self, hit: &Hit) -> Lookup<Vec<Cover>> {
        let hit = hit.clone();
        self.lookup(|sdk| async move { sdk.covers(&hit).await })
    }

    /// Lyrics of any song, not only of the current one.
    pub fn find_lyrics(&self, hit: &Hit) -> Lookup<Option<Lyrics>> {
        let hit = hit.clone();
        self.lookup(|sdk| async move { sdk.lyrics(&hit).await })
    }
}
