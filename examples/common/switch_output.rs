//! Play four queued seconds, then one second supplied after recovery.
//! The audio callback never waits for the network or locks the producer.
use super::{Failure, CHANNELS, HZ};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample, StreamConfig,
};
use std::sync::{
    mpsc::{sync_channel, Receiver},
    Arc, OnceLock,
};
use std::time::Duration;

pub struct Output {
    _stream: cpal::Stream,
    suffix: Arc<OnceLock<Vec<f32>>>,
    events: Receiver<Result<usize, cpal::StreamError>>,
    rate: usize,
}

fn render(pcm: &[i16], rate: usize, fade_in: bool) -> Vec<f32> {
    let count = pcm.len() / CHANNELS * rate / HZ;
    (0..count)
        .map(|i| {
            let start = i * HZ / rate * CHANNELS;
            let sample = (f32::from(pcm[start]) + f32::from(pcm[start + 1])) / 65536.0;
            let ramp = if fade_in { i } else { count - i - 1 };
            sample * 0.015 * (ramp as f32 / (rate as f32 * 0.02)).min(1.0)
        })
        .collect()
}

pub fn begin(before: &[i16]) -> Result<Output, Failure> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no output device")?;
    let format = device.default_output_config()?;
    let config = format.config();
    let prefix = render(
        &before[before.len() - 4 * HZ * CHANNELS..],
        config.sample_rate.0 as usize,
        true,
    );
    match format.sample_format() {
        SampleFormat::F32 => start::<f32>(&device, &config, prefix),
        SampleFormat::I16 => start::<i16>(&device, &config, prefix),
        SampleFormat::U16 => start::<u16>(&device, &config, prefix),
        _ => Err("unsupported device format".into()),
    }
}

fn start<T>(
    device: &cpal::Device,
    config: &StreamConfig,
    prefix: Vec<f32>,
) -> Result<Output, Failure>
where
    T: SizedSample + FromSample<f32>,
{
    let suffix = Arc::new(OnceLock::<Vec<f32>>::new());
    let recovered = suffix.clone();
    let (tx, events) = sync_channel(3);
    let errors = tx.clone();
    let channels = config.channels as usize;
    let rate = config.sample_rate.0 as usize;
    let end = prefix.len() + rate;
    let mut pos = 0;
    let mut missing = 0;
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            for frame in data.chunks_exact_mut(channels) {
                let value = if pos < prefix.len() {
                    prefix[pos]
                } else if pos >= end {
                    0.0
                } else if let Some(after) = recovered.get() {
                    after[pos - prefix.len()]
                } else {
                    missing += 1;
                    0.0
                };
                frame.fill(T::from_sample(value));
                pos += 1;
                if pos == 1 || pos == end {
                    let _ = tx.try_send(Ok(missing));
                }
            }
        },
        move |e| {
            let _ = errors.try_send(Err(e));
        },
        None,
    )?;
    stream.play()?;
    events.recv_timeout(Duration::from_secs(3))??;
    Ok(Output {
        _stream: stream,
        suffix,
        events,
        rate,
    })
}

impl Output {
    pub fn finish(self, after: &[i16]) -> Result<(), Failure> {
        let rendered = render(&after[..HZ * CHANNELS], self.rate, false);
        self.suffix.set(rendered).map_err(|_| "duplicate output")?;
        let missing = self.events.recv_timeout(Duration::from_secs(7))??;
        std::thread::sleep(Duration::from_millis(150));
        eprintln!(
            "Windows output: {} Hz, {} frames, {missing} missing at switch",
            self.rate,
            self.rate * 5
        );
        if missing > 0 {
            return Err("buffer ran out before recovery".into());
        }
        Ok(())
    }
}
