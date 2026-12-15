# Changelog

## Unreleased

* Crossfade consecutive files and PCM streams with automatic preloading, synchronized volume ramps and a shared pause control.
* Play official YouTube and SoundCloud widgets from the same queue, including ranked provider hits. Host the widget in an app window or use the visible standalone player.
* Add a background `Player` with local file playback, playlist controls, automatic queue advancement, repeat, seek, volume and UI snapshots including spectrum and errors.
* Enable `app` for a player with four built-in online catalogs. Keep showing incremental results during playback and use late matching sources for automatic recovery.
* Run the [player example](examples/player.rs) without an application-owned async runtime or audio callback.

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
