//! Optional Discord Rich Presence for the selected, playing session.
//!
//! The media worker hands each snapshot to [`Presence::observe`], which only
//! compares and stores a few strings. A single worker thread, started the first
//! time the feature is enabled, talks to the local Discord client and looks up
//! covers. It sleeps on a condition variable between changes: there is no
//! polling, and no connection is made while nothing is playing.
mod cover;
mod ipc;

use crate::media::{PlaybackState, Snapshot};
use serde_json::{Map, Value, json};
use std::{
    io,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    thread::{self, JoinHandle},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// The "Media" application in the Discord Developer Portal. Public, not a secret.
const APPLICATION_ID: &str = "1580559585851211950";
const PIPE_PREFIX: &str = r"\\.\pipe\discord-ipc-";
/// Let players finish publishing a track's metadata, and collapse rapid skips.
const SETTLE: Duration = Duration::from_secs(1);
/// Discord accepts five activity updates per 20 seconds.
const SPACING: Duration = Duration::from_secs(4);
/// How often to look for Discord while something is playing and it is closed.
const RETRY: Duration = Duration::from_secs(20);
/// Progress drifts slightly between snapshots; only resend for real seeks.
const SEEK_TOLERANCE_MS: i64 = 2_000;

/// Player icons uploaded to the application's Rich Presence art assets.
/// Everything mapped to "spotify" counts as Spotify for `skip_spotify`.
const ICONS: &[(&str, &str)] = &[
    ("spotify", "spotify"),
    ("spotifast", "spotify"),
    ("foobar2000", "foobar2000"),
    ("zen", "zen"),
    ("zenbrowser", "zen"),
    ("helium", "helium"),
    ("chrome", "chrome"),
    ("firefox", "firefox"),
    ("tidal", "tidal"),
];

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Options {
    pub enabled: bool,
    pub skip_spotify: bool,
    pub covers: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Playing {
    app_id: String,
    player: String,
    title: String,
    artist: String,
    album: String,
    /// Unix milliseconds at which the track started and will end.
    times: Option<(i64, i64)>,
}

impl Playing {
    fn from_snapshot(snapshot: &Snapshot, now_ms: i64) -> Option<Self> {
        if snapshot.state != PlaybackState::Playing || snapshot.track.title.trim().is_empty() {
            return None;
        }
        let session = snapshot
            .sessions
            .iter()
            .find(|s| Some(s.id) == snapshot.selected)?;
        let times = snapshot.timeline.as_ref().map(|timeline| {
            let start = now_ms - timeline.current_position().as_millis() as i64;
            (start, start + timeline.duration.as_millis() as i64)
        });
        Some(Self {
            app_id: session.app_id.clone(),
            player: session.display_name.clone(),
            title: snapshot.track.title.trim().into(),
            artist: snapshot.track.artist.trim().into(),
            album: snapshot.track.album.trim().into(),
            times,
        })
    }

    /// Equal apart from the drift of extrapolated progress.
    fn same(&self, other: &Self) -> bool {
        let times = match (self.times, other.times) {
            (Some((a, a_end)), Some((b, b_end))) => {
                (a - b).abs() <= SEEK_TOLERANCE_MS && (a_end - a - (b_end - b)).abs() <= 1_000
            }
            (a, b) => a.is_none() && b.is_none(),
        };
        times
            && self.title == other.title
            && self.artist == other.artist
            && self.album == other.album
            && self.app_id == other.app_id
            && self.player == other.player
    }

    fn icon(&self) -> Option<&'static str> {
        icon(&self.app_id, &self.player)
    }
}

fn icon(app_id: &str, player: &str) -> Option<&'static str> {
    let text = format!("{app_id} {player}").to_ascii_lowercase();
    let tokens: Vec<_> = text
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .collect();
    ICONS
        .iter()
        .find(|(token, _)| tokens.contains(token))
        .map(|&(_, key)| key)
}

fn same_target(a: &Option<Playing>, b: &Option<Playing>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.same(b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// Discord requires 2–128 characters in each text field.
fn text(value: &str) -> String {
    let mut chars = value.trim().chars();
    let mut result: String = chars.by_ref().take(128).collect();
    if chars.next().is_some() {
        result = result.chars().take(127).chain(Some('…')).collect();
    }
    while result.chars().count() < 2 {
        result.push('\u{200B}');
    }
    result
}

fn activity(playing: &Playing, cover: Option<&str>) -> Value {
    let state = if playing.artist.is_empty() {
        format!("on {}", playing.player)
    } else {
        format!("{} • on {}", playing.artist, playing.player)
    };
    let mut activity = json!({
        "type": 2, // Listening
        "details": text(&playing.title),
        "state": text(&state),
    });
    if let Some((start, end)) = playing.times {
        activity["timestamps"] = json!({ "start": start, "end": end });
    }
    let mut assets = Map::new();
    match (cover, playing.icon()) {
        (Some(url), icon) => {
            assets.insert("large_image".into(), url.into());
            let album = if playing.album.is_empty() {
                &playing.title
            } else {
                &playing.album
            };
            assets.insert("large_text".into(), text(album).into());
            if let Some(icon) = icon {
                assets.insert("small_image".into(), icon.into());
                assets.insert("small_text".into(), text(&playing.player).into());
            }
        }
        (None, Some(icon)) => {
            assets.insert("large_image".into(), icon.into());
            assets.insert("large_text".into(), text(&playing.player).into());
        }
        (None, None) => {}
    }
    if !assets.is_empty() {
        activity["assets"] = assets.into();
    }
    activity
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

struct State {
    options: Options,
    playing: Option<Playing>,
    changed: Instant,
    shutdown: bool,
}

impl State {
    /// What Discord should show: nothing for skipped players.
    fn target(&self) -> Option<Playing> {
        self.playing
            .clone()
            .filter(|p| !(self.options.skip_spotify && p.icon() == Some("spotify")))
    }
}

struct Shared {
    state: Mutex<State>,
    wake: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }
}

pub(crate) struct Presence {
    shared: Arc<Shared>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Presence {
    pub fn new() -> Self {
        Self {
            shared: Arc::new(Shared {
                state: Mutex::new(State {
                    options: Options::default(),
                    playing: None,
                    changed: Instant::now(),
                    shutdown: false,
                }),
                wake: Condvar::new(),
            }),
            worker: Mutex::new(None),
        }
    }

    /// The worker starts the first time the presence is enabled and then stays
    /// parked while disabled, so turning it off never waits on the network.
    pub fn set_options(&self, options: Options) -> io::Result<()> {
        let mut worker = self.worker.lock().unwrap_or_else(|p| p.into_inner());
        if options.enabled && worker.is_none() {
            let shared = self.shared.clone();
            *worker = Some(
                thread::Builder::new()
                    .name("discord".into())
                    .spawn(move || run(&shared))?,
            );
        }
        let mut state = self.shared.lock();
        if state.options != options {
            state.options = options;
            state.changed = Instant::now();
            self.shared.wake.notify_one();
        }
        Ok(())
    }

    /// Called on the media worker for every snapshot; cheap when nothing changed.
    pub fn observe(&self, snapshot: &Snapshot) {
        let playing = Playing::from_snapshot(snapshot, unix_ms());
        let mut state = self.shared.lock();
        if !same_target(&state.playing, &playing) {
            state.playing = playing;
            state.changed = Instant::now();
            self.shared.wake.notify_one();
        }
    }

    /// Closing the pipe clears the presence in Discord.
    pub fn shutdown(&self) {
        self.shared.lock().shutdown = true;
        self.shared.wake.notify_one();
        if let Some(worker) = self.worker.lock().unwrap_or_else(|p| p.into_inner()).take() {
            let _ = worker.join();
        }
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(shared: &Shared) {
    let mut link: Option<ipc::Connection> = None;
    // What Discord currently shows, with the cover setting it was built with.
    // `None` until the first update on a connection.
    let mut shown: Option<(Option<Playing>, bool)> = None;
    let mut last_send: Option<Instant> = None;
    let mut retry_at: Option<Instant> = None;
    let mut covers = cover::Covers::new();
    loop {
        let (options, target) = {
            let mut state = shared.lock();
            loop {
                if state.shutdown {
                    return;
                }
                let now = Instant::now();
                if !state.options.enabled {
                    if link.is_some() {
                        break;
                    }
                    shown = None;
                    state = shared.wake.wait(state).unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                let target = state.target();
                let up_to_date = match &shown {
                    Some((playing, covers)) => {
                        same_target(playing, &target) && *covers == state.options.covers
                    }
                    // Nothing to clear on a fresh or missing connection.
                    None => target.is_none(),
                };
                if up_to_date {
                    state = shared.wake.wait(state).unwrap_or_else(|p| p.into_inner());
                    continue;
                }
                let due = [
                    Some(state.changed + SETTLE),
                    last_send.map(|t| t + SPACING),
                    retry_at,
                ]
                .into_iter()
                .flatten()
                .max()
                .unwrap_or(now);
                if now >= due {
                    break;
                }
                state = shared
                    .wake
                    .wait_timeout(state, due - now)
                    .unwrap_or_else(|p| p.into_inner())
                    .0;
            }
            (state.options, state.target())
        };
        if !options.enabled {
            // Disconnecting clears the presence immediately.
            link = None;
            shown = None;
            continue;
        }
        retry_at = None;
        if link.is_none() {
            match ipc::Connection::open(PIPE_PREFIX, APPLICATION_ID) {
                Ok(connection) => link = Some(connection),
                Err(_) => {
                    // Discord is closed or not ready. Look again later.
                    retry_at = Some(Instant::now() + RETRY);
                    continue;
                }
            }
        }
        let activity = target.as_ref().map(|playing| {
            let cover = options
                .covers
                .then(|| covers.find(&playing.artist, &playing.album, &playing.title))
                .flatten();
            activity(playing, cover.as_deref())
        });
        // A lookup can take a few seconds; skip the update if the track moved on.
        {
            let state = shared.lock();
            if state.shutdown || state.options != options || !same_target(&state.target(), &target)
            {
                continue;
            }
        }
        let Some(connection) = link.as_mut() else {
            continue;
        };
        last_send = Some(Instant::now());
        match connection.set_activity(activity) {
            Ok(()) => shown = Some((target, options.covers)),
            Err(ipc::Failure::Rejected(message)) => {
                // Retrying the same activity would be rejected again.
                eprintln!("Discord rejected the presence: {message}");
                shown = Some((target, options.covers));
            }
            Err(ipc::Failure::Disconnected(error)) => {
                // Discord restarted or quit; reconnect on the next pass.
                eprintln!("Discord connection lost: {error}");
                link = None;
                shown = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media::{SessionInfo, Timeline, Track};

    fn snapshot(app_id: &str, name: &str, state: PlaybackState) -> Snapshot {
        Snapshot {
            sessions: vec![SessionInfo {
                id: 7,
                app_id: app_id.into(),
                display_name: name.into(),
                state,
            }],
            selected: Some(7),
            state,
            track: Track {
                title: " Song ".into(),
                artist: "Artist".into(),
                album: "Album".into(),
                artwork: None,
            },
            timeline: Timeline::from_ticks(
                0,
                1_800_000_000,
                300_000_000,
                1.0,
                false,
                Duration::ZERO,
            ),
            ..Snapshot::default()
        }
    }

    #[test]
    fn follows_the_selected_playing_session_with_timestamps() {
        let playing = Playing::from_snapshot(
            &snapshot("Spotify.exe", "Spotify", PlaybackState::Playing),
            100_000,
        )
        .expect("playing");
        assert_eq!(playing.title, "Song");
        assert_eq!(playing.times, Some((70_000, 250_000)));
        for state in [PlaybackState::Paused, PlaybackState::Stopped] {
            assert!(Playing::from_snapshot(&snapshot("x", "X", state), 0).is_none());
        }
        let mut unselected = snapshot("x", "X", PlaybackState::Playing);
        unselected.selected = None;
        assert!(Playing::from_snapshot(&unselected, 0).is_none());
    }

    #[test]
    fn ignores_progress_drift_but_not_seeks_or_new_tracks() {
        let base = Playing::from_snapshot(&snapshot("x", "X", PlaybackState::Playing), 0).unwrap();
        let shifted = |ms| Playing {
            times: base.times.map(|(s, e)| (s + ms, e + ms)),
            ..base.clone()
        };
        assert!(base.same(&shifted(1_500)));
        assert!(!base.same(&shifted(10_000)));
        assert!(!base.same(&Playing {
            title: "Other".into(),
            ..base.clone()
        }));
        assert!(!base.same(&Playing {
            times: None,
            ..base.clone()
        }));
    }

    #[test]
    fn maps_players_to_uploaded_icons() {
        for (app_id, name, expected) in [
            ("Spotify.exe", "Spotify", Some("spotify")),
            (
                "SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify",
                "Spotify",
                Some("spotify"),
            ),
            ("spotifast.exe", "Spotifast", Some("spotify")),
            ("foobar2000.exe", "foobar2000", Some("foobar2000")),
            ("F0DC299D809B9700", "Zen Browser", Some("zen")),
            ("zen.exe", "Zen Browser", Some("zen")),
            ("Helium", "Helium", Some("helium")),
            ("Chrome", "Chrome", Some("chrome")),
            ("Chrome._crx_abc", "YouTube", Some("chrome")),
            ("TIDAL.exe", "TIDAL", Some("tidal")),
            ("308046B0AF4A39CB", "Firefox", Some("firefox")),
            ("firefox.exe", "Firefox", Some("firefox")),
            ("vlc.exe", "VLC media player", None),
            ("notspotify.exe", "notspotify", None),
        ] {
            assert_eq!(icon(app_id, name), expected, "{app_id}");
        }
    }

    #[test]
    fn builds_a_listening_activity_with_cover_and_player_icon() {
        let playing = Playing::from_snapshot(
            &snapshot("zen.exe", "Zen Browser", PlaybackState::Playing),
            100_000,
        )
        .unwrap();
        let value = activity(&playing, Some("https://cover/512x512bb.jpg"));
        assert_eq!(
            value,
            json!({
                "type": 2,
                "details": "Song",
                "state": "Artist • on Zen Browser",
                "timestamps": { "start": 70_000, "end": 250_000 },
                "assets": {
                    "large_image": "https://cover/512x512bb.jpg",
                    "large_text": "Album",
                    "small_image": "zen",
                    "small_text": "Zen Browser",
                },
            })
        );
        let value = activity(&playing, None);
        assert_eq!(
            value["assets"],
            json!({ "large_image": "zen", "large_text": "Zen Browser" })
        );
        let unknown = Playing {
            app_id: "player.exe".into(),
            player: "Player".into(),
            artist: String::new(),
            times: None,
            ..playing
        };
        let value = activity(&unknown, None);
        assert_eq!(value["state"], "on Player");
        assert!(value.get("assets").is_none() && value.get("timestamps").is_none());
    }

    #[test]
    fn text_fields_fit_discord_limits() {
        assert_eq!(text("A").chars().count(), 2);
        let long = text(&"x".repeat(300));
        assert_eq!(long.chars().count(), 128);
        assert!(long.ends_with('…'));
        assert_eq!(text(&"é".repeat(128)), "é".repeat(128));
    }

    #[test]
    fn skips_spotify_only_when_asked() {
        let mut state = State {
            options: Options {
                enabled: true,
                skip_spotify: true,
                covers: false,
            },
            playing: Playing::from_snapshot(
                &snapshot("Spotify.exe", "Spotify", PlaybackState::Playing),
                0,
            ),
            changed: Instant::now(),
            shutdown: false,
        };
        assert!(state.target().is_none());
        state.playing = Playing::from_snapshot(
            &snapshot("spotifast.exe", "Spotifast", PlaybackState::Playing),
            0,
        );
        assert!(state.target().is_none());
        state.options.skip_spotify = false;
        assert!(state.target().is_some());
    }

    #[test]
    #[ignore = "Needs the Discord desktop app; connects without changing the status"]
    fn live_handshake() {
        ipc::Connection::open(PIPE_PREFIX, APPLICATION_ID)
            .expect("Discord accepts the application");
    }

    #[test]
    fn disabled_presence_starts_no_thread_and_shuts_down_cleanly() {
        // Nothing plays, so the worker never looks for Discord.
        let presence = Presence::new();
        presence.set_options(Options::default()).unwrap();
        assert!(presence.worker.lock().unwrap().is_none());
        presence
            .set_options(Options {
                enabled: true,
                ..Options::default()
            })
            .unwrap();
        assert!(presence.worker.lock().unwrap().is_some());
        presence.set_options(Options::default()).unwrap();
        presence.shutdown();
        assert!(presence.worker.lock().unwrap().is_none());
    }
}
