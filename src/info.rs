//! Artists, albums, biographies and cover images, separate from playback.
use crate::{async_trait, search::normalize, Framework, Hit, ProviderError};
use std::{collections::HashSet, future::Future, sync::Arc, time::Duration};
use tokio::{
    task::JoinSet,
    time::{timeout, timeout_at, Instant},
};

const INFO_TIMEOUT: Duration = Duration::from_secs(10);
/// Extra time for slower services once one has found something.
const STRAGGLERS: Duration = Duration::from_millis(1_500);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Artist {
    pub provider: String,
    pub id: String,
    pub name: String,
    pub image_url: Option<String>,
    pub fans: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlbumKind {
    Album,
    Ep,
    Single,
    Compilation,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Album {
    pub provider: String,
    pub id: String,
    pub title: String,
    pub artist: String,
    pub cover_url: Option<String>,
    /// `YYYY-MM-DD`.
    pub release_date: Option<String>,
    pub kind: Option<AlbumKind>,
    pub track_count: Option<u32>,
}

/// Show `url` as the source of the text.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Biography {
    pub text: String,
    pub url: String,
    pub image_url: Option<String>,
}

/// Everything for an artist view. The songs can be played as they are.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ArtistPage {
    pub artist: Artist,
    pub top_songs: Vec<Hit>,
    /// Newest first.
    pub albums: Vec<Album>,
    pub related: Vec<Artist>,
    pub biography: Option<Biography>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Cover {
    pub provider: String,
    pub url: String,
    pub album: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageSize {
    /// About 250 pixels, for lists.
    Small,
    /// About 500 pixels, for grids.
    Medium,
    /// About 1000 pixels, for a full view.
    Large,
}

/// The same cover or artist image in another size. Works for the built-in
/// sources and returns other addresses unchanged.
pub fn image_url(url: &str, size: ImageSize) -> String {
    let (px, archive, video) = match size {
        ImageSize::Small => (250, 250, "mqdefault"),
        ImageSize::Medium => (500, 500, "hqdefault"),
        ImageSize::Large => (1000, 1200, "hqdefault"),
    };
    let host = url
        .strip_prefix("https://")
        .and_then(|rest| rest.split('/').next())
        .unwrap_or_default();
    let cut = |at: char| url.rsplit_once(at);
    if host.ends_with(".dzcdn.net") {
        if let Some((image, format)) = cut('/') {
            if let Some((_, quality)) = format.split_once('-') {
                return format!("{image}/{px}x{px}-{quality}");
            }
        }
    } else if host.ends_with(".mzstatic.com") {
        if let Some((image, _)) = cut('/') {
            return format!("{image}/{px}x{px}bb.jpg");
        }
    } else if host.ends_with(".googleusercontent.com") {
        if let Some((image, _)) = url.rsplit_once("=w") {
            return format!("{image}=w{px}-h{px}-l90-rj");
        }
    } else if host == "coverartarchive.org" {
        if let Some((release, _)) = url.rsplit_once("/front") {
            return format!("{release}/front-{archive}");
        }
    } else if host == "i.ytimg.com" {
        if let Some((video_id, _)) = cut('/') {
            return format!("{video_id}/{video}.jpg");
        }
    }
    url.to_owned()
}

/// Video stills are letterboxed and rarely show the cover.
pub(crate) fn is_video_still(url: &str) -> bool {
    url.starts_with("https://i.ytimg.com/")
}

/// The matching rules of the search, for services that return similar songs.
#[cfg(feature = "online")]
pub(crate) fn same_song(hit: &Hit, artist: &str, title: &str) -> bool {
    use crate::search::{artist_key, title_key};
    let key = title_key(&hit.title);
    !key.is_empty()
        && key == title_key(title)
        && artist_key(&hit.artist) == artist_key(artist)
        && !artist.trim().is_empty()
}

/// A metadata service. Implement only what it offers.
#[async_trait]
pub trait InfoProvider: Send + Sync {
    fn id(&self) -> &str;
    async fn search_artists(&self, _query: &str) -> Result<Vec<Artist>, ProviderError> {
        Ok(Vec::new())
    }
    async fn search_albums(&self, _query: &str) -> Result<Vec<Album>, ProviderError> {
        Ok(Vec::new())
    }
    /// Details for an ID returned by this provider. The biography may be
    /// left to another one.
    async fn artist_page(&self, _artist: &Artist) -> Result<Option<ArtistPage>, ProviderError> {
        Ok(None)
    }
    async fn biography(&self, _artist: &str) -> Result<Option<Biography>, ProviderError> {
        Ok(None)
    }
    /// Songs of an album returned by this provider, in album order.
    async fn album_songs(&self, _album: &Album) -> Result<Vec<Hit>, ProviderError> {
        Ok(Vec::new())
    }
    /// Covers of exactly this song, best first.
    async fn covers(&self, _hit: &Hit) -> Result<Vec<Cover>, ProviderError> {
        Ok(Vec::new())
    }
}

async fn limited<T>(
    work: impl Future<Output = Result<T, ProviderError>>,
) -> Result<T, ProviderError> {
    timeout(INFO_TIMEOUT, work)
        .await
        .unwrap_or(Err(ProviderError::Timeout))
}

/// One failed service does not hide what the others found.
fn combine<T>(parts: Vec<Result<Vec<T>, ProviderError>>) -> Result<Vec<T>, ProviderError> {
    let mut all = Vec::new();
    let mut failure = None;
    for part in parts {
        match part {
            Ok(rows) => all.extend(rows),
            Err(error) => failure = failure.or(Some(error)),
        }
    }
    match failure {
        Some(error) if all.is_empty() => Err(error),
        _ => Ok(all),
    }
}

impl Framework {
    /// Services are preferred in the order in which they were registered.
    pub fn register_info(&mut self, provider: impl InfoProvider + 'static) {
        self.info.push(Arc::new(provider));
    }

    /// Ask all services at once and keep their order. After the first useful
    /// answer, a stalled service cannot hold up the result for long.
    async fn ask_all<T, F>(
        &self,
        useful: impl Fn(&T) -> bool,
        ask: impl Fn(Arc<dyn InfoProvider>) -> F,
    ) -> Vec<Result<T, ProviderError>>
    where
        T: Send + 'static,
        F: Future<Output = Result<T, ProviderError>> + Send + 'static,
    {
        let mut jobs = JoinSet::new();
        for (rank, service) in self.info.iter().enumerate() {
            let work = ask(service.clone());
            jobs.spawn(async move { (rank, limited(work).await) });
        }
        let mut done = Vec::new();
        let mut deadline = Instant::now() + INFO_TIMEOUT;
        while let Ok(Some(result)) = timeout_at(deadline, jobs.join_next()).await {
            let result = result.unwrap_or((usize::MAX, Err(ProviderError::TaskFailed)));
            if result.1.as_ref().is_ok_and(&useful) {
                deadline = deadline.min(Instant::now() + STRAGGLERS);
            }
            done.push(result);
        }
        if done.is_empty() && !self.info.is_empty() {
            return vec![Err(ProviderError::Timeout)];
        }
        done.sort_by_key(|(rank, _)| *rank);
        done.into_iter().map(|(_, result)| result).collect()
    }

    fn info_of(&self, id: &str) -> Result<&Arc<dyn InfoProvider>, ProviderError> {
        self.info
            .iter()
            .find(|service| service.id() == id)
            .ok_or(ProviderError::Unavailable)
    }

    pub async fn search_artists(&self, query: &str) -> Result<Vec<Artist>, ProviderError> {
        let query: Arc<str> = query.trim().into();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let parts = self.ask_all(
            |rows: &Vec<_>| !rows.is_empty(),
            |service| {
                let query = query.clone();
                async move { service.search_artists(&query).await }
            },
        );
        combine(parts.await)
    }

    pub async fn search_albums(&self, query: &str) -> Result<Vec<Album>, ProviderError> {
        let query: Arc<str> = query.trim().into();
        if query.is_empty() {
            return Ok(Vec::new());
        }
        let parts = self.ask_all(
            |rows: &Vec<_>| !rows.is_empty(),
            |service| {
                let query = query.clone();
                async move { service.search_albums(&query).await }
            },
        );
        combine(parts.await)
    }

    /// Find an artist by name. None if nobody has exactly this name, apart
    /// from case, accents and punctuation. The most popular one wins.
    pub async fn artist(&self, name: &str) -> Result<Option<ArtistPage>, ProviderError> {
        let key = normalize(name);
        let found = self.search_artists(name).await?;
        let best = found
            .into_iter()
            .filter(|artist| !key.is_empty() && normalize(&artist.name) == key)
            .reduce(|best, next| if next.fans > best.fans { next } else { best });
        match best {
            Some(artist) => self.artist_page(&artist).await.map(Some),
            None => Ok(None),
        }
    }

    /// Songs, albums and related artists from the artist's own service and a
    /// biography from any. A missing biography is not an error.
    pub async fn artist_page(&self, artist: &Artist) -> Result<ArtistPage, ProviderError> {
        let service = self.info_of(&artist.provider)?.clone();
        let wanted = artist.clone();
        let page = tokio::spawn(async move { limited(service.artist_page(&wanted)).await });
        let name: Arc<str> = artist.name.as_str().into();
        let texts = self
            .ask_all(Option::is_some, |service| {
                let name = name.clone();
                async move { service.biography(&name).await }
            })
            .await;
        let mut page = page
            .await
            .map_err(|_| ProviderError::TaskFailed)??
            .ok_or(ProviderError::Unavailable)?;
        page.biography = page
            .biography
            .or_else(|| texts.into_iter().find_map(|text| text.ok().flatten()));
        if page.artist.image_url.is_none() {
            page.artist.image_url = page.biography.as_ref().and_then(|b| b.image_url.clone());
        }
        Ok(page)
    }

    pub async fn album_songs(&self, album: &Album) -> Result<Vec<Hit>, ProviderError> {
        limited(self.info_of(&album.provider)?.album_songs(album)).await
    }

    /// All covers found for a song, for example for a cover picker.
    pub async fn covers(&self, hit: &Hit) -> Result<Vec<Cover>, ProviderError> {
        let hit = Arc::new(hit.clone());
        let parts = self.ask_all(
            |rows: &Vec<_>| !rows.is_empty(),
            |service| {
                let hit = hit.clone();
                async move { service.covers(&hit).await }
            },
        );
        let mut covers = combine(parts.await)?;
        let mut seen = HashSet::new();
        covers.retain(|cover| seen.insert(cover.url.clone()));
        Ok(covers)
    }

    /// The best cover. Asks the next service only if the previous one has
    /// none. A video still is the last resort.
    pub async fn cover(&self, hit: &Hit) -> Result<Option<Cover>, ProviderError> {
        let own = hit.cover_url.as_ref().map(|url| Cover {
            url: url.clone(),
            album: hit.album.clone(),
            ..Cover::default()
        });
        if own
            .as_ref()
            .is_some_and(|cover| !is_video_still(&cover.url))
        {
            return Ok(own);
        }
        let mut failure = None;
        for service in &self.info {
            match limited(service.covers(hit)).await {
                Ok(covers) => {
                    if let Some(cover) = covers.into_iter().next() {
                        return Ok(Some(cover));
                    }
                }
                Err(error) => failure = failure.or(Some(error)),
            }
        }
        match (own, failure) {
            (None, Some(error)) => Err(error),
            (own, _) => Ok(own),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resizes_known_hosts_and_leaves_others_alone() {
        for (url, small) in [
            (
                "https://cdn-images.dzcdn.net/images/cover/2b4b/1000x1000-000000-80-0-0.jpg",
                "https://cdn-images.dzcdn.net/images/cover/2b4b/250x250-000000-80-0-0.jpg",
            ),
            (
                "https://is1-ssl.mzstatic.com/image/thumb/v4/1.jpg/100x100bb.jpg",
                "https://is1-ssl.mzstatic.com/image/thumb/v4/1.jpg/250x250bb.jpg",
            ),
            (
                "https://yt3.googleusercontent.com/a-b_c=w544-h544-l90-rj",
                "https://yt3.googleusercontent.com/a-b_c=w250-h250-l90-rj",
            ),
            (
                "https://coverartarchive.org/release/1/front-1200",
                "https://coverartarchive.org/release/1/front-250",
            ),
            (
                "https://dzcdn.net.example.org/a/1000x1000-1.jpg",
                "https://dzcdn.net.example.org/a/1000x1000-1.jpg",
            ),
        ] {
            assert_eq!(image_url(url, ImageSize::Small), small);
        }
    }
}
