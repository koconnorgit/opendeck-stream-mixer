//! Audio-session continuity across plugin restarts.
//!
//! A volume memory preset belongs to one audio session (see `memory`): it is
//! dropped when the mixer runs out of sources. The plugin being reloaded, or
//! OpenDeck restarting, does not end that session; the same streams are still
//! playing. This module lets a restarted plugin recognise that and carry on
//! in the same session instead of starting a new one.
//!
//! After every refresh the plugin notes, in a small file under
//! `$XDG_RUNTIME_DIR`, the session's epoch, which audio server instance it is
//! talking to, and which channels the mixer holds. At startup the session is
//! resumed only when it provably never ended:
//!
//!  - the audio server is the same instance (its cookie matches), so the
//!    recorded indices mean what they meant; and
//!  - at least one recorded channel is still in the mixer. Indices are not
//!    reused within a server instance, so a survivor shows the mixer never
//!    emptied while the plugin was away.
//!
//! Anything else is a new session, exactly as before: a reboot or logout
//! (the runtime directory is wiped), an audio server restart, every source
//! having stopped in the meantime, or no note at all.

use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionNote {
    /// The memory epoch of the session (see `memory::EPOCH`).
    pub epoch: u64,
    /// The audio server instance's cookie.
    pub server: u32,
    /// The mixer's channels: `s<index>` for a stream, `d<index>` for a device.
    pub channels: Vec<String>,
}

/// The key a mixer channel is noted under.
pub fn channel_key(uid: u32, is_device: bool) -> String {
    format!("{}{uid}", if is_device { 'd' } else { 's' })
}

/// Whether the session in `note` is still the one running now.
pub fn continues(note: &SessionNote, server: Option<u32>, channels: &[String]) -> bool {
    server == Some(note.server) && note.channels.iter().any(|c| channels.contains(c))
}

fn path() -> Option<PathBuf> {
    // No runtime directory, no continuity: every start is a new session.
    Some(PathBuf::from(std::env::var_os("XDG_RUNTIME_DIR")?).join("stream-mixer/session.json"))
}

/// The note left by the plugin's previous run, if any.
pub fn load() -> Option<SessionNote> {
    serde_json::from_str(&std::fs::read_to_string(path()?).ok()?).ok()
}

/// What was last written, so a steady mixer costs no disk writes.
static LAST_SAVED: Mutex<Option<SessionNote>> = Mutex::new(None);

/// Record the session as it stands. Cheap to call after every refresh.
pub fn save(note: SessionNote) {
    let mut last = LAST_SAVED.lock().unwrap_or_else(|p| p.into_inner());
    if last.as_ref() == Some(&note) {
        return;
    }
    let Some(path) = path() else { return };
    let written = (|| {
        std::fs::create_dir_all(path.parent()?).ok()?;
        // Written whole or not at all, so a kill mid-write can't leave a
        // half note that reads as a different session.
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string(&note).ok()?).ok()?;
        std::fs::rename(&tmp, &path).ok()
    })();
    if written.is_some() {
        *last = Some(note);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn note(server: u32, channels: &[&str]) -> SessionNote {
        SessionNote { epoch: 7, server, channels: channels.iter().map(|c| c.to_string()).collect() }
    }

    fn live(channels: &[&str]) -> Vec<String> {
        channels.iter().map(|c| c.to_string()).collect()
    }

    #[test]
    fn a_surviving_channel_on_the_same_server_continues_the_session() {
        let n = note(11, &["s40", "s41"]);
        // One stream closed and another opened while the plugin was away;
        // s41 never stopped, so the mixer never emptied.
        assert!(continues(&n, Some(11), &live(&["s41", "s57"])));
    }

    #[test]
    fn nothing_surviving_is_a_new_session() {
        let n = note(11, &["s40", "s41"]);
        assert!(!continues(&n, Some(11), &live(&["s57", "s58"])));
        assert!(!continues(&n, Some(11), &live(&[])));
        // The plugin stopped while the mixer was already empty.
        assert!(!continues(&note(11, &[]), Some(11), &live(&["s57"])));
    }

    #[test]
    fn another_server_instance_is_a_new_session_even_if_indices_match() {
        // After an audio server restart indices start over, so s40 is a
        // different stream that happens to share the number.
        let n = note(11, &["s40"]);
        assert!(!continues(&n, Some(12), &live(&["s40"])));
        assert!(!continues(&n, None, &live(&["s40"])));
    }

    #[test]
    fn a_stream_and_a_device_with_the_same_index_are_different_channels() {
        assert_ne!(channel_key(40, false), channel_key(40, true));
        let n = note(11, &[&channel_key(40, true)]);
        assert!(!continues(&n, Some(11), &[channel_key(40, false)]));
    }
}
