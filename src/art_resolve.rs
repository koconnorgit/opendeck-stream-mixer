//! Deterministic, identity-keyed art fetching — phase 2 of
//! `docs/mpris-subscription-design.md`.
//!
//! When a channel's identity is known but the browser never published art for
//! it (or the session predates the plugin), the art can be fetched from the
//! site directly: YouTube video thumbnails by video id, Twitch streamer
//! avatars by login. Art must always be the avatar or content thumbnail —
//! NEVER a live-stream screenshot (user decision 2026-07-04; the preview-CDN
//! fallback was shipped and rejected on sight).
//!
//! The Twitch avatar URL is read from the channel's own page: its `og:image`
//! tag (there for link previews) names the profile image, so only twitch.tv
//! and its image CDN are contacted (2026-12-04). decapi.me — a third-party,
//! no-auth resolver, the only source before that — remains as the fallback
//! for when the page yields nothing usable. Twitch's own avatar API (Helix)
//! needs a registered key. Kick is NOT handled here; `kick.rs` owns that
//! fetch, keyed by slug, and uses the same page-first approach.
//!
//! Same cache/backoff state machine and curl transport as `kick.rs` (see its
//! module docs for why curl-the-binary). Images are center-cropped square so
//! 16:9 thumbnails don't letterbox on the LCD tile.

use std::collections::HashMap;
use std::io::Cursor;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

/// How long to sit on a failed fetch before retrying that identity (offline
/// Twitch channels 404 their preview; don't hammer the CDN).
const FAILURE_BACKOFF: Duration = Duration::from_secs(300);

pub enum ArtState {
    Ready(Arc<Vec<u8>>),
    /// Fetch in flight; a refresh is nudged when it lands.
    Pending,
    /// No fetcher for this identity, or recently failed.
    Unavailable,
}

enum Entry {
    Fetching,
    Ready(Arc<Vec<u8>>),
    Failed(Instant),
}

static CACHE: LazyLock<Mutex<HashMap<String, Entry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Whether an identity key has a deterministic fetcher here.
fn has_fetcher(key: &str) -> bool {
    key.starts_with("yt:") || key.starts_with("ttv:")
}

/// The address in a page's `og:image` tag — the picture a site offers for
/// link previews, which on a Twitch or Kick channel page is the streamer's
/// avatar. Hand-rolled like `kick::extract_profile_pic`: one tag out of a
/// few hundred KB of markup doesn't warrant an HTML parser.
pub(crate) fn og_image(html: &str) -> Option<String> {
    let mut from = 0;
    while let Some(at) = html[from..].find("og:image\"").map(|i| i + from) {
        from = at + 1;
        // The attribute sits in a <meta …> tag; `content` may come before or after it.
        let (Some(open), Some(close)) = (html[..at].rfind('<'), html[at..].find('>')) else {
            continue;
        };
        let tag = &html[open..at + close];
        if !tag.starts_with("<meta") {
            continue;
        }
        let Some(value) = tag.find("content=\"").map(|i| &tag[i + 9..]) else { continue };
        let Some(end) = value.find('"') else { continue };
        let url = value[..end].replace("&amp;", "&");
        if url.starts_with("https://") {
            return Some(url);
        }
    }
    None
}

/// The avatar address a channel page advertises, if `accept` recognises it
/// as an avatar. Sites could repoint `og:image` at a stream preview some day;
/// the check keeps that from ever reaching the deck (see the rule above).
pub(crate) fn page_avatar_url(page: &str, accept: fn(&str) -> bool) -> Option<String> {
    let html = crate::kick::curl_get(page)?;
    og_image(&String::from_utf8_lossy(&html)).filter(|url| accept(url))
}

/// Twitch profile images live under `jtv_user_pictures` (or the default-
/// picture folder) and are named `…profile_image…`; stream previews are
/// `previews-ttv/live_user_…`.
fn is_twitch_avatar(url: &str) -> bool {
    url.starts_with("https://static-cdn.jtvnw.net/") && url.contains("profile_image")
}

/// decapi answers with the avatar URL as plain text (or an error sentence,
/// e.g. "User not found"). Only a clean single-token https URL is trusted.
fn parse_decapi_avatar(resp: &[u8]) -> Option<String> {
    let s = std::str::from_utf8(resp).ok()?.trim();
    (s.starts_with("https://") && !s.contains(char::is_whitespace)).then(|| s.to_string())
}

/// Blocking: resolve an identity to raw image bytes.
fn fetch_art_bytes(key: &str) -> Option<Vec<u8>> {
    if let Some(id) = key.strip_prefix("yt:") {
        // The video thumbnail (what the user sees in search/suggestions).
        return crate::kick::curl_get(&format!("https://i.ytimg.com/vi/{id}/mqdefault.jpg"));
    }
    if let Some(login) = key.strip_prefix("ttv:") {
        // The streamer avatar — two hops: the channel page names the avatar
        // URL, then the image itself.
        let from_page = page_avatar_url(&format!("https://www.twitch.tv/{login}"), is_twitch_avatar)
            .and_then(|url| crate::kick::curl_get(&url));
        if from_page.is_some() {
            return from_page;
        }
        println!("ART-RESOLVE {key}: no avatar from the channel page, falling back to decapi");
        let resp = crate::kick::curl_get(&format!("https://decapi.me/twitch/avatar/{login}"))?;
        let url = parse_decapi_avatar(&resp)?;
        return crate::kick::curl_get(&url);
    }
    None
}

/// Look up (or start fetching) art for an identity key. Non-blocking: a cold
/// key kicks off a background fetch and reports `Pending`; the completed fetch
/// nudges a refresh so the mixer re-renders with the result.
pub fn resolve(key: &str) -> ArtState {
    if !has_fetcher(key) {
        return ArtState::Unavailable;
    }
    let mut cache = CACHE.lock().unwrap();
    match cache.get(key) {
        Some(Entry::Ready(bytes)) => ArtState::Ready(bytes.clone()),
        Some(Entry::Fetching) => ArtState::Pending,
        Some(Entry::Failed(at)) if at.elapsed() < FAILURE_BACKOFF => ArtState::Unavailable,
        _ => {
            cache.insert(key.to_string(), Entry::Fetching);
            spawn_fetch(key.to_string());
            ArtState::Pending
        }
    }
}

/// Fetch one identity's art off-thread, cache the result, and queue a
/// (debounced, panic-guarded) refresh so the mixer picks it up.
fn spawn_fetch(key: String) {
    tokio::spawn(async move {
        let fetch_key = key.clone();
        let started = Instant::now();
        let fetched = tokio::task::spawn_blocking(move || fetch_square_png(&fetch_key))
            .await
            .unwrap_or(None);
        {
            let mut cache = CACHE.lock().unwrap();
            let entry = match &fetched {
                Some(bytes) => Entry::Ready(Arc::new(bytes.clone())),
                None => Entry::Failed(Instant::now()),
            };
            cache.insert(key.clone(), entry);
        }
        println!(
            "[{}] ART-RESOLVE {key}: {} after {}ms",
            crate::utils::log_ts(std::time::SystemTime::now()),
            fetched.as_ref().map(|b| format!("{}KB", b.len() / 1024)).unwrap_or("failed".into()),
            started.elapsed().as_millis()
        );
        crate::audio::pulse::pulse_monitor::request_refresh();
    });
}

/// Blocking: fetch an identity's image, center-crop it square, re-encode as
/// PNG (the icon pipeline treats art as PNG, incl. the grayscale-on-mute step).
fn fetch_square_png(key: &str) -> Option<Vec<u8>> {
    let bytes = fetch_art_bytes(key)?;
    let img = image::load_from_memory(&bytes).ok()?;
    square_png(img)
}

fn square_png(img: image::DynamicImage) -> Option<Vec<u8>> {
    use image::GenericImageView;
    let (w, h) = img.dimensions();
    if w == 0 || h == 0 {
        return None;
    }
    let side = w.min(h);
    let img = img.crop_imm((w - side) / 2, (h - side) / 2, side, side);
    let mut buf = Cursor::new(Vec::new());
    img.write_to(&mut buf, image::ImageFormat::Png).ok()?;
    Some(buf.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn og_image_is_read_from_the_meta_tag_in_either_attribute_order() {
        let twitch = r#"<head><meta property="og:image:width" content="300"/><meta property="og:image" content="https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png"/><title>x</title>"#;
        assert_eq!(
            og_image(twitch).as_deref(),
            Some("https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png")
        );
        let reversed = r#"<meta content="https://files.kick.com/images/user/1/profile_image/a.webp?x=1&amp;y=2" property="og:image">"#;
        assert_eq!(
            og_image(reversed).as_deref(),
            Some("https://files.kick.com/images/user/1/profile_image/a.webp?x=1&y=2")
        );
        assert_eq!(og_image("<html><head><title>no tags</title></head></html>"), None);
        // The words in running text, or a non-https value, are not an image address.
        assert_eq!(og_image(r#"<p>set "og:image" like so</p>"#), None);
        assert_eq!(og_image(r#"<meta property="og:image" content="/relative.png">"#), None);
    }

    #[test]
    fn only_profile_images_count_as_twitch_avatars() {
        assert!(is_twitch_avatar(
            "https://static-cdn.jtvnw.net/jtv_user_pictures/860047bb-profile_image-300x300.png"
        ));
        assert!(is_twitch_avatar(
            "https://static-cdn.jtvnw.net/user-default-pictures-uv/75305d54-profile_image-300x300.png"
        ));
        // A stream preview must never be shown as channel art.
        assert!(!is_twitch_avatar(
            "https://static-cdn.jtvnw.net/previews-ttv/live_user_ludwig-1280x720.jpg"
        ));
        assert!(!is_twitch_avatar("https://example.com/profile_image.png"));
    }

    // Live check of the channel-page route (needs network + curl). Run with:
    //   cargo test -- --ignored --nocapture live_page_avatars
    #[test]
    #[ignore]
    fn live_page_avatars() {
        let url = page_avatar_url("https://www.twitch.tv/ludwig", is_twitch_avatar)
            .expect("twitch channel page should advertise an avatar");
        println!("twitch page avatar: {url}");
        let png = fetch_square_png("ttv:ludwig").expect("avatar should download and decode");
        println!("twitch avatar: {} bytes", png.len());
        assert!(png.len() > 1000);
    }

    #[test]
    fn fetchers_by_identity() {
        assert!(has_fetcher("yt:eAz9dcpAz-Q"));
        assert!(has_fetcher("ttv:nmplol"));
        // Kick is owned by kick.rs; generic web has no fetcher.
        assert!(!has_fetcher("kick:xqc"));
        assert!(!has_fetcher("web:reddit.com:r/livestreamfail"));
    }

    #[test]
    fn decapi_avatar_url_parsed_and_errors_rejected() {
        assert_eq!(
            parse_decapi_avatar(
                b"https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png\n"
            )
            .as_deref(),
            Some("https://static-cdn.jtvnw.net/jtv_user_pictures/abc-profile_image-300x300.png")
        );
        assert_eq!(parse_decapi_avatar(b"User not found"), None);
        assert_eq!(parse_decapi_avatar(b""), None);
    }

    // Live check against decapi + Twitch's CDN (needs network + curl). Run with:
    //   cargo test -- --ignored --nocapture live_fetch_twitch_avatar
    #[test]
    #[ignore]
    fn live_fetch_twitch_avatar() {
        let png = fetch_square_png("ttv:nmplol").expect("expected an avatar");
        let img = image::load_from_memory(&png).expect("decodes as PNG");
        use image::GenericImageView;
        let (w, h) = img.dimensions();
        println!("avatar: {} bytes, {}x{}", png.len(), w, h);
        assert_eq!(w, h, "avatar is square");
    }

    #[test]
    fn square_crop_takes_center_of_wide_image() {
        use image::GenericImageView;
        // 32x18 (16:9-ish) → 18x18 centered.
        let wide = image::DynamicImage::new_rgba8(32, 18);
        let png = square_png(wide).expect("crop+encode succeeds");
        let out = image::load_from_memory(&png).unwrap();
        assert_eq!(out.dimensions(), (18, 18));
    }
}
