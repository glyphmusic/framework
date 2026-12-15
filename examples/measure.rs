//! Write CSV on stdout and nearest-rank percentiles on stderr.
mod common;

use glyph_framework::ProviderError;
use std::time::Instant;

#[derive(Clone, Copy, PartialEq)]
enum Path {
    Early,
    Ranked,
    Timeout,
}

use Path::*;

impl Path {
    fn name(self) -> &'static str {
        match self {
            Early => "early",
            Ranked => "ranked",
            Timeout => "timeout",
        }
    }
}

const METRICS: [&str; 5] = ["hit_us", "open_us", "ready_us", "pcm_us", "total_us"];
type Sample = [u128; METRICS.len()];

async fn trial(path: Path) -> (String, Sample) {
    let sdk = common::catalogs(path == Timeout);
    let query = Instant::now();
    let mut search = sdk.search("paper");
    let mut first_hit = None;
    while let Some(event) = search.next().await {
        if !event.changed.expect("mock search failed").is_empty() {
            first_hit.get_or_insert_with(|| query.elapsed());
            if path == Early {
                break;
            }
        }
    }
    let hit = &search.hits()[0];
    let request = Instant::now();
    let mut playback = sdk.start(hit).await.expect("mock start failed");
    let ready = request.elapsed();
    let chunk = playback.next_chunk().await.unwrap().unwrap();
    let received = Instant::now();

    // Fail loudly if the measured path or the generated audio was unexpected.
    assert_eq!(search.hits().len(), 1);
    assert_eq!(hit.sources.len(), if path == Early { 1 } else { 2 });
    let expected = match path {
        Early => hit.sources[0].provider.as_str(),
        Ranked => "preferred",
        Timeout => "quick",
    };
    assert_eq!(playback.source.provider, expected);
    assert_eq!(playback.failed_attempts.len(), usize::from(path == Timeout));
    if path == Timeout {
        assert_eq!(playback.failed_attempts[0].error, ProviderError::Timeout);
    }
    assert_eq!(chunk.samples.len(), 480);
    assert!(chunk.samples.iter().any(|&v| v != 0));
    let times = [
        first_hit.unwrap().as_micros(),
        playback.opened_after.as_micros(),
        ready.as_micros(),
        (received - request).as_micros(),
        (received - query).as_micros(),
    ];
    (playback.source.provider, times)
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    const PATHS: [Path; 3] = [Early, Ranked, Timeout];
    const WARMUPS: usize = 3;
    let runs = std::env::args()
        .nth(1)
        .map_or(50, |s| s.parse::<usize>().expect("trial count"));
    assert!(runs > 0);
    eprintln!("Simulated provider delays, generated PCM, no device. {WARMUPS} warmups then {runs} trials per path.");
    let mut samples: [Vec<Sample>; 3] = Default::default();
    println!("path,trial,provider,{}", METRICS.join(","));
    for iteration in 0..(WARMUPS + runs) {
        for (i, path) in PATHS.iter().copied().enumerate() {
            let (provider, sample) = trial(path).await;
            if iteration >= WARMUPS {
                samples[i].push(sample);
                print!("{},{},{}", path.name(), samples[i].len(), provider);
                for us in sample {
                    print!(",{us}");
                }
                println!();
            }
        }
    }
    eprintln!("Milliseconds, p50 / p95");
    for (path, rows) in PATHS.into_iter().zip(samples) {
        eprintln!("{}", path.name());
        for (i, metric) in METRICS.iter().enumerate() {
            let mut values: Vec<_> = rows.iter().map(|row| row[i]).collect();
            values.sort_unstable();
            let ms = |p: usize| values[(runs * p).div_ceil(100) - 1] as f64 / 1000.0;
            eprintln!(
                "  {:>6}  {:>7.3} / {:>7.3}",
                metric.trim_end_matches("_us"),
                ms(50),
                ms(95)
            );
        }
    }
}
