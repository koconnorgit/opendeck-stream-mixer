//! Per-tab ground truth from a browser extension, when one is connected.
//!
//! MPRIS describes only a browser's ACTIVE media session, so identities for
//! background tabs are inferred (see `reconcile`). OpenDeck Link
//! (github.com/koconnorgit/opendeck-link), a Firefox extension that serves as
//! a browser control point for OpenDeck plugins, sees every tab, and reports
//! the moment a tab starts producing sound. That event lands within ~10ms of the tab's sink-input being created
//! (spike 2026-12-04: 18 of 18 stream starts, including two tabs on the same
//! channel unmuted 50ms apart), so a stream can be tied to its tab by timing,
//! and its identity read straight off the tab's address.
//!
//! This module follows the extension's sockets, one per Firefox process
//! (`$XDG_RUNTIME_DIR/opendeck-link/firefox-<pid>.sock`), and hands
//! the reconciler a `TabBindings` map each refresh. With no extension
//! connected the map is empty and nothing changes; a browser without the
//! extension, or a bridge that drops, falls back to the MPRIS path by itself.
//!
//! Firefox only reports a tab as silent 3 seconds after its stream stops, so
//! a tab muted and unmuted faster than that never "becomes audible" again.
//! Two things cover it: un-muting a tab with Firefox's own tab mute counts as
//! a start, and a lone new stream is given to the lone audible tab that has
//! no stream (`pair_last_resort`).
//!
//! Only YouTube, Twitch and Kick tabs are bound: those are the identities
//! with deterministic art. Everything else stays on the session-table path.

use crate::audio::audio_system::AppInfo;
use crate::media_session::{identity_from_url, MediaIdentity};
use crate::reconcile::sessions::twitch_login_from_media_name;
use crate::reconcile::{TabBinding, TabBindings};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, SystemTime};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

/// How long a "tab became audible" event, and a newly seen stream, stay
/// eligible to be paired with each other. The two arrive milliseconds apart;
/// the slack covers the refresh debounce and a slow refresh.
const PAIR_WINDOW: Duration = Duration::from_secs(3);
/// How far after a stream was first seen its tab's event may be stamped.
/// The event normally PRECEDES the stream; this allows for clock jitter only.
const EVENT_AFTER_STREAM: Duration = Duration::from_millis(250);
/// The OpenDeck Link protocol this module speaks. A link reporting another
/// number is left alone rather than half-understood.
const PROTOCOL: u64 = 1;
/// How often to look for bridge sockets of newly started browsers.
const SCAN_EVERY: Duration = Duration::from_secs(3);

#[derive(Debug, Clone, PartialEq)]
struct Tab {
    url: String,
    title: String,
    audible: bool,
}

/// A tab that just started producing sound, waiting for its stream.
#[derive(Debug, Clone, PartialEq)]
struct Audible {
    tab: i64,
    at: SystemTime,
}

/// What we know about one Firefox process through its bridge.
#[derive(Debug, Default)]
struct Browser {
    tabs: HashMap<i64, Tab>,
    pending: Vec<Audible>,
    /// Sink-input uid → the tab it belongs to.
    bound: HashMap<u32, i64>,
    /// When each of this browser's live streams was first seen by a refresh.
    first_seen: HashMap<u32, SystemTime>,
    /// Set when the tab list has just been read: streams that already exist
    /// have no audible event to pair with, so they are matched once by title.
    needs_seed: bool,
}

/// Browser PID → bridge state. A PID is present only while its bridge is connected.
static BROWSERS: LazyLock<Mutex<HashMap<u32, Browser>>> = LazyLock::new(Default::default);

// ---------------------------------------------------------------------------
// Pairing (pure)
// ---------------------------------------------------------------------------

/// Pair streams with tabs by exact, unambiguous title: a stream is paired
/// only when its name equals exactly one candidate tab's title and no other
/// stream shares that name.
fn pair_by_title(streams: &[(u32, &str)], tabs: &[(i64, &str)]) -> Vec<(u32, i64)> {
    streams
        .iter()
        .filter(|(_, name)| streams.iter().filter(|(_, n)| n == name).count() == 1)
        .filter_map(|(uid, name)| {
            let mut hits = tabs.iter().filter(|(_, title)| title == name);
            match (hits.next(), hits.next()) {
                (Some((tab, _)), None) => Some((*uid, *tab)),
                _ => None,
            }
        })
        .collect()
}

/// Pair newly seen streams with tabs that just became audible.
///
/// `streams` are (uid, first seen, name) in uid order, which is creation
/// order; `events` are in the order the browser reported them. When there is
/// one event per stream and each event is plausibly timed for its stream, the
/// k-th stream belongs to the k-th event: timing is the evidence, and it
/// holds even when the names are identical or wrong (a new sink-input can be
/// named after another tab). Otherwise only unambiguous title matches among
/// the just-audible tabs are taken, and the rest is left for the session
/// table to work out.
fn pair_new(
    streams: &[(u32, SystemTime, &str)],
    events: &[(Audible, &str)],
) -> Vec<(u32, i64)> {
    let plausible = |seen: SystemTime, at: SystemTime| match seen.duration_since(at) {
        Ok(before) => before < PAIR_WINDOW,
        Err(e) => e.duration() < EVENT_AFTER_STREAM,
    };
    if !streams.is_empty()
        && streams.len() == events.len()
        && streams.iter().zip(events).all(|((_, seen, _), (ev, _))| plausible(*seen, ev.at))
    {
        return streams.iter().zip(events).map(|((uid, _, _), (ev, _))| (*uid, ev.tab)).collect();
    }
    let named: Vec<(u32, &str)> = streams.iter().map(|(uid, _, name)| (*uid, *name)).collect();
    let titled: Vec<(i64, &str)> = events.iter().map(|(ev, title)| (ev.tab, *title)).collect();
    pair_by_title(&named, &titled)
}

/// When no tab has announced itself: a single new stream, and a single tab
/// the browser calls audible that has no stream of its own, can only belong
/// to each other. This is the tab whose stream was destroyed and recreated
/// faster than Firefox reports silence (an in-page mute toggled within 3s).
/// With more than one of either, nothing is decided. `unbound_streams` is
/// every stream of the browser without a tab, new or old: an old one may be
/// the audible tab's real stream, which makes the new one a stranger.
fn pair_last_resort(
    new_streams: &[u32],
    unbound_streams: usize,
    streamless_audible_tabs: &[i64],
) -> Vec<(u32, i64)> {
    match (new_streams, unbound_streams, streamless_audible_tabs) {
        ([uid], 1, [tab]) => vec![(*uid, *tab)],
        _ => Vec::new(),
    }
}

/// The identity and display name a bound tab gives its stream, or `None`
/// when the tab is not on a page with a deterministic identity.
fn binding_for(tab: &Tab) -> Option<TabBinding> {
    let title = tab.title.trim();
    let (key, name) = match identity_from_url(&tab.url, title)? {
        identity @ MediaIdentity::Twitch { .. } => {
            let MediaIdentity::Twitch { login } = &identity else { unreachable!() };
            // The tab title is "<Channel> - Twitch" once the page has settled.
            let name = if twitch_login_from_media_name(title).as_deref() == Some(login.as_str()) {
                title.to_string()
            } else {
                format!("{login} - Twitch")
            };
            (identity.key(), name)
        }
        identity @ MediaIdentity::Kick { .. } => {
            let MediaIdentity::Kick { slug } = &identity else { unreachable!() };
            // Kick titles vary ("X Stream - …", "X Live Stream - …"); the
            // handle in its own capitalisation is the first word when it
            // matches the address. Rebuilt into the one form `kick.rs` parses.
            let handle = title
                .split_whitespace()
                .next()
                .filter(|word| word.to_lowercase() == *slug)
                .unwrap_or(slug.as_str());
            (identity.key(), format!("{handle} Stream - Watch Live on Kick"))
        }
        identity @ MediaIdentity::YouTube { .. } => {
            let name = crate::mpris::clean_stream_title(title);
            (identity.key(), if name.is_empty() { "YouTube".to_string() } else { name })
        }
        MediaIdentity::Web { .. } => return None,
    };
    Some(TabBinding { key, name })
}

// ---------------------------------------------------------------------------
// Per-refresh entry point
// ---------------------------------------------------------------------------

/// The streams tied to a tab as of this refresh. Called once per refresh by
/// the mixer shell; pairs any newly seen streams first.
pub fn bindings(apps: &[AppInfo], now: SystemTime) -> TabBindings {
    let mut browsers = BROWSERS.lock().unwrap();
    let mut out = TabBindings::new();
    for (pid, browser) in browsers.iter_mut() {
        let mut streams: Vec<&AppInfo> =
            apps.iter().filter(|a| a.pid == Some(*pid) && !a.is_device).collect();
        streams.sort_by_key(|a| a.uid);
        browser.settle(*pid, &streams, now);
        for (uid, tab) in &browser.bound {
            if let Some(binding) = browser.tabs.get(tab).and_then(binding_for) {
                out.insert(*uid, binding);
            }
        }
    }
    out
}

impl Browser {
    /// Bring the bindings up to date with the streams that exist now.
    fn settle(&mut self, pid: u32, streams: &[&AppInfo], now: SystemTime) {
        let live: HashSet<u32> = streams.iter().map(|a| a.uid).collect();
        self.bound.retain(|uid, tab| live.contains(uid) && self.tabs.contains_key(tab));
        self.first_seen.retain(|uid, _| live.contains(uid));
        for a in streams {
            self.first_seen.entry(a.uid).or_insert(now);
        }

        let pairs = if std::mem::take(&mut self.needs_seed) {
            let unbound: Vec<(u32, &str)> = streams
                .iter()
                .filter(|a| !self.bound.contains_key(&a.uid))
                .map(|a| (a.uid, a.app_name.as_str()))
                .collect();
            let taken: HashSet<i64> = self.bound.values().copied().collect();
            let audible: Vec<(i64, &str)> = self
                .tabs
                .iter()
                .filter(|(id, tab)| tab.audible && !taken.contains(id))
                .map(|(id, tab)| (*id, tab.title.as_str()))
                .collect();
            pair_by_title(&unbound, &audible)
        } else {
            // An event whose tab already has a live stream is explained (the
            // stream was resumed, not created); one that has waited too long
            // will never be.
            let taken: HashSet<i64> = self.bound.values().copied().collect();
            self.pending.retain(|e| {
                !taken.contains(&e.tab)
                    && self.tabs.contains_key(&e.tab)
                    && now.duration_since(e.at).map_or(true, |age| age < PAIR_WINDOW)
            });
            let fresh: Vec<(u32, SystemTime, &str)> = streams
                .iter()
                .filter(|a| !self.bound.contains_key(&a.uid))
                .filter_map(|a| Some((a.uid, *self.first_seen.get(&a.uid)?, a.app_name.as_str())))
                .filter(|(_, seen, _)| now.duration_since(*seen).map_or(true, |age| age < PAIR_WINDOW))
                .collect();
            let events: Vec<(Audible, &str)> = self
                .pending
                .iter()
                .map(|e| (e.clone(), self.tabs.get(&e.tab).map_or("", |t| t.title.as_str())))
                .collect();
            if events.is_empty() {
                let new_streams: Vec<u32> = fresh.iter().map(|(uid, _, _)| *uid).collect();
                let streamless: Vec<i64> = self
                    .tabs
                    .iter()
                    .filter(|(id, tab)| tab.audible && !taken.contains(id))
                    .map(|(id, _)| *id)
                    .collect();
                let unbound = streams.iter().filter(|a| !self.bound.contains_key(&a.uid)).count();
                pair_last_resort(&new_streams, unbound, &streamless)
            } else {
                pair_new(&fresh, &events)
            }
        };

        for (uid, tab) in pairs {
            let page = self.tabs.get(&tab).map_or("", |t| t.url.as_str());
            println!("TAB-BRIDGE pid={pid}: stream uid={uid} belongs to tab {tab} ({page})");
            self.bound.insert(uid, tab);
            self.pending.retain(|e| e.tab != tab);
        }
    }

    /// Fold one line from the bridge into the state. Returns whether the
    /// mixer should refresh because of it.
    fn handle(&mut self, msg: &serde_json::Value) -> bool {
        let tab_of = |v: &serde_json::Value| -> Option<(i64, Tab)> {
            Some((
                v["id"].as_i64()?,
                Tab {
                    url: v["url"].as_str().unwrap_or("").to_string(),
                    title: v["title"].as_str().unwrap_or("").to_string(),
                    audible: v["audible"].as_bool().unwrap_or(false),
                },
            ))
        };
        // The reply to our `list_tabs`: the full table.
        if let Some(list) = msg["result"].as_array() {
            self.tabs = list.iter().filter_map(tab_of).collect();
            self.needs_seed = true;
            return true;
        }
        match msg["event"].as_str() {
            Some("tab") => {
                let Some((id, tab)) = tab_of(&msg["tab"]) else { return false };
                let changed = |what: &str| {
                    msg["changed"].as_array().is_some_and(|c| c.iter().any(|v| v == what))
                };
                // Un-muting a tab that Firefox still counts as audible (it was
                // muted for under 3s) restarts its stream with no audible change.
                let unmuted = changed("mutedInfo")
                    && tab.audible
                    && !msg["tab"]["muted"].as_bool().unwrap_or(false);
                let became_audible = (changed("audible") && tab.audible) || unmuted;
                if became_audible {
                    let at = msg["at"]
                        .as_u64()
                        .map(|ms| SystemTime::UNIX_EPOCH + Duration::from_millis(ms))
                        .unwrap_or_else(SystemTime::now);
                    self.pending.retain(|e| e.tab != id);
                    self.pending.push(Audible { tab: id, at });
                }
                // A bound tab that navigates or retitles changes what its
                // channel shows.
                let bound = self.bound.values().any(|t| *t == id);
                let relabelled = bound && self.tabs.get(&id).is_some_and(|old| {
                    old.url != tab.url || old.title != tab.title
                });
                self.tabs.insert(id, tab);
                became_audible || relabelled
            }
            Some("tab_removed") => {
                let Some(id) = msg["tab_id"].as_i64() else { return false };
                self.tabs.remove(&id);
                self.pending.retain(|e| e.tab != id);
                self.bound.values().any(|t| *t == id)
            }
            _ => false,
        }
    }
}

// ---------------------------------------------------------------------------
// Following the bridge sockets
// ---------------------------------------------------------------------------

fn socket_dir() -> PathBuf {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("opendeck-link")
}

/// Start following browser-extension bridges. Does nothing visible until one
/// appears; safe to call when the extension is not installed.
pub fn start() {
    tokio::spawn(async {
        let connected: &'static Mutex<HashSet<u32>> = Box::leak(Box::default());
        loop {
            if let Ok(dir) = std::fs::read_dir(socket_dir()) {
                for entry in dir.flatten() {
                    let name = entry.file_name();
                    let pid = name
                        .to_str()
                        .and_then(|n| n.strip_prefix("firefox-")?.strip_suffix(".sock")?.parse::<u32>().ok());
                    let Some(pid) = pid else { continue };
                    if connected.lock().unwrap().insert(pid) {
                        tokio::spawn(async move {
                            follow(pid, entry.path()).await;
                            connected.lock().unwrap().remove(&pid);
                        });
                    }
                }
            }
            tokio::time::sleep(SCAN_EVERY).await;
        }
    });
}

/// Follow one browser's bridge until it closes.
async fn follow(pid: u32, path: PathBuf) {
    // A socket left behind by a browser that has exited refuses the connection.
    let Ok(stream) = UnixStream::connect(&path).await else { return };
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    // Version check first: the answer decides whether to listen at all.
    if writer.write_all(b"{\"op\":\"hello\"}\n").await.is_err() {
        return;
    }
    let hello = match lines.next_line().await {
        Ok(Some(line)) => serde_json::from_str::<serde_json::Value>(&line).unwrap_or_default(),
        _ => return,
    };
    let protocol = hello["result"]["protocol"].as_u64();
    if protocol != Some(PROTOCOL) {
        println!(
            "TAB-BRIDGE pid={pid}: OpenDeck Link speaks protocol {protocol:?}, this plugin {PROTOCOL}; not using it"
        );
        // Hold the connection so the scan doesn't retry (and log) every few
        // seconds; it ends when the browser or the extension goes away.
        while let Ok(Some(_)) = lines.next_line().await {}
        return;
    }

    if writer.write_all(b"{\"op\":\"subscribe\"}\n{\"op\":\"list_tabs\"}\n").await.is_err() {
        return;
    }
    println!(
        "TAB-BRIDGE pid={pid}: OpenDeck Link connected (extension {}, host {})",
        hello["result"]["extension"].as_str().unwrap_or("?"),
        hello["result"]["host"].as_str().unwrap_or("?")
    );
    BROWSERS.lock().unwrap().insert(pid, Browser::default());

    while let Ok(Some(line)) = lines.next_line().await {
        let Ok(msg) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let refresh = BROWSERS.lock().unwrap().get_mut(&pid).is_some_and(|b| b.handle(&msg));
        if refresh {
            crate::audio::pulse::pulse_monitor::request_refresh();
        }
    }

    // Gone: this browser's streams go back to the session-table path.
    println!("TAB-BRIDGE pid={pid}: OpenDeck Link disconnected");
    BROWSERS.lock().unwrap().remove(&pid);
    crate::audio::pulse::pulse_monitor::request_refresh();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reconcile::test_support::app;
    use serde_json::json;

    fn t(ms: u64) -> SystemTime {
        SystemTime::UNIX_EPOCH + Duration::from_millis(1_000_000 + ms)
    }

    fn tab_event(id: i64, at_ms: u64, url: &str, title: &str, audible: bool, changed: &[&str]) -> serde_json::Value {
        let at = t(at_ms).duration_since(SystemTime::UNIX_EPOCH).unwrap().as_millis() as u64;
        json!({ "event": "tab", "at": at, "changed": changed,
                "tab": { "id": id, "url": url, "title": title, "audible": audible, "muted": false } })
    }

    fn settle(b: &mut Browser, apps: &[AppInfo], now: SystemTime) -> Vec<(u32, i64)> {
        let refs: Vec<&AppInfo> = apps.iter().collect();
        b.settle(1, &refs, now);
        let mut bound: Vec<(u32, i64)> = b.bound.iter().map(|(u, t)| (*u, *t)).collect();
        bound.sort();
        bound
    }

    #[test]
    fn a_new_stream_is_tied_to_the_tab_that_just_became_audible() {
        let mut b = Browser::default();
        assert!(b.handle(&tab_event(7, 0, "https://www.twitch.tv/ludwig", "Ludwig - Twitch", true, &["audible"])));
        // The stream is still generically named when first seen.
        let apps = [app(40, Some(1), "AudioStream")];
        assert_eq!(settle(&mut b, &apps, t(120)), vec![(40, 7)]);
        assert!(b.pending.is_empty(), "the event is used up");
    }

    #[test]
    fn two_tabs_on_the_same_channel_pair_in_order() {
        // Spike case: identical titles, unmuted 50ms apart. Only timing separates them.
        let mut b = Browser::default();
        b.handle(&tab_event(2, 0, "https://www.twitch.tv/ludwig", "Ludwig - Twitch", true, &["audible"]));
        b.handle(&tab_event(5, 50, "https://www.twitch.tv/ludwig", "Ludwig - Twitch", true, &["audible"]));
        let apps = [app(41, Some(1), "Ludwig - Twitch"), app(40, Some(1), "Ludwig - Twitch")];
        let mut sorted: Vec<&AppInfo> = apps.iter().collect();
        sorted.sort_by_key(|a| a.uid);
        b.settle(1, &sorted, t(160));
        assert_eq!(b.bound.get(&40), Some(&2));
        assert_eq!(b.bound.get(&41), Some(&5));
    }

    #[test]
    fn timing_outranks_a_stream_named_after_another_tab() {
        // A new sink-input can inherit the active session's title. The tab that
        // just became audible is the Kick one, whatever the stream is called.
        let mut b = Browser::default();
        b.handle(&tab_event(3, 0, "https://kick.com/mizkif", "Mizkif Stream - Watch Live on Kick", true, &["audible"]));
        let apps = [app(50, Some(1), "Ludwig - Twitch")];
        assert_eq!(settle(&mut b, &apps, t(110)), vec![(50, 3)]);
    }

    #[test]
    fn a_count_mismatch_falls_back_to_unambiguous_titles_only() {
        // Two tabs became audible but only one stream showed up (the other
        // tab's stream was resumed, say). Order proves nothing here.
        let mut b = Browser::default();
        b.handle(&tab_event(2, 0, "https://www.twitch.tv/a", "A - Twitch", true, &["audible"]));
        b.handle(&tab_event(3, 20, "https://www.twitch.tv/b", "B - Twitch", true, &["audible"]));
        assert_eq!(settle(&mut b, &[app(60, Some(1), "B - Twitch")], t(130)), vec![(60, 3)]);
        // A generic name matches no title: left for the session table.
        let mut b = Browser::default();
        b.handle(&tab_event(2, 0, "https://www.twitch.tv/a", "A - Twitch", true, &["audible"]));
        b.handle(&tab_event(3, 20, "https://www.twitch.tv/b", "B - Twitch", true, &["audible"]));
        assert_eq!(settle(&mut b, &[app(60, Some(1), "AudioStream")], t(130)), vec![]);
    }

    #[test]
    fn a_tab_unmuted_within_three_seconds_still_gets_its_stream() {
        let bound_a = |b: &mut Browser| {
            b.handle(&tab_event(7, 0, "https://www.twitch.tv/a", "A - Twitch", true, &["audible"]));
            assert_eq!(settle(b, &[app(40, Some(1), "A - Twitch")], t(100)), vec![(40, 7)]);
            // Muted: the stream is gone at once, but the tab still reads audible.
            assert_eq!(settle(b, &[], t(1_000)), vec![]);
        };

        // Firefox's tab mute announces the unmute; that counts as the start.
        let mut b = Browser::default();
        bound_a(&mut b);
        let mut unmute = tab_event(7, 2_000, "https://www.twitch.tv/a", "A - Twitch", true, &["mutedInfo"]);
        unmute["tab"]["muted"] = json!(false);
        assert!(b.handle(&unmute));
        assert_eq!(settle(&mut b, &[app(41, Some(1), "AudioStream")], t(2_100)), vec![(41, 7)]);

        // An in-page mute announces nothing. The lone new stream goes to the
        // lone audible tab without one.
        let mut b = Browser::default();
        bound_a(&mut b);
        assert_eq!(settle(&mut b, &[app(41, Some(1), "AudioStream")], t(2_100)), vec![(41, 7)]);

        // Two streamless audible tabs: no way to tell, so nothing is decided.
        let mut b = Browser::default();
        bound_a(&mut b);
        b.tabs.insert(8, Tab { url: "https://www.twitch.tv/b".into(), title: "B - Twitch".into(), audible: true });
        assert_eq!(settle(&mut b, &[app(41, Some(1), "AudioStream")], t(2_100)), vec![]);

        // Being muted is not being unmuted.
        let mut b = Browser::default();
        let mut mute = tab_event(7, 0, "https://www.twitch.tv/a", "A - Twitch", true, &["mutedInfo"]);
        mute["tab"]["muted"] = json!(true);
        assert!(!b.handle(&mute));
        assert!(b.pending.is_empty());
    }

    #[test]
    fn stale_events_and_old_streams_are_never_paired() {
        let mut b = Browser::default();
        // A stream that has been around for a while with no event…
        assert_eq!(settle(&mut b, &[app(70, Some(1), "AudioStream")], t(0)), vec![]);
        // …is not claimed by a tab that becomes audible much later.
        b.handle(&tab_event(2, 9_000, "https://www.twitch.tv/a", "A - Twitch", true, &["audible"]));
        assert_eq!(settle(&mut b, &[app(70, Some(1), "AudioStream")], t(9_100)), vec![]);
        // And that event has expired by the time an unrelated stream appears.
        let apps = [app(70, Some(1), "AudioStream"), app(71, Some(1), "AudioStream")];
        assert_eq!(settle(&mut b, &apps, t(13_000)), vec![]);
    }

    #[test]
    fn streams_that_predate_the_connection_are_seeded_by_title() {
        let mut b = Browser::default();
        b.handle(&json!({ "ok": true, "result": [
            { "id": 2, "url": "https://www.twitch.tv/ludwig", "title": "Ludwig - Twitch", "audible": true },
            { "id": 3, "url": "https://kick.com/x", "title": "X Stream - Watch Live on Kick", "audible": true },
            { "id": 4, "url": "https://example.com/", "title": "Quiet page", "audible": false } ] }));
        let apps = [app(10, Some(1), "Ludwig - Twitch"), app(11, Some(1), "AudioStream")];
        assert_eq!(settle(&mut b, &apps, t(0)), vec![(10, 2)]);
        // That leaves one stream and one audible tab without each other.
        assert_eq!(settle(&mut b, &apps, t(500)), vec![(10, 2), (11, 3)]);

        // With two generic streams and two audible tabs nothing can be told apart.
        let mut b = Browser::default();
        b.handle(&json!({ "ok": true, "result": [
            { "id": 2, "url": "https://www.twitch.tv/a", "title": "A - Twitch", "audible": true },
            { "id": 3, "url": "https://www.twitch.tv/b", "title": "B - Twitch", "audible": true } ] }));
        let apps = [app(10, Some(1), "AudioStream"), app(11, Some(1), "AudioStream")];
        assert_eq!(settle(&mut b, &apps, t(0)), vec![]);
        assert_eq!(settle(&mut b, &apps, t(500)), vec![]);
    }

    #[test]
    fn a_binding_ends_with_its_stream_or_its_tab() {
        let mut b = Browser::default();
        b.handle(&tab_event(7, 0, "https://www.twitch.tv/ludwig", "Ludwig - Twitch", true, &["audible"]));
        let apps = [app(40, Some(1), "Ludwig - Twitch")];
        assert_eq!(settle(&mut b, &apps, t(100)), vec![(40, 7)]);
        assert!(b.handle(&json!({ "event": "tab_removed", "tab_id": 7 })), "a bound tab closing refreshes");
        assert_eq!(settle(&mut b, &apps, t(200)), vec![]);

        let mut b = Browser::default();
        b.handle(&tab_event(7, 0, "https://www.twitch.tv/ludwig", "Ludwig - Twitch", true, &["audible"]));
        assert_eq!(settle(&mut b, &apps, t(100)), vec![(40, 7)]);
        assert_eq!(settle(&mut b, &[], t(200)), vec![]);
    }

    /// Live check against a real browser with the extension loaded: follows
    /// the bridge and prints which stream is tied to which tab whenever that
    /// changes. Read-only (it lists streams; it never touches volume or mute).
    /// Run with: `SMOKE_SECS=60 cargo test live_bridge -- --ignored --nocapture`
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_bridge_prints_bindings() {
        start();
        let secs = std::env::var("SMOKE_SECS").ok().and_then(|s| s.parse().ok()).unwrap_or(30);
        let begun = std::time::Instant::now();
        let mut last = String::new();
        while begun.elapsed() < Duration::from_secs(secs) {
            let apps = tokio::task::spawn_blocking(|| {
                crate::audio::create()
                    .ok()
                    .and_then(|mut audio| audio.list_applications().ok())
                    .unwrap_or_default()
            })
            .await
            .unwrap();
            let bound = bindings(&apps, SystemTime::now());
            let followed: HashSet<u32> = BROWSERS.lock().unwrap().keys().copied().collect();
            let mut rows: Vec<String> = apps
                .iter()
                .filter(|a| !a.is_device && a.pid.is_some_and(|p| followed.contains(&p)))
                .map(|a| {
                    let tab = bound
                        .get(&a.uid)
                        .map_or("-".to_string(), |t| format!("{} ({})", t.key, t.name));
                    format!("uid={} pid={} {:?} -> {tab}", a.uid, a.pid.unwrap(), a.app_name)
                })
                .collect();
            rows.sort();
            let shown = rows.join("\n   ");
            if shown != last {
                println!("[{:6.2}s] STREAMS\n   {shown}", begun.elapsed().as_secs_f32());
                last = shown;
            }
            tokio::time::sleep(Duration::from_millis(150)).await;
        }
    }

    #[test]
    fn a_bound_tab_follows_its_address() {
        let tab = |url: &str, title: &str| Tab { url: url.into(), title: title.into(), audible: true };
        let bind = |url: &str, title: &str| binding_for(&tab(url, title)).map(|b| (b.key, b.name));
        assert_eq!(
            bind("https://www.twitch.tv/ludwig", "Ludwig - Twitch"),
            Some(("ttv:ludwig".into(), "Ludwig - Twitch".into()))
        );
        // Mid-navigation the title lags the address: the address wins.
        assert_eq!(
            bind("https://www.twitch.tv/asmongold", "Ludwig - Twitch"),
            Some(("ttv:asmongold".into(), "asmongold - Twitch".into()))
        );
        // Kick's "Live Stream" title form, which `kick.rs` alone cannot parse.
        assert_eq!(
            bind("https://kick.com/paymoneywubby", "PaymoneyWubby Live Stream - Watch Live on KICK"),
            Some(("kick:paymoneywubby".into(), "PaymoneyWubby Stream - Watch Live on Kick".into()))
        );
        assert_eq!(
            bind("https://www.youtube.com/watch?v=abc123", "Some Video - YouTube"),
            Some(("yt:abc123".into(), "Some Video".into()))
        );
        // No deterministic identity: not bound, left to the session table.
        assert_eq!(bind("https://www.reddit.com/r/videos", "videos"), None);
        assert_eq!(bind("https://www.twitch.tv/", "Twitch"), None);
    }
}
