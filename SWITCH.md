# Switching sources during playback

**Recording.** [Monkeys Spinning Monkeys](https://incompetech.com/music/royalty-free/index.html?isrc=USUAN1400011) by Kevin MacLeod ([Incompetech](https://incompetech.com/)), [Creative Commons Attribution 4.0](https://creativecommons.org/licenses/by/4.0/). The [Internet Archive copy](https://archive.org/details/monkeys-spinning-monkeys) credits the same recording. The example uses original MP3 streams. For the output check it shortens, downmixes, attenuates and resamples an excerpt. The SDK and reports contain no music files.

## Live results

On December 12, 2026 the SDK switched between two independent HTTPS hosts in both directions. The read error and premature end were deliberately injected in the test adapter. Audio, decoding, provider selection, transfer and recovery were live. Each case was run once per mode on Windows x86-64 with Rust 1.98.1 in release mode.

| Direction | Trigger | Resume frame | Position | Open on failure | Synchronized standby | Unequal samples in either run |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Incompetech to Internet Archive | Read error | 2,734,323 | 62.002789 s | 5,661.343 ms | 0.462 ms | 0 |
| Internet Archive to Incompetech | Early EOF | 3,263,917 | 74.011723 s | 16,465.141 ms | 0.360 ms | 0 |

The clock starts when the SDK has detected the failure and ends when the next aligned block is ready. It excludes any wait before an error or timeout is detected, device buffering and acoustic latency. A synchronized standby transfers and decodes a second stream ahead of failure. Its timing cannot be interpreted as the cost of a new network connection. The [cold run](switch-cold.csv) was captured before adding standby. The [warm run](switch-warm.csv) used the device option. These single observations demonstrate continuity on this recording. They are not network latency guarantees.

### How position was checked

The example first decodes an uninterrupted reference from the artist. It then pulls the same piece through the SDK with both adapters registered and requires the expected merged hit. Each initial source stops at an exact frame within a block. The test only continues calling `Playback::next_chunk`. The SDK chooses the backup internally.

At 44,100 Hz stereo, the test compares both channels of every frame from the beginning of the track through two seconds past each cut. That covers 2,822,523 frames in the first direction and 3,352,117 in the other. It asserts the source IDs, reason for switching, position and a non-silent continuation. The CSV records recovery and the time until two seconds of replacement audio were ready, both in microseconds.

The device check played four seconds of queued primary audio and one second from the replacement on the Windows default output. It started the output callback before provoking the read error. The callback received 240,000 frames at 48 kHz and counted **zero missing frames**. This checks buffer availability at the switch. No microphone or acoustic loopback was used.

## Reproduce

From the crate directory, choose one of the following commands. The first two do not open the sound device. The device option plays a quiet five-second excerpt, capped at 1.5% peak. Warm and device runs consume the primary at playback speed until each cut and take a little over two minutes.

```sh
cargo run --release --locked --features online --example switch -- cold
cargo run --release --locked --features online --example switch -- warm
cargo run --release --locked --features device --example switch -- device
```

All modes require network access. CSV goes to standard output. Credits and device counters go to standard error. Results can vary with bandwidth, server availability, CPU load and the operating system. The example refuses to report success if the named recording, formats, position, source change or PCM comparison are wrong.

## SDK behavior and limits

- A merged hit retains its ranked alternatives. For immediate playback with a pending search, use `start_following(search, row)`. The SDK keeps collecting alternatives for that row without switching away from a healthy stream.
- `position_frames()` counts complete frames delivered to the consumer, not wall time. Preserve already queued audio in your output layer. The next block begins at the first frame that has not been delivered.
- Read errors, malformed PCM and read timeouts trigger recovery. If backups exist, EOF more than one second before a known duration is also treated as failure. Unknown lengths and normal ending tolerance avoid restarting finished tracks. Set `read_timeout` below the available output buffer if you need to bridge a stalled connection.
- By default a newly opened source is advanced to the cursor. An adapter may implement exact `AudioStream::seek_to_frame`. The built-in HTTP decoders advance by decoding and discarding the prefix. This costs more for late cuts. A provider whose recovery exceeds its configured startup timeout is skipped.
- `enable_standby()` opts in to one additional stream. Its decoder follows the playhead with bounded buffering. If the backup falls behind, the caller can still have to wait. Typical clients should budget for extra bandwidth and choose a suitable output buffer.
- Replacement blocks must match sample rate and channel count. Alignment assumes recordings have the same starting point and timeline. Different edits, padding or lead-in silence are not corrected by audio fingerprinting. Exact sample equality here applies to the two tested copies.
- The artist adapter uses a four-track index. The archive adapter searches single-track public CC BY 4.0 items and rejects ambiguous originals or restricted items on open. The two Wikimedia-backed adapters from the [previous startup tests](LIVE.md) remain available.
