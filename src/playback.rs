use crate::{async_trait, Capabilities, Framework, Hit, Provider, ProviderError, Search, Source};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::sync::watch;
use tokio::time::{timeout, Instant};

/// Interleaved signed 16-bit PCM. Each chunk holds one or more complete frames.
#[derive(Debug, PartialEq, Eq)]
pub struct PcmChunk {
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub samples: Vec<i16>,
}

impl PcmChunk {
    fn validate(self) -> Result<Self, ProviderError> {
        if self.sample_rate_hz == 0
            || self.channels == 0
            || self.samples.is_empty()
            || !self.samples.len().is_multiple_of(self.channels as usize)
        {
            return Err(ProviderError::InvalidAudio);
        }
        Ok(self)
    }
}

/// The adapter owns transport and decoding. Return `Ok(None)` at end of stream.
#[async_trait]
pub trait AudioStream: Send {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError>;

    /// Optional exact seek on a newly opened stream. Return true only if the
    /// next read starts at this zero-based frame. False must leave it at zero.
    async fn seek_to_frame(&mut self, _frame: u64) -> Result<bool, ProviderError> {
        Ok(false)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct AttemptFailure {
    pub source: Source,
    pub error: ProviderError,
}

#[derive(Debug, Error)]
#[error("no playable source ({} attempts)", .attempts.len())]
pub struct StartError {
    /// Ordered failures, empty if the hit had no registered source.
    pub attempts: Vec<AttemptFailure>,
}

/// A completed change of source. The first replacement frame is at `frame`.
#[derive(Debug)]
pub struct SourceSwitch {
    pub from: Source,
    pub to: Source,
    pub frame: u64,
    pub cause: ProviderError,
    /// Time spent finding, opening and aligning a working replacement.
    pub recovery_time: Duration,
}

#[derive(Clone)]
struct Candidate {
    source: Source,
    provider: Arc<dyn Provider>,
    timeout: Duration,
    rank: usize,
}

struct Following {
    sdk: Framework,
    search: Box<dyn Results>,
    row: usize,
    known: usize,
}

/// Playback can own a search or follow snapshots while a UI keeps searching.
/// Rows stay in place and new sources are always appended.
#[async_trait]
pub(crate) trait Results: Send {
    fn hits(&self) -> &[Hit];
    fn poll_ready(&mut self) -> bool;
    async fn advance(&mut self) -> bool;
}

#[async_trait]
impl Results for Search {
    fn hits(&self) -> &[Hit] {
        self.hits()
    }

    fn poll_ready(&mut self) -> bool {
        self.poll_ready()
    }

    async fn advance(&mut self) -> bool {
        self.next().await.is_some()
    }
}

#[derive(Clone, Copy)]
struct Cursor {
    rate: u32,
    channels: u16,
    frame: u64,
}

impl Cursor {
    fn check(&self, block: PcmChunk) -> Result<PcmChunk, ProviderError> {
        let block = block.validate()?;
        if block.sample_rate_hz != self.rate || block.channels != self.channels {
            return Err(ProviderError::IncompatibleFormat);
        }
        Ok(block)
    }

    async fn resume(
        self,
        candidate: &Candidate,
    ) -> Result<(Box<dyn AudioStream>, PcmChunk), ProviderError> {
        let mut stream = candidate.provider.open(&candidate.source.track_id).await?;
        let mut skip = if stream.seek_to_frame(self.frame).await? {
            0
        } else {
            self.frame
        };
        loop {
            let mut chunk =
                self.check(stream.next_chunk().await?.ok_or(ProviderError::Truncated)?)?;
            let frames = (chunk.samples.len() / self.channels as usize) as u64;
            if skip < frames {
                chunk
                    .samples
                    .drain(..skip as usize * self.channels as usize);
                return Ok((stream, chunk));
            }
            skip -= frames;
            // An in-memory adapter may never yield while catching up.
            tokio::task::consume_budget().await;
        }
    }
}

type ReadyStream = (Box<dyn AudioStream>, PcmChunk);

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum StartMode {
    Ranked,
    Exact,
    #[cfg(feature = "engine")]
    Managed,
}

pub(crate) enum Resolved<T> {
    Pcm(T),
    #[cfg(feature = "engine")]
    Embed(crate::Embed, Source),
}

impl<T> Resolved<T> {
    fn pcm(self) -> T {
        match self {
            Self::Pcm(value) => value,
            #[cfg(feature = "engine")]
            Self::Embed(..) => unreachable!("only managed starts accept widgets"),
        }
    }
}

type Primed = (Box<dyn AudioStream>, Duration, PcmChunk);

impl StartMode {
    /// Resolve a candidate once under its startup budget. Only the managed
    /// player can show a widget. PCM callers keep the provider's open path.
    async fn prime(
        self,
        provider: &dyn Provider,
        source: &Source,
        started: Instant,
    ) -> Result<Resolved<Primed>, ProviderError> {
        let id = &source.track_id;
        #[cfg(feature = "engine")]
        if self == Self::Managed {
            match provider.engine_track(id).await {
                Ok(item) => {
                    item.validate(provider.capabilities())?;
                    if let crate::engine::PlaybackSource::Embed { provider, embed_id } = item.source
                    {
                        let widget = crate::Embed::new(provider, embed_id)
                            .with_metadata(item.track.title, item.track.artist)
                            .validated()
                            .map_err(|_| ProviderError::Unavailable)?;
                        return Ok(Resolved::Embed(widget, source.clone()));
                    }
                    return first_block(item.decode()?, started).await;
                }
                Err(ProviderError::Unavailable) => {}
                Err(error) => return Err(error),
            }
        }
        first_block(provider.open(id).await?, started).await
    }
}

async fn first_block(
    mut stream: Box<dyn AudioStream>,
    started: Instant,
) -> Result<Resolved<Primed>, ProviderError> {
    let opened = started.elapsed();
    let first = stream
        .next_chunk()
        .await?
        .ok_or(ProviderError::InvalidAudio)?
        .validate()?;
    Ok(Resolved::Pcm((stream, opened, first)))
}

/// Keep one decoded block covering the next frame, without letting the
/// secondary source block the primary or queue a whole recording in RAM.
struct Standby {
    goal: watch::Sender<(u64, bool)>,
    task: tokio::task::JoinHandle<Result<ReadyStream, ProviderError>>,
}

impl Drop for Standby {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Standby {
    fn spawn(cursor: Cursor, candidate: Candidate) -> Self {
        let (goal, mut progress) = watch::channel((cursor.frame, false));
        let task = tokio::spawn(async move {
            let (mut stream, mut block) = timeout(candidate.timeout, cursor.resume(&candidate))
                .await
                .map_err(|_| ProviderError::Timeout)??;
            let width = cursor.channels as usize;
            let mut start = cursor.frame;
            loop {
                let (frame, promote) = *progress.borrow_and_update();
                let end = start + (block.samples.len() / width) as u64;
                if frame >= end {
                    start = end;
                    let next = timeout(candidate.timeout, stream.next_chunk())
                        .await
                        .map_err(|_| ProviderError::Timeout)??
                        .ok_or(ProviderError::Truncated)?;
                    block = cursor.check(next)?;
                    tokio::task::consume_budget().await;
                } else if promote {
                    block.samples.drain(..(frame - start) as usize * width);
                    return Ok((stream, block));
                } else {
                    progress
                        .changed()
                        .await
                        .map_err(|_| ProviderError::Unavailable)?;
                }
            }
        });
        Self { goal, task }
    }

    async fn promote(&mut self, frame: u64) -> Result<ReadyStream, ProviderError> {
        self.goal.send_replace((frame, true));
        (&mut self.task)
            .await
            .map_err(|_| ProviderError::Unavailable)?
    }
}

pub struct Playback {
    pub source: Source,
    /// Measured from start request, including time spent on earlier attempts.
    pub opened_after: Duration,
    pub failed_attempts: Vec<AttemptFailure>,
    pub switches: Vec<SourceSwitch>,
    /// Deadline per read while playing. Initial value is the active provider's startup budget.
    pub read_timeout: Duration,
    first: Option<PcmChunk>,
    stream: Option<Box<dyn AudioStream>>,
    cursor: Cursor,
    #[cfg(feature = "engine")]
    processing: Option<Box<crate::engine::Processing>>,
    expected_ms: Option<u64>,
    backups: VecDeque<Candidate>,
    keep_warm: bool,
    standby: Option<Standby>,
    following: Option<Box<Following>>,
    recovery: Option<(ProviderError, Instant)>,
}

impl Playback {
    /// Run Glyph's equalizer and spectrum analyzer on delivered PCM. Filter
    /// state survives source switches. EQ settings are shared with the player.
    #[cfg(feature = "engine")]
    pub fn enable_processing(&mut self) {
        self.processing.get_or_insert_with(|| {
            Box::new(crate::engine::Processing::new(
                self.cursor.rate,
                self.cursor.channels,
            ))
        });
    }

    /// The last 32 spectrum bands, or silence before processing starts.
    #[cfg(feature = "engine")]
    pub fn spectrum(&self) -> [f32; glyph_audio::SPECTRUM_BANDS] {
        self.processing
            .as_ref()
            .map_or([0.0; glyph_audio::SPECTRUM_BANDS], |p| p.bands)
    }

    /// Opt in to a second, synchronized network stream. This trades bandwidth
    /// and decoding work for a shorter interruption. Call once after startup.
    pub fn enable_standby(&mut self) {
        self.keep_warm = true;
        if self.stream.is_some() && self.standby.is_none() {
            self.standby = self
                .backups
                .front()
                .map(|next| Standby::spawn(self.cursor, next.clone()));
        }
    }

    /// Number of complete frames handed to the caller, including queued audio.
    pub fn position_frames(&self) -> u64 {
        self.cursor.frame
    }

    pub fn position(&self) -> Duration {
        let rate = u64::from(self.cursor.rate);
        Duration::new(
            self.cursor.frame / rate,
            ((self.cursor.frame % rate) * 1_000_000_000 / rate) as u32,
        )
    }

    /// Recover on failed or stalled reads and on clearly premature EOF.
    /// PCM already handed to the caller is never emitted a second time.
    pub async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        self.collect_ready();
        let chunk = if let Some(first) = self.first.take() {
            first
        } else if let Some(stream) = self.stream.as_mut() {
            let result = timeout(self.read_timeout, stream.next_chunk())
                .await
                .unwrap_or(Err(ProviderError::Timeout))
                .and_then(|next| next.map(|c| self.cursor.check(c)).transpose());
            let failure = match result {
                Ok(Some(chunk)) => return self.deliver(chunk),
                Ok(None)
                    if (!self.backups.is_empty() || self.following.is_some())
                        && self.expected_ms.is_some_and(|end| {
                            self.position().as_millis() + 1_000 < u128::from(end)
                        }) =>
                {
                    ProviderError::Truncated
                }
                Ok(None) => {
                    self.stream = None;
                    self.standby = None;
                    self.following = None;
                    return Ok(None);
                }
                Err(error) => error,
            };
            self.stream = None;
            self.failed_attempts.push(AttemptFailure {
                source: self.source.clone(),
                error: failure.clone(),
            });
            self.recovery = Some((failure, Instant::now()));
            self.recover().await?
        } else if self.recovery.is_some() {
            self.recover().await?
        } else {
            return Ok(None);
        };
        self.deliver(chunk)
    }

    fn deliver(&mut self, chunk: PcmChunk) -> Result<Option<PcmChunk>, ProviderError> {
        #[cfg(feature = "engine")]
        let chunk = match self.processing.as_mut() {
            Some(processing) => processing.process(chunk),
            None => chunk,
        };
        self.cursor.frame += (chunk.samples.len() / self.cursor.channels as usize) as u64;
        if let Some(standby) = &self.standby {
            standby.goal.send_replace((self.cursor.frame, false));
        }
        Ok(Some(chunk))
    }

    fn collect_ready(&mut self) {
        let Some(following) = &mut self.following else {
            return;
        };
        let pending = following.search.poll_ready();
        let hit = &following.search.hits()[following.row];
        if hit.sources.len() > following.known {
            let current = self.backups.front().map(|c| c.source.clone());
            self.backups
                .extend(following.sdk.ranked(&hit.sources[following.known..]));
            following.known = hit.sources.len();
            self.expected_ms = hit.duration_ms;
            self.backups.make_contiguous().sort_by_key(|c| c.rank);
            if self.backups.front().map(|c| &c.source) != current.as_ref() {
                self.standby = None;
            }
        }
        if !pending {
            self.following = None;
        }
        if self.keep_warm && self.standby.is_none() {
            self.enable_standby();
        }
    }

    async fn recover(&mut self) -> Result<PcmChunk, ProviderError> {
        let mut group = String::new();
        let mut began = Instant::now();
        loop {
            let Some(candidate) = self.backups.front() else {
                let Some(following) = self.following.as_mut() else {
                    break;
                };
                following.search.advance().await;
                self.collect_ready();
                continue;
            };
            if group != candidate.source.provider {
                group.clone_from(&candidate.source.provider);
                began = Instant::now();
            }
            let budget = candidate.timeout.saturating_sub(began.elapsed());
            if budget.is_zero() {
                self.backups.pop_front();
                self.standby = None;
                continue;
            }
            let result = timeout(budget, async {
                if let Some(standby) = &mut self.standby {
                    match standby.promote(self.cursor.frame).await {
                        Ok(ready) => return Ok(ready),
                        Err(ProviderError::RetryAfter(d)) => {
                            return Err(ProviderError::RetryAfter(d))
                        }
                        Err(_) => self.standby = None,
                    }
                }
                self.cursor.resume(candidate).await
            })
            .await
            .unwrap_or(Err(ProviderError::Timeout));
            self.standby = None;
            let candidate = self.backups.pop_front().unwrap();
            match result {
                Ok((stream, block)) => {
                    let (cause, detected) = self.recovery.take().unwrap();
                    self.switches.push(SourceSwitch {
                        from: self.source.clone(),
                        to: candidate.source.clone(),
                        frame: self.cursor.frame,
                        cause,
                        recovery_time: detected.elapsed(),
                    });
                    self.source = candidate.source;
                    self.read_timeout = candidate.timeout;
                    self.stream = Some(stream);
                    if self.keep_warm {
                        self.enable_standby();
                    }
                    return Ok(block);
                }
                Err(error) => self.failed_attempts.push(AttemptFailure {
                    source: candidate.source,
                    error,
                }),
            }
        }
        Err(self.recovery.take().unwrap().0)
    }
}

impl Framework {
    fn ranked<'a>(&'a self, sources: &'a [Source]) -> impl Iterator<Item = Candidate> + 'a {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.provider.capabilities() == Capabilities::FullPlayback)
            .flat_map(move |(rank, entry)| {
                sources
                    .iter()
                    .filter(move |s| s.provider == entry.id)
                    .map(move |s| Candidate {
                        source: s.clone(),
                        provider: entry.provider.clone(),
                        timeout: entry.config.start_timeout,
                        rank,
                    })
            })
    }

    /// Begin on an early hit and retain the unfinished search for mid-song
    /// recovery. Only later sources matching this row can become backups.
    pub async fn start_following(
        &self,
        search: Search,
        row: usize,
    ) -> Result<Playback, StartError> {
        self.follow(search, row, StartMode::Ranked)
            .await
            .map(Resolved::pcm)
    }

    pub(crate) async fn follow(
        &self,
        mut search: impl Results + 'static,
        row: usize,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
        let mut result = self.start_from_results(&mut search, row, mode).await?;
        match &mut result {
            Resolved::Pcm(play) => {
                let known = search.hits()[row].sources.len();
                play.following = Some(Box::new(Following {
                    sdk: self.clone(),
                    search: Box::new(search),
                    row,
                    known,
                }));
                play.collect_ready();
            }
            #[cfg(feature = "engine")]
            Resolved::Embed(..) => {}
        }
        Ok(result)
    }

    /// Open only the selected source, including explicit previews. No fallback.
    pub async fn start_exact(&self, source: &Source) -> Result<Playback, StartError> {
        self.start_candidates(
            std::slice::from_ref(source),
            None,
            Instant::now(),
            Vec::new(),
            StartMode::Exact,
        )
        .await
        .map(Resolved::pcm)
    }

    /// Try known sources in configured priority order until one produces audio.
    /// Candidates from the same provider share its startup budget.
    pub async fn start(&self, hit: &Hit) -> Result<Playback, StartError> {
        self.resolve(hit, StartMode::Ranked)
            .await
            .map(Resolved::pcm)
    }

    pub(crate) async fn resolve(
        &self,
        hit: &Hit,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
        self.start_candidates(
            &hit.sources,
            hit.duration_ms,
            Instant::now(),
            Vec::new(),
            mode,
        )
        .await
    }

    /// Start immediately, then consume further search completions only if all
    /// known sources fail. Only new IDs on the original row are eligible.
    /// Other rows remain accessible through [`Search::hits`]. During recovery
    /// this consumes events, including any search errors, up to success or EOF.
    pub async fn start_from_search(
        &self,
        search: &mut Search,
        row: usize,
    ) -> Result<Playback, StartError> {
        self.start_from_results(search, row, StartMode::Ranked)
            .await
            .map(Resolved::pcm)
    }

    async fn start_from_results(
        &self,
        search: &mut impl Results,
        row: usize,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
        let started = Instant::now();
        let mut attempts = Vec::new();
        let mut tried = 0;
        loop {
            let Some(hit) = search.hits().get(row) else {
                return Err(StartError { attempts });
            };
            if hit.sources.len() > tried {
                let new = &hit.sources[tried..];
                tried = hit.sources.len();
                match self
                    .start_candidates(new, hit.duration_ms, started, attempts, mode)
                    .await
                {
                    Ok(playback) => return Ok(playback),
                    Err(failure) => attempts = failure.attempts,
                }
            }
            if !search.advance().await {
                return Err(StartError { attempts });
            }
        }
    }

    async fn start_candidates(
        &self,
        sources: &[Source],
        expected_ms: Option<u64>,
        started: Instant,
        mut attempts: Vec<AttemptFailure>,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
        for entry in &self.entries {
            match entry.provider.capabilities() {
                Capabilities::MetadataOnly => continue,
                Capabilities::Preview if mode != StartMode::Exact => continue,
                _ => {}
            }
            let provider_started = Instant::now();
            for source in sources.iter().filter(|s| s.provider == entry.id) {
                let remaining = entry
                    .config
                    .start_timeout
                    .saturating_sub(provider_started.elapsed());
                if remaining.is_zero() {
                    break;
                }
                let prime = mode.prime(entry.provider.as_ref(), source, started);
                match timeout(remaining, prime)
                    .await
                    .unwrap_or(Err(ProviderError::Timeout))
                {
                    #[cfg(feature = "engine")]
                    Ok(Resolved::Embed(widget, source)) => {
                        return Ok(Resolved::Embed(widget, source))
                    }
                    Ok(Resolved::Pcm((stream, opened_after, first))) => {
                        let backups = self
                            .ranked(sources)
                            .skip_while(|c| c.source != *source)
                            .skip(1)
                            .collect();
                        return Ok(Resolved::Pcm(Playback {
                            source: source.clone(),
                            opened_after,
                            failed_attempts: attempts,
                            cursor: Cursor {
                                frame: 0,
                                rate: first.sample_rate_hz,
                                channels: first.channels,
                            },
                            #[cfg(feature = "engine")]
                            processing: None,
                            expected_ms,
                            read_timeout: entry.config.start_timeout,
                            backups,
                            keep_warm: false,
                            standby: None,
                            following: None,
                            recovery: None,
                            switches: Vec::new(),
                            first: Some(first),
                            stream: Some(stream),
                        }));
                    }
                    Err(error) => attempts.push(AttemptFailure {
                        source: source.clone(),
                        error,
                    }),
                }
            }
        }
        Err(StartError { attempts })
    }
}
