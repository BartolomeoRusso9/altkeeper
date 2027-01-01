//! Login Apple ID (anisette e 2FA), chiamate ai servizi sviluppatori e firma IPA.
//! Il rinnovo scarica profili; la firma può registrare il dispositivo e creare certificati.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use isideload::{
    anisette::remote_v3::RemoteV3AnisetteProvider,
    auth::{
        apple_account::{AppleAccount, TwoFactorCallbackParams, TwoFactorCallbackResponse},
        grandslam::{CLIENT_BUNDLE_ID, CLIENT_INFO, CLIENT_SERIAL_NUMBER, CLIENT_USER_AGENT},
    },
    dev::{
        app_groups::AppGroupsApi,
        app_ids::{AppId, AppIdsApi, Profile},
        developer_session::DeveloperSession,
        device_type::DeveloperDeviceType,
        devices::DevicesApi,
        teams::{DeveloperTeam, TeamsApi},
    },
    sideload::{
        builder::MaxCertsBehavior, cert_identity::CertificateIdentity, SideloaderBuilder,
    },
    util::{callbacks::MaxCertsCallbackBox, fs_storage::FsStorage},
};
use serde::{Deserialize, Serialize};

use crate::phone::dbg;
use crate::profile::RequiredEntitlements;

const ACCOUNT_FILE: &str = "account.json";
const STATE_DIR: &str = "state";
/// Machine name of the certificates AltKeeper requests: signing and export must agree on it.
const SIGNING_MACHINE_NAME: &str = "AltKeeper";

/// Se `true` la callback 2FA chiede il codice sul terminale, altrimenti fallisce
/// (un servizio non presidiato non può inserire codici).
static INTERACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_interactive(on: bool) {
    INTERACTIVE.store(on, Ordering::SeqCst);
}

/// Interpreta il codice 2FA e i comandi di selezione senza inviare tentativi
/// malformati ad Apple. Un codice può iniziare con zero.
fn parse_2fa_input(input: &str, unknown: bool) -> Option<TwoFactorCallbackResponse> {
    let input = input.trim();
    match input {
        "d" => Some(TwoFactorCallbackResponse::SendToDevices),
        "r" if !unknown => Some(TwoFactorCallbackResponse::ResendCode),
        _ if input.len() == 6 && input.bytes().all(|b| b.is_ascii_digit()) => {
            Some(TwoFactorCallbackResponse::SubmitCode(input.to_owned()))
        }
        _ => input
            .strip_prefix('p')
            .and_then(|id| id.parse::<u32>().ok())
            .map(TwoFactorCallbackResponse::SendSms),
    }
}

#[derive(Serialize, Deserialize)]
pub struct Account {
    pub apple_id: String,
    /// Vuota se l'utente ha scelto di non salvarla.
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub team_id: Option<String>,
}

pub fn load_account(dir: &Path) -> Result<Account, String> {
    let raw = std::fs::read_to_string(dir.join(ACCOUNT_FILE)).map_err(|_| {
        crate::tr!(
            "manca account.json: esegui prima `altkeeper login <apple-id>`",
            "account.json is missing: run `altkeeper login <apple-id>` first"
        )
        .to_string()
    })?;
    let acc: Account = serde_json::from_str(&raw).map_err(dbg)?;
    if acc.password.is_empty() {
        return Err(crate::tr!(
            "password non salvata: rifai `altkeeper login` e scegli di salvarla",
            "password was not saved: rerun `altkeeper login` and choose to save it"
        )
        .into());
    }
    Ok(acc)
}

pub fn save_account(dir: &Path, acc: &Account) -> Result<(), String> {
    if let Some(existing) = read_account(dir) {
        migrate_signing_key(dir, &existing.apple_id, &acc.apple_id);
    }
    let path = dir.join(ACCOUNT_FILE);
    let data = serde_json::to_vec_pretty(acc).map_err(dbg)?;
    crate::fsperm::write_private(&path, &data).map_err(dbg)
}

/// Copies the stored signing key from the old Apple ID's folder to the new one's, so a changed
/// spelling (for example the lowercase normalization) keeps using the same certificate instead of
/// generating a new key. The old key is left in place; nothing happens if the new one exists.
pub fn migrate_signing_key(dir: &Path, old_email: &str, new_email: &str) {
    if old_email == new_email {
        return;
    }
    use sha2::{Digest, Sha256};
    let old_hash = hex::encode(Sha256::digest(old_email.as_bytes()));
    let new_hash = hex::encode(Sha256::digest(new_email.as_bytes()));
    if old_hash == new_hash {
        return;
    }
    let sideload_dir = dir.join(STATE_DIR).join("sideload");
    let old_key = sideload_dir.join(&old_hash).join("key");
    let new_key_dir = sideload_dir.join(&new_hash);
    let new_key = new_key_dir.join("key");
    if old_key.exists() && !new_key.exists() {
        let copied = std::fs::create_dir_all(&new_key_dir)
            .and_then(|_| std::fs::copy(&old_key, &new_key).map(|_| ()));
        if let Err(e) = copied {
            crate::log::err(&format!(
                "[signing-key] could not copy the key to the normalized Apple ID: {e}"
            ));
            return;
        }
        let _ = crate::fsperm::restrict_dir(&new_key_dir);
        let _ = crate::fsperm::restrict_file(&new_key);
    }
}

/// Deletes the saved `account.json`. A missing file counts as success. The signing key under
/// `state/sideload` is kept on purpose: signing in again with the same Apple ID then reuses the
/// existing certificate instead of creating a new one (free accounts have a certificate limit).
pub fn remove_account(dir: &Path) -> Result<(), String> {
    let path = dir.join(ACCOUNT_FILE);
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Cannot remove account: {e}")),
    }
}

/// Legge l'account salvato senza pretendere la password (serve a mostrarne lo stato).
pub fn read_account(dir: &Path) -> Option<Account> {
    let raw = std::fs::read_to_string(dir.join(ACCOUNT_FILE)).ok()?;
    serde_json::from_str(&raw).ok()
}

/// Cosa risponde chi usa la pagina web quando Apple chiede il codice 2FA.
pub enum TfaAnswer {
    Code(String),
    Resend,
}

/// Ponte tra il login (che chiede il codice 2FA) e la pagina web (che lo raccoglie).
#[derive(Default)]
pub struct TfaChannel {
    /// Il login sta aspettando un codice.
    pub asking: AtomicBool,
    /// Perché l'ultimo codice non è andato bene, se è il caso.
    pub last_error: Mutex<Option<String>>,
    tx: Mutex<Option<tokio::sync::oneshot::Sender<TfaAnswer>>>,
}

impl TfaChannel {
    /// Consegna la risposta al login in attesa. `false` se nessuno stava aspettando.
    pub fn answer(&self, answer: TfaAnswer) -> bool {
        let tx = self.tx.lock().unwrap().take();
        tx.map(|t| t.send(answer).is_ok()).unwrap_or(false)
    }
}

pub const DEFAULT_ANISETTE_URL: &str = "https://ani3.stikstore.app";
pub const ISIDELOAD_ANISETTE_URL: &str = "https://ani.jkcoxson.com";
pub const LOCAL_ANISETTE_URL: &str = "http://127.0.0.1:8788";
const ANISETTE_URL_FILE: &str = "anisette-url";
const ANISETTE_EFFECTIVE_URL_FILE: &str = "anisette-effective-url";
const ANISETTE_CLIENT_FILE: &str = "anisette-client";

#[derive(Clone, Debug)]
pub struct AnisetteChoice {
    pub url: String,
    pub source: &'static str,
    pub locked: bool,
}

pub fn anisette_url(value: Option<&str>) -> Result<Option<String>, String> {
    match value.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(u) => {
            let parsed = url::Url::parse(u).map_err(|_| {
                crate::tr!(
                    "URL anisette non valido: usa un URL http:// o https:// completo",
                    "Invalid anisette URL: use a complete http:// or https:// URL"
                )
            })?;
            if !matches!(parsed.scheme(), "http" | "https")
                || parsed.host_str().is_none()
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(crate::tr!(
                    "URL anisette non valido: usa un URL http:// o https:// completo",
                    "Invalid anisette URL: use a complete http:// or https:// URL"
                )
                .into());
            }
            // Endpoint paths are appended to this base URL: a query or fragment would
            // swallow them and every Anisette request would hit the wrong resource.
            if parsed.query().is_some() || parsed.fragment().is_some() {
                return Err(crate::tr!(
                    "URL anisette non valido: togli la parte dopo ? o # (query e frammenti non sono ammessi)",
                    "Invalid anisette URL: remove the part after ? or # (queries and fragments are not allowed)"
                )
                .into());
            }
            Ok(Some(parsed.to_string().trim_end_matches('/').to_string()))
        }
    }
}

pub fn anisette_choice(dir: &Path) -> Result<AnisetteChoice, String> {
    if let Some(value) = crate::env::var("ANISETTE_URL") {
        let url = anisette_url(Some(&value))?.ok_or("ALTKEEPER_ANISETTE_URL cannot be empty.")?;
        return Ok(AnisetteChoice {
            url,
            source: "env",
            locked: true,
        });
    }
    let path = dir.join(STATE_DIR).join(ANISETTE_URL_FILE);
    match std::fs::read_to_string(path) {
        Ok(value) => match anisette_url(Some(&value)) {
            Ok(Some(url)) => Ok(AnisetteChoice {
                url,
                source: "file",
                locked: false,
            }),
            Ok(None) => Err("Saved anisette URL is empty.".into()),
            // A URL saved by an older version that is now rejected (for example one with a
            // query, which never reached the V3 endpoints) must not block renewals: use the
            // default server until a valid one is saved again.
            Err(error) => {
                crate::log::line(&format!(
                    "[anisette] ignoring the saved server ({error}); using the default"
                ));
                Ok(AnisetteChoice {
                    url: DEFAULT_ANISETTE_URL.into(),
                    source: "default",
                    locked: false,
                })
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(AnisetteChoice {
            url: DEFAULT_ANISETTE_URL.into(),
            source: "default",
            locked: false,
        }),
        Err(e) => Err(format!("Cannot read saved anisette URL: {e}")),
    }
}

pub fn save_anisette_choice(dir: &Path, value: Option<&str>) -> Result<AnisetteChoice, String> {
    if crate::env::var("ANISETTE_URL").is_some() {
        return Err("The anisette URL is locked by ALTKEEPER_ANISETTE_URL.".into());
    }
    let url = match value {
        Some(value) => Some(anisette_url(Some(value))?.ok_or("Anisette URL cannot be empty.")?),
        None => None,
    };
    let state = dir.join(STATE_DIR);
    std::fs::create_dir_all(&state).map_err(dbg)?;
    crate::fsperm::restrict_dir(&state).map_err(dbg)?;
    let path = state.join(ANISETTE_URL_FILE);
    match &url {
        Some(url) => {
            let temp = state.join(format!(".anisette-url-{}.tmp", std::process::id()));
            crate::fsperm::write_private(&temp, url.as_bytes()).map_err(dbg)?;
            if let Err(error) = std::fs::rename(&temp, &path) {
                let _ = std::fs::remove_file(temp);
                return Err(format!("Cannot save anisette URL: {error}"));
            }
        }
        None => match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("Cannot restore default anisette URL: {e}")),
        },
    }
    let choice = anisette_choice(dir)?;
    let marker = state.join(ANISETTE_EFFECTIVE_URL_FILE);
    let previous = match std::fs::read_to_string(&marker) {
        Ok(value) => Some(value),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot read anisette server state: {e}")),
    };
    if (previous
        .as_deref()
        .is_some_and(|old| old.trim() != choice.url)
        || (previous.is_none() && state.join("anisette_state").exists()))
        && retire_anisette_state(dir)?
    {
        crate::log::line(
            "[anisette] changed server; moved the saved identity aside for reprovisioning",
        );
    }
    crate::fsperm::write_private(&marker, choice.url.as_bytes()).map_err(dbg)?;
    Ok(choice)
}

/// L'identità anisette del "dispositivo" resta su disco (`state/`): dopo il primo codice 2FA
/// Apple di solito non lo richiede più.
fn anisette_provider(dir: &Path) -> Result<RemoteV3AnisetteProvider, String> {
    let state = dir.join(STATE_DIR);
    std::fs::create_dir_all(&state).map_err(dbg)?;
    crate::fsperm::restrict_dir(&state).map_err(dbg)?;
    let choice = anisette_choice(dir)?;
    let marker = state.join(ANISETTE_EFFECTIVE_URL_FILE);
    let previous = match std::fs::read_to_string(&marker) {
        Ok(value) => Some(value),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(format!("Cannot read anisette server state: {e}")),
    };
    if previous
        .as_deref()
        .is_some_and(|old| old.trim() != choice.url)
        || (previous.is_none() && state.join("anisette_state").exists())
    {
        if retire_anisette_state(dir)? {
            crate::log::line("[anisette] changed default or selected server; moved the saved identity aside for reprovisioning");
        }
    }
    crate::fsperm::write_private(&marker, choice.url.as_bytes()).map_err(dbg)?;
    retire_outdated_client_identity(dir)?;
    let mut provider = RemoteV3AnisetteProvider::default().map_err(|e| e.to_string())?;
    provider = provider.set_url(&choice.url);
    Ok(provider
        .set_storage(Box::new(FsStorage::new(state)))
        .set_serial_number(CLIENT_SERIAL_NUMBER.to_string()))
}

/// Apple rifiuta il login (-29004, "environment mismatch") se l'identità anisette è stata
/// provisionata presentandosi come un client diverso da quello usato ora. Il client dell'ultimo
/// provisioning resta in `state/anisette-client`: se manca (versioni fino alla 0.6.0) o è
/// diverso, l'identità salvata va messa da parte.
fn retire_outdated_client_identity(dir: &Path) -> Result<(), String> {
    // Dashboard e ponte AltStore possono arrivare qui insieme: senza lock il secondo metterebbe
    // da parte l'identità nuova creata dal primo, o fallirebbe sul rename.
    static LOCK: Mutex<()> = Mutex::new(());
    let _guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let marker = dir.join(STATE_DIR).join(ANISETTE_CLIENT_FILE);
    let current = [
        CLIENT_INFO,
        CLIENT_USER_AGENT,
        CLIENT_SERIAL_NUMBER,
        CLIENT_BUNDLE_ID,
    ]
    .join("\n");
    match std::fs::read_to_string(&marker) {
        Ok(saved) if saved == current => return Ok(()),
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("Cannot read anisette client state: {e}")),
    }
    if retire_anisette_state(dir)? {
        crate::log::line(crate::tr!(
            "[anisette] l'identità salvata era di un client che Apple non accetta più: la metto da parte e ne creo una nuova. Apple può chiedere di nuovo il codice di verifica",
            "[anisette] the saved identity belongs to a client Apple no longer accepts: moved it aside and provisioning a new one. Apple may ask for a verification code again"
        ));
    }
    crate::fsperm::write_private(&marker, current.as_bytes()).map_err(dbg)
}

/// Data e ora in UTC come le scrive `NSISO8601DateFormatter` (es. `2026-09-21T19:00:00Z`).
pub fn iso8601_utc(epoch_secs: u64) -> String {
    let days = (epoch_secs / 86_400) as i64;
    let rem = epoch_secs % 86_400;
    // Da giorni dal 1970 a data civile (algoritmo di Howard Hinnant).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let mut year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    if month <= 2 {
        year += 1;
    }
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        (rem % 3_600) / 60,
        rem % 60
    )
}

/// Il server anisette risponde -45061 ("reprovision required") quando l'identità salvata in
/// `state/anisette_state` non vale più per lui: server cambiato, backend rifatto, `adi.pb`
/// perso. Riprovare con la stessa identità non serve a niente, bisogna provisionarne una nuova.
///
/// Con isideload 0.4.x `get_anisette_data` riprova da sé fino a 3 volte (`get_data_or_provision`)
/// e quando li esaurisce restituisce "Max anisette provisioning attempts reached": anche quella
/// va trattata come identità da rimpiazzare, altrimenti la messa da parte di `anisette_state`
/// viene saltata proprio nel caso in cui serve.
fn needs_reprovision(err: &str) -> bool {
    err.contains("-45061")
        || err.contains("reprovision required")
        || err.contains("Max anisette provisioning attempts reached")
}

/// Mette da parte l'identità anisette scaduta (`anisette_state` -> `anisette_state.stale`):
/// al prossimo uso `isideload` ne crea e ne provisiona una nuova. `false` se non c'era niente.
fn retire_anisette_state(dir: &Path) -> Result<bool, String> {
    let file = dir.join(STATE_DIR).join("anisette_state");
    if !file.exists() {
        return Ok(false);
    }
    std::fs::rename(&file, file.with_extension("stale")).map_err(dbg)?;
    Ok(true)
}

/// I dati anisette che AltStore chiede al suo AltServer (`AnisetteDataRequest`): stesso
/// "dispositivo" del login (`state/`), formato `ALTAnisetteData.json()` di AltSign, tutte
/// stringhe. `deviceDescription` porta l'identità `akd` che Apple accetta.
///
/// Se il server dice "reprovision required" (-45061) l'identità salvata viene messa da parte
/// e si riprova una volta sola con una nuova, invece di restare bloccati finché qualcuno
/// non cancella `state/anisette_state` a mano.
pub async fn test_anisette_url(
    dir: &Path,
    custom_url: Option<&str>,
) -> Result<serde_json::Value, String> {
    let choice = anisette_choice(dir)?;
    let target_url = match custom_url.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => anisette_url(Some(raw))?.ok_or("Anisette URL cannot be empty.")?,
        None => choice.url.clone(),
    };
    if target_url == choice.url {
        return anisette_for_altstore(dir).await;
    }
    use isideload::{anisette::AnisetteDataGenerator, auth::grandslam::GrandSlam};
    let temp_state = dir.join(STATE_DIR).join("anisette-test");
    let _ = std::fs::remove_dir_all(&temp_state);
    std::fs::create_dir_all(&temp_state).map_err(dbg)?;
    crate::fsperm::restrict_dir(&temp_state).map_err(dbg)?;
    let mut provider = RemoteV3AnisetteProvider::default().map_err(|e| e.to_string())?;
    provider = provider.set_url(&target_url);
    let provider = provider
        .set_storage(Box::new(FsStorage::new(temp_state.clone())))
        .set_serial_number(CLIENT_SERIAL_NUMBER.to_string());
    let mut generator = AnisetteDataGenerator::new(Arc::new(tokio::sync::RwLock::new(provider)));
    let info = generator
        .get_client_info()
        .await
        .map_err(|e| e.to_string())?;
    let gs = Arc::new(
        GrandSlam::new(info.clone(), false, None)
            .await
            .map_err(|e| e.to_string())?,
    );
    let data = generator
        .get_anisette_data(gs)
        .await
        .map_err(|e| e.to_string());
    let _ = std::fs::remove_dir_all(&temp_state);
    let data = data?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(serde_json::json!({
        "machineID": data.machine_id(),
        "oneTimePassword": data.one_time_password(),
        "localUserID": data.local_user_id(),
        "routingInfo": data.routing_info.clone(),
        "deviceUniqueIdentifier": data.device_unique_identifier(),
        "deviceSerialNumber": CLIENT_SERIAL_NUMBER,
        "deviceDescription": info.client_info,
        "date": iso8601_utc(now),
        "locale": "en_US",
        "timeZone": "GMT",
    }))
}

pub async fn anisette_for_altstore(dir: &Path) -> Result<serde_json::Value, String> {
    match anisette_for_altstore_once(dir).await {
        Err(e) if needs_reprovision(&e) => {
            if retire_anisette_state(dir)? {
                crate::log::line(&crate::tr!(
                    format!("[anisette] il server non riconosce l'identità salvata ({e}); la metto da parte in state/anisette_state.stale e ne creo una nuova"),
                    format!("[anisette] server did not recognize the saved identity ({e}); moved it to state/anisette_state.stale and provisioning a new one")
                ));
                anisette_for_altstore_once(dir).await
            } else {
                Err(e)
            }
        }
        other => other,
    }
}

async fn anisette_for_altstore_once(dir: &Path) -> Result<serde_json::Value, String> {
    use isideload::{anisette::AnisetteDataGenerator, auth::grandslam::GrandSlam};

    let provider = anisette_provider(dir)?;
    let mut generator = AnisetteDataGenerator::new(Arc::new(tokio::sync::RwLock::new(provider)));
    let info = generator
        .get_client_info()
        .await
        .map_err(|e| e.to_string())?;
    let gs = Arc::new(
        GrandSlam::new(info.clone(), false, None)
            .await
            .map_err(|e| e.to_string())?,
    );
    let data = generator
        .get_anisette_data(gs)
        .await
        .map_err(|e| e.to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Ok(serde_json::json!({
        "machineID": data.machine_id(),
        "oneTimePassword": data.one_time_password(),
        "localUserID": data.local_user_id(),
        "routingInfo": data.routing_info.clone(),
        "deviceUniqueIdentifier": data.device_unique_identifier(),
        "deviceSerialNumber": CLIENT_SERIAL_NUMBER,
        "deviceDescription": info.client_info,
        "date": iso8601_utc(now),
        "locale": "en_US",
        "timeZone": "GMT",
    }))
}

#[cfg(test)]
mod tests {
    use super::{
        anisette_choice, anisette_url, app_id_action, ANISETTE_URL_FILE, is_max_certs_error, iso8601_utc,
        max_certs_behavior, needs_reprovision, parse_2fa_input, retire_outdated_client_identity, save_anisette_choice,
        AppIdAction, ANISETTE_CLIENT_FILE,
        DEFAULT_ANISETTE_URL, ISIDELOAD_ANISETTE_URL, SIGNING_MACHINE_NAME, STATE_DIR,
        CertificateIdentity, FsStorage,
    };
    use isideload::{
        auth::apple_account::TwoFactorCallbackResponse,
        dev::{app_ids::AppId, certificates::DevelopmentCertificate},
        sideload::builder::MaxCertsBehavior,
    };

    fn app_id(identifier: &str) -> AppId {
        AppId {
            app_id_id: "app-id".into(),
            identifier: identifier.into(),
            name: "Example".into(),
            features: plist::Dictionary::new(),
            expiration_date: None,
        }
    }

    #[test]
    fn migrates_signing_key_when_normalizing_account() {
        let dir = tempfile::tempdir().unwrap();
        use sha2::{Digest, Sha256};
        let old_email = "User@Example.Com";
        let new_email = "user@example.com";
        let old_hash = hex::encode(Sha256::digest(old_email.as_bytes()));
        let new_hash = hex::encode(Sha256::digest(new_email.as_bytes()));

        let sideload_dir = dir.path().join(STATE_DIR).join("sideload");
        let old_key_dir = sideload_dir.join(&old_hash);
        std::fs::create_dir_all(&old_key_dir).unwrap();
        std::fs::write(old_key_dir.join("key"), b"mock-rsa-private-key").unwrap();

        super::migrate_signing_key(dir.path(), old_email, new_email);

        let new_key = sideload_dir.join(&new_hash).join("key");
        assert!(new_key.exists());
        assert_eq!(std::fs::read(new_key).unwrap(), b"mock-rsa-private-key");
    }

    fn test_certificate(machine_name: &str, content: &[u8]) -> DevelopmentCertificate {
        DevelopmentCertificate {
            name: None,
            certificate_id: None,
            serial_number: None,
            machine_id: Some("MACHINE".into()),
            machine_name: Some(machine_name.into()),
            cert_content: Some(plist::Data::new(content.to_vec())),
            certificate_platform: None,
            certificate_type: None,
            status: None,
            status_code: None,
            expiration_date: None,
        }
    }

    #[tokio::test]
    async fn exports_only_the_certificate_matching_the_stored_key() {
        use sha2::{Digest, Sha256};
        // Throwaway self-signed identities generated for this test.
        let key = include_bytes!("../tests/fixtures/signing-key.der");
        let cert = include_bytes!("../tests/fixtures/signing-cert.der");
        let other_cert = include_bytes!("../tests/fixtures/other-cert.der");

        let dir = tempfile::tempdir().unwrap();
        let storage = FsStorage::new(dir.path().to_path_buf());
        let email = "user@example.com";
        assert!(CertificateIdentity::stored_private_key(email, &storage)
            .unwrap()
            .is_none());
        assert_eq!(
            std::fs::read_dir(dir.path()).unwrap().count(),
            0,
            "looking for a key must not create one"
        );

        let key_dir = dir.path().join(hex::encode(Sha256::digest(email)));
        std::fs::create_dir_all(&key_dir).unwrap();
        std::fs::write(key_dir.join("key"), key).unwrap();
        let stored = || {
            CertificateIdentity::stored_private_key(email, &storage)
                .unwrap()
                .unwrap()
        };

        let foreign = [
            test_certificate(SIGNING_MACHINE_NAME, other_cert),
            test_certificate("AltStore", cert),
        ];
        assert!(
            CertificateIdentity::from_certificates(stored(), SIGNING_MACHINE_NAME, &foreign)
                .unwrap()
                .is_none()
        );

        let certs = [
            test_certificate(SIGNING_MACHINE_NAME, other_cert),
            test_certificate(SIGNING_MACHINE_NAME, cert),
        ];
        let p12 = CertificateIdentity::from_certificates(stored(), SIGNING_MACHINE_NAME, &certs)
            .unwrap()
            .unwrap()
            .as_p12("pàss word")
            .await
            .unwrap();

        let open = |password| {
            p12_keystore::KeyStore::from_pkcs12(&p12, password, Default::default())
        };
        assert!(open("wrong").is_err());
        let store = open("pàss word").unwrap();
        let (_, chain) = store.private_key_chain().unwrap();
        assert_eq!(chain.key().as_der(), key);
        assert_eq!(chain.certs().len(), 1);
        assert_eq!(chain.certs()[0].as_der(), cert);
    }

    #[test]
    fn existing_app_id_is_present_even_without_quota() {
        let ids = vec![app_id("com.example.app")];
        assert_eq!(
            app_id_action(&ids, "com.example.app", Some(0)),
            AppIdAction::Present
        );
    }

    #[test]
    fn missing_app_id_with_zero_or_negative_quota_is_rejected() {
        let ids = Vec::new();
        assert_eq!(
            app_id_action(&ids, "com.example.app", Some(0)),
            AppIdAction::NoQuota
        );
        assert_eq!(
            app_id_action(&ids, "com.example.app", Some(-1)),
            AppIdAction::NoQuota
        );
    }

    #[test]
    fn missing_app_id_with_unknown_quota_can_be_registered() {
        assert_eq!(
            app_id_action(&[], "com.example.app", None),
            AppIdAction::Register
        );
    }

    #[test]
    fn missing_app_id_with_positive_quota_can_be_registered() {
        assert_eq!(
            app_id_action(&[], "com.example.app", Some(1)),
            AppIdAction::Register
        );
    }

    #[test]
    fn accetta_codici_2fa_e_zero_iniziale() {
        assert!(matches!(
            parse_2fa_input(" 012345\r\n", false),
            Some(TwoFactorCallbackResponse::SubmitCode(code)) if code == "012345"
        ));
        assert!(matches!(
            parse_2fa_input("999999", true),
            Some(TwoFactorCallbackResponse::SubmitCode(code)) if code == "999999"
        ));
    }

    #[test]
    fn riconosce_opzioni_2fa() {
        assert!(matches!(
            parse_2fa_input("d", false),
            Some(TwoFactorCallbackResponse::SendToDevices)
        ));
        assert!(matches!(
            parse_2fa_input("r", false),
            Some(TwoFactorCallbackResponse::ResendCode)
        ));
        assert!(matches!(
            parse_2fa_input("p1", false),
            Some(TwoFactorCallbackResponse::SendSms(1))
        ));
        assert!(matches!(
            parse_2fa_input("p42", true),
            Some(TwoFactorCallbackResponse::SendSms(42))
        ));
    }

    #[test]
    fn scarta_input_2fa_non_valido_senza_contattare_apple() {
        for invalid in [
            "", " ", "12345", "1234567", "12 456", "abcdef", "p", "pabc", "R",
        ] {
            assert!(parse_2fa_input(invalid, false).is_none(), "{invalid:?}");
        }
        assert!(parse_2fa_input("r", true).is_none());
    }

    #[test]
    fn riconosce_la_richiesta_di_riprovisioning() {
        assert!(needs_reprovision(
            "not provisioned for this server (-45061); reprovision required: no usable account"
        ));
        assert!(needs_reprovision("reprovision required"));
        assert!(!needs_reprovision("unknown session (-45025)"));
    }

    #[test]
    fn retires_identities_provisioned_by_another_client_once() {
        let dir = tempfile::tempdir().unwrap();
        let state = dir.path().join(STATE_DIR);
        std::fs::create_dir_all(&state).unwrap();
        let identity = state.join("anisette_state");

        // Upgrade from 0.6.0: an identity but no marker.
        std::fs::write(&identity, b"old").unwrap();
        retire_outdated_client_identity(dir.path()).unwrap();
        assert!(!identity.exists());
        assert_eq!(std::fs::read(state.join("anisette_state.stale")).unwrap(), b"old");

        // The identity provisioned afterwards is kept.
        std::fs::write(&identity, b"new").unwrap();
        retire_outdated_client_identity(dir.path()).unwrap();
        assert_eq!(std::fs::read(&identity).unwrap(), b"new");

        // A later change of client retires it again.
        std::fs::write(state.join(ANISETTE_CLIENT_FILE), b"another client").unwrap();
        retire_outdated_client_identity(dir.path()).unwrap();
        assert!(!identity.exists());
    }

    #[test]
    fn concurrent_callers_retire_the_old_identity_once() {
        for _ in 0..50 {
            let dir = tempfile::tempdir().unwrap();
            let state = dir.path().join(STATE_DIR);
            std::fs::create_dir_all(&state).unwrap();
            std::fs::write(state.join("anisette_state"), b"old").unwrap();
            let start = std::sync::Barrier::new(4);
            std::thread::scope(|scope| {
                for _ in 0..4 {
                    scope.spawn(|| {
                        start.wait();
                        retire_outdated_client_identity(dir.path()).unwrap();
                        // Like provisioning: the replacement must survive the other callers.
                        std::fs::write(state.join("anisette_state"), b"new").unwrap();
                    });
                }
            });
            assert_eq!(std::fs::read(state.join("anisette_state")).unwrap(), b"new");
            assert_eq!(std::fs::read(state.join("anisette_state.stale")).unwrap(), b"old");
        }
    }

    #[test]
    fn server_anisette_proprio_dalla_variabile() {
        assert_eq!(anisette_url(None), Ok(None));
        assert_eq!(anisette_url(Some("")), Ok(None));
        assert_eq!(anisette_url(Some("   ")), Ok(None));
        assert_eq!(
            anisette_url(Some("http://192.168.1.3:6969/")),
            Ok(Some("http://192.168.1.3:6969".to_string()))
        );
        assert_eq!(
            anisette_url(Some(" https://ani.example.org ")),
            Ok(Some("https://ani.example.org".to_string()))
        );
        assert!(anisette_url(Some("ani.example.org")).is_err());
        assert!(anisette_url(Some("ftp://x")).is_err());
        assert!(anisette_url(Some("https://")).is_err());
        assert!(anisette_url(Some("https://user:password@ani.example.org")).is_err());
        assert!(anisette_url(Some("https://ani.example.org?token=x")).is_err());
        assert!(anisette_url(Some("https://ani.example.org/#v3")).is_err());
        assert!(anisette_url(Some("https://ani.example.org/?")).is_err());
    }

    #[test]
    fn anisette_default_saved_choice_and_reset_are_consistent() {
        if crate::env::var("ANISETTE_URL").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let initial = anisette_choice(dir.path()).unwrap();
        assert_eq!(initial.url, DEFAULT_ANISETTE_URL);
        assert_eq!(initial.source, "default");

        let custom = "https://ani.example.org";
        let selected = save_anisette_choice(dir.path(), Some(custom)).unwrap();
        assert_eq!(selected.url, custom);
        assert_eq!(selected.source, "file");
        assert!(!selected.locked);
        assert_eq!(anisette_choice(dir.path()).unwrap().url, custom);

        let reset = save_anisette_choice(dir.path(), None).unwrap();
        assert_eq!(reset.url, DEFAULT_ANISETTE_URL);
        assert_eq!(reset.source, "default");
    }

    #[test]
    fn a_saved_url_rejected_by_newer_rules_falls_back_to_the_default() {
        if crate::env::var("ANISETTE_URL").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(STATE_DIR)).unwrap();
        std::fs::write(
            dir.path().join(STATE_DIR).join(ANISETTE_URL_FILE),
            "https://ani.example.org/?token=x",
        )
        .unwrap();
        let choice = anisette_choice(dir.path()).unwrap();
        assert_eq!(choice.url, DEFAULT_ANISETTE_URL);
        assert_eq!(choice.source, "default");
        assert!(anisette_url(Some("https://ani.example.org/?token=x"))
            .unwrap_err()
            .contains('?'));
    }

    #[test]
    fn anisette_identity_is_retired_when_a_legacy_state_changes_server() {
        if crate::env::var("ANISETTE_URL").is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(STATE_DIR)).unwrap();
        std::fs::write(dir.path().join(STATE_DIR).join("anisette_state"), b"legacy").unwrap();
        save_anisette_choice(dir.path(), Some("https://ani.example.org")).unwrap();
        assert!(!dir.path().join(STATE_DIR).join("anisette_state").exists());
        assert_eq!(
            std::fs::read(dir.path().join(STATE_DIR).join("anisette_state.stale")).unwrap(),
            b"legacy"
        );
    }

    #[test]
    fn tray_server_list_matches_the_vendored_isideload_default() {
        assert_eq!(
            ISIDELOAD_ANISETTE_URL,
            isideload::anisette::remote_v3::DEFAULT_ANISETTE_V3_URL
        );
    }

    #[test]
    fn data_iso8601_come_la_scrive_apple() {
        assert_eq!(iso8601_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(iso8601_utc(1_700_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(iso8601_utc(951_782_400), "2000-02-29T00:00:00Z"); // anno bisestile
        assert_eq!(iso8601_utc(1_782_432_000 + 86_399), "2026-06-26T23:59:59Z");
    }

    #[test]
    fn revoca_certificati_solo_se_richiesta() {
        assert!(matches!(max_certs_behavior(None), MaxCertsBehavior::Error));
        assert!(matches!(
            max_certs_behavior(Some("0")),
            MaxCertsBehavior::Error
        ));
        assert!(matches!(
            max_certs_behavior(Some("1")),
            MaxCertsBehavior::Revoke
        ));
        assert!(is_max_certs_error("error code 7460: You already have"));
    }
}

/// Come `open_session`, ma il codice 2FA lo porta la pagina web tramite `chan`.
/// Se il codice non arriva entro 5 minuti il login viene annullato.
pub async fn open_session_web(
    dir: &Path,
    apple_id: &str,
    password: &str,
    chan: Arc<TfaChannel>,
) -> Result<DeveloperSession, String> {
    let provider = anisette_provider(dir)?;

    let get_2fa_code = move |params: TwoFactorCallbackParams| {
        let chan = chan.clone();
        async move {
            let (tx, rx) = tokio::sync::oneshot::channel();
            *chan.last_error.lock().unwrap() = params.last_error.clone();
            *chan.tx.lock().unwrap() = Some(tx);
            chan.asking.store(true, Ordering::SeqCst);
            let answer = tokio::time::timeout(Duration::from_secs(300), rx).await;
            chan.asking.store(false, Ordering::SeqCst);
            chan.tx.lock().unwrap().take();
            Ok(match answer {
                Ok(Ok(TfaAnswer::Code(code))) => TwoFactorCallbackResponse::SubmitCode(code),
                Ok(Ok(TfaAnswer::Resend)) => TwoFactorCallbackResponse::ResendCode,
                _ => TwoFactorCallbackResponse::Abort,
            })
        }
    };

    let clean_apple_id = apple_id.trim().to_lowercase();
    let mut account = AppleAccount::builder(&clean_apple_id)
        .anisette_provider(provider)
        .login(password, get_2fa_code)
        .await
        .map_err(|e| {
            crate::tr!(
                format!("login Apple ID non riuscito: {e}"),
                format!("Apple ID sign-in failed: {e}")
            )
        })?;

    DeveloperSession::from_account(&mut account)
        .await
        .map_err(|e| {
            crate::tr!(
                format!("sessione sviluppatore non riuscita: {e}"),
                format!("Developer session failed: {e}")
            )
        })
}

/// Login e sessione verso i servizi sviluppatori di Apple.
pub async fn open_session(
    dir: &Path,
    apple_id: &str,
    password: &str,
) -> Result<DeveloperSession, String> {
    let provider = anisette_provider(dir)?;

    let get_2fa_code = async |params: TwoFactorCallbackParams| {
        if !INTERACTIVE.load(Ordering::SeqCst) {
            // Non inviare un codice vuoto ai server Apple in esecuzione automatica.
            return Ok(TwoFactorCallbackResponse::Abort);
        }
        if params.unknown {
            println!(
                "{}",
                crate::tr!(
                    "L'ultimo metodo 2FA non ha funzionato, prova un altro.",
                    "The previous 2FA method did not work; try another one."
                )
            );
        } else {
            let destination = if params.sms {
                params
                    .numbers
                    .iter()
                    .find(|n| Some(n.id) == params.selected_number_id)
                    .map(|n| n.number_with_dial_code.clone())
                    .unwrap_or_else(|| crate::tr!("il tuo telefono", "your phone").to_string())
            } else {
                crate::tr!("i tuoi dispositivi", "your devices").to_string()
            };
            println!(
                "{}",
                crate::tr!(
                    format!("Inserisci il codice a 6 cifre inviato a {destination}:"),
                    format!("Enter the six-digit code sent to {destination}:")
                )
            );
        }
        if params.unknown {
            println!(
                "{}",
                crate::tr!(
                    "(d = invia ai dispositivi, p<id> = SMS al numero <id>)",
                    "(d = send to devices, p<id> = SMS to number <id>)"
                )
            );
        } else {
            println!(
                "{}",
                crate::tr!(
                    "(d = invia ai dispositivi, r = reinvia, p<id> = SMS al numero <id>)",
                    "(d = send to devices, r = resend, p<id> = SMS to number <id>)"
                )
            );
        }
        for n in params
            .numbers
            .iter()
            .filter(|n| Some(n.id) != params.selected_number_id)
        {
            println!("  ID {}: {}", n.id, n.number_with_dial_code);
        }

        loop {
            // Non usare stdin().read_line(): in PowerShell lo stdin del processo
            // può essere una pipe a EOF nonostante la console funzioni.
            let code = match crate::terminal::prompt_line(crate::tr!(
                "Codice 2FA o comando: ",
                "2FA code or command: "
            )) {
                Ok(code) => code,
                Err(e) => {
                    eprintln!(
                        "{}",
                        crate::tr!(
                            format!("Impossibile leggere il codice 2FA dal terminale: {e}"),
                            format!("Cannot read 2FA code from the terminal: {e}")
                        )
                    );
                    return Ok(TwoFactorCallbackResponse::Abort);
                }
            };

            if let Some(response) = parse_2fa_input(&code, params.unknown) {
                return Ok(response);
            }
            println!(
                "{}",
                if params.unknown {
                    crate::tr!(
                        "Inserisci un codice di 6 cifre valido oppure d o p<id>.",
                        "Enter a valid six-digit code, d or p<id>."
                    )
                } else {
                    crate::tr!(
                        "Inserisci un codice di 6 cifre valido oppure d, r o p<id>.",
                        "Enter a valid six-digit code, d, r or p<id>."
                    )
                }
            );
        }
    };

    let clean_apple_id = apple_id.trim().to_lowercase();
    let mut account = AppleAccount::builder(&clean_apple_id)
        .anisette_provider(provider)
        .login(password, get_2fa_code)
        .await
        .map_err(|e| {
            crate::tr!(
                format!("login Apple ID non riuscito: {e}"),
                format!("Apple ID sign-in failed: {e}")
            )
        })?;

    DeveloperSession::from_account(&mut account)
        .await
        .map_err(|e| {
            crate::tr!(
                format!("sessione sviluppatore non riuscita: {e}"),
                format!("Developer session failed: {e}")
            )
        })
}

/// Sceglie il team: quello indicato, l'unico disponibile, o (in interattivo) chiede.
pub async fn pick_team(
    sess: &mut DeveloperSession,
    wanted: Option<&str>,
    interactive: bool,
) -> Result<DeveloperTeam, String> {
    let teams = sess.list_teams().await.map_err(|e| e.to_string())?;
    if teams.is_empty() {
        return Err(crate::tr!(
            "nessun team sviluppatore su questo Apple ID",
            "there are no developer teams for this Apple ID"
        )
        .into());
    }
    if let Some(id) = wanted {
        return teams.into_iter().find(|t| t.team_id == id).ok_or_else(|| {
            crate::tr!(
                format!("il team {id} non esiste su questo Apple ID"),
                format!("Team {id} does not exist for this Apple ID")
            )
        });
    }
    if teams.len() == 1 || !interactive {
        return Ok(teams.into_iter().next().unwrap());
    }
    println!("{}", crate::tr!("Team disponibili:", "Available teams:"));
    for (i, t) in teams.iter().enumerate() {
        println!(
            "  {}: {} ({})",
            i + 1,
            t.name
                .as_deref()
                .unwrap_or(crate::tr!("<senza nome>", "<unnamed>")),
            t.team_id
        );
    }
    let s = crate::terminal::prompt_line(crate::tr!("Scegli il numero: ", "Choose a number: "))
        .map_err(dbg)?;
    let n: usize = s
        .trim()
        .parse()
        .map_err(|_| crate::tr!("scelta non valida", "invalid selection").to_string())?;
    teams
        .into_iter()
        .nth(n.wrapping_sub(1))
        .ok_or_else(|| crate::tr!("scelta non valida", "invalid selection").to_string())
}

pub async fn app_ids(
    sess: &mut DeveloperSession,
    team: &DeveloperTeam,
) -> Result<Vec<AppId>, String> {
    app_ids_with_quota(sess, team).await.map(|(ids, _)| ids)
}

pub async fn app_ids_with_quota(
    sess: &mut DeveloperSession,
    team: &DeveloperTeam,
) -> Result<(Vec<AppId>, Option<i64>), String> {
    sess.list_app_ids(team, DeveloperDeviceType::Ios)
        .await
        .map(|response| (response.app_ids, response.available_quantity))
        .map_err(|e| e.to_string())
}

#[derive(Debug, PartialEq, Eq)]
pub enum AppIdAction {
    Present,
    Register,
    NoQuota,
}

pub fn app_id_action(ids: &[AppId], bundle: &str, available_quantity: Option<i64>) -> AppIdAction {
    if ids.iter().any(|app| app.identifier == bundle) {
        AppIdAction::Present
    } else if available_quantity.is_some_and(|quantity| quantity <= 0) {
        AppIdAction::NoQuota
    } else {
        AppIdAction::Register
    }
}

pub async fn ensure_app_id(
    sess: &mut DeveloperSession,
    team: &DeveloperTeam,
    bundle: &str,
    available_quantity: Option<i64>,
) -> Result<AppId, String> {
    if available_quantity.is_some_and(|quantity| quantity <= 0) {
        return Err(crate::tr!(
            format!("Apple non segnala quota App ID disponibile; impossibile registrare {bundle}"),
            format!("Apple reports no available App ID quota; cannot register {bundle}")
        ));
    }
    let name = bundle.rsplit('.').next().unwrap_or(bundle);
    sess.add_app_id(team, name, bundle, DeveloperDeviceType::Ios)
        .await
        .map_err(|e| e.to_string())
}

/// Re-enables on an App ID what the install flow configures. Assignment replaces the set of
/// groups at Apple, so `needed.app_groups` must be the complete required set.
pub async fn restore_entitlements(
    sess: &mut DeveloperSession,
    team: &DeveloperTeam,
    app: &mut AppId,
    needed: &RequiredEntitlements,
) -> Result<(), String> {
    if !needed.app_groups.is_empty() {
        app.ensure_group_feature(sess, team).await.map_err(|e| e.to_string())?;
        let mut groups = Vec::new();
        for identifier in &needed.app_groups {
            let group = sess
                .ensure_app_group(team, &app.name, identifier, None)
                .await
                .map_err(|e| e.to_string())?;
            groups.push(group);
        }
        sess.assign_app_groups(team, &groups, app, None)
            .await
            .map_err(|e| e.to_string())?;
    }
    if needed.increased_memory_limit {
        sess.add_increased_memory_limit(team, app)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

pub async fn download_profile(
    sess: &mut DeveloperSession,
    team: &DeveloperTeam,
    app: &AppId,
) -> Result<Profile, String> {
    sess.download_team_provisioning_profile(team, app, DeveloperDeviceType::Ios)
        .await
        .map_err(|e| e.to_string())
}

pub struct SignedApp {
    pub path: PathBuf,
    cleanup_dir: PathBuf,
}

impl Drop for SignedApp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.cleanup_dir);
    }
}

/// `ALTKEEPER_REVOKE_CERTS=1` autorizza a revocare i certificati di sviluppo già presenti quando
/// Apple ha raggiunto il limite (errore 7460). Di default si ferma con un errore, perché la
/// revoca invalida le app firmate con quei certificati.
pub fn max_certs_behavior(value: Option<&str>) -> MaxCertsBehavior<MaxCertsCallbackBox> {
    match value.map(|v| v.trim().to_ascii_lowercase()).as_deref() {
        Some("1" | "true" | "yes" | "si" | "sì" | "on") => MaxCertsBehavior::Revoke,
        _ => MaxCertsBehavior::Error,
    }
}

fn is_max_certs_error(detail: &str) -> bool {
    detail.contains("7460") || detail.contains("Maximum number of certificates")
}

/// Where the signing keys live. It is relative to the main data directory (the working
/// directory), also for added device profiles: keys are per Apple ID, not per device.
fn signing_storage_path() -> PathBuf {
    Path::new(STATE_DIR).join("sideload")
}

#[derive(Debug)]
pub enum ExportError {
    /// There is nothing to export: no stored key, or no Apple certificate for it.
    NoIdentity(&'static str),
    Failed(String),
}

impl From<String> for ExportError {
    fn from(error: String) -> Self {
        Self::Failed(error)
    }
}

pub struct SigningExport {
    pub p12: Vec<u8>,
    pub team_id: String,
}

/// Packages the existing signing certificate and private key as a password-protected PKCS#12
/// archive. Read-only: it never creates keys, nor requests or revokes certificates.
pub async fn export_signing_identity(
    dir: &Path,
    password: &str,
    chan: Arc<TfaChannel>,
) -> Result<SigningExport, ExportError> {
    let account = load_account(dir)?;
    // Look for the key first: without it there is no reason to sign in to Apple.
    let storage = FsStorage::new(signing_storage_path());
    let key = CertificateIdentity::stored_private_key(&account.apple_id, &storage)
        .map_err(|e| format!("Cannot read the stored signing key: {e}"))?
        .ok_or(ExportError::NoIdentity(
            "There is no signing key for this Apple ID yet. Install an app with AltKeeper first, then export.",
        ))?;
    let mut session = open_session_web(dir, &account.apple_id, &account.password, chan).await?;
    let team = pick_team(&mut session, account.team_id.as_deref(), false).await?;
    let identity =
        CertificateIdentity::find_existing(key, SIGNING_MACHINE_NAME, &mut session, &team)
            .await
            .map_err(|e| format!("Cannot look up the signing certificate: {e}"))?
            .ok_or(ExportError::NoIdentity(
                "Apple has no active certificate matching AltKeeper's signing key: it may have expired or been revoked. Install an app with AltKeeper to get a new one, then export.",
            ))?;
    let p12 = identity
        .as_p12(password)
        .await
        .map_err(|e| format!("Cannot create the .p12 file: {e}"))?;
    Ok(SigningExport {
        p12,
        team_id: team.team_id,
    })
}

/// Opzioni di firma scelte per una nuova installazione.
#[derive(Clone, Copy, Debug, Default)]
pub struct SignOptions {
    pub revoke_existing_certificates: bool,
    /// Aggiunge la capability INCREASED_MEMORY_LIMIT agli App ID dell'app
    /// (`com.apple.developer.kernel.increased-memory-limit`).
    pub increased_memory_limit: bool,
}

/// Firma un IPA per il team configurato, registrando l'iPhone (e gli Apple Watch) se necessario.
pub async fn sign_ipa(
    mut sess: DeveloperSession,
    account: &Account,
    team: DeveloperTeam,
    device_name: &str,
    udid: &str,
    watch_udids: &[String],
    ipa: &Path,
    selected_extensions: Option<&[String]>,
    display_name: Option<&str>,
    custom_bundle_id: Option<&str>,
    options: SignOptions,
) -> Result<SignedApp, String> {
    let filename = ipa
        .file_name()
        .ok_or(crate::tr!(
            "nome del file IPA mancante",
            "IPA filename is missing"
        ))?
        .to_string_lossy();
    let cleanup_dir = std::env::temp_dir().join(format!("{filename}_extracted"));
    let storage_path = signing_storage_path();
    std::fs::create_dir_all(&storage_path).map_err(dbg)?;
    crate::fsperm::restrict_dir(&storage_path).map_err(dbg)?;

    sess.ensure_device_registered(&team, device_name, udid, DeveloperDeviceType::Ios)
        .await
        .map_err(|e| {
            crate::tr!(
                format!("registrazione iPhone non riuscita: {e}"),
                format!("iPhone registration failed: {e}")
            )
        })?;
    // Prima della firma, così i profili scaricati includono anche gli Apple Watch.
    for watch_udid in watch_udids {
        sess.ensure_device_registered(
            &team,
            &format!("{device_name} Watch"),
            watch_udid,
            DeveloperDeviceType::Ios,
        )
        .await
        .map_err(|e| {
            // L'UDID non deve finire nel log.
            let e = e.to_string().replace(watch_udid.as_str(), "<UDID>");
            crate::tr!(
                format!("registrazione Apple Watch non riuscita: {e}. Per installare solo l'app iPhone, deseleziona l'app Watch."),
                format!("Apple Watch registration failed: {e}. To install only the iPhone app, untick the Watch app.")
            )
        })?;
    }

    let revoke_cert_setting = if options.revoke_existing_certificates {
        Some("1".to_string())
    } else {
        crate::env::var("REVOKE_CERTS")
    };
    let mut sideloader = SideloaderBuilder::new(sess, account.apple_id.clone())
        .storage(Box::new(FsStorage::new(storage_path)))
        .machine_name(SIGNING_MACHINE_NAME.into())
        .max_certs_behavior(max_certs_behavior(revoke_cert_setting.as_deref()))
        .build();
    let signed = sideloader
        .sign_app::<_, std::future::Ready<()>>(
            ipa.to_path_buf(),
            Some(team),
            options.increased_memory_limit,
            None::<fn(f32) -> std::future::Ready<()>>,
            None,
            // AltStore reads its own device ID from Info.plist when it refreshes itself.
            Some(udid),
            selected_extensions,
            display_name,
            custom_bundle_id,
        )
        .await
        .map_err(|e| {
            let _ = std::fs::remove_dir_all(&cleanup_dir);
            let detail = format!("{e:?}");
            if is_max_certs_error(&detail) {
                crate::tr!(
                    "firma dell'app non riuscita: l'Apple ID ha già un certificato (AltStore/SideStore). Seleziona l'opzione per sostituire un certificato Apple esistente e riprova; in alternativa imposta ALTKEEPER_REVOKE_CERTS=1. Le altre app andranno rinnovate con un Refresh.".to_string(),
                    "App signing failed: this Apple ID already has a certificate (AltStore/SideStore). Select “Replace an existing Apple development certificate if needed” and retry, or set ALTKEEPER_REVOKE_CERTS=1. Other apps will then need refreshing.".to_string()
                )
            } else {
                // Keep the complete report; its first line may only be a
                // heading, with the useful cause on subsequent lines.
                crate::tr!(format!("firma dell'app non riuscita: {detail}"), format!("App signing failed: {detail}"))
            }
        })?;
    Ok(SignedApp {
        path: signed.0,
        cleanup_dir,
    })
}
