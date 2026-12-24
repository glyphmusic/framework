//! Songs from YouTube, found through YouTube Music's own search and resolved
//! by r-dlp. No account, API key, external program or media file on disk.
use super::{json_response, stream, transport, Backoff};
use crate::{async_trait, AudioStream, Lyrics, Provider, ProviderError, Track};
use r_dlp::Resolver;
use reqwest::{
    header::{CONTENT_TYPE, ORIGIN},
    Client, Url,
};
use serde_json::{json, Value};
use std::{
    collections::{HashSet, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MUSIC: &str = "https://music.youtube.com";
const WEB: &str = "https://www.youtube.com";
/// YouTube's own filters for songs and for videos.
const SONGS_ONLY: &str = "EgWKAQIIAWoKEAkQBRAKEAMQBA==";
const VIDEOS_ONLY: &str = "EgIQAQ==";
const MAX_RESULTS: usize = 20;
const MAX_LINKS: usize = 64;
/// Signed links are dropped this long before they expire.
const EXPIRY_MARGIN: u64 = 120;
const WINDOW: u64 = 1024 * 1024;
/// YouTube serves some anonymous sessions only the first megabyte of a song.
const BEHIND_LIMIT: u64 = 1_100_000;

static API_LIMIT: Backoff = Backoff(Mutex::new(None));
static MEDIA_LIMIT: Backoff = Backoff(Mutex::new(None));

#[derive(Clone)]
struct Link {
    id: String,
    url: Url,
    agent: &'static str,
    expires: u64,
}

/// Register with [`crate::Framework::register_fallback`] to fetch only songs
/// that the other catalogs do not have, or with [`crate::Framework::register`]
/// to search YouTube every time. Only the first page has results.
///
/// The app is responsible for the rights to the music and for following
/// YouTube's terms in its country and use case.
pub struct YouTube {
    client: Client,
    resolver: Arc<Resolver>,
    links: Mutex<VecDeque<Link>>,
    warm: AtomicBool,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn media_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|host| host.ends_with(".googlevideo.com"))
}

fn resolve_error(error: r_dlp::Error) -> ProviderError {
    match error {
        r_dlp::Error::DeadlineExceeded => ProviderError::Timeout,
        r_dlp::Error::Network(error) => transport(error),
        error => ProviderError::Other(format!("YouTube: {error}")),
    }
}

impl YouTube {
    pub fn new() -> Result<Self, ProviderError> {
        let client = Client::builder()
            .user_agent(r_dlp::USER_AGENT)
            .https_only(true)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() <= 4 && media_host(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.stop()
                }
            }))
            .connect_timeout(Duration::from_secs(5))
            .read_timeout(Duration::from_secs(8))
            .build()
            .map_err(transport)?;
        Ok(Self {
            client,
            resolver: Arc::new(Resolver::new().map_err(resolve_error)?),
            links: Mutex::default(),
            warm: AtomicBool::new(false),
        })
    }

    /// One request to YouTube's own web API, as YouTube Music or YouTube.
    async fn call(&self, method: &str, music: bool, input: Value) -> Result<Value, ProviderError> {
        let (origin, name, number, version) = if music {
            (MUSIC, "WEB_REMIX", "67", "1.20260930.01.00")
        } else {
            (WEB, "WEB", "1", "2.20260930.01.00")
        };
        let mut body = json!({
            "context": {"client": {"clientName": name, "clientVersion": version, "hl": "en", "gl": "US"}},
        });
        if let (Value::Object(body), Value::Object(input)) = (&mut body, input) {
            body.extend(input);
        }
        let request = self
            .client
            .post(format!("{origin}/youtubei/v1/{method}?prettyPrint=false"))
            .header(CONTENT_TYPE, "application/json")
            .header(ORIGIN, origin)
            .header("x-youtube-client-name", number)
            .header("x-youtube-client-version", version)
            .body(body.to_string());
        let doc = json_response(API_LIMIT.send(request).await?).await?;
        // An answer without this field is a block page or a changed API.
        if doc.get("contents").is_none() {
            return Err(ProviderError::Other("YouTube: unexpected answer".into()));
        }
        Ok(doc)
    }

    async fn find(&self, query: &str, songs: bool) -> Result<Vec<Track>, ProviderError> {
        let filter = if songs { SONGS_ONLY } else { VIDEOS_ONLY };
        let input = json!({"query": query, "params": filter});
        Ok(parse(&self.call("search", songs, input).await?, songs))
    }

    async fn link(&self, id: &str) -> Result<Link, ProviderError> {
        if let Some(link) = self.links.lock().unwrap().iter().find(|l| l.id == id) {
            if link.expires > now() + EXPIRY_MARGIN {
                return Ok(link.clone());
            }
        }
        let audio = self.resolver.resolve(id).await.map_err(resolve_error)?;
        let url = Url::parse(&audio.url)
            .ok()
            .filter(media_host)
            .ok_or(ProviderError::Unavailable)?;
        let expires = url
            .query_pairs()
            .find(|(key, _)| key == "expire")
            .and_then(|(_, at)| at.parse().ok())
            .unwrap_or_else(|| now() + 1_800);
        let link = Link {
            id: id.into(),
            url,
            agent: audio.user_agent,
            expires,
        };
        let mut links = self.links.lock().unwrap();
        links.retain(|l| l.id != id);
        links.push_back(link.clone());
        if links.len() > MAX_LINKS {
            links.pop_front();
        }
        Ok(link)
    }

    async fn request(&self, id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        let link = self.link(id).await?;
        let remote = stream::Remote {
            client: self.client.clone(),
            url: link.url,
            agent: Some(link.agent),
            window: Some(WINDOW),
            limit: &MEDIA_LIMIT,
        };
        // Find out before playback starts, not a minute into the song. The
        // refusal is final here: the player goes on to the official widget.
        let (first, rest) = tokio::join!(remote.request(0), remote.request(BEHIND_LIMIT));
        let first = first?;
        if matches!(rest, Err(ProviderError::Unavailable)) {
            return Err(ProviderError::Other(
                "YouTube: only the start of the song is available to this session".into(),
            ));
        }
        Ok(stream::decode(remote, first))
    }
}

#[async_trait]
impl Provider for YouTube {
    fn id(&self) -> &str {
        "youtube"
    }

    async fn search(&self, query: &str) -> Result<Vec<Track>, ProviderError> {
        // Resolving the first song then skips the connection setup.
        if !self.warm.swap(true, Ordering::Relaxed) {
            let resolver = self.resolver.clone();
            tokio::spawn(async move { resolver.warmup().await });
        }
        match self.find(query, true).await {
            Ok(songs) if !songs.is_empty() => Ok(songs),
            Err(ProviderError::RetryAfter(wait)) => Err(ProviderError::RetryAfter(wait)),
            // Some recordings exist only as an ordinary video.
            _ => self.find(query, false).await,
        }
    }

    async fn open(&self, track_id: &str) -> Result<Box<dyn AudioStream>, ProviderError> {
        if r_dlp::video_id(track_id).ok().as_deref() != Some(track_id) {
            return Err(ProviderError::Unavailable);
        }
        match self.request(track_id).await {
            // The link was refused. A fresh one usually works.
            Err(ProviderError::Unavailable) => {
                self.stream_failed(track_id);
                self.request(track_id).await
            }
            result => result,
        }
    }

    /// Plain text only. YouTube Music credits its own supplier.
    async fn lyrics(&self, track_id: &str) -> Result<Option<Lyrics>, ProviderError> {
        let Ok(id) = r_dlp::video_id(track_id) else {
            return Ok(None);
        };
        let song = self.call("next", true, json!({"videoId": id})).await?;
        let mut links = Vec::new();
        renderers(&song, "browseEndpoint", &mut links);
        let Some(page) = links
            .iter()
            .filter_map(|link| link["browseId"].as_str())
            .find(|id| id.starts_with("MPLY"))
        else {
            return Ok(None);
        };
        let doc = self.call("browse", true, json!({"browseId": page})).await?;
        let mut shelves = Vec::new();
        renderers(&doc, "musicDescriptionShelfRenderer", &mut shelves);
        Ok(shelves.first().and_then(|shelf| {
            Some(Lyrics {
                provider: "youtube".into(),
                credit: text(&shelf["footer"]),
                plain: Some(text(&shelf["description"])?.replace("\r\n", "\n")),
                ..Lyrics::default()
            })
        }))
    }

    fn stream_failed(&self, track_id: &str) {
        self.links.lock().unwrap().retain(|l| l.id != track_id);
    }

    #[cfg(feature = "engine")]
    fn embed(&self, track_id: &str) -> Option<crate::Embed> {
        Some(crate::Embed::youtube(track_id))
    }
}

/// `3:45` or `1:02:03` in milliseconds.
fn length(text: &str) -> Option<u64> {
    if !text.contains(':') {
        return None;
    }
    let seconds = text.trim().split(':').try_fold(0u64, |total, part| {
        total
            .checked_mul(60)?
            .checked_add(part.parse::<u64>().ok()?)
    })?;
    seconds.checked_mul(1_000).filter(|&ms| ms > 0)
}

fn text(node: &Value) -> Option<String> {
    if let Some(text) = node["simpleText"].as_str() {
        return Some(text.into());
    }
    let runs = node["runs"].as_array()?;
    let text: String = runs.iter().filter_map(|run| run["text"].as_str()).collect();
    (!text.is_empty()).then_some(text)
}

/// Every renderer of this kind in display order, wherever YouTube nests it.
fn renderers<'a>(node: &'a Value, kind: &str, found: &mut Vec<&'a Value>) {
    match node {
        Value::Object(map) => match map.get(kind) {
            Some(renderer) => found.push(renderer),
            None => map.values().for_each(|v| renderers(v, kind, found)),
        },
        Value::Array(items) => items.iter().for_each(|v| renderers(v, kind, found)),
        _ => {}
    }
}

fn parse(doc: &Value, songs: bool) -> Vec<Track> {
    let (kind, read): (_, fn(&Value) -> Option<Track>) = if songs {
        ("musicResponsiveListItemRenderer", song)
    } else {
        ("videoRenderer", video)
    };
    let mut found = Vec::new();
    renderers(doc, kind, &mut found);
    let mut seen = HashSet::new();
    found
        .into_iter()
        .filter_map(read)
        .filter(|t| r_dlp::video_id(&t.id).is_ok_and(|id| id == t.id))
        .filter(|t| seen.insert(t.id.clone()))
        .take(MAX_RESULTS)
        .collect()
}

/// Columns are the title, then `Artist & Artist • Album • 3:45`.
fn song(row: &Value) -> Option<Track> {
    let column = |i: usize| {
        text(&row["flexColumns"][i]["musicResponsiveListItemFlexColumnRenderer"]["text"])
    };
    let details = column(1)?;
    let parts: Vec<_> = details.split(" • ").collect();
    Some(Track {
        id: row["playlistItemData"]["videoId"].as_str()?.into(),
        title: column(0)?,
        artist: parts.first()?.trim().into(),
        album: (parts.len() == 3).then(|| parts[1].trim().into()),
        cover_url: cover(row),
        duration_ms: parts.last().and_then(|part| length(part)),
        isrc: None,
    })
}

/// Rows carry thumbnails. The same address serves a size fit for a player.
fn cover(row: &Value) -> Option<String> {
    let sizes = &row["thumbnail"]["musicThumbnailRenderer"]["thumbnail"]["thumbnails"];
    let url = sizes.as_array()?.last()?["url"].as_str()?;
    if !url.starts_with("https://") {
        return None;
    }
    Some(match url.rsplit_once("=w") {
        Some((image, _)) => format!("{image}=w544-h544-l90-rj"),
        None => url.into(),
    })
}

/// Live streams and premieres have no length and are left out.
fn video(row: &Value) -> Option<Track> {
    let raw = text(&row["title"])?;
    let channel = text(&row["ownerText"]).or_else(|| text(&row["longBylineText"]))?;
    let title = without_labels(&raw);
    let (artist, title) = match (channel.strip_suffix(" - Topic"), title.split_once(" - ")) {
        (Some(artist), _) => (artist, title),
        (None, Some((artist, title))) if !artist.trim().is_empty() => (artist, title),
        _ => (channel.strip_suffix("VEVO").unwrap_or(&channel), title),
    };
    let id = row["videoId"].as_str()?;
    Some(Track {
        id: id.into(),
        title: title.trim().into(),
        artist: artist.trim().into(),
        cover_url: Some(format!("https://i.ytimg.com/vi/{id}/hqdefault.jpg")),
        duration_ms: Some(length(&text(&row["lengthText"])?)?),
        ..Track::default()
    })
}

/// Drop trailing labels such as `(Official Video)` or `[Lyrics]`.
fn without_labels(raw: &str) -> &str {
    let mut title = raw.trim();
    while let Some(at) = title
        .strip_suffix([')', ']'])
        .and_then(|inner| inner.rfind(['(', '[']))
        .filter(|&at| at > 0)
    {
        let label = title[at..].to_lowercase();
        let labels = [
            "official",
            "lyric",
            "audio",
            "video",
            "visualizer",
            "hd",
            "4k",
        ];
        if !label
            .split(|c: char| !c.is_alphanumeric())
            .any(|word| labels.contains(&word.trim_end_matches('s')))
        {
            break;
        }
        title = title[..at].trim_end();
    }
    title
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The shapes come from live answers. A silent change in how they are read
    /// would attach the wrong artist or length and break source matching.
    #[test]
    fn reads_songs_and_videos_and_leaves_out_unplayable_rows() {
        let column = |runs: &[&str]| {
            let runs: Vec<_> = runs.iter().map(|t| json!({"text": t})).collect();
            json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}})
        };
        let row = |id: &str, details: &[&str]| {
            json!({"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": id},
                "flexColumns": [column(&["Song"]), column(details)],
            }})
        };
        let doc = json!({"contents": [
            row("lYBUbBu4W08", &["One", " & ", "Two", " • ", "Album", " • ", "3:34"]),
            row("lYBUbBu4W08", &["Repeated", " • ", "Album", " • ", "3:34"]),
            row("../bad/id", &["One", " • ", "Album", " • ", "3:34"]),
        ]});
        let songs = parse(&doc, true);
        assert_eq!(songs.len(), 1);
        assert_eq!(songs[0].artist, "One & Two");
        assert_eq!(songs[0].album.as_deref(), Some("Album"));
        assert_eq!(songs[0].duration_ms, Some(214_000));

        let video = |id: &str, title: &str, channel: &str, length: Value| {
            json!({"videoRenderer": {
                "videoId": id, "title": {"runs": [{"text": title}]},
                "ownerText": {"runs": [{"text": channel}]}, "lengthText": length,
            }})
        };
        let time = json!({"simpleText": "1:02:03"});
        let doc = json!({"contents": [
            video("dQw4w9WgXcQ", "Artist - Song (Live) (Official Video) [HD]", "x", time.clone()),
            video("9bZkp7q19f0", "Song - Part 2", "Artist - Topic", time),
            video("liveliveliv", "24/7 radio", "Radio", Value::Null),
        ]});
        let videos = parse(&doc, false);
        let read: Vec<_> = videos
            .iter()
            .map(|t| (t.artist.as_str(), t.title.as_str(), t.duration_ms))
            .collect();
        assert_eq!(
            read,
            [
                ("Artist", "Song (Live)", Some(3_723_000)),
                ("Artist", "Song - Part 2", Some(3_723_000))
            ]
        );
    }
}
