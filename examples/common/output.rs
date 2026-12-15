//! Short, attenuated output diagnostic. No microphone or system volume changes.
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SampleFormat, SizedSample, StreamConfig,
};
use std::time::{Duration, Instant};

type Failure = Box<dyn std::error::Error>;

pub fn check(pcm: &[i16], rate: u32, channels: u16) -> Result<(), Failure> {
    let device = cpal::default_host()
        .default_output_device()
        .ok_or("no output device")?;
    let format = device.default_output_config()?;
    let config = format.config();
    let mono: Vec<f32> = pcm
        .chunks_exact(channels as usize)
        .map(|frame| frame.iter().map(|&s| f32::from(s)).sum::<f32>() / f32::from(channels))
        .collect();
    let begin = mono
        .iter()
        .position(|v| v.abs() > 64.0)
        .ok_or("no mono signal")?;
    let input = &mono[begin..];
    let len = (rate as usize / 2).min(input.len());
    let peak = input[..len].iter().map(|v| v.abs()).fold(1.0, f32::max);
    let out_rate = config.sample_rate.0 as usize;
    let frames = len * out_rate / rate as usize;
    let clip = (0..frames)
        .map(|i| {
            let factor = (i.min(frames - 1 - i) as f32 / (out_rate as f32 * 0.02)).min(1.0);
            input[i * rate as usize / out_rate] * (0.015 / peak) * factor
        })
        .collect();
    match format.sample_format() {
        SampleFormat::F32 => send::<f32>(&device, &config, clip),
        SampleFormat::I16 => send::<i16>(&device, &config, clip),
        SampleFormat::U16 => send::<u16>(&device, &config, clip),
        _ => Err("unsupported device format".into()),
    }
}

fn send<T>(device: &cpal::Device, config: &StreamConfig, clip: Vec<f32>) -> Result<(), Failure>
where
    T: SizedSample + FromSample<f32>,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(3);
    let error = tx.clone();
    let channels = config.channels as usize;
    let count = clip.len();
    let mut pos = 0;
    let mut started = false;
    let setup = Instant::now();
    let stream = device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            for frame in data.chunks_exact_mut(channels) {
                let value = clip.get(pos).copied().unwrap_or_default();
                frame.fill(T::from_sample(value));
                if !started && value.abs() > 0.0001 {
                    started = true;
                    let _ = tx.try_send(Ok((true, Instant::now())));
                }
                pos += 1;
                if pos == count {
                    let _ = tx.try_send(Ok((false, Instant::now())));
                }
            }
        },
        move |e| {
            let _ = error.try_send(Err(e));
        },
        None,
    )?;
    let play = Instant::now();
    stream.play()?;
    let (nonzero, first) = rx.recv_timeout(Duration::from_secs(3))??;
    if !nonzero {
        return Err("output buffer contained no signal".into());
    }
    let (_, last) = rx.recv_timeout(Duration::from_secs(3))??;
    std::thread::sleep(Duration::from_millis(150));
    drop(stream);
    eprintln!("Output {} Hz, {channels} channels, {count} frames, setup to signal {} us, play to signal {} us, callback span {} us",
        config.sample_rate.0, (first-setup).as_micros(), (first-play).as_micros(), (last-first).as_micros());
    Ok(())
}
