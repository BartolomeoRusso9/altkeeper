//! App sources in the AltStore format: a JSON document listing apps and their IPA download URLs.
//!
//! The list of added sources is kept per device profile in `state/sources.json`. Sources are
//! fetched by the server, never by the browser, and the IPA URL is always taken from the fetched
//! source: the dashboard only names the source and the app's bundle ID.

use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const SOURCES_FILE: &str = "state/sources.json";
/// A source document is a small JSON file; refuse anything absurd.
const MAX_SOURCE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_SOURCES: usize = 50;
const MAX_APPS_PER_SOURCE: usize = 2000;
const CACHE_TTL: Duration = Duration::from_secs(10 * 60);

/// A source the user added.
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedSource {
    pub url: String,
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub added_at: u64,
}

/// An app as offered by a source, already reduced to its latest version.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SourceApp {
    pub name: String,
    pub bundle_id: String,
    pub developer: String,
    pub subtitle: String,
    pub description: String,
    pub icon_url: Option<String>,
    pub version: String,
    pub size: Option<u64>,
    #[serde(skip)]
    pub download_url: String,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct SourceInfo {
    pub name: String,
    pub identifier: String,
    pub icon_url: Option<String>,
    pub apps: Vec<SourceApp>,
}

// ---------------------------------------------------------------------------------------------
// AltStore source format
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawSource {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    identifier: Option<String>,
    #[serde(default, rename = "iconURL")]
    icon_url: Option<String>,
    #[serde(default)]
    apps: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawApp {
    name: String,
    bundle_identifier: String,
    #[serde(default)]
    developer_name: Option<String>,
    #[serde(default)]
    subtitle: Option<String>,
    #[serde(default)]
    localized_description: Option<String>,
    #[serde(default, rename = "iconURL")]
    icon_url: Option<String>,
    #[serde(default)]
    versions: Vec<RawVersion>,
    // Legacy (pre-1.x) single-version fields.
    #[serde(default)]
    version: Option<String>,
    #[serde(default, rename = "downloadURL")]
    download_url: Option<String>,
    #[serde(default)]
    size: Option<serde_json::Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawVersion {
    #[serde(default)]
    version: Option<String>,
    #[serde(rename = "downloadURL")]
    download_url: String,
    #[serde(default)]
    size: Option<serde_json::Value>,
}

fn size_of(value: Option<&serde_json::Value>) -> Option<u64> {
    value.and_then(|v| v.as_u64().or_else(|| v.as_f64().map(|f| f.max(0.0) as u64)))
}

fn clean(s: Option<String>, max_chars: usize) -> String {
    s.unwrap_or_default()
        .chars()
        .filter(|c| !c.is_control() || *c == '\n')
        .take(max_chars)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Only https URLs are accepted for sources, icons and downloads.
pub fn validate_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw.trim()).map_err(|_| "The URL is not valid.".to_string())?;
    if url.scheme() != "https" {
        return Err("Only https:// URLs are supported.".into());
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err("The URL has no host.".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("URLs with credentials are not supported.".into());
    }
    Ok(url)
}

/// Parses an AltStore source. Apps without a valid https download are skipped, not fatal.
pub fn parse_source(bytes: &[u8]) -> Result<SourceInfo, String> {
    let raw: RawSource = serde_json::from_slice(bytes)
        .map_err(|e| format!("This is not an AltStore source: {e}"))?;
    let mut apps = Vec::new();
    for value in raw.apps.into_iter().take(MAX_APPS_PER_SOURCE) {
        let Ok(app) = serde_json::from_value::<RawApp>(value) else {
            continue;
        };
        // AltStore lists the newest version first.
        let (version, download_url, size) = match app.versions.into_iter().next() {
            Some(v) => (v.version, v.download_url, size_of(v.size.as_ref())),
            None => match app.download_url {
                Some(url) => (app.version, url, size_of(app.size.as_ref())),
                None => continue,
            },
        };
        if validate_url(&download_url).is_err() {
            continue;
        }
        let bundle_id = clean(Some(app.bundle_identifier), 200);
        if bundle_id.is_empty() {
            continue;
        }
        apps.push(SourceApp {
            name: clean(Some(app.name), 100),
            bundle_id,
            developer: clean(app.developer_name, 100),
            subtitle: clean(app.subtitle, 200),
            description: clean(app.localized_description, 2000),
            icon_url: app.icon_url.filter(|u| validate_url(u).is_ok()),
            version: clean(version, 50),
            size,
            download_url,
        });
    }
    Ok(SourceInfo {
        name: clean(raw.name, 100),
        identifier: clean(raw.identifier, 200),
        icon_url: raw.icon_url.filter(|u| validate_url(u).is_ok()),
        apps,
    })
}

// ---------------------------------------------------------------------------------------------
// Saved list
// ---------------------------------------------------------------------------------------------

pub fn load(dir: &Path) -> Vec<SavedSource> {
    std::fs::read(dir.join(SOURCES_FILE))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}

fn save(dir: &Path, sources: &[SavedSource]) -> Result<(), String> {
    let path = dir.join(SOURCES_FILE);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let data = serde_json::to_vec_pretty(sources).map_err(|e| e.to_string())?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, data).map_err(|e| e.to_string())?;
    std::fs::rename(&tmp, &path).map_err(|e| e.to_string())
}

pub fn add(dir: &Path, url: &str, name: &str, now: u64) -> Result<(), String> {
    let mut list = load(dir);
    if list.iter().any(|s| s.url == url) {
        return Err("This source is already added.".into());
    }
    if list.len() >= MAX_SOURCES {
        return Err(format!("At most {MAX_SOURCES} sources can be added."));
    }
    list.push(SavedSource {
        url: url.to_string(),
        name: name.to_string(),
        added_at: now,
    });
    save(dir, &list)
}

pub fn remove(dir: &Path, url: &str) -> Result<bool, String> {
    let mut list = load(dir);
    let before = list.len();
    list.retain(|s| s.url != url);
    if list.len() == before {
        return Ok(false);
    }
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(url);
    save(dir, &list).map(|_| true)
}

// ---------------------------------------------------------------------------------------------
// Network
// ---------------------------------------------------------------------------------------------

fn client(timeout: Option<Duration>) -> Result<reqwest::blocking::Client, String> {
    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();
    let mut builder = reqwest::blocking::Client::builder()
        .user_agent(concat!("AltKeeper/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // Redirects to plain http would bypass the https check.
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.url().scheme() != "https" {
                attempt.error("redirect to a non-https URL")
            } else if attempt.previous().len() >= 5 {
                attempt.error("too many redirects")
            } else {
                attempt.follow()
            }
        }));
    builder = builder.timeout(timeout);
    builder.build().map_err(|e| e.to_string())
}

type CacheEntry = (Instant, Result<SourceInfo, String>);

fn cache() -> &'static Mutex<HashMap<String, CacheEntry>> {
    static CACHE: std::sync::OnceLock<Mutex<HashMap<String, CacheEntry>>> =
        std::sync::OnceLock::new();
    CACHE.get_or_init(Default::default)
}

/// Downloads and parses a source (blocking: call from `spawn_blocking`).
pub fn fetch(url: &str) -> Result<SourceInfo, String> {
    let url = validate_url(url)?;
    let response = client(Some(Duration::from_secs(30)))?
        .get(url)
        .send()
        .map_err(|e| format!("Cannot download the source: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("The source answered {}.", response.status()));
    }
    if response
        .content_length()
        .is_some_and(|len| len > MAX_SOURCE_BYTES)
    {
        return Err("The source is too large.".into());
    }
    let mut body = Vec::new();
    response
        .take(MAX_SOURCE_BYTES + 1)
        .read_to_end(&mut body)
        .map_err(|e| format!("Cannot read the source: {e}"))?;
    if body.len() as u64 > MAX_SOURCE_BYTES {
        return Err("The source is too large.".into());
    }
    parse_source(&body)
}

/// Like [`fetch`], reusing a result younger than ten minutes unless `force`.
pub fn fetch_cached(url: &str, force: bool) -> Result<SourceInfo, String> {
    if !force {
        if let Some((at, result)) = cache().lock().unwrap_or_else(|e| e.into_inner()).get(url) {
            if at.elapsed() < CACHE_TTL {
                return result.clone();
            }
        }
    }
    let result = fetch(url);
    cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(url.to_string(), (Instant::now(), result.clone()));
    result
}

fn too_large(max_bytes: u64) -> String {
    format!(
        "The IPA is larger than the upload limit ({} MiB). Raise ALTKEEPER_MAX_IPA_SIZE_MB.",
        max_bytes / (1024 * 1024)
    )
}

/// Streams an IPA into `out`, refusing more than `max_bytes`. `progress` gets
/// (downloaded, total if known). Blocking.
pub fn download_ipa(
    url: &str,
    out: &mut std::fs::File,
    max_bytes: u64,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<u64, String> {
    let url = validate_url(url)?;
    // Large IPAs on slow links: no total timeout.
    let mut response = client(None)?
        .get(url)
        .send()
        .map_err(|e| format!("Cannot download the IPA: {e}"))?;
    if !response.status().is_success() {
        return Err(format!("The IPA server answered {}.", response.status()));
    }
    let total = response.content_length();
    if total.is_some_and(|len| len > max_bytes) {
        return Err(too_large(max_bytes));
    }
    let mut buf = vec![0u8; 256 * 1024];
    let mut done: u64 = 0;
    loop {
        let n = response
            .read(&mut buf)
            .map_err(|e| format!("IPA download interrupted: {e}"))?;
        if n == 0 {
            break;
        }
        done += n as u64;
        if done > max_bytes {
            return Err(too_large(max_bytes));
        }
        out.write_all(&buf[..n])
            .map_err(|e| format!("Cannot save the IPA: {e}"))?;
        progress(done, total);
    }
    out.flush()
        .map_err(|e| format!("Cannot save the IPA: {e}"))?;
    if done == 0 {
        return Err("The downloaded IPA is empty.".into());
    }
    Ok(done)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOURCE: &str = r#"{
        "name": "Example Source",
        "identifier": "com.example.source",
        "iconURL": "https://example.com/icon.png",
        "apps": [
            {
                "name": "Modern",
                "bundleIdentifier": "com.example.modern",
                "developerName": "Dev",
                "localizedDescription": "Does things",
                "iconURL": "http://insecure.example.com/i.png",
                "versions": [
                    {"version": "2.0", "downloadURL": "https://example.com/m2.ipa", "size": 1234},
                    {"version": "1.0", "downloadURL": "https://example.com/m1.ipa", "size": 1000}
                ]
            },
            {
                "name": "Legacy",
                "bundleIdentifier": "com.example.legacy",
                "version": "0.9",
                "downloadURL": "https://example.com/legacy.ipa",
                "size": 99
            },
            {
                "name": "Insecure",
                "bundleIdentifier": "com.example.insecure",
                "downloadURL": "http://example.com/x.ipa"
            },
            {"name": "Broken"}
        ]
    }"#;

    #[test]
    fn parses_modern_and_legacy_apps() {
        let info = parse_source(SOURCE.as_bytes()).unwrap();
        assert_eq!(info.name, "Example Source");
        assert_eq!(info.identifier, "com.example.source");
        assert_eq!(info.apps.len(), 2);
        let modern = &info.apps[0];
        assert_eq!(modern.version, "2.0");
        assert_eq!(modern.download_url, "https://example.com/m2.ipa");
        assert_eq!(modern.size, Some(1234));
        assert_eq!(modern.icon_url, None, "http icons are dropped");
        let legacy = &info.apps[1];
        assert_eq!(legacy.bundle_id, "com.example.legacy");
        assert_eq!(legacy.version, "0.9");
        assert_eq!(legacy.size, Some(99));
    }

    #[test]
    fn download_url_is_not_serialized() {
        let info = parse_source(SOURCE.as_bytes()).unwrap();
        let json = serde_json::to_string(&info).unwrap();
        assert!(!json.contains("m2.ipa"));
    }

    #[test]
    fn rejects_non_sources_and_bad_urls() {
        assert!(parse_source(b"not json").is_err());
        assert!(validate_url("http://example.com/s.json").is_err());
        assert!(validate_url("file:///etc/passwd").is_err());
        assert!(validate_url("https://user:pw@example.com/").is_err());
        assert!(validate_url("https://example.com/apps.json").is_ok());
    }

    #[test]
    fn saved_list_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        add(dir.path(), "https://a.example/s.json", "A", 1).unwrap();
        assert!(add(dir.path(), "https://a.example/s.json", "A", 2).is_err());
        add(dir.path(), "https://b.example/s.json", "B", 3).unwrap();
        assert_eq!(load(dir.path()).len(), 2);
        assert!(remove(dir.path(), "https://a.example/s.json").unwrap());
        assert!(!remove(dir.path(), "https://a.example/s.json").unwrap());
        assert_eq!(load(dir.path())[0].name, "B");
    }
}
