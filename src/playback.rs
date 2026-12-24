use crate::{
    async_trait, Capabilities, Entry, Framework, Hit, Provider, ProviderError, Search, Source,
};
use std::{collections::VecDeque, sync::Arc, time::Duration};
use thiserror::Error;
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio::time::{timeout, Instant};

/// Head start of the preferred provider before the next one starts alongside.
const HEDGE_AFTER: Duration = Duration::from_millis(2_500);
/// Reopening the only source is the last resort, not a loop.
const MAX_RECONNECTS: usize = 5;
/// Catalog durations are rounded or wrong by a few seconds. A lone source
/// ending within this margin of the expected end has simply finished.
const LONE_EOF_MARGIN_MS: u128 = 5_000;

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

    /// Optional exact seek by time on a newly opened stream. Return the
    /// zero-based frame at which the next read starts. None must leave the
    /// stream at zero.
    async fn seek_to(&mut self, _position: Duration) -> Result<Option<u64>, ProviderError> {
        Ok(None)
    }
}

/// Where a decoder starts, resolved once it knows the sample rate.
#[cfg(any(feature = "engine", feature = "online"))]
#[derive(Clone, Copy)]
pub(crate) enum Target {
    Frame(u64),
    Time(Duration),
}

#[cfg(any(feature = "engine", feature = "online"))]
impl Target {
    pub(crate) fn frame(self, rate: u32) -> u64 {
        match self {
            Self::Frame(frame) => frame,
            Self::Time(time) => (time.as_secs_f64() * f64::from(rate)).round() as u64,
        }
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
    /// Start at this position where the source can seek, else at zero.
    #[cfg(feature = "engine")]
    Managed(Duration),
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

pub(crate) struct Primed {
    stream: Box<dyn AudioStream>,
    opened: Duration,
    first: PcmChunk,
    frame: u64,
}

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
        if let Self::Managed(offset) = self {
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
                    if !offset.is_zero() {
                        let stream = item.clone().decode()?;
                        match first_block(stream, started, offset).await {
                            Err(ProviderError::Truncated) => {}
                            result => return result,
                        }
                    }
                    return first_block(item.decode()?, started, Duration::ZERO).await;
                }
                Err(ProviderError::Unavailable) => {}
                Err(error) => return Err(error),
            }
            if !offset.is_zero() {
                match first_block(provider.open(id).await?, started, offset).await {
                    Err(ProviderError::Truncated) => {}
                    result => return result,
                }
            }
        }
        first_block(provider.open(id).await?, started, Duration::ZERO).await
    }
}

/// Try one provider's IDs in order under its shared startup budget.
async fn try_group(
    group: Vec<Candidate>,
    started: Instant,
    mode: StartMode,
) -> (Vec<AttemptFailure>, Option<(Candidate, Resolved<Primed>)>) {
    let began = Instant::now();
    let mut attempts = Vec::new();
    for candidate in group {
        let remaining = candidate.timeout.saturating_sub(began.elapsed());
        if remaining.is_zero() {
            break;
        }
        let prime = mode.prime(candidate.provider.as_ref(), &candidate.source, started);
        match timeout(remaining, prime)
            .await
            .unwrap_or(Err(ProviderError::Timeout))
        {
            Ok(primed) => return (attempts, Some((candidate, primed))),
            Err(error) => {
                candidate.provider.stream_failed(&candidate.source.track_id);
                attempts.push(AttemptFailure {
                    source: candidate.source,
                    error,
                });
            }
        }
    }
    (attempts, None)
}

async fn first_block(
    mut stream: Box<dyn AudioStream>,
    started: Instant,
    offset: Duration,
) -> Result<Resolved<Primed>, ProviderError> {
    let opened = started.elapsed();
    let frame = if offset.is_zero() {
        None
    } else {
        stream.seek_to(offset).await?
    };
    let first = stream
        .next_chunk()
        .await?
        .ok_or(match frame {
            // The position lies behind the real end of the recording.
            Some(_) => ProviderError::Truncated,
            None => ProviderError::InvalidAudio,
        })?
        .validate()?;
    Ok(Resolved::Pcm(Primed {
        stream,
        opened,
        first,
        frame: frame.unwrap_or(0),
    }))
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
    recovery: Option<Recovery>,
    active: Candidate,
    reconnects: usize,
    /// Frame of the last reconnect. Another one needs progress since then.
    reconnected_at: Option<u64>,
}

struct Recovery {
    cause: ProviderError,
    detected: Instant,
    /// The stream ended without an error and there was no other source. If
    /// reopening it finds no more audio, this was the regular end.
    lone_eof: bool,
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
            let lone = self.backups.is_empty() && self.following.is_none();
            let margin = if lone { LONE_EOF_MARGIN_MS } else { 1_000 };
            let mut lone_eof = false;
            let failure = match result {
                Ok(Some(chunk)) => return self.deliver(chunk),
                Ok(None)
                    if (!lone || self.can_reconnect())
                        && self.expected_ms.is_some_and(|end| {
                            self.position().as_millis() + margin < u128::from(end)
                        }) =>
                {
                    lone_eof = lone;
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
            self.active
                .provider
                .stream_failed(&self.active.source.track_id);
            self.recovery = Some(Recovery {
                cause: failure,
                detected: Instant::now(),
                lone_eof,
            });
            match self.recover().await? {
                Some(chunk) => chunk,
                None => return Ok(None),
            }
        } else if self.recovery.is_some() {
            match self.recover().await? {
                Some(chunk) => chunk,
                None => return Ok(None),
            }
        } else {
            return Ok(None);
        };
        self.deliver(chunk)
    }

    fn can_reconnect(&self) -> bool {
        self.reconnects < MAX_RECONNECTS && self.reconnected_at != Some(self.cursor.frame)
    }

    fn switch_to(&mut self, candidate: Candidate, stream: Box<dyn AudioStream>) {
        let recovery = self.recovery.take().unwrap();
        self.switches.push(SourceSwitch {
            from: self.source.clone(),
            to: candidate.source.clone(),
            frame: self.cursor.frame,
            cause: recovery.cause,
            recovery_time: recovery.detected.elapsed(),
        });
        self.source = candidate.source.clone();
        self.read_timeout = candidate.timeout;
        self.active = candidate;
        self.stream = Some(stream);
        if self.keep_warm {
            self.enable_standby();
        }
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

    /// None is the regular end of a recording shorter than its metadata.
    async fn recover(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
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
                    self.switch_to(candidate, stream);
                    return Ok(Some(block));
                }
                Err(error) => {
                    candidate.provider.stream_failed(&candidate.source.track_id);
                    self.failed_attempts.push(AttemptFailure {
                        source: candidate.source,
                        error,
                    });
                }
            }
        }
        // Nothing else has this recording. A dropped connection or an expired
        // link is often fixed by opening the same source again.
        if self.can_reconnect() {
            let candidate = self.active.clone();
            let result = timeout(candidate.timeout, self.cursor.resume(&candidate))
                .await
                .unwrap_or(Err(ProviderError::Timeout));
            self.reconnects += 1;
            self.reconnected_at = Some(self.cursor.frame);
            match result {
                Ok((stream, block)) => {
                    self.switch_to(candidate, stream);
                    return Ok(Some(block));
                }
                Err(error) => self.failed_attempts.push(AttemptFailure {
                    source: candidate.source,
                    error,
                }),
            }
        }
        let recovery = self.recovery.take().unwrap();
        if recovery.lone_eof {
            return Ok(None);
        }
        Err(recovery.cause)
    }
}

impl Framework {
    fn ranked<'a>(&'a self, sources: &'a [Source]) -> impl Iterator<Item = Candidate> + 'a {
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| entry.provider.capabilities() == Capabilities::FullPlayback)
            .flat_map(move |(rank, entry)| entry.candidates(rank, sources))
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
        let started = Instant::now();
        match self
            .start_candidates(&hit.sources, hit.duration_ms, started, Vec::new(), mode)
            .await
        {
            Err(failure) => self.rescue(hit, started, failure.attempts, mode).await,
            started => started,
        }
    }

    /// Every known source failed. Ask the fallback providers for the same
    /// recording, then let the managed player show an official widget.
    async fn rescue(
        &self,
        hit: &Hit,
        started: Instant,
        mut attempts: Vec<AttemptFailure>,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
        let mut search = self.find_elsewhere(hit);
        match self
            .try_results(&mut search, 0, started, attempts, mode)
            .await
        {
            Err(failure) => attempts = failure.attempts,
            started => return started,
        }
        #[cfg(feature = "engine")]
        if matches!(mode, StartMode::Managed(_)) {
            let found = search.hits().first().map_or(&[][..], |row| &row.sources);
            for candidate in self.ranked(&hit.sources).chain(self.ranked(found)) {
                let widget = candidate
                    .provider
                    .embed(&candidate.source.track_id)
                    .and_then(|e| e.with_metadata(&hit.title, &hit.artist).validated().ok());
                if let Some(widget) = widget {
                    return Ok(Resolved::Embed(widget, candidate.source));
                }
            }
        }
        Err(StartError { attempts })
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
        let failure = match self
            .try_results(search, row, started, Vec::new(), mode)
            .await
        {
            Err(failure) => failure,
            started => return started,
        };
        match search.hits().get(row).cloned() {
            Some(hit) => self.rescue(&hit, started, failure.attempts, mode).await,
            None => Err(failure),
        }
    }

    /// Start as soon as a source is known. Wait for more only if it fails.
    async fn try_results(
        &self,
        search: &mut impl Results,
        row: usize,
        started: Instant,
        mut attempts: Vec<AttemptFailure>,
        mode: StartMode,
    ) -> Result<Resolved<Playback>, StartError> {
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
        let mut groups: VecDeque<Vec<Candidate>> = self
            .entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| match entry.provider.capabilities() {
                Capabilities::MetadataOnly => false,
                Capabilities::Preview => mode == StartMode::Exact,
                Capabilities::FullPlayback => true,
            })
            .map(|(rank, entry)| entry.candidates(rank, sources).collect::<Vec<_>>())
            .filter(|group| !group.is_empty())
            .collect();
        let mut running = JoinSet::new();
        let mut launch = true;
        loop {
            if std::mem::take(&mut launch) {
                if let Some(group) = groups.pop_front() {
                    running.spawn(try_group(group, started, mode));
                }
            }
            // A slow provider keeps its full budget while the next one starts
            // alongside. The first to deliver audio wins.
            let done = if groups.is_empty() {
                running.join_next().await
            } else {
                match timeout(HEDGE_AFTER, running.join_next()).await {
                    Ok(done) => done,
                    Err(_) => {
                        launch = true;
                        continue;
                    }
                }
            };
            let (failed, winner) = match done {
                Some(Ok(result)) => result,
                // A panicking adapter must not take the others down.
                Some(Err(_)) => (Vec::new(), None),
                None if groups.is_empty() => return Err(StartError { attempts }),
                None => (Vec::new(), None),
            };
            attempts.extend(failed);
            launch = true;
            let Some((active, primed)) = winner else {
                continue;
            };
            let primed = match primed {
                Resolved::Pcm(primed) => primed,
                #[cfg(feature = "engine")]
                Resolved::Embed(widget, source) => return Ok(Resolved::Embed(widget, source)),
            };
            // Includes a preferred source that was still starting.
            let backups = self
                .ranked(sources)
                .filter(|c| c.source != active.source)
                .filter(|c| attempts.iter().all(|a| a.source != c.source))
                .collect();
            return Ok(Resolved::Pcm(Playback {
                source: active.source.clone(),
                opened_after: primed.opened,
                failed_attempts: attempts,
                cursor: Cursor {
                    frame: primed.frame,
                    rate: primed.first.sample_rate_hz,
                    channels: primed.first.channels,
                },
                #[cfg(feature = "engine")]
                processing: None,
                expected_ms,
                read_timeout: active.timeout,
                backups,
                keep_warm: false,
                standby: None,
                following: None,
                recovery: None,
                switches: Vec::new(),
                first: Some(primed.first),
                stream: Some(primed.stream),
                active,
                reconnects: 0,
                reconnected_at: None,
            }));
        }
    }
}

impl Entry {
    fn candidates<'a>(
        &'a self,
        rank: usize,
        sources: &'a [Source],
    ) -> impl Iterator<Item = Candidate> + 'a {
        sources
            .iter()
            .filter(|s| s.provider == self.id)
            .map(move |s| Candidate {
                source: s.clone(),
                provider: self.provider.clone(),
                timeout: self.config.start_timeout,
                rank,
            })
    }
}
