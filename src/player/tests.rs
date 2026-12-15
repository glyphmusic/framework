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
            isrc: None,
        }])
    }

    async fn open(&self, id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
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
    (Player::spawn(sdk, device).unwrap(), audio, gate)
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
