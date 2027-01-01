use super::middleware::WasmProxyMiddleware;
use plist::Dictionary;
use plist_macro::plist_to_xml_string;
use plist_macro::pretty_print_dictionary;
#[cfg(not(feature = "wasm"))]
use reqwest::Certificate;
use reqwest::{
    ClientBuilder,
    header::{HeaderMap, HeaderValue},
};
use reqwest_middleware::ClientBuilder as MwClientBuilder;
use rootcause::prelude::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;
use tracing::debug;
use tracing::warn;

#[cfg(not(feature = "wasm"))]
use crate::sideload::cert_identity::APPLE_ROOT;
use crate::{SideloadError, anisette::AnisetteClientInfo, util::plist::PlistDataExtract};

const URL_BAG: &str = "https://gsa.apple.com/grandslam/GsService2/lookup";

// [altkeeper patch, from isideload 1.0.2] The client identity presented to Apple. Since December
// 2026 GrandSlam rejects logins (HTTP 503, -20970, -29004 "environment mismatch") when these
// values are outdated or disagree with each other, so they must be updated together. The anisette
// identity must also have been provisioned with them.
pub const CLIENT_INFO: &str =
    "<MacBookPro17,1> <Mac OS X;27.2.1;26B131> <com.apple.AuthKit/1 (com.apple.akd/1.0)>";
pub const CLIENT_USER_AGENT: &str = "akd/1.0 CFNetwork/3896.200.61 Darwin/27.2.0";
pub const CLIENT_SERIAL_NUMBER: &str = "C02000010000";
pub const CLIENT_APP_NAME: &str = "isideload";
pub const CLIENT_BUNDLE_ID: &str = "me.nabdev.isideload";

/// Con ALTKEEPER_DEBUG (o la vecchia ALTREFRESH_DEBUG) impostata, stampa su stderr come risponde Apple a ogni richiesta:
/// stato, versione HTTP, intestazioni e, se è un errore, il corpo. Mai il corpo di una richiesta
/// (ha la prova della password e i dati anisette) né quello di una risposta riuscita.
fn gs_debug() -> bool {
    std::env::var_os("ALTKEEPER_DEBUG").is_some() || std::env::var_os("ALTREFRESH_DEBUG").is_some()
}

/// Numero d'ordine delle richieste a GrandSlam, per riconoscerle nel debug.
static GS_SEQ: AtomicUsize = AtomicUsize::new(0);

pub struct GrandSlam {
    pub client: reqwest_middleware::ClientWithMiddleware,
    pub client_info: AnisetteClientInfo,
    url_bag: Dictionary,
}

impl GrandSlam {
    /// Create a new GrandSlam instance
    ///
    /// # Arguments
    /// - `client`: The reqwest client to use for requests
    pub async fn new(
        client_info: AnisetteClientInfo,
        debug: bool,
        proxy_url: Option<String>,
    ) -> Result<Self, Report> {
        let client =
            Self::build_reqwest_client(debug, proxy_url).context("Failed to build HTTP client")?;
        let base_headers = Self::base_headers(&client_info, false)?;
        let url_bag = Self::fetch_url_bag(&client, base_headers).await?;
        Ok(Self {
            client,
            client_info,
            url_bag,
        })
    }

    /// Fetch the URL bag from GrandSlam and cache it
    pub async fn fetch_url_bag(
        client: &reqwest_middleware::ClientWithMiddleware,
        base_headers: HeaderMap,
    ) -> Result<Dictionary, Report> {
        debug!("Fetching URL bag from GrandSlam");
        let n = GS_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let started = Instant::now();
        let resp = client
            .get(URL_BAG)
            .headers(base_headers)
            .send()
            .await
            .context("Failed to fetch URL Bag")?;
        if gs_debug() {
            eprintln!(
                "[gs #{n}] GET {URL_BAG} -> {} {:?} remote={:?} in {:?}",
                resp.status(),
                resp.version(),
                resp.remote_addr(),
                started.elapsed()
            );
        }
        let resp = resp
            .text()
            .await
            .context("Failed to read URL Bag response text")?;

        let dict: Dictionary =
            plist::from_bytes(resp.as_bytes()).context("Failed to parse URL Bag plist")?;
        let urls = dict
            .get("urls")
            .and_then(|v| v.as_dictionary())
            .cloned()
            .ok_or_else(|| report!("URL Bag plist missing 'urls' dictionary"))?;

        Ok(urls)
    }

    pub fn get_url(&self, key: &str) -> Result<String, Report> {
        let url = self
            .url_bag
            .get_string(key)
            .context("Unable to find key in URL bag")?;
        Ok(url)
    }

    pub fn get(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub fn get_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .get(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn put_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .put(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn post(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub fn post_sms(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .post(url)
            .headers(Self::base_headers(&self.client_info, true)?);

        Ok(builder)
    }

    pub fn patch(&self, url: &str) -> Result<reqwest_middleware::RequestBuilder, Report> {
        let builder = self
            .client
            .patch(url)
            .headers(Self::base_headers(&self.client_info, false)?);

        Ok(builder)
    }

    pub async fn plist_request(
        &self,
        url: &str,
        body: &Dictionary,
        additional_headers: Option<HeaderMap>,
        retry_limit: Option<u32>,
    ) -> Result<Dictionary, Report> {
        let debug_on = gs_debug();
        let n = GS_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
        let started = Instant::now();
        let request_xml = plist_to_xml_string(body);
        if debug_on {
            let extra: Vec<String> = additional_headers
                .iter()
                .flat_map(|h| h.iter().map(|(k, v)| format!("{k}: {v:?}")))
                .collect();
            eprintln!(
                "[gs #{n}] POST {url} body={} B client-info={:?} ua={:?} extra-headers={extra:?}",
                request_xml.len(),
                self.client_info.client_info,
                self.client_info.user_agent
            );
        }
        let sent = self
            .post(url)?
            .headers(
                additional_headers
                    .clone()
                    .unwrap_or_else(reqwest::header::HeaderMap::new),
            )
            .body(request_xml)
            .send()
            .await;
        if debug_on
            && let Err(e) = &sent
        {
            eprintln!("[gs #{n}] send error after {:?}: {e:?}", started.elapsed());
        }
        let result = sent.context("Failed to send grandslam request")?;

        if let Some(retries) = retry_limit
            && result.status() == reqwest::StatusCode::TOO_MANY_REQUESTS
        {
            if retries > 0 {
                warn!(
                    "Received 429 Too Many Requests, retrying request ({} retries left)",
                    retries
                );
                return Box::pin(self.plist_request(
                    url,
                    body,
                    additional_headers,
                    Some(retries - 1),
                ))
                .await;
            } else {
                bail!("Received 429 Too Many Requests, no retries left");
            }
        }

        if debug_on {
            eprintln!(
                "[gs #{n}] -> {} {:?} remote={:?} in {:?}",
                result.status(),
                result.version(),
                result.remote_addr(),
                started.elapsed()
            );
            for (k, v) in result.headers() {
                eprintln!("[gs #{n}]   {k}: {v:?}");
            }
        }

        if let Some(e) = result.error_for_status_ref().err() {
            if debug_on {
                let text = result.text().await.unwrap_or_default();
                let head: String = text.chars().take(800).collect();
                eprintln!("[gs #{n}] error body ({} B): {head}", text.len());
            }
            Err::<(), _>(e).context("Received error response from grandslam")?;
            unreachable!("error_for_status_ref gave an error");
        }
        let resp = result
            .text()
            .await
            .context("Failed to read grandslam response as text")?;

        let dict: Dictionary = plist::from_bytes(resp.as_bytes())
            .context("Failed to parse grandslam response plist")
            .attach_with(|| resp.clone())?;

        let response_plist = dict
            .get("Response")
            .and_then(|v| v.as_dictionary())
            .cloned()
            .ok_or_else(|| {
                report!("grandslam response missing 'Response'")
                    .attach(pretty_print_dictionary(&dict))
            })?;

        if debug_on {
            // Solo "Status" (codice e messaggio d'errore di Apple): il resto ha token e chiavi.
            eprintln!(
                "[gs #{n}] ok, {} B, Status={:?}",
                resp.len(),
                response_plist.get("Status")
            );
        }

        Ok(response_plist)
    }

    fn base_headers(
        client_info: &AnisetteClientInfo,
        sms: bool,
    ) -> Result<reqwest::header::HeaderMap, Report> {
        let mut headers = reqwest::header::HeaderMap::new();
        if !sms {
            headers.insert("Content-Type", HeaderValue::from_static("text/x-xml-plist"));
            headers.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        } else {
            headers.insert("Content-Type", HeaderValue::from_static("application/json"));
            headers.insert("Accept", HeaderValue::from_static("application/json"));
        }
        headers.insert(
            "X-Mme-Client-Info",
            HeaderValue::from_str(&client_info.client_info)?,
        );
        headers.insert(
            "User-Agent",
            HeaderValue::from_str(&client_info.user_agent)?,
        );
        headers.insert(
            "X-Apple-Client-App-Name",
            HeaderValue::from_static(CLIENT_APP_NAME),
        );
        headers.insert(
            "X-Apple-I-Client-Bundle-Id",
            HeaderValue::from_static(CLIENT_BUNDLE_ID),
        );
        headers.insert(
            "X-Apple-I-SRL-NO",
            HeaderValue::from_static(CLIENT_SERIAL_NUMBER),
        );
        headers.insert(
            "X-Xcode-Version",
            HeaderValue::from_static("27.0 (27A5218g)"),
        );
        headers.insert(
            "X-Apple-App-Info",
            HeaderValue::from_static("com.apple.gs.xcode.auth"),
        );
        headers.insert(
            reqwest::header::CONNECTION,
            HeaderValue::from_static("close"),
        );

        Ok(headers)
    }

    /// Build a reqwest client with the Apple root certificate
    ///
    /// # Arguments
    /// - `debug`: DANGER, If true, accept invalid certificates and enable verbose connection logging
    /// # Errors
    /// Returns an error if the reqwest client cannot be built
    pub fn build_reqwest_client(
        #[cfg(not(feature = "wasm"))] debug: bool,
        #[cfg(feature = "wasm")] _debug: bool,
        proxy_url: Option<String>,
    ) -> Result<reqwest_middleware::ClientWithMiddleware, Report> {
        #[cfg(not(feature = "wasm"))]
        let cert = Certificate::from_der(APPLE_ROOT)?;
        // Il bordo di Apple lascia passare solo ~2 richieste per connessione e rifiuta il resto
        // (AltSign: sessione nuova e una sola connessione per ogni richiesta). Quindi: HTTP/1.1,
        // niente riuso e "Connection: close" su tutte.
        #[cfg(not(feature = "wasm"))]
        let mut close = HeaderMap::new();
        #[cfg(not(feature = "wasm"))]
        close.insert("Connection", HeaderValue::from_static("close"));
        #[cfg(not(feature = "wasm"))]
        let client = ClientBuilder::new()
            .add_root_certificate(cert)
            .http1_only()
            .http1_title_case_headers()
            .pool_max_idle_per_host(0)
            .default_headers(close)
            .danger_accept_invalid_certs(debug)
            .connection_verbose(debug);
        // Su macOS parla con Apple con il TLS di sistema (Security.framework), come i client Apple.
        #[cfg(all(not(feature = "wasm"), target_os = "macos"))]
        let client = client.tls_backend_native();
        #[cfg(not(feature = "wasm"))]
        let client = client.build()?;
        #[cfg(feature = "wasm")]
        let client = ClientBuilder::new().build()?;

        let builder = MwClientBuilder::new(client);
        let builder = if let Some(proxy_url) = proxy_url {
            builder.with(WasmProxyMiddleware::new(proxy_url))
        } else {
            builder
        };
        Ok(builder.build())
    }
}

pub trait GrandSlamErrorChecker {
    fn check_grandslam_error(self) -> Result<Dictionary, Report<SideloadError>>;
}

impl GrandSlamErrorChecker for Dictionary {
    fn check_grandslam_error(self) -> Result<Self, Report<SideloadError>> {
        let result = match self.get("Status") {
            Some(plist::Value::Dictionary(d)) => d,
            _ => &self,
        };

        if result.get_signed_integer("ec").unwrap_or(0) != 0 {
            bail!(SideloadError::AuthWithMessage(
                result.get_signed_integer("ec").unwrap_or(-1),
                result.get_str("em").unwrap_or("Unknown error").to_string(),
            ))
        }

        Ok(self)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Apple answers -29004 when the parts of the client identity disagree.
    #[test]
    fn requests_present_one_consistent_client_identity() {
        let info = AnisetteClientInfo {
            client_info: CLIENT_INFO.to_string(),
            user_agent: CLIENT_USER_AGENT.to_string(),
        };
        for sms in [false, true] {
            let headers = GrandSlam::base_headers(&info, sms).unwrap();
            for (name, expected) in [
                ("X-Mme-Client-Info", CLIENT_INFO),
                ("User-Agent", CLIENT_USER_AGENT),
                ("X-Apple-I-SRL-NO", CLIENT_SERIAL_NUMBER),
                ("X-Apple-Client-App-Name", "isideload"),
                ("X-Apple-I-Client-Bundle-Id", "me.nabdev.isideload"),
                ("X-Apple-App-Info", "com.apple.gs.xcode.auth"),
            ] {
                assert_eq!(headers.get(name).unwrap(), expected, "{name}");
            }
        }
    }
}
