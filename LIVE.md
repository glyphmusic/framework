# Live search and audio tests

On 2026-12-12 the release build searched Openverse and Wikimedia Commons over HTTPS, started two real encodings of the same CC0 recording, and decoded at least two seconds per trial. A separate Windows check submitted a short clip to the default output. The [older synthetic tests](MEASUREMENTS.md) remain available for comparison.

## Results

All times are milliseconds. Each median covers three trials, including the first connection. The last column gives the minimum and maximum query-to-PCM times. With this small sample, the data demonstrates functionality on one Windows machine. It cannot establish typical latency across networks.

| Path | First hit | Open | Ready | First PCM | Signal | Query to PCM | Range |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| early | 23.203 | 60.874 | 73.531 | 73.531 | 79.059 | 108.599 | 84.227 to 162.349 |
| ranked | 19.995 | 58.474 | 58.630 | 58.630 | 74.293 | 89.269 | 81.023 to 103.404 |
| fallback | 20.259 | 58.334 | 83.143 | 83.144 | 85.498 | 104.143 | 103.733 to 153.296 |

The [nine raw trials](live-results.csv) use integer microseconds for durations. First hit, target match and request are relative to the search call. Open, ready, first PCM and signal are relative to the playback request. Open counts all previous attempts. Ready includes decoding and validation. First PCM ends when the caller receives the buffered block. Signal ends when the caller observes a sample whose absolute value exceeds 64 on the signed 16-bit scale, without waiting for real-time playback. Total runs from the search call through receipt of the first PCM block.

Each row passed the source, format and signal checks. The ranked and fallback paths merged the two catalog IDs onto one row. The MP3 and Ogg Vorbis streams both decoded at 44,100 Hz in stereo. No credentials or downloaded media files are part of the project.

## Reproduce the network test

```sh
cargo run --release --locked --features online --example live -- 3 > rerun.csv
```

The [runner](examples/live.rs) uses a current-thread Tokio runtime on Windows x86-64 MSVC with Rust 1.98.1. It queries both APIs in parallel for “Chopin Marche Funebre”. Only the expected identifiers of the [CC0 recording on Commons](https://commons.wikimedia.org/wiki/File:Frederic_Chopin_Piano_Sonata_No.2_in_B_flat_minor_Op35_-_III_Marche_Funebre.ogg) are eligible. The [Openverse entry](https://openverse.org/audio/d96f3587-c79d-4ad2-94f4-6871fd75bb05) points to the original Ogg file. Commons supplies its official MP3 rendition. Both use the same Wikimedia media host.

1. Early starts with the first matching catalog result. It can recover using later arrivals if the first attempt fails.
2. Ranked waits for both catalogs and prefers Commons MP3.
3. Fallback waits for both, then deliberately grants MP3 just 2 ms. The real request times out and Openverse Ogg takes over. The failure is induced. Neither network response nor audio is simulated.

Normal search and startup budgets are 20 seconds. The runner reuses clients across rounds, with a separate pair for the short-deadline case. It pauses 15 seconds between trials outside the measured intervals. The path order and connection reuse affect results. Earlier exploratory runs encountered a catalog error and an HTTP 429. After increasing spacing and adding shared host backoff for HTTP 429 and 503, a complete three-round run produced the included CSV. The runner stops on an unexpected path or error.

## Separate device check

```sh
cargo run --release --locked --features device --example live -- device
```

This explicit command plays a quiet excerpt. The ranked request reached first PCM in 172.009 ms from search and 62.058 ms from the playback request. The runner then buffered two seconds of audio, selected a half-second excerpt, downmixed it and resampled it for the default Windows output. It capped the peak at 1.5% and faded the edges. System volume and mute settings were untouched.

CPAL wrote 24,000 stereo frames at 48,000 Hz. From stream construction to the first callback writing signal took 67.598 ms. From the play call alone it took 10.559 ms. The callback span was 479.819 ms. Buffer preparation precedes the output measurement, so adding those numbers to network latency would be misleading. No microphone, acoustic loopback or speaker-onset measurement was used.

## Scope

The live test covers stream startup and a short decode. It does not verify playback of the entire piece, switching after a midstream failure or continued playback when the shared CDN is unavailable.
