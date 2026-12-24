//! Background search and playback for synchronous and asynchronous UIs.
mod embeds;
mod output;
#[cfg(test)]
mod tests;

use crate::{Framework, Hit, ProviderError, Search, Source, StartError};
pub use embeds::Embed;
use embeds::Embeds;
use output::{Device, Session, Update};
use std::{path::PathBuf, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

/// Time to find and open the next track, including a slow first source.
const PRELOAD_AHEAD: Duration = Duration::from_secs(10);
const REOPEN_INTERVAL: Duration = Duration::from_secs(10);

#[derive(Debug, Error)]
pub enum PlayerError {
    #[error("could not start the player: {0}")]
    Runtime(#[from] std::io::Error),
    #[error(transparent)]
    Provider(#[from] ProviderError),
    #[error(transparent)]
    Startup(#[from] StartError),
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
        Player::spawn(self.clone(), Device::default())
    }
}

impl Player {
    /// A local player. No network requests or audio device access at startup.
    pub fn new() -> Result<Self, PlayerError> {
        Framework::default().player()
    }

    /// Register all four built-in catalogs. Network searches start on demand.
    #[cfg(feature = "online")]
    pub fn online() -> Result<Self, PlayerError> {
        Self::catalogs()?.player()
    }

    /// Like [`Player::online`], and fetch songs that no catalog has from
    /// YouTube. See [`crate::online::YouTube`].
    #[cfg(feature = "youtube")]
    pub fn online_with_youtube() -> Result<Self, PlayerError> {
        let mut sdk = Self::catalogs()?;
        sdk.register_fallback(
            crate::online::YouTube::new()?,
            crate::ProviderConfig {
                search_timeout: Duration::from_secs(8),
                start_timeout: Duration::from_secs(20),
                ..Default::default()
            },
        )
        .expect("the YouTube ID is distinct from the catalogs");
        sdk.player()
    }

    #[cfg(feature = "online")]
    fn catalogs() -> Result<Framework, PlayerError> {
        use crate::online::{Catalog, OnlineProvider};
        let mut sdk = Framework::default();
        for catalog in [
            Catalog::Incompetech,
            Catalog::Commons,
            Catalog::Openverse,
            Catalog::InternetArchive,
        ] {
            sdk.register(
                OnlineProvider::new(catalog)?,
                crate::ProviderConfig {
                    start_timeout: Duration::from_secs(30),
                    ..Default::default()
                },
            )
            .expect("built-in catalogs have distinct IDs and valid timeouts");
        }
        Ok(sdk)
    }

    fn spawn(sdk: Framework, device: Device) -> Result<Self, PlayerError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (commands, rx) = mpsc::unbounded_channel();
        let (tx, state) = watch::channel(PlayerState::default());
        let host = Arc::default();
        let worker = Worker::new(sdk, device, Arc::clone(&host));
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
        self.send(Command::Crossfade(duration.min(Duration::from_secs(20))));
    }

    /// Stop and clear the queue. Search results and preferences stay available.
    pub fn stop(&self) {
        self.send(Command::Replace(Vec::new()));
    }
}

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
    embeds: Embeds,
    /// Last restart after a lost output device.
    reopened: Option<Instant>,
}

impl Worker {
    fn new(
        sdk: Framework,
        device: Device,
        host: Arc<crate::engine::embed::host::HostQueue>,
    ) -> Self {
        Self {
            sdk,
            device,
            state: PlayerState::default(),
            search: Search::default(),
            results: watch::Sender::new(Arc::default()),
            session: None,
            preloaded: None,
            outgoing: None,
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
        }
    }

    fn prepare(&self, index: usize, position: Duration) -> Session {
        let results = SearchUpdates {
            latest: self.state.search.clone(),
            updates: self.results.subscribe(),
        };
        Session::start(
            self.sdk.clone(),
            self.state.queue[index].clone(),
            position,
            results,
        )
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
        self.cancel_transition();
        self.session = Some(self.prepare(index, position));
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
        let current = self.session.as_ref().unwrap();
        if self.outgoing.is_some() {
            if !current.faded_in() {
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
        let (Some(next), Some(duration)) = (next, self.state.duration) else {
            return;
        };
        if matches!(self.state.queue[next], QueueItem::Embed(_)) {
            return;
        }
        let overlap = self.state.crossfade.min(duration / 2);
        let left = duration.saturating_sub(self.state.position);
        if self.state.status != Status::Playing || left.is_zero() {
            return;
        }
        if self.preloaded.is_none() && left <= overlap + PRELOAD_AHEAD {
            self.preloaded = Some((next, self.prepare(next, Duration::ZERO)));
        }
        if !overlap.is_zero()
            && left <= overlap
            && self
                .preloaded
                .as_ref()
                .is_some_and(|(_, s)| s.ready_for_overlap())
        {
            let (_, mut incoming) = self.preloaded.take().unwrap();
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
        if let Some((_, session)) = self.preloaded.take().filter(|(index, _)| *index == next) {
            self.cancel_transition();
            self.session = Some(session);
            self.select(next, Duration::ZERO, paused);
        } else {
            self.start(next, Duration::ZERO, paused);
        }
    }
}
