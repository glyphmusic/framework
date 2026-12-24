use super::{json_response, ARCHIVE_LIMIT};
use crate::{ProviderError, Track};
use reqwest::{redirect::Policy, Client, Url};
use serde_json::Value;

const BY: &str = "https://creativecommons.org/licenses/by/4.0/";
const ARTIST: &str = "Kevin MacLeod";
// Original titles and ISRCs from incompetech.com. All four tracks are CC BY 4.0.
const TRACKS: &[(&str, &str)] = &[
    ("Monkeys Spinning Monkeys", "USUAN1400011"),
    ("Fluffing a Duck", "USUAN1100768"),
    ("Sneaky Snitch", "USUAN1100772"),
    ("Carefree", "USUAN1400037"),
];

pub(super) fn artist_results(query: &str) -> Vec<(Track, Url)> {
    let query = query.to_lowercase();
    TRACKS
        .iter()
        .filter_map(|&(title, isrc)| {
            let terms = format!("{title} {ARTIST} {isrc}").to_lowercase();
            if !query.split_whitespace().all(|word| terms.contains(word)) {
                return None;
            }
            let url = Url::parse(&format!(
                "https://incompetech.com/music/royalty-free/mp3-royaltyfree/{title}.mp3"
            ))
            .ok()?;
            Some((
                Track {
                    id: isrc.into(),
                    title: title.into(),
                    artist: ARTIST.into(),
                    duration_ms: (isrc == "USUAN1400011").then_some(125_074),
                    isrc: Some(isrc.into()),
                    ..Track::default()
                },
                url,
            ))
        })
        .collect()
}

fn archive_host(url: &Url) -> bool {
    url.scheme() == "https"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url
            .host_str()
            .is_some_and(|host| host == "archive.org" || host.ends_with(".archive.org"))
}

pub(super) fn archive_redirects() -> Policy {
    Policy::custom(|attempt| {
        if attempt.previous().len() <= 4
            && archive_host(attempt.url())
            && attempt.url().path().contains("/items/")
        {
            attempt.follow()
        } else {
            attempt.stop()
        }
    })
}

pub(super) async fn archive_results(
    client: &Client,
    query: &str,
    number: usize,
) -> Result<Vec<(Track, Url)>, ProviderError> {
    let phrase = query.replace(['"', '\\'], " ");
    let query = format!("title:(\"{phrase}\") AND mediatype:audio AND licenseurl:\"{BY}\"");
    let request = client
        .get("https://archive.org/advancedsearch.php")
        .query(&[
            ("q", query.as_str()),
            ("fl[]", "identifier,title,creator,licenseurl"),
            ("rows", "10"),
            ("page", &number.to_string()),
            ("output", "json"),
        ]);
    let doc = json_response(ARCHIVE_LIMIT.send(request).await?).await?;
    let rows = doc["response"]["docs"]
        .as_array()
        .ok_or(ProviderError::Unavailable)?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let id = row["identifier"].as_str()?;
            if row["licenseurl"] != BY
                || id.is_empty()
                || id.starts_with('.')
                || !id
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"-_.".contains(&c))
            {
                return None;
            }
            let url = Url::parse(&format!("https://archive.org/metadata/{id}")).ok()?;
            Some((
                Track {
                    id: id.into(),
                    artist: row["creator"].as_str()?.into(),
                    title: row["title"].as_str()?.into(),
                    cover_url: Some(format!("https://archive.org/services/img/{id}")),
                    ..Track::default()
                },
                url,
            ))
        })
        .collect())
}

fn original(doc: &Value) -> Option<&str> {
    let item = &doc["metadata"];
    if item["licenseurl"] != BY
        || item.get("access-restricted-item").is_some()
        || doc.get("is_dark").is_some_and(|v| v != false)
    {
        return None;
    }
    let mut originals = doc["files"].as_array()?.iter().filter(|file| {
        file["source"] == "original"
            && file.get("private").is_none()
            && file["name"]
                .as_str()
                .is_some_and(|n| n.to_ascii_lowercase().ends_with(".mp3"))
    });
    let name = originals.next()?["name"].as_str()?;
    // Never guess a song inside a multi-track item.
    if originals.next().is_some() || name.contains(['/', '\\']) {
        return None;
    }
    Some(name)
}

pub(super) async fn archive_file(client: &Client, metadata: Url) -> Result<Url, ProviderError> {
    let doc = json_response(ARCHIVE_LIMIT.send(client.get(metadata.clone())).await?).await?;
    let name = original(&doc).ok_or(ProviderError::Unavailable)?;
    let id = metadata
        .path()
        .strip_prefix("/metadata/")
        .ok_or(ProviderError::Unavailable)?;
    if doc["metadata"]["identifier"] != id {
        return Err(ProviderError::Unavailable);
    }
    let mut url = Url::parse("https://archive.org/download").unwrap();
    url.path_segments_mut().unwrap().push(id).push(name);
    Ok(url)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn refuses_ambiguous_or_restricted_archive_item_and_offsite_redirects() {
        let mut doc =
            json!({"metadata":{"licenseurl":BY},"files":[{"name":"song.mp3","source":"original"}]});
        assert_eq!(original(&doc), Some("song.mp3"));
        doc["metadata"]["access-restricted-item"] = json!("true");
        assert!(original(&doc).is_none());
        doc["metadata"] = json!({"licenseurl":BY});
        doc["files"]
            .as_array_mut()
            .unwrap()
            .push(json!({"name":"other.mp3","source":"original"}));
        assert!(original(&doc).is_none());
        assert!(!archive_host(
            &Url::parse("https://archive.org.example.com/items/song.mp3").unwrap()
        ));
    }
}
