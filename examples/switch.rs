//! Compare a controlled mid-song interruption on two real hosts with uninterrupted PCM.
//! "Monkeys Spinning Monkeys" by Kevin MacLeod, https://incompetech.com/
//! Creative Commons Attribution 4.0, https://creativecommons.org/licenses/by/4.0/
#[cfg(feature = "device")]
#[path = "common/switch_output.rs"]
mod output;

use glyph_framework::{
    async_trait,
    online::{Catalog, OnlineProvider},
    AudioStream, Framework, Hit, PcmChunk, Playback, Provider, ProviderConfig, ProviderError,
    Track,
};
use std::time::{Duration, Instant};

type Failure = Box<dyn std::error::Error>;
const TITLE: &str = "Monkeys Spinning Monkeys";
const HZ: usize = 44_100;
const CHANNELS: usize = 2;
const AFTER: usize = HZ * 2;
const FIRST_CUT: usize = 62 * HZ + 123;
const SECOND_CUT: usize = 74 * HZ + 517;

// Only the failure is injected. All search, transport, decoding, selection
// and alignment run through the production SDK paths.
struct Interrupt {
    real: OnlineProvider,
    cut: usize,
    eof: bool,
}

#[async_trait]
impl Provider for Interrupt {
    fn id(&self) -> &str {
        self.real.id()
    }
    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        self.real.search(query).await
    }
    async fn open(&self, id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        Ok(Box::new(CutStream {
            real: self.real.open(id).await?,
            remaining: self.cut,
            eof: self.eof,
        }))
    }
}

struct CutStream {
    real: Box<dyn AudioStream>,
    remaining: usize,
    eof: bool,
}

#[async_trait]
impl AudioStream for CutStream {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        if self.remaining == 0 {
            return if self.eof {
                Ok(None)
            } else {
                Err(ProviderError::Unavailable)
            };
        }
        let Some(mut block) = self.real.next_chunk().await? else {
            return Ok(None);
        };
        let channels = block.channels as usize;
        block.samples.truncate(self.remaining * channels);
        self.remaining -= block.samples.len() / channels;
        Ok(Some(block))
    }
}

fn config(priority: u16) -> ProviderConfig {
    ProviderConfig {
        priority,
        search_timeout: Duration::from_secs(20),
        start_timeout: Duration::from_secs(30),
    }
}

async fn recording(sdk: &Framework, sources: usize) -> Result<Hit, Failure> {
    let mut search = sdk.search(TITLE);
    while let Some(event) = search.next().await {
        event
            .changed
            .map_err(|e| format!("{}: {e}", event.provider))?;
    }
    let track = search
        .hits()
        .iter()
        .find(|h| {
            h.title == TITLE
                && h.artist == "Kevin MacLeod"
                && h.sources.len() == sources
                && h.sources.iter().all(|s| {
                    matches!(
                        (s.provider.as_str(), s.track_id.as_str()),
                        ("internet-archive", "monkeys-spinning-monkeys")
                            | ("incompetech", "USUAN1400011")
                    )
                })
        })
        .ok_or("expected licensed recording or merged source missing")?;
    Ok(track.clone())
}

async fn read_to(play: &mut Playback, pcm: &mut Vec<i16>, end: usize) -> Result<(), Failure> {
    while pcm.len() < end * CHANNELS {
        let block = play.next_chunk().await?.ok_or("unexpected end of audio")?;
        if block.sample_rate_hz as usize != HZ || block.channels as usize != CHANNELS {
            return Err("unexpected audio format".into());
        }
        pcm.extend(block.samples);
    }
    Ok(())
}

async fn reference() -> Result<Vec<i16>, Failure> {
    let mut sdk = Framework::default();
    sdk.register(OnlineProvider::new(Catalog::Incompetech)?, config(1))?;
    let track = recording(&sdk, 1).await?;
    let mut play = sdk
        .start(&track)
        .await
        .map_err(|e| format!("{:?}", e.attempts))?;
    let mut pcm = Vec::new();
    read_to(&mut play, &mut pcm, SECOND_CUT + AFTER).await?;
    Ok(pcm)
}

async fn trial(reference: &[i16], eof: bool, device: bool, warm: bool) -> Result<(), Failure> {
    let (a, b, cut) = if eof {
        (Catalog::InternetArchive, Catalog::Incompetech, SECOND_CUT)
    } else {
        (Catalog::Incompetech, Catalog::InternetArchive, FIRST_CUT)
    };
    let mut sdk = Framework::default();
    let a = OnlineProvider::new(a)?;
    let b = OnlineProvider::new(b)?;
    let from = a.id().to_owned();
    let to = b.id().to_owned();
    sdk.register(Interrupt { real: a, cut, eof }, config(1))?;
    sdk.register(b, config(2))?;
    let track = recording(&sdk, 2).await?;
    let mut play = sdk
        .start(&track)
        .await
        .map_err(|e| format!("{:?}", e.attempts))?;
    if play.source.provider != from {
        return Err(format!("primary unavailable: {:?}", play.failed_attempts).into());
    }
    let mut pcm = Vec::new();
    if warm {
        play.enable_standby();
        let now = tokio::time::Instant::now();
        // Consume at the track's natural rate up to the injected failure.
        // No sleep is included in the recovery measurement.
        while pcm.len() < cut * CHANNELS {
            let end = (pcm.len() / CHANNELS + HZ / 10).min(cut);
            read_to(&mut play, &mut pcm, end).await?;
            tokio::time::sleep_until(now + play.position()).await;
        }
    } else {
        read_to(&mut play, &mut pcm, cut).await?;
    }
    if play.position_frames() != cut as u64 || pcm.len() != cut * CHANNELS {
        return Err("cut did not land on the requested frame".into());
    }
    #[cfg(feature = "device")]
    let output = if device {
        Some(output::begin(&pcm)?)
    } else {
        None
    };
    #[cfg(not(feature = "device"))]
    assert!(!device);
    let began = Instant::now();
    if let Err(e) = read_to(&mut play, &mut pcm, cut + AFTER).await {
        return Err(format!("{e}: {:?}", play.failed_attempts).into());
    }
    let filled = began.elapsed();
    let after = &pcm[cut * CHANNELS..(cut + AFTER) * CHANNELS];
    let expected = if eof {
        ProviderError::Truncated
    } else {
        ProviderError::Unavailable
    };
    let event = play.switches.first().ok_or("no switch reported")?;
    if play.switches.len() != 1
        || play.source.provider != to
        || event.from.provider != from
        || event.to.provider != to
        || event.frame != cut as u64
        || event.cause != expected
        || play.position_frames() as usize * CHANNELS != pcm.len()
    {
        return Err(format!("wrong recovery: {:?}", play.switches).into());
    }
    let end = (cut + AFTER) * CHANNELS;
    let mismatches = pcm[..end]
        .iter()
        .zip(&reference[..end])
        .filter(|(x, y)| x != y)
        .count();
    if mismatches != 0 || !after.iter().any(|s| s.unsigned_abs() > 64) {
        return Err(format!("PCM mismatch or silence, unequal samples: {mismatches}").into());
    }
    #[cfg(feature = "device")]
    if let Some(output) = output {
        output.finish(after)?;
    }
    println!(
        "{from},{to},{},{cut},{HZ},{CHANNELS},{},{},{},{mismatches}",
        if eof { "early_eof" } else { "read_error" },
        event.recovery_time.as_micros(),
        filled.as_micros(),
        cut + AFTER
    );
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let mode = std::env::args().nth(1).unwrap_or_else(|| "warm".into());
    if !matches!(mode.as_str(), "device" | "warm" | "cold") {
        return Err("choose warm, cold or device".into());
    }
    let device = mode == "device";
    let warm = mode != "cold";
    if device && !cfg!(feature = "device") {
        return Err("enable the device feature".into());
    }
    eprintln!("Monkeys Spinning Monkeys by Kevin MacLeod (https://incompetech.com/), CC BY 4.0 https://creativecommons.org/licenses/by/4.0/");
    eprintln!("Live HTTPS on two hosts. Controlled stream cuts. Device output: {device}");
    let reference = reference().await?;
    println!("from,to,fault,cut_frame,hz,channels,recovery_us,two_seconds_ready_us,checked_frames,unequal_samples");
    trial(&reference, false, device, warm).await?;
    tokio::time::sleep(Duration::from_secs(5)).await;
    trial(&reference, true, false, warm).await?;
    Ok(())
}
