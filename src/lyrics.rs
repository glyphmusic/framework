//! Lyrics from catalogs, lyrics services and LRC text.
use crate::{async_trait, Framework, Hit, ProviderError};
use std::{sync::Arc, time::Duration};
use tokio::{task::JoinSet, time::timeout};

const LYRICS_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LyricLine {
    pub start: Duration,
    /// Empty during an instrumental break.
    pub text: String,
}

/// The rights to the text belong to its owners. Show `credit` if there is one.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Lyrics {
    /// ID of the service or catalog that supplied the text.
    pub provider: String,
    /// Attribution requested by the source.
    pub credit: Option<String>,
    /// Lines in playback order. Empty if only plain text is available.
    pub synced: Vec<LyricLine>,
    pub plain: Option<String>,
    pub instrumental: bool,
}

impl Lyrics {
    /// Parse LRC. Text without time stamps becomes plain lyrics.
    pub fn from_lrc(text: &str) -> Self {
        let mut synced = Vec::new();
        let mut offset = 0i64;
        for raw in text.lines() {
            let mut rest = raw.trim_start_matches('\u{feff}').trim();
            let mut starts = Vec::new();
            while let Some((tag, tail)) = rest.strip_prefix('[').and_then(|r| r.split_once(']')) {
                if let Some(start) = time_stamp(tag) {
                    starts.push(start);
                } else if starts.is_empty() {
                    if let Some(value) = tag.strip_prefix("offset:") {
                        offset = value.trim().parse().unwrap_or(0);
                    }
                } else {
                    break;
                }
                rest = tail.trim_start();
            }
            let line = without_word_stamps(rest);
            synced.extend(starts.into_iter().map(|start| (start, line.clone())));
        }
        if synced.is_empty() {
            return Self {
                plain: Some(text.trim().to_owned()).filter(|t| !t.is_empty()),
                ..Self::default()
            };
        }
        synced.sort_by_key(|(start, _)| *start);
        let synced = synced
            .into_iter()
            .map(|(start, text)| LyricLine {
                // A positive offset shows the lyrics sooner.
                start: Duration::from_millis(
                    start.saturating_add_signed(offset.checked_neg().unwrap_or(0)),
                ),
                text,
            })
            .collect();
        Self {
            synced,
            ..Self::default()
        }
    }

    /// Index of the line sung at this position. None before the first line
    /// and for plain lyrics.
    pub fn line_at(&self, position: Duration) -> Option<usize> {
        self.synced
            .partition_point(|line| line.start <= position)
            .checked_sub(1)
    }

    /// The whole text, from the plain or the synced version.
    pub fn text(&self) -> String {
        self.plain.clone().unwrap_or_else(|| {
            let lines: Vec<_> = self.synced.iter().map(|l| l.text.as_str()).collect();
            lines.join("\n")
        })
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.synced.is_empty() && self.plain.is_none() && !self.instrumental
    }
}

/// `mm:ss.xx` in milliseconds.
fn time_stamp(tag: &str) -> Option<u64> {
    let (minutes, seconds) = tag.trim().split_once(':')?;
    let minutes: u64 = minutes.parse().ok()?;
    let seconds: f64 = seconds.replace(':', ".").parse().ok()?;
    (0.0..60.0)
        .contains(&seconds)
        .then(|| minutes.checked_mul(60_000))?
        .map(|ms| ms.saturating_add((seconds * 1_000.0).round() as u64))
}

/// Enhanced LRC marks single words as `<mm:ss.xx>`.
fn without_word_stamps(line: &str) -> String {
    let mut text = String::new();
    let mut rest = line;
    while let Some(at) = rest.find('<') {
        text.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        match rest.split_once('>') {
            Some((tag, tail)) if time_stamp(tag).is_some() => rest = tail,
            _ => text.push('<'),
        }
    }
    text.push_str(rest);
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// A lyrics service that is not a music catalog. Catalogs implement
/// [`crate::Provider::lyrics`] instead.
#[async_trait]
pub trait LyricsProvider: Send + Sync {
    fn id(&self) -> &str;
    /// None means that the service answered and has no lyrics for this song.
    async fn lyrics(&self, hit: &Hit) -> Result<Option<Lyrics>, ProviderError>;
}

impl Framework {
    /// Services are preferred in the order in which they were registered.
    pub fn register_lyrics(&mut self, provider: impl LyricsProvider + 'static) {
        self.lyrics.push(Arc::new(provider));
    }

    /// Ask every lyrics service and the catalogs that have this song at the
    /// same time. The first synced text wins, then plain text by preference.
    pub async fn lyrics(&self, hit: &Hit) -> Result<Option<Lyrics>, ProviderError> {
        let mut jobs = JoinSet::new();
        let shared = Arc::new(hit.clone());
        for (rank, service) in self.lyrics.iter().cloned().enumerate() {
            let hit = shared.clone();
            jobs.spawn(async move {
                let found = timeout(LYRICS_TIMEOUT, service.lyrics(&hit)).await;
                (rank, service.id().to_owned(), found)
            });
        }
        for entry in &self.entries {
            for source in hit.sources.iter().filter(|s| s.provider == entry.id) {
                let (provider, id) = (entry.provider.clone(), source.track_id.clone());
                let rank = self.lyrics.len() + jobs.len();
                jobs.spawn(async move {
                    let found = timeout(LYRICS_TIMEOUT, provider.lyrics(&id)).await;
                    (rank, provider.id().to_owned(), found)
                });
            }
        }
        let mut best: Option<((bool, usize), Lyrics)> = None;
        let mut failure = None;
        while let Some(done) = jobs.join_next().await {
            let Ok((rank, id, found)) = done else {
                failure = Some(ProviderError::TaskFailed);
                continue;
            };
            match found.unwrap_or(Err(ProviderError::Timeout)) {
                Ok(Some(mut lyrics)) if !lyrics.is_empty() => {
                    if lyrics.provider.is_empty() {
                        lyrics.provider = id;
                    }
                    if !lyrics.synced.is_empty() {
                        return Ok(Some(lyrics));
                    }
                    let key = (lyrics.plain.is_none(), rank);
                    if best.as_ref().is_none_or(|(other, _)| key < *other) {
                        best = Some((key, lyrics));
                    }
                }
                Ok(_) => {}
                Err(error) => failure = Some(error),
            }
        }
        match (best, failure) {
            (Some((_, lyrics)), _) => Ok(Some(lyrics)),
            (None, Some(error)) => Err(error),
            (None, None) => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_repeated_offset_and_word_stamps_in_playback_order() {
        let lyrics = Lyrics::from_lrc(
            "\u{feff}[ar:Someone]\n[offset:+500]\n[00:20.00][00:05.5]Chorus\n\
             [00:10.00]<00:10.00> One <00:11.00> two <3\n[01:00.00]\nnot sung",
        );
        let lines: Vec<_> = lyrics
            .synced
            .iter()
            .map(|l| (l.start.as_millis(), l.text.as_str()))
            .collect();
        assert_eq!(
            lines,
            [
                (5_000, "Chorus"),
                (9_500, "One two <3"),
                (19_500, "Chorus"),
                (59_500, "")
            ]
        );
        assert_eq!(lyrics.line_at(Duration::from_millis(4_999)), None);
        assert_eq!(lyrics.line_at(Duration::from_millis(9_500)), Some(1));
        assert_eq!(lyrics.line_at(Duration::from_secs(900)), Some(3));
        let plain = Lyrics::from_lrc("First\n[Chorus]\nSecond");
        assert!(plain.synced.is_empty());
        assert_eq!(plain.text(), "First\n[Chorus]\nSecond");
    }
}
