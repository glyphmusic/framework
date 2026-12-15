//! Bound both sides of the blocking codec. Dropping playback closes the PCM
//! queue and stops HTTP even while a read is pending.
use crate::{async_trait, AudioStream, PcmChunk, ProviderError};
use std::io::{self, Cursor, Read};
use symphonia::core::{
    audio::SampleBuffer,
    errors::Error,
    io::{MediaSourceStream, ReadOnlySource},
};
use tokio::{sync::mpsc, task::JoinHandle};

struct Body {
    chunks: mpsc::Receiver<io::Result<Vec<u8>>>,
    current: Cursor<Vec<u8>>,
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        while !buf.is_empty() && self.current.position() as usize == self.current.get_ref().len() {
            match self.chunks.blocking_recv() {
                Some(part) => self.current = Cursor::new(part?),
                None => return Ok(0),
            }
        }
        self.current.read(buf)
    }
}

struct Stream {
    network: JoinHandle<()>,
    decoder: Option<JoinHandle<Result<(), ProviderError>>>,
    pcm: mpsc::Receiver<PcmChunk>,
}

impl Drop for Stream {
    fn drop(&mut self) {
        self.network.abort();
    }
}

#[async_trait]
impl AudioStream for Stream {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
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
}

pub(super) fn decode(mut response: reqwest::Response) -> Box<dyn AudioStream> {
    let (tx, chunks) = mpsc::channel(4);
    let (samples, pcm) = mpsc::channel(6);
    let network = tokio::spawn(async move {
        loop {
            match response.chunk().await {
                Ok(Some(bytes)) => {
                    if tx.send(Ok(bytes.to_vec())).await.is_err() {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    let _ = tx.send(Err(io::Error::other(super::transport(err)))).await;
                    break;
                }
            }
        }
    });
    let decoder = tokio::task::spawn_blocking(move || {
        let body = Body {
            chunks,
            current: Cursor::default(),
        };
        decode_packets(body, samples)
            .map_err(|error| ProviderError::Other(format!("audio decoder: {error}")))
    });
    Box::new(Stream {
        network,
        decoder: Some(decoder),
        pcm,
    })
}

fn decode_packets(body: Body, output: mpsc::Sender<PcmChunk>) -> Result<(), Error> {
    let source = Box::new(ReadOnlySource::new(body));
    let input = MediaSourceStream::new(source, Default::default());
    let mut format = symphonia::default::get_probe()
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
    let id = track.id;
    let mut decoder =
        symphonia::default::get_codecs().make(&track.codec_params, &Default::default())?;
    while !output.is_closed() {
        let packet = match format.next_packet() {
            Err(Error::IoError(err)) if err.kind() == io::ErrorKind::UnexpectedEof => break,
            packet => packet?,
        };
        if packet.track_id() != id {
            continue;
        }
        let frames = decoder.decode(&packet)?;
        if frames.frames() == 0 {
            continue;
        }
        let spec = *frames.spec();
        let mut interleaved = SampleBuffer::<i16>::new(frames.frames() as u64, spec);
        interleaved.copy_interleaved_ref(frames);
        let chunk = PcmChunk {
            sample_rate_hz: spec.rate,
            channels: spec.channels.count() as u16,
            samples: interleaved.samples().to_vec(),
        };
        if output.blocking_send(chunk).is_err() {
            break;
        }
    }
    Ok(())
}
