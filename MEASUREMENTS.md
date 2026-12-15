# Search and startup measurements

For HTTPS searches, real MP3 and Ogg decoding and the Windows output check, see [live measurements](LIVE.md). This earlier run is the offline comparison.

**Simulated providers, measured elapsed time.** These trials stop when the caller receives the first 480 samples of an in-memory 440 Hz tone at 48 kHz. No network request, compressed audio decoder, sound device or speaker is involved. The numbers describe this mock workload on one Windows machine.

## Results

Each cell gives **median / 95th percentile in milliseconds** over 50 trials per path. The [CSV](measurements.csv) includes every measured trial. The actual provider selected was `quick` in all 50 early trials, `preferred` in all 50 ranked trials and `quick` in all 50 timeout trials.

| Interval | Early | Ranked | Timeout then fallback |
| --- | ---: | ---: | ---: |
| Query to first hit | 15.558 / 56.335 | 15.634 / 38.831 | 15.848 / 36.779 |
| Start request to successful open | 15.592 / 28.239 | 15.681 / 30.716 | 78.439 / 121.176 |
| Start request to SDK ready | 31.375 / 57.644 | 31.307 / 104.451 | 94.071 / 145.430 |
| Start request to first PCM | 31.375 / 57.645 | 31.307 / 104.451 | 94.071 / 145.430 |
| Query to first PCM | 47.059 / 108.115 | 77.945 / 161.163 | 141.264 / 253.940 |

Waiting for the preferred provider increased median query-to-PCM time by **30.9 ms**. The forced timeout added another **63.3 ms** relative to the successful ranked path. These are differences between medians. Scheduling varied substantially. Individual query-to-PCM times reached 410.4 ms, 305.5 ms and 484.6 ms respectively. All outliers remain in the data.

## Reproduce

Run from the crate root with the included lockfile.

```sh
cargo run --locked --release --example measure -- 50 > trials.csv
```

The [runner](examples/measure.rs) prints CSV to standard output and summaries to standard error. It cycles through early, ranked and timeout in that order. It discards three warmup cycles, then records 50 complete cycles. Each trial begins with fresh mock adapters. The runner checks source selection, match count, expected failures, sample count and nonzero audio. It takes the nearest rank for each percentile separately, using sorted values 25 and 48 for 50 rows. CSV timestamps are elapsed integer microseconds.

The included run used Rust 1.98.1, Tokio 1.54.1, the release profile, a current-thread runtime and Windows x86-64 MSVC on 2026-12-12. Timers use the live monotonic clock. The integration tests use paused time and contribute no samples.

## Workload

Both [providers](examples/common/mod.rs) answer the query `paper` with different spellings and IDs for one synthetic recording. These durations are **requested sleeps**. Timer resolution and scheduling affect the measured intervals.

| Mock | Rank | Search | Open | First PCM after open |
| --- | ---: | ---: | ---: | ---: |
| quick | 20 | 10 ms | 5 ms | 8 ms |
| preferred | 10 | 42 ms | 7 ms | 10 ms, or stalls in the timeout case |

- **Early** starts the first returned hit immediately. Only one provider is known on that row at the time of selection.
- **Ranked** waits for both results, then starts the higher-ranked source.
- **Timeout** also waits for both. The preferred source opens and its first read stays pending. Its 60 ms budget covers both operations. The SDK falls back to the other provider.

Searches and healthy startup attempts have 4-second deadlines. An initial warmup with a 60 ms deadline for healthy preferred playback also triggered fallback under load. The runner rejected that path before collecting samples. The final configuration reserves the short deadline for the deliberate stall.

## Reading the CSV

| Column | Start and end |
| --- | --- |
| `hit_us` | Immediately before `search` to the first nonempty update after merging. |
| `open_us` | Entry into SDK startup to return of the successful adapter's `open`, including earlier attempts. |
| `ready_us` | Immediately before `start` to its return with the first valid block buffered. |
| `pcm_us` | Same start request to the caller receiving that block through `next_chunk`. |
| `total_us` | Beginning of search to receipt of that block, including any wait for more sources. |

Ready and first PCM are nearly identical because the SDK validates and holds the first block before returning. Audible latency would require a separately instrumented output device. A licensed network adapter would also be necessary to measure real catalog, transport and decoding delays.
