use crate::{Capabilities, Entry, Framework, Hit, ProviderError, Source, Track};
use std::collections::{HashMap, HashSet};
use std::{sync::Arc, time::Duration};
use tokio::{
    task::{Id, JoinSet},
    time::{timeout, timeout_at, Instant},
};
use unicode_normalization::{char::is_combining_mark, UnicodeNormalization};

/// Head start of the regular providers before a fallback joins the search.
const FALLBACK_AFTER: Duration = Duration::from_millis(800);

/// Fallback providers held back while the regular ones may still match.
struct Held {
    entries: Vec<Entry>,
    query: Arc<str>,
    page: usize,
    words: HashSet<String>,
    playable: HashSet<String>,
    due: Instant,
}

impl Held {
    /// The query names this title in full and nothing the hit does not have.
    fn matches(&self, hit: &Hit) -> bool {
        let title = title_key(&hit.title);
        let known = format!("{} {}", normalize(&hit.artist), normalize(&hit.title));
        let known: HashSet<_> = known.split(' ').collect();
        !title.is_empty()
            && title.split(' ').all(|word| self.words.contains(word))
            && self.words.iter().all(|word| known.contains(word.as_str()))
            && hit
                .sources
                .iter()
                .any(|s| self.playable.contains(&s.provider))
    }
}

/// One completion per queried provider, including empty batches and failures.
#[derive(Debug)]
pub struct SearchEvent {
    pub provider: String,
    /// Stable, search-local indices of added or updated rows in [Search::hits].
    pub changed: Result<Vec<usize>, ProviderError>,
}

/// Dropping the search aborts its outstanding provider tasks.
#[must_use]
#[derive(Default)]
pub struct Search {
    pending: JoinSet<Result<Vec<Track>, ProviderError>>,
    providers: HashMap<Id, String>,
    hits: Vec<Hit>,
    seen: HashSet<Source>,
    by_isrc: HashMap<String, usize>,
    by_text: HashMap<(String, String), Vec<usize>>,
    held: Option<Held>,
}

impl Framework {
    /// Start all providers immediately. Blank queries complete without work.
    pub fn search(&self, query: &str) -> Search {
        self.search_page(query, 0)
    }

    /// Each page has its own stable row indices.
    pub fn search_page(&self, query: &str, page: usize) -> Search {
        let mut search = Search::default();
        let query: Arc<str> = query.trim().into();
        if !query.is_empty() {
            let (held, regular): (Vec<_>, Vec<_>) = self.entries.iter().partition(|e| e.fallback);
            for entry in regular {
                search.ask(entry, &query, page);
            }
            if !held.is_empty() {
                search.held = Some(Held {
                    entries: held.into_iter().cloned().collect(),
                    page,
                    words: normalize(&query).split(' ').map(str::to_owned).collect(),
                    playable: self
                        .entries
                        .iter()
                        .filter(|e| e.provider.capabilities() == Capabilities::FullPlayback)
                        .map(|e| e.id.clone())
                        .collect(),
                    due: Instant::now() + FALLBACK_AFTER,
                    query,
                });
            }
        }
        search
    }

    /// Look one recording up in the fallbacks that have not offered it yet. A
    /// song known only by name is looked up with every provider. New sources
    /// appear in row zero.
    pub(crate) fn find_elsewhere(&self, hit: &Hit) -> Search {
        let text = (artist_key(&hit.artist), title_key(&hit.title));
        if text.0.is_empty() || text.1.is_empty() {
            return Search::default();
        }
        // Seed the row so that lookups follow the normal matching rules.
        let mut search = Search::default();
        search.by_text.insert(text, vec![0]);
        if let Some(code) = hit.isrc.as_deref().and_then(normalize_isrc) {
            search.by_isrc.insert(code, 0);
        }
        search.seen.extend(hit.sources.iter().cloned());
        search.hits.push(Hit {
            sources: Vec::new(),
            ..hit.clone()
        });
        let query: Arc<str> = format!("{} {}", hit.artist, hit.title).trim().into();
        for entry in self.entries.iter().filter(|e| {
            (e.fallback || hit.sources.is_empty())
                && e.provider.capabilities() == Capabilities::FullPlayback
                && hit.sources.iter().all(|s| s.provider != e.id)
        }) {
            search.ask(entry, &query, 0);
        }
        search
    }
}

impl Search {
    pub fn hits(&self) -> &[Hit] {
        &self.hits
    }

    fn ask(&mut self, entry: &Entry, query: &Arc<str>, page: usize) {
        let provider = entry.provider.clone();
        let budget = entry.config.search_timeout;
        let query = query.clone();
        let task = self.pending.spawn(async move {
            timeout(budget, provider.search_page(&query, page))
                .await
                .unwrap_or(Err(ProviderError::Timeout))
        });
        self.providers.insert(task.id(), entry.id.clone());
    }

    /// Wait only for the next provider. Returns None after the last completion.
    pub async fn next(&mut self) -> Option<SearchEvent> {
        while let Some(due) = self.held.as_ref().map(|held| held.due) {
            if !self.pending.is_empty() {
                if let Ok(result) = timeout_at(due, self.pending.join_next_with_id()).await {
                    return Some(self.accept(result?));
                }
            }
            if let Some(held) = self.held.take() {
                for entry in &held.entries {
                    self.ask(entry, &held.query, held.page);
                }
            }
        }
        let result = self.pending.join_next_with_id().await?;
        Some(self.accept(result))
    }

    pub(super) fn poll_ready(&mut self) -> bool {
        while let Some(result) = self.pending.try_join_next_with_id() {
            self.accept(result);
        }
        !self.pending.is_empty() || self.held.is_some()
    }

    fn accept(
        &mut self,
        completed: Result<(Id, Result<Vec<Track>, ProviderError>), tokio::task::JoinError>,
    ) -> SearchEvent {
        let (id, result) = match completed {
            Ok(pair) => pair,
            Err(error) => (error.id(), Err(ProviderError::TaskFailed)),
        };
        let provider = self.providers.remove(&id).expect("registered search task");
        let changed: Result<Vec<usize>, _> = result.map(|tracks| {
            let mut touched = HashSet::new();
            tracks
                .into_iter()
                .filter_map(|track| self.merge(&provider, track))
                .filter(|&row| touched.insert(row))
                .collect()
        });
        if let (Some(held), Ok(rows)) = (&self.held, &changed) {
            if rows.iter().any(|&row| held.matches(&self.hits[row])) {
                self.held = None;
            }
        }
        SearchEvent { provider, changed }
    }

    fn merge(&mut self, provider: &str, track: Track) -> Option<usize> {
        let source = Source {
            provider: provider.to_owned(),
            track_id: track.id,
        };
        if source.track_id.trim().is_empty() || !self.seen.insert(source.clone()) {
            return None;
        }
        let text = (artist_key(&track.artist), title_key(&track.title));
        let matchable = !text.0.is_empty() && !text.1.is_empty();
        let isrc = track.isrc.as_deref().and_then(normalize_isrc);
        let duration = track.duration_ms.filter(|&ms| ms > 0);
        let existing = isrc
            .as_ref()
            .and_then(|code| self.by_isrc.get(code).copied())
            .or_else(|| {
                self.by_text.get(&text)?.iter().copied().find(|&row| {
                    let hit = &self.hits[row];
                    let conflict = matches!((&hit.isrc, &isrc), (Some(a), Some(b)) if a != b);
                    let too_far = matches!((hit.duration_ms, duration),
                        (Some(a), Some(b)) if a.abs_diff(b) > 3_000);
                    !conflict && !too_far
                })
            });

        let row = existing.unwrap_or_else(|| {
            let row = self.hits.len();
            if matchable {
                self.by_text.entry(text).or_default().push(row);
            }
            self.hits.push(Hit {
                title: track.title,
                artist: track.artist,
                duration_ms: duration,
                ..Hit::default()
            });
            row
        });
        let hit = &mut self.hits[row];
        hit.sources.push(source);
        hit.duration_ms = hit.duration_ms.or(duration);
        hit.album = hit.album.take().or(track.album);
        hit.cover_url = hit.cover_url.take().or(track.cover_url);
        if let Some(code) = isrc {
            self.by_isrc.insert(code.clone(), row);
            hit.isrc = Some(code);
        }
        Some(row)
    }
}

pub(crate) fn artist_key(raw: &str) -> String {
    let lower = raw.trim().to_lowercase();
    let mut primary = lower.strip_suffix(" - topic").unwrap_or(&lower);
    for marker in [
        ",",
        ";",
        " & ",
        " and ",
        " x ",
        " × ",
        " / ",
        " vs ",
        " vs. ",
        " и ",
        " feat.",
        " feat ",
        " ft.",
        " ft ",
        " featuring ",
        " with ",
    ] {
        if let Some((head, _)) = primary.split_once(marker) {
            primary = head;
        }
    }
    let key = normalize(primary);
    key.strip_prefix("the ").unwrap_or(&key).to_owned()
}

pub(crate) fn title_key(raw: &str) -> String {
    // Drop presentation labels, but keep recording variants even after a guest credit.
    let mut base = String::new();
    let mut variants = Vec::new();
    let mut depth = 0usize;
    let mut start = 0;
    for (i, c) in raw.char_indices() {
        match c {
            '(' | '[' | '{' => {
                if depth == 0 {
                    start = i;
                }
                depth += 1;
            }
            ')' | ']' | '}' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    let tag = normalize(&raw[start + 1..i]);
                    if is_variant(&tag) {
                        variants.push(tag);
                    }
                    base.push(' ');
                }
            }
            _ if depth == 0 => base.push(c),
            _ => {}
        }
    }
    if depth > 0 {
        base.push_str(&raw[start..]);
    }
    let lower = base.to_ascii_lowercase();
    let mut title = lower.as_str();
    if let Some((head, tail)) = title.rsplit_once(" - ") {
        if !is_variant(&normalize(tail))
            && ["remaster", "mono", "stereo", "radio edit", "version"]
                .iter()
                .any(|label| tail.contains(label))
        {
            title = head;
        }
    }
    for marker in [" feat.", " feat ", " ft.", " ft ", " featuring "] {
        if let Some((head, tail)) = title.split_once(marker) {
            if !is_variant(&normalize(tail)) {
                title = head;
            }
        }
    }
    let mut key = normalize(title);
    if key.is_empty() {
        return normalize(raw);
    }
    for tag in variants {
        key.push(' ');
        key.push_str(&tag);
    }
    key
}

fn is_variant(key: &str) -> bool {
    let padded = format!(" {key} ");
    [
        "slowed",
        "sped up",
        "speed up",
        "nightcore",
        "reverb",
        "remix",
        "live",
        "acoustic",
        "instrumental",
        "karaoke",
        "unplugged",
        "stripped",
        "chopped",
        "screwed",
        "demo",
        "cover",
        "extended",
        "edit",
        "mix",
    ]
    .iter()
    .any(|word| padded.contains(&format!(" {word} ")))
}

pub(crate) fn normalize(text: &str) -> String {
    let mut key = String::new();
    let mut space = false;
    for c in text.nfkd().flat_map(char::to_lowercase) {
        if is_combining_mark(c) || matches!(c, '\'' | '’') {
            continue;
        }
        if c.is_alphanumeric() {
            if space {
                key.push(' ');
            }
            match c {
                'ß' => key.push_str("ss"),
                'ø' => key.push('o'),
                'æ' => key.push_str("ae"),
                'œ' => key.push_str("oe"),
                _ => key.push(c),
            }
            space = false;
        } else {
            space = !key.is_empty();
        }
    }
    key
}

fn normalize_isrc(raw: &str) -> Option<String> {
    let code = raw.trim().replace('-', "").to_ascii_uppercase();
    let bytes = code.as_bytes();
    (bytes.len() == 12
        && bytes[..2].iter().all(u8::is_ascii_alphabetic)
        && bytes[2..5].iter().all(u8::is_ascii_alphanumeric)
        && bytes[5..].iter().all(u8::is_ascii_digit))
    .then_some(code)
}
