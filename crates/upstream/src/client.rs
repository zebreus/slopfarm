use std::collections::BTreeMap;
use std::future::Future;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use http::header::{CONTENT_TYPE, HeaderName, HeaderValue, LOCATION, RETRY_AFTER, USER_AGENT};
use http::{HeaderMap, Method, Request, Response, Uri};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use ipnet::IpNet;
use serde::de::DeserializeOwned;
use slopfarm_types::{ModelList, Streamed};
use tokio::time::Instant;

use crate::error::{error_body, refusal_or};
use crate::normalize::Normalize;
use crate::reach::Reach;
use crate::signin::SignIn;
use crate::stream::EventStream;
use crate::stream::read_json;
use crate::tape::Track;
use crate::{Capabilities, Chunks, Dialect, Error, Found, Price, Search, Tape, Window, Wire, price};

/// The largest error body that is read; the rest is cut off.
const ERROR_BODY_LIMIT: usize = 64 * 1024;
/// How long a lookup may take: the model list, a web search, or the limits or prices of
/// the key.
const LOOKUP: Duration = Duration::from_secs(30);
/// How slopfarm names itself to the servers it asks.
const AGENT: HeaderValue = HeaderValue::from_static(concat!("slopfarm/", env!("CARGO_PKG_VERSION")));
/// The most redirects that a GET request to the web follows.
const REDIRECTS: usize = 5;

/// A client for GET requests to the web, such as for images, over http or https.
/// Cloning is cheap; clones share the connection pool.
#[derive(Debug, Clone)]
pub struct Web {
    http: Http,
    reach: Reach,
}

impl Default for Web {
    /// A client that reaches every address, for the URLs of the configuration.
    fn default() -> Self {
        Self::reaching(Reach::default())
    }
}

impl Web {
    /// A client that reaches only public addresses and those in the `private` networks,
    /// for URLs that consumers give, which must not lead to slopfarm's host or its LAN.
    pub fn public(private: Vec<IpNet>) -> Self {
        Self::reaching(Reach::public(private))
    }

    fn reaching(reach: Reach) -> Self {
        Self {
            http: http(reach.clone()),
            reach,
        }
    }

    /// The answer to a GET request with these headers, after up to 5 redirects, with its
    /// body of at most `limit` bytes; all within `timeout`. The headers, such as a key, go
    /// only to the origin of the URL.
    pub async fn get(
        &self,
        url: &str,
        mut headers: &[(&str, &str)],
        limit: usize,
        timeout: Duration,
    ) -> Result<Response<Bytes>, Error> {
        let invalid = |e: &dyn std::fmt::Display| Error::Config(format!("invalid URL {url}: {e}"));
        let mut url = url::Url::parse(url).map_err(|e| invalid(&e))?;
        let mut redirects = 0;
        timed(timeout, async {
            loop {
                // The resolver finds only the addresses that the client reaches, but an
                // address in the URL skips it.
                let ip = match url.host() {
                    Some(url::Host::Ipv4(ip)) => Some(IpAddr::V4(ip)),
                    Some(url::Host::Ipv6(ip)) => Some(IpAddr::V6(ip)),
                    _ => None,
                };
                if let Some(ip) = ip.filter(|&ip| !self.reach.allows(ip)) {
                    return Err(Error::Config(format!("{ip} is no public address")));
                }
                let mut request = Request::get(url.as_str()).header(USER_AGENT, AGENT);
                for (name, value) in headers {
                    request = request.header(*name, *value);
                }
                let response = (self
                    .http
                    .request(request.body(Full::default()).map_err(|e| invalid(&e))?)
                    .await)
                    .map_err(Error::Request)?;
                let location = (response.headers().get(LOCATION)).and_then(|to| url.join(to.to_str().ok()?).ok());
                match location {
                    Some(next) if response.status().is_redirection() && redirects < REDIRECTS => {
                        if next.origin() != url.origin() {
                            headers = &[];
                        }
                        (url, redirects) = (next, redirects + 1);
                    }
                    _ => {
                        let (parts, body) = response.into_parts();
                        let body = Limited::new(body, limit).collect().await.map_err(Error::Body)?;
                        return Ok(Response::from_parts(parts, body.to_bytes()));
                    }
                }
            }
        })
        .await
    }
}

impl Web {
    /// The body of the answer to a POST of `body`, which is of `content_type`, without
    /// redirects; an error for an answer that is no success.
    pub(crate) async fn post(&self, url: &str, content_type: &str, body: String) -> Result<Bytes, Error> {
        let request = (Request::post(url)
            .header(USER_AGENT, AGENT)
            .header(CONTENT_TYPE, content_type))
        .body(Full::from(body))
        .map_err(|e| Error::Config(format!("invalid URL {url}: {e}")))?;
        timed(LOOKUP, async {
            let response = self.http.request(request).await.map_err(Error::Request)?;
            let status = response.status();
            let body = (Limited::new(response.into_body(), ERROR_BODY_LIMIT).collect().await)
                .map_err(Error::Body)?
                .to_bytes();
            if status.is_success() {
                return Ok(body);
            }
            Err(Error::Api {
                status,
                body: Box::new(error_body(&body)),
                retry_after: None,
            })
        })
        .await
    }
}

/// An HTTP client for http and https URLs.
type Http = legacy::Client<HttpsConnector<HttpConnector<Reach>>, Full<Bytes>>;

/// A client that connects only to the addresses that `reach` allows.
fn http(reach: Reach) -> Http {
    let mut connector = HttpConnector::new_with_resolver(reach);
    connector.enforce_http(false);
    connector.set_nodelay(true);
    connector.set_connect_timeout(Some(Duration::from_secs(10)));
    let connector = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_all_versions()
        .wrap_connector(connector);
    legacy::Client::builder(TokioExecutor::new())
        .pool_idle_timeout(Duration::from_secs(90))
        .build(connector)
}

/// A client for one OpenAI-compatible API, such as `https://api.openai.com/v1`.
///
/// The client knows the [`Dialect`] of the API: it refuses requests that need what the
/// API lacks with [`Error::Unsupported`], spells requests the way the API expects, and
/// brings answers into the shape the OpenAI API promises.
///
/// Cloning is cheap; clones share the connection pool. Connections use HTTP/2 when
/// the server offers it and Nagle's algorithm is off, so small chunks are not delayed.
#[derive(Debug, Clone)]
pub struct Client {
    http: Http,
    base: Arc<str>,
    headers: HeaderMap,
    timeout: Duration,
    idle_timeout: Duration,
    dialect: Dialect,
    capabilities: Arc<Capabilities>,
    /// The API key, which each request carries as the dialect wants it; sensitive, so
    /// that `Debug` leaves it out.
    key: Option<HeaderValue>,
    /// Where requests and their answers are recorded, if anywhere.
    tape: Option<Tape>,
}

impl Client {
    /// A client for the API at `base_url`; paths such as `/chat/completions` go below it.
    /// The dialect is the one that [`Dialect::detect`] finds for the URL.
    pub fn new(base_url: &str) -> Result<Self, Error> {
        let base = base_url.trim_end_matches('/');
        let uri: Uri = base
            .parse()
            .map_err(|_| Error::Config(format!("invalid base URL {base_url:?}")))?;
        if !matches!(uri.scheme_str(), Some("http" | "https")) || uri.host().is_none() || uri.query().is_some() {
            return Err(Error::Config(format!(
                "base URL {base_url:?} is not an http(s) URL without query"
            )));
        }
        let client = Self {
            http: http(Reach::default()),
            base: base.into(),
            headers: HeaderMap::from_iter([(USER_AGENT, AGENT)]),
            timeout: Duration::from_secs(600),
            idle_timeout: Duration::from_secs(300),
            dialect: Dialect::Generic,
            capabilities: Arc::default(),
            key: None,
            tape: None,
        };
        Ok(client.with_dialect(Dialect::detect(base)))
    }

    /// The dialect of the API, with the capabilities it implies.
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self.capabilities = Arc::new(dialect.capabilities());
        self
    }

    /// Records the bodies of the requests that the client posts, and the bytes of their
    /// answers, on the tape if there is one.
    pub fn with_tape(mut self, tape: Option<Tape>) -> Self {
        self.tape = tape;
        self
    }

    /// What the API supports; requests that need anything else fail with
    /// [`Error::Unsupported`] before they are sent. Defaults to what the dialect supports.
    pub fn with_capabilities(mut self, capabilities: Capabilities) -> Self {
        self.capabilities = Arc::new(capabilities);
        self
    }

    pub fn capabilities(&self) -> &Capabilities {
        &self.capabilities
    }

    /// The URL of the API, without a trailing slash.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// Fails with [`Error::Unsupported`] if the request needs a feature that the API
    /// lacks, streamed or not.
    fn check(&self, request: &impl Wire, streaming: bool) -> Result<(), Error> {
        let missing = self.capabilities.first_missing(request.features_when(streaming));
        missing.map_or(Ok(()), |feature| Err(Error::Unsupported(feature)))
    }

    /// How long a response may take: a whole response, or a stream until its first event.
    /// Defaults to 10 minutes.
    pub fn timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// How long a stream may be silent before it counts as stalled. Defaults to 5 minutes.
    pub fn idle_timeout(mut self, idle_timeout: Duration) -> Self {
        self.idle_timeout = idle_timeout;
        self
    }

    /// Authenticates requests with the key: as `Authorization: Bearer <key>`, or as the
    /// dialect wants it.
    /// Codex's key is a sign-in, in the shape that [`SignIn`] reads: its access token, for
    /// the account that the token names; a sign-in without tokens leaves the client
    /// without a key.
    pub fn api_key(mut self, key: &str) -> Result<Self, Error> {
        let key = match self.dialect {
            Dialect::Codex => {
                let sign_in: SignIn =
                    serde_json::from_str(key).map_err(|e| Error::Config(format!("not a sign-in: {e}")))?;
                let Some(tokens) = sign_in.tokens else {
                    return Ok(self);
                };
                if let Some(account) = tokens.account() {
                    self = self.secret_header("chatgpt-account-id", &account)?;
                }
                tokens.access_token
            }
            _ => key.to_owned(),
        };
        let mut key =
            HeaderValue::try_from(key).map_err(|_| Error::Config("API key is not a valid header value".into()))?;
        key.set_sensitive(true);
        self.key = Some(key);
        Ok(self)
    }

    /// Sends a header with every request, for example to identify the application.
    /// Requests carry `User-Agent: slopfarm/<version>` unless it is set here.
    pub fn header(self, name: &str, value: &str) -> Result<Self, Error> {
        self.with_header(name, value, false)
    }

    /// Sends a header whose value is a secret with every request, such as the
    /// `cf-aig-authorization` of Cloudflare's AI Gateway.
    pub fn secret_header(self, name: &str, value: &str) -> Result<Self, Error> {
        self.with_header(name, value, true)
    }

    fn with_header(mut self, name: &str, value: &str, secret: bool) -> Result<Self, Error> {
        let name = HeaderName::try_from(name).map_err(|_| Error::Config(format!("invalid header name {name:?}")))?;
        let mut value =
            HeaderValue::try_from(value).map_err(|_| Error::Config(format!("invalid value for header {name}")))?;
        value.set_sensitive(secret);
        self.headers.insert(name, value);
        Ok(self)
    }

    /// Sends a request and reads the whole response. The caller turns streaming off in a
    /// request that may stream.
    pub async fn send<E: Wire>(&self, request: &E) -> Result<E::Response, Error> {
        self.check(request, false)?;
        timed(self.timeout, async {
            let (response, track) = self.post(request).await?;
            read_json(response.into_body(), &track).await
        })
        .await
    }

    /// Sends a request and streams the response. It turns streaming on in the request;
    /// the request stays with the caller, who may send it again.
    pub async fn stream<E: Wire + Streamed<Chunk: Normalize>>(
        &self,
        request: &mut E,
    ) -> Result<Chunks<E::Chunk>, Error> {
        *request.stream_mut() = Some(true);
        self.check(request, true)?;
        let start = Instant::now() + self.timeout;
        timed(self.timeout, async {
            // Codex speaks only the Responses API.
            if self.dialect == Dialect::Codex {
                return request.respond(self, start).await;
            }
            let (response, track) = self.post(request).await?;
            let json = response
                .headers()
                .get(CONTENT_TYPE)
                .is_some_and(|t| t.as_bytes().starts_with(b"application/json"));
            if json {
                // The provider ignored the stream flag and answered in one piece.
                let whole: E::Response = read_json(response.into_body(), &track).await?;
                return Ok(Box::pin(futures_util::stream::iter([Ok(E::into_chunk(whole))])) as Chunks<_>);
            }
            Ok(Box::pin(EventStream::new(response.into_body(), start, self.idle_timeout, track)) as Chunks<_>)
        })
        .await
    }

    /// Lists the models of the API; none for a provider that only searches the web.
    pub async fn models(&self) -> Result<ModelList, Error> {
        if !self.dialect.serves_models() {
            return Ok(ModelList::new(Vec::new()));
        }
        timed(LOOKUP, async {
            (self.dialect).read_models(&self.get(&self.url(self.dialect.models_path())).await?)
        })
        .await
    }

    /// What a web search finds, where the provider [searches](Dialect::searches) with the key.
    pub async fn search(&self, search: &Search) -> Result<Found, Error> {
        let (path, body) = (self.dialect.spell_search(search))
            .ok_or_else(|| Error::Config(format!("{} does not search the web", self.dialect)))?;
        let url = self.url(path);
        timed(LOOKUP, async {
            let answer = self.fetch(Method::POST, &url, Bytes::from(body.to_string())).await?;
            self.dialect.read_found(&answer, search)
        })
        .await
    }

    /// The usage limits of the key, if the provider reports them, on a plan that costs
    /// `plan_price` a month in USD.
    pub async fn quota(&self, plan_price: Option<f64>) -> Result<Option<Vec<Window>>, Error> {
        let Some(url) = self.dialect.usage_url(&self.base) else {
            return Ok(None);
        };
        timed(LOOKUP, async {
            let body = self.get(&url).await?;
            Ok(Some(self.dialect.read_usage(&body, SystemTime::now(), plan_price)?))
        })
        .await
    }

    /// The prices of the models that the key may use, by model, where the provider
    /// [publishes them](Dialect::publishes_prices); none elsewhere.
    pub async fn prices(&self) -> Result<BTreeMap<String, Price>, Error> {
        if !self.dialect.publishes_prices() {
            return Ok(BTreeMap::new());
        }
        timed(LOOKUP, async {
            let list = self.get(&format!("{}/api/pricing", origin(&self.base))).await?;
            let subscription = self.get(&self.url("/dashboard/billing/subscription")).await?;
            price::openlux(&list, &subscription)
        })
        .await
    }

    /// The body of a GET request.
    async fn get(&self, url: &str) -> Result<Bytes, Error> {
        self.fetch(Method::GET, url, Bytes::new()).await
    }

    /// The body of the answer to a request.
    async fn fetch(&self, method: Method, url: &str, body: Bytes) -> Result<Bytes, Error> {
        let response = (self.execute(method, url, Full::new(body), None, &Track::default())).await?;
        Ok(response
            .into_body()
            .collect()
            .await
            .map_err(|e| Error::Body(e.into()))?
            .to_bytes())
    }

    /// Passes a request about stored chat completions on, such as `GET /{id}/messages`
    /// below `/chat/completions`, and returns the JSON answer.
    pub async fn stored(&self, method: Method, path_and_query: &str, body: Bytes) -> Result<Bytes, Error> {
        let url = self.url(&format!("/chat/completions{path_and_query}"));
        timed(self.timeout, self.fetch(method, &url, body)).await
    }

    /// Posts a request as the dialect spells it, on the tape if there is one; the answer
    /// and where its bytes go.
    async fn post<E: Wire>(&self, request: &E) -> Result<(Response<Incoming>, Track), Error> {
        let spelled = request.spell(self.dialect);
        let body = serde_json::to_vec(spelled.as_ref().unwrap_or(request)).expect("wire types always serialize");
        let session = (self.dialect.session_header()).and_then(|name| Some((name, request.session()?)));
        self.post_body(E::PATH, body, session).await
    }

    /// Posts a body to a path below the base URL, on the tape if there is one; the answer
    /// and where its bytes go.
    async fn post_body(
        &self,
        path: &str,
        body: Vec<u8>,
        session: Option<(HeaderName, u64)>,
    ) -> Result<(Response<Incoming>, Track), Error> {
        let body = Bytes::from(body);
        let track = (self.tape.as_ref()).map_or_else(Track::default, |tape| tape.start(body.clone()));
        let response = (self.execute(Method::POST, &self.url(path), Full::new(body), session, &track)).await?;
        Ok((response, track))
    }

    /// Posts a body to a path below the base URL and streams the events of the answer,
    /// whose first may take until `start`.
    pub(crate) async fn post_events<T>(&self, path: &str, body: Vec<u8>, start: Instant) -> Result<Chunks<T>, Error>
    where
        T: DeserializeOwned + Normalize + Unpin + Send + 'static,
    {
        let (response, track) = self.post_body(path, body, None).await?;
        Ok(Box::pin(EventStream::new(
            response.into_body(),
            start,
            self.idle_timeout,
            track,
        )))
    }

    /// The URL of a path below the base URL.
    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.base)
    }

    async fn execute(
        &self,
        method: Method,
        url: &str,
        body: Full<Bytes>,
        session: Option<(HeaderName, u64)>,
        track: &Track,
    ) -> Result<Response<Incoming>, Error> {
        let mut request = Request::new(body);
        *request.method_mut() = method;
        *request.uri_mut() = url.parse().map_err(|_| Error::Config(format!("invalid URL {url}")))?;
        let headers = request.headers_mut();
        *headers = self.headers.clone();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        if let Some(key) = &self.key {
            let (name, bearer) = self.dialect.auth_header();
            let mut value = key.clone();
            if bearer {
                value = HeaderValue::from_bytes(&[b"Bearer ", key.as_bytes()].concat())
                    .expect("a valid key after a prefix");
                value.set_sensitive(true);
            }
            headers.insert(name, value);
        }
        if let Some((name, session)) = session {
            headers.insert(name, HeaderValue::from(session));
        }

        let response = self.http.request(request).await.map_err(Error::Request)?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let retry_after = (response.headers().get(RETRY_AFTER))
            .and_then(|after| after.to_str().ok()?.parse().ok())
            .map(Duration::from_secs);
        let bytes = read_prefix(response.into_body(), ERROR_BODY_LIMIT).await;
        track.record(&bytes);
        let mut body = error_body(&bytes);
        if body.message.is_empty() {
            body.message = status.to_string();
        }
        Err(refusal_or(&bytes, body, |body| Error::Api {
            status,
            body,
            retry_after,
        }))
    }
}

/// The result of `work`, or [`Error::Timeout`] after `limit`.
async fn timed<T>(limit: Duration, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
    tokio::time::timeout(limit, work).await.map_err(|_| Error::Timeout)?
}

/// The scheme and host of a URL, such as `https://api.openlux.ai` for
/// `https://api.openlux.ai/v1`.
pub(crate) fn origin(url: &str) -> &str {
    let host = url.find("://").map_or(0, |at| at + 3);
    url[host..].find('/').map_or(url, |path| &url[..host + path])
}

/// Up to `limit` bytes of a body; a body that fails counts as ended.
async fn read_prefix(mut body: Incoming, limit: usize) -> Vec<u8> {
    let mut bytes = Vec::new();
    while bytes.len() < limit
        && let Some(Ok(frame)) = body.frame().await
    {
        if let Some(data) = frame.data_ref() {
            bytes.extend_from_slice(&data[..data.len().min(limit - bytes.len())]);
        }
    }
    bytes
}
