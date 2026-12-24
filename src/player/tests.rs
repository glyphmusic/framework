use super::*;
use crate::{async_trait, AudioStream, PcmChunk, Provider, ProviderConfig, Track};
use rodio::mixer;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::time::timeout;

struct Catalog(&'static str, Arc<AtomicBool>);
struct Stream(&'static str, usize);

#[async_trait]
impl Provider for Catalog {
    fn id(&self) -> &str {
        self.0
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        if self.0 == "backup" && query == "first" {
            while !self.1.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        }
        Ok(vec![Track {
            id: query.to_owned(),
            title: query.to_owned(),
            artist: "Example".into(),
            duration_ms: Some(200),
            ..Default::default()
        }])
    }

    async fn engine_track(&self, id: &str) -> Result<crate::engine::EngineTrack, ProviderError> {
        use crate::engine::{EngineTrack, PlaybackSource, ProviderId, Track};
        if self.0 != "main" || id != "widget" {
            return Err(ProviderError::Unavailable);
        }
        let provider = ProviderId::YouTube;
        Ok(EngineTrack {
            track: Track {
                id: id.into(),
                source: provider,
                title: id.into(),
                artist: "Example".into(),
                album: None,
                duration_ms: Some(200),
                cover_url: None,
                isrc: None,
                permalink: None,
                external_ids: Default::default(),
                explicit: false,
                explicit_rating: None,
                popularity: None,
            },
            source: PlaybackSource::Embed {
                provider,
                embed_id: "https://youtu.be/123456789ab".into(),
            },
        })
    }

    async fn lyrics(&self, id: &str) -> Result<Option<crate::Lyrics>, ProviderError> {
        Ok((self.0 == "main").then(|| crate::Lyrics::from_lrc(&format!("[00:00.00]{id}"))))
    }

    fn embed(&self, id: &str) -> Option<Embed> {
        (id == "refused").then(|| Embed::youtube("123456789ab"))
    }

    async fn open(&self, id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        if id == "refused" {
            return Err(ProviderError::Unavailable);
        }
        if id == "slow" {
            self.1.store(true, Ordering::SeqCst);
            std::future::pending().await
        } else {
            Ok(Box::new(Stream(self.0, 0)))
        }
    }
}

#[async_trait]
impl AudioStream for Stream {
    async fn next_chunk(&mut self) -> Result<Option<PcmChunk>, ProviderError> {
        if self.1 == 2 {
            return Ok(None);
        }
        if self.0 == "main" && self.1 == 1 {
            return Err(ProviderError::Unavailable);
        }
        self.1 += 1;
        Ok(Some(PcmChunk {
            sample_rate_hz: 48_000,
            channels: 2,
            samples: [self.1 as i16 * 1024, -1024].repeat(4800),
        }))
    }
}

fn setup() -> (Player, mixer::MixerSource, Arc<AtomicBool>) {
    let (mixer, audio) = mixer::mixer(2.try_into().unwrap(), 48_000.try_into().unwrap());
    let mut device = Device::default();
    device.mixer = Some(mixer);
    let mut sdk = Framework::default();
    let gate = Arc::new(AtomicBool::new(false));
    for name in ["main", "backup"] {
        sdk.register(Catalog(name, gate.clone()), ProviderConfig::default())
            .unwrap();
    }
    (
        Player::spawn(sdk, device, PlayerState::default()).unwrap(),
        audio,
        gate,
    )
}

async fn wait(player: &Player, predicate: impl Fn(&PlayerState) -> bool) -> PlayerState {
    let mut rx = player.subscribe();
    timeout(Duration::from_secs(3), async {
        rx.wait_for(|state| predicate(state)).await.unwrap().clone()
    })
    .await
    .unwrap_or_else(|_| panic!("last state: {:?}", player.state()))
}

async fn search(player: &Player, title: &str) -> Hit {
    player.search(title);
    let state = wait(player, |s| s.search.query == title && !s.search.pending).await;
    state.search.hits[0].clone()
}

#[tokio::test]
async fn superseding_a_pending_open_and_seeking_while_paused_cannot_leak_audio() {
    let (player, mut audio, opening) = setup();
    player.play(search(&player, "slow").await);
    timeout(Duration::from_secs(2), async {
        while !opening.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let hit = search(&player, "ready").await;
    player.play(hit);
    player.pause();
    player.seek(Duration::from_millis(150));
    wait(&player, |s| {
        s.status == Status::Paused && s.position.as_millis() == 150 && s.source.is_some()
    })
    .await;
    assert!(audio.by_ref().take(2000).all(|s| s == 0.0));
    player.resume();
    wait(&player, |s| s.status == Status::Playing).await;
    let data: Vec<_> = audio.by_ref().take(8000).filter(|s| *s != 0.0).collect();
    assert_eq!(data, [0.0625, -0.03125].repeat(2400));
    let state = wait(&player, |s| s.status == Status::Ended).await;
    assert_eq!(state.current().unwrap().title(), "ready");
    assert_eq!(state.position, Duration::from_millis(200));
    assert_eq!(state.source.unwrap().provider, "backup");
}

#[tokio::test]
async fn output_drains_recovered_frames_before_advancing_and_stop_cancels_the_queue() {
    let (player, mut audio, release_backup) = setup();
    let second = search(&player, "second").await;
    player.search("first");
    let state = wait(&player, |s| {
        s.search.query == "first" && !s.search.hits.is_empty()
    })
    .await;
    let first = state.search.hits[0].clone();
    assert_eq!(first.sources.len(), 1);
    player.play_queue([first, second]);
    wait(&player, |s| s.status == Status::Playing).await;
    release_backup.store(true, Ordering::SeqCst);
    wait(&player, |s| {
        !s.search.pending && s.search.hits[0].sources.len() == 2
    })
    .await;
    let mut samples = Vec::new();
    timeout(Duration::from_secs(2), async {
        while samples.len() < 19200 {
            samples.extend(audio.by_ref().take(512).filter(|s| *s != 0.0));
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(&samples[..9600], [0.03125, -0.03125].repeat(4800));
    assert_eq!(&samples[9600..], [0.0625, -0.03125].repeat(4800));
    audio.next();
    wait(&player, |s| {
        s.index == Some(1) && s.status == Status::Playing
    })
    .await;
    player.set_repeat(Repeat::All);
    player.pause();
    player.seek(Duration::from_millis(200));
    wait(&player, |s| {
        s.index == Some(0) && s.status == Status::Paused && s.source.is_some()
    })
    .await;
    assert!(audio.by_ref().take(2000).all(|s| s == 0.0));
    player.stop();
    wait(&player, |s| s.status == Status::Idle && s.queue.is_empty()).await;
    assert!(audio.take(24000).all(|s| s == 0.0));
}

#[tokio::test]
async fn crossfade_mixes_both_recordings_on_the_incoming_frame_clock() {
    let (player, mut audio, _) = setup();
    let a = search(&player, "a").await;
    let b = search(&player, "b").await;
    player.set_crossfade(Duration::from_millis(100));
    player.play_queue([a, b]);
    wait(&player, |s| s.status == Status::Playing).await;
    // At 100 ms the outgoing recording changes its left channel from
    // 1/32 to 1/16. The incoming recording starts at 1/32 again.
    let first: Vec<_> = audio.by_ref().take(9600).collect();
    assert_eq!(first, [0.03125, -0.03125].repeat(4800));
    wait(&player, |s| {
        s.index == Some(1) && s.status == Status::Playing && s.fading_from == Some(0)
    })
    .await;
    let mixed: Vec<_> = audio.by_ref().take(9600).collect();
    for (i, frame) in mixed.as_chunks::<2>().0.iter().enumerate() {
        let t = i as f32 / 4800.0;
        let incoming = t * t * (3.0 - 2.0 * t);
        assert!(
            (frame[0] - (2.0 - incoming) / 32.0).abs() < 0.0001,
            "{i}: {frame:?}"
        );
        assert!((frame[1] + 0.03125).abs() < 0.0001);
    }
    wait(&player, |s| {
        s.position.as_millis() == 100 && s.fading_from.is_none()
    })
    .await;
    assert_eq!(
        audio.by_ref().take(9600).collect::<Vec<_>>(),
        [0.0625, -0.03125].repeat(4800)
    );
    audio.next();
    wait(&player, |s| s.status == Status::Ended).await;
}

#[tokio::test]
async fn paused_queue_transitions_resolve_ranked_widgets_without_starting_them() {
    let (player, mut audio, _) = setup();
    let pcm = search(&player, "local").await;
    let widget = search(&player, "widget").await;
    player.set_crossfade(Duration::from_secs(2));
    player.play_queue([pcm.clone(), widget, pcm]);
    wait(&player, |s| s.status == Status::Playing).await;
    player.pause();
    player.seek(Duration::from_millis(200));
    let state = wait(&player, |s| s.status == Status::Paused && s.embed.is_some()).await;
    assert_eq!(state.index, Some(1));
    assert_eq!(state.fading_from, None);
    assert_eq!(state.source.unwrap().track_id, "widget");
    assert_eq!(state.embed.unwrap().id, "123456789ab");
    player.seek(Duration::from_millis(200));
    wait(&player, |s| {
        s.index == Some(2) && s.status == Status::Paused && s.source.is_some()
    })
    .await;
    assert!(player.state().embed.is_none());
    assert!(audio.by_ref().take(4000).all(|s| s == 0.0));
    // Every audio source refuses this one. Its official widget steps in.
    let pcm = search(&player, "local").await;
    let refused = search(&player, "refused").await;
    player.play_queue([pcm, refused]);
    wait(&player, |s| s.status == Status::Playing).await;
    player.pause();
    player.seek(Duration::from_millis(200));
    let state = wait(&player, |s| s.status == Status::Paused && s.embed.is_some()).await;
    assert_eq!(state.index, Some(1));
    assert_eq!(state.embed.unwrap().title, "refused");
    player.play(Embed::soundcloud(
        "https://soundcloud.com.example.org/user/track",
    ));
    let state = wait(&player, |s| s.status == Status::Failed).await;
    assert!(matches!(
        state.error.as_deref(),
        Some(PlayerError::Embed(_))
    ));
}

#[tokio::test]
async fn queue_edits_follow_the_current_track_its_successor_and_its_lyrics() {
    fn titles(state: &PlayerState) -> Vec<&str> {
        state.queue.iter().map(QueueItem::title).collect()
    }
    let (player, _audio, _) = setup();
    let mut hits = Vec::new();
    for title in ["a", "b", "c", "d", "x"] {
        hits.push(search(&player, title).await);
    }
    player.set_lyrics(true);
    player.set_preload(Preload::Immediately);
    player.play_queue(&hits[..4]);
    wait(&player, |s| s.next_ready == Some(1)).await;
    player.move_item(0, 2);
    let state = wait(&player, |s| s.next_ready == Some(3)).await;
    assert_eq!(titles(&state), ["b", "c", "a", "d"]);
    assert_eq!(state.current().unwrap().title(), "a");

    player.play_next(&hits[4]);
    player.remove(0);
    let state = wait(&player, |s| s.index == Some(1) && s.next_ready == Some(2)).await;
    assert_eq!(titles(&state), ["c", "a", "x", "d"]);
    let line = |s: &PlayerState| s.lyric_line().map(|line| line.text.clone());
    wait(&player, |s| line(s).as_deref() == Some("a")).await;

    // Removing the current track plays the one that moved into its place.
    player.remove(1);
    let state = wait(&player, |s| {
        s.status == Status::Playing && line(s).as_deref() == Some("x")
    })
    .await;
    assert_eq!(titles(&state), ["c", "x", "d"]);
    assert_eq!(state.index, Some(1));
    player.shuffle();
    player.remove(2);
    player.remove(1);
    let state = wait(&player, |s| s.status == Status::Ended).await;
    assert_eq!(titles(&state), ["c"]);
    player.remove(0);
    wait(&player, |s| s.status == Status::Idle && s.queue.is_empty()).await;
}
