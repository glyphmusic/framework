//! Fetch a song that the catalogs do not have and check seeking, without a
//! device: cargo run --features youtube --example youtube -- "artist title"
use glyph_framework::{
    online::{Catalog, OnlineProvider, YouTube},
    Framework, Provider, ProviderConfig,
};
use std::time::{Duration, Instant};

const SEEK_TO: Duration = Duration::from_secs(60);

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let query = std::env::args().skip(1).collect::<Vec<_>>().join(" ");
    if query.is_empty() {
        return Err("pass an artist and a title".into());
    }
    let config = ProviderConfig {
        search_timeout: Duration::from_secs(8),
        start_timeout: Duration::from_secs(20),
        ..Default::default()
    };
    let mut sdk = Framework::default();
    for catalog in [Catalog::Incompetech, Catalog::Commons] {
        sdk.register(OnlineProvider::new(catalog)?, config)?;
    }
    sdk.register_fallback(YouTube::new()?, config)?;

    let clock = Instant::now();
    let mut search = sdk.search(&query);
    while let Some(event) = search.next().await {
        let found = event.changed.map(|rows| rows.len());
        println!("{:>5} ms  {} {found:?}", ms(clock), event.provider);
    }
    let hit = search.hits().last().ok_or("nothing found")?;
    let hit = search
        .hits()
        .iter()
        .find(|h| h.sources.iter().any(|s| s.provider == "youtube"))
        .unwrap_or(hit);
    println!("{} / {} {:?}", hit.artist, hit.title, hit.duration_ms);

    let clock = Instant::now();
    let mut playback = sdk.start(hit).await?;
    println!("{:>5} ms  first audio", ms(clock));

    // Decode past the seek target, then compare with a direct jump to it.
    let mut reference = Vec::new();
    let clock = Instant::now();
    while playback.position() < SEEK_TO + Duration::from_secs(1) {
        let Some(chunk) = playback.next_chunk().await? else {
            break;
        };
        let start = SEEK_TO.as_secs() * u64::from(chunk.sample_rate_hz);
        let channels = usize::from(chunk.channels);
        let end = playback.position_frames();
        let frames = (chunk.samples.len() / channels) as u64;
        let skip = start.saturating_sub(end - frames).min(frames) as usize;
        reference.extend_from_slice(&chunk.samples[skip * channels..]);
    }
    println!("{:>5} ms  decoded {:?}", ms(clock), playback.position());

    let provider: Box<dyn Provider> = match playback.source.provider.as_str() {
        "youtube" => Box::new(YouTube::new()?),
        "incompetech" => Box::new(OnlineProvider::new(Catalog::Incompetech)?),
        _ => Box::new(OnlineProvider::new(Catalog::Commons)?),
    };
    // Catalogs only open IDs that they returned themselves.
    provider.search(&query).await?;
    let clock = Instant::now();
    let mut stream = provider.open(&playback.source.track_id).await?;
    println!("{:>5} ms  opened again", ms(clock));
    let clock = Instant::now();
    let frame = stream.seek_to(SEEK_TO).await?;
    let mut jumped = Vec::new();
    while jumped.len() < reference.len() {
        let Some(chunk) = stream.next_chunk().await? else {
            break;
        };
        if jumped.is_empty() {
            println!("{:>5} ms  jumped to frame {frame:?}", ms(clock));
        }
        jumped.extend(chunk.samples);
    }
    let compared = reference.len().min(jumped.len());
    let worst = reference
        .iter()
        .zip(&jumped)
        .map(|(a, b)| (i32::from(*a) - i32::from(*b)).abs())
        .max();
    println!("compared {compared} samples, largest difference {worst:?}");
    if compared == 0 || worst > Some(2) {
        return Err("the jump did not land on the same audio".into());
    }
    Ok(())
}

fn ms(clock: Instant) -> u128 {
    clock.elapsed().as_millis()
}
