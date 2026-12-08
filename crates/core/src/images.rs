//! A client for the web, and image URLs fetched with it for providers that take images
//! only inline.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::header::{CONTENT_TYPE, LOCATION, USER_AGENT};
use hyper::{Request, StatusCode};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use url::Url;

/// The largest image slopfarm fetches, OpenAI's limit for one image.
const MAX_BYTES: usize = 20 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
const REDIRECTS: usize = 5;

/// A client for GET requests to the web, over http or https.
pub(crate) type Web = Client<HttpsConnector<HttpConnector>, Empty<Bytes>>;

pub(crate) fn web() -> Web {
    let mut connector = HttpConnector::new();
    connector.enforce_http(false);
    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .enable_http2()
        .wrap_connector(connector);
    Client::builder(TokioExecutor::new()).build(connector)
}

/// The image at an http(s) URL as a data URL.
pub(crate) async fn inline(web: &Web, url: &str) -> Result<String, String> {
    tokio::time::timeout(TIMEOUT, fetch(web, url))
        .await
        .unwrap_or_else(|_| Err(format!("fetching took more than {} seconds", TIMEOUT.as_secs())))
}

async fn fetch(web: &Web, url: &str) -> Result<String, String> {
    let mut url = Url::parse(url).map_err(|e| format!("{e}"))?;
    for _ in 0..=REDIRECTS {
        if !matches!(url.scheme(), "http" | "https") {
            return Err("only http and https URLs can be fetched".into());
        }
        // Many image hosts refuse requests without a user agent.
        let request = Request::get(url.as_str())
            .header(USER_AGENT, "slopfarm")
            .body(Empty::new())
            .map_err(|e| format!("{e}"))?;
        let response = web.request(request).await.map_err(|e| format!("{e}"))?;
        let status = response.status();
        if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
            let location = response.headers().get(LOCATION).and_then(|l| l.to_str().ok());
            url = (url.join(location.ok_or("a redirect without location")?)).map_err(|e| format!("{e}"))?;
            continue;
        }
        if !status.is_success() {
            return Err(format!("the server answered {status}"));
        }
        let kind = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|t| t.to_str().ok())
            .unwrap_or_default();
        let kind = kind.split(';').next().unwrap_or_default().trim().to_owned();
        if !kind.starts_with("image/") {
            return Err(format!("the content is {kind:?}, not an image"));
        }
        let body = Limited::new(response.into_body(), MAX_BYTES)
            .collect()
            .await
            .map_err(|e| format!("{e}"))?
            .to_bytes();
        return Ok(format!("data:{kind};base64,{}", STANDARD.encode(body)));
    }
    Err(format!("more than {REDIRECTS} redirects"))
}
