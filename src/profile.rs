//! Lettura dei profili di provisioning (.mobileprovision) presenti sul telefono.

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io::{self, Cursor};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub struct PhoneProfile {
    /// Per ora non usato: servirà a togliere dal telefono i profili sostituiti.
    #[allow(dead_code)]
    pub uuid: String,
    pub name: String,
    pub team_id: Option<String>,
    /// Bundle ID senza il prefisso del team (es. `com.spotify.client.ABCDE12345`).
    pub bundle_id: Option<String>,
    pub expires: Option<plist::Date>,
    pub entitlements: RequiredEntitlements,
}

const APP_GROUPS_KEY: &str = "com.apple.security.application-groups";
const MEMORY_LIMIT_KEY: &str = "com.apple.developer.kernel.increased-memory-limit";

/// Entitlements that depend on App ID capabilities: a renewed profile must keep them.
#[derive(Default, Clone, Debug, PartialEq)]
pub struct RequiredEntitlements {
    pub app_groups: BTreeSet<String>,
    pub increased_memory_limit: bool,
}

impl RequiredEntitlements {
    pub fn from_plist(entitlements: &plist::Dictionary) -> Self {
        Self {
            app_groups: entitlements
                .get(APP_GROUPS_KEY)
                .and_then(|v| v.as_array())
                .into_iter()
                .flatten()
                .filter_map(|v| v.as_string())
                .map(str::to_string)
                .collect(),
            increased_memory_limit: entitlements
                .get(MEMORY_LIMIT_KEY)
                .and_then(|v| v.as_boolean())
                == Some(true),
        }
    }

    pub fn merge(&mut self, other: &Self) {
        self.app_groups.extend(other.app_groups.iter().cloned());
        self.increased_memory_limit |= other.increased_memory_limit;
    }

    /// What is required here but `have` lacks.
    pub fn missing_from(&self, have: &Self) -> Self {
        Self {
            app_groups: self.app_groups.difference(&have.app_groups).cloned().collect(),
            increased_memory_limit: self.increased_memory_limit && !have.increased_memory_limit,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.app_groups.is_empty() && !self.increased_memory_limit
    }
}

impl fmt::Display for RequiredEntitlements {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if !self.app_groups.is_empty() {
            let groups: Vec<&str> = self.app_groups.iter().map(String::as_str).collect();
            parts.push(format!("{APP_GROUPS_KEY} ({})", groups.join(", ")));
        }
        if self.increased_memory_limit {
            parts.push(MEMORY_LIMIT_KEY.to_string());
        }
        f.write_str(&parts.join(", "))
    }
}

/// Union of the evidence for the whole app/extension family of `bundle` (the installer gives
/// host and extensions the same group): every phone profile, including older ones, and the
/// installed host app if signed by `team`. `profiles` must all belong to `team`.
pub fn required_entitlements(
    bundle: &str,
    profiles: &[&PhoneProfile],
    installed: Option<&HashMap<String, plist::Value>>,
    team: &str,
) -> RequiredEntitlements {
    let bundles: Vec<&str> = profiles.iter().filter_map(|p| p.bundle_id.as_deref()).collect();
    let root = group_root(bundle, &bundles, team);
    let mut required = RequiredEntitlements::default();
    for p in profiles {
        if let Some(other) = p.bundle_id.as_deref() {
            if group_root(other, &bundles, team) == root {
                required.merge(&p.entitlements);
            }
        }
    }
    if let Some(e) = installed_entitlements(bundle, profiles, installed, team) {
        required.merge(&e);
    }
    required
}

/// What the installed host app of `bundle` uses now, or `None` if it cannot be read or is not
/// signed by `team`.
pub fn installed_entitlements(
    bundle: &str,
    profiles: &[&PhoneProfile],
    installed: Option<&HashMap<String, plist::Value>>,
    team: &str,
) -> Option<RequiredEntitlements> {
    let bundles: Vec<&str> = profiles.iter().filter_map(|p| p.bundle_id.as_deref()).collect();
    let root = group_root(bundle, &bundles, team);
    let mut found = None;
    for id in [root, profile_app_id(root, team)] {
        let entitlements = installed?
            .get(id)
            .and_then(|app| app.as_dictionary())
            .and_then(|app| app.get("Entitlements"))
            .and_then(|v| v.as_dictionary())
            // An App Store copy can be installed under the unsuffixed ID: only trust
            // apps signed by this team.
            .filter(|e| {
                e.get("application-identifier")
                    .and_then(|v| v.as_string())
                    .is_some_and(|id| id.starts_with(&format!("{team}.")))
            });
        if let Some(e) = entitlements {
            found
                .get_or_insert_with(RequiredEntitlements::default)
                .merge(&RequiredEntitlements::from_plist(e));
        }
    }
    found
}

impl PhoneProfile {
    /// Giorni mancanti alla scadenza (negativi se già scaduto).
    pub fn days_left(&self) -> Option<i64> {
        let exp = SystemTime::from(self.expires?);
        Some(match exp.duration_since(SystemTime::now()) {
            Ok(d) => (d.as_secs() / 86_400) as i64,
            Err(e) => -((e.duration().as_secs() / 86_400) as i64) - 1,
        })
    }

    pub fn expires_text(&self) -> String {
        self.expires
            .map(|d| d.to_xml_format())
            .unwrap_or_else(|| "?".into())
    }
}

/// AltStore and other signers may insert their *original* ten-character
/// Team ID into an extension bundle, even when the provisioned profile
/// belongs to a different (current) developer team. Match only a complete
/// parent + team-marker + nonempty extension suffix, not arbitrary prefixes.
/// Apple provisioning App IDs may have a *second* Team ID suffix that
/// the UI deliberately hides (e.g. host "com.foo.PXUL22799Q" is shown as
/// "com.foo"). Keep the raw ID for Apple renewals, but ignore this final
/// suffix while comparing parent and extension relationships.
pub fn profile_app_id<'a>(bundle: &'a str, team: &str) -> &'a str {
    if team.is_empty() { return bundle; }
    bundle.strip_suffix(&format!(".{team}")).unwrap_or(bundle)
}

fn extension_of(bundle: &str, parent: &str, team: &str) -> bool {
    let child_id = profile_app_id(bundle, team);
    let parent_id = profile_app_id(parent, team);
    let Some(suffix) = child_id.strip_prefix(parent_id).and_then(|s| s.strip_prefix('.')) else {
        return false;
    };
    // AltStore's legacy format puts the team *before* the original ID
    // (`com.<TEAM>.com.rileytestut.AltStore`) and its extensions are direct children of
    // the host (`com.<TEAM>.com.rileytestut.AltStore.AltWidget`), with no team marker
    // between the host and the extension name. A suffix alone does not make an
    // extension, so this branch also needs AltStore's own shape: the leading marker is
    // the team these profiles belong to (AltStore registers host and extensions under
    // one team) and the extension name is a single segment (`AltWidget`). Anything
    // else under a legacy host goes through the team-marker rule below like any app.
    if has_leading_team_marker(parent_id, team)
        && leading_marker_is(parent_id, team)
        && is_legacy_extension_name(suffix)
    {
        return true;
    }
    let Some((marker, extension_name)) = suffix.split_once('.') else {
        return false;
    };
    !extension_name.is_empty() && is_team_marker(marker, team)
}

fn is_team_marker(marker: &str, team: &str) -> bool {
    marker == team
        || (marker.len() == 10
            && marker.bytes().all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()))
}

/// `com.<TEAM>.<something>`: the legacy AltStore host format.
fn has_leading_team_marker(id: &str, team: &str) -> bool {
    id.strip_prefix("com.")
        .and_then(|rest| rest.split_once('.'))
        .is_some_and(|(marker, rest)| !rest.is_empty() && is_team_marker(marker, team))
}

/// `AltWidget`: one non-empty segment of letters, digits, `-` or `_`.
fn is_legacy_extension_name(suffix: &str) -> bool {
    !suffix.is_empty()
        && suffix
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// The legacy host `com.<TEAM>.…` was signed by exactly `team`.
fn leading_marker_is(id: &str, team: &str) -> bool {
    !team.is_empty()
        && id
            .strip_prefix("com.")
            .and_then(|rest| rest.split_once('.'))
            .is_some_and(|(marker, _)| marker == team)
}

/// Resolve an extension to an *existing* host bundle: the longest valid
/// parent wins to avoid matching adjacent/unrelated dotted app identifiers.
pub fn group_root<'a>(bundle: &'a str, bundles: &[&'a str], team: &str) -> &'a str {
    bundles.iter().copied()
        .filter(|parent| *parent != bundle && extension_of(bundle, parent, team))
        .max_by_key(|parent| parent.len())
        .unwrap_or(bundle)
}

#[cfg(test)]
pub fn members_of_group<'a>(root: &str, bundles: &'a [&'a str], team: &str) -> Vec<&'a str> {
    bundles.iter().copied()
        .filter(|b| group_root(b, bundles, team) == root)
        .collect()
}

/// Per ogni bundle vale il profilo che scade più tardi: dopo un rinnovo quelli vecchi restano
/// sul telefono. I profili senza bundle ID restano ciascuno per conto suo.
pub fn latest_by_bundle<'a>(
    profiles: impl IntoIterator<Item = &'a PhoneProfile>,
) -> Vec<&'a PhoneProfile> {
    let when = |p: &PhoneProfile| p.expires.map(SystemTime::from);
    let mut latest: Vec<&PhoneProfile> = Vec::new();
    for p in profiles {
        let same = latest
            .iter_mut()
            .find(|q| p.bundle_id.is_some() && q.bundle_id == p.bundle_id);
        match same {
            Some(q) => {
                if when(p) > when(q) {
                    *q = p;
                }
            }
            None => latest.push(p),
        }
    }
    latest
}

/// Il profilo è un CMS firmato: dentro c'è il plist XML in chiaro.
pub fn parse(raw: &[u8]) -> Option<PhoneProfile> {
    let start = raw.windows(5).position(|w| w == b"<?xml")?;
    let end = raw.windows(8).rposition(|w| w == b"</plist>")? + 8;
    let value = plist::Value::from_reader(Cursor::new(&raw[start..end])).ok()?;
    let d = value.as_dictionary()?;

    let text = |k: &str| d.get(k).and_then(|v| v.as_string()).map(str::to_string);
    let team_id = d
        .get("TeamIdentifier")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let app_identifier = d
        .get("Entitlements")
        .and_then(|v| v.as_dictionary())
        .and_then(|e| e.get("application-identifier"))
        .and_then(|v| v.as_string())
        .map(str::to_string);
    let bundle_id = match (&team_id, &app_identifier) {
        (Some(t), Some(a)) => a.strip_prefix(&format!("{t}.")).map(str::to_string),
        _ => None,
    };

    Some(PhoneProfile {
        uuid: text("UUID")?,
        name: text("Name").unwrap_or_default(),
        team_id,
        bundle_id,
        expires: d.get("ExpirationDate").and_then(|v| v.as_date()),
        entitlements: d
            .get("Entitlements")
            .and_then(|v| v.as_dictionary())
            .map(RequiredEntitlements::from_plist)
            .unwrap_or_default(),
    })
}

const BACKUP_KEEP_AFTER_EXPIRY: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(30 * 24 * 60 * 60);
const CLEANUP_STAMP: &str = "state/profile-backup-last-cleanup";

/// Remove only verified expired backup files matching their original UUID.
/// An unreadable or malformed backup is retained, never guessed to be expired.
/// Symlinks, subdirectories and unrelated files are not touched.
pub fn cleanup_expired_backups(dir: &Path, now: SystemTime) -> io::Result<usize> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(e),
    };
    let mut removed = 0;
    for entry in entries {
        let entry = entry?;
        if !entry.file_type()?.is_file() { continue; } // no symlink following
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("mobileprovision") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(data) = fs::read(&path) else {
            continue;
        };
        let Some(p) = parse(&data) else {
            continue;
        };
        // Never delete a file whose name does not match the embedded profile UUID.
        if !p.uuid.eq_ignore_ascii_case(stem) { continue; }
        let Some(expiry) = p.expires else { continue; };
        let Ok(elapsed) = now.duration_since(SystemTime::from(expiry)) else {
            continue;
        };
        if elapsed >= BACKUP_KEEP_AFTER_EXPIRY {
            fs::remove_file(&path)?;
            removed += 1;
        }
    }
    Ok(removed)
}

/// Once per 30 days, clean backups that expired 30+ days ago.
/// Store the last successful sweep in the persistent /data/state directory.
pub fn cleanup_backups_if_due(root: &Path, now: SystemTime) -> io::Result<Option<usize>> {
    let stamp = root.join(CLEANUP_STAMP);
    if let Ok(raw) = fs::read_to_string(stamp) {
        if let Ok(last_seconds) = raw.trim().parse::<u64>() {
            if let Some(last) = UNIX_EPOCH.checked_add(Duration::from_secs(last_seconds)) {
                if now.duration_since(last).is_ok_and(|elapsed| elapsed < CLEANUP_INTERVAL) {
                    return Ok(None);
                }
            }
        }
    }
    let mut removed = cleanup_expired_backups(&root.join(crate::SAVED_DIR), now)?;
    let device_dirs = root.join("devices");
    match fs::read_dir(device_dirs) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    removed +=
                        cleanup_expired_backups(&entry.path().join(crate::SAVED_DIR), now)?;
                }
            }
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    fs::create_dir_all(root.join("state"))?;
    let timestamp = now.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
    crate::fsperm::write_private(&root.join(CLEANUP_STAMP), timestamp.to_string().as_bytes())?;
    Ok(Some(removed))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn profile(uuid: &str, bundle: Option<&str>, days: u64) -> PhoneProfile {
        PhoneProfile {
            uuid: uuid.into(),
            name: "test".into(),
            team_id: Some("TEAM".into()),
            bundle_id: bundle.map(str::to_string),
            expires: Some(plist::Date::from(
                SystemTime::now() + Duration::from_secs(days * 86_400),
            )),
            entitlements: Default::default(),
        }
    }

    #[test]
    fn un_profilo_per_bundle_quello_che_scade_piu_tardi() {
        let all = [
            profile("vecchio", Some("com.a"), 1),
            profile("nuovo", Some("com.a"), 6),
            profile("medio", Some("com.a"), 3),
            profile("altro", Some("com.b"), 2),
        ];
        let latest = latest_by_bundle(&all);
        assert_eq!(latest.len(), 2);
        let a = latest.iter().find(|p| p.bundle_id.as_deref() == Some("com.a")).unwrap();
        assert_eq!(a.uuid, "nuovo");
        let b = latest.iter().find(|p| p.bundle_id.as_deref() == Some("com.b")).unwrap();
        assert_eq!(b.uuid, "altro");
    }

    #[test]
    fn i_profili_senza_bundle_non_si_fondono() {
        let all = [profile("x", None, 1), profile("y", None, 2)];
        assert_eq!(latest_by_bundle(&all).len(), 2);
    }


    fn backup_xml(uuid: &str, expires: Option<SystemTime>) -> Vec<u8> {
        let mut d = plist::Dictionary::new();
        d.insert("UUID".into(), plist::Value::String(uuid.into()));
        if let Some(t) = expires {
            d.insert("ExpirationDate".into(), plist::Value::Date(plist::Date::from(t)));
        }
        let mut out = Vec::new();
        plist::to_writer_xml(&mut out, &plist::Value::Dictionary(d)).unwrap();
        out
    }

    #[test]
    fn cleanup_only_expired_over_30_days_after_expiration() {
        let now = SystemTime::now();
        let dir = std::env::temp_dir().join(format!(
            "altkeeper-profile-cleanup-{}-{:?}", std::process::id(), std::thread::current().id()));
        fs::create_dir_all(&dir).unwrap();

        let old = dir.join("old.mobileprovision");
        let recent = dir.join("recent.mobileprovision");
        let active = dir.join("active.mobileprovision");
        let corrupt = dir.join("corrupt.mobileprovision");
        let mismatch = dir.join("mismatch.mobileprovision");
        let no_expiry = dir.join("unknown.mobileprovision");
        let unrelated = dir.join("notes.txt");
        fs::write(&old, backup_xml("old", Some(now - Duration::from_secs(31 * 86400)))).unwrap();
        fs::write(&recent, backup_xml("recent", Some(now - Duration::from_secs(29 * 86400)))).unwrap();
        fs::write(&active, backup_xml("active", Some(now + Duration::from_secs(86400)))).unwrap();
        fs::write(&corrupt, b"bad content").unwrap();
        fs::write(&mismatch, backup_xml("another", Some(now - Duration::from_secs(60 * 86400)))).unwrap();
        fs::write(&no_expiry, backup_xml("unknown", None)).unwrap();
        fs::write(&unrelated, b"unrelated").unwrap();

        assert_eq!(cleanup_expired_backups(&dir, now).unwrap(), 1);
        assert!(!old.exists());
        for file in [recent, active, corrupt, mismatch, no_expiry, unrelated] {
            assert!(file.exists(), "unexpected deletion: {}", file.display());
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn scheduled_cleanup_covers_the_default_and_device_profiles() {
        let root = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        for directory in [
            root.path().join(crate::SAVED_DIR),
            root.path().join("devices/device-test").join(crate::SAVED_DIR),
        ] {
            fs::create_dir_all(&directory).unwrap();
            fs::write(
                directory.join("expired.mobileprovision"),
                backup_xml(
                    "expired",
                    Some(now - Duration::from_secs(31 * 86400)),
                ),
            )
            .unwrap();
        }

        assert_eq!(cleanup_backups_if_due(root.path(), now).unwrap(), Some(2));
        assert_eq!(cleanup_backups_if_due(root.path(), now).unwrap(), None);
        assert!(!root
            .path()
            .join(crate::SAVED_DIR)
            .join("expired.mobileprovision")
            .exists());
        assert!(!root
            .path()
            .join("devices/device-test")
            .join(crate::SAVED_DIR)
            .join("expired.mobileprovision")
            .exists());
    }

    #[test]
    fn nonexistent_backup_folder_is_a_noop() {
        let dir = std::env::temp_dir().join(format!(
            "altkeeper-no-backups-{}-{:?}", std::process::id(), std::thread::current().id()));
        assert_eq!(cleanup_expired_backups(&dir, SystemTime::now()).unwrap(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_retains_unreadable_backups_and_continues() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let now = SystemTime::now();
        let unreadable = dir.path().join("unreadable.mobileprovision");
        let expired = dir.path().join("expired.mobileprovision");
        let expiry = Some(now - Duration::from_secs(31 * 86400));
        fs::write(&unreadable, backup_xml("unreadable", expiry)).unwrap();
        fs::write(&expired, backup_xml("expired", expiry)).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        // Root bypasses mode bits, so it cannot exercise a permission-denied read.
        if fs::read(&unreadable).is_ok() { return; }

        assert_eq!(cleanup_expired_backups(dir.path(), now).unwrap(), 1);
        assert!(unreadable.exists());
        assert!(!expired.exists());
    }

    #[test]
    fn extension_groups_do_not_swallow_unrelated_apps() {
        let bundles = [
            "com.google.ios.youtube",
            "com.google.ios.youtube.TEAM.OpenYouTube.Extension",
            "com.kdt.livecontainer",
            "com.kdt.livecontainer.TEAM.LiveProcess",
            "com.google.ios.youtube.another.app",
        ];
        assert_eq!(group_root(bundles[1], &bundles, "TEAM"), bundles[0]);
        assert_eq!(group_root(bundles[3], &bundles, "TEAM"), bundles[2]);
        assert_eq!(group_root(bundles[4], &bundles, "TEAM"), bundles[4]);
        assert_eq!(members_of_group(bundles[2], &bundles, "TEAM").len(), 2);
    }
    #[test]
    fn real_altstore_extension_bundles_group_even_if_embedded_team_differs() {
        // Real bundle shapes seen on iOS; the embedded marker is the app's
        // original signer, which need not equal this profile's Apple Team ID.
        let bundles = [
            "com.google.ios.youtube",
            "com.google.ios.youtube.PXUL22799Q.OpenYouTube.Extension",
            "com.kdt.livecontainer",
            "com.kdt.livecontainer.PXUL22799Q.LaunchAppExtension",
            "com.kdt.livecontainer.PXUL22799Q.LiveProcess",
            "com.kdt.livecontainer.PXUL22799Q.ShareExtension",
        ];
        let profile_team = "DIFFERENT1";
        assert_eq!(group_root(bundles[1], &bundles, profile_team), bundles[0]);
        for extension in &bundles[3..] {
            assert_eq!(group_root(extension, &bundles, profile_team), bundles[2]);
        }
        assert_eq!(members_of_group(bundles[0], &bundles, profile_team).len(), 2);
        assert_eq!(members_of_group(bundles[2], &bundles, profile_team).len(), 4);
    }

    #[test]
    fn real_provisioning_app_ids_include_trailing_team_suffix() {
        // The web UI strips the final ".PXUL22799Q" from each raw profile
        // bundle when it displays the names seen in the user screenshot.
        // Previous tests used the displayed IDs and missed this failure.
        let team = "PXUL22799Q";
        let raw = [
            "com.google.ios.youtube.PXUL22799Q",
            "com.google.ios.youtube.PXUL22799Q.OpenYouTube.Extension.PXUL22799Q",
            "com.kdt.livecontainer.PXUL22799Q",
            "com.kdt.livecontainer.PXUL22799Q.LaunchAppExtension.PXUL22799Q",
            "com.kdt.livecontainer.PXUL22799Q.LiveProcess.PXUL22799Q",
            "com.kdt.livecontainer.PXUL22799Q.ShareExtension.PXUL22799Q",
        ];
        assert_eq!(profile_app_id(raw[0], team), "com.google.ios.youtube");
        assert_eq!(
            profile_app_id(raw[1], team),
            "com.google.ios.youtube.PXUL22799Q.OpenYouTube.Extension"
        );
        assert_eq!(group_root(raw[1], &raw, team), raw[0]);
        for ext in &raw[3..] {
            assert_eq!(group_root(ext, &raw, team), raw[2]);
        }
        assert_eq!(members_of_group(raw[0], &raw, team).len(), 2);
        assert_eq!(members_of_group(raw[2], &raw, team).len(), 4);
    }

    #[test]
    fn trailing_suffix_must_match_current_profile_team_exactly() {
        let raw = [
            "com.example.app.AAAAAAAAAA",
            "com.example.app.BBBBBBBBBB.Ext.AAAAAAAAAA",
            "com.example.app.feature.other",
        ];
        assert_eq!(group_root(raw[1], &raw, "AAAAAAAAAA"), raw[0]);
        assert_eq!(group_root(raw[2], &raw, "AAAAAAAAAA"), raw[2]);
        assert_eq!(profile_app_id(raw[0], "BBBBBBBBBB"), raw[0]);
    }

    #[test]
    fn malformed_team_markers_do_not_group_unrelated_bundles() {
        let bundles = [
            "com.example.app",
            "com.example.app.feature.widget",
            "com.example.app.short.Widget",
            "com.example.app.PXUL22799Q",
            "com.example.app.PXUL22799q.Widget",
            "com.example.app.PXUL22799Q.Widget",
            "com.example.app.PXUL22799Q.", // no extension name
            "com.example.app.PXUL22799Q.Widget.More",
        ];
        for index in [1,2,3,4,6] {
            assert_eq!(group_root(bundles[index], &bundles, "SAVEDTEAM1"), bundles[index]);
        }
        assert_eq!(group_root(bundles[5], &bundles, "SAVEDTEAM1"), bundles[0]);
        assert_eq!(group_root(bundles[7], &bundles, "SAVEDTEAM1"), bundles[0]);
    }

    #[test]
    fn senza_profili_non_c_e_niente() {
        assert!(latest_by_bundle(&[]).is_empty());
    }

    #[test]
    fn legacy_altstore_widget_groups_under_legacy_host() {
        let team = "Y86XTM47HS";
        let bundles = [
            "com.Y86XTM47HS.com.rileytestut.AltStore",
            "com.Y86XTM47HS.com.rileytestut.AltStore.AltWidget",
            "com.Y86XTM47HS.com.example.App",
        ];
        assert_eq!(group_root(bundles[1], &bundles, team), bundles[0]);
        assert_eq!(group_root(bundles[0], &bundles, team), bundles[0]);
        assert_eq!(group_root(bundles[2], &bundles, team), bundles[2]);
    }

    #[test]
    fn a_suffix_alone_does_not_make_a_legacy_extension() {
        let team = "Y86XTM47HS";
        let bundles = [
            "com.Y86XTM47HS.com.example.app",
            // independent apps whose original IDs extend com.example.app
            "com.Y86XTM47HS.com.example.app.pro.lite",
            "com.Y86XTM47HS.com.example.app.Share.Extension",
            // legacy host signed by another team: not this profile set's AltStore shape
            "com.OTHERTEAM1.com.example.other",
            "com.OTHERTEAM1.com.example.other.Widget",
        ];
        for bundle in &bundles[1..3] {
            assert_eq!(group_root(bundle, &bundles, team), *bundle);
        }
        assert_eq!(group_root(bundles[4], &bundles, team), bundles[4]);
    }

    #[test]
    fn legacy_rule_needs_a_team_marker() {
        let bundles = ["com.example.App", "com.example.App.Widget"];
        assert_eq!(group_root(bundles[1], &bundles, "Y86XTM47HS"), bundles[1]);
    }

    fn entitlements(groups: &[&str], memory: bool) -> RequiredEntitlements {
        RequiredEntitlements {
            app_groups: groups.iter().map(|g| g.to_string()).collect(),
            increased_memory_limit: memory,
        }
    }

    fn entitlements_plist(groups: &[&str], memory: bool) -> plist::Dictionary {
        let mut e = plist::Dictionary::new();
        e.insert(
            APP_GROUPS_KEY.into(),
            plist::Value::Array(groups.iter().map(|g| plist::Value::from(*g)).collect()),
        );
        e.insert(MEMORY_LIMIT_KEY.into(), plist::Value::Boolean(memory));
        e
    }

    #[test]
    fn parse_reads_capability_entitlements() {
        let mut d = plist::Dictionary::new();
        d.insert("UUID".into(), "u".into());
        d.insert(
            "Entitlements".into(),
            plist::Value::Dictionary(entitlements_plist(&["group.a", "group.b"], true)),
        );
        let mut raw = Vec::new();
        plist::to_writer_xml(&mut raw, &plist::Value::Dictionary(d)).unwrap();
        assert_eq!(
            parse(&raw).unwrap().entitlements,
            entitlements(&["group.a", "group.b"], true)
        );

        let mut wrong = plist::Dictionary::new();
        wrong.insert(APP_GROUPS_KEY.into(), "group.a".into());
        wrong.insert(MEMORY_LIMIT_KEY.into(), "true".into());
        assert!(RequiredEntitlements::from_plist(&wrong).is_empty());
    }

    #[test]
    fn missing_entitlements() {
        let required = entitlements(&["group.a", "group.b"], true);
        assert_eq!(
            required.missing_from(&entitlements(&["group.a"], false)),
            entitlements(&["group.b"], true)
        );
        assert!(required.missing_from(&required).is_empty());
        assert!(entitlements(&[], false).missing_from(&required).is_empty());
    }

    #[test]
    fn older_profiles_and_the_host_cover_the_whole_family() {
        let host = "com.a.TEAM";
        let ext = "com.a.TEAM.OTHERTEAM1.Widget.TEAM";
        let mut old = profile("old", Some(host), 1);
        old.entitlements = entitlements(&["group.a"], true);
        let mut unrelated = profile("b", Some("com.b.TEAM"), 6);
        unrelated.entitlements = entitlements(&["group.b"], false);
        let all = [&old, &profile("new", Some(host), 6), &profile("e", Some(ext), 6), &unrelated];
        for bundle in [host, ext] {
            assert_eq!(
                required_entitlements(bundle, &all, None, "TEAM"),
                entitlements(&["group.a"], true)
            );
        }
    }

    #[test]
    fn installed_host_entitlements_suffice_when_profiles_lost_them() {
        let host = "com.a.TEAM";
        let ext = "com.a.TEAM.OTHERTEAM1.Widget.TEAM";
        let h = profile("h", Some(host), 6);
        let e = profile("e", Some(ext), 6);
        for installed_id in [host, "com.a"] {
            let apps = HashMap::from([(installed_id.to_string(), installed_app("TEAM.com.a.TEAM"))]);
            for bundle in [host, ext] {
                assert_eq!(
                    required_entitlements(bundle, &[&h, &e], Some(&apps), "TEAM"),
                    entitlements(&["group.a"], false)
                );
            }
        }
    }

    #[test]
    fn stale_profiles_do_not_change_what_the_installed_app_uses() {
        let host = "com.a.TEAM";
        let mut old = profile("old", Some(host), 1);
        old.entitlements = entitlements(&["group.stale"], false);
        let apps = HashMap::from([(host.to_string(), installed_app("TEAM.com.a.TEAM"))]);
        assert_eq!(
            installed_entitlements(host, &[&old], Some(&apps), "TEAM"),
            Some(entitlements(&["group.a"], false))
        );
        // Unknown is not the same as needing nothing.
        let vendor = HashMap::from([("com.a".to_string(), installed_app("VENDOR.com.a"))]);
        for installed in [None, Some(&HashMap::new()), Some(&vendor)] {
            assert_eq!(installed_entitlements(host, &[&old], installed, "TEAM"), None);
        }
    }

    fn installed_app(application_identifier: &str) -> plist::Value {
        let mut e = entitlements_plist(&["group.a"], false);
        e.insert("application-identifier".into(), application_identifier.into());
        let mut app = plist::Dictionary::new();
        app.insert("Entitlements".into(), plist::Value::Dictionary(e));
        plist::Value::Dictionary(app)
    }

    #[test]
    fn app_store_copy_adds_no_requirements() {
        let h = profile("h", Some("com.a.TEAM"), 6);
        let apps = HashMap::from([("com.a".to_string(), installed_app("VENDOR.com.a"))]);
        assert!(required_entitlements("com.a.TEAM", &[&h], Some(&apps), "TEAM").is_empty());
    }
}
