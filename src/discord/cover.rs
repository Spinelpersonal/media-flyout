//! Public album cover URLs for the presence. Discord shows images only from a
//! URL or an uploaded asset, so the local SMTC thumbnail cannot be sent.
use serde::Deserialize;
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};
use url::Url;

const CACHE: usize = 64;
const MAX_URL: usize = 256;

#[derive(Default, Deserialize)]
#[serde(default, rename_all = "camelCase")]
struct Item {
    artist_name: String,
    collection_name: String,
    track_name: String,
    artwork_url100: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Response {
    results: Vec<Item>,
}

pub(super) struct Covers {
    agent: ureq::Agent,
    base: Url,
    cache: VecDeque<(String, Option<String>)>,
    paused_until: Option<Instant>,
}

impl Covers {
    pub fn new() -> Self {
        let config = ureq::Agent::config_builder()
            .user_agent(concat!(
                "MediaFlyout v",
                env!("CARGO_PKG_VERSION"),
                " (",
                env!("CARGO_PKG_REPOSITORY"),
                ")"
            ))
            .timeout_global(Some(Duration::from_secs(5)))
            .http_status_as_error(false)
            .max_redirects(0)
            .build();
        Self {
            agent: config.into(),
            base: Url::parse("https://itunes.apple.com/search").expect("iTunes URL"),
            cache: VecDeque::new(),
            paused_until: None,
        }
    }

    /// At most two requests per new track; answers, including "no cover", are cached.
    pub fn find(&mut self, artist: &str, album: &str, title: &str) -> Option<String> {
        if artist.trim().is_empty() || (album.trim().is_empty() && title.trim().is_empty()) {
            return None;
        }
        let key = format!("{}\n{}\n{}", normalize(artist), normalize(album), {
            // Tracks on one album share a cover.
            if album.trim().is_empty() {
                normalize(title)
            } else {
                String::new()
            }
        });
        if let Some((_, url)) = self.cache.iter().find(|(k, _)| *k == key) {
            return url.clone();
        }
        if self.paused_until.is_some_and(|t| Instant::now() < t) {
            return None;
        }
        let mut found = None;
        if !album.trim().is_empty() {
            let results = self.search("album", &format!("{artist} {album}"))?;
            found = pick_album(&results, artist, album);
        }
        if found.is_none() && !title.trim().is_empty() {
            let results = self.search("song", &format!("{artist} {title}"))?;
            found = pick_song(&results, artist, album, title);
        }
        if self.cache.len() == CACHE {
            self.cache.pop_front();
        }
        self.cache.push_back((key, found.clone()));
        found
    }

    /// `None` means the lookup failed and should not be cached.
    fn search(&mut self, entity: &str, term: &str) -> Option<Vec<Item>> {
        let mut url = self.base.clone();
        url.query_pairs_mut()
            .append_pair("term", term)
            .append_pair("media", "music")
            .append_pair("entity", entity)
            .append_pair("limit", "10");
        let mut response = self.agent.get(url.as_str()).call().ok()?;
        match response.status().as_u16() {
            200 => {}
            403 | 429 | 503 => {
                self.paused_until = Some(Instant::now() + Duration::from_secs(120));
                return None;
            }
            _ => return None,
        }
        let bytes = response
            .body_mut()
            .with_config()
            .limit(1024 * 1024)
            .read_to_vec()
            .ok()?;
        // iTunes labels its JSON as text/javascript, so parse rather than trust the type.
        serde_json::from_slice::<Response>(&bytes)
            .ok()
            .map(|r| r.results)
    }
}

fn pick_album(results: &[Item], artist: &str, album: &str) -> Option<String> {
    results
        .iter()
        .find(|r| same_artist(artist, &r.artist_name) && same(album, &r.collection_name))
        .and_then(|r| large(&r.artwork_url100))
}

fn pick_song(results: &[Item], artist: &str, album: &str, title: &str) -> Option<String> {
    let matches = || {
        results
            .iter()
            .filter(|r| same_artist(artist, &r.artist_name) && same(title, &r.track_name))
    };
    matches()
        .find(|r| same(album, &r.collection_name))
        .or_else(|| matches().next())
        .and_then(|r| large(&r.artwork_url100))
}

/// iTunes serves any square size from the same path; ask for 512 px.
fn large(url: &str) -> Option<String> {
    let url = url.replace("/100x100bb.", "/512x512bb.");
    (url.starts_with("https://") && url.len() <= MAX_URL).then_some(url)
}

/// Compare names without case, punctuation, "(Deluxe Edition)" or " - Remastered".
fn normalize(name: &str) -> String {
    let mut depth = 0usize;
    let mut kept = String::new();
    for c in name.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' | ']' => depth = depth.saturating_sub(1),
            _ if depth == 0 => kept.push(c),
            _ => {}
        }
    }
    let kept = kept.split(" - ").next().unwrap_or_default();
    kept.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

fn same(wanted: &str, found: &str) -> bool {
    let wanted = normalize(wanted);
    !wanted.is_empty() && wanted == normalize(found)
}

/// Players often list every artist ("A, B & C") where iTunes may list only the
/// first, or the reverse. Match whole names or the leading artist of each.
fn same_artist(wanted: &str, found: &str) -> bool {
    fn primary(name: &str) -> String {
        let name = name.split([',', '&', ';', '/']).next().unwrap_or_default();
        let lower = name.to_lowercase();
        let end = [" feat", " ft.", " x "]
            .iter()
            .filter_map(|s| lower.find(s))
            .min()
            .unwrap_or(lower.len());
        normalize(&lower[..end])
    }
    let primary_wanted = primary(wanted);
    !primary_wanted.is_empty()
        && (normalize(wanted) == normalize(found) || primary_wanted == primary(found))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn results(json: &str) -> Vec<Item> {
        serde_json::from_str::<Response>(json).unwrap().results
    }

    const ALBUMS: &str = r#"{"resultCount":3,"results":[
        {"artistName":"Someone Else","collectionName":"Discovery","artworkUrl100":"https://is1.mzstatic.com/x/100x100bb.jpg"},
        {"artistName":"Daft Punk","collectionName":"Discovery (Remastered)","artworkUrl100":"https://is1.mzstatic.com/a/100x100bb.jpg"},
        {"artistName":"Daft Punk","collectionName":"Discovery","artworkUrl100":"https://is1.mzstatic.com/b/100x100bb.jpg"}
    ]}"#;

    #[test]
    fn picks_the_matching_artist_and_album_at_512_px() {
        assert_eq!(
            pick_album(&results(ALBUMS), "Daft Punk", "Discovery").as_deref(),
            Some("https://is1.mzstatic.com/a/512x512bb.jpg")
        );
        assert_eq!(pick_album(&results(ALBUMS), "Daft Punk", "Homework"), None);
        assert_eq!(pick_album(&results(ALBUMS), "Justice", "Discovery"), None);
    }

    #[test]
    fn songs_prefer_the_playing_album_and_accept_collaborations() {
        let songs = results(
            r#"{"results":[
            {"artistName":"A","collectionName":"Hits","trackName":"Song","artworkUrl100":"https://x/1/100x100bb.jpg"},
            {"artistName":"A & B","collectionName":"Album","trackName":"Song - Remastered","artworkUrl100":"https://x/2/100x100bb.jpg"}
        ]}"#,
        );
        assert_eq!(
            pick_song(&songs, "A, B", "Album", "Song").as_deref(),
            Some("https://x/2/512x512bb.jpg")
        );
        assert_eq!(
            pick_song(&songs, "A feat. C", "", "Song").as_deref(),
            Some("https://x/1/512x512bb.jpg")
        );
        assert_eq!(pick_song(&songs, "Z", "", "Song"), None);
        assert!(!same_artist("A", "ABBA"));
        assert!(same_artist("Daft Punk x Pharrell", "Daft Punk"));
        assert_eq!(pick_song(&songs, "", "", "Song"), None);
    }

    #[test]
    fn rejects_insecure_or_oversized_urls() {
        assert_eq!(large("http://x/100x100bb.jpg"), None);
        assert_eq!(large(&format!("https://{}", "x".repeat(300))), None);
    }

    #[test]
    fn skips_lookups_without_enough_to_match() {
        let mut covers = Covers::new();
        // Would otherwise reach the network.
        covers.base = Url::parse("http://127.0.0.1:9/").unwrap();
        assert_eq!(covers.find("", "Album", "Song"), None);
        assert_eq!(covers.find("Artist", "", " "), None);
        assert!(covers.cache.is_empty());
    }

    #[test]
    #[ignore = "Queries the public iTunes Search API"]
    fn live_lookup() {
        let url = Covers::new()
            .find("Daft Punk", "Discovery", "One More Time")
            .expect("cover");
        assert!(
            url.starts_with("https://") && url.contains("512x512"),
            "{url}"
        );
    }
}
