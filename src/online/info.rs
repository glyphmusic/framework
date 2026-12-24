//! Keyless metadata services. Follow the terms of each service in your app.
use super::{json_body, json_response, transport, Backoff};
use crate::{
    async_trait, info::same_song, search::normalize, Album, AlbumKind, Artist, ArtistPage,
    Biography, Cover, Hit, InfoProvider, ProviderError,
};
use reqwest::{Client, StatusCode, Url};
use serde_json::Value;
use std::{sync::Mutex, time::Duration};
use tokio::time::{sleep_until, timeout, Instant};

static DEEZER_LIMIT: Backoff = Backoff(Mutex::new(None));
static ITUNES_LIMIT: Backoff = Backoff(Mutex::new(None));
static BRAINZ_LIMIT: Backoff = Backoff(Mutex::new(None));
static WIKIPEDIA_LIMIT: Backoff = Backoff(Mutex::new(None));

/// An overloaded server answers after eleven seconds, and only to say so.
const BRAINZ_TIMEOUT: Duration = Duration::from_secs(6);

pub(super) const DEFAULT_AGENT: &str = "rust-music-player";

fn client(agent: &str) -> Result<Client, ProviderError> {
    Client::builder()
        .user_agent(agent)
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(5))
        .read_timeout(Duration::from_secs(8))
        .build()
        .map_err(transport)
}

fn string(value: &Value) -> Option<String> {
    let text = value.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn https(value: &Value) -> Option<String> {
    string(value).filter(|url| url.starts_with("https://"))
}

/// Artists, albums, songs and covers from Deezer's public API. It supplies
/// metadata only. No audio is requested.
pub struct Deezer {
    client: Client,
}

const DEEZER: &str = "https://api.deezer.com";
/// Deezer's quota is 50 requests in 5 seconds.
const DEEZER_QUOTA_CODE: u64 = 4;
const DEEZER_NO_DATA_CODE: u64 = 800;
/// Hash of an empty file. Deezer shows a grey placeholder for it.
const DEEZER_BLANK: &str = "d41d8cd98f00b204e9800998ecf8427e";

fn deezer_image(value: &Value) -> Option<String> {
    let url = https(value)?;
    let hash = url.split("/images/").nth(1)?.split('/').nth(1)?;
    (!hash.is_empty() && hash != DEEZER_BLANK).then_some(url)
}

fn deezer_id(value: &Value) -> Option<String> {
    Some(value.as_u64()?.to_string())
}

fn deezer_artist(row: &Value) -> Option<Artist> {
    Some(Artist {
        provider: "deezer".into(),
        id: deezer_id(&row["id"])?,
        name: string(&row["name"])?,
        image_url: deezer_image(&row["picture_xl"]),
        fans: row["nb_fan"].as_u64(),
    })
}

/// Lists of one artist leave the artist out.
fn deezer_album(row: &Value, artist: &str) -> Option<Album> {
    Some(Album {
        provider: "deezer".into(),
        id: deezer_id(&row["id"])?,
        title: string(&row["title"])?,
        artist: string(&row["artist"]["name"]).unwrap_or_else(|| artist.to_owned()),
        cover_url: deezer_image(&row["cover_xl"]),
        release_date: string(&row["release_date"]).filter(|date| date != "0000-00-00"),
        kind: match row["record_type"].as_str() {
            Some("album") => Some(AlbumKind::Album),
            Some("ep") => Some(AlbumKind::Ep),
            Some("single") => Some(AlbumKind::Single),
            Some("compile") => Some(AlbumKind::Compilation),
            _ => None,
        },
        track_count: row["nb_tracks"].as_u64().map(|n| n as u32),
    })
}

fn deezer_song(row: &Value) -> Option<Hit> {
    Some(Hit {
        title: string(&row["title"])?,
        artist: string(&row["artist"]["name"])?,
        album: string(&row["album"]["title"]),
        cover_url: deezer_image(&row["album"]["cover_xl"]),
        duration_ms: row["duration"]
            .as_u64()
            .filter(|&s| s > 0)
            .map(|s| s * 1_000),
        isrc: string(&row["isrc"]),
        sources: Vec::new(),
    })
}

fn is_deezer_id(id: &str) -> bool {
    !id.is_empty() && id.bytes().all(|c| c.is_ascii_digit())
}

impl Deezer {
    pub fn new() -> Result<Self, ProviderError> {
        let client = client(DEFAULT_AGENT)?;
        Ok(Self { client })
    }

    async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Value, ProviderError> {
        let request = self.client.get(format!("{DEEZER}/{path}")).query(query);
        let doc = json_body(DEEZER_LIMIT.send(request).await?).await?;
        // Errors arrive with status 200.
        match doc.get("error") {
            None => Ok(doc),
            Some(error) => Err(match error["code"].as_u64() {
                Some(DEEZER_QUOTA_CODE) => ProviderError::RetryAfter(Duration::from_secs(5)),
                Some(DEEZER_NO_DATA_CODE) => ProviderError::Unavailable,
                _ => ProviderError::Other(format!("Deezer: {}", error["message"])),
            }),
        }
    }

    async fn rows<T>(
        &self,
        path: &str,
        query: &[(&str, &str)],
        read: impl Fn(&Value) -> Option<T>,
    ) -> Result<Vec<T>, ProviderError> {
        let doc = self.get(path, query).await?;
        let rows = doc["data"].as_array().ok_or(ProviderError::Unavailable)?;
        Ok(rows.iter().filter_map(read).collect())
    }
}

#[async_trait]
impl InfoProvider for Deezer {
    fn id(&self) -> &str {
        "deezer"
    }

    async fn search_artists(&self, query: &str) -> Result<Vec<Artist>, ProviderError> {
        let query = [("q", query), ("limit", "20")];
        self.rows("search/artist", &query, deezer_artist).await
    }

    async fn search_albums(&self, query: &str) -> Result<Vec<Album>, ProviderError> {
        let query = [("q", query), ("limit", "20")];
        self.rows("search/album", &query, |row| deezer_album(row, ""))
            .await
    }

    async fn artist_page(&self, artist: &Artist) -> Result<Option<ArtistPage>, ProviderError> {
        let id = &artist.id;
        if !is_deezer_id(id) {
            return Ok(None);
        }
        let (own, top, albums, related) = (
            format!("artist/{id}"),
            format!("artist/{id}/top"),
            format!("artist/{id}/albums"),
            format!("artist/{id}/related"),
        );
        let (own, top, albums, related) = tokio::join!(
            self.get(&own, &[]),
            self.rows(&top, &[("limit", "20")], deezer_song),
            self.rows(&albums, &[("limit", "100")], |row| {
                deezer_album(row, &artist.name)
            }),
            self.rows(&related, &[("limit", "20")], deezer_artist),
        );
        let artist = deezer_artist(&own?).ok_or(ProviderError::Unavailable)?;
        let mut albums = albums.unwrap_or_default();
        albums.sort_by(|a, b| b.release_date.cmp(&a.release_date));
        Ok(Some(ArtistPage {
            artist,
            top_songs: top.unwrap_or_default(),
            albums,
            related: related.unwrap_or_default(),
            biography: None,
        }))
    }

    async fn album_songs(&self, album: &Album) -> Result<Vec<Hit>, ProviderError> {
        if !is_deezer_id(&album.id) {
            return Err(ProviderError::Unavailable);
        }
        let path = format!("album/{}/tracks", album.id);
        let mut songs = self.rows(&path, &[("limit", "500")], deezer_song).await?;
        for song in &mut songs {
            song.album = Some(album.title.clone());
            song.cover_url.clone_from(&album.cover_url);
        }
        Ok(songs)
    }

    async fn covers(&self, hit: &Hit) -> Result<Vec<Cover>, ProviderError> {
        let query = format!("{} {}", hit.artist, hit.title);
        let query = [("q", query.trim()), ("limit", "10")];
        let songs = self.rows("search", &query, deezer_song).await?;
        Ok(songs
            .into_iter()
            .filter(|song| same_song(hit, &song.artist, &song.title))
            .filter_map(|song| {
                Some(Cover {
                    provider: "deezer".into(),
                    url: song.cover_url?,
                    album: song.album,
                })
            })
            .collect())
    }
}

/// Covers from Apple's iTunes Search API, about 20 requests a minute.
pub struct ITunes {
    client: Client,
}

impl ITunes {
    pub fn new() -> Result<Self, ProviderError> {
        let client = client(DEFAULT_AGENT)?;
        Ok(Self { client })
    }
}

#[async_trait]
impl InfoProvider for ITunes {
    fn id(&self) -> &str {
        "itunes"
    }

    async fn covers(&self, hit: &Hit) -> Result<Vec<Cover>, ProviderError> {
        let term = format!("{} {}", hit.artist, hit.title);
        let request = self.client.get("https://itunes.apple.com/search").query(&[
            ("term", term.trim()),
            ("media", "music"),
            ("entity", "song"),
            ("limit", "10"),
        ]);
        let doc = json_response(ITUNES_LIMIT.send(request).await?).await?;
        let rows = doc["results"].as_array().into_iter().flatten();
        Ok(rows
            .filter(|row| {
                let text = |key: &str| row[key].as_str().unwrap_or_default();
                same_song(hit, text("artistName"), text("trackName"))
            })
            .filter_map(|row| {
                let url = https(&row["artworkUrl100"])?;
                Some(Cover {
                    provider: "itunes".into(),
                    url: crate::image_url(&url, crate::ImageSize::Large),
                    album: string(&row["collectionName"]),
                })
            })
            .collect())
    }
}

/// Covers from MusicBrainz and the Cover Art Archive. One request a second.
pub struct MusicBrainz {
    client: Client,
    next: tokio::sync::Mutex<Option<Instant>>,
}

impl MusicBrainz {
    pub fn new() -> Result<Self, ProviderError> {
        Self::with_user_agent(DEFAULT_AGENT)
    }

    /// MusicBrainz asks apps to identify themselves, such as
    /// `MyApp/1.0 (contact address)`, and may block generic names.
    pub fn with_user_agent(name: &str) -> Result<Self, ProviderError> {
        Ok(Self {
            client: client(name)?,
            next: Default::default(),
        })
    }
}

#[async_trait]
impl InfoProvider for MusicBrainz {
    fn id(&self) -> &str {
        "musicbrainz"
    }

    async fn covers(&self, hit: &Hit) -> Result<Vec<Cover>, ProviderError> {
        let quoted = |text: &str| format!("\"{}\"", text.replace(['"', '\\'], " "));
        let query = format!(
            "recording:{} AND artist:{}",
            quoted(&hit.title),
            quoted(&hit.artist)
        );
        {
            let mut next = self.next.lock().await;
            if let Some(at) = *next {
                sleep_until(at).await;
            }
            *next = Some(Instant::now() + Duration::from_millis(1_100));
        }
        let request = self
            .client
            .get("https://musicbrainz.org/ws/2/recording")
            .query(&[("query", query.as_str()), ("fmt", "json"), ("limit", "10")]);
        let answer = timeout(BRAINZ_TIMEOUT, BRAINZ_LIMIT.send(request)).await;
        let answer = answer.unwrap_or_else(|_| {
            BRAINZ_LIMIT.pause(Duration::from_secs(60));
            Err(ProviderError::Timeout)
        })?;
        let doc = json_response(answer).await?;
        let mut covers = Vec::new();
        let releases = doc["recordings"]
            .as_array()
            .into_iter()
            .flatten()
            .filter(|row| {
                let artist = row["artist-credit"][0]["name"].as_str().unwrap_or_default();
                same_song(hit, artist, row["title"].as_str().unwrap_or_default())
            })
            .flat_map(|row| row["releases"].as_array().into_iter().flatten());
        // Many releases have no image, so look before offering an address.
        for release in releases.take(4) {
            let Some(id) = release["id"].as_str().filter(|id| {
                id.len() == 36 && id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-')
            }) else {
                continue;
            };
            let url = format!("https://coverartarchive.org/release/{id}/front-500");
            let answer = self.client.head(&url).send().await.map_err(transport)?;
            if answer.status().is_success() || answer.status() == StatusCode::TEMPORARY_REDIRECT {
                covers.push(Cover {
                    provider: "musicbrainz".into(),
                    url,
                    album: string(&release["title"]),
                });
                break;
            }
        }
        Ok(covers)
    }
}

/// Short biographies in the user's language, else in English. The text is
/// licensed under CC BY-SA, so link the article.
pub struct Wikipedia {
    client: Client,
    languages: Vec<String>,
}

/// Words in the short descriptions that tell a band from a city or a footballer
/// of the same name, as in Glyph Apps.
const MUSIC_WORDS: &[&str] = &[
    "musician",
    "singer",
    "rapper",
    "band",
    "duo",
    "trio",
    "group",
    "dj",
    "producer",
    "songwriter",
    "composer",
    "vocalist",
    "guitarist",
    "drummer",
    "pianist",
    "hip hop",
    "music",
    "musik",
    "sänger",
    "komponist",
    "produzent",
    "рэп",
    "репер",
    "певец",
    "певица",
    "музыкант",
    "группа",
    "исполнитель",
    "продюсер",
    "композитор",
    "диджей",
];

impl Wikipedia {
    /// `language` is a Wikipedia language code such as `de`.
    pub fn new(language: &str) -> Result<Self, ProviderError> {
        Self::with_user_agent(language, DEFAULT_AGENT)
    }

    pub fn with_user_agent(language: &str, name: &str) -> Result<Self, ProviderError> {
        let language = language.trim().to_ascii_lowercase();
        let valid = (2..=12).contains(&language.len())
            && language
                .bytes()
                .all(|c| c.is_ascii_lowercase() || c == b'-');
        let mut languages = vec!["en".to_owned()];
        if valid && language != "en" {
            languages.insert(0, language);
        }
        Ok(Self {
            client: client(name)?,
            languages,
        })
    }

    async fn article(
        &self,
        language: &str,
        name: &str,
    ) -> Result<Option<Biography>, ProviderError> {
        let base = format!("https://{language}.wikipedia.org");
        let request = self.client.get(format!("{base}/w/api.php")).query(&[
            ("action", "query"),
            ("list", "search"),
            ("srsearch", name),
            ("srlimit", "5"),
            ("format", "json"),
        ]);
        let doc = json_response(WIKIPEDIA_LIMIT.send(request).await?).await?;
        let titles = doc["query"]["search"].as_array().into_iter().flatten();
        for title in titles.filter_map(|row| row["title"].as_str()) {
            // "Muse (band)" is an article about Muse.
            let plain = title.split(" (").next().unwrap_or(title);
            if normalize(plain) != normalize(name) {
                continue;
            }
            let mut url = Url::parse(&format!("{base}/api/rest_v1/page/summary")).unwrap();
            url.path_segments_mut()
                .unwrap()
                .push(&title.replace(' ', "_"));
            let page = match WIKIPEDIA_LIMIT.send(self.client.get(url)).await {
                Ok(response) => json_response(response).await?,
                Err(ProviderError::Unavailable) => continue,
                Err(error) => return Err(error),
            };
            let about = page["description"]
                .as_str()
                .unwrap_or_default()
                .to_lowercase();
            if page["type"] == "disambiguation" || !MUSIC_WORDS.iter().any(|w| about.contains(w)) {
                continue;
            }
            if let (Some(text), Some(url)) = (
                string(&page["extract"]),
                https(&page["content_urls"]["desktop"]["page"]),
            ) {
                return Ok(Some(Biography {
                    text,
                    url,
                    image_url: https(&page["originalimage"]["source"]),
                }));
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl InfoProvider for Wikipedia {
    fn id(&self) -> &str {
        "wikipedia"
    }

    async fn biography(&self, artist: &str) -> Result<Option<Biography>, ProviderError> {
        if normalize(artist).is_empty() {
            return Ok(None);
        }
        for language in &self.languages {
            if let Some(found) = self.article(language, artist).await? {
                return Ok(Some(found));
            }
        }
        Ok(None)
    }
}
