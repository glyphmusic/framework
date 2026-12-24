use super::{Embed, PlayerError, PlayerState, QueueItem, Repeat, SearchUpdates, Status};
use crate::{
    engine::{Decoded, Processing, SPECTRUM_BANDS},
    playback::{Resolved, StartMode},
    AudioStream, Framework, PcmChunk, ProviderError, Source,
};
use rodio::{mixer::Mixer, ChannelCount, DeviceSinkBuilder, MixerDeviceSink, SampleRate};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{interval, sleep_until, Instant, Interval, MissedTickBehavior},
};

/// Open lazily so search, queue editing and startup also work without speakers.
#[derive(Default)]
pub(super) struct Device {
    sink: Option<MixerDeviceSink>,
    errors: Option<mpsc::UnboundedReceiver<String>>,
    #[cfg(test)]
    pub(super) mixer: Option<Mixer>,
}

impl Device {
    pub(super) fn release(&mut self) {
        self.sink = None;
        self.errors = None;
    }

    fn mixer(&mut self) -> Result<&Mixer, PlayerError> {
        #[cfg(test)]
        if let Some(mixer) = &self.mixer {
            return Ok(mixer);
        }
        if self.sink.is_none() {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut sink = DeviceSinkBuilder::from_default_device()
                .and_then(|builder| {
                    builder
                        .with_error_callback(move |error| {
                            let _ = tx.send(error.to_string());
                        })
                        .open_sink_or_fallback()
                })
                .map_err(|error| PlayerError::Output(error.to_string()))?;
            sink.log_on_drop(false);
            self.sink = Some(sink);
            self.errors = Some(rx);
        }
        Ok(self.sink.as_ref().unwrap().mixer())
    }

    fn check(&mut self) -> Result<(), PlayerError> {
        if let Some(error) = self.errors.as_mut().and_then(|rx| rx.try_recv().ok()) {
            self.release();
            return Err(PlayerError::Output(error));
        }
        Ok(())
    }
}

#[derive(Default)]
struct Visual {
    source: Option<Source>,
    bands: [f32; SPECTRUM_BANDS],
}

struct Packet {
    chunk: PcmChunk,
    visual: Visual,
    duration: Option<Duration>,
}

#[derive(Default)]
struct Progress {
    frames: AtomicU64,
    visual: Mutex<Visual>,
    fade_in_frames: AtomicU64,
    fade_to: OnceLock<Arc<Progress>>,
}

impl Progress {
    // Both sides use the incoming media clock. A pause or underrun freezes
    // the ramp, and different sample rates still share the same transition.
    fn gain(&self) -> f32 {
        let length = self.fade_in_frames.load(Ordering::Relaxed);
        if length == 0 {
            return 1.0;
        }
        let fraction = self.frames.load(Ordering::Relaxed).min(length) as f32 / length as f32;
        fraction * fraction * (3.0 - 2.0 * fraction)
    }
}

/// One continuous source lets the mixer resample across decoder block boundaries.
/// Underflow inserts whole silent frames without advancing the media clock.
struct Signal {
    rx: mpsc::Receiver<Packet>,
    samples: std::vec::IntoIter<i16>,
    rate: SampleRate,
    channels: ChannelCount,
    silence: u16,
    gain: f32,
    progress: Arc<Progress>,
}

impl rodio::Source for Signal {
    fn current_span_len(&self) -> Option<usize> {
        None
    }
    fn channels(&self) -> ChannelCount {
        self.channels
    }
    fn sample_rate(&self) -> SampleRate {
        self.rate
    }
    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

impl Iterator for Signal {
    type Item = rodio::Sample;

    fn next(&mut self) -> Option<Self::Item> {
        if self.silence > 0 {
            self.silence -= 1;
            return Some(0.0);
        }
        if self.samples.len() == 0 {
            match self.rx.try_recv() {
                Ok(packet) => {
                    // The audio callback must never wait for the UI.
                    if let Ok(mut visual) = self.progress.visual.try_lock() {
                        *visual = packet.visual;
                    }
                    self.samples = packet.chunk.samples.into_iter();
                }
                Err(mpsc::error::TryRecvError::Empty) => {
                    self.silence = self.channels.get() - 1;
                    return Some(0.0);
                }
                Err(mpsc::error::TryRecvError::Disconnected) => return None,
            }
        }
        if self
            .samples
            .len()
            .is_multiple_of(self.channels.get() as usize)
        {
            self.gain = self.progress.gain();
            if let Some(next) = self.progress.fade_to.get() {
                self.gain *= 1.0 - next.gain();
            }
        }
        let sample = self.samples.next()?;
        if self
            .samples
            .len()
            .is_multiple_of(self.channels.get() as usize)
        {
            self.progress.frames.fetch_add(1, Ordering::Relaxed);
        }
        Some(rodio::Sample::from(sample) * self.gain / 32768.0)
    }
}

/// Each selection owns a distinct decoder and output queue. Replacing it drops
/// the receiver and aborts even a pending provider open or stalled stream read.
pub(super) struct Session {
    job: JoinHandle<Result<Update, PlayerError>>,
    pending: Option<(mpsc::Receiver<Packet>, rodio::queue::SourcesQueueOutput)>,
    player: rodio::Player,
    progress: Arc<Progress>,
    offset: Duration,
    rate: u32,
    tick: Interval,
    drain_until: Option<Instant>,
    fade_in: Duration,
}

pub(super) enum Update {
    Progress,
    Ended,
    Embed(Embed, Option<Source>),
}

impl Drop for Session {
    fn drop(&mut self) {
        self.job.abort();
    }
}

impl Session {
    pub(super) fn start(
        sdk: Framework,
        item: QueueItem,
        offset: Duration,
        results: SearchUpdates,
    ) -> Self {
        // Blocks can be as short as 21 ms. Ride out scheduling hiccups.
        let (tx, rx) = mpsc::channel(16);
        let (player, output) = rodio::Player::new();
        let mut tick = interval(Duration::from_millis(40));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        Self {
            job: tokio::spawn(decode(sdk, item, offset, results, tx)),
            pending: Some((rx, output)),
            player,
            progress: Arc::default(),
            offset,
            rate: 0,
            tick,
            drain_until: None,
            fade_in: Duration::ZERO,
        }
    }

    /// False once opening has failed, so that a retry opens the track again.
    pub(super) fn is_usable(&self) -> bool {
        !self.job.is_finished() || self.ready_for_overlap()
    }

    pub(super) fn ready_for_overlap(&self) -> bool {
        self.pending.as_ref().is_some_and(|(rx, _)| !rx.is_empty())
    }

    pub(super) fn overlap(&self, incoming: &mut Self, duration: Duration) {
        incoming.fade_in = duration;
        // Until activation establishes the sample rate, keep the old song at full gain.
        incoming
            .progress
            .fade_in_frames
            .store(u64::MAX, Ordering::Relaxed);
        let _ = self.progress.fade_to.set(incoming.progress.clone());
    }

    pub(super) fn faded_in(&self) -> bool {
        self.progress.frames.load(Ordering::Relaxed)
            >= self.progress.fade_in_frames.load(Ordering::Relaxed)
    }

    pub(super) fn set_paused(&self, paused: bool) -> Status {
        if paused {
            self.player.pause();
            Status::Paused
        } else {
            self.player.play();
            if self.pending.is_some() {
                Status::Loading
            } else {
                Status::Playing
            }
        }
    }

    pub(super) fn set_volume(&self, volume: f32) {
        self.player.set_volume(volume);
    }

    /// Only advance once the mixer has consumed the last buffered block.
    pub(super) async fn update(
        &mut self,
        device: &mut Device,
        state: &mut PlayerState,
    ) -> Result<Update, PlayerError> {
        if let Some((rx, _)) = &mut self.pending {
            if let Some(first) = rx.recv().await {
                let (rx, output) = self.pending.take().unwrap();
                let chunk = first.chunk;
                self.rate = chunk.sample_rate_hz;
                state.duration = first.duration.or(state.duration);
                let fade = state
                    .duration
                    .map_or(self.fade_in, |d| self.fade_in.min(d / 2));
                self.progress.fade_in_frames.store(
                    (fade.as_secs_f64() * f64::from(self.rate)).round() as u64,
                    Ordering::Relaxed,
                );
                state.source = first.visual.source.clone();
                *self.progress.visual.lock().unwrap() = first.visual;
                let signal = Signal {
                    rx,
                    samples: chunk.samples.into_iter(),
                    rate: SampleRate::new(self.rate).unwrap(),
                    channels: ChannelCount::new(chunk.channels).unwrap(),
                    silence: 0,
                    gain: 1.0,
                    progress: self.progress.clone(),
                };
                self.set_volume(state.volume);
                state.status = self.set_paused(state.status == Status::Paused);
                self.player.append(signal);
                device.mixer()?.add(output);
                return Ok(Update::Progress);
            }
        } else {
            loop {
                self.tick.tick().await;
                device.check()?;
                let ended = self.player.empty();
                let frames = self.progress.frames.load(Ordering::Relaxed);
                let position = self.offset.saturating_add(Duration::from_secs_f64(
                    frames as f64 / f64::from(self.rate),
                ));
                // Do not wake subscribers on every tick while paused or stalled.
                if !ended && state.position == position {
                    continue;
                }
                state.position = position;
                if state.status != Status::Paused {
                    let visual = self.progress.visual.lock().unwrap();
                    state.source.clone_from(&visual.source);
                    state.spectrum = visual.bands;
                }
                if ended {
                    // The last callback can still be queued at the OS when
                    // the mixer runs dry. Keep the final sink alive briefly.
                    if device.sink.is_some()
                        && state.repeat == Repeat::Off
                        && state.index == state.queue.len().checked_sub(1)
                    {
                        let deadline = self
                            .drain_until
                            .get_or_insert_with(|| Instant::now() + Duration::from_millis(150));
                        sleep_until(*deadline).await;
                    }
                    break;
                }
                return Ok(Update::Progress);
            }
        }
        (&mut self.job)
            .await
            .map_err(|_| ProviderError::TaskFailed)?
    }
}

async fn decode(
    sdk: Framework,
    item: QueueItem,
    offset: Duration,
    results: SearchUpdates,
    tx: mpsc::Sender<Packet>,
) -> Result<Update, PlayerError> {
    match item {
        QueueItem::Embed(widget) => return Ok(Update::Embed(widget.validated()?, None)),
        QueueItem::File(path) => {
            let (mut decoder, duration) = Decoded::file(path, offset).await?;
            let mut processing = None;
            while let Some(chunk) = decoder.next_chunk().await? {
                let processing = processing
                    .get_or_insert_with(|| Processing::new(chunk.sample_rate_hz, chunk.channels));
                let packet = Packet {
                    chunk: processing.process(chunk),
                    visual: Visual {
                        source: None,
                        bands: processing.bands,
                    },
                    duration,
                };
                if tx.send(packet).await.is_err() {
                    break;
                }
            }
            if processing.is_none() && offset.is_zero() {
                return Err(ProviderError::InvalidAudio.into());
            }
        }
        QueueItem::Track(hit) => {
            let row = results.latest.hits.iter().position(|row| {
                !hit.sources.is_empty()
                    && row.sources.starts_with(&hit.sources)
                    && row.artist == hit.artist
                    && row.title == hit.title
            });
            let resolved = match row {
                Some(row) => sdk.follow(results, row, StartMode::Managed(offset)).await?,
                None => sdk.resolve(&hit, StartMode::Managed(offset)).await?,
            };
            let mut playback = match resolved {
                Resolved::Pcm(playback) => playback,
                Resolved::Embed(widget, source) => return Ok(Update::Embed(widget, Some(source))),
            };
            let mut seeking = !offset.is_zero();
            playback.enable_processing();
            while let Some(mut chunk) = playback.next_chunk().await? {
                if seeking {
                    let target =
                        (offset.as_secs_f64() * f64::from(chunk.sample_rate_hz)).round() as u64;
                    if playback.position_frames() <= target {
                        tokio::task::consume_budget().await;
                        continue;
                    }
                    seeking = false;
                    let remaining = (playback.position_frames() - target) as usize;
                    let drop_samples = chunk
                        .samples
                        .len()
                        .saturating_sub(remaining.saturating_mul(chunk.channels as usize));
                    chunk.samples.drain(..drop_samples);
                }
                let packet = Packet {
                    chunk,
                    visual: Visual {
                        source: Some(playback.source.clone()),
                        bands: playback.spectrum(),
                    },
                    duration: None,
                };
                if tx.send(packet).await.is_err() {
                    break;
                }
            }
        }
    }
    Ok(Update::Ended)
}
