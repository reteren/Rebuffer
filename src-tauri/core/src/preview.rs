//! Link previews: asking the site that owns a URL what it points at.
//!
//! OWNER: this module is the only place in the crate that makes an outbound
//! request. That is deliberate and worth keeping true. A clipboard manager sees
//! everything you copy, so every link it looks up is a link it has told someone
//! else about — which is why nothing here runs unless `privacy.linkPreviews` is
//! on, and why only hosts we recognise are ever contacted.
//!
//! Today that means two sites. YouTube, through its public oEmbed endpoint: no
//! key, no quota, no account. GitHub, which has no oEmbed: the page itself is
//! read for its Open Graph title and card picture, and the picture is fetched
//! only from GitHub's own image hosts. Either way the URL goes only to the site
//! it already points at, which sees it in full the moment the link is opened.

use std::io::Read;
use std::time::Duration;

use ureq::tls::{RootCerts, TlsConfig, TlsProvider};
use ureq::Agent;

use crate::error::{AppError, AppResult};

/// oEmbed replies are a few hundred bytes. Anything near this cap is not an
/// answer to our question.
const METADATA_LIMIT: u64 = 64 * 1024;

/// How much of a GitHub page is read for its `<meta>` tags. They sit near the
/// top of `<head>`; the rest of a large page is never downloaded.
const PAGE_LIMIT: u64 = 512 * 1024;

/// Preview thumbnails are ~20 KB JPEGs. The cap is what we refuse to download,
/// not what we expect.
const THUMBNAIL_LIMIT: u64 = 4 * 1024 * 1024;

/// Short on purpose. A preview is a nicety; a request that has not answered in
/// ten seconds has already failed at being one.
const TIMEOUT: Duration = Duration::from_secs(10);

/// What a link turned out to be. The thumbnail is separate from the title
/// because either can arrive without the other, and a title alone is already
/// most of the value.
#[derive(Debug, Clone)]
pub struct LinkPreview {
    pub title: String,
    pub thumbnail: Option<Vec<u8>>,
}

/// Whether this URL is one we are willing to look up. Host-only: no attempt to
/// parse out a video id, because oEmbed takes the whole URL and every shape
/// YouTube hands out (`watch?v=`, `youtu.be/`, `/shorts/`, `/embed/`) then
/// works without this having to know about it.
pub fn is_supported(url: &str) -> bool {
    site_of(url).is_some()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Site {
    YouTube,
    GitHub,
}

fn site_of(url: &str) -> Option<Site> {
    match host_of(url).as_deref()? {
        "youtube.com" | "youtu.be" | "youtube-nocookie.com" => Some(Site::YouTube),
        "github.com" => Some(Site::GitHub),
        _ => None,
    }
}

/// The registrable host of an absolute http(s) URL, lowercased and with the
/// subdomains YouTube serves the same content on folded away. `None` for
/// anything that is not plainly an http(s) URL — a relative path, a `file:`,
/// or something we should not be guessing about.
fn host_of(url: &str) -> Option<String> {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))?;
    let authority = rest.split(['/', '?', '#']).next()?;
    // Userinfo before the last '@', port after the first ':' of what is left.
    let host = authority.rsplit('@').next()?.split(':').next()?;
    if host.is_empty() {
        return None;
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    for prefix in ["www.", "m.", "music.", "gaming."] {
        if let Some(bare) = host.strip_prefix(prefix) {
            return Some(bare.to_string());
        }
    }
    Some(host)
}

/// Looks the link up and returns what the site said about it. Only ever called
/// for a URL `is_supported` accepted.
pub fn fetch(url: &str) -> AppResult<LinkPreview> {
    match site_of(url) {
        Some(Site::YouTube) => fetch_youtube(url),
        Some(Site::GitHub) => fetch_github(url),
        None => Err(AppError::Net("not a site we look links up on".into())),
    }
}

fn fetch_youtube(url: &str) -> AppResult<LinkPreview> {
    let agent = agent();
    let endpoint = format!(
        "https://www.youtube.com/oembed?url={}&format=json",
        urlencoding::encode(url)
    );

    let body = agent
        .get(&endpoint)
        .call()
        .map_err(net)?
        .body_mut()
        .with_config()
        .limit(METADATA_LIMIT)
        .read_to_string()
        .map_err(net)?;

    let json: serde_json::Value = serde_json::from_str(&body)?;
    let title = json
        .get("title")
        .and_then(|t| t.as_str())
        .unwrap_or_default()
        .trim()
        .to_string();
    if title.is_empty() {
        return Err(AppError::Net("the reply carried no title".into()));
    }

    // A missing thumbnail is not a failed preview: the title is the part the
    // user asked for, and a card with a name and no picture is still better
    // than a bare hostname.
    let thumbnail =
        json.get("thumbnail_url")
            .and_then(|t| t.as_str())
            .and_then(|u| match download(&agent, u) {
                Ok(bytes) => Some(bytes),
                Err(e) => {
                    tracing::debug!("link preview: thumbnail for {url} not fetched: {e}");
                    None
                }
            });

    Ok(LinkPreview { title, thumbnail })
}

fn fetch_github(url: &str) -> AppResult<LinkPreview> {
    let agent = agent();
    let mut page = Vec::new();
    agent
        .get(url)
        .header("Accept", "text/html")
        .call()
        .map_err(net)?
        .body_mut()
        .as_reader()
        .take(PAGE_LIMIT)
        .read_to_end(&mut page)
        .map_err(|e| AppError::Net(e.to_string()))?;
    let html = String::from_utf8_lossy(&page);
    let found =
        github_page_meta(&html).ok_or_else(|| AppError::Net("the page carried no title".into()))?;

    let thumbnail = found
        .image
        .filter(|u| is_github_image_host(u))
        .and_then(|u| match download(&agent, &u) {
            Ok(bytes) => Some(bytes),
            Err(e) => {
                tracing::debug!("link preview: card picture for {url} not fetched: {e}");
                None
            }
        });
    Ok(LinkPreview {
        title: found.title,
        thumbnail,
    })
}

struct PageMeta {
    title: String,
    image: Option<String>,
}

/// The title and card picture a GitHub page announces: `og:title` (falling
/// back to `<title>`), without the "GitHub - " every repository page leads
/// with, and `og:image`.
fn github_page_meta(html: &str) -> Option<PageMeta> {
    let mut og_title = None;
    let mut og_image = None;
    let mut rest = html;
    while let Some(start) = find_ci(rest, "<meta") {
        let tag = &rest[start..];
        let end = tag.find('>').unwrap_or(tag.len());
        let attrs = &tag[5..end];
        let key = attr(attrs, "property").or_else(|| attr(attrs, "name"));
        if let (Some(key), Some(content)) = (key, attr(attrs, "content")) {
            match key.to_ascii_lowercase().as_str() {
                "og:title" if og_title.is_none() => og_title = Some(content),
                "og:image" if og_image.is_none() => og_image = Some(content),
                _ => {}
            }
        }
        rest = &tag[end..];
    }
    let title = og_title.or_else(|| {
        let open = find_ci(html, "<title")?;
        let after = &html[open..];
        let body = &after[after.find('>')? + 1..];
        Some(body[..find_ci(body, "</title")?].to_string())
    })?;
    let title = decode_entities(&title);
    let title = title.trim();
    let title = title.strip_prefix("GitHub - ").unwrap_or(title).trim();
    if title.is_empty() {
        return None;
    }
    Some(PageMeta {
        title: title.to_string(),
        image: og_image.map(|u| decode_entities(&u)),
    })
}

/// GitHub's card pictures live on its own image hosts. A page that pointed
/// anywhere else would have us contact a host the user never linked to.
fn is_github_image_host(url: &str) -> bool {
    if !url.starts_with("https://") {
        return false;
    }
    host_of(url).is_some_and(|h| {
        ["githubassets.com", "githubusercontent.com", "github.com"]
            .iter()
            .any(|d| h == *d || h.ends_with(&format!(".{d}")))
    })
}

fn find_ci(haystack: &str, needle: &str) -> Option<usize> {
    let n = needle.len();
    haystack
        .as_bytes()
        .windows(n)
        .position(|w| w.eq_ignore_ascii_case(needle.as_bytes()))
}

/// One attribute's value from the inside of a tag, quoted either way.
fn attr(attrs: &str, name: &str) -> Option<String> {
    let mut rest = attrs;
    loop {
        let at = find_ci(rest, name)?;
        let boundary_ok = rest[..at]
            .chars()
            .next_back()
            .is_none_or(|c| c.is_ascii_whitespace());
        let after = rest[at + name.len()..].trim_start();
        if boundary_ok {
            if let Some(value) = after.strip_prefix('=') {
                let value = value.trim_start();
                let quote = value.chars().next()?;
                if quote == '"' || quote == '\'' {
                    let inner = &value[1..];
                    return Some(inner[..inner.find(quote)?].to_string());
                }
                let end = value
                    .find(|c: char| c.is_ascii_whitespace() || c == '/')
                    .unwrap_or(value.len());
                return Some(value[..end].to_string());
            }
        }
        rest = &rest[at + name.len()..];
    }
}

/// The entities a page title actually carries; anything else stays as written.
fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        let tail = &rest[amp..];
        let decoded = tail.find(';').filter(|&semi| semi <= 10).and_then(|semi| {
            let name = &tail[1..semi];
            let ch = match name {
                "amp" => Some('&'),
                "lt" => Some('<'),
                "gt" => Some('>'),
                "quot" => Some('"'),
                "apos" => Some('\''),
                "nbsp" => Some('\u{a0}'),
                _ => {
                    let num = name.strip_prefix('#')?;
                    let code = match num.strip_prefix(['x', 'X']) {
                        Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                        None => num.parse().ok()?,
                    };
                    char::from_u32(code)
                }
            }?;
            Some((ch, semi))
        });
        match decoded {
            Some((ch, semi)) => {
                out.push(ch);
                rest = &tail[semi + 1..];
            }
            None => {
                out.push('&');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn download(agent: &Agent, url: &str) -> AppResult<Vec<u8>> {
    agent
        .get(url)
        .call()
        .map_err(net)?
        .body_mut()
        .with_config()
        .limit(THUMBNAIL_LIMIT)
        .read_to_vec()
        .map_err(net)
}

/// A fresh agent per lookup. Previews are rare and unbatched, so a pooled
/// connection would only be a socket held open against a third party between
/// two copies that may be hours apart.
fn agent() -> Agent {
    Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .user_agent("Rebuffer")
        .tls_config(
            TlsConfig::builder()
                // ureq never picks native-tls up on its own, even as the only
                // backend compiled in. Schannel is the right one here: it is
                // already on every Windows box, needs no build toolchain, and
                // trusts what the machine trusts — including a corporate proxy
                // the user cannot opt out of.
                .provider(TlsProvider::NativeTls)
                .root_certs(RootCerts::PlatformVerifier)
                .build(),
        )
        .build()
        .into()
}

fn net(e: ureq::Error) -> AppError {
    AppError::Net(e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The only test here that leaves the machine, so it does not run by
    /// default: `cargo test -- --ignored a_real_youtube_link`. Run it when the
    /// endpoint or the TLS stack is in doubt; everything else about the
    /// feature is exercised without a network.
    #[test]
    #[ignore = "hits youtube.com"]
    fn a_real_youtube_link_comes_back_with_a_title_and_a_picture() {
        let p = fetch("https://www.youtube.com/watch?v=dQw4w9WgXcQ")
            .unwrap_or_else(|e| panic!("lookup failed: {e}"));
        assert!(!p.title.is_empty(), "no title");
        let bytes = p.thumbnail.expect("no thumbnail");
        assert!(bytes.len() > 1000, "thumbnail is {} bytes", bytes.len());
        assert!(
            image::load_from_memory(&bytes).is_ok(),
            "the thumbnail is not a decodable image"
        );
        println!("title: {} ({} thumbnail bytes)", p.title, bytes.len());
    }

    /// Leaves the machine like the YouTube one: `cargo test -- --ignored a_real_github_link`.
    #[test]
    #[ignore = "hits github.com"]
    fn a_real_github_link_comes_back_with_a_title_and_a_picture() {
        let p = fetch("https://github.com/rust-lang/rust")
            .unwrap_or_else(|e| panic!("lookup failed: {e}"));
        assert!(p.title.contains("rust-lang/rust"), "title: {}", p.title);
        let bytes = p.thumbnail.expect("no card picture");
        assert!(
            image::load_from_memory(&bytes).is_ok(),
            "the card picture is not a decodable image"
        );
        println!("title: {} ({} picture bytes)", p.title, bytes.len());
    }

    #[test]
    fn a_github_page_gives_its_open_graph_title_and_picture() {
        let html = r#"<html><head><title>GitHub - x/y: old</title>
            <meta name="description" content="nope">
            <meta property="og:image" content="https://opengraph.githubassets.com/abc/x/y" /><meta property="og:image:alt" content="alt">
            <META property='og:title' content='GitHub - x/y: Tools &amp; &quot;things&quot; &#x27;here&#39;'>
            </head>"#;
        let m = github_page_meta(html).expect("meta");
        assert_eq!(m.title, "x/y: Tools & \"things\" 'here'");
        assert_eq!(
            m.image.as_deref(),
            Some("https://opengraph.githubassets.com/abc/x/y")
        );
    }

    #[test]
    fn a_github_page_without_open_graph_falls_back_to_its_title() {
        let m = github_page_meta("<head><title>\n  Issues · x/y\n</title></head>").expect("meta");
        assert_eq!(m.title, "Issues · x/y");
        assert!(m.image.is_none());
        assert!(github_page_meta("<head></head>").is_none());
    }

    #[test]
    fn card_pictures_come_only_from_github_hosts() {
        assert!(is_github_image_host(
            "https://opengraph.githubassets.com/a/b"
        ));
        assert!(is_github_image_host(
            "https://avatars.githubusercontent.com/u/1"
        ));
        assert!(is_github_image_host(
            "https://repository-images.githubusercontent.com/1/2"
        ));
        assert!(!is_github_image_host("http://opengraph.githubassets.com/a"));
        assert!(!is_github_image_host(
            "https://githubassets.com.evil.example/a"
        ));
        assert!(!is_github_image_host("https://evilgithubusercontent.com/a"));
    }

    #[test]
    fn only_youtube_and_github_hosts_are_ever_contacted() {
        for url in [
            "https://www.youtube.com/watch?v=dQw4w9WgXcQ&list=PLabc&index=7",
            "http://youtube.com/watch?v=x",
            "https://m.youtube.com/watch?v=x",
            "https://music.youtube.com/watch?v=x",
            "https://youtu.be/dQw4w9WgXcQ?si=abc",
            "https://www.youtube.com/shorts/tPEE9ZwTmy0",
            "https://www.youtube-nocookie.com/embed/x",
            "https://WWW.YouTube.COM/watch?v=x",
            "https://www.youtube.com:443/watch?v=x",
            "https://github.com/rust-lang/rust",
            "https://www.github.com/x/y/issues/1",
        ] {
            assert!(is_supported(url), "should be looked up: {url}");
        }

        for url in [
            // Neighbours that are emphatically not YouTube. The last two are
            // the reason this matches on a parsed host and not on `contains`.
            "https://google.com/search?q=youtube.com",
            "https://vimeo.com/12345",
            "https://youtube.com.evil.example/watch?v=x",
            "https://evil.example/?youtube.com/watch?v=x",
            "https://user@evil.example/youtu.be",
            "file:///C:/youtube.com/watch",
            "https://github.com.evil.example/x/y",
            "https://gist.github.io/x",
            "youtube.com/watch?v=x",
            "not a url at all",
            "",
        ] {
            assert!(!is_supported(url), "should be left alone: {url}");
        }
    }
}
