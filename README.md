# Glyph Framework

[![CI](https://github.com/glyphmusic/framework/actions/workflows/ci.yml/badge.svg)](https://github.com/glyphmusic/framework/actions/workflows/ci.yml) [Release notes](CHANGELOG.md)

A Rust music SDK with a background player for apps. Bind your UI to one snapshot and send commands from button handlers. Glyph handles the runtime, search, decoding, buffering, audio output, source recovery and queue transitions.

## Build a player

Add Glyph Framework v0.3.0 to your app's Cargo manifest. The `app` feature includes the player and all four online catalogs.

```toml
[dependencies]
glyph-framework = { git = "https://github.com/glyphmusic/framework", tag = "v0.3.0", features = ["app"] }
```

Keep a `Player` in your app state. The handle can be cloned for other windows. A local player needs only the `engine` feature.

```rust
use glyph_framework::{Player, PlayerError};

fn open_file() -> Result<Player, PlayerError> {
    let player = Player::new()?;
    player.set_volume(0.25);
    player.play_file("recording.wav");
    Ok(player)
}
```

For search and streaming, create the player with `Player::online()?` instead. It registers all four [built-in catalogs](#independent-sources-and-automatic-recovery). A search sends the query to those providers. To choose a subset or supply your own providers, call `sdk.player()?` on a configured `Framework`.

```rust
use glyph_framework::{Hit, Player};

fn on_search(player: &Player, query: &str) {
    player.search(query);
}

fn on_track_clicked(player: &Player, hit: &Hit) {
    player.play(hit);
}

fn render(player: &Player) {
    let state = player.state();
    for hit in &state.search.hits {
        println!("{} / {}", hit.artist, hit.title);
    }
    if let Some(track) = state.current() {
        println!("{} {:?} {:?}", track.title(), state.status, state.position);
    }
    if let Some(error) = &state.error {
        eprintln!("{error}");
    }
}
```

Use the builder to switch on more in one place. `youtube()` needs the [`youtube` feature](#songs-from-youtube).

```rust
use glyph_framework::{Player, PlayerError, Preload};
use std::time::Duration;

fn open_player() -> Result<Player, PlayerError> {
    Player::builder()
        .online()                       // catalogs, lyrics, artists and covers
        .app_name("MyApp/1.0")          // how your app introduces itself
        .youtube()                      // songs that no catalog has
        .lyrics()                       // load lyrics for every track
        .covers()                       // find missing covers
        .preload(Preload::Immediately)  // instant skipping
        .crossfade(Duration::from_secs(4))
        .volume(0.5)
        .build()
}
```

Read `state()` on each render or use `subscribe()` for a Tokio watch receiver. Commands return immediately. The next snapshot reflects the change. Search results arrive incrementally, with `search.pending` and per-provider `search.errors`. A new search cancels the last query. Playing an early hit keeps listening for matching backups from that search until it finishes or is replaced. The UI can keep displaying results while music plays.

| UI action | Player call |
| --- | --- |
| Play or pause | `player.toggle()`, `player.pause()`, `player.resume()` |
| Start a playlist | `player.play_queue(&state.search.hits)` |
| Append a song or file | `player.enqueue(hit)`, `player.enqueue(QueueItem::File(path))` |
| Navigate | `player.previous()`, `player.next()`, `player.play_at(index)` |
| Scrub | `player.seek(Duration::from_secs(30))` |
| Repeat | `player.set_repeat(Repeat::One)`, `Repeat::All` or `Repeat::Off` |
| Crossfade | `player.set_crossfade(Duration::from_secs(4))` |
| Play an official widget | `player.play(Embed::youtube(video_id))` or `player.play(Embed::soundcloud(track_url))` |
| Edit the queue | `player.play_next(hit)`, `player.move_item(from, to)`, `player.remove(index)`, `player.shuffle()` |
| Prepare a song on hover | `player.prepare(hit)` |
| Preload the next track | `player.set_preload(Preload::Immediately)`, `Preload::Ahead(duration)` or `Preload::Off` |
| Show lyrics | `player.set_lyrics(true)`, then read `state.lyrics` and `state.lyric_line()` |
| Play a song known by name | `player.play(Hit::song(artist, title))` |
| Find artists and albums | `player.find_artists(query)`, `player.find_albums(query)` |
| Open an artist or album | `player.artist(name)`, `player.album_songs(&album)` |
| Show and pick covers | `state.cover_url`, `player.find_covers(&hit)` |
| Stop and clear the queue | `player.stop()` |

Use `state.queue`, `index`, `duration`, `volume`, `source` and the 32 values in `spectrum` for the player view. Position follows frames consumed by the mixer. Hardware latency is additional. Files use the filename as the title and seek through the Glyph decoder. Built-in catalogs and YouTube jump to the requested position with HTTP ranges. MP3 files are still downloaded up to that point. Custom streams without `AudioStream::seek_to` reopen and decode up to it. If the output device disappears, playback continues on the default device. A failed track remains selected with `Status::Failed` and `state.error`. Call `resume()` to retry or `next()` to skip. Dropping the last handle stops playback.

The [player example](examples/player.rs) plays local files and optional widgets in order without an app runtime.

```sh
cargo run --locked --features engine --example player -- first.wav second.mp3
cargo run --locked --features engine --example player -- first.wav second.mp3 --youtube M7lc1UVf-VE
```

| Cargo features | What you get |
| --- | --- |
| Default | Search, ranking and PCM recovery with your own providers, no HTTP or device dependency |
| `engine` | `Player`, local playback, custom catalogs, Glyph decoding, EQ, spectrum and the native controller |
| `online` | Four catalog adapters, HTTPS streaming and PCM decoding |
| `app` | `engine` and `online` together, including `Player::online()` |
| `youtube` | `online` plus the YouTube provider. Add it to `app` for `Player::online_with_youtube()` |
| `device` | `online` and short audio diagnostics for the live examples |

The managed player sends PCM through Glyph's equalizer and analyzer to the default output. Use the native controller below for manual gapless preloading, output selection and native effects. The [platform requirements](#glyph-audio-engine) apply to both players. Supply authorized local files and observe each catalog's credit and license requirements.

## Preloading

By default the next track is found, opened and buffered ten seconds before the current one ends. `Preload::Immediately` does this as soon as the current track plays, so skipping starts without a wait. It opens one extra connection per track, even for tracks nobody plays. `Preload::Off` prepares a track only for a crossfade. `state.next_ready` is the queue index that can start at once.

`player.prepare(item)` opens any single song in advance, for example while the pointer rests on a search result. Playing the same item within two minutes uses that connection. In one live check with a catalog MP3, playback began 7 ms after the click instead of 664 ms.

## Artists, albums and covers

These calls return a `Lookup` at once and work in the background. Keep it in your view and read `get()` on each render. In async code use `ready().await`, in a command line tool `wait()`. Dropping it cancels the work.

```rust
use glyph_framework::{ArtistPage, Lookup, Player};

struct ArtistView {
    page: Lookup<Option<ArtistPage>>,
}

fn open_artist(player: &Player, name: &str) -> ArtistView {
    ArtistView { page: player.artist(name) }
}

fn render_artist(player: &Player, view: &ArtistView) {
    match view.page.get() {
        None => println!("Loading"),
        Some(Err(error)) => println!("{error}"),
        Some(Ok(None)) => println!("Artist not found"),
        Some(Ok(Some(page))) => {
            println!("{} {:?}", page.artist.name, page.artist.image_url);
            if let Some(biography) = &page.biography {
                println!("{} ({})", biography.text, biography.url);
            }
            for album in &page.albums {
                println!("{} {:?}", album.title, album.cover_url);
            }
            // On a click. The songs play like any search result.
            player.play_queue(&page.top_songs);
        }
    }
}
```

An `ArtistPage` has the image, number of fans, top songs, albums (newest first), related artists and a short biography. `player.artist(name)` accepts only an exact name apart from case, accents and punctuation. Open a result of `find_artists` or a related artist with `player.artist_page(&artist)`.

Songs from an artist or album have no source yet. On playback Glyph searches every registered provider for the same recording and starts the first match. Most commercial music is only found with [YouTube](#songs-from-youtube) or your own provider.

With `.covers()` or `player.set_find_covers(true)`, `state.cover_url` is filled for tracks without a cover or with only a video still. `player.find_covers(&hit)` lists all matches for a cover picker. `image_url(url, ImageSize::Small)` turns a cover or artist image into another size.

| Service in `online` | Supplies |
| --- | --- |
| `Deezer` | Artists, images, fans, albums, songs and covers. Metadata only, no audio |
| `ITunes` | Covers, about 20 requests a minute |
| `MusicBrainz` | Covers from the Cover Art Archive, one request a second. Often slow |
| `Wikipedia` | Biographies in the language set with `.language("de")`, else in English. Link the article, the text is CC BY-SA |

`.online()` registers all four. None needs a key, but each has terms of use, and images belong to their owners. Check them before you ship, especially in a commercial app. For your own service implement `InfoProvider` and call `sdk.register_info(service)`. The [artist example](examples/artist.rs) prints a whole page.

```sh
cargo run --locked --features app --example artist -- "Artist" de
```

Any other request runs the same way without a runtime, such as `player.lookup(|sdk| async move { sdk.lyrics(&hit).await })`.

## Lyrics

With `.lyrics()` or `player.set_lyrics(true)`, the player loads lyrics for the current and the preloaded track.

```rust
use glyph_framework::{LyricsState, PlayerState};

fn render_lyrics(state: &PlayerState) {
    match &state.lyrics {
        LyricsState::Found(lyrics) if lyrics.synced.is_empty() => println!("{}", lyrics.text()),
        LyricsState::Found(lyrics) => {
            let current = lyrics.line_at(state.position);
            for (i, line) in lyrics.synced.iter().enumerate() {
                let mark = if Some(i) == current { ">" } else { " " };
                println!("{mark} {}", line.text);
            }
        }
        LyricsState::Loading => println!("Loading lyrics"),
        LyricsState::Missing => println!("No lyrics"),
        LyricsState::Failed(error) => println!("{error}"),
        LyricsState::Off => {}
    }
}
```

| Source | Lyrics |
| --- | --- |
| `online::LrcLib` | Synced or plain, registered by `.online()`. Sends artist, title and length to [LRCLIB](https://lrclib.net). Use `LrcLib::with_user_agent("MyApp/1.0")` to identify your app |
| `online::YouTube` | Plain, for songs with a YouTube source. Show the supplier in `lyrics.credit` |
| Local files | `song.lrc` next to `song.mp3` |
| Your own | Implement `Provider::lyrics` for a catalog, or `LyricsProvider` and `sdk.register_lyrics(service)` |

All sources are asked at the same time. The first synced text wins, then plain text in registration order. Without a player, call `sdk.lyrics(&hit).await?` or run the [lyrics example](examples/lyrics.rs). Lyrics are usually protected by copyright. Check that your app may show them.

## Songs from YouTube

`online::YouTube` finds songs through YouTube Music's search and resolves their audio with [r-dlp](https://github.com/glyphmusic/r-dlp). It needs no account, API key or external program and saves no media file. The feature is separate from `app`, so nothing contacts YouTube unless you enable and register it.

```toml
glyph-framework = { git = "https://github.com/glyphmusic/framework", branch = "main", features = ["app", "youtube"] }
```

`Player::online_with_youtube()?` and `.youtube()` in the builder register it as a fallback. For your own provider list, choose one of these.

* `sdk.register_fallback(YouTube::new()?, config)?` fetches only what is missing. A search asks YouTube only while no playable hit has the full title from the query, once the catalogs have finished or taken 800 ms. If every known source of a hit fails to start, the same recording is looked up there too. `Hit::song(artist, title)` from your own library is looked up everywhere.
* `sdk.register(YouTube::new()?, config)?` searches YouTube every time.

`register_fallback` accepts any provider. Fallbacks always rank behind regular providers. YouTube gives some anonymous sessions only the first megabyte of each song. The provider checks this before playback and reports the source as failed. If direct audio is unavailable, the managed player shows the official YouTube widget instead, without crossfade, equalizer or spectrum. PCM callers get a `StartError`. The provider has no native URL for `PlayerController`, live streams are left out and only the first search page has results. YouTube can change its private endpoints at any time. You are responsible for the rights to the music and for following YouTube's terms.

The [YouTube example](examples/youtube.rs) searches, decodes one minute and checks that a direct jump lands on exactly the same samples.

```sh
cargo run --locked --features youtube --example youtube -- "artist title"
```

## Crossfade and embeds

The `engine` and `app` features both support mixed queues. Use the same buttons for files, catalog hits and official widgets.

```rust
use glyph_framework::{Embed, Player, QueueItem};
use std::time::Duration;

fn start_mix(player: &Player, video_id: &str, track_url: &str) {
    player.set_crossfade(Duration::from_secs(4));
    player.play_queue([
        QueueItem::File("first.wav".into()),
        QueueItem::File("second.flac".into()),
        Embed::youtube(video_id).into(),
        Embed::soundcloud(track_url).into(),
    ]);
}
```

Crossfade defaults to off. While a PCM track with a known duration plays, Glyph prepares one successor shortly before the overlap, see [Preloading](#preloading). The gain ramps follow the incoming audio frames. Pause, resume and volume apply to both songs. `state.index` switches to the incoming song and `state.fading_from` identifies the outgoing song during the overlap. The maximum is 20 seconds, shortened for short songs or late starts. Set `Duration::ZERO` to disable future overlaps. An unknown end time or a successor that is still loading gives a sequential transition.

For one widget, call `player.play_embed(ProviderId::YouTube, video_id)` with `ProviderId` from `glyph_framework::engine`. You can also use `player.enqueue(Embed::soundcloud(track_url).with_metadata(title, artist))`. YouTube accepts video IDs and HTTPS links. SoundCloud accepts numeric track IDs and HTTPS links. Registered full-playback providers can supply `PlaybackSource::Embed` from `engine_track` in the same ranked search as other recordings. Built-in searches keep their existing catalogs.

Widgets play visibly through the official YouTube IFrame or SoundCloud Widget API. Their audio stays inside the widget, so transitions involving a widget run in sequence and its spectrum stays at zero. Use `state.embed` to identify the active widget. Its reported position, duration, pause and end events update the normal state and queue. Playback depends on provider availability, embedding permissions and autoplay rules.

By default Glyph opens a mini-player on Windows or a visible browser page where needed. For a child webview on Windows or macOS, call `player.attach_embed_host(parent)?` on your UI thread before the first widget, keep the parent alive and call `player.set_embed_bounds(x, y, width, height)` when layout changes. On macOS call `player.pump_embed()` each frame on that thread.

## Glyph audio engine

The optional `engine` feature uses the same [glyph-audio and glyph-protocol revision as Glyph Apps v0.19.3](https://github.com/glyphmusic/apps/tree/b00296cbfdf51eb91ef00adc7fe48052bbc6247b/crates/glyph-audio). Add `features = ["engine"]` to the [Cargo dependency](#embed-the-library) to enable it. Linux builds need ALSA development headers and pkg-config. Windows embeds need WebView2.

The [engine example](examples/engine.rs) registers a cached recording, looks it up and either measures its spectrum without a device or plays it through the Glyph player.

```sh
cargo run --locked --features engine --example engine -- recording.wav
cargo run --locked --features engine --example engine -- recording.wav play
```

Register an `engine::Catalog` of trusted `EngineTrack` values or implement `Provider::engine_track` to resolve IDs on demand. Only supply authorized paths and URLs. Keep opaque IDs separate from paths. Use a separate provider for previews.

* **Native playback.** Create one `engine::PlayerController`, then call `sdk.engine_track(source).await?.load(&player)`. Call `preload(&player)` on the next item for gapless playback. The controller handles play, pause, seek, output devices, crossfade, volume, EQ, effects and spectrum. Watch `player.events()` for playback errors and track changes. Your app advances this queue. The controller does not use the SDK's PCM recovery loop.
* **PCM with automatic recovery.** The default provider implementation uses Glyph's decoder for streams and previews, producing 48 kHz stereo. Embeds require the visible native player. The decoder runs on a blocking worker with a bounded queue. Dropping playback closes the queue. An in-flight blocking read can finish after cancellation.
* **Existing adapters.** The four online catalogs retain their own HTTP validation and decoding. They support PCM processing but do not expose native URLs. Call `playback.enable_processing()` on any PCM session to apply the shared Glyph EQ and read 32 bands from `playback.spectrum()` after each chunk. Configure process-wide EQ with `engine::eq::set(true, gains_db)`. Leave processing off for unmodified samples.

This checkout pins Glyph's multichannel AAC decoder. Cargo only applies patches from the root workspace. Applications needing that decoder should copy the `[patch.crates-io]` entry from [Cargo.toml](Cargo.toml) into their root manifest.

## Independent sources and automatic recovery

`Catalog::Incompetech` streams from the artist's site using a local index of four authorized Kevin MacLeod tracks. `Catalog::InternetArchive` searches the Internet Archive API for public CC BY 4.0 audio items, checks the license again at open and accepts one unambiguous original MP3. Media redirects stay on HTTPS under archive.org. Neither provider relies on Wikimedia. Credit artists and link the applicable license in your app.

The [switch example](examples/switch.rs) plays **[Monkeys Spinning Monkeys](https://incompetech.com/music/royalty-free/index.html?isrc=USUAN1400011) by Kevin MacLeod** from Incompetech and the [Internet Archive](https://archive.org/details/monkeys-spinning-monkeys), licensed under [CC BY 4.0](https://creativecommons.org/licenses/by/4.0/). The output check uses a shortened, attenuated, downmixed excerpt. See [measurements and limitations](SWITCH.md).

```sh
cargo run --release --locked --features online --example switch -- warm
cargo run --release --locked --features online --example switch -- cold
```

With either mode, just keep reading `playback.next_chunk().await?`. The default opens the next source on failure. Calling `playback.enable_standby()` starts one extra stream and decoder for faster recovery. The cost is additional bandwidth and CPU. Both modes count complete frames across channel boundaries. They recover on read errors, a read timeout, malformed PCM or EOF more than one second before a known end when alternatives exist. `playback.switches` reports the trigger, old and new sources, frame number and recovery time.

```rust
use glyph_framework::{Framework, Playback, ProviderConfig};
use glyph_framework::online::{Catalog, OnlineProvider};

async fn start_recording() -> Result<Playback, Box<dyn std::error::Error>> {
    let mut sdk = Framework::default();
    for (catalog, priority) in [(Catalog::Incompetech, 1), (Catalog::InternetArchive, 2)] {
        sdk.register(OnlineProvider::new(catalog)?, ProviderConfig {
            priority,
            start_timeout: std::time::Duration::from_secs(30),
            ..Default::default()
        })?;
    }
    let mut search = sdk.search("Monkeys Spinning Monkeys");
    while let Some(event) = search.next().await {
        for row in event.changed? {
            if search.hits()[row].artist == "Kevin MacLeod" {
                let mut playback = sdk.start_following(search, row).await?;
                playback.enable_standby();
                return Ok(playback);
            }
        }
    }
    Err("recording unavailable".into())
}
```

`start_following` takes ownership of an unfinished search. Matching sources arriving after playback starts join the backup list on subsequent reads. Use `start_from_search` if you need to keep the search yourself, or `start` with a merged hit for a fixed set of providers.

## Live search and playback

```sh
cargo run --locked --release --features online --example live -- 1
```

This makes real network requests to the Wikimedia Commons and Openverse APIs. The [live example](examples/live.rs) checks the two known IDs of a [CC0 Chopin recording](https://commons.wikimedia.org/wiki/File:Frederic_Chopin_Piano_Sonata_No.2_in_B_flat_minor_Op35_-_III_Marche_Funebre.ogg). It verifies at least two seconds of decoded PCM and checks for a signal. It runs immediate startup, ranked startup and a forced deadline on the preferred source. Each round makes three searches against both catalogs. Use 1 to 10 rounds and respect the [Openverse API terms](https://docs.openverse.org/terms_of_service.html). See [live measurements](LIVE.md).

For a separate **audible** check, this command plays up to half a second on the default output with a short fade and a peak capped at 1.5% of full scale. It leaves system volume and mute settings alone.

```sh
cargo run --locked --release --features device --example live -- device
```

To use the adapters in your own app, enable `features = ["online"]` on the [Cargo dependency](#embed-the-library). Register `OnlineProvider::new(Catalog::Commons)?` and `OnlineProvider::new(Catalog::Openverse)?` from `glyph_framework::online`. Enable I/O and time on your Tokio runtime. Both adapters require HTTPS. Commons selects CC0 files with an official MP3 rendition. Openverse selects CC0 Ogg originals from Commons. They share a media host.

The adapters search the first ten results per API, filter on the license metadata and remember the most recent 128 eligible IDs each. If an ID expires from that list, search again. The decoder reads incrementally through bounded queues. Dropping playback stops the HTTP task and closes the decoder queues. No media file is saved. Verify rights on the original record before using other media.

## Offline examples and regression tests

From the directory containing `Cargo.toml`, use a current stable Rust toolchain.

```sh
cargo test --locked --all-targets
cargo run --locked --release --example demo
cargo run --locked --release --example measure -- 50 > trials.csv
```

With the dependencies cached, add `--offline` immediately after `test` or `run`. The [demo](examples/demo.rs) prints each update, deliberately times out the preferred source, and reads the first PCM block from the backup. The [measurement report](MEASUREMENTS.md) explains the clocks, the simulated delays and the included [raw trials](measurements.csv).

## Embed the library

For the lower-level search and PCM API, pin the Git tag in your Cargo manifest. For managed playback, see [Build a player](#build-a-player). Read the installed version from `glyph_framework::VERSION`.

```toml
[dependencies]
glyph-framework = { git = "https://github.com/glyphmusic/framework", tag = "v0.3.0" }
tokio = { version = "1", features = ["rt", "macros", "time"] }
```

Implement [`Provider`](src/lib.rs) for each authorized catalog. Use the re-exported `#[glyph_framework::async_trait]` on both adapter traits. Search supplies provider-local IDs and metadata. Opening an ID returns an [`AudioStream`](src/playback.rs) owned by that adapter. The [example adapters](examples/common/mod.rs) show the complete contract.

```rust
use glyph_framework::{Framework, Playback, Provider, ProviderConfig};
use std::time::Duration;

async fn play_first(
    provider: impl Provider + 'static,
    backup: impl Provider + 'static,
    query: &str,
) -> Result<Option<Playback>, Box<dyn std::error::Error>> {
    let mut sdk = Framework::default();
    sdk.register(provider, ProviderConfig {
        priority: 10,
        search_timeout: Duration::from_secs(2),
        start_timeout: Duration::from_secs(3),
    })?;
    sdk.register(backup, ProviderConfig { priority: 20, ..Default::default() })?;

    let mut search = sdk.search(query);
    while let Some(event) = search.next().await {
        match event.changed {
            Ok(rows) => for row in rows {
                let hit = &search.hits()[row];
                println!("row {row}  {} / {}", hit.artist, hit.title);
            },
            Err(error) => eprintln!("{} failed  {error}", event.provider),
        }
    }

    match search.hits().first() {
        Some(hit) => Ok(Some(sdk.start(hit).await?)),
        None => Ok(None),
    }
}
```

This example displays rows immediately and waits for every provider before choosing a source for the first row. For early playback call `sdk.start_from_search(&mut search, row).await` inside the loop. It tries known sources immediately. On failure it consumes further events and tries newly discovered IDs on the same row. Other rows remain accessible via `search.hits()`. Use `sdk.start(hit)` for a fixed snapshot. Continue reading `playback.next_chunk().await?` until it returns `None`. The caller owns audio output.

## Source selection and paging

Use `sdk.search_page(query, 1)` for the second page. Each page has its own rows. Commons, Internet Archive and Openverse request ten items before license and format filtering. Incompetech and custom adapters without paging return empty batches after page zero.

A provider can report `Capabilities::MetadataOnly`, `Preview` or `FullPlayback` (the default). All three contribute search results. Only full recordings participate in automatic startup, standby and recovery. Use `sdk.capabilities(&source.provider)` to label the choices in a picker. Calling `sdk.start_exact(source).await` opens that ID alone, including a preview when explicitly chosen. Metadata-only sources cannot be opened.

Call `sdk.set_priority("commons-mp3", 1)` to change the order for future starts. Equal priorities retain the original registration order. A running playback session keeps its existing order.

## Behavior and limits

- **Search.** Use a Tokio runtime with timers enabled. Every provider runs as a separate task. Each produces one completion, including an empty batch, error or timeout. Update the indicated row indices in place. Indices stay valid for this search only. Dropping the search cancels unfinished tasks. Blank queries do no work.
- **Matching.** Repeated provider and track ID pairs are ignored. Equal, well-formed ISRCs match first. Otherwise the primary artist and title must normalize to the same nonempty keys. Guest credits, common remaster suffixes and bracketed presentation labels are ignored. Live, remix, acoustic and speed variants stay distinct. Normalization uses Unicode decomposition and lowercase, removes combining marks and apostrophes, folds ß to ss and collapses punctuation and whitespace. Version words such as “live” remain significant. Conflicting ISRCs block a text match. Known durations must be within 3 seconds of the row's first known duration. Missing durations allow a text match. First-seen display text stays fixed. Missing metadata and similar names can still cause ambiguous matches.
- **Playback.** Lower priority numbers win. Ties follow registration order. If a provider has not delivered audio after 2.5 seconds, the next one starts alongside and the first to deliver wins. A dropped download resumes where it stopped. Without another source, a broken stream is opened again at the same frame. Each provider's IDs are tried in arrival order under one shared startup deadline. Errors, timeouts, premature EOF or malformed PCM cause fallback. `Playback.failed_attempts` and `StartError.attempts` retain the ordered failures. A successful start buffers the first complete PCM block and returns it exactly once.
- **Limits.** Adapters must use cancellable async operations. A blocking call can prevent timers from running. Recovery requires matching sample rate and channel count. Frame alignment assumes the same recording and time origin. The SDK cannot correct edits, different lead-in silence or codec padding. Audio device checks measure the output callback. They cannot measure the time when sound reaches a listener.

## Reference

The SDK follows the provider capabilities, paged search, recording matching and source selection in [Glyph Apps v0.19.3](https://github.com/glyphmusic/apps/tree/b00296cbfdf51eb91ef00adc7fe48052bbc6247b/crates/glyph-core/src). It has its own PCM API and four optional catalogs. App accounts, persistent mappings, library sync and the app's complete provider collection are outside this crate. Releases are distributed on GitHub. Cargo registry publication is disabled.
