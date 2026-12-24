# Changelog

## 0.4.0 (2026-12-24)

* Set up a player in one chain with `Player::builder()`, including catalogs, YouTube, lyrics, covers, preloading, crossfade and volume.
* Fetch songs that no catalog has from YouTube with the optional `youtube` feature. YouTube gives some sessions only the start of each song. The player then shows the official widget.
* Find artists and albums with `player.find_artists` and `player.find_albums`. An artist page has the image, fans, top songs, albums, related artists and a biography.
* Play whole albums and artist songs. A song known only by name, such as `Hit::song(artist, title)`, is looked up with every provider.
* Show covers with `state.cover_url`, find missing ones with `.covers()`, list choices with `player.find_covers` and change the size with `image_url`.
* Show lyrics with `player.set_lyrics(true)`. Synced lines come from LRCLIB or a `.lrc` file, plain text from YouTube Music. `state.lyric_line()` is the line sung right now.
* Choose when the next track is loaded with `player.set_preload`, and open any song in advance with `player.prepare`. By default the next track is ready ten seconds early.
* Edit the queue with `play_next`, `move_item`, `remove` and `shuffle` while music plays.
* Run any request from a UI without an async runtime through `Lookup`.
* Jump within catalog songs through HTTP ranges instead of decoding everything before the position again. Custom streams can implement `AudioStream::seek_to`.
* Start the next source alongside one that takes longer than 2.5 seconds. Register any provider for missing songs with `Framework::register_fallback`.
* Resume dropped downloads, reopen a broken stream when there is no other source, skip damaged packets and continue on the default output after a device is lost.

**Update from 0.3.0.** `Track` and `Hit` have the new fields `album` and `cover_url`. Add `..Default::default()` where you build them. `PlayerError` has a new `Registration` variant.

See the [v0.4.0 setup guide](https://github.com/glyphmusic/framework/blob/v0.4.0/README.md#build-a-player) and the [artist](https://github.com/glyphmusic/framework/blob/v0.4.0/examples/artist.rs), [lyrics](https://github.com/glyphmusic/framework/blob/v0.4.0/examples/lyrics.rs) and [YouTube](https://github.com/glyphmusic/framework/blob/v0.4.0/examples/youtube.rs) examples.

## 0.3.0 (2026-12-15)

* Build a music app with one background `Player`. Play local files, manage a queue and control repeat, seek and volume without setting up an async runtime or audio callback.
* Bind the UI to snapshots of the current track, playback position, spectrum, search results and errors.
* Enable `app` to search four built-in catalogs. Start playback from an early result and use matching sources that arrive later for automatic recovery.
* Crossfade consecutive files and PCM streams with automatic preloading and up to 20 seconds of overlap.
* Play official YouTube and SoundCloud widgets in the same queue. Host them in your app or use the visible standalone player. Transitions involving widgets run without overlap.

See the [v0.3.0 setup guide](https://github.com/glyphmusic/framework/blob/v0.3.0/README.md#build-a-player) and [player example](https://github.com/glyphmusic/framework/blob/v0.3.0/examples/player.rs).

## 0.2.0 (2026-12-15)

* Add the optional Glyph Apps audio engine, native playback controls, decoding and a searchable catalog for resolved tracks.
* Apply Glyph's equalizer and 32-band spectrum analyzer to PCM playback across source switches.
* Decode streams and previews to 48 kHz stereo PCM with the Glyph decoder. Existing online adapters retain their own decoders.

Enable `features = ["engine"]` on the [v0.2.0 dependency](https://github.com/glyphmusic/framework/blob/v0.2.0/README.md#embed-the-library). See the [audio engine guide](https://github.com/glyphmusic/framework/blob/v0.2.0/README.md#glyph-audio-engine) for playback and platform requirements.

## 0.1.0 (2026-12-15)

First standalone release of Glyph Framework for Rust.

* Search catalogs concurrently, page through results and update merged recordings as providers respond.
* Match ISRCs, primary artist credits and title variants while keeping live, remix and speed variants separate.
* Choose a source explicitly or rank full recordings by provider priority. Preview and metadata results stay out of automatic playback.
* Stream signed 16-bit PCM with frame-aligned recovery and optional warm standby.
* Enable the online feature for Wikimedia Commons, Openverse, Internet Archive and Incompetech. The default build needs no HTTP client or audio device.

Install from the [tagged README](https://github.com/glyphmusic/framework/blob/v0.1.0/README.md#embed-the-library).
