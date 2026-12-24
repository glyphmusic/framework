//! Background search and playback for synchronous and asynchronous UIs.
mod builder;
mod covers;
mod embeds;
mod lookup;
mod lyrics;
mod output;
#[cfg(test)]
mod tests;

use crate::{
    Framework, Hit, LyricLine, Lyrics, ProviderError, RegistrationError, Search, Source, StartError,
};
pub use builder::PlayerBuilder;
use covers::CoverLoader;
pub use embeds::Embed;
use embeds::Embeds;
pub use lookup::Lookup;
use lyrics::LyricsLoader;
use output::{Device, Session, Update};
use std::{future::Future, path::PathBuf, pin::Pin, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

const MAX_CROSSFADE: Duration = Duration::from_secs(20);
/// Least time to open the next track before an overlap.
const OVERLAP_LEAD: Duration = Duration::from_secs(3);
/// Connections of a prepared track may be closed by the server after this.
const PREPARED_FOR: Duration = Duration::from_secs(120);
const REOPEN_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("could not start the player: {0}")]
    Runtime(#[from] std::io::Error),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Startup(#[from] StartError),
    #[error(transparent)]
    Registration(#[from] RegistrationError),
    #[error("audio output: {0}")]
    Output(String),
    #[error("embed player: {0}")]
    Embed(String),
}

/// Only a file explicitly supplied by the app can be opened as a path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueItem {
    File(PathBuf),
    Track(Hit),
    Embed(Embed),
}

impl QueueItem {
    pub fn title(&self) -> &str {
        match self {
            Self::File(path) => path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default(),
            Self::Track(hit) => &hit.title,
            Self::Embed(embed) => &embed.title,
        }
    }

    pub fn artist(&self) -> &str {
        match self {
            Self::File(_) => "",
            Self::Track(hit) => &hit.artist,
            Self::Embed(embed) => &embed.artist,
        }
    }
}

impl From<Hit> for QueueItem {
    fn from(hit: Hit) -> Self {
        Self::Track(hit)
    }
}

impl From<Embed> for QueueItem {
    fn from(embed: Embed) -> Self {
        Self::Embed(embed)
    }
}

impl From<&Hit> for QueueItem {
    fn from(hit: &Hit) -> Self {
        Self::Track(hit.clone())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Repeat {
    #[default]
    Off,
    One,
    All,
}

/// When to find, open and buffer the next track in the queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Preload {
    /// Only for a crossfade, shortly before the overlap.
    Off,
    /// This long before the current track ends, if its length is known.
    Ahead(Duration),
    /// As soon as the current track plays. Skipping is then instant. Opens
    /// one extra connection per track, even if it is never played.
    Immediately,
}

impl Default for Preload {
    fn default() -> Self {
        Self::Ahead(Duration::from_secs(10))
    }
}

/// Lyrics of the current track.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum LyricsState {
    /// Nothing is requested. See [`Player::set_lyrics`].
    #[default]
    Off,
    Loading,
    Found(Arc<Lyrics>),
    Missing,
    /// Asked again when the track is selected the next time.
    Failed(ProviderError),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Status {
    #[default]
    Idle,
    Loading,
    Playing,
    Paused,
    Ended,
    Failed,
}

/// Replaced as each provider responds. A failure leaves other hits available.
#[derive(Clone, Debug, Default)]
pub struct SearchState {
    pub query: String,
    pub pending: bool,
    pub hits: Vec<Hit>,
    pub errors: Vec<(String, ProviderError)>,
}

/// One channel per query. Replacing the query closes the old channel, so a
/// row index can never start referring to a different recording.
struct SearchUpdates {
    latest: Arc<SearchState>,
    updates: watch::Receiver<Arc<SearchState>>,
}

#[crate::async_trait]
impl crate::playback::Results for SearchUpdates {
    fn hits(&self) -> &[Hit] {
        &self.latest.hits
    }

    fn poll_ready(&mut self) -> bool {
        self.latest = self.updates.borrow_and_update().clone();
        self.latest.pending && self.updates.has_changed().is_ok()
    }

    async fn advance(&mut self) -> bool {
        if !self.latest.pending || self.updates.changed().await.is_err() {
            return false;
        }
        self.latest = self.updates.borrow_and_update().clone();
        true
    }
}

/// A complete UI snapshot. Search results and the queue are shared between ticks.
#[derive(Clone, Debug)]
pub struct PlayerState {
    pub search: Arc<SearchState>,
    pub queue: Arc<Vec<QueueItem>>,
    pub index: Option<usize>,
    pub status: Status,
    pub position: Duration,
    pub duration: Option<Duration>,
    /// Active provider, including changes after automatic recovery. None for files.
    pub source: Option<Source>,
    pub volume: f32,
    pub repeat: Repeat,
    /// Requested overlap for automatic transitions. Zero plays them in sequence.
    pub crossfade: Duration,
    pub preload: Preload,
    /// Queue index that is opened and buffered, ready to start at once.
    pub next_ready: Option<usize>,
    pub lyrics: LyricsState,
    /// Cover of the current track. See [`crate::image_url`] for other sizes.
    pub cover_url: Option<String>,
    /// Whether missing covers are looked up.
    pub find_covers: bool,
    /// Outgoing queue index while the current item fades in.
    pub fading_from: Option<usize>,
    /// The official widget currently in use, including embeds resolved from a hit.
    pub embed: Option<Embed>,
    pub spectrum: [f32; crate::engine::SPECTRUM_BANDS],
    pub error: Option<Arc<PlayerError>>,
}

impl PlayerState {
    pub fn current(&self) -> Option<&QueueItem> {
        self.queue.get(self.index?)
    }

    /// The synced line sung right now. Empty text is an instrumental break.
    pub fn lyric_line(&self) -> Option<&LyricLine> {
        match &self.lyrics {
            LyricsState::Found(lyrics) => lyrics.synced.get(lyrics.line_at(self.position)?),
            _ => None,
        }
    }
}

impl Default for PlayerState {
    fn default() -> Self {
        Self {
            search: Arc::default(),
            queue: Arc::default(),
            index: None,
            status: Status::Idle,
            position: Duration::ZERO,
            duration: None,
            source: None,
            volume: 1.0,
            repeat: Repeat::Off,
            crossfade: Duration::ZERO,
            preload: Preload::default(),
            next_ready: None,
            lyrics: LyricsState::Off,
            cover_url: None,
            find_covers: false,
            fading_from: None,
            embed: None,
            spectrum: [0.0; crate::engine::SPECTRUM_BANDS],
            error: None,
        }
    }
}

/// A cloneable handle. Commands are nonblocking, including search and seek.
/// Dropping the last handle cancels the search and stops the audio worker.
#[derive(Clone)]
pub struct Player {
    commands: mpsc::UnboundedSender<Command>,
    state: watch::Receiver<PlayerState>,
    host: Arc<crate::engine::embed::host::HostQueue>,
}

impl Framework {
    /// Use a snapshot of the registered providers and their priorities.
    pub fn player(&self) -> Result<Player, PlayerError> {
        Player::builder().framework(self.clone()).build()
    }
}

impl Player {
    /// Choose sources and settings in one chain, then call `build`.
    pub fn builder() -> PlayerBuilder {
        PlayerBuilder::default()
    }

    /// A local player. No network requests or audio device access at startup.
    pub fn new() -> Result<Self, PlayerError> {
        Self::builder().build()
    }

    /// Register all four built-in catalogs. Network searches start on demand.
    #[cfg(feature = "online")]
    pub fn online() -> Result<Self, PlayerError> {
        Self::builder().online().build()
    }

    /// Like [`Player::online`], and fetch songs that no catalog has from
    /// YouTube. See [`crate::online::YouTube`].
    #[cfg(feature = "youtube")]
    pub fn online_with_youtube() -> Result<Self, PlayerError> {
        Self::builder().online().youtube().build()
    }

    fn spawn(sdk: Framework, device: Device, initial: PlayerState) -> Result<Self, PlayerError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, rx) = mpsc::unbounded_channel();
        let (tx, state) = watch::channel(initial.clone());
        let host = Arc::default();
        let worker = Worker::new(sdk, device, initial, Arc::clone(&host));
        std::thread::Builder::new()
            .name("glyph-framework".into())
            .spawn(move || {
                runtime.block_on(worker.run(rx, tx));
                // An in-flight blocking decoder read may outlive its receiver.
                runtime.shutdown_background();
            })?;
        Ok(Self {
            commands,
            state,
            host,
        })
    }

    pub fn state(&self) -> PlayerState {
        self.state.borrow().clone()
    }

    /// Each subscriber independently observes the latest snapshot.
    pub fn subscribe(&self) -> watch::Receiver<PlayerState> {
        self.state.clone()
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
    }

    /// Replace the previous search. A blank query clears the results.
    pub fn search(&self, query: impl Into<String>) {
        self.send(Command::Search(query.into()));
    }

    pub fn play_file(&self, path: impl Into<PathBuf>) {
        self.play(QueueItem::File(path.into()));
    }

    /// Play a visible YouTube or SoundCloud widget using a provider ID or URL.
    pub fn play_embed(&self, provider: crate::engine::ProviderId, id: impl Into<String>) {
        self.play(Embed::new(provider, id));
    }

    /// Replace the queue with a selected hit or file.
    pub fn play(&self, item: impl Into<QueueItem>) {
        self.send(Command::Replace(vec![item.into()]));
    }

    /// Replace the queue and start at its first item. An empty queue stops playback.
    pub fn play_queue(&self, items: impl IntoIterator<Item = impl Into<QueueItem>>) {
        self.send(Command::Replace(
            items.into_iter().map(Into::into).collect(),
        ));
    }

    /// Append to the queue. Starts playback if the queue was empty or had ended.
    pub fn enqueue(&self, item: impl Into<QueueItem>) {
        self.send(Command::Append(item.into()));
    }

    /// Insert behind the current track.
    pub fn play_next(&self, item: impl Into<QueueItem>) {
        self.send(Command::Insert(item.into()));
    }

    /// Removing the current track goes on with the one behind it, or ends
    /// playback if it was the last.
    pub fn remove(&self, index: usize) {
        self.send(Command::Remove(index));
    }

    /// Move a track to another index. Playback goes on without a break.
    pub fn move_item(&self, from: usize, to: usize) {
        self.send(Command::Move(from, to));
    }

    /// Put the tracks behind the current one into a random order.
    pub fn shuffle(&self) {
        self.send(Command::Shuffle);
    }

    /// Open and buffer a track that may be played soon, for example when the
    /// pointer rests on a search result. A later `play` with the same item
    /// starts at once. Keeps one track for up to two minutes.
    pub fn prepare(&self, item: impl Into<QueueItem>) {
        self.send(Command::Prepare(item.into()));
    }

    pub fn play_at(&self, index: usize) {
        self.send(Command::Select(index));
    }

    pub fn pause(&self) {
        self.send(Command::Pause(Some(true)));
    }

    pub fn resume(&self) {
        self.send(Command::Pause(Some(false)));
    }

    pub fn toggle(&self) {
        self.send(Command::Pause(None));
    }

    pub fn next(&self) {
        self.send(Command::Next);
    }

    pub fn previous(&self) {
        self.send(Command::Previous);
    }

    pub fn seek(&self, position: Duration) {
        self.send(Command::Seek(position));
    }

    pub fn set_volume(&self, volume: f32) {
        if volume.is_finite() {
            self.send(Command::Volume(volume.clamp(0.0, 1.0)));
        }
    }

    pub fn set_repeat(&self, repeat: Repeat) {
        self.send(Command::Repeat(repeat));
    }

    /// Overlap consecutive PCM tracks for up to 20 seconds. An ongoing
    /// transition finishes with the duration it started with.
    pub fn set_crossfade(&self, duration: Duration) {
        self.send(Command::Crossfade(duration.min(MAX_CROSSFADE)));
    }

    pub fn set_preload(&self, preload: Preload) {
        self.send(Command::Preload(preload));
    }

    /// Load lyrics for the current and every following track. Sends their
    /// names to the registered lyrics services. Files use a `.lrc` file of
    /// the same name next to them.
    pub fn set_lyrics(&self, enabled: bool) {
        self.send(Command::Lyrics(enabled));
    }

    /// Look up a cover for every played track that has none or only a video
    /// still. Sends its name to the registered metadata services.
    pub fn set_find_covers(&self, enabled: bool) {
        self.send(Command::Covers(enabled));
    }

    /// Stop and clear the queue. Search results and preferences stay available.
    pub fn stop(&self) {
        self.send(Command::Replace(Vec::new()));
    }
}

type Job = Box<dyn FnOnce(Framework) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send>;

enum Command {
    Search(String),
    Replace(Vec<QueueItem>),
    Append(QueueItem),
    Select(usize),
    Pause(Option<bool>),
    Next,
    Previous,
    Seek(Duration),
    Volume(f32),
    Repeat(Repeat),
    Crossfade(Duration),
    Preload(Preload),
    Lyrics(bool),
    Covers(bool),
    Run(Job),
    Insert(QueueItem),
    Remove(usize),
    Move(usize, usize),
    Shuffle,
    Prepare(QueueItem),
}

struct Worker {
    sdk: Framework,
    device: Device,
    state: PlayerState,
    search: Search,
    results: watch::Sender<Arc<SearchState>>,
    session: Option<Session>,
    preloaded: Option<(usize, Session)>,
    outgoing: Option<Session>,
    /// Opened on request, not necessarily part of the queue.
    prepared: Option<(QueueItem, Session, Instant)>,
    lyrics: LyricsLoader,
    covers: CoverLoader,
    embeds: Embeds,
    /// Last restart after a lost output device.
    reopened: Option<Instant>,
}

impl Worker {
    fn new(
        sdk: Framework,
        device: Device,
        state: PlayerState,
        host: Arc<crate::engine::embed::host::HostQueue>,
    ) -> Self {
        Self {
            sdk,
            device,
            state,
            search: Search::default(),
            results: watch::Sender::new(Arc::default()),
            session: None,
            preloaded: None,
            outgoing: None,
            prepared: None,
            lyrics: LyricsLoader::default(),
            covers: CoverLoader::default(),
            embeds: Embeds::new(host),
            reopened: None,
        }
    }

    async fn run(
        mut self,
        mut commands: mpsc::UnboundedReceiver<Command>,
        tx: watch::Sender<PlayerState>,
    ) {
        loop {
            tokio::select! {
                command = commands.recv() => match command {
                    Some(command) => self.handle(command),
                    None => break,
                },
                event = self.search.next(), if self.state.search.pending => {
                    let state = Arc::make_mut(&mut self.state.search);
                    match event {
                        Some(event) => match event.changed {
                            Ok(_) => state.hits = self.search.hits().to_vec(),
                            Err(error) => state.errors.push((event.provider, error)),
                        },
                        None => state.pending = false,
                    }
                    self.results.send_replace(self.state.search.clone());
                }
                Some((item, lyrics)) = self.lyrics.finished(), if self.lyrics.is_busy() => {
                    if self.wants_lyrics() && self.state.current() == Some(&item) {
                        self.state.lyrics = lyrics;
                    }
                }
                true = self.covers.finished(), if self.covers.is_busy() => self.show_cover(),
                result = async {
                    if let Some(session) = self.session.as_mut() {
                        session.update(&mut self.device, &mut self.state).await
                    } else {
                        self.embeds.update(&mut self.state).await
                    }
                }, if self.session.is_some() || self.state.embed.is_some() => match result {
                    Ok(Update::Progress) => {}
                    Ok(Update::Ended) => self.advance(true),
                    Ok(Update::Embed(widget, source)) => {
                        self.session = None;
                        self.state.embed = Some(widget);
                        self.state.source = source;
                        self.embeds.begin(&self.state);
                    }
                    // Unplugged headphones or a changed default device. Go on
                    // with the current default unless that just failed too.
                    Err(PlayerError::Output(_)) if self.may_reopen() => {
                        self.reopened = Some(Instant::now());
                        self.device.release();
                        if let Some(index) = self.state.index {
                            let paused = self.state.status == Status::Paused;
                            self.start(index, self.state.position, paused);
                        }
                    }
                    Err(error) => {
                        self.session = None;
                        self.stop_embed();
                        self.state.status = Status::Failed;
                        self.state.error = Some(Arc::new(error));
                        self.state.spectrum.fill(0.0);
                    }
                }
            }
            if self.session.is_none() {
                self.cancel_transition();
                self.device.release();
            } else {
                self.transition();
            }
            self.state.next_ready = self
                .preloaded
                .as_ref()
                .filter(|(_, session)| session.ready_for_overlap())
                .map(|(index, _)| *index);
            tx.send_replace(self.state.clone());
        }
    }

    fn may_reopen(&self) -> bool {
        self.reopened
            .is_none_or(|at| at.elapsed() > REOPEN_INTERVAL)
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Search(query) => {
                self.search = self.sdk.search(&query);
                self.state.search = Arc::new(SearchState {
                    pending: !query.trim().is_empty(),
                    query,
                    ..Default::default()
                });
                self.results = watch::Sender::new(self.state.search.clone());
            }
            Command::Replace(items) => {
                self.stop_embed();
                self.session = None;
                self.state = PlayerState {
                    search: self.state.search.clone(),
                    repeat: self.state.repeat,
                    crossfade: self.state.crossfade,
                    preload: self.state.preload,
                    lyrics: match self.state.lyrics {
                        LyricsState::Off => LyricsState::Off,
                        _ => LyricsState::Missing,
                    },
                    find_covers: self.state.find_covers,
                    volume: self.state.volume,
                    queue: Arc::new(items),
                    ..Default::default()
                };
                self.start(0, Duration::ZERO, false);
            }
            Command::Append(item) => {
                let index = self.state.queue.len();
                Arc::make_mut(&mut self.state.queue).push(item);
                if index == 0 || self.state.status == Status::Ended {
                    self.start(index, Duration::ZERO, false);
                }
            }
            Command::Select(index) => self.start(index, Duration::ZERO, false),
            Command::Next => self.advance(false),
            Command::Previous => {
                if let Some(index) = self.state.index {
                    self.start(index.saturating_sub(1), Duration::ZERO, false);
                }
            }
            Command::Pause(paused) => {
                let paused = paused.unwrap_or(matches!(
                    self.state.status,
                    Status::Playing | Status::Loading
                ));
                if let Some(session) = &self.session {
                    self.state.status = session.set_paused(paused);
                    if let Some(outgoing) = &self.outgoing {
                        outgoing.set_paused(paused);
                    }
                    if paused {
                        self.state.spectrum.fill(0.0);
                    }
                } else if self.state.embed.is_some() {
                    if paused || self.state.status != Status::Playing {
                        self.state.status = self.embeds.pause(paused);
                    }
                } else if !paused {
                    if let Some(index) = self.state.index {
                        self.start(index, Duration::ZERO, false);
                    }
                }
            }
            Command::Seek(position) => {
                if let Some(index) = self.state.index {
                    let paused = self.state.status == Status::Paused;
                    if let Some(end) = self.state.duration.filter(|&d| position >= d) {
                        self.state.position = end;
                        self.advance(true);
                    } else if self.state.embed.is_some() {
                        self.embeds.seek(position);
                        self.state.position = position;
                    } else {
                        self.start(index, position, paused);
                    }
                }
            }
            Command::Volume(volume) => {
                self.state.volume = volume;
                self.embeds.volume(volume);
                if let Some(session) = &self.session {
                    session.set_volume(volume);
                }
                if let Some(outgoing) = &self.outgoing {
                    outgoing.set_volume(volume);
                }
            }
            Command::Repeat(repeat) => self.state.repeat = repeat,
            Command::Crossfade(duration) => self.state.crossfade = duration,
            Command::Preload(preload) => {
                self.state.preload = preload;
                if preload == Preload::Off {
                    self.preloaded = None;
                }
            }
            Command::Lyrics(enabled) => {
                self.state.lyrics = if enabled {
                    LyricsState::Missing
                } else {
                    self.lyrics = LyricsLoader::default();
                    LyricsState::Off
                };
                self.show_lyrics();
            }
            Command::Covers(enabled) => {
                self.state.find_covers = enabled;
                self.show_cover();
            }
            Command::Run(job) => {
                tokio::spawn(job(self.sdk.clone()));
            }
            Command::Insert(item) => match self.state.index {
                Some(index) if self.state.status != Status::Ended => {
                    self.edit(|queue| queue.insert(index + 1, item));
                    self.remap(|i| if i > index { i + 1 } else { i });
                }
                _ => self.handle(Command::Append(item)),
            },
            Command::Remove(index) if index < self.state.queue.len() => self.remove(index),
            Command::Move(from, to) => {
                let len = self.state.queue.len();
                if from < len && to < len && from != to {
                    self.edit(|queue| {
                        let item = queue.remove(from);
                        queue.insert(to, item);
                    });
                    self.remap(|i| match i {
                        i if i == from => to,
                        i if from < i && i <= to => i - 1,
                        i if to <= i && i < from => i + 1,
                        i => i,
                    });
                }
            }
            Command::Remove(_) => {}
            Command::Shuffle => {
                let start = self.state.index.map_or(0, |i| i + 1);
                self.edit(|queue| shuffle(&mut queue[start..]));
                self.state.fading_from = self.state.fading_from.filter(|&i| i < start);
            }
            Command::Prepare(item) => {
                if self.wants_lyrics() {
                    self.lyrics.get(&self.sdk, &item);
                }
                let known = self
                    .prepared
                    .as_ref()
                    .is_some_and(|(have, _, at)| *have == item && at.elapsed() < PREPARED_FOR);
                if !known {
                    let session = self.open(item.clone(), Duration::ZERO);
                    self.prepared = Some((item, session, Instant::now()));
                }
            }
        }
    }

    /// Queue positions change, so a preloaded successor may be another track.
    fn edit(&mut self, change: impl FnOnce(&mut Vec<QueueItem>)) {
        let next = self
            .preloaded
            .take()
            .map(|(index, session)| (self.state.queue[index].clone(), session));
        change(Arc::make_mut(&mut self.state.queue));
        // Keep the connection if the same track gets chosen again.
        if let Some((item, session)) = next {
            self.prepared = Some((item, session, Instant::now()));
        }
    }

    fn remap(&mut self, to: impl Fn(usize) -> usize) {
        self.state.index = self.state.index.map(&to);
        self.state.fading_from = self.state.fading_from.map(&to);
    }

    fn remove(&mut self, index: usize) {
        if self.state.queue.len() == 1 {
            return self.handle(Command::Replace(Vec::new()));
        }
        self.edit(|queue| {
            queue.remove(index);
        });
        if self.state.fading_from == Some(index) {
            self.outgoing = None;
            self.state.fading_from = None;
        }
        let current = self.state.index == Some(index);
        self.remap(|i| if i > index { i - 1 } else { i });
        if !current {
            return;
        }
        let paused = self.state.status == Status::Paused;
        let idle = matches!(self.state.status, Status::Ended | Status::Failed);
        if index < self.state.queue.len() && !idle {
            // The files at both positions may differ in length.
            self.state.duration = None;
            self.start(index, Duration::ZERO, paused);
        } else {
            let index = index.min(self.state.queue.len() - 1);
            self.session = None;
            self.select(index, Duration::ZERO, false);
            self.state.status = Status::Ended;
        }
    }

    fn wants_lyrics(&self) -> bool {
        self.state.lyrics != LyricsState::Off
    }

    fn show_cover(&mut self) {
        self.state.cover_url = match self.state.current() {
            Some(QueueItem::Track(hit)) if self.state.find_covers => {
                self.covers.get(&self.sdk, hit)
            }
            Some(QueueItem::Track(hit)) => hit.cover_url.clone(),
            _ => None,
        };
    }

    fn show_lyrics(&mut self) {
        if self.wants_lyrics() {
            self.state.lyrics = match self.state.current() {
                Some(item) => self.lyrics.get(&self.sdk, item),
                None => LyricsState::Missing,
            };
        }
    }

    /// Take over a prepared connection, or open the track now.
    fn acquire(&mut self, index: usize, position: Duration) -> Session {
        let item = self.state.queue[index].clone();
        let ready = self.prepared.take_if(|(have, session, at)| {
            position.is_zero()
                && *have == item
                && session.is_usable()
                && at.elapsed() < PREPARED_FOR
        });
        match ready {
            Some((_, session, _)) => session,
            None => self.open(item, position),
        }
    }

    fn open(&self, item: QueueItem, position: Duration) -> Session {
        let results = SearchUpdates {
            latest: self.state.search.clone(),
            updates: self.results.subscribe(),
        };
        Session::start(self.sdk.clone(), item, position, results)
    }

    fn cancel_transition(&mut self) {
        self.preloaded = None;
        self.outgoing = None;
        self.state.fading_from = None;
    }

    fn stop_embed(&mut self) {
        if self.state.embed.take().is_some() {
            self.embeds.stop();
        }
    }

    fn start(&mut self, index: usize, position: Duration, paused: bool) {
        if index >= self.state.queue.len() {
            return;
        }
        let ready = self
            .preloaded
            .take()
            .filter(|(next, session)| *next == index && position.is_zero() && session.is_usable());
        self.cancel_transition();
        self.session = Some(match ready {
            Some((_, session)) => session,
            None => self.acquire(index, position),
        });
        self.select(index, position, paused);
    }

    fn select(&mut self, index: usize, position: Duration, paused: bool) {
        self.stop_embed();
        let item = &self.state.queue[index];
        self.state.duration = match item {
            QueueItem::Track(hit) => hit.duration_ms.map(Duration::from_millis),
            QueueItem::File(_) if self.state.index == Some(index) => self.state.duration,
            QueueItem::File(_) | QueueItem::Embed(_) => None,
        };
        self.state.index = Some(index);
        self.state.status = if paused {
            Status::Paused
        } else {
            Status::Loading
        };
        self.state.position = position;
        self.state.error = None;
        self.state.source = None;
        self.state.spectrum.fill(0.0);
        self.show_lyrics();
        self.show_cover();
    }

    fn successor(&self, natural: bool) -> Option<usize> {
        let index = self.state.index?;
        if natural && self.state.repeat == Repeat::One {
            Some(index)
        } else if index + 1 < self.state.queue.len() {
            Some(index + 1)
        } else if self.state.repeat == Repeat::All {
            Some(0)
        } else {
            None
        }
    }

    fn transition(&mut self) {
        if self.outgoing.is_some() {
            if !self.session.as_ref().unwrap().faded_in() {
                return;
            }
            self.outgoing = None;
            self.state.fading_from = None;
        }
        let next = self.successor(true);
        if self
            .preloaded
            .as_ref()
            .is_some_and(|(i, _)| Some(*i) != next)
        {
            self.preloaded = None;
        }
        let Some(next) = next else {
            return;
        };
        if matches!(self.state.queue[next], QueueItem::Embed(_)) {
            return;
        }
        if self.state.status != Status::Playing {
            return;
        }
        // An unknown length allows an early start, but no overlap.
        let (overlap, left) = match self.state.duration {
            Some(duration) => (
                self.state.crossfade.min(duration / 2),
                duration.saturating_sub(self.state.position),
            ),
            None => (Duration::ZERO, Duration::MAX),
        };
        if left.is_zero() {
            return;
        }
        let due = match self.state.preload {
            Preload::Immediately => true,
            Preload::Off => !overlap.is_zero() && left <= overlap + OVERLAP_LEAD,
            Preload::Ahead(_) if overlap.is_zero() && self.state.duration.is_none() => false,
            Preload::Ahead(ahead) if overlap.is_zero() => left <= ahead,
            Preload::Ahead(ahead) => left <= overlap.saturating_add(ahead.max(OVERLAP_LEAD)),
        };
        if self.preloaded.is_none() && due {
            self.preloaded = Some((next, self.acquire(next, Duration::ZERO)));
            if self.wants_lyrics() {
                self.lyrics.get(&self.sdk, &self.state.queue[next]);
            }
            if let (true, QueueItem::Track(hit)) = (self.state.find_covers, &self.state.queue[next])
            {
                self.covers.get(&self.sdk, hit);
            }
        }
        if !overlap.is_zero()
            && left <= overlap
            && self
                .preloaded
                .as_ref()
                .is_some_and(|(_, s)| s.ready_for_overlap())
        {
            let (_, mut incoming) = self.preloaded.take().unwrap();
            let current = self.session.as_ref().unwrap();
            current.overlap(&mut incoming, left);
            self.outgoing = self.session.replace(incoming);
            self.state.fading_from = self.state.index;
            self.select(next, Duration::ZERO, false);
        }
    }

    fn advance(&mut self, natural: bool) {
        if self.state.index.is_none() {
            return;
        }
        let Some(next) = self.successor(natural) else {
            self.session = None;
            self.stop_embed();
            self.state.status = Status::Ended;
            self.state.error = None;
            self.state.spectrum.fill(0.0);
            return;
        };
        // A seek can reach EOF while paused, including on an unknown-length stream.
        let paused = natural && self.state.status == Status::Paused;
        self.start(next, Duration::ZERO, paused);
    }
}

/// Fisher-Yates with the standard library's per-process random keys.
fn shuffle(items: &mut [QueueItem]) {
    use std::hash::{BuildHasher, RandomState};
    let random = RandomState::new();
    for last in (1..items.len()).rev() {
        let pick = random.hash_one(last) % (last as u64 + 1);
        items.swap(last, pick as usize);
    }
}
