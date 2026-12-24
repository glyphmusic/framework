//! Synced lyrics from the open LRCLIB database. No account or API key.
use super::{json_response, transport, Backoff};
use crate::{
    async_trait,
    search::{artist_key, title_key},
    Hit, Lyrics, LyricsProvider, ProviderError,
};
use reqwest::Client;
use serde_json::Value;
use std::{sync::Mutex, time::Duration};

const GET: &str = "https://lrclib.net/api/get";
const SEARCH: &str = "https://lrclib.net/api/search";
const MAX_DRIFT_MS: u64 = 3_000;

static LIMIT: Backoff = Backoff(Mutex::new(None));

/// Sends the artist, title and length of a song to lrclib.net.
pub struct LrcLib {
    client: Client,
}

impl LrcLib {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_user_agent(super::info::DEFAULT_AGENT)
    }

    /// LRCLIB asks apps to identify themselves, such as `MyApp/1.0`.
    pub fn with_user_agent(name: &str) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .user_agent(name)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(8))
            .build()
            .map_err(transport)?;
        Ok(Self { client })
    }

    async fn ask(&self, url: &str, query: &[(&str, &str)]) -> Result<Value, ProviderError> {
        json_response(LIMIT.send(self.client.get(url).query(query)).await?).await
    }
}

fn read(row: &Value) -> Option<Lyrics> {
    let text = |key: &str| row[key].as_str().filter(|t| !t.trim().is_empty());
    let lyrics = Lyrics {
        provider: "lrclib".into(),
        synced: text("syncedLyrics")
            .map(|t| Lyrics::from_lrc(t).synced)
            .unwrap_or_default(),
        plain: text("plainLyrics").map(|t| t.trim().to_owned()),
        instrumental: row["instrumental"] == true,
        credit: None,
    };
    (!lyrics.is_empty()).then_some(lyrics)
}

/// The same matching rules as for sources, so that a cover or live version
/// does not get the lyrics timing of the studio recording.
fn matches(row: &Value, hit: &Hit) -> bool {
    let same = |key: &str, of: fn(&str) -> String, want: &str| {
        row[key].as_str().is_some_and(|have| of(have) == of(want))
    };
    let length = row["duration"].as_f64().map(|s| (s * 1_000.0) as u64);
    same("trackName", title_key, &hit.title)
        && same("artistName", artist_key, &hit.artist)
        && !matches!((length, hit.duration_ms), (Some(a), Some(b)) if a.abs_diff(b) > MAX_DRIFT_MS)
}

#[async_trait]
impl LyricsProvider for LrcLib {
    fn id(&self) -> &str {
        "lrclib"
    }

    async fn lyrics(&self, hit: &Hit) -> Result<Option<Lyrics>, ProviderError> {
        if hit.title.trim().is_empty() || hit.artist.trim().is_empty() {
            return Ok(None);
        }
        let song = [
            ("track_name", hit.title.as_str()),
            ("artist_name", hit.artist.as_str()),
        ];
        let seconds = hit.duration_ms.map(|ms| (ms / 1_000).to_string());
        let mut exact = song.to_vec();
        if let Some(seconds) = &seconds {
            exact.push(("duration", seconds));
        }
        let known = match self.ask(GET, &exact).await {
            Ok(row) => read(&row),
            Err(ProviderError::Unavailable) => None,
            Err(error) => return Err(error),
        };
        if known.as_ref().is_some_and(|l| !l.synced.is_empty()) {
            return Ok(known);
        }
        let rows = self.ask(SEARCH, &song).await?;
        let mut others: Vec<_> = rows
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| matches(row, hit))
            .filter_map(read)
            .collect();
        others.sort_by_key(|l| (l.synced.is_empty(), l.plain.is_none()));
        let other = others.into_iter().next();
        Ok(match (known, other) {
            (Some(known), Some(other)) if other.synced.is_empty() => Some(known),
            (known, other) => other.or(known),
        })
    }
}
