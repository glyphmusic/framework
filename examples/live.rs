//! Run actual HTTPS searches and decode the licensed Chopin recording.
//! The optional device mode makes one brief, quiet output check.
#[cfg(feature = "device")]
#[path = "common/output.rs"]
mod output;

use glyph_framework::{
    online::{Catalog, OnlineProvider},
    Framework, Hit, ProviderConfig, ProviderError,
};
use std::time::{Duration, Instant};

type Failure = Box<dyn std::error::Error>;
const COMMONS_ID: &str = "46103355";
const OPENVERSE_ID: &str = "d96f3587-c79d-4ad2-94f4-6871fd75bb05";

fn matches_recording(row: &Hit) -> bool {
    row.sources.iter().all(|s| {
        matches!(
            (s.provider.as_str(), s.track_id.as_str()),
            ("commons-mp3", COMMONS_ID) | ("openverse-ogg", OPENVERSE_ID)
        )
    })
}

fn catalogs(force_timeout: bool) -> Result<Framework, Failure> {
    let mut sdk = Framework::default();
    let normal = Duration::from_secs(20);
    for (catalog, priority, budget) in [
        (
            Catalog::Commons,
            10,
            if force_timeout {
                Duration::from_millis(2)
            } else {
                normal
            },
        ),
        (Catalog::Openverse, 20, normal),
    ] {
        sdk.register(
            OnlineProvider::new(catalog)?,
            ProviderConfig {
                priority,
                start_timeout: budget,
                search_timeout: normal,
            },
        )?;
    }
    Ok(sdk)
}

async fn trial(sdk: &Framework, path: &str, run: usize, device: bool) -> Result<(), Failure> {
    let query = Instant::now();
    let mut search = sdk.search("Chopin Marche Funebre");
    let mut hit = None;
    let mut first = None;
    let mut target = None;
    while let Some(event) = search.next().await {
        let rows = event
            .changed
            .map_err(|e| format!("{} search failed: {e}", event.provider))?;
        if !rows.is_empty() {
            first.get_or_insert_with(|| query.elapsed());
        }
        for row in rows {
            if matches_recording(&search.hits()[row]) {
                target.get_or_insert_with(|| query.elapsed());
                hit = Some(row);
            }
        }
        if path == "early" && hit.is_some() {
            break;
        }
    }
    let row = hit.ok_or("verified CC0 test recording absent from catalog")?;
    let track = &search.hits()[row];
    if !matches_recording(track) || (path != "early" && track.sources.len() != 2) {
        return Err("catalogs did not merge both IDs of the licensed recording".into());
    }
    let request = Instant::now();
    let mut playback = if path == "early" {
        sdk.start_from_search(&mut search, row).await
    } else {
        sdk.start(track).await
    }
    .map_err(|e| format!("{e}: {:?}", e.attempts))?;
    let ready = request.elapsed();
    let chunk = playback.next_chunk().await?.ok_or("no PCM")?;
    let received = Instant::now();
    let hz = chunk.sample_rate_hz;
    let channels = chunk.channels;
    let mut samples = chunk.samples;
    let mut signal = None;
    let mut from = 0;
    loop {
        if signal.is_none() && samples[from..].iter().any(|s| s.unsigned_abs() > 64) {
            signal = Some(request.elapsed());
        }
        if samples.len() >= 2 * hz as usize * channels as usize {
            break;
        }
        from = samples.len();
        let next = playback.next_chunk().await?.ok_or("early EOF")?;
        if (next.sample_rate_hz, next.channels) != (hz, channels) {
            return Err("unexpected format change".into());
        }
        samples.extend(next.samples);
    }
    let signal = signal.ok_or("no signal within two seconds of decoded PCM")?;
    let failures = &playback.failed_attempts;
    match path {
        "fallback"
            if failures.len() == 1
                && failures[0].error == ProviderError::Timeout
                && failures[0].source.provider == "commons-mp3"
                && playback.source.provider == "openverse-ogg" => {}
        "ranked" if failures.is_empty() && playback.source.provider == "commons-mp3" => (),
        "early" if failures.is_empty() => (),
        _ => {
            return Err(format!(
                "unexpected {path} result: {:?}, {failures:?}",
                playback.source
            )
            .into())
        }
    }
    println!(
        "{path},{run},{},{},{},{},{},{},{},{},{},{},{},{hz},{channels},{}",
        playback.source.provider,
        search.hits()[row].sources.len(),
        failures.len(),
        first.unwrap().as_micros(),
        target.unwrap().as_micros(),
        (request - query).as_micros(),
        playback.opened_after.as_micros(),
        ready.as_micros(),
        (received - request).as_micros(),
        signal.as_micros(),
        (received - query).as_micros(),
        samples.len() / channels as usize
    );
    drop(playback);
    if device {
        #[cfg(feature = "device")]
        output::check(&samples, hz, channels)?;
        #[cfg(not(feature = "device"))]
        return Err("enable the device feature first".into());
    }
    Ok(())
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Failure> {
    let arg = std::env::args().nth(1).unwrap_or_else(|| "1".into());
    let device = arg == "device";
    if device && !cfg!(feature = "device") {
        return Err("enable the device feature".into());
    }
    let runs: usize = if device { 1 } else { arg.parse()? };
    if !(1..=10).contains(&runs) {
        return Err("choose 1 to 10 rounds".into());
    }
    let normal = catalogs(false)?;
    let fallback = catalogs(true)?;
    eprintln!("Live HTTPS, CC0 Chopin, Commons page {COMMONS_ID}. Device output: {device}");
    println!("path,round,provider,sources,failures,hit_us,target_us,request_us,open_us,ready_us,pcm_us,signal_us,total_us,hz,channels,decoded_frames");
    for run in 1..=runs {
        for path in ["early", "ranked", "fallback"] {
            if device && path != "ranked" {
                continue;
            }
            let sdk = if path == "fallback" {
                &fallback
            } else {
                &normal
            };
            tokio::time::timeout(Duration::from_secs(75), trial(sdk, path, run, device)).await??;
            if !device && !(run == runs && path == "fallback") {
                tokio::time::sleep(Duration::from_secs(15)).await;
            }
        }
    }
    Ok(())
}
