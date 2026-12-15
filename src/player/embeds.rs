use super::{Player, PlayerError, PlayerState, Status, Update};
use crate::engine::{
    embed::{
        self,
        host::{self, HostCmd, HostQueue},
        EmbedBackend, EmbedEvent, EmbedPlayState,
    },
    MiniPlayerOptions, ProviderId,
};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{timeout_at, Instant},
};

/// A visible official widget. Use a public video ID, track ID or HTTPS link.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Embed {
    pub provider: ProviderId,
    pub id: String,
    pub title: String,
    pub artist: String,
}

impl Embed {
    pub fn new(provider: ProviderId, id: impl Into<String>) -> Self {
        Self {
            provider,
            id: id.into(),
            title: provider.display_name().into(),
            artist: String::new(),
        }
    }

    pub fn youtube(id: impl Into<String>) -> Self {
        Self::new(ProviderId::YouTube, id)
    }

    pub fn soundcloud(id: impl Into<String>) -> Self {
        Self::new(ProviderId::SoundCloud, id)
    }

    pub fn with_metadata(mut self, title: impl Into<String>, artist: impl Into<String>) -> Self {
        self.title = title.into();
        self.artist = artist.into();
        self
    }

    pub(crate) fn validated(mut self) -> Result<Self, PlayerError> {
        let invalid = || {
            PlayerError::Embed(
                "expected a YouTube video or SoundCloud track ID or HTTPS link".into(),
            )
        };
        let provider = self.provider;
        let raw = self.id.trim();
        let id = embed::normalize_embed_id(provider, raw);
        let host_allowed = |s: &str, hosts: &[&str]| {
            url::Url::parse(s).is_ok_and(|url| {
                url.scheme() == "https"
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.port().is_none()
                    && url.host_str().is_some_and(|h| hosts.contains(&h))
                    && url.path().len() > 1
            })
        };
        let valid = match provider {
            ProviderId::YouTube => {
                id.len() == 11
                    && id
                        .bytes()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
                    && (raw == id
                        || host_allowed(
                            raw,
                            &[
                                "youtube.com",
                                "www.youtube.com",
                                "music.youtube.com",
                                "m.youtube.com",
                                "youtu.be",
                                "www.youtube-nocookie.com",
                            ],
                        ))
            }
            ProviderId::SoundCloud => host_allowed(
                &id,
                &[
                    "soundcloud.com",
                    "www.soundcloud.com",
                    "m.soundcloud.com",
                    "api.soundcloud.com",
                    "on.soundcloud.com",
                ],
            ),
            _ => false,
        };
        if !valid {
            return Err(invalid());
        }
        self.id = id;
        Ok(self)
    }
}

impl Player {
    /// Optionally host the widget in your window. Call on the UI thread before
    /// the first embed and keep the parent valid for the player's lifetime.
    pub fn attach_embed_host(
        &self,
        parent: raw_window_handle::RawWindowHandle,
    ) -> Result<(), PlayerError> {
        host::attach(&self.host, parent).map_err(|e| PlayerError::Embed(e.to_string()))?;
        self.host.push(HostCmd::UiVisible(true));
        Ok(())
    }

    /// Widget rectangle in logical pixels relative to the parent window.
    pub fn set_embed_bounds(&self, x: f32, y: f32, width: f32, height: f32) {
        let (bounds, _) = host::clamp_bounds(x, y, width, height);
        self.host.push(HostCmd::Bounds(bounds));
    }

    /// Call from the UI thread on macOS when hosting a child webview.
    pub fn pump_embed(&self) {
        host::pump(&self.host);
    }
}

pub(super) struct Embeds {
    host: Arc<HostQueue>,
    backend: Option<EmbedBackend>,
    opening: Option<JoinHandle<Result<EmbedBackend, PlayerError>>>,
    events: mpsc::UnboundedReceiver<(u64, EmbedEvent)>,
    session: u64,
    live: Arc<AtomicU64>,
    loaded: bool,
    ready: bool,
    paused: bool,
    seek: Option<Duration>,
    deadline: Option<Instant>,
}

impl Embeds {
    pub(super) fn new(host: Arc<HostQueue>) -> Self {
        Self {
            host,
            backend: None,
            opening: None,
            events: mpsc::unbounded_channel().1,
            session: 0,
            live: Arc::default(),
            loaded: false,
            ready: false,
            paused: false,
            seek: None,
            deadline: None,
        }
    }

    pub(super) fn begin(&mut self, state: &PlayerState) {
        self.session += 1;
        self.paused = state.status == Status::Paused;
        self.seek = (!state.position.is_zero()).then_some(state.position);
        self.ready = false;
        self.loaded = false;
        self.deadline = None;
    }

    pub(super) fn stop(&mut self) {
        if self.loaded {
            self.live.store(0, Ordering::Release);
            if let Some(backend) = &mut self.backend {
                // A widget still starting up may ignore its first pause.
                backend.set_volume(0.0);
                backend.park();
            }
            self.loaded = false;
        }
    }

    pub(super) fn pause(&mut self, paused: bool) -> Status {
        self.paused = paused;
        if self.loaded {
            if let Some(backend) = &mut self.backend {
                if paused {
                    backend.pause()
                } else {
                    backend.play()
                }
            }
        }
        if paused {
            Status::Paused
        } else {
            Status::Loading
        }
    }

    pub(super) fn seek(&mut self, position: Duration) {
        if self.ready {
            if let Some(backend) = &mut self.backend {
                backend.seek(position);
            }
        } else {
            self.seek = Some(position);
        }
    }

    pub(super) fn volume(&mut self, volume: f32) {
        if self.loaded {
            if let Some(backend) = &mut self.backend {
                backend.set_volume(volume);
            }
        }
    }

    // WebView creation may wait on the host's UI loop. Keep it off the
    // worker and reuse the pending job if the selection changes.
    async fn open(&mut self) -> Result<(), PlayerError> {
        if self.backend.is_none() {
            if self.opening.is_none() {
                let (tx, rx) = mpsc::unbounded_channel();
                self.events = rx;
                let host = self.host.clone();
                let live = self.live.clone();
                self.opening = Some(tokio::task::spawn_blocking(move || {
                    host.ensure_attached();
                    host.wait_settled(Duration::from_secs(10));
                    let sink = Arc::new(move |session, event| {
                        // A parked widget continues reporting time. Do not retain
                        // those events for the next song.
                        let active = live.load(Ordering::Acquire);
                        if event == EmbedEvent::PageReady
                            || (active != 0 && (session == active || event == EmbedEvent::Closed))
                        {
                            let _ = tx.send((active, event));
                        }
                    });
                    let options = MiniPlayerOptions {
                        always_on_top: false,
                        position: None,
                    };
                    EmbedBackend::start(sink, options, Some(host))
                        .map_err(|e| PlayerError::Embed(e.to_string()))
                }));
            }
            let result = self.opening.as_mut().unwrap().await;
            self.opening = None;
            self.backend = Some(result.map_err(|e| PlayerError::Embed(e.to_string()))??);
        }
        Ok(())
    }

    pub(super) async fn update(&mut self, state: &mut PlayerState) -> Result<Update, PlayerError> {
        if !self.loaded {
            if self.paused {
                return std::future::pending().await;
            }
            self.open().await?;
            let embed = state.embed.as_ref().unwrap();
            self.live.store(self.session, Ordering::Release);
            self.backend
                .as_mut()
                .unwrap()
                .load(embed.provider, &embed.id, state.volume, self.session)
                .map_err(PlayerError::Embed)?;
            self.loaded = true;
            self.deadline = Some(Instant::now() + Duration::from_secs(30));
        }
        loop {
            let event = match self.deadline {
                Some(at) => timeout_at(at, self.events.recv())
                    .await
                    .map_err(|_| PlayerError::Embed("widget startup timed out".into()))?,
                None => self.events.recv().await,
            };
            let (session, event) =
                event.ok_or_else(|| PlayerError::Embed("widget disconnected".into()))?;
            if event != EmbedEvent::PageReady && session != self.session {
                continue;
            }
            let backend = self.backend.as_mut().unwrap();
            if event == EmbedEvent::PageReady {
                backend.page_ready();
                continue;
            }
            if event == EmbedEvent::Closed {
                self.stop();
                self.session += 1;
                self.paused = true;
                state.status = Status::Paused;
                self.seek = Some(state.position);
                self.ready = false;
                return Ok(Update::Progress);
            }
            if matches!(
                event,
                EmbedEvent::Ready
                    | EmbedEvent::Time { .. }
                    | EmbedEvent::State(EmbedPlayState::Playing)
            ) {
                self.deadline = None;
                if !self.ready {
                    self.ready = true;
                    backend.set_volume(state.volume);
                    if let Some(position) = self.seek.take() {
                        backend.seek(position);
                    }
                    if self.paused {
                        backend.pause();
                    }
                }
            }
            return self.apply(event, state);
        }
    }

    fn apply(&mut self, event: EmbedEvent, state: &mut PlayerState) -> Result<Update, PlayerError> {
        use EmbedPlayState::*;
        match event {
            EmbedEvent::State(Ended) => {
                // SoundCloud can emit a pause just before FINISH. A natural
                // end should advance the queue in playing mode.
                state.status = Status::Ended;
                state.position = state.duration.unwrap_or(state.position);
                return Ok(Update::Ended);
            }
            EmbedEvent::State(Playing) if self.paused => {
                if let Some(backend) = &mut self.backend {
                    backend.pause();
                }
            }
            EmbedEvent::State(Playing) => state.status = Status::Playing,
            EmbedEvent::State(Paused | Cued) => {
                // Once the pause has been acknowledged, a click on the
                // widget's own play button may resume the track too.
                self.paused = false;
                state.status = Status::Paused;
            }
            EmbedEvent::State(Buffering) if !self.paused => state.status = Status::Loading,
            EmbedEvent::Time { pos, dur } => {
                state.position = pos;
                state.duration = dur.or(state.duration);
            }
            EmbedEvent::Error(message) => return Err(PlayerError::Embed(message)),
            _ => {}
        }
        Ok(Update::Progress)
    }
}

impl Drop for Embeds {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soundcloud_pause_before_finish_does_not_pause_the_successor() {
        let mut embeds = Embeds::new(Arc::default());
        let mut state = PlayerState {
            status: Status::Playing,
            ..Default::default()
        };
        embeds
            .apply(EmbedEvent::State(EmbedPlayState::Paused), &mut state)
            .unwrap();
        assert_eq!(state.status, Status::Paused);
        let update = embeds
            .apply(EmbedEvent::State(EmbedPlayState::Ended), &mut state)
            .unwrap();
        assert!(matches!(update, Update::Ended));
        assert_eq!(state.status, Status::Ended);
    }
}
