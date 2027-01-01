//! Funzione AltServer: AltStore Classic, sul telefono, ci trova via Bonjour e ci manda le sue
//! richieste, così il tasto *Refresh All* e l'installazione delle app funzionano senza AltServer
//! su un computer e senza VPN.
//!
//! Il protocollo è quello di `Shared/Server Protocol/ServerProtocol.swift` di AltStore: TCP
//! semplice, ogni messaggio è un intero a 32 bit (little-endian) con la lunghezza e poi un JSON.
//! AltStore apre una connessione nuova per ogni operazione. Il servizio Bonjour è
//! `_altserver._tcp` e DEVE avere il record TXT `serverID`, altrimenti AltStore lo ignora.
//!
//! Cosa fa per ogni richiesta:
//! - `AnisetteDataRequest`: dati anisette (stessa identità del login), per il login di AltStore.
//! - `InstallProvisioningProfilesRequest`: installa i profili che AltStore ha scaricato da Apple
//!   (è il rinnovo). Non toglie mai profili dal telefono, nemmeno se `activeProfiles` lo chiede.
//! - `RemoveProvisioningProfilesRequest`: toglie i profili di quei bundle.
//! - `PrepareAppRequest` + byte dell'IPA + `BeginInstallationRequest`: installa l'app già firmata
//!   da AltStore, con risposte di avanzamento fino a 1.0.
//! - `RemoveAppRequest`: disinstalla un'app.
//! - `EnableUnsignedCodeExecutionRequest`: abilita JIT collegando brevemente il debugger al processo.
//!
//! Ogni connessione gira in un thread con un runtime suo (il collegamento al telefono non è
//! `Send`) e una richiesta alla volta.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr, TcpListener};
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::de::{DeserializeSeed, Deserializer, IgnoredAny, MapAccess, SeqAccess, Visitor};
use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::tcp::OwnedWriteHalf;
use tokio::net::TcpStream;
use tokio::sync::{Semaphore, SemaphorePermit};

use crate::{apple, phone, profile, PAIRING_FILE};

static PROFILE_DIR: std::sync::OnceLock<std::sync::RwLock<std::path::PathBuf>> =
    std::sync::OnceLock::new();

pub fn set_profile_dir(dir: std::path::PathBuf) {
    *PROFILE_DIR
        .get_or_init(|| std::sync::RwLock::new(std::path::PathBuf::from(".")))
        .write()
        .unwrap_or_else(|error| error.into_inner()) = dir;
}

fn profile_dir() -> std::path::PathBuf {
    PROFILE_DIR
        .get_or_init(|| std::sync::RwLock::new(std::path::PathBuf::from(".")))
        .read()
        .unwrap_or_else(|error| error.into_inner())
        .clone()
}

const SERVICE_TYPE: &str = "_altserver._tcp.local.";
const MAX_JSON: usize = 4 * 1024 * 1024;
/// All messages above this size share `MAX_JSON` bytes until they have been handled.
const LARGE_JSON: usize = 64 * 1024;
/// More items than any real request has in a list.
const MAX_ITEMS: usize = 1000;
const MIB: u64 = 1024 * 1024;
/// IPAs are kept in memory: this is the most all uploads may take together. It is less where
/// there is little memory, see `upload_budget`.
const MAX_IPA: u64 = 1024 * MIB;
/// The port has no login, so open connections are limited. The limit for one address is
/// generous: behind Docker's NAT every phone can show up with the same one.
const MAX_CONNECTIONS: usize = 32;
const MAX_CONNECTIONS_PER_PEER: usize = 16;
const IO_TIMEOUT: Duration = Duration::from_secs(120);
const IPA_TIMEOUT: Duration = Duration::from_secs(600);
/// A client in the middle of sending something may not stop for longer than this.
const STALL_TIMEOUT: Duration = Duration::from_secs(30);

// Codici di `ALTServerError` (Shared/Categories/NSError+ALTServerError.h).
const ERR_DEVICE_NOT_FOUND: i32 = 3;
const ERR_INVALID_REQUEST: i32 = 5;
const ERR_INVALID_APP: i32 = 7;
const ERR_INSTALLATION_FAILED: i32 = 8;
const ERR_UNSUPPORTED_IOS: i32 = 10;
const ERR_UNKNOWN_REQUEST: i32 = 11;
const ERR_INVALID_ANISETTE: i32 = 13;
const ERR_APP_DELETION_FAILED: i32 = 16;

/// Una sola operazione alla volta sul telefono. Si prende SOLO mentre si usa il telefono:
/// AltStore lascia aperta una connessione mentre ne apre un'altra, e un blocco tenuto per tutta
/// la connessione fa scadere la seconda (e AltStore mostra "AltServer could not be found").
static WORK: Mutex<()> = Mutex::new(());

pub(crate) fn phone_lock() -> std::sync::MutexGuard<'static, ()> {
    WORK.lock().unwrap_or_else(|e| e.into_inner())
}

pub(crate) fn try_phone_lock() -> Option<std::sync::MutexGuard<'static, ()>> {
    WORK.try_lock().ok()
}
/// Nome completo del servizio annunciato, per toglierlo alla chiusura.
static SERVICE_FULLNAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

#[derive(Clone)]
struct Ctx {
    phone: Option<SocketAddr>,
    limits: Arc<Limits>,
}

/// What all connections share, so that clients without a login cannot exhaust the process.
struct Limits {
    /// Open connections of each address.
    connections: Mutex<HashMap<IpAddr, usize>>,
    /// One permit for each KiB of messages above `LARGE_JSON`.
    large_json: Semaphore,
    /// One permit for each MiB of IPA in memory.
    uploads: Semaphore,
    uploads_mib: u32,
}

impl Limits {
    fn new(uploads_mib: u32) -> Arc<Self> {
        Arc::new(Self {
            connections: Mutex::default(),
            large_json: Semaphore::new(MAX_JSON / 1024),
            uploads: Semaphore::new(uploads_mib as usize),
            uploads_mib,
        })
    }

    /// Counts a new connection until the returned value is dropped; `None` if there are too many.
    fn connect(self: &Arc<Self>, peer: IpAddr) -> Option<Connection> {
        let mut open = self.connections.lock().unwrap_or_else(|e| e.into_inner());
        if open.values().sum::<usize>() >= MAX_CONNECTIONS
            || open
                .get(&peer)
                .is_some_and(|n| *n >= MAX_CONNECTIONS_PER_PEER)
        {
            return None;
        }
        *open.entry(peer).or_default() += 1;
        Some(Connection {
            limits: self.clone(),
            peer,
        })
    }
}

struct Connection {
    limits: Arc<Limits>,
    peer: IpAddr,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let mut open = self
            .limits
            .connections
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if let Some(n) = open.get_mut(&self.peer) {
            *n -= 1;
            if *n == 0 {
                open.remove(&self.peer);
            }
        }
    }
}

/// MiB of IPA that may be in memory: half of what the process can use, at most `MAX_IPA`.
fn upload_budget(memory: Option<u64>) -> u32 {
    let bytes = memory.map_or(MAX_IPA, |m| (m / 2).min(MAX_IPA));
    (bytes / MIB).max(1) as u32
}

/// Memory of the container or of the machine, where Linux says it; `None` elsewhere.
fn memory_limit() -> Option<u64> {
    let read = |path: &Path| std::fs::read_to_string(path).ok();
    let own = read(Path::new("/proc/self/cgroup")).unwrap_or_default();
    let cgroup = cgroup_files(&own)
        .into_iter()
        .filter_map(|path| read(&path)?.trim().parse::<u64>().ok());
    let total = read(Path::new("/proc/meminfo")).and_then(|text| mem_total(&text));
    cgroup.chain(total).min()
}

/// Files that may hold a limit: cgroup v1, and v2 from the process's own group up to the root
/// (in a container the root is the container itself, for a systemd service it is not).
fn cgroup_files(own: &str) -> Vec<std::path::PathBuf> {
    let root = Path::new("/sys/fs/cgroup");
    let group = own
        .lines()
        .find_map(|l| l.strip_prefix("0::/"))
        .unwrap_or("");
    let mut files = vec![root.join("memory/memory.limit_in_bytes")];
    files.extend(
        Path::new(group)
            .ancestors()
            .map(|g| root.join(g).join("memory.max")),
    );
    files
}

fn mem_total(meminfo: &str) -> Option<u64> {
    let line = meminfo.lines().find_map(|l| l.strip_prefix("MemTotal:"))?;
    let kib = line.trim().strip_suffix("kB")?.trim().parse::<u64>().ok()?;
    Some(kib * 1024)
}

fn log(msg: &str) {
    crate::log::line(&format!("[altserver] {msg}"));
}

// ---------------------------------------------------------------------------------------------
// Avvio: ascolto e annuncio Bonjour
// ---------------------------------------------------------------------------------------------

/// Si mette in ascolto sulla porta indicata (0 = una a caso), annuncia il servizio e torna:
/// le connessioni le gestiscono thread propri. Restituisce la porta.
pub fn start(port: u16, phone: Option<SocketAddr>) -> Result<u16, String> {
    phone::start_auto_pair_monitor();
    let listener = TcpListener::bind(("0.0.0.0", port)).map_err(|e| {
        crate::tr!(
            format!("AltServer: non riesco ad ascoltare sulla porta {port}: {e}"),
            format!("AltServer: cannot listen on port {port}: {e}")
        )
    })?;
    #[cfg(target_os = "linux")]
    limit_system_memory(&listener);
    let port = listener.local_addr().map_err(|e| e.to_string())?.port();
    let id = server_id()?;
    // Without multicast (some containers, or port 5353 already taken) AltServer can still be
    // reached through unicast DNS-SD, so a failed announcement must not stop it.
    if let Err(e) = register_bonjour(port, &id) {
        log(&crate::tr!(
            format!("annuncio Bonjour non riuscito ({e}): AltServer resta attivo, ma AltStore potrebbe non trovarlo"),
            format!("Bonjour announcement failed ({e}): AltServer keeps running, but AltStore may not find it")
        ));
    }
    log(&crate::tr!(
        format!("in ascolto sulla porta {port}, serverID {}...", &id[..8]),
        format!("listening on port {port}, serverID {}...", &id[..8])
    ));

    let limits = Limits::new(upload_budget(memory_limit()));
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { continue };
            let Ok(peer) = stream.peer_addr() else {
                continue;
            };
            let Some(connection) = limits.connect(peer.ip()) else {
                log(&crate::tr!(
                    format!("{peer}: rifiutato, troppe connessioni aperte"),
                    format!("{peer}: refused, too many open connections")
                ));
                continue;
            };
            let ctx = Ctx {
                phone,
                limits: limits.clone(),
            };
            let _ = std::thread::Builder::new()
                .stack_size(16 * 1024 * 1024)
                .spawn(move || {
                    let _connection = connection;
                    let peer = peer.to_string();
                    let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                    else {
                        return;
                    };
                    rt.block_on(async move {
                        if stream.set_nonblocking(true).is_err() {
                            return;
                        }
                        let Ok(stream) = TcpStream::from_std(stream) else {
                            return;
                        };
                        handle_connection(stream, ctx, &peer).await;
                    });
                });
        }
    });
    Ok(port)
}

/// Memory outside our own buffers that still counts towards the limit of a container.
#[cfg(target_os = "linux")]
fn limit_system_memory(listener: &TcpListener) {
    // Data waiting to be read: by default it can grow to 32 MB for each connection, which
    // inherits this setting from the listener.
    const RECEIVE_BUFFER: usize = 256 * 1024;
    if let Err(e) = socket2::SockRef::from(listener).set_recv_buffer_size(RECEIVE_BUFFER) {
        log(&format!("AltServer: cannot limit the receive buffer: {e}"));
    }
    // glibc keeps freed buffers of up to 32 MB for later use once it has seen a few. With a
    // fixed threshold large ones always go back to the system.
    #[cfg(target_env = "gnu")]
    // SAFETY: mallopt only changes a setting of the allocator, and may be called at any time.
    unsafe {
        libc::mallopt(libc::M_MMAP_THRESHOLD, 128 * 1024);
    }
}

/// Identificativo stabile del server (32 caratteri esadecimali casuali), in `state/altserver-id`.
fn server_id() -> Result<String, String> {
    let path = Path::new("state").join("altserver-id");
    if let Ok(s) = std::fs::read_to_string(&path) {
        let s = s.trim().to_string();
        if s.len() >= 8 {
            return Ok(s);
        }
    }
    let mut bytes = [0u8; 16];
    // Generatore del sistema operativo, uguale su Linux, macOS e Windows (rustls è già una
    // dipendenza: nessun crate in più).
    rustls::crypto::ring::default_provider()
        .secure_random
        .fill(&mut bytes)
        .map_err(|_| {
            crate::tr!(
                "non riesco a generare il serverID: numeri casuali non disponibili",
                "cannot generate serverID: secure randomness unavailable"
            )
            .to_string()
        })?;
    let id: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    let _ = std::fs::create_dir_all("state");
    std::fs::write(&path, &id).map_err(|e| {
        crate::tr!(
            format!("non riesco a salvare il serverID: {e}"),
            format!("cannot save serverID: {e}")
        )
    })?;
    Ok(id)
}

fn hostname() -> String {
    let mut command = std::process::Command::new("hostname");
    crate::process::suppress_console(&mut command);
    command
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        // Su Windows, se `hostname` non risponde, c'è sempre COMPUTERNAME.
        .or_else(|| std::env::var("COMPUTERNAME").ok())
        .map(|s| s.trim().split('.').next().unwrap_or("").to_string())
        // Un nome fatto solo di cifre (a volte è un pezzo di IP) non dice niente.
        .filter(|s| !s.is_empty() && !s.chars().all(|c| c.is_ascii_digit()))
        .unwrap_or_else(|| "altkeeper".into())
}

/// Il nome con cui questo server si presenta, lo stesso usato nell'annuncio Bonjour.
pub fn instance_name() -> String {
    format!("altkeeper-{}", hostname())
}

/// Il serverID: AltStore riconosce il server da questo, non dall'indirizzo.
pub fn id() -> Result<String, String> {
    server_id()
}

fn register_bonjour(port: u16, id: &str) -> Result<(), String> {
    let daemon =
        phone::mdns().ok_or(crate::tr!("Bonjour non disponibile", "Bonjour unavailable"))?;
    let host = hostname();
    let props = [("serverID", id)];
    let info = mdns_sd::ServiceInfo::new(
        SERVICE_TYPE,
        &format!("altkeeper-{host}"),
        // Nome host Bonjour stabile e unico, che non dipende dal nome del computer.
        &format!("altkeeper-{}.local.", &id[..8]),
        "",
        port,
        &props[..],
    )
    .map_err(|e| format!("Bonjour: {e}"))?
    .enable_addr_auto();
    let _ = SERVICE_FULLNAME.set(info.get_fullname().to_string());
    daemon.register(info).map_err(|e| format!("Bonjour: {e}"))?;
    Ok(())
}

/// Toglie l'annuncio Bonjour mandando il "commiato": AltStore e gli altri telefoni non tengono
/// in memoria un server che non c'è più.
pub fn stop() {
    if let (Some(daemon), Some(name)) = (phone::mdns(), SERVICE_FULLNAME.get()) {
        if let Ok(done) = daemon.unregister(name) {
            let _ = done.recv_timeout(Duration::from_secs(2));
        }
        log(crate::tr!(
            "annuncio Bonjour tolto",
            "Bonjour announcement removed"
        ));
    }
}

// ---------------------------------------------------------------------------------------------
// Messaggi
// ---------------------------------------------------------------------------------------------

/// Legge un messaggio: `None` se l'altro ha chiuso tra un messaggio e l'altro.
/// A large message comes with a permit, to keep for as long as its content is in memory.
async fn read_frame<'a, R: AsyncRead + Unpin>(
    r: &mut R,
    large_json: &'a Semaphore,
) -> Result<Option<(Vec<u8>, Option<SemaphorePermit<'a>>)>, String> {
    let mut len = [0u8; 4];
    match tokio::time::timeout(IO_TIMEOUT, r.read_exact(&mut len)).await {
        Err(_) => {
            return Err(crate::tr!(
                "nessuna richiesta entro il tempo limite",
                "no request received before timeout"
            )
            .into())
        }
        Ok(Err(e))
            if matches!(
                e.kind(),
                std::io::ErrorKind::UnexpectedEof
                    | std::io::ErrorKind::ConnectionReset
                    | std::io::ErrorKind::BrokenPipe
            ) =>
        {
            return Ok(None);
        }
        Ok(Err(e)) => return Err(e.to_string()),
        Ok(Ok(_)) => {}
    }
    let n = i32::from_le_bytes(len);
    if n <= 0 || n as usize > MAX_JSON {
        return Err(crate::tr!(
            format!("lunghezza del messaggio non valida: {n}"),
            format!("invalid message length: {n}")
        ));
    }
    let permit = if n as usize > LARGE_JSON {
        let kib = (n as usize).div_ceil(1024) as u32;
        let permit = tokio::time::timeout(IO_TIMEOUT, large_json.acquire_many(kib))
            .await
            .map_err(|_| {
                crate::tr!(
                    "troppi messaggi grandi in attesa",
                    "too many large messages waiting"
                )
                .to_string()
            })?
            .map_err(|e| e.to_string())?;
        Some(permit)
    } else {
        None
    };
    let mut body = vec![0u8; n as usize];
    tokio::time::timeout(STALL_TIMEOUT, r.read_exact(&mut body))
        .await
        .map_err(|_| {
            crate::tr!(
                "messaggio incompleto: tempo scaduto",
                "incomplete message: timed out"
            )
            .to_string()
        })?
        .map_err(|e| e.to_string())?;
    Ok(Some((body, permit)))
}

/// The fields AltServer uses. Nothing else of a request is kept.
const FIELDS: [&str; 9] = [
    "identifier",
    "udid",
    "contentSize",
    "processID",
    "processName",
    "provisioningProfiles",
    "activeProfiles",
    "bundleIdentifier",
    "bundleIdentifiers",
];

/// Parses a request without letting it grow: a generic `Value` of a few MB of JSON can take
/// hundreds of MB. Only `FIELDS` are kept, as plain values or lists of them.
fn parse_request(body: &[u8]) -> serde_json::Result<Value> {
    let mut json = serde_json::Deserializer::from_slice(body);
    let request = Keep::Request.deserialize(&mut json)?;
    json.end()?;
    Ok(request)
}

/// What to keep of the next JSON value; the rest is skipped and becomes null.
#[derive(Clone, Copy, PartialEq)]
enum Keep {
    Request,
    Field,
    Item,
}

impl<'de> DeserializeSeed<'de> for Keep {
    type Value = Value;

    fn deserialize<D: Deserializer<'de>>(self, d: D) -> Result<Value, D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for Keep {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "an AltStore request with at most {MAX_ITEMS} items in a list"
        )
    }

    fn visit_unit<E>(self) -> Result<Value, E> {
        Ok(Value::Null)
    }

    fn visit_bool<E>(self, v: bool) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_i64<E>(self, v: i64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_u64<E>(self, v: u64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_f64<E>(self, v: f64) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_str<E>(self, v: &str) -> Result<Value, E> {
        Ok(v.into())
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Value, A::Error> {
        if self != Keep::Field {
            while seq.next_element::<IgnoredAny>()?.is_some() {}
            return Ok(Value::Null);
        }
        let mut items = Vec::new();
        while let Some(item) = seq.next_element_seed(Keep::Item)? {
            if items.len() == MAX_ITEMS {
                return Err(serde::de::Error::invalid_length(MAX_ITEMS + 1, &self));
            }
            items.push(item);
        }
        Ok(Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut fields = serde_json::Map::new();
        while let Some(key) = map.next_key::<String>()? {
            if self == Keep::Request && FIELDS.contains(&key.as_str()) {
                fields.insert(key, map.next_value_seed(Keep::Field)?);
            } else {
                map.next_value::<IgnoredAny>()?;
            }
        }
        Ok(if self == Keep::Request {
            Value::Object(fields)
        } else {
            Value::Null
        })
    }
}

async fn write_frame<W: AsyncWrite + Unpin>(w: &mut W, v: &Value) -> Result<(), String> {
    let body = serde_json::to_vec(v).map_err(|e| e.to_string())?;
    let mut out = (body.len() as i32).to_le_bytes().to_vec();
    out.extend_from_slice(&body);
    w.write_all(&out).await.map_err(|e| e.to_string())
}

fn simple(identifier: &str) -> Value {
    json!({ "version": 1, "identifier": identifier })
}

fn progress(p: f64) -> Value {
    json!({ "version": 1, "identifier": "InstallationProgressResponse", "progress": p })
}

/// `ErrorResponse` v3 con il solo codice (`errorCode`, il campo storico).
fn error(code: i32) -> Value {
    json!({ "version": 3, "identifier": "ErrorResponse", "errorCode": code })
}

// ---------------------------------------------------------------------------------------------
// Una connessione
// ---------------------------------------------------------------------------------------------

async fn handle_connection(stream: TcpStream, ctx: Ctx, peer: &str) {
    let (mut rd, wr) = stream.into_split();
    let wr = Rc::new(tokio::sync::Mutex::new(wr));
    log(&crate::tr!(
        format!("{peer}: connesso"),
        format!("{peer}: connected")
    ));

    loop {
        let (frame, large) = match read_frame(&mut rd, &ctx.limits.large_json).await {
            Ok(Some(f)) => f,
            Ok(None) => break,
            Err(e) => {
                log(&format!("{peer}: {e}"));
                break;
            }
        };
        let req = match parse_request(&frame) {
            Ok(v) => v,
            Err(_) => {
                let _ = send(&wr, &error(ERR_INVALID_REQUEST)).await;
                break;
            }
        };
        drop(frame);
        let id = req["identifier"].as_str().unwrap_or("").to_string();
        log(&format!("{peer}: {id}"));

        let reply = match id.as_str() {
            // Box::pin: questi futuri sono grandi (soprattutto in debug) e altrimenti finirebbero
            // tutti inline nello stato di `handle_connection`, sullo stack del thread.
            "AnisetteDataRequest" => Box::pin(anisette()).await,
            "InstallProvisioningProfilesRequest" => Box::pin(install_profiles(&ctx, &req)).await,
            "RemoveProvisioningProfilesRequest" => Box::pin(remove_profiles(&ctx, &req)).await,
            "RemoveAppRequest" => Box::pin(remove_app(&ctx, &req)).await,
            "EnableUnsignedCodeExecutionRequest" => {
                Box::pin(enable_unsigned_code_execution(&ctx, &req)).await
            }
            "PrepareAppRequest" => {
                // An upload takes minutes: the message must not stay in memory meanwhile.
                let size = req["contentSize"].as_u64().unwrap_or(0);
                drop((req, large));
                match Box::pin(receive_and_install(&mut rd, &wr, &ctx, size)).await {
                    Ok(()) => progress(1.0),
                    Err(code) => error(code),
                }
            }
            _ => error(ERR_UNKNOWN_REQUEST),
        };
        let what = match reply["errorCode"].as_i64() {
            Some(code) => crate::tr!(format!("errore {code}"), format!("error {code}")),
            None => reply["identifier"].as_str().unwrap_or("?").to_string(),
        };
        if let Err(e) = send(&wr, &reply).await {
            log(&crate::tr!(
                format!("{peer}: risposta ({what}) non consegnata: {e}"),
                format!("{peer}: response ({what}) could not be delivered: {e}")
            ));
            break;
        }
        log(&format!("{peer}: -> {what}"));
    }
    log(&crate::tr!(
        format!("{peer}: chiuso"),
        format!("{peer}: disconnected")
    ));
}

fn requested_jit_pid(req: &Value) -> Result<Option<u32>, String> {
    if let Some(pid) = req.get("processID") {
        let pid = pid
            .as_u64()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| "JIT request contains an invalid process ID.".to_string())?;
        return Ok(Some(pid));
    }
    if req
        .get("processName")
        .and_then(Value::as_str)
        .is_some_and(|name| !name.trim().is_empty())
    {
        return Ok(None);
    }
    Err("JIT request must contain a process ID or process name.".into())
}

async fn enable_unsigned_code_execution(ctx: &Ctx, req: &Value) -> Value {
    let Some(udid) = req
        .get("udid")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return error(ERR_INVALID_REQUEST);
    };
    let process_id = match requested_jit_pid(req) {
        Ok(pid) => pid,
        Err(message) => {
            log(&message);
            return error(ERR_INVALID_REQUEST);
        }
    };
    let process_name = req.get("processName").and_then(Value::as_str);

    let _work = phone_lock();
    let mut link = match phone_link(ctx).await {
        Ok(link) => link,
        Err(code) => return error(code),
    };
    let identity = match phone::with_timeout(
        "Reading the iPhone identity for JIT",
        Duration::from_secs(15),
        link.device_identity(),
    )
    .await
    {
        Ok(identity) => identity,
        Err(message) => {
            log(&format!("JIT failed: {message}"));
            return error(ERR_DEVICE_NOT_FOUND);
        }
    };
    if identity.1 != udid {
        log(&format!(
            "JIT request was for device {udid}, but connected device is {}",
            identity.1
        ));
        return error(ERR_DEVICE_NOT_FOUND);
    }

    let pid = match process_id {
        Some(pid) => pid,
        None => {
            let processes = match phone::with_timeout(
                "Listing running apps for JIT",
                Duration::from_secs(30),
                link.running_apps(),
            )
            .await
            {
                Ok(processes) => processes,
                Err(message) => {
                    log(&format!("JIT failed: {message}"));
                    return error(ERR_UNSUPPORTED_IOS);
                }
            };
            match phone::resolve_running_app_name(&processes, process_name.unwrap_or_default()) {
                Some(pid) => pid,
                None => {
                    log(&format!(
                        "JIT failed: process {:?} is not running or is ambiguous",
                        process_name.unwrap_or_default()
                    ));
                    return error(ERR_INVALID_APP);
                }
            }
        }
    };

    match phone::with_timeout(
        "Enabling JIT",
        Duration::from_secs(30),
        link.enable_jit(pid),
    )
    .await
    {
        Ok(()) => {
            log(&format!("enabled JIT for process {pid}"));
            simple("EnableUnsignedCodeExecutionResponse")
        }
        Err(message) => {
            log(&format!("JIT failed for process {pid}: {message}"));
            error(ERR_UNSUPPORTED_IOS)
        }
    }
}

async fn send(wr: &Rc<tokio::sync::Mutex<OwnedWriteHalf>>, v: &Value) -> Result<(), String> {
    let mut g = wr.lock().await;
    // A client that never reads must not keep its connection open forever.
    tokio::time::timeout(IO_TIMEOUT, write_frame(&mut *g, v))
        .await
        .map_err(|e| e.to_string())?
}

async fn phone_link(ctx: &Ctx) -> Result<phone::PhoneLink, i32> {
    let dir = profile_dir();
    match Box::pin(phone::connect_auto_in(
        &dir,
        ctx.phone,
        PAIRING_FILE,
        |_: &str| {},
    ))
    .await
    {
        Ok((addr, link)) => {
            log(&crate::tr!(
                format!("telefono a {addr}"),
                format!("phone at {addr}")
            ));
            Ok(link)
        }
        Err(e) => {
            log(&crate::tr!(
                format!("telefono non raggiungibile: {e}"),
                format!("phone is unreachable: {e}")
            ));
            Err(ERR_DEVICE_NOT_FOUND)
        }
    }
}

/// Gli ultimi dati anisette: AltStore li chiede a ogni operazione, e generarli richiede
/// un paio di secondi e due richieste di rete. Richieste in parallelo condividono il risultato.
static ANISETTE_CACHE: tokio::sync::Mutex<Option<(std::time::Instant, String, Value)>> =
    tokio::sync::Mutex::const_new(None);
const ANISETTE_TTL: Duration = Duration::from_secs(20);

pub async fn clear_anisette_cache() {
    *ANISETTE_CACHE.lock().await = None;
}

async fn anisette() -> Value {
    let dir = profile_dir();
    let choice = match apple::anisette_choice(&dir) {
        Ok(choice) => choice,
        Err(e) => {
            log(&crate::tr!(
                format!("server anisette non valido: {e}"),
                format!("invalid anisette server: {e}")
            ));
            return error(ERR_INVALID_ANISETTE);
        }
    };
    let mut cache = ANISETTE_CACHE.lock().await;
    let cache_key = format!("{}:{}", dir.display(), choice.url);
    if let Some((at, url, v)) = cache.as_ref() {
        if url == &cache_key && at.elapsed() < ANISETTE_TTL {
            return json!({ "version": 1, "identifier": "AnisetteDataResponse", "anisetteData": v });
        }
    }
    let started = std::time::Instant::now();
    match apple::anisette_for_altstore(&dir).await {
        Ok(v) => {
            log(&crate::tr!(
                format!(
                    "dati anisette pronti in {:.1} s",
                    started.elapsed().as_secs_f32()
                ),
                format!(
                    "anisette data ready in {:.1} s",
                    started.elapsed().as_secs_f32()
                )
            ));
            *cache = Some((std::time::Instant::now(), cache_key, v.clone()));
            json!({ "version": 1, "identifier": "AnisetteDataResponse", "anisetteData": v })
        }
        Err(e) => {
            log(&crate::tr!(
                format!("dati anisette non disponibili: {e}"),
                format!("anisette data unavailable: {e}")
            ));
            error(ERR_INVALID_ANISETTE)
        }
    }
}

/// I profili arrivano come stringhe base64 (`[Data]` di Swift).
fn decode_profiles(req: &Value) -> Option<Vec<Vec<u8>>> {
    req["provisioningProfiles"]
        .as_array()?
        .iter()
        .map(|v| v.as_str().and_then(crate::web::b64_decode))
        .collect()
}

async fn install_profiles(ctx: &Ctx, req: &Value) -> Value {
    let Some(blobs) = decode_profiles(req) else {
        return error(ERR_INVALID_REQUEST);
    };
    if !blobs.is_empty() {
        let _work = phone_lock();
        let mut link = match phone_link(ctx).await {
            Ok(l) => l,
            Err(code) => return error(code),
        };
        for blob in blobs {
            let name = profile::parse(&blob)
                .map(|p| p.bundle_id.unwrap_or(p.name))
                .unwrap_or_else(|| "?".into());
            if let Err(e) = link.install_profile(blob).await {
                log(&crate::tr!(
                    format!("profilo {name} non installato: {e:?}"),
                    format!("profile {name} failed to install: {e:?}")
                ));
                return error(ERR_INSTALLATION_FAILED);
            }
            log(&crate::tr!(
                format!("profilo installato: {name}"),
                format!("profile installed: {name}")
            ));
        }
    }
    if let Some(active) = req["activeProfiles"].as_array() {
        log(&crate::tr!(
            format!(
                "activeProfiles ({} bundle) ricevuto: non tolgo profili dal telefono",
                active.len()
            ),
            format!(
                "activeProfiles ({} bundles) received: leaving existing phone profiles untouched",
                active.len()
            )
        ));
    }
    simple("InstallProvisioningProfilesResponse")
}

async fn remove_profiles(ctx: &Ctx, req: &Value) -> Value {
    let wanted: Vec<String> = req["bundleIdentifiers"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_lowercase))
                .collect()
        })
        .unwrap_or_default();
    if !wanted.is_empty() {
        let _work = phone_lock();
        let mut link = match phone_link(ctx).await {
            Ok(l) => l,
            Err(code) => return error(code),
        };
        let raw = match link.profiles().await {
            Ok(r) => r,
            Err(e) => {
                log(&crate::tr!(
                    format!("non riesco a leggere i profili: {e:?}"),
                    format!("cannot read profiles: {e:?}")
                ));
                return error(ERR_INSTALLATION_FAILED);
            }
        };
        for p in raw.iter().filter_map(|r| profile::parse(r)) {
            let matches = p
                .bundle_id
                .as_ref()
                .is_some_and(|b| wanted.contains(&b.to_lowercase()));
            if matches {
                match link.remove_profile(&p.uuid).await {
                    Ok(()) => log(&crate::tr!(
                        format!("profilo tolto: {}", p.bundle_id.unwrap_or_default()),
                        format!("profile removed: {}", p.bundle_id.unwrap_or_default())
                    )),
                    Err(e) => log(&crate::tr!(
                        format!("profilo {} non tolto: {e:?}", p.uuid),
                        format!("profile {} not removed: {e:?}", p.uuid)
                    )),
                }
            }
        }
    }
    simple("RemoveProvisioningProfilesResponse")
}

async fn remove_app(ctx: &Ctx, req: &Value) -> Value {
    let Some(bundle) = req["bundleIdentifier"].as_str().filter(|b| !b.is_empty()) else {
        return error(ERR_INVALID_REQUEST);
    };
    let _work = phone_lock();
    let mut link = match phone_link(ctx).await {
        Ok(l) => l,
        Err(code) => return error(code),
    };
    let result = link.uninstall_app(bundle).await;
    match result {
        Ok(()) => {
            log(&crate::tr!(
                format!("app disinstallata: {bundle}"),
                format!("app uninstalled: {bundle}")
            ));
            simple("RemoveAppResponse")
        }
        Err(e) => {
            log(&crate::tr!(
                format!("app {bundle} non disinstallata: {e}"),
                format!("app {bundle} could not be uninstalled: {e}")
            ));
            error(ERR_APP_DELETION_FAILED)
        }
    }
}

/// `PrepareAppRequest`: dopo il JSON arrivano `contentSize` byte dell'IPA, poi un
/// `BeginInstallationRequest`; l'installazione manda risposte di avanzamento.
async fn receive_and_install(
    rd: &mut tokio::net::tcp::OwnedReadHalf,
    wr: &Rc<tokio::sync::Mutex<OwnedWriteHalf>>,
    ctx: &Ctx,
    size: u64,
) -> Result<(), i32> {
    let limits = &ctx.limits;
    let max_mib = limits.uploads_mib;
    if size == 0 || size > u64::from(max_mib) * MIB {
        log(&crate::tr!(
            format!("dimensione dell'app non valida: {size} byte (massimo {max_mib} MB, in base alla memoria)"),
            format!("invalid app size: {size} bytes (at most {max_mib} MB, depending on memory)")
        ));
        return Err(ERR_INVALID_REQUEST);
    }
    // Reserved before allocating, and kept until the app is installed.
    let mib = size.div_ceil(MIB) as u32;
    let Ok(Ok(_memory)) = tokio::time::timeout(IPA_TIMEOUT, limits.uploads.acquire_many(mib)).await
    else {
        log(crate::tr!(
            "troppe app in arrivo insieme: memoria non disponibile",
            "too many apps arriving at once: no memory available"
        ));
        return Err(ERR_INVALID_REQUEST);
    };
    log(&crate::tr!(
        format!("attendo l'app da AltStore: {size} byte"),
        format!("waiting for app from AltStore: {size} bytes")
    ));
    // Not zeroed: only the bytes that really arrive take up memory.
    let mut ipa = Vec::with_capacity(size as usize);
    let mut body = (&mut *rd).take(size);
    let mut last_log = std::time::Instant::now();
    let deadline = tokio::time::Instant::now() + IPA_TIMEOUT;
    while (ipa.len() as u64) < size {
        let wait = deadline.min(tokio::time::Instant::now() + STALL_TIMEOUT);
        match tokio::time::timeout_at(wait, body.read_buf(&mut ipa)).await {
            Ok(Ok(0)) => {
                let got = ipa.len();
                log(&crate::tr!(
                    format!("AltStore ha chiuso la connessione dopo {got} di {size} byte"),
                    format!("AltStore disconnected after {got} of {size} bytes")
                ));
                return Err(ERR_INVALID_REQUEST);
            }
            Ok(Ok(_)) => {
                let got = ipa.len();
                if last_log.elapsed() >= Duration::from_secs(5) {
                    log(&crate::tr!(
                        format!("app in arrivo: {got} di {size} byte"),
                        format!("receiving app: {got} of {size} bytes")
                    ));
                    last_log = std::time::Instant::now();
                }
            }
            Ok(Err(e)) => {
                let got = ipa.len();
                log(&crate::tr!(
                    format!("errore leggendo l'app dopo {got} di {size} byte: {e}"),
                    format!("error receiving app after {got} of {size} bytes: {e}")
                ));
                return Err(ERR_INVALID_REQUEST);
            }
            Err(_) => {
                let got = ipa.len();
                log(&crate::tr!(
                    format!("app non ricevuta per intero: {got} di {size} byte"),
                    format!("app not fully received: {got} of {size} bytes")
                ));
                return Err(ERR_INVALID_REQUEST);
            }
        }
    }
    log(&crate::tr!(
        format!("app ricevuta: {} MB", size / 1_048_576),
        format!("app received: {} MB", size / 1_048_576)
    ));

    // Il messaggio successivo deve essere BeginInstallationRequest.
    let (next, large) = match read_frame(rd, &limits.large_json).await {
        Ok(Some((f, large))) => (parse_request(&f).unwrap_or(Value::Null), large),
        _ => return Err(ERR_INVALID_REQUEST),
    };
    if next["identifier"] != "BeginInstallationRequest" {
        return Err(ERR_UNKNOWN_REQUEST);
    }
    if let Some(active) = next["activeProfiles"].as_array() {
        log(&crate::tr!(
            format!(
                "activeProfiles ({} bundle) ricevuto: non tolgo profili dal telefono",
                active.len()
            ),
            format!(
                "activeProfiles ({} bundles) received: leaving existing phone profiles untouched",
                active.len()
            )
        ));
    }
    drop((next, large));
    // Un IPA è uno zip.
    if !ipa.starts_with(b"PK") {
        log(crate::tr!(
            "il file ricevuto non è un IPA",
            "received file is not an IPA"
        ));
        return Err(ERR_INVALID_APP);
    }

    let _work = phone_lock();
    let mut link = phone_link(ctx).await?;
    let for_cb = wr.clone();

    let callback = move |(pct, ()): (u64, ())| {
        let wr = for_cb.clone();

        async move {
            // Il 100% viene inviato soltanto quando l'installazione è terminata.
            let _ = send(&wr, &progress(pct.min(99) as f64 / 100.0)).await;
        }
    };
    Box::pin(link.install_ipa_bytes_with_callback(ipa, callback))
        .await
        .map_err(|e| {
            log(&crate::tr!(
                format!("installazione non riuscita: {e}"),
                format!("installation failed: {e}")
            ));
            ERR_INSTALLATION_FAILED
        })?;
    log(crate::tr!("app installata", "app installed"));
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// Test
// ---------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::duplex;

    fn ctx() -> Ctx {
        Ctx {
            phone: None,
            limits: Limits::new(upload_budget(None)),
        }
    }

    async fn read_frame<R: AsyncRead + Unpin>(r: &mut R) -> Result<Option<Vec<u8>>, String> {
        let large_json = Semaphore::new(MAX_JSON / 1024);
        let frame = super::read_frame(r, &large_json).await?;
        Ok(frame.map(|(body, _)| body))
    }

    #[test]
    fn connections_are_limited_and_given_back() {
        let limits = Limits::new(1);
        let peer = |n| IpAddr::from([192, 0, 2, n]);
        let connect =
            |n, count| -> Vec<_> { (0..count).filter_map(|_| limits.connect(peer(n))).collect() };
        let first = connect(1, MAX_CONNECTIONS_PER_PEER + 1);
        assert_eq!(first.len(), MAX_CONNECTIONS_PER_PEER);
        // One address cannot take every place.
        let second = connect(2, MAX_CONNECTIONS);
        assert_eq!(first.len() + second.len(), MAX_CONNECTIONS);
        assert!(limits.connect(peer(3)).is_none());
        drop(first);
        assert!(limits.connect(peer(3)).is_some());
        drop(second);
        assert!(limits.connections.lock().unwrap().is_empty());
    }

    #[test]
    fn requests_keep_only_what_is_used() {
        let parse = |text: &str| parse_request(text.as_bytes());
        assert_eq!(
            parse(
                r#"{"version": 1, "identifier": "X", "extra": [{"": 0}], "contentSize": 5,
                    "processID": null, "udid": {"a": [1]},
                    "bundleIdentifiers": ["a", 1, ["b"], {"c": 1}]}"#
            )
            .unwrap(),
            json!({"identifier": "X", "contentSize": 5, "processID": null, "udid": null,
                   "bundleIdentifiers": ["a", 1, null, null]})
        );
        let list = |n| json!({"activeProfiles": vec![""; n]}).to_string();
        assert!(parse(&list(MAX_ITEMS)).is_ok());
        assert!(parse(&list(MAX_ITEMS + 1)).is_err());
        assert!(parse("{} x").is_err());
        assert!(parse(r#"{"identifier": "#).is_err());
        assert_eq!(parse("[1]").unwrap(), Value::Null);
    }

    #[test]
    fn limits_of_parent_groups_count() {
        let files = |own| -> Vec<String> {
            cgroup_files(own)
                .iter()
                .map(|f| f.display().to_string().replace('\\', "/"))
                .collect()
        };
        let root = "/sys/fs/cgroup/memory.max";
        assert_eq!(files("0::/\n")[1..], [root]);
        assert_eq!(files("")[1..], [root]);
        assert_eq!(
            files("1:cpu:/x\n0::/system.slice/a.service\n")[1..],
            [
                "/sys/fs/cgroup/system.slice/a.service/memory.max",
                "/sys/fs/cgroup/system.slice/memory.max",
                root
            ]
        );
    }

    #[test]
    fn upload_memory_depends_on_the_machine() {
        assert_eq!(upload_budget(None), 1024);
        assert_eq!(upload_budget(Some(u64::MAX)), 1024);
        assert_eq!(upload_budget(Some(256 * MIB)), 128);
        assert_eq!(upload_budget(Some(0)), 1);
        assert_eq!(
            mem_total("MemFree: 1 kB\nMemTotal:        2048 kB\n"),
            Some(2 * MIB)
        );
        assert_eq!(mem_total("nothing"), None);
    }

    /// Serves one connection with these limits, and returns the client side.
    async fn connected(limits: &Arc<Limits>) -> (TcpStream, impl std::future::Future<Output = ()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap())
            .await
            .unwrap();
        let (server, _) = listener.accept().await.unwrap();
        let ctx = Ctx {
            phone: None,
            limits: limits.clone(),
        };
        (client, async move {
            handle_connection(server, ctx, "test").await;
        })
    }

    fn prepare(size: u64) -> Vec<u8> {
        frame(json!({"version": 1, "identifier": "PrepareAppRequest", "contentSize": size}))
    }

    async fn error_code(client: &mut TcpStream) -> i64 {
        let reply = read_frame(client).await.unwrap().unwrap();
        serde_json::from_slice::<Value>(&reply).unwrap()["errorCode"]
            .as_i64()
            .unwrap()
    }

    #[tokio::test]
    async fn uploads_share_the_memory_and_give_it_back() {
        let limits = Limits::new(3);
        let (mut big, server) = connected(&limits).await;
        let talk = async {
            big.write_all(&prepare(3 * MIB + 1)).await.unwrap();
            assert_eq!(error_code(&mut big).await, ERR_INVALID_REQUEST as i64);
            drop(big);
        };
        tokio::join!(server, talk);

        let (mut a, server_a) = connected(&limits).await;
        let (mut b, server_b) = connected(&limits).await;
        let talk = async {
            a.write_all(&prepare(2 * MIB)).await.unwrap();
            while limits.uploads.available_permits() != 1 {
                tokio::task::yield_now().await;
            }
            // The second one does not fit: it waits, without taking memory.
            b.write_all(&prepare(2 * MIB)).await.unwrap();
            let waiting = tokio::time::timeout(Duration::from_millis(200), b.readable());
            assert!(waiting.await.is_err());
            drop(a);
            // Its turn comes as soon as the first one goes away.
            while limits.uploads.available_permits() != 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            b.write_all(&vec![b'x'; 2 * MIB as usize]).await.unwrap();
            b.write_all(&frame(json!({"identifier": "BeginInstallationRequest"})))
                .await
                .unwrap();
            assert_eq!(error_code(&mut b).await, ERR_INVALID_APP as i64);
            drop(b);
        };
        tokio::time::timeout(Duration::from_secs(20), async {
            tokio::join!(server_a, server_b, talk)
        })
        .await
        .unwrap();
        assert_eq!(limits.uploads.available_permits(), 3);
    }

    #[tokio::test]
    async fn a_stalled_upload_ends_early() {
        let limits = Limits::new(4);
        let (mut client, server) = connected(&limits).await;
        let talk = async {
            client.write_all(&prepare(4 * MIB)).await.unwrap();
            client.write_all(b"PK").await.unwrap();
            while limits.uploads.available_permits() != 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            // Only now: the clock would run ahead of data still on its way.
            tokio::time::pause();
            let started = tokio::time::Instant::now();
            // No timeout of its own here: only the server's may end the wait.
            let mut reply = [0u8; 4];
            client.read_exact(&mut reply).await.unwrap();
            assert!(started.elapsed() < IPA_TIMEOUT / 2);
            drop(client);
        };
        tokio::join!(server, talk);
        assert_eq!(limits.uploads.available_permits(), 4);
    }

    #[tokio::test]
    async fn large_messages_share_a_limit() {
        // Room for one of them and a half.
        let large_json = Semaphore::new(LARGE_JSON / 1024 * 3 / 2);
        let big = frame(json!({"padding": "x".repeat(LARGE_JSON)}));
        let small = frame(json!({"a": 1}));
        let mut first = big.as_slice();
        let (_, permit) = super::read_frame(&mut first, &large_json)
            .await
            .unwrap()
            .unwrap();
        assert!(permit.is_some());

        let mut second = big.as_slice();
        let mut waiting = Box::pin(super::read_frame(&mut second, &large_json));
        let short = Duration::from_millis(50);
        assert!(tokio::time::timeout(short, &mut waiting).await.is_err());
        // Ordinary requests are not held up.
        let mut other = small.as_slice();
        let (_, none) = super::read_frame(&mut other, &large_json)
            .await
            .unwrap()
            .unwrap();
        assert!(none.is_none());
        drop(permit);
        assert!(waiting.await.unwrap().is_some());
    }

    #[test]
    fn valida_target_jit() {
        assert_eq!(
            requested_jit_pid(&json!({"processID": 42})).unwrap(),
            Some(42)
        );
        assert_eq!(
            requested_jit_pid(&json!({"processName": "Example"})).unwrap(),
            None
        );
        assert!(requested_jit_pid(&json!({"processID": 0})).is_err());
        assert!(requested_jit_pid(&json!({})).is_err());
    }

    #[tokio::test]
    async fn messaggi_con_la_lunghezza_davanti_in_little_endian() {
        let (mut a, mut b) = duplex(1024);
        write_frame(&mut a, &json!({"identifier": "X", "version": 1}))
            .await
            .unwrap();
        // 4 byte di lunghezza + JSON
        let mut raw = [0u8; 4];
        b.read_exact(&mut raw).await.unwrap();
        let n = i32::from_le_bytes(raw) as usize;
        let mut body = vec![0u8; n];
        b.read_exact(&mut body).await.unwrap();
        let v: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(v["identifier"], "X");

        // e il giro inverso con read_frame
        write_frame(&mut b, &json!({"a": 1})).await.unwrap();
        let got = read_frame(&mut a).await.unwrap().unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&got).unwrap()["a"], 1);
    }

    #[tokio::test]
    async fn lunghezze_assurde_e_chiusura() {
        let (mut a, mut b) = duplex(64);
        a.write_all(&(-5i32).to_le_bytes()).await.unwrap();
        assert!(read_frame(&mut b).await.is_err());
        let (mut a, mut b) = duplex(64);
        a.write_all(&((MAX_JSON as i32) + 1).to_le_bytes())
            .await
            .unwrap();
        assert!(read_frame(&mut b).await.is_err());
        let (a, mut b) = duplex(64);
        drop(a);
        assert!(read_frame(&mut b).await.unwrap().is_none()); // chiusura pulita
    }

    #[test]
    fn forme_delle_risposte_come_le_decodifica_altstore() {
        assert_eq!(
            error(11),
            json!({"version": 3, "identifier": "ErrorResponse", "errorCode": 11})
        );
        assert_eq!(
            simple("RemoveAppResponse"),
            json!({"version": 1, "identifier": "RemoveAppResponse"})
        );
        assert_eq!(progress(0.5)["progress"], 0.5);
        assert_eq!(progress(0.5)["identifier"], "InstallationProgressResponse");
    }

    #[test]
    fn profili_base64_dalla_richiesta() {
        // "abc" e "hello" in base64
        let req = json!({"provisioningProfiles": ["YWJj", "aGVsbG8="]});
        assert_eq!(
            decode_profiles(&req).unwrap(),
            vec![b"abc".to_vec(), b"hello".to_vec()]
        );
        assert_eq!(
            decode_profiles(&json!({"provisioningProfiles": []}))
                .unwrap()
                .len(),
            0
        );
        assert!(decode_profiles(&json!({"provisioningProfiles": ["a$b"]})).is_none());
        assert!(decode_profiles(&json!({})).is_none());
    }

    /// Fa girare `handle_connection` contro un client finto su TCP locale e restituisce le
    /// risposte alle richieste date (frame già pronti).
    async fn dialogo(frames: Vec<Vec<u8>>, risposte: usize) -> Vec<Value> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = async {
            let (s, _) = listener.accept().await.unwrap();
            handle_connection(s, ctx(), "test").await;
        };
        let client = async {
            let mut s = TcpStream::connect(addr).await.unwrap();
            for f in frames {
                s.write_all(&f).await.unwrap();
            }
            let mut out = Vec::new();
            for _ in 0..risposte {
                let f = read_frame(&mut s).await.unwrap().unwrap();
                out.push(serde_json::from_slice::<Value>(&f).unwrap());
            }
            drop(s); // chiude: il server esce dal ciclo
            out
        };
        let ((), out) = tokio::join!(server, client);
        out
    }

    fn frame(v: Value) -> Vec<u8> {
        let body = serde_json::to_vec(&v).unwrap();
        let mut out = (body.len() as i32).to_le_bytes().to_vec();
        out.extend(body);
        out
    }

    #[tokio::test]
    async fn richieste_senza_telefono_ne_apple() {
        let out = dialogo(
            vec![
                frame(json!({"version": 1, "identifier": "QualcosaDiNuovo"})),
                frame(
                    json!({"version": 1, "identifier": "EnableUnsignedCodeExecutionRequest",
                             "udid": "x", "processID": 0}),
                ),
                frame(
                    json!({"version": 1, "identifier": "InstallProvisioningProfilesRequest",
                             "udid": "x", "provisioningProfiles": []}),
                ),
                frame(
                    json!({"version": 1, "identifier": "RemoveProvisioningProfilesRequest",
                             "udid": "x", "bundleIdentifiers": []}),
                ),
                frame(
                    json!({"version": 1, "identifier": "InstallProvisioningProfilesRequest",
                             "udid": "x", "provisioningProfiles": ["a$b"]}),
                ),
            ],
            5,
        )
        .await;
        assert_eq!(out[0]["identifier"], "ErrorResponse");
        assert_eq!(out[0]["errorCode"], ERR_UNKNOWN_REQUEST);
        assert_eq!(out[1]["errorCode"], ERR_INVALID_REQUEST);
        assert_eq!(out[2]["identifier"], "InstallProvisioningProfilesResponse");
        assert_eq!(out[3]["identifier"], "RemoveProvisioningProfilesResponse");
        assert_eq!(out[4]["errorCode"], ERR_INVALID_REQUEST);
    }

    #[tokio::test]
    async fn installazione_rifiuta_dimensioni_e_file_non_validi() {
        // dimensione zero
        let out = dialogo(
            vec![frame(json!({"version": 1, "identifier": "PrepareAppRequest", "udid": "x", "contentSize": 0}))],
            1,
        )
        .await;
        assert_eq!(out[0]["errorCode"], ERR_INVALID_REQUEST);

        // 4 byte che non sono uno zip, poi BeginInstallationRequest
        let mut frames = vec![frame(
            json!({"version": 1, "identifier": "PrepareAppRequest", "udid": "x", "contentSize": 4}),
        )];
        frames.push(b"abcd".to_vec());
        frames.push(frame(json!({"version": 3, "identifier": "BeginInstallationRequest", "bundleIdentifier": "a.b"})));
        let out = dialogo(frames, 1).await;
        assert_eq!(out[0]["errorCode"], ERR_INVALID_APP);

        // dopo l'IPA arriva la cosa sbagliata
        let mut frames = vec![frame(
            json!({"version": 1, "identifier": "PrepareAppRequest", "udid": "x", "contentSize": 2}),
        )];
        frames.push(b"PK".to_vec());
        frames.push(frame(
            json!({"version": 1, "identifier": "AnisetteDataRequest"}),
        ));
        let out = dialogo(frames, 1).await;
        assert_eq!(out[0]["errorCode"], ERR_UNKNOWN_REQUEST);
    }

    #[tokio::test]
    async fn una_connessione_aperta_non_blocca_le_altre() {
        // AltStore lascia aperta una connessione mentre ne apre un'altra.
        let local = tokio::task::LocalSet::new();
        local
            .run_until(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                // Il server serve ogni connessione per conto suo, come nel programma vero.
                let server = tokio::task::spawn_local(async move {
                    loop {
                        let (s, _) = listener.accept().await.unwrap();
                        tokio::task::spawn_local(async move {
                            handle_connection(s, ctx(), "t").await;
                        });
                    }
                });

                let mut a = TcpStream::connect(addr).await.unwrap();
                a.write_all(&frame(json!({"version": 1, "identifier": "Boh"})))
                    .await
                    .unwrap();
                let r = read_frame(&mut a).await.unwrap().unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&r).unwrap()["errorCode"],
                    ERR_UNKNOWN_REQUEST
                );
                // `a` resta aperta: `b` deve avere risposta lo stesso.
                let mut b = TcpStream::connect(addr).await.unwrap();
                b.write_all(&frame(json!({"version": 1, "identifier": "Boh"})))
                    .await
                    .unwrap();
                let r = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut b))
                    .await
                    .expect("la seconda connessione non deve aspettare la prima")
                    .unwrap()
                    .unwrap();
                assert_eq!(
                    serde_json::from_slice::<Value>(&r).unwrap()["errorCode"],
                    ERR_UNKNOWN_REQUEST
                );
                drop(a);
                drop(b);
                server.abort();
            })
            .await;
    }

    #[tokio::test]
    async fn json_rotto_chiude_con_errore() {
        let mut bad = (4i32).to_le_bytes().to_vec();
        bad.extend(b"nope");
        let out = dialogo(vec![bad], 1).await;
        assert_eq!(out[0]["errorCode"], ERR_INVALID_REQUEST);
    }
}
