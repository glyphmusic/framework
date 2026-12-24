//! HTTP audio with byte-range seeks and resumed downloads, bounded on both
//! sides of the blocking codec. Dropping playback closes the PCM queue and
//! stops HTTP even while a read is pending.
use super::{transport, Backoff};
use crate::{async_trait, playback::Target, AudioStream, PcmChunk, ProviderError};
use reqwest::{
    header::{ACCEPT_ENCODING, ACCEPT_RANGES, CONTENT_RANGE, RANGE, USER_AGENT},
    Client, Response, StatusCode, Url,
};
use std::{
    io::{self, Cursor, Read, Seek, SeekFrom},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use symphonia::core::{
    audio::{SampleBuffer, SignalSpec},
    codecs::Decoder,
    errors::Error,
    formats::{FormatReader, SeekMode, SeekTo},
    io::{MediaSource, MediaSourceStream},
    units::TimeBase,
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    task::JoinHandle,
};

/// Pauses before a dropped download continues where it stopped.
const RESUME_AFTER_MS: [u64; 4] = [100, 400, 1_000, 2_000];
/// Reading ahead beats a new request over short distances.
const SKIP_BYTES: u64 = 512 * 1024;
/// Decode a little before a seek target so that overlapping codecs settle.
const PREROLL_FRAMES: u64 = 4_096;
const MAX_BAD_PACKETS: usize = 50;

/// One media file, requested again for seeks and after dropped connections.
pub(super) struct Remote {
    pub client: Client,
    pub url: Url,
    pub agent: Option<&'static str>,
    /// Ask for blocks of this size instead of the remaining file.
    pub window: Option<u64>,
    pub limit: &'static Backoff,
}

impl Remote {
    pub(super) async fn request(&self, start: u64) -> Result<Response, ProviderError> {
        let mut request = self
            .client
            .get(self.url.clone())
            .header(ACCEPT_ENCODING, "identity");
        if let Some(agent) = self.agent {
            request = request.header(USER_AGENT, agent);
        }
        if let Some(window) = self.window {
            request = request.header(RANGE, format!("bytes={start}-{}", start + window - 1));
        } else if start > 0 {
            request = request.header(RANGE, format!("bytes={start}-"));
        }
        self.limit.send(request).await
    }
}

/// `bytes 0-99/1234` as start and total.
fn content_range(response: &Response) -> Option<(u64, u64)> {
    let value = response.headers().get(CONTENT_RANGE)?.to_str().ok()?;
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    Some((range.split_once('-')?.0.parse().ok()?, total.parse().ok()?))
}

/// Incremented by each seek. Bytes of an earlier turn are discarded.
type Goal = (u64, u64);

struct Download {
    remote: Remote,
    response: Option<Response>,
    total: Option<u64>,
    ranged: bool,
    at: u64,
}

impl Download {
    /// The next bytes, or None at the end of the file.
    async fn step(&mut self) -> Result<Option<Vec<u8>>, ProviderError> {
        let mut requested = false;
        loop {
            if self.total.is_some_and(|total| self.at >= total) {
                return Ok(None);
            }
            if self.response.is_none() {
                let response = self.remote.request(self.at).await?;
                let continues = response.status() == StatusCode::PARTIAL_CONTENT
                    && content_range(&response)
                        .is_some_and(|(at, total)| at == self.at && Some(total) == self.total);
                // A server that ignores the range starts over at byte zero.
                if !continues && self.at > 0 {
                    return Err(ProviderError::Unavailable);
                }
                self.response = Some(response);
                requested = true;
            }
            match self.response.as_mut().unwrap().chunk().await {
                Ok(Some(bytes)) if bytes.is_empty() => {}
                Ok(Some(bytes)) => {
                    self.at += bytes.len() as u64;
                    return Ok(Some(bytes.to_vec()));
                }
                Ok(None) => {
                    self.response = None;
                    if self.total.is_none() {
                        return Ok(None);
                    }
                    if requested || self.remote.window.is_none() {
                        return Err(ProviderError::Truncated);
                    }
                }
                Err(error) => {
                    self.response = None;
                    return Err(transport(error));
                }
            }
        }
    }

    async fn run(
        mut self,
        chunks: mpsc::Sender<(u64, io::Result<Vec<u8>>)>,
        mut goal: watch::Receiver<Goal>,
    ) {
        let mut turn = 0;
        let mut failures = 0;
        let mut idle = false;
        loop {
            let step = async {
                if idle {
                    std::future::pending::<()>().await;
                }
                let slot = chunks.reserve().await.ok()?;
                Some((slot, self.step().await))
            };
            let (slot, result) = tokio::select! {
                biased;
                moved = goal.changed() => {
                    if moved.is_err() {
                        return;
                    }
                    (turn, self.at) = *goal.borrow_and_update();
                    self.response = None;
                    failures = 0;
                    idle = false;
                    continue;
                }
                next = step => match next {
                    Some(next) => next,
                    None => return,
                }
            };
            match result {
                Ok(bytes) => {
                    failures = 0;
                    // An empty block marks the end. A seek may still follow.
                    idle = bytes.is_none();
                    slot.send((turn, Ok(bytes.unwrap_or_default())));
                }
                Err(error) => {
                    let gone = matches!(
                        error,
                        ProviderError::Unavailable | ProviderError::RetryAfter(_)
                    );
                    let pause = RESUME_AFTER_MS.get(failures);
                    match pause {
                        Some(&ms) if !gone && self.ranged => {
                            drop(slot);
                            failures += 1;
                            tokio::select! {
                                _ = tokio::time::sleep(Duration::from_millis(ms)) => {}
                                _ = chunks.closed() => return,
                            }
                        }
                        _ => {
                            idle = true;
                            slot.send((turn, Err(io::Error::other(error))));
                        }
                    }
                }
            }
        }
    }
}

/// The decoder's blocking view of the download.
struct Body {
    chunks: mpsc::Receiver<(u64, io::Result<Vec<u8>>)>,
    goal: watch::Sender<Goal>,
    turn: u64,
    pos: u64,
    current: Cursor<Vec<u8>>,
    ended: bool,
    total: Option<u64>,
    ranged: bool,
    /// Off while probing, so that no reader scans the whole file up front.
    seekable: Arc<AtomicBool>,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !buf.is_empty() && self.current.position() as usize == self.current.get_ref().len() {
            if self.ended {
                return Ok(0);
            }
            match self.chunks.blocking_recv() {
                Some((turn, _)) if turn != self.turn => {}
                Some((_, part)) => {
                    let part = part?;
                    self.ended = part.is_empty();
                    self.current = Cursor::new(part);
                }
                None => return Err(io::Error::other("playback was dropped")),
            }
        }
        let n = self.current.read(buf)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for Body {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let target = match to {
            SeekFrom::Start(at) => Some(at),
            SeekFrom::Current(by) => self.pos.checked_add_signed(by),
            SeekFrom::End(by) => self.total.and_then(|end| end.checked_add_signed(by)),
        }
        .ok_or_else(|| io::Error::other("seek outside the stream"))?;
        let start = self.pos - self.current.position();
        if (start..=start + self.current.get_ref().len() as u64).contains(&target) {
            self.current.set_position(target - start);
        } else if target > self.pos && target - self.pos <= SKIP_BYTES {
            let gap = target - self.pos;
            io::copy(&mut self.by_ref().take(gap), &mut io::sink())?;
            return Ok(self.pos);
        } else if self.ranged {
            self.turn += 1;
            self.current = Cursor::default();
            self.ended = false;
            let _ = self.goal.send((self.turn, target));
        } else {
            return Err(io::Error::other("server does not support seeking"));
        }
        self.pos = target;
        Ok(target)
    }
}

impl MediaSource for Body {
    fn is_seekable(&self) -> bool {
        self.ranged && self.seekable.load(Ordering::Relaxed)
    }

    fn byte_len(&self) -> Option<u64> {
        self.total
    }
}

struct Stream {
    network: JoinHandle<()>,
    /// Taken by the first read or seek, which decides where decoding starts.
    ready: Option<(Body, mpsc::Sender<PcmChunk>)>,
    decoder: Option<JoinHandle<Result<(), ProviderError>>>,
    pcm: mpsc::Receiver<PcmChunk>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.network.abort();
    }
}

impl Stream {
    fn start(&mut self, target: Option<Target>) -> Option<oneshot::Receiver<u64>> {
        let (body, samples) = self.ready.take()?;
        let (tx, landed) = oneshot::channel();
        self.decoder = Some(tokio::task::spawn_blocking(move || {
            decode_packets(body, target, tx, samples)
                .map_err(|error| ProviderError::Other(format!("audio decoder: {error}")))
        }));
        Some(landed)
    }

    /// A dropped sender means that decoding starts at zero or has failed. The
    /// next read reports a failure.
    async fn begin(&mut self, target: Target) -> Option<u64> {
        self.start(Some(target))?.await.ok()
    }
}

#[async_trait]
impl AudioStream for Stream {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        self.start(None);
        if let Some(chunk) = self.pcm.recv().await {
            return Ok(Some(chunk));
        }
        if let Some(worker) = &mut self.decoder {
            let result = worker.await;
            self.decoder = None;
            result.map_err(|_| ProviderError::Other("decoder task failed".into()))??;
        }
        Ok(None)
    }

    async fn seek_to_frame(&mut self, frame: u64) -> Result<bool, ProviderError> {
        Ok(self.begin(Target::Frame(frame)).await.is_some())
    }

    async fn seek_to(&mut self, position: Duration) -> Result<Option<u64>, ProviderError> {
        Ok(self.begin(Target::Time(position)).await)
    }
}

/// `first` answers `remote.request(0)`.
pub(super) fn decode(remote: Remote, first: Response) -> Box<dyn AudioStream> {
    let partial = first.status() == StatusCode::PARTIAL_CONTENT;
    let total = if partial {
        content_range(&first).map(|(_, total)| total)
    } else {
        first.content_length()
    };
    let accepts = first.headers().get(ACCEPT_RANGES);
    let ranged = total.is_some() && (partial || accepts.is_some_and(|v| v == "bytes"));
    // Compressed audio, so this holds many seconds against network jitter.
    let (tx, chunks) = mpsc::channel(64);
    let (goal, moves) = watch::channel((0, 0));
    let (samples, pcm) = mpsc::channel(16);
    let network = tokio::spawn(
        Download {
            remote,
            response: Some(first),
            total,
            ranged,
            at: 0,
        }
        .run(tx, moves),
    );
    let body = Body {
        chunks,
        goal,
        turn: 0,
        pos: 0,
        current: Cursor::default(),
        ended: false,
        total,
        ranged,
        seekable: Arc::default(),
    };
    Box::new(Stream {
        network,
        ready: Some((body, samples)),
        decoder: None,
        pcm,
    })
}

struct Opened {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn Decoder>,
    track: u32,
    /// Known if the container counts time in samples.
    rate: Option<u32>,
}

fn probe(input: MediaSourceStream) -> Result<Opened, Error> {
    let format = symphonia::default::get_probe()
        .format(
            &Default::default(),
            input,
            &Default::default(),
            &Default::default(),
        )?
        .format;
    let track = format
        .default_track()
        .ok_or(Error::DecodeError("no audio track"))?;
    let params = &track.codec_params;
    let decoder = symphonia::default::get_codecs().make(params, &Default::default())?;
    let rate = params
        .sample_rate
        .filter(|&rate| rate > 0 && params.time_base == Some(TimeBase::new(1, rate)));
    Ok(Opened {
        track: track.id,
        rate,
        decoder,
        format,
    })
}

fn decode_packets(
    body: Body,
    target: Option<Target>,
    landed: oneshot::Sender<u64>,
    output: mpsc::Sender<PcmChunk>,
) -> Result<(), Error> {
    let (seekable, ranged) = (body.seekable.clone(), body.ranged);
    let mut media = probe(MediaSourceStream::new(Box::new(body), Default::default()))?;
    let mut begin = 0;
    if let (Some(target), Some(rate), true) = (target, media.rate, ranged) {
        let frame = target.frame(rate);
        seekable.store(true, Ordering::Relaxed);
        let to = SeekTo::TimeStamp {
            ts: frame.saturating_sub(PREROLL_FRAMES),
            track_id: media.track,
        };
        match media.format.seek(SeekMode::Accurate, to) {
            Ok(at) if at.actual_ts <= frame => {
                media.decoder.reset();
                begin = frame;
                let _ = landed.send(frame);
            }
            _ => {
                seekable.store(false, Ordering::Relaxed);
                let mut input = media.format.into_inner();
                input.seek(SeekFrom::Start(0))?;
                media = probe(input)?;
                drop(landed);
            }
        }
    } else {
        drop(landed);
    }
    let Opened {
        mut format,
        mut decoder,
        track,
        rate,
    } = media;
    let mut bad = 0;
    let mut last: Option<SignalSpec> = None;
    while !output.is_closed() {
        let packet = match format.next_packet() {
            Err(Error::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => break,
            packet => packet?,
        };
        if packet.track_id() != track {
            continue;
        }
        let (spec, mut samples) = match decoder.decode(&packet) {
            Ok(frames) => {
                bad = 0;
                if frames.frames() == 0 {
                    continue;
                }
                let spec = *frames.spec();
                let mut block = SampleBuffer::<i16>::new(frames.frames() as u64, spec);
                block.copy_interleaved_ref(frames);
                (spec, block.samples().to_vec())
            }
            // One damaged packet is a short dropout, not the end of the song.
            // Silence keeps the frame clock right for a later source switch.
            Err(Error::DecodeError(reason)) => {
                bad += 1;
                if bad > MAX_BAD_PACKETS {
                    return Err(Error::DecodeError(reason));
                }
                let (Some(spec), Some(_)) = (last, rate) else {
                    continue;
                };
                let samples = packet.dur() as usize * spec.channels.count();
                (spec, vec![0; samples])
            }
            Err(error) => return Err(error),
        };
        last = Some(spec);
        let channels = spec.channels.count();
        if begin > 0 {
            let early = (begin.saturating_sub(packet.ts()) as usize).saturating_mul(channels);
            if early >= samples.len() {
                continue;
            }
            samples.drain(..early);
            begin = 0;
        }
        if samples.is_empty() {
            continue;
        }
        let chunk = PcmChunk {
            sample_rate_hz: spec.rate,
            channels: channels as u16,
            samples,
        };
        if output.blocking_send(chunk).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{io::Write, net::TcpListener, sync::Mutex};

    static LIMIT: Backoff = Backoff(Mutex::new(None));

    /// Every answer breaks off after 100,000 bytes.
    fn unreliable_server(data: Vec<u8>) -> Url {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/song", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for socket in listener.incoming() {
                let mut socket = socket.unwrap();
                let mut head = Vec::new();
                while !head.ends_with(b"\r\n\r\n") {
                    let mut byte = [0];
                    socket.read_exact(&mut byte).unwrap();
                    head.push(byte[0]);
                }
                let head = String::from_utf8(head).unwrap().to_lowercase();
                let start: usize = head
                    .split_once("range: bytes=")
                    .and_then(|(_, range)| range.split_once('-')?.0.parse().ok())
                    .unwrap_or(0);
                let (rest, total) = (data.len() - start, data.len());
                let _ = write!(
                    socket,
                    "HTTP/1.1 206 Partial Content\r\ncontent-length: {rest}\r\n\
                     content-range: bytes {start}-{}/{total}\r\nconnection: close\r\n\r\n",
                    total - 1,
                );
                let _ = socket.write_all(&data[start..total.min(start + 100_000)]);
            }
        });
        Url::parse(&url).unwrap()
    }

    #[tokio::test]
    async fn dropped_downloads_and_seeks_deliver_every_byte_once() {
        let data: Vec<u8> = (0..900_000u32).map(|i| (i * 7 / 5) as u8).collect();
        let remote = Remote {
            client: Client::builder().no_proxy().build().unwrap(),
            url: unreliable_server(data.clone()),
            agent: None,
            window: None,
            limit: &LIMIT,
        };
        let response = remote.request(0).await.unwrap();
        let (tx, chunks) = mpsc::channel(2);
        let (goal, moves) = watch::channel((0, 0));
        let total = Some(data.len() as u64);
        let download = Download {
            remote,
            response: Some(response),
            total,
            ranged: true,
            at: 0,
        };
        tokio::spawn(download.run(tx, moves));
        let mut body = Body {
            chunks,
            goal,
            turn: 0,
            pos: 0,
            current: Cursor::default(),
            ended: false,
            total,
            ranged: true,
            seekable: Arc::default(),
        };
        tokio::task::spawn_blocking(move || {
            for start in [0, 700_000, 5, 300_000] {
                body.seek(SeekFrom::Start(start)).unwrap();
                let mut part = vec![0; 150_000];
                body.read_exact(&mut part).unwrap();
                assert!(part == data[start as usize..][..part.len()], "{start}");
            }
            body.seek(SeekFrom::Start(750_000)).unwrap();
            let mut rest = Vec::new();
            body.read_to_end(&mut rest).unwrap();
            assert!(rest == data[750_000..]);
        })
        .await
        .unwrap();
    }
}
