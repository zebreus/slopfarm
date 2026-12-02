use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http::header::{AUTHORIZATION, CONTENT_TYPE, HeaderName, HeaderValue, RETRY_AFTER};
use http::{HeaderMap, Method, Request, Response, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper_rustls::{HttpsConnector, HttpsConnectorBuilder};
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use slopfarm_types::{ErrorBody, ModelList};

use crate::stream::read_json;
use crate::{Capabilities, Dialect, Error, EventStream, Normalize, Wire};

/// The largest error body that is read; the rest is cut off.
const ERROR_BODY_LIMIT: usize = 64 * 1024;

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
    http: hyper_util::client::legacy::Client<HttpsConnector<HttpConnector>, Full<Bytes>>,
    base: Arc<str>,
    headers: HeaderMap,
    timeout: Duration,
    idle_timeout: Duration,
    dialect: Dialect,
    capabilities: Arc<Capabilities>,
    key: Option<Arc<str>>,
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
        let mut connector = HttpConnector::new();
        connector.enforce_http(false);
        connector.set_nodelay(true);
        connector.set_connect_timeout(Some(Duration::from_secs(10)));
        let connector = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_all_versions()
            .wrap_connector(connector);
        let http = hyper_util::client::legacy::Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(90))
            .build(connector);
        let client = Self {
            http,
            base: base.into(),
            headers: HeaderMap::new(),
            timeout: Duration::from_secs(600),
            idle_timeout: Duration::from_secs(300),
            dialect: Dialect::Generic,
            capabilities: Arc::default(),
            key: None,
        };
        Ok(client.with_dialect(Dialect::detect(base)))
    }

    /// The dialect of the API, with the capabilities it implies.
    pub fn with_dialect(mut self, dialect: Dialect) -> Self {
        self.dialect = dialect;
        self.capabilities = Arc::new(dialect.capabilities());
        match self.key.take() {
            Some(key) => self.api_key(&key).expect("the key was valid before"),
            None => self,
        }
    }

    pub fn dialect(&self) -> Dialect {
        self.dialect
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

    /// Fails with [`Error::Unsupported`] if the request needs a feature that the API
    /// lacks, streamed or not.
    pub fn check(&self, request: &impl Wire, streaming: bool) -> Result<(), Error> {
        let missing = self.capabilities.first_missing(request.features_when(streaming));
        missing.map_or(Ok(()), |feature| Err(Error::Unsupported(feature)))
    }

    /// How long a response may take: a whole response, or the start of a stream.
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
    pub fn api_key(mut self, key: &str) -> Result<Self, Error> {
        let (name, bearer) = self.dialect.auth_header();
        let value = if bearer {
            format!("Bearer {key}")
        } else {
            key.to_owned()
        };
        let mut value =
            HeaderValue::try_from(value).map_err(|_| Error::Config("API key is not a valid header value".into()))?;
        value.set_sensitive(true);
        self.headers.remove(AUTHORIZATION);
        self.headers.remove("api-key");
        self.key = Some(key.into());
        Ok(self.with_header(name, value))
    }

    /// Sends a header with every request, for example to identify the application.
    pub fn header(self, name: &str, value: &str) -> Result<Self, Error> {
        let name = HeaderName::try_from(name).map_err(|_| Error::Config(format!("invalid header name {name:?}")))?;
        let value =
            HeaderValue::try_from(value).map_err(|_| Error::Config(format!("invalid value for header {name}")))?;
        Ok(self.with_header(name, value))
    }

    /// Sends a header whose value is a secret with every request, such as the
    /// `cf-aig-authorization` of Cloudflare's AI Gateway.
    pub fn secret_header(self, name: &str, value: &str) -> Result<Self, Error> {
        let name = HeaderName::try_from(name).map_err(|_| Error::Config(format!("invalid header name {name:?}")))?;
        let mut value =
            HeaderValue::try_from(value).map_err(|_| Error::Config(format!("invalid value for header {name}")))?;
        value.set_sensitive(true);
        Ok(self.with_header(name, value))
    }

    fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.insert(name, value);
        self
    }

    /// Sends a request and reads the whole response. It turns streaming off in the
    /// request; the request stays with the caller, who may send it again.
    pub async fn send<E>(&self, request: &mut E) -> Result<E::Response, Error>
    where
        E: Wire,
        E::Response: Normalize,
    {
        *request.stream_mut() = None;
        *request.stream_options_mut() = None;
        self.check(request, false)?;
        let body = self.encode(request)?;
        self.timed(async {
            let response = self.execute(Method::POST, E::PATH, body).await?;
            read_json(response.into_body()).await
        })
        .await
    }

    /// Sends a request and streams the response. It turns streaming on in the request;
    /// the request stays with the caller, who may send it again.
    pub async fn stream<E>(&self, request: &mut E) -> Result<EventStream<E::Chunk>, Error>
    where
        E: Wire,
        E::Response: Normalize,
        E::Chunk: Normalize,
    {
        *request.stream_mut() = Some(true);
        self.check(request, true)?;
        let body = self.encode(request)?;
        let response = self.timed(self.execute(Method::POST, E::PATH, body)).await?;
        let json = response
            .headers()
            .get(CONTENT_TYPE)
            .is_some_and(|t| t.as_bytes().starts_with(b"application/json"));
        if json {
            // The provider ignored the stream flag and answered in one piece.
            let whole: E::Response = self.timed(read_json(response.into_body())).await?;
            return Ok(EventStream::whole(E::into_chunk(whole)));
        }
        Ok(EventStream::new(response.into_body(), self.idle_timeout))
    }

    /// Lists the models of the API.
    pub async fn models(&self) -> Result<ModelList, Error> {
        self.timed(async {
            let response = self.execute(Method::GET, "/models", Full::default()).await?;
            let bytes = response.into_body().collect().await.map_err(Error::Body)?.to_bytes();
            serde_json::from_slice(&bytes).map_err(Error::Decode)
        })
        .await
    }

    /// Passes a request about stored chat completions on, such as `GET /{id}/messages`
    /// below `/chat/completions`, and returns the JSON answer.
    pub async fn stored(&self, method: Method, path_and_query: &str, body: Bytes) -> Result<Bytes, Error> {
        self.timed(async {
            let path = format!("/chat/completions{path_and_query}");
            let response = self.execute(method, &path, Full::new(body)).await?;
            Ok(response.into_body().collect().await.map_err(Error::Body)?.to_bytes())
        })
        .await
    }

    /// The JSON body of a request, as the dialect spells it.
    fn encode<E: Wire>(&self, request: &E) -> Result<Full<Bytes>, Error> {
        let spelled = request.spell(self.dialect);
        serde_json::to_vec(spelled.as_ref().unwrap_or(request))
            .map(Full::from)
            .map_err(Error::Encode)
    }

    async fn timed<T>(&self, work: impl Future<Output = Result<T, Error>>) -> Result<T, Error> {
        tokio::time::timeout(self.timeout, work)
            .await
            .map_err(|_| Error::Timeout)?
    }

    async fn execute(&self, method: Method, path: &str, body: Full<Bytes>) -> Result<Response<Incoming>, Error> {
        let mut request = Request::new(body);
        *request.method_mut() = method;
        *request.uri_mut() = format!("{}{path}", self.base)
            .parse()
            .map_err(|_| Error::Config(format!("invalid URL for {path}")))?;
        *request.headers_mut() = self.headers.clone();
        request
            .headers_mut()
            .insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));

        let response = self.http.request(request).await.map_err(Error::Request)?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let retry_after = response.headers().get(RETRY_AFTER).cloned();
        let mut body = ErrorBody::from_bytes(&read_prefix(response.into_body(), ERROR_BODY_LIMIT).await);
        if body.message.is_empty() {
            body.message = status.to_string();
        }
        Err(Error::Api {
            status,
            body: Box::new(body),
            retry_after,
        })
    }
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
