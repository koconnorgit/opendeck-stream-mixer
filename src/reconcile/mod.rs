//! The identity-reconciliation core (phase 4 of
//! `docs/mpris-subscription-design.md`).
//!
//! `reconcile` is a pure function: it reads the previous channels, this
//! refresh's PulseAudio snapshot and a copy of the session table, mutates an
//! explicit `IdentityState`, and returns the new channels plus the side
//! effects the caller must perform (a timed wakeup, a player poll). It touches
//! no statics, spawns nothing, and does no I/O — art and icon resolution
//! happen afterwards in `mixer::update_mixer_channels`. The replay tests in
//! `replay.rs` drive it with recorded scenarios.

#[cfg(test)]
mod replay;
mod resolve;
pub mod sessions;

use crate::audio::audio_system::AppInfo;
use crate::mixer::{MixerChannel, ProvisionalRecovery};
use resolve::{claim_reported, provisional_correction, recover_untrusted, Resolution};
use sessions::SessionSnapshot;
use std::collections::{HashMap, HashSet};
use std::time::{Duration, SystemTime};

/// How long a departed identity stays adoptable. Long enough for multi-minute
/// in-browser mutes; short enough that yesterday's tabs can't be grafted onto
/// unrelated streams.
pub const DEPARTED_TTL: Duration = Duration::from_secs(600);

/// One mute toggle spans TWO debounced refreshes (PulseAudio delivers the
/// removal and the replacement as separate events ~100-600ms apart), so "the
/// departure belonging to the stream being built right now" is anything this
/// recent — not just this exact refresh.
pub const DEPARTED_INSTANT: Duration = Duration::from_secs(2);

/// How long a departure-trail identity adoption stays correctable. The trail
/// is an inference; the browser's own answer — the new tab's Media Session
/// signal — lands ~0.5-1s AFTER the sink-input it describes (observed 450ms
/// and 700ms on 2026-08-29), so an adoption decided before it must yield to
/// it. Kept short: past this window a fresh unworn signal is far more likely
/// to be unrelated (a background tab's metadata) than the race's late answer.
pub const RECOVERY_PROVISIONAL: Duration = Duration::from_secs(2);

/// How long a cross-identity name shift must persist, uncontested, before it
/// is believed. Long enough for the title's real owner (the other tab's own
/// sink-input) to appear and collide; short enough that a genuine same-tab
/// navigation only lags its relabel by a couple of refreshes.
pub const SHIFT_CONFIRM: Duration = Duration::from_secs(5);

/// A deferred claim of a departed identity, keyed (pid, identity) GLOBALLY —
/// not per channel — because a returning stream churns through several
/// sink-input generations (each a new uid) before settling, and a per-channel
/// window restarts with every generation (observed post-F5: the confirmation
/// took 30s+ instead of 5s, leaving the label without its art).
#[derive(Debug, Clone)]
pub struct PendingClaim {
    pub name: String,
    pub first: SystemTime,
    pub last: SystemTime,
}

/// Everything the reconciler remembers between refreshes besides the channels
/// themselves.
#[derive(Debug, Clone, Default)]
pub struct IdentityState {
    /// Identities whose channels recently disappeared (in-browser mute
    /// destroys the sink-input), remembered so the stream's recreation can
    /// take its identity back: (pid, identity) → departed-at.
    pub departed: HashMap<(u32, String), SystemTime>,
    /// Claims of departed identities riding their confirmation window.
    pub claims: HashMap<(u32, String), PendingClaim>,
    /// The last `CHANNELS:` summary printed, so the trace only logs changes.
    pub last_summary: String,
}

/// A stream the browser extension has tied to one tab (see `tab_bridge`):
/// the tab's identity and the name to show for it. Ground truth from the
/// browser itself, so it outranks every inference below.
#[derive(Debug, Clone, PartialEq)]
pub struct TabBinding {
    pub key: String,
    pub name: String,
}

/// Sink-input uid → the tab it belongs to. Empty when no browser extension
/// is connected, which leaves every rule in this module exactly as it was.
pub type TabBindings = HashMap<u32, TabBinding>;

/// One refresh's inputs.
pub struct RefreshInput<'a> {
    /// Last refresh's channels in slot order.
    pub prev: Vec<MixerChannel>,
    /// This refresh's streams, already filtered by the exclude list.
    pub apps: &'a [AppInfo],
    pub sessions: &'a SessionSnapshot,
    /// Streams the browser extension has tied to a tab this refresh.
    pub tabs: &'a TabBindings,
    pub now: SystemTime,
}

/// The reconciler's output: the channels in slot order, and the effects the
/// impure shell must carry out.
#[derive(Debug, Default)]
pub struct Effects {
    pub channels: Vec<MixerChannel>,
    /// A pending claim only confirms during a refresh, and refreshes are
    /// event-driven — the shell schedules one this far ahead so a quiet
    /// system (one steady stream, no PulseAudio events) still confirms.
    pub wake_after: Option<Duration>,
    /// Signals can be missed entirely (Firefox emits nothing on some unmutes;
    /// player tasks respawn with gaps) — ask the shell to read the players'
    /// CURRENT state directly.
    pub poll_players: bool,
}

impl Effects {
    fn request_wakeup(&mut self) {
        self.wake_after = Some(SHIFT_CONFIRM + Duration::from_millis(300));
    }
}

impl IdentityState {
    /// Register/renew a claim of `key` under `name`; true once the claim has
    /// held uncontested for `SHIFT_CONFIRM` (across any number of stream
    /// generations). A different name restarts the window; a claim nobody
    /// renews goes stale.
    fn deferred_claim_confirmed(&mut self, pid: u32, key: &str, name: &str, now: SystemTime) -> bool {
        // Age-based retention (NOT idle-based): refreshes are event-driven and
        // a lone steady stream generates none, so an idle-dropped claim
        // re-registered on each sparse event burst could never accumulate its
        // 5s window — a recreated Twitch stream sat identity-less (no avatar)
        // indefinitely.
        self.claims.retain(|_, c| {
            now.duration_since(c.first)
                .map(|age| age < SHIFT_CONFIRM.saturating_mul(12))
                .unwrap_or(true)
        });
        match self.claims.entry((pid, key.to_string())) {
            std::collections::hash_map::Entry::Occupied(mut o) => {
                let c = o.get_mut();
                if c.name != name {
                    c.name = name.to_string();
                    c.first = now;
                    c.last = now;
                    return false;
                }
                c.last = now;
                let held = now
                    .duration_since(c.first)
                    .map(|d| d >= SHIFT_CONFIRM)
                    .unwrap_or(false);
                if held {
                    o.remove();
                }
                held
            }
            std::collections::hash_map::Entry::Vacant(v) => {
                v.insert(PendingClaim {
                    name: name.to_string(),
                    first: now,
                    last: now,
                });
                false
            }
        }
    }

    /// Whether an identity departed recently (TTL-valid) on this PID.
    fn identity_departed_recently(&self, pid: Option<u32>, key: &str, now: SystemTime) -> bool {
        let Some(pid) = pid else { return false };
        self.departed
            .get(&(pid, key.to_string()))
            .map(|at| {
                now.duration_since(*at)
                    .map(|age| age < DEPARTED_TTL)
                    .unwrap_or(true)
            })
            .unwrap_or(false)
    }

    /// TTL-valid departed identities on a PID with their departure times —
    /// the session tier treats these as potential ghosts (a closed tab's
    /// session lingers looking "newest") and as the floor a fresh signal
    /// must be newer than.
    fn departed_for(&self, pid: u32, now: SystemTime) -> HashMap<String, SystemTime> {
        self.departed
            .iter()
            .filter(|((p, _), at)| {
                *p == pid
                    && now
                        .duration_since(**at)
                        .map(|age| age < DEPARTED_TTL)
                        .unwrap_or(true)
            })
            .map(|((_, key), at)| (key.clone(), *at))
            .collect()
    }

    /// Adopt a recently-departed, unworn identity on this PID: the uniquely
    /// FRESH departure (the mute that just happened) wins even when stale
    /// departures pollute the table; otherwise a unique candidate overall.
    /// Two fresh departures (two tabs muted at once) are ambiguous — refuse,
    /// never guess. Returns the pick with its departure time, which becomes
    /// the provisional-correction floor.
    fn recover_departed_identity(
        &self,
        pid: u32,
        worn: &HashSet<String>,
        sessions: &SessionSnapshot,
        now: SystemTime,
    ) -> Option<(String, SystemTime)> {
        let candidates: Vec<(&String, &SystemTime)> = self
            .departed
            .iter()
            .filter(|((p, key), at)| {
                *p == pid
                    && !worn.contains(key)
                    && now
                        .duration_since(**at)
                        .map(|age| age < DEPARTED_TTL)
                        .unwrap_or(true)
            })
            .map(|((_, key), at)| (key, at))
            .collect();

        // A departure from the mute toggle happening right now (this refresh
        // or the removal-refresh moments before it) almost certainly belongs
        // to the stream being built. Outranks everything — including a ghost
        // session from a just-closed tab that still looks "freshest" in the
        // session table.
        let instant: Vec<&(&String, &SystemTime)> = candidates
            .iter()
            .filter(|(_, at)| {
                now.duration_since(**at)
                    .map(|age| age < DEPARTED_INSTANT)
                    .unwrap_or(true)
            })
            .collect();
        if instant.len() == 1 {
            let (pick, departed_at) = *instant[0];
            // ...unless the session table names DIFFERENT, NEWER content as
            // what the browser is playing and no live stream accounts for it.
            // That is the streamer-switch: the old stream's sink-input dies,
            // the new tab is what is actually playing, and this tier would
            // otherwise hand the replacement the identity that just left
            // (observed 2026-08-24: the deck stayed on "sodapoppin - Twitch"
            // through a switch to grandpoobear, and stayed there — a wrong
            // identity is sticky forever, since the channel then dismisses
            // its own generic name as noise). Refusing leaves the channel
            // generic instead, and generic channels re-attempt recovery every
            // refresh, where the session tiers resolve the new identity.
            //
            // The `worn` test is what preserves this tier's own purpose: on a
            // mute toggle where ANOTHER tab holds the active session, that
            // tab is audible and therefore already wears its identity on a
            // live channel, so it explains itself and never vetoes the
            // returning stream.
            if let Some(active) = sessions
                .newer_session_than(pid, pick)
                .filter(|active| !worn.contains(active))
            {
                println!(
                    "Departed-identity guess {pick:?} refused for pid={pid}: \
                     session table reports {active:?} playing"
                );
                return None;
            }
            return Some((pick.clone(), *departed_at));
        }

        // Otherwise only a SOLE candidate is safe. (A wider "uniquely fresh"
        // window used to sit between these tiers, but with mutes paced
        // seconds apart it handed a returning stream the OTHER stream's
        // departure — the instant tier covers everything it was for.)
        if candidates.len() == 1 {
            return Some((candidates[0].0.clone(), *candidates[0].1));
        }
        None
    }
}

/// Decide a deferred name shift. Returns true when the shift is confirmed
/// (uncontested for `SHIFT_CONFIRM`). `contested` means another live stream
/// currently maps to the proposed name's identity — the shift is the re-tag
/// lie, so the pending state is dropped entirely.
fn confirm_deferred_shift(
    pending: &mut Option<(String, SystemTime)>,
    new_name: &str,
    now: SystemTime,
    contested: bool,
) -> bool {
    if contested {
        *pending = None;
        return false;
    }
    match pending {
        Some((name, since)) if name == new_name => {
            let confirmed = now
                .duration_since(*since)
                .map(|d| d >= SHIFT_CONFIRM)
                .unwrap_or(false);
            if confirmed {
                *pending = None;
            }
            confirmed
        }
        _ => {
            *pending = Some((new_name.to_string(), now));
            false
        }
    }
}

/// Per-refresh context shared by the channel-level reconcile functions: the
/// collision maps and the worn sets that make identities single-use.
struct Ctx<'a> {
    sessions: &'a SessionSnapshot,
    /// Cleaned media.name counts per PID across all live streams. A count > 1
    /// means two streams in one browser process share a (cleaned) title — the
    /// tell-tale that Firefox tagged a sink-input with the active session's
    /// title instead of its own tab's. Such a name must not be trusted.
    cleaned_name_counts: HashMap<(u32, String), usize>,
    /// How many live streams' RAW names map to each identity this refresh.
    /// Catches two different title forms of the same content colliding.
    identity_counts: HashMap<String, usize>,
    /// Identities a re-identification must never adopt: everything a live
    /// stream already wears or names. Each adoption consumes its identity, so
    /// two generic streams in one refresh can never recover the same one
    /// (observed 2026-07-04: two returning Kick streams both recovered
    /// kick:asmongold247 in a single pass).
    recovery_worn: HashSet<String>,
    /// Identities worn by CHANNELS (surviving + adopted this pass). Unlike
    /// `recovery_worn` this excludes mere raw-name mappings, so a stream can
    /// still adopt its own reported identity — but never one another channel
    /// wears (two channels both wearing ttv:extraemily was observed when the
    /// adopt path only checked raw-name counts).
    channel_worn: HashSet<String>,
    now: SystemTime,
}

impl Ctx<'_> {
    fn title_collides(&self, pid: Option<u32>, name: &str) -> bool {
        pid.map_or(false, |pid| {
            let key = (pid, crate::mpris::clean_stream_title(name).to_lowercase());
            self.cleaned_name_counts.get(&key).copied().unwrap_or(0) > 1
        })
    }

    fn identity_count(&self, key: &str) -> usize {
        self.identity_counts.get(key).copied().unwrap_or(0)
    }
}

pub fn reconcile(state: &mut IdentityState, input: RefreshInput<'_>) -> Effects {
    let RefreshInput {
        prev,
        apps,
        sessions,
        tabs,
        now,
    } = input;
    let mut fx = Effects::default();

    // Reconcile NEWEST streams first (sink-input indices are monotonic):
    // recovery signals — a freshly-signaled session, a just-recorded
    // departure — describe the most recently created stream. Letting an older
    // stuck channel consume them mis-assigns: observed as a twitch channel
    // adopting the fresh kick session the moment kick was unmuted, while the
    // kick stream took the leftover twitch identity (a stable swap). Encoder
    // slot positions are unaffected — they're rank-assigned after the loop.
    let mut active_apps: Vec<&AppInfo> = apps.iter().collect();
    active_apps.sort_by(|a, b| b.uid.cmp(&a.uid));

    // Positions channels held last refresh, by uid and by identity — a
    // recreated stream (new uid, same identity) keeps its LCD slot instead of
    // jumping to the end of the sink-input list, which read as two streams
    // "swapping data" every mute/unmute.
    let prev_rank_by_uid: HashMap<u32, usize> =
        prev.iter().enumerate().map(|(i, ch)| (ch.uid, i)).collect();
    let prev_rank_by_identity: HashMap<String, usize> = prev
        .iter()
        .enumerate()
        .filter_map(|(i, ch)| ch.identity.clone().map(|k| (k, i)))
        .collect();

    // Index previous channels by UID so identity, name, and art carry over.
    let mut previous_by_uid: HashMap<u32, MixerChannel> =
        prev.into_iter().map(|ch| (ch.uid, ch)).collect();

    let mut cleaned_name_counts: HashMap<(u32, String), usize> = HashMap::new();
    for a in &active_apps {
        if let Some(pid) = a.pid {
            let key = (pid, crate::mpris::clean_stream_title(&a.app_name).to_lowercase());
            *cleaned_name_counts.entry(key).or_insert(0) += 1;
        }
    }
    let mut identity_counts: HashMap<String, usize> = HashMap::new();
    for a in &active_apps {
        if let Some(key) = a
            .pid
            .and_then(|pid| sessions.match_identity(pid, &a.app_name))
        {
            *identity_counts.entry(key).or_insert(0) += 1;
        }
    }

    // Identities held by surviving channels.
    let active_uids: HashSet<u32> = active_apps.iter().map(|a| a.uid).collect();
    let prev_identities: HashSet<String> = previous_by_uid
        .values()
        .filter(|ch| active_uids.contains(&ch.uid))
        .filter_map(|ch| ch.identity.clone())
        .collect();

    let mut ctx = Ctx {
        sessions,
        cleaned_name_counts,
        recovery_worn: prev_identities
            .iter()
            .cloned()
            .chain(identity_counts.keys().cloned())
            .collect(),
        identity_counts,
        channel_worn: prev_identities,
        now,
    };

    // Identities the browser extension pins to a specific stream. They are
    // off the table for every inference path: no other stream may recover or
    // adopt one, and a channel that inferred one earlier gives it up below.
    let bound_keys: HashMap<&str, u32> = active_apps
        .iter()
        .filter_map(|a| tabs.get(&a.uid).map(|b| (b.key.as_str(), a.uid)))
        .collect();
    for key in bound_keys.keys() {
        ctx.recovery_worn.insert(key.to_string());
        ctx.channel_worn.insert(key.to_string());
    }

    // Record departures BEFORE reconciling: Firefox replaces a muted stream's
    // sink-input with a silent "AudioStream" one in the SAME event batch, so
    // the replacement is processed in the same refresh its predecessor died —
    // tier-3 recovery must already see that departure.
    state.departed.retain(|_, at| {
        now.duration_since(*at)
            .map(|age| age < DEPARTED_TTL)
            .unwrap_or(true)
    });
    for ch in previous_by_uid.values() {
        if active_uids.contains(&ch.uid) {
            continue;
        }
        if let (Some(pid), Some(key)) = (ch.pid, ch.identity.clone()) {
            state.departed.insert((pid, key), now);
        }
    }

    // Built channels in arrival order; slot positions are assigned after the
    // loop, rank-stable against last refresh.
    let mut built: Vec<MixerChannel> = Vec::new();
    // Identity → owning uid, so a canonical name is only applied to one
    // channel per identity.
    let mut claimed: HashMap<String, u32> = HashMap::new();

    for app in active_apps {
        let raw_identity = app
            .pid
            .and_then(|pid| sessions.match_identity(pid, &app.app_name));

        let binding = tabs.get(&app.uid);
        let mut channel = match (previous_by_uid.remove(&app.uid), binding) {
            // Bound: the inference paths are skipped entirely.
            (Some(prev), Some(_)) => prev,
            (None, Some(b)) => new_channel(app, None, b.name.clone(), None),
            (Some(mut prev), None) => {
                // An identity this channel inferred now belongs, on the
                // browser's word, to another stream: give it up and start over
                // from the reported name.
                if prev.identity.as_deref().is_some_and(|k| bound_keys.contains_key(k)) {
                    println!(
                        "Identity {:?} taken from uid={}: the browser ties it to uid={}",
                        prev.identity,
                        prev.uid,
                        bound_keys[prev.identity.as_deref().unwrap()]
                    );
                    prev.identity = None;
                    prev.app_name = app.app_name.clone();
                    drop_identity_art(&mut prev);
                }
                reconcile_existing(prev, app, raw_identity, &ctx, state, &mut fx)
            }
            (None, None) => build_new(app, raw_identity, &ctx, state, &mut fx),
        };
        if let Some(b) = binding {
            if channel.identity.as_deref() != Some(b.key.as_str()) {
                println!(
                    "Tab-bound identity {:?} ({}) for uid={} (was {:?})",
                    b.name, b.key, channel.uid, channel.identity
                );
                drop_identity_art(&mut channel);
            }
            channel.identity = Some(b.key.clone());
            channel.app_name = b.name.clone();
        }

        // Consume this channel's identity so no later stream in the same
        // refresh can recover or adopt it too.
        if let Some(k) = &channel.identity {
            ctx.recovery_worn.insert(k.clone());
            ctx.channel_worn.insert(k.clone());
        }

        // Live data always follows the stream.
        channel.mute = app.mute;
        channel.vol_percent = app.vol_percent;
        channel.sink_name = app.sink_name.clone();
        channel.is_device = app.is_device;
        channel.is_multi_sink_app = app.is_multi_sink_app;
        channel.member_uids = app.member_uids.clone();
        channel.app_id = app.app_id.clone();
        // Position-specific IDs are reassigned by update_stream_deck_buttons.
        channel.header_id = None;
        channel.upper_vol_btn_id = None;
        channel.lower_vol_btn_id = None;
        channel.dial_id = None;

        // Keep the display name canonical (Twitch subtitles → the
        // "<Artist> - Twitch" tab form; others → session title) for the
        // identity's owner.
        if let (Some(key), Some(pid)) = (channel.identity.clone(), channel.pid) {
            let owner = *claimed.entry(key.clone()).or_insert(channel.uid);
            // A bound channel already carries its tab's own name.
            if owner == channel.uid && binding.is_none() {
                if let Some(canon) = sessions.display_name_for(pid, &key) {
                    channel.app_name = canon;
                }
            }
        }

        built.push(channel);
    }

    // Rank-stable slot assignment: a channel keeps its previous relative
    // position (matched by uid, or by identity when the sink-input was
    // recreated); genuinely new channels append in arrival order (the sort is
    // stable, so equal ranks preserve it).
    built.sort_by_key(|ch| {
        prev_rank_by_uid
            .get(&ch.uid)
            .or_else(|| {
                ch.identity
                    .as_ref()
                    .and_then(|k| prev_rank_by_identity.get(k))
            })
            .copied()
            .unwrap_or(usize::MAX)
    });

    // An identity a live channel wears is no longer "departed" — the stream
    // came back (or its identity was adopted by its replacement).
    for ch in &built {
        if let (Some(pid), Some(key)) = (ch.pid, ch.identity.clone()) {
            state.departed.remove(&(pid, key));
        }
    }

    // Compact channel-state summary, printed only when identities/names
    // change — the trace that makes mis-assignment reports diagnosable.
    let mut parts: Vec<String> = built
        .iter()
        .filter(|ch| !ch.is_device)
        .map(|ch| {
            format!(
                "uid={} {}={:?}",
                ch.uid,
                ch.identity.as_deref().unwrap_or("-"),
                ch.app_name
            )
        })
        .collect();
    parts.sort();
    let summary = parts.join(" | ");
    if state.last_summary != summary {
        println!("[{}] CHANNELS: {summary}", crate::utils::log_ts(now));
        state.last_summary = summary;
    }

    fx.channels = built;
    fx
}

/// Forget everything derived from the identity a channel is losing or
/// changing: the art, and the icon rendered from it, so the art pass starts
/// from the default icon instead of leaving the old content's picture up
/// while the new one loads. Any inference still in flight is dropped too.
fn drop_identity_art(channel: &mut MixerChannel) {
    channel.art_data = None;
    channel.icon_uri.clear();
    channel.icon_uri_mute.clear();
    channel.uses_default_icon = true;
    channel.pending_name_shift = None;
    channel.provisional = None;
}

/// Reconcile a stream that already had a channel: identity is sticky, and the
/// raw media.name only changes it through guarded paths.
fn reconcile_existing(
    mut prev: MixerChannel,
    app: &AppInfo,
    raw_identity: Option<String>,
    ctx: &Ctx<'_>,
    state: &mut IdentityState,
    fx: &mut Effects,
) -> MixerChannel {
    let raw = &app.app_name;
    let now = ctx.now;

    if prev.identity.is_some() {
        // A departure-trail identity is provisional: the browser's own signal
        // for the new stream lands moments after the sink-input, so the trail
        // decides first and can decide wrong (the streamer-switch race). A
        // fresh unworn, never-departed session signal newer than the seeding
        // departure is that late answer — it wins. The stream naming its own
        // identity, or a quiet window, confirms the trail's pick instead.
        if let Some(p) = prev.provisional {
            if raw_identity.is_some() && raw_identity == prev.identity {
                prev.provisional = None;
            } else if now >= p.until {
                prev.provisional = None;
            } else if let Some((key, name)) = provisional_correction(app.pid, p.floor, ctx, state)
            {
                println!(
                    "Provisional identity {:?} corrected to {:?} ({}) for uid={} — \
                     session signal outranks the departure trail",
                    prev.identity, name, key, prev.uid
                );
                prev.identity = Some(key);
                prev.app_name = name;
                prev.art_data = None;
                prev.pending_name_shift = None;
                prev.provisional = None;
                return prev;
            }
        }

        if raw_identity == prev.identity {
            // Same content, possibly a different title form (canonical name
            // vs the stream subtitle Firefox keeps reporting). Nothing to do;
            // the canonical name is refreshed after the loop.
            prev.pending_name_shift = None;
        } else if let Some(new_key) = raw_identity {
            // Cross-identity shift: either a genuine same-tab navigation or
            // Firefox re-tagging this live sink-input with another tab's
            // title. Deferred; contested shifts (the title's real owner is
            // live) drop.
            let contested =
                ctx.identity_count(&new_key) > 1 || ctx.title_collides(app.pid, raw);
            if confirm_deferred_shift(&mut prev.pending_name_shift, raw, now, contested) {
                println!(
                    "Identity shift confirmed for uid={}: {:?} → {:?}",
                    prev.uid, prev.identity, new_key
                );
                prev.identity = Some(new_key);
                prev.app_name = raw.clone();
                prev.art_data = None;
            }
        } else if !crate::mpris::is_generic_name(raw) && !ctx.title_collides(app.pid, raw) {
            // Shift to an unknown (identity-less) title — e.g. navigating the
            // tab to a site we don't track. Same deferral, so a transient
            // re-tag to some other tab's random title doesn't stick instantly.
            if confirm_deferred_shift(&mut prev.pending_name_shift, raw, now, false) {
                prev.identity = None;
                prev.app_name = raw.clone();
                prev.art_data = None;
            }
        } else {
            // Generic or colliding report — noise while wearing an identity.
            prev.pending_name_shift = None;
        }
        return prev;
    }

    // No identity yet.
    if let Some(key) = raw_identity {
        // The raw name now resolves (a Kick title landed, a session got
        // learned). Adopt unless another live stream already maps to it or a
        // channel already wears it — and a JUST-DEPARTED identity only after
        // the standard confirmation window (the name may be the lie wearing a
        // muted tab's title).
        if ctx.identity_count(&key) <= 1 && !ctx.channel_worn.contains(&key) {
            match claim_reported(app.pid, key, raw, ctx, state) {
                Resolution::Adopt { key, name, .. } => {
                    prev.pending_name_shift = None;
                    prev.identity = Some(key);
                    prev.app_name = name;
                }
                Resolution::Defer => fx.request_wakeup(),
                Resolution::Refuse => {}
            }
        }
    } else if crate::mpris::is_generic_name(&prev.app_name) {
        // Upgrade FROM generic only, and never to a colliding title.
        if !crate::mpris::is_generic_name(raw) && !ctx.title_collides(app.pid, raw) {
            prev.app_name = raw.clone();
        } else {
            // A returning stream is created ~100ms after the PulseAudio
            // event, but Firefox flips its active media session to the
            // unmuted tab a beat later — so creation-time recovery races the
            // session signal and can lose. A still-generic channel must keep
            // retrying on later refreshes (the watcher queues one when the
            // session lands), or "AudioStream" sticks forever.
            match recover_untrusted(app.pid, &prev.app_name, ctx, state) {
                Resolution::Adopt { key, name, floor } => {
                    println!(
                        "Recovered identity {:?} ({}) for generic stream uid={}",
                        name, key, prev.uid
                    );
                    prev.identity = Some(key);
                    prev.app_name = name;
                    prev.provisional = floor.map(|floor| ProvisionalRecovery {
                        until: now + RECOVERY_PROVISIONAL,
                        floor,
                    });
                }
                Resolution::Defer | Resolution::Refuse => {
                    println!(
                        "No identity for generic stream uid={} (worn: {:?})",
                        prev.uid, ctx.recovery_worn
                    );
                    fx.poll_players = true;
                }
            }
        }
    } else if raw != &prev.app_name
        && !crate::mpris::is_generic_name(raw)
        && !ctx.title_collides(app.pid, raw)
    {
        // Identity-less rename (track change in a music app, a game window
        // title settling). Browsers virtually always resolve an identity, so
        // this is the non-browser path.
        prev.app_name = raw.clone();
        prev.art_data = None;
    }
    prev
}

/// Build a channel for a stream with no prior state, re-identifying it from
/// the session table when its reported name can't be trusted. Icon fields
/// are left empty: the shell's art pass fills them.
fn build_new(
    app: &AppInfo,
    raw_identity: Option<String>,
    ctx: &Ctx<'_>,
    state: &mut IdentityState,
    fx: &mut Effects,
) -> MixerChannel {
    let raw = &app.app_name;

    // A new sink-input's name is untrusted when it is generic, duplicates a
    // live sibling's title, or maps to an identity another stream already
    // owns — all signatures of Firefox naming it after the active session
    // rather than its own tab.
    let identity_taken = raw_identity
        .as_ref()
        .map(|k| ctx.identity_count(k) > 1 || ctx.channel_worn.contains(k))
        .unwrap_or(false);
    let untrusted = crate::mpris::is_generic_name(raw)
        || ctx.title_collides(app.pid, raw)
        || identity_taken;

    let (identity, app_name, provisional) = if untrusted && raw_identity.is_some() {
        // The stream names a specific identity that another live stream
        // holds (often its own dying husk from the same toggle). Recovering
        // a DIFFERENT identity here would guess against the stream's own
        // report — observed grafting kick:knut onto a stream reporting
        // asmongold's title. Stay identity-less under the reported name; the
        // wearer's death frees the identity within a refresh or two and the
        // ordinary adoption path takes it.
        (None, raw.clone(), None)
    } else if untrusted {
        match recover_untrusted(app.pid, raw, ctx, state) {
            Resolution::Adopt { key, name, floor } => {
                println!(
                    "Recovered identity {:?} ({}) for new stream uid={} (reported {:?})",
                    name, key, app.uid, raw
                );
                let provisional = floor.map(|floor| ProvisionalRecovery {
                    until: ctx.now + RECOVERY_PROVISIONAL,
                    floor,
                });
                (Some(key), name, provisional)
            }
            // No trustworthy identity: keep the reported name (the label may
            // be transiently wrong; the multi-sink label guard and later
            // media.name updates keep it presentable).
            Resolution::Defer | Resolution::Refuse => {
                println!(
                    "No identity for new stream uid={} (reported {:?}, worn: {:?})",
                    app.uid, raw, ctx.recovery_worn
                );
                fx.poll_players = true;
                (None, raw.clone(), None)
            }
        }
    } else {
        match raw_identity {
            Some(key) => match claim_reported(app.pid, key, raw, ctx, state) {
                Resolution::Adopt { key, name, .. } => (Some(key), name, None),
                Resolution::Defer => {
                    fx.request_wakeup();
                    (None, raw.clone(), None)
                }
                Resolution::Refuse => (None, raw.clone(), None),
            },
            None => (None, raw.clone(), None),
        }
    };

    new_channel(app, identity, app_name, provisional)
}

/// A fresh channel for a stream. Icon fields start empty: the shell's art
/// pass fills them.
fn new_channel(
    app: &AppInfo,
    identity: Option<String>,
    app_name: String,
    provisional: Option<ProvisionalRecovery>,
) -> MixerChannel {
    MixerChannel {
        header_id: None,
        upper_vol_btn_id: None,
        lower_vol_btn_id: None,
        dial_id: None,
        uid: app.uid,
        member_uids: app.member_uids.clone(),
        pid: app.pid,
        app_name,
        app_id: app.app_id.clone(),
        sink_name: app.sink_name.clone(),
        mute: app.mute,
        vol_percent: app.vol_percent,
        icon_uri: String::new(),
        icon_uri_mute: String::new(),
        uses_default_icon: true,
        identity,
        art_data: None,
        pending_name_shift: None,
        provisional,
        is_device: app.is_device,
        is_multi_sink_app: app.is_multi_sink_app,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use super::*;

    /// A browser stream with the given uid/pid/media.name.
    pub fn app(uid: u32, pid: Option<u32>, name: &str) -> AppInfo {
        AppInfo {
            uid,
            member_uids: vec![uid],
            app_name: name.to_string(),
            app_id: "Firefox".to_string(),
            icon_search_name: "firefox".to_string(),
            pid,
            sink_name: None,
            mute: false,
            vol_percent: 100.0,
            icon_name: None,
            is_device: false,
            is_browser: true,
            is_multi_sink_app: false,
            client_pid: None,
            client_name: None,
            client_binary: None,
            wm_class: None,
            window_icon: None,
        }
    }

    pub fn bare_channel(app_name: &str, sink_name: Option<&str>, multi: bool) -> MixerChannel {
        MixerChannel {
            header_id: None,
            upper_vol_btn_id: None,
            lower_vol_btn_id: None,
            dial_id: None,
            uid: 1,
            member_uids: vec![1],
            pid: Some(1),
            app_name: app_name.to_string(),
            app_id: app_name.to_string(),
            sink_name: sink_name.map(str::to_string),
            mute: false,
            vol_percent: 100.0,
            icon_uri: String::new(),
            icon_uri_mute: String::new(),
            uses_default_icon: true,
            identity: None,
            art_data: None,
            pending_name_shift: None,
            provisional: None,
            is_device: false,
            is_multi_sink_app: multi,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::sessions::test_support::row;
    use super::test_support::{app, bare_channel};
    use super::*;

    fn snap(rows: Vec<sessions::SessionRow>) -> SessionSnapshot {
        SessionSnapshot::new(rows)
    }

    /// A context with no collisions and nothing worn.
    fn ctx<'a>(sessions: &'a SessionSnapshot, now: SystemTime) -> Ctx<'a> {
        Ctx {
            sessions,
            cleaned_name_counts: HashMap::new(),
            identity_counts: HashMap::new(),
            recovery_worn: HashSet::new(),
            channel_worn: HashSet::new(),
            now,
        }
    }

    #[test]
    fn deferred_shift_confirms_only_after_uncontested_window() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut pending = None;

        // First sighting: recorded, not applied.
        assert!(!confirm_deferred_shift(&mut pending, "Kick Title", t0, false));
        assert!(pending.is_some());
        // Still inside the window: not applied.
        let t1 = t0 + Duration::from_secs(2);
        assert!(!confirm_deferred_shift(&mut pending, "Kick Title", t1, false));
        // Window elapsed, uncontested: confirmed, pending cleared.
        let t2 = t0 + SHIFT_CONFIRM;
        assert!(confirm_deferred_shift(&mut pending, "Kick Title", t2, false));
        assert!(pending.is_none());
    }

    #[test]
    fn deferred_shift_cancelled_when_identity_owner_appears() {
        // The lie: the proposed title's real owner (the other tab's own
        // sink-input) shows up during the window → pending dropped.
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut pending = None;
        assert!(!confirm_deferred_shift(&mut pending, "Kick Title", t0, false));
        let t2 = t0 + SHIFT_CONFIRM;
        assert!(!confirm_deferred_shift(&mut pending, "Kick Title", t2, true));
        assert!(pending.is_none(), "contested shift is dropped, not deferred");
    }

    #[test]
    fn deferred_shift_resets_when_proposed_name_changes() {
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let mut pending = None;
        assert!(!confirm_deferred_shift(&mut pending, "Title A", t0, false));
        // A different proposal restarts the window.
        let t2 = t0 + SHIFT_CONFIRM;
        assert!(!confirm_deferred_shift(&mut pending, "Title B", t2, false));
        assert_eq!(pending.as_ref().map(|(n, _)| n.as_str()), Some("Title B"));
    }

    #[test]
    fn existing_channel_ignores_generic_noise_while_wearing_identity() {
        let mut prev = bare_channel("Nmplol - Twitch", None, false);
        prev.identity = Some("ttv:nmplol".into());
        let a = app(1, Some(1), "AudioStream");
        let s = snap(vec![]);
        let out = reconcile_existing(
            prev,
            &a,
            None,
            &ctx(&s, SystemTime::now()),
            &mut IdentityState::default(),
            &mut Effects::default(),
        );
        assert_eq!(out.app_name, "Nmplol - Twitch");
        assert_eq!(out.identity.as_deref(), Some("ttv:nmplol"));
    }

    #[test]
    fn existing_generic_channel_upgrades_to_real_name_and_identity() {
        let prev = bare_channel("AudioStream", None, false);
        let a = app(1, Some(1), "Nmplol - Twitch");
        let s = snap(vec![]);
        let out = reconcile_existing(
            prev,
            &a,
            Some("ttv:nmplol".into()),
            &ctx(&s, SystemTime::now()),
            &mut IdentityState::default(),
            &mut Effects::default(),
        );
        assert_eq!(out.identity.as_deref(), Some("ttv:nmplol"));
        assert_eq!(out.app_name, "Nmplol - Twitch");
    }

    #[test]
    fn existing_channel_refuses_identity_already_worn_by_a_sibling() {
        // The raw name resolves to an identity another live stream maps to —
        // the lie, not this channel's own content.
        let prev = bare_channel("AudioStream", None, false);
        let a = app(1, Some(1), "Nmplol - Twitch");
        let s = snap(vec![]);
        let mut c = ctx(&s, SystemTime::now());
        c.identity_counts = [("ttv:nmplol".to_string(), 2)].into();
        let out = reconcile_existing(
            prev,
            &a,
            Some("ttv:nmplol".into()),
            &c,
            &mut IdentityState::default(),
            &mut Effects::default(),
        );
        assert_eq!(out.identity, None);
        assert_eq!(out.app_name, "AudioStream", "lie name not adopted");
    }

    #[test]
    fn departed_identity_recovered_only_when_unique_and_unworn() {
        let pid = 1;
        let now = SystemTime::now();
        let s = snap(vec![]);
        let mut st = IdentityState::default();
        st.departed.insert((pid, "kick:b".into()), now);
        // Unique departed identity → adopted.
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &s, now).map(|(k, _)| k)
                .as_deref(),
            Some("kick:b")
        );
        // Worn → refused.
        let worn: HashSet<String> = [String::from("kick:b")].into();
        assert_eq!(st.recover_departed_identity(pid, &worn, &s, now).map(|(k, _)| k), None);
        // A departure recorded THIS refresh outranks a merely-fresh one —
        // the same-batch replacement case, even with a ghost around.
        st.departed
            .insert((pid, "yt:ghost".into()), now - Duration::from_secs(5));
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &s, now).map(|(k, _)| k)
                .as_deref(),
            Some("kick:b"),
            "same-refresh departure beats a fresh ghost"
        );
        st.departed.remove(&(pid, "yt:ghost".to_string()));

        // Two FRESH departures (two tabs muted at once) → ambiguous, refused.
        st.departed.insert((pid, "ttv:c".into()), now);
        assert_eq!(st.recover_departed_identity(pid, &HashSet::new(), &s, now).map(|(k, _)| k), None);
        // A stale-but-valid departure (an old tab navigation) must not block
        // adopting the uniquely fresh one — the mute that just happened.
        st.departed
            .insert((pid, "ttv:c".into()), now - Duration::from_secs(60));
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &s, now).map(|(k, _)| k)
                .as_deref(),
            Some("kick:b")
        );
        // Expired entries don't count at all.
        st.departed.insert((pid, "ttv:c".into()), now - DEPARTED_TTL);
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &s, now).map(|(k, _)| k)
                .as_deref(),
            Some("kick:b")
        );
    }

    #[test]
    fn instant_departure_refused_when_session_table_names_another_departure() {
        // Observed 2026-08-24: a Ludwig tab and a sodapoppin tab both lost
        // their sink-inputs seconds apart, then ONE stream came back. Ludwig's
        // departure was the more recent, so the instant tier handed the new
        // stream ttv:ludwig — permanently, since a channel wearing an identity
        // dismisses its own generic "AudioStream" as noise. The session table
        // knew sodapoppin was what Firefox was actually playing.
        let pid = 1;
        let now = SystemTime::now();
        let ago = |s: u64| now - Duration::from_secs(s);
        let mut st = IdentityState::default();
        st.departed.insert((pid, "ttv:soda".into()), ago(5)); // outside INSTANT
        st.departed.insert((pid, "ttv:ludwig".into()), now); // inside INSTANT
        let sessions = snap(vec![
            row(pid, "ttv:ludwig", "Ludwig", ago(600)),
            row(pid, "ttv:soda", "sodapoppin", ago(30)),
        ]);
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &sessions, now).map(|(k, _)| k),
            None,
            "contradicted guess must be refused, not adopted"
        );

        // The pick IS the active session → no contradiction, adopt as before.
        let sessions = snap(vec![
            row(pid, "ttv:ludwig", "Ludwig", now),
            row(pid, "ttv:soda", "sodapoppin", ago(30)),
        ]);
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &sessions, now).map(|(k, _)| k)
                .as_deref(),
            Some("ttv:ludwig")
        );

        // A newer session that no live stream wears also vetoes, even though
        // it never departed: this is the streamer-switch (the new tab is what
        // is playing, the departure is the tab being left behind).
        let sessions = snap(vec![
            row(pid, "ttv:ludwig", "Ludwig", ago(600)),
            row(pid, "ttv:soda", "sodapoppin", ago(30)),
            row(pid, "ttv:switched", "Switched", now),
        ]);
        assert_eq!(
            st.recover_departed_identity(pid, &HashSet::new(), &sessions, now).map(|(k, _)| k),
            None,
            "a fresher unaccounted-for session vetoes the instant tier"
        );

        // ...but once a LIVE stream wears that newer session, it explains
        // itself and must not veto — this is the mute toggle where another
        // audible tab holds the active session, the case this tier exists for.
        let worn: HashSet<String> = [String::from("ttv:switched")].into();
        assert_eq!(
            st.recover_departed_identity(pid, &worn, &sessions, now).map(|(k, _)| k)
                .as_deref(),
            Some("ttv:ludwig"),
            "an identity worn by a live stream never vetoes"
        );
    }

    #[test]
    fn existing_generic_channel_recovers_identity_on_a_later_refresh() {
        // The unmute race: the channel was created as "AudioStream" before the
        // unmuted tab's session re-published. A later refresh (queued by the
        // watcher when the session lands) must re-identify it.
        let pid = 1;
        let sessions = snap(vec![row(
            pid,
            "kick:asmongold247",
            "Asmongold247 Stream - Watch Live on Kick",
            SystemTime::now(),
        )]);
        let mut prev = bare_channel("AudioStream", None, false);
        prev.pid = Some(pid);
        let a = app(1, Some(pid), "AudioStream");
        let out = reconcile_existing(
            prev,
            &a,
            None,
            &ctx(&sessions, SystemTime::now()),
            &mut IdentityState::default(),
            &mut Effects::default(),
        );
        assert_eq!(out.identity.as_deref(), Some("kick:asmongold247"));
        assert_eq!(out.app_name, "Asmongold247 Stream - Watch Live on Kick");
    }

    #[test]
    fn existing_generic_channel_never_recovers_a_worn_identity() {
        let pid = 1;
        let sessions = snap(vec![row(
            pid,
            "kick:asmongold247",
            "Asmongold247 Stream - Watch Live on Kick",
            SystemTime::now(),
        )]);
        let mut prev = bare_channel("AudioStream", None, false);
        prev.pid = Some(pid);
        let a = app(1, Some(pid), "AudioStream");
        let mut c = ctx(&sessions, SystemTime::now());
        c.recovery_worn = [String::from("kick:asmongold247")].into();
        let mut fx = Effects::default();
        let out = reconcile_existing(
            prev,
            &a,
            None,
            &c,
            &mut IdentityState::default(),
            &mut fx,
        );
        assert_eq!(out.identity, None);
        assert_eq!(out.app_name, "AudioStream");
        assert!(fx.poll_players, "an unresolved generic stream asks for a player poll");
    }

    #[test]
    fn new_stream_with_taken_identity_is_not_trusted() {
        // A brand-new sink-input wearing an identity a surviving channel
        // already owns must not duplicate it (recovery may rename it, but
        // never onto the taken identity).
        let a = app(9, Some(424_242), "Nmplol - Twitch");
        let s = snap(vec![]);
        let mut c = ctx(&s, SystemTime::now());
        c.recovery_worn = [String::from("ttv:nmplol")].into();
        c.channel_worn = c.recovery_worn.clone();
        let out = build_new(
            &a,
            Some("ttv:nmplol".into()),
            &c,
            &mut IdentityState::default(),
            &mut Effects::default(),
        );
        // Never a different identity either: adopting one would guess against
        // the stream's own self-identification. It waits under its reported
        // name for the wearer (usually its own dying husk) to free it.
        assert_eq!(out.identity, None);
        assert_eq!(out.app_name, "Nmplol - Twitch");
    }

    #[test]
    fn raw_claim_of_recently_departed_identity_is_deferred() {
        // Muting twitch+kick and unmuting in reverse order swapped slots: the
        // returning stream wears the OTHER muted tab's title (nothing live
        // contests it). A trusted-looking claim of a just-departed identity
        // must ride the confirmation window instead of adopting instantly —
        // and the window is GLOBAL per (pid, identity), so it survives the
        // returning stream churning through several uids (post-F5, per-channel
        // windows restarted endlessly and art never came back).
        let pid = 1;
        let now = SystemTime::now();
        let s = snap(vec![]);
        let mut st = IdentityState::default();
        st.departed
            .insert((pid, "kick:knut".into()), now - Duration::from_secs(30));
        let a = app(5, Some(pid), "Knut Stream - Watch Live on Kick");
        let mut fx = Effects::default();
        let out = build_new(&a, Some("kick:knut".into()), &ctx(&s, now), &mut st, &mut fx);
        assert_eq!(out.identity, None, "not adopted instantly");
        assert_eq!(out.app_name, "Knut Stream - Watch Live on Kick");
        assert!(fx.wake_after.is_some(), "a deferred claim schedules its confirming refresh");

        // The stream dies and a NEW generation (different uid) makes the same
        // claim after the window: the global claim confirms across uids.
        let later = now + SHIFT_CONFIRM;
        let b = app(6, Some(pid), "Knut Stream - Watch Live on Kick");
        let out2 = build_new(
            &b,
            Some("kick:knut".into()),
            &ctx(&s, later),
            &mut st,
            &mut Effects::default(),
        );
        assert_eq!(out2.identity.as_deref(), Some("kick:knut"));
    }

    #[test]
    fn reconcile_is_rank_stable_across_a_recreation() {
        // Two channels; the first's sink-input is recreated (new uid) and
        // returns wearing its own identity — it keeps slot 0.
        let pid = 1;
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let sessions = snap(vec![]);
        let mut st = IdentityState::default();

        let apps = vec![
            app(10, Some(pid), "Nmplol - Twitch"),
            app(11, Some(pid), "Knut Stream - Watch Live on Kick"),
        ];
        let fx = reconcile(
            &mut st,
            RefreshInput {
                prev: vec![],
                apps: &apps,
                sessions: &sessions,
                tabs: &TabBindings::new(),
                now: t0,
            },
        );
        let ids: Vec<_> = fx.channels.iter().map(|c| c.identity.clone()).collect();
        assert_eq!(
            ids,
            vec![Some("kick:knut".into()), Some("ttv:nmplol".into())],
            "brand-new channels land newest-first (reconcile order)"
        );

        // Twitch departs (in-browser mute)...
        let apps = vec![app(11, Some(pid), "Knut Stream - Watch Live on Kick")];
        let fx = reconcile(
            &mut st,
            RefreshInput {
                prev: fx.channels,
                apps: &apps,
                sessions: &sessions,
                tabs: &TabBindings::new(),
                now: t0 + Duration::from_millis(500),
            },
        );
        assert!(st.departed.contains_key(&(pid, "ttv:nmplol".into())));

        // ...and comes back as a generic stream: the instant-departure tier
        // re-identifies it and it takes its old slot (1) again instead of
        // jumping to the front as a "new" stream would.
        let apps = vec![
            app(11, Some(pid), "Knut Stream - Watch Live on Kick"),
            app(12, Some(pid), "AudioStream"),
        ];
        let fx = reconcile(
            &mut st,
            RefreshInput {
                prev: fx.channels,
                apps: &apps,
                sessions: &sessions,
                tabs: &TabBindings::new(),
                now: t0 + Duration::from_millis(900),
            },
        );
        let got: Vec<_> = fx
            .channels
            .iter()
            .map(|c| (c.uid, c.identity.clone()))
            .collect();
        assert_eq!(
            got,
            vec![(11, Some("kick:knut".into())), (12, Some("ttv:nmplol".into()))]
        );
        assert!(!st.departed.contains_key(&(pid, "ttv:nmplol".into())));
    }
}
