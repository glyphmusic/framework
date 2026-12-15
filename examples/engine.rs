//! Use a cached recording to exercise Glyph playback without network access.
use glyph_framework::{
    engine::{
        Catalog, EngineTrack, PlaybackSource, PlayerController, PlayerEvent, ProviderId, Track,
    },
    Capabilities, Framework, ProviderConfig,
};
use std::time::Duration;

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let path = std::env::args()
        .nth(1)
        .ok_or("expected an audio file path")?;
    let path = std::fs::canonicalize(path)?;
    let source = ProviderId::Archive;
    let item = EngineTrack {
        track: Track {
            id: "cached-recording".into(),
            source,
            title: "Recording".into(),
            artist: "Example".into(),
            album: None,
            duration_ms: None,
            cover_url: None,
            isrc: None,
            permalink: None,
            external_ids: Default::default(),
            explicit: false,
            explicit_rating: None,
            popularity: None,
        },
        source: PlaybackSource::Stream {
            provider: source,
            url: path.to_str().ok_or("expected a UTF-8 path")?.to_owned(),
            mime: None,
        },
    };
    let mut sdk = Framework::default();
    sdk.register(
        Catalog::new("cached", Capabilities::FullPlayback, [item])?,
        ProviderConfig::default(),
    )?;
    let mut search = sdk.search("recording");
    let row = search.next().await.ok_or("no provider")?.changed?[0];
    let hit = &search.hits()[row];
    if std::env::args().nth(2).as_deref() == Some("play") {
        let player = PlayerController::new()?;
        let events = player.events();
        player.set_volume(0.15);
        sdk.engine_track(&hit.sources[0]).await?.load(&player);
        loop {
            match events.recv_timeout(Duration::from_secs(30)) {
                Ok(PlayerEvent::Ended) => break,
                Ok(PlayerEvent::Error(message)) => return Err(message.into()),
                Ok(_) => {}
                Err(_) if player.state().status == glyph_framework::engine::Status::Playing => {
                    continue
                }
                Err(err) => return Err(err.into()),
            }
        }
    } else {
        let mut playback = sdk.start(hit).await?;
        playback.enable_processing();
        let mut peak = 0.0_f32;
        while let Some(chunk) = playback.next_chunk().await? {
            assert_eq!((chunk.sample_rate_hz, chunk.channels), (48000, 2));
            peak = playback.spectrum().into_iter().fold(peak, f32::max);
        }
        println!(
            "{} stereo frames at 48 kHz, peak band {peak:.3}",
            playback.position_frames()
        );
    }
    Ok(())
}
