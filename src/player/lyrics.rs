use super::{LyricsState, QueueItem};
use crate::{engine::ProviderId, Framework, Hit, Lyrics, ProviderError, Source};
use std::{
    collections::{HashMap, VecDeque},
    path::PathBuf,
    sync::Arc,
};
use tokio::task::{Id, JoinSet};

const MAX_CACHED: usize = 32;
const MAX_FILE_BYTES: u64 = 1024 * 1024;

type Found = Result<Option<Lyrics>, ProviderError>;

/// Lookups by song, so that a preloaded track shows its lyrics at once.
#[derive(Default)]
pub(super) struct LyricsLoader {
    jobs: JoinSet<Found>,
    pending: HashMap<Id, QueueItem>,
    known: VecDeque<(QueueItem, LyricsState)>,
}

impl LyricsLoader {
    /// The known state, or start a lookup. A failed one is repeated.
    pub(super) fn get(&mut self, sdk: &Framework, item: &QueueItem) -> LyricsState {
        if let Some((_, state)) = self.known.iter().find(|(known, _)| known == item) {
            return state.clone();
        }
        if !self.pending.values().any(|pending| pending == item) {
            let task = self.jobs.spawn(load(sdk.clone(), item.clone()));
            self.pending.insert(task.id(), item.clone());
        }
        LyricsState::Loading
    }

    pub(super) fn is_busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Cancel safe. Wait for the next finished lookup.
    pub(super) async fn finished(&mut self) -> Option<(QueueItem, LyricsState)> {
        let (id, found) = match self.jobs.join_next_with_id().await? {
            Ok(done) => done,
            Err(error) => (error.id(), Err(ProviderError::TaskFailed)),
        };
        let item = self.pending.remove(&id)?;
        let state = match found {
            Ok(Some(lyrics)) => LyricsState::Found(Arc::new(lyrics)),
            Ok(None) => LyricsState::Missing,
            Err(error) => return Some((item, LyricsState::Failed(error))),
        };
        self.known.push_back((item.clone(), state.clone()));
        if self.known.len() > MAX_CACHED {
            self.known.pop_front();
        }
        Some((item, state))
    }
}

async fn load(sdk: Framework, item: QueueItem) -> Found {
    match item {
        QueueItem::Track(hit) => sdk.lyrics(&hit).await,
        QueueItem::File(path) => tokio::task::spawn_blocking(move || beside(path))
            .await
            .map_err(|_| ProviderError::TaskFailed),
        QueueItem::Embed(embed) => {
            let sources = match embed.provider {
                ProviderId::YouTube => vec![Source {
                    provider: "youtube".into(),
                    track_id: embed.id,
                }],
                _ => Vec::new(),
            };
            sdk.lyrics(&Hit {
                sources,
                ..Hit::song(embed.artist, embed.title)
            })
            .await
        }
    }
}

/// `song.lrc` next to `song.mp3`.
fn beside(path: PathBuf) -> Option<Lyrics> {
    let path = path.with_extension("lrc");
    let meta = std::fs::metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_FILE_BYTES {
        return None;
    }
    let text = std::fs::read(path).ok()?;
    let lyrics = Lyrics {
        provider: "file".into(),
        ..Lyrics::from_lrc(&String::from_utf8_lossy(&text))
    };
    (!lyrics.is_empty()).then_some(lyrics)
}
