//! Opt-in, anonymous catalogs. See each adapter for licensing and attribution.
//! Only the URLs of recently returned, license-filtered results can be opened.
mod independent;
mod info;
mod lrclib;
mod stream;
#[cfg(feature = "youtube")]
mod youtube;

use crate::{async_trait, AudioStream, Provider, ProviderError, Track};
pub use info::{Deezer, ITunes, MusicBrainz, Wikipedia};
pub use lrclib::LrcLib;
use reqwest::{Client, RequestBuilder, Response, StatusCode, Url};
use serde_json::Value;
use std::{
    collections::VecDeque,
    sync::Mutex,
    time::{Duration, Instant, SystemTime},
};
#[cfg(feature = "youtube")]
pub use youtube::YouTube;

const COMMONS: &str = "https://commons.wikimedia.org/w/api.php";
const OPENVERSE: &str = "https://api.openverse.org/v1/audio/";
const MAX_JSON: usize = 2 * 1024 * 1024;
const MAX_IDS: usize = 128;

// The two catalogs share the same upload host. A retry through the other
// catalog must also respect that host's backoff.
struct Backoff(Mutex<Option<(Instant, Duration)>>);
static MEDIA_LIMIT: Backoff = Backoff(Mutex::new(None));
static COMMONS_LIMIT: Backoff = Backoff(Mutex::new(None));
static OPENVERSE_LIMIT: Backoff = Backoff(Mutex::new(None));
static ARCHIVE_LIMIT: Backoff = Backoff(Mutex::new(None));
static INCOMPETECH_LIMIT: Backoff = Backoff(Mutex::new(None));

impl Backoff {
    fn remaining(&self) -> Duration {
        self.0
            .lock()
            .unwrap()
            .map_or(Duration::ZERO, |(start, wait)| {
                wait.saturating_sub(start.elapsed())
            })
    }

    /// Leave a struggling service alone for a while.
    fn pause(&self, wait: Duration) {
        *self.0.lock().unwrap() = Some((Instant::now(), wait));
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, ProviderError> {
        let remaining = self.remaining();
        if !remaining.is_zero() {
            return Err(ProviderError::RetryAfter(remaining));
        }
        let retry = request.try_clone();
        let response = match (request.send().await, retry) {
            // Nothing reached the server. One dropped connection is common.
            (Err(error), Some(retry)) if error.is_connect() => {
                tokio::time::sleep(Duration::from_millis(150)).await;
                retry.send().await
            }
            (result, _) => result,
        }
        .map_err(transport)?;
        if matches!(
            response.status(),
            StatusCode::TOO_MANY_REQUESTS | StatusCode::SERVICE_UNAVAILABLE
        ) {
            let delay = response
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| {
                    v.parse::<u64>().map(Duration::from_secs).ok().or_else(|| {
                        httpdate::parse_http_date(v)
                            .ok()?
                            .duration_since(SystemTime::now())
                            .ok()
                    })
                })
                .unwrap_or(Duration::from_secs(60));
            let mut gate = self.0.lock().unwrap();
            let previous = gate.map_or(Duration::ZERO, |(t, d)| d.saturating_sub(t.elapsed()));
            let wait = delay.max(previous);
            *gate = Some((Instant::now(), wait));
            return Err(ProviderError::RetryAfter(wait));
        }
        if matches!(
            response.status(),
            StatusCode::FORBIDDEN | StatusCode::NOT_FOUND | StatusCode::GONE
        ) {
            return Err(ProviderError::Unavailable);
        }
        if !response.status().is_success() {
            return Err(ProviderError::Other(format!("HTTP {}", response.status())));
        }
        Ok(response)
    }
}

#[derive(Clone, Copy)]
pub enum Catalog {
    /// CC0 files with an official MP3 rendition in Wikimedia's video metadata.
    Commons,
    /// CC0 original Ogg files indexed by Openverse from Wikimedia Commons.
    Openverse,
    /// Public single-MP3 items on archive.org. Only CC BY 4.0 items are eligible.
    /// Credit the author, title, source and license in the consuming app.
    InternetArchive,
    /// Curated Kevin MacLeod catalog streamed from the artist's site, CC BY 4.0.
    Incompetech,
}

pub struct OnlineProvider {
    catalog: Catalog,
    client: Client,
    recent: Mutex<VecDeque<(String, Url)>>,
}

fn transport(e: reqwest::Error) -> ProviderError {
    if e.is_timeout() {
        ProviderError::Timeout
    } else {
        ProviderError::Other(e.without_url().to_string())
    }
}

impl OnlineProvider {
    pub fn new(catalog: Catalog) -> Result<Self, ProviderError> {
        let client = Client::builder()
            .user_agent(concat!(
                "GlyphFramework/",
                env!("CARGO_PKG_VERSION"),
                " (",
                env!("CARGO_PKG_REPOSITORY"),
                ")"
            ))
            .https_only(true)
            .redirect(if matches!(catalog, Catalog::InternetArchive) {
                independent::archive_redirects()
            } else {
                reqwest::redirect::Policy::none()
            })
            .connect_timeout(Duration::from_secs(8))
            .read_timeout(Duration::from_secs(15))
            .build()
            .map_err(transport)?;
        Ok(Self {
            catalog,
            client,
            recent: Mutex::default(),
        })
    }

    async fn lookup(&self, query: &str, page: usize) -> Result<Vec<(Track, Url)>, ProviderError> {
        let number = page.checked_add(1).ok_or(ProviderError::Unavailable)?;
        let (limit, request) = match self.catalog {
            Catalog::Openverse => (
                &OPENVERSE_LIMIT,
                self.client.get(OPENVERSE).query(&[
                    ("q", query),
                    ("source", "wikimedia_audio"),
                    ("license", "cc0"),
                    ("page_size", "10"),
                    ("page", &number.to_string()),
                ]),
            ),
            Catalog::Commons => (
                &COMMONS_LIMIT,
                self.client.get(COMMONS).query(&[
                    ("action", "query"),
                    ("generator", "search"),
                    ("gsrsearch", &format!("{query} filetype:audio")),
                    ("gsrnamespace", "6"),
                    ("gsrlimit", "10"),
                    (
                        "gsroffset",
                        &page
                            .checked_mul(10)
                            .ok_or(ProviderError::Unavailable)?
                            .to_string(),
                    ),
                    ("prop", "videoinfo"),
                    ("viprop", "url|size|extmetadata|derivatives"),
                    ("format", "json"),
                    ("formatversion", "2"),
                ]),
            ),
            Catalog::InternetArchive => {
                return independent::archive_results(&self.client, query, number).await
            }
            Catalog::Incompetech if page > 0 => return Ok(Vec::new()),
            Catalog::Incompetech => return Ok(independent::artist_results(query)),
        };
        let mut doc = json_response(limit.send(request).await?).await?;
        if matches!(self.catalog, Catalog::Commons) {
            let Some(pages) = doc
                .pointer_mut("/query/pages")
                .and_then(Value::as_array_mut)
            else {
                return Ok(Vec::new());
            };
            pages.sort_by_key(|page| page["index"].as_u64());
            Ok(pages.iter().filter_map(commons).collect())
        } else {
            Ok(doc["results"]
                .as_array()
                .ok_or(ProviderError::Unavailable)?
                .iter()
                .filter_map(openverse)
                .collect())
        }
    }
}

async fn json_body(mut response: Response) -> Result<Value, ProviderError> {
    let mut json = Vec::new();
    while let Some(bytes) = response.chunk().await.map_err(transport)? {
        if bytes.len() > MAX_JSON - json.len() {
            return Err(ProviderError::Other("catalog response too large".into()));
        }
        json.extend_from_slice(&bytes);
    }
    serde_json::from_slice(&json).map_err(|_| ProviderError::Other("invalid catalog JSON".into()))
}

async fn json_response(response: Response) -> Result<Value, ProviderError> {
    let doc = json_body(response).await?;
    if let Some(error) = doc.get("error") {
        let code = error["code"].as_str().unwrap_or("unknown");
        let info = error["info"].as_str().unwrap_or("catalog rejected query");
        return Err(ProviderError::Other(format!("{code}: {info}")));
    }
    Ok(doc)
}

#[async_trait]
impl Provider for OnlineProvider {
    fn id(&self) -> &str {
        match self.catalog {
            Catalog::Commons => "commons-mp3",
            Catalog::Openverse => "openverse-ogg",
            Catalog::InternetArchive => "internet-archive",
            Catalog::Incompetech => "incompetech",
        }
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        self.search_page(query, 0).await
    }

    async fn search_page(&self, query: &str, page: usize) -> Result<Vec<Track>, ProviderError> {
        let rows = self.lookup(query, page).await?;
        let mut recent = self.recent.lock().map_err(|_| ProviderError::Unavailable)?;
        Ok(rows
            .into_iter()
            .map(|(track, url)| {
                recent.retain(|(id, _)| id != &track.id);
                recent.push_back((track.id.clone(), url));
                if recent.len() > MAX_IDS {
                    recent.pop_front();
                }
                track
            })
            .collect())
    }

    async fn open(&self, track_id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        let url = self
            .recent
            .lock()
            .map_err(|_| ProviderError::Unavailable)?
            .iter()
            .find(|(id, _)| id == track_id)
            .map(|(_, url)| url.clone())
            .ok_or(ProviderError::Unavailable)?;
        let (url, limit) = match self.catalog {
            Catalog::InternetArchive => (
                independent::archive_file(&self.client, url).await?,
                &ARCHIVE_LIMIT,
            ),
            Catalog::Incompetech => (url, &INCOMPETECH_LIMIT),
            _ => (url, &MEDIA_LIMIT),
        };
        let mut remote = stream::Remote {
            client: self.client.clone(),
            url,
            agent: None,
            window: None,
            limit,
        };
        let first = remote.request(0).await?;
        // Later ranges go straight to the host behind a redirect.
        remote.url = first.url().clone();
        Ok(stream::decode(remote, first))
    }
}

fn media_url(raw: &str, suffix: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    (url.scheme() == "https"
        && url.host_str() == Some("upload.wikimedia.org")
        && url.port().is_none()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path().starts_with("/wikipedia/commons/")
        && url.path().to_ascii_lowercase().ends_with(suffix))
    .then_some(url)
}

fn openverse(row: &Value) -> Option<(Track, Url)> {
    if row["license"] != "cc0" || row["source"] != "wikimedia_audio" {
        return None;
    }
    let url = media_url(row["url"].as_str()?, ".ogg")?;
    Some((
        Track {
            id: row["id"].as_str()?.into(),
            title: row["title"].as_str()?.into(),
            artist: row["creator"].as_str()?.into(),
            duration_ms: row["duration"].as_u64(),
            ..Track::default()
        },
        url,
    ))
}

fn commons(page: &Value) -> Option<(Track, Url)> {
    let file = &page["videoinfo"][0];
    let meta = &file["extmetadata"];
    if meta["LicenseShortName"]["value"] != "CC0" {
        return None;
    }
    let url = file["derivatives"]
        .as_array()?
        .iter()
        .find(|f| f["type"] == "audio/mpeg")
        .and_then(|f| media_url(f["src"].as_str()?, ".mp3"))?;
    let title = page["title"]
        .as_str()?
        .strip_prefix("File:")?
        .rsplit_once('.')?
        .0;
    // Commons artist credits can contain HTML links. Retain the text only.
    let mut in_tag = false;
    let artist: String = meta["Artist"]["value"]
        .as_str()?
        .chars()
        .filter(|&c| match c {
            '<' => {
                in_tag = true;
                false
            }
            '>' => {
                in_tag = false;
                false
            }
            _ => !in_tag,
        })
        .collect();
    Some((
        Track {
            id: page["pageid"].as_u64()?.to_string(),
            title: title.into(),
            artist: artist.trim().replace("&amp;", "&"),
            duration_ms: file["duration"]
                .as_f64()
                .map(|s| (s * 1000.0).round() as u64),
            ..Track::default()
        },
        url,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn foreign_hosts_and_unlicensed_catalog_rows_cannot_supply_playback_urls() {
        let mut row = json!({
            "id": "test", "title": "Title", "creator": "Artist",
            "source": "wikimedia_audio", "license": "cc0",
            "url": "https://upload.wikimedia.org/wikipedia/commons/a/a0/example.ogg"
        });
        assert!(openverse(&row).is_some());
        row["license"] = json!("by");
        assert!(openverse(&row).is_none());
        row["license"] = json!("cc0");
        row["url"] =
            json!("https://upload.wikimedia.org.example.org/wikipedia/commons/a/a0/example.ogg");
        assert!(openverse(&row).is_none());

        let mut page = json!({
            "pageid": 42, "title": "File:Title.ogg", "videoinfo": [{
                "extmetadata": { "LicenseShortName": {"value":"CC0"}, "Artist": {"value":"Artist"} },
                "derivatives": [{"type":"audio/mpeg","src":"https://upload.wikimedia.org/wikipedia/commons/transcoded/a.mp3"}]
            }]
        });
        assert!(commons(&page).is_some());
        page["videoinfo"][0]["extmetadata"]["LicenseShortName"] = Value::Null;
        assert!(commons(&page).is_none());
    }
}
