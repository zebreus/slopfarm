//! A client for the web, and image URLs fetched with it for providers that take images
//! only inline.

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

/// Fetches images to send them inline.
#[derive(Debug)]
pub(crate) struct Images {
    http: Web,
}

impl Images {
    pub(crate) fn new() -> Self {
        Self { http: web() }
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

/// Where a redirect from `from` to `location` leads: an absolute URL, one without its
/// scheme, a path, or a path relative to the directory of `from`.
fn redirect(from: &Uri, location: &str) -> Result<Uri, String> {
    let scheme = from.scheme_str().unwrap_or("http");
    let authority = from.authority().map_or("", |a| a.as_str());
    let has_scheme = location.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.bytes().all(|b| b.is_ascii_alphanumeric() || b"+-.".contains(&b))
    });
    let absolute = if has_scheme {
        location.to_owned()
    } else if location.starts_with("//") {
        format!("{scheme}:{location}")
    } else if location.starts_with('/') {
        format!("{scheme}://{authority}{location}")
    } else {
        let directory = from.path().rsplit_once('/').map_or("", |(directory, _)| directory);
        format!("{scheme}://{authority}{directory}/{location}")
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
        assert_eq!(redirect(&from, "//c.example/v.png").unwrap(), "https://c.example/v.png");
        assert_eq!(redirect(&from, "u.png").unwrap(), "https://a.example/x/u.png");
    }
}
