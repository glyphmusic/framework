# Changelog

## Unreleased

* Add the optional Glyph Apps audio engine, native playback controls, decoding and a searchable catalog for resolved tracks.
* Apply Glyph's equalizer and 32-band spectrum analyzer to PCM playback across source switches.

## 0.1.0 (2026-12-15)

First standalone release of Glyph Framework for Rust.

* Search catalogs concurrently, page through results and update merged recordings as providers respond.
* Match ISRCs, primary artist credits and title variants while keeping live, remix and speed variants separate.
* Choose a source explicitly or rank full recordings by provider priority. Preview and metadata results stay out of automatic playback.
* Stream signed 16-bit PCM with frame-aligned recovery and optional warm standby.
* Enable the online feature for Wikimedia Commons, Openverse, Internet Archive and Incompetech. The default build needs no HTTP client or audio device.

Install from the [tagged README](https://github.com/glyphmusic/framework/blob/v0.1.0/README.md#embed-the-library).
