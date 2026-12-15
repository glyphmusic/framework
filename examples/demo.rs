mod common;

use std::time::Instant;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    println!("Mock providers, simulated delays, generated PCM. No audio device.");
    let sdk = common::catalogs(true); // Force the preferred adapter to stall after open.
    let began = Instant::now();
    let mut search = sdk.search("paper");
    while let Some(event) = search.next().await {
        match event.changed {
            Ok(rows) => {
                for row in rows {
                    let hit = &search.hits()[row];
                    println!(
                        "{:.1?}  {} updated row {row}  {} / {}  (source count {})",
                        began.elapsed(),
                        event.provider,
                        hit.artist,
                        hit.title,
                        hit.sources.len()
                    );
                }
            }
            Err(error) => eprintln!("{} failed  {error}", event.provider),
        }
    }

    let hit = search.hits().first().ok_or("no matches")?;
    let request = Instant::now();
    let mut playback = sdk.start(hit).await?;
    let ready = request.elapsed();
    let first = playback.next_chunk().await?.ok_or("no audio")?;
    let delivered = request.elapsed();
    for attempt in &playback.failed_attempts {
        println!("Skipped {}  {}", attempt.source.provider, attempt.error);
    }
    println!(
        "Selected {}  opened {:.1?}  ready {:.1?}  first PCM {:.1?}",
        playback.source.provider, playback.opened_after, ready, delivered
    );
    println!(
        "Received {} generated samples at {} Hz",
        first.samples.len(),
        first.sample_rate_hz
    );
    Ok(())
}
