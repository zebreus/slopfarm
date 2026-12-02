//! Image URLs fetched for providers that take images only inline.

use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::header::{CONTENT_TYPE, LOCATION, USER_AGENT};
use hyper::{Request, StatusCode, Uri};
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;

/// The largest image slopfarm fetches, OpenAI's limit for one image.
const MAX_BYTES: usize = 20 << 20;
const TIMEOUT: Duration = Duration::from_secs(30);
const REDIRECTS: usize = 5;

/// Fetches images to send them inline.
#[derive(Debug)]
pub(crate) struct Images {
    http: Client<HttpsConnector<HttpConnector>, Empty<Bytes>>,
}

impl Images {
    pub(crate) fn new() -> Self {
        let mut connector = HttpConnector::new();
        connector.enforce_http(false);
        let connector = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .enable_http2()
            .wrap_connector(connector);
        Self {
            http: Client::builder(TokioExecutor::new()).build(connector),
        }
    }

    /// The image at an http(s) URL as a data URL.
    pub(crate) async fn inline(&self, url: &str) -> Result<String, String> {
        tokio::time::timeout(TIMEOUT, self.fetch(url))
            .await
            .unwrap_or_else(|_| Err(format!("fetching took more than {} seconds", TIMEOUT.as_secs())))
    }

    async fn fetch(&self, url: &str) -> Result<String, String> {
        let mut uri: Uri = url.parse().map_err(|e| format!("{e}"))?;
        for _ in 0..=REDIRECTS {
            if !matches!(uri.scheme_str(), Some("http" | "https")) {
                return Err("only http and https URLs can be fetched".into());
            }
            // Many image hosts refuse requests without a user agent.
            let request = Request::get(uri.clone())
                .header(USER_AGENT, "slopfarm")
                .body(Empty::new())
                .map_err(|e| format!("{e}"))?;
            let response = self.http.request(request).await.map_err(|e| format!("{e}"))?;
            let status = response.status();
            if status.is_redirection() && status != StatusCode::NOT_MODIFIED {
                let location = response.headers().get(LOCATION).and_then(|l| l.to_str().ok());
                uri = redirect(&uri, location.ok_or("a redirect without location")?)?;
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
}

/// Where a redirect from `from` to `location` leads.
fn redirect(from: &Uri, location: &str) -> Result<Uri, String> {
    let absolute = match (location.starts_with('/'), from.scheme_str(), from.authority()) {
        (true, Some(scheme), Some(authority)) => format!("{scheme}://{authority}{location}"),
        _ => location.to_owned(),
    };
    absolute.parse().map_err(|e| format!("{e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn redirects_resolve() {
        let from: Uri = "https://a.example/x/y.png?q".parse().unwrap();
        assert_eq!(redirect(&from, "/z.png").unwrap(), "https://a.example/z.png");
        assert_eq!(redirect(&from, "http://b.example/w").unwrap(), "http://b.example/w");
    }
}
