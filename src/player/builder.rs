use super::{
    Device, LyricsState, Player, PlayerError, PlayerState, Preload, Repeat, MAX_CROSSFADE,
};
use crate::Framework;
use std::time::Duration;

/// Set up a player in one place. Everything can be changed later as well.
///
/// ```no_run
/// use glyph_framework::{Player, Preload};
/// # fn main() -> Result<(), glyph_framework::PlayerError> {
/// let player = Player::builder()
///     .preload(Preload::Immediately)
///     .volume(0.5)
///     .lyrics()
///     .build()?;
/// # Ok(())
/// # }
/// ```
#[derive(Default)]
#[must_use]
pub struct PlayerBuilder {
    sdk: Framework,
    state: PlayerState,
    #[cfg(feature = "online")]
    online: bool,
    #[cfg(feature = "online")]
    app_name: Option<String>,
    #[cfg(feature = "online")]
    language: Option<String>,
    #[cfg(feature = "youtube")]
    youtube: bool,
}

impl PlayerBuilder {
    /// Start from your own providers. `online` and `youtube` add to them.
    pub fn framework(mut self, sdk: Framework) -> Self {
        self.sdk = sdk;
        self
    }

    /// Add the four built-in catalogs, LRCLIB for lyrics, and Deezer, iTunes,
    /// MusicBrainz and Wikipedia for artists, albums and covers.
    #[cfg(feature = "online")]
    pub fn online(mut self) -> Self {
        self.online = true;
        self
    }

    /// Fetch songs that no other provider has from YouTube. See
    /// [`crate::online::YouTube`].
    #[cfg(feature = "youtube")]
    pub fn youtube(mut self) -> Self {
        self.youtube = true;
        self
    }

    /// How your app introduces itself to LRCLIB, MusicBrainz and Wikipedia,
    /// such as `MyApp/1.0 (contact address)`. Used with `online`.
    #[cfg(feature = "online")]
    pub fn app_name(mut self, name: impl Into<String>) -> Self {
        self.app_name = Some(name.into());
        self
    }

    /// Language of artist biographies, such as `de`. English fills the gaps.
    #[cfg(feature = "online")]
    pub fn language(mut self, code: impl Into<String>) -> Self {
        self.language = Some(code.into());
        self
    }

    /// Find missing covers of played tracks for [`PlayerState::cover_url`].
    pub fn covers(mut self) -> Self {
        self.state.find_covers = true;
        self
    }

    /// Load the lyrics of every played track into [`PlayerState::lyrics`].
    pub fn lyrics(mut self) -> Self {
        self.state.lyrics = LyricsState::Missing;
        self
    }

    pub fn preload(mut self, preload: Preload) -> Self {
        self.state.preload = preload;
        self
    }

    pub fn crossfade(mut self, duration: Duration) -> Self {
        self.state.crossfade = duration.min(MAX_CROSSFADE);
        self
    }

    pub fn repeat(mut self, repeat: Repeat) -> Self {
        self.state.repeat = repeat;
        self
    }

    pub fn volume(mut self, volume: f32) -> Self {
        if volume.is_finite() {
            self.state.volume = volume.clamp(0.0, 1.0);
        }
        self
    }

    /// Fails if a provider ID is already taken by one of your own providers.
    pub fn build(self) -> Result<Player, PlayerError> {
        #[cfg_attr(not(feature = "online"), allow(unused_mut))]
        let mut sdk = self.sdk;
        #[cfg(feature = "online")]
        if self.online {
            use crate::online::{
                Catalog, Deezer, ITunes, LrcLib, MusicBrainz, OnlineProvider, Wikipedia,
            };
            for catalog in [
                Catalog::Incompetech,
                Catalog::Commons,
                Catalog::Openverse,
                Catalog::InternetArchive,
            ] {
                sdk.register(
                    OnlineProvider::new(catalog)?,
                    crate::ProviderConfig {
                        start_timeout: Duration::from_secs(30),
                        ..Default::default()
                    },
                )?;
            }
            let agent = self.app_name.as_deref().unwrap_or("rust-music-player");
            let language = self.language.as_deref().unwrap_or("en");
            sdk.register_lyrics(LrcLib::with_user_agent(agent)?);
            sdk.register_info(Deezer::new()?);
            sdk.register_info(ITunes::new()?);
            sdk.register_info(MusicBrainz::with_user_agent(agent)?);
            sdk.register_info(Wikipedia::with_user_agent(language, agent)?);
        }
        #[cfg(feature = "youtube")]
        if self.youtube {
            sdk.register_fallback(
                crate::online::YouTube::new()?,
                crate::ProviderConfig {
                    search_timeout: Duration::from_secs(8),
                    start_timeout: Duration::from_secs(20),
                    ..Default::default()
                },
            )?;
        }
        Player::spawn(sdk, Device::default(), self.state)
    }
}
