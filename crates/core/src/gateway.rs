//! Routes consumer requests to providers.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use futures_util::StreamExt;
use futures_util::future::join_all;
use slopfarm_downstream::{Answer, Error, Reply, Service, StatusCode, Stored};
use slopfarm_types::{ChatRequest, CompletionRequest, Endpoint, Model, ModelList};
use slopfarm_upstream::Feature;

use crate::config::{Config, ConfigError, instant};
use crate::emulate::{self, Emulate, FanIn, Fixed, Upstream, fix_whole, merge};
use crate::images::Images;
use crate::journal::{Journal, Record, Store};
use crate::meter::{Metered, Ticket};
use crate::secret::{Watched, create_key};

/// How long listing the models of one provider may take.
const MODELS_TIMEOUT: Duration = Duration::from_secs(10);

/// The gateway. It serves the consumer API through [`slopfarm_downstream::router`].
#[derive(Debug)]
pub struct Gateway {
    providers: HashMap<String, Provider>,
    aliases: HashMap<String, Vec<Target>>,
    /// `None` if the API is open.
    clients: Option<Clients>,
    journal: Journal,
    store: Store,
    images: Images,
}

/// The clients by API key.
type Clients = Watched<HashMap<String, Arc<Caller>>>;

#[derive(Debug)]
struct Provider {
    name: Arc<str>,
    client: Watched<slopfarm_upstream::Client>,
}

/// A model of a provider.
#[derive(Debug)]
struct Target {
    provider: String,
    model: String,
}

/// A client of the API, as its key identifies it.
#[derive(Debug)]
pub struct Caller {
    pub name: Arc<str>,
    models: Option<Vec<String>>,
    expires: Option<SystemTime>,
}

impl Caller {
    fn may_use(&self, model: &str) -> bool {
        self.models.as_ref().is_none_or(|patterns| {
            patterns.iter().any(|pattern| match pattern.strip_suffix('*') {
                Some(prefix) => model.starts_with(prefix),
                None => model == pattern,
            })
        })
    }
}

impl Gateway {
    /// Sets up the providers and clients of `config`, reading their secrets and
    /// creating missing client keys.
    pub fn new(config: &Config, journal: Journal, store: Store) -> Result<Self, ConfigError> {
        let mut providers = HashMap::new();
        for (name, provider) in &config.providers {
            if name.contains('/') {
                return Err(ConfigError::Invalid(format!("provider name {name:?} contains '/'")));
            }
            let invalid =
                |name: &str, e: slopfarm_upstream::Error| ConfigError::Invalid(format!("provider {name}: {e}"));
            let mut base = slopfarm_upstream::Client::new(&provider.base_url)
                .map_err(|e| invalid(name, e))?
                .timeout(Duration::from_secs(provider.timeout))
                .idle_timeout(Duration::from_secs(provider.idle_timeout));
            base = base
                .with_dialect(provider.dialect())
                .with_capabilities(provider.capabilities());
            tracing::debug!(provider = name, dialect = ?base.dialect(), lacks = ?base.capabilities().lacks().collect::<Vec<_>>(), "provider");
            for (header, value) in &provider.headers {
                base = base.header(header, value).map_err(|e| invalid(name, e))?;
            }
            // The key file first, then the files of the secret headers, in this order.
            let has_key = provider.api_key_file.is_some();
            let secret_names: Vec<String> = provider.secret_headers.keys().cloned().collect();
            let files = provider
                .api_key_file
                .iter()
                .chain(provider.secret_headers.values())
                .cloned()
                .collect();
            let owner = name.clone();
            let client = Watched::new(files, move |secrets| {
                let (key, values) = if has_key {
                    (secrets.first(), &secrets[1..])
                } else {
                    (None, secrets)
                };
                let mut client = base.clone();
                if let Some(key) = key {
                    client = client.api_key(key).map_err(|e| invalid(&owner, e))?;
                }
                for (header, value) in secret_names.iter().zip(values) {
                    client = client.secret_header(header, value).map_err(|e| invalid(&owner, e))?;
                }
                Ok(client)
            })?;
            providers.insert(
                name.clone(),
                Provider {
                    name: name.as_str().into(),
                    client,
                },
            );
        }

        let mut aliases = HashMap::new();
        for (alias, targets) in &config.aliases {
            let targets = targets
                .list()
                .iter()
                .map(|target| {
                    target
                        .split_once('/')
                        .filter(|(provider, _)| providers.contains_key(*provider))
                        .map(|(provider, model)| Target {
                            provider: provider.into(),
                            model: model.into(),
                        })
                        .ok_or_else(|| {
                            ConfigError::Invalid(format!("alias {alias}: {target:?} is not <provider>/<model>"))
                        })
                })
                .collect::<Result<Vec<_>, _>>()?;
            if targets.is_empty() {
                return Err(ConfigError::Invalid(format!("alias {alias} has no targets")));
            }
            aliases.insert(alias.clone(), targets);
        }

        Ok(Self {
            providers,
            aliases,
            clients: clients(config)?,
            journal,
            store,
            images: Images::new(),
        })
    }

    /// The providers to try for a requested model, with the providers' model names.
    fn route(&self, model: &str) -> Result<Vec<(&Provider, String)>, Error> {
        if let Some(targets) = self.aliases.get(model) {
            return Ok(targets
                .iter()
                .map(|t| (&self.providers[&t.provider], t.model.clone()))
                .collect());
        }
        model
            .split_once('/')
            .and_then(|(provider, model)| Some(vec![(self.providers.get(provider)?, model.to_owned())]))
            .ok_or_else(|| model_not_found(model))
    }

    /// Where to list stored completions: the provider of the `model` query parameter.
    fn stored_list(&self, caller: &Option<Arc<Caller>>, query: &str) -> Result<(&Provider, String), Error> {
        if caller.is_some() {
            // The provider's list holds the completions of all clients.
            return Err(Error::forbidden("with client keys, read stored chat completions by ID"));
        }
        let pairs: Vec<(String, String)> = form_urlencoded::parse(query.as_bytes()).into_owned().collect();
        let model = pairs
            .iter()
            .find(|(name, _)| name == "model")
            .map(|(_, value)| value.as_str());
        let model =
            model.ok_or_else(|| Error::bad_request("listing stored chat completions needs the model parameter"))?;
        let (provider, upstream_model) = self.route(model)?.swap_remove(0);
        let mut rewritten = form_urlencoded::Serializer::new(String::new());
        for (name, value) in &pairs {
            rewritten.append_pair(name, if name == "model" { &upstream_model } else { value });
        }
        Ok((provider, format!("?{}", rewritten.finish())))
    }
}

/// The clients by key, creating keys that do not exist yet; `None` without clients.
fn clients(config: &Config) -> Result<Option<Clients>, ConfigError> {
    if config.clients.is_empty() {
        return Ok(None);
    }
    let mut files: Vec<PathBuf> = Vec::new();
    let mut callers = Vec::new();
    for (name, client) in &config.clients {
        let file = config.key_file(name);
        if create_key(&file)? {
            tracing::info!(client = name, file = %file.display(), "created a new key");
        }
        let expires = match &client.expires {
            Some(date) => Some(instant(date).ok_or_else(|| {
                ConfigError::Invalid(format!("client {name}: expires needs a date, such as 2027-01-31"))
            })?),
            None => None,
        };
        files.push(file);
        callers.push(Arc::new(Caller {
            name: name.as_str().into(),
            models: client.models.clone(),
            expires,
        }));
    }
    let table = Watched::new(files, move |keys| {
        let mut table = HashMap::new();
        for (key, caller) in keys.iter().zip(&callers) {
            if table.insert(key.clone(), caller.clone()).is_some() {
                return Err(ConfigError::Invalid(format!(
                    "client {} shares its key with another client",
                    caller.name
                )));
            }
        }
        Ok(table)
    })?;
    Ok(Some(table))
}

/// What a provider produced for one attempt.
enum Produced<E: Endpoint> {
    Whole(E::Response),
    Stream(Upstream<E::Chunk>),
}

/// Sends a request to a provider. If the provider rejects the key and the key file
/// changed in the meantime, it sends the request again with the new key.
async fn call<E: Emulate>(
    provider: &Provider,
    request: &mut E,
    stream: bool,
) -> Result<Produced<E>, slopfarm_upstream::Error> {
    let mut reauthenticated = false;
    loop {
        let client = provider.client.get();
        let produced = match stream {
            true => client
                .stream(request)
                .await
                .map(|chunks| Produced::Stream(Box::pin(chunks) as Upstream<_>)),
            false => client.send(request).await.map(Produced::Whole),
        };
        match produced {
            Err(slopfarm_upstream::Error::Api {
                status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
                ..
            }) if !reauthenticated && provider.client.reload() => {
                tracing::info!(
                    provider = &*provider.name,
                    "the provider rejected the key; trying the new one"
                );
                reauthenticated = true;
            }
            produced => return produced,
        }
    }
}

/// Checks that the caller may use the model.
fn permit(caller: &Option<Arc<Caller>>, model: &str) -> Result<(), Error> {
    match caller {
        Some(caller) if !caller.may_use(model) => Err(Error::forbidden(format!(
            "client {} may not use the model {model:?}",
            caller.name
        ))),
        _ => Ok(()),
    }
}

/// The error for an image that slopfarm could not fetch.
fn invalid_image(url: &str, reason: &str) -> Error {
    let mut error = Error::bad_request(format!("could not fetch the image {url}: {reason}"));
    error.body.code = Some("invalid_image_url".into());
    error
}

/// The error for a feature that a provider lacks and slopfarm cannot emulate.
fn unsupported(provider: &str, feature: Feature) -> Error {
    let mut error = Error::bad_request(format!(
        "the provider {provider} does not support {feature}, and slopfarm cannot emulate it"
    ));
    error.body.code = Some("unsupported_feature".into());
    error.body.param = Some(feature.to_string());
    error
}

impl Gateway {
    /// Answers a request, trying the targets of the model in order.
    async fn generate<E: Emulate>(&self, caller: Option<Arc<Caller>>, mut request: E) -> Result<Reply<E>, Error> {
        let model = request.model_mut().clone();
        permit(&caller, &model)?;
        let targets = self.route(&model)?;
        let stream = request.stream_mut().unwrap_or(false);
        let stream_options = request.stream_options_mut().clone();
        let forward_usage = stream && stream_options.as_ref().and_then(|o| o.include_usage) == Some(true);
        let mut ticket = Ticket::new(
            self.journal.clone(),
            Record {
                at: SystemTime::now(),
                client: caller.map(|c| c.name.clone()),
                endpoint: E::PATH.into(),
                model,
                provider: targets[0].0.name.clone(),
                upstream_model: String::new(),
                stream,
                status: 0,
                error: None,
                prompt_tokens: None,
                completion_tokens: None,
                cached_tokens: None,
                reasoning_tokens: None,
                ttft: None,
                duration: Duration::ZERO,
                attempts: 0,
                response_id: None,
            },
        );

        let mut targets = targets.into_iter().peekable();
        while let Some((provider, upstream_model)) = targets.next() {
            ticket.attempt(&provider.name, &upstream_model);
            *request.model_mut() = upstream_model;
            *request.stream_mut() = Some(stream);
            request.stream_options_mut().clone_from(&stream_options);
            let error = match self.attempt(provider, &mut request, stream).await {
                Ok((produced, ignored)) => {
                    if !ignored.is_empty() {
                        tracing::debug!(
                            provider = &*provider.name,
                            ?ignored,
                            "left out hints the provider lacks"
                        );
                    }
                    let answer = match produced {
                        Produced::Stream(chunks) => {
                            Answer::Stream(Box::pin(Metered::new(chunks, ticket, forward_usage)))
                        }
                        Produced::Whole(mut response) => {
                            ticket.answer(&mut response);
                            ticket.finish(Ok(()));
                            Answer::Complete(response)
                        }
                    };
                    return Ok(Reply { answer, ignored });
                }
                Err(error) => error,
            };
            // A request that the consumer got wrong fails with every provider; one that
            // a provider cannot serve may work with the next.
            let lacking = error.body.code.as_ref().and_then(|c| c.as_str()) == Some("unsupported_feature");
            if targets.peek().is_none() || (matches!(error.status.as_u16(), 400 | 413 | 422) && !lacking) {
                ticket.finish(Err(&error));
                return Err(error);
            }
            tracing::warn!(provider = &*provider.name, %error, "trying the next provider");
        }
        unreachable!("every model has a target")
    }

    /// Fetches the images of a request and puts them in it, for a provider that takes
    /// images only inline. Later attempts get them inline too.
    async fn inline_images<E: Emulate>(&self, request: &mut E) -> Result<(), Error> {
        let fetches = request.remote_images().into_iter().map(|url| async move {
            *url = self
                .images
                .inline(url)
                .await
                .map_err(|reason| invalid_image(url, &reason))?;
            Ok::<_, Error>(())
        });
        join_all(fetches).await.into_iter().collect()
    }

    /// Serves a request with one provider, emulating what it lacks. Returns the answer
    /// and the hints that were left out.
    async fn attempt<E: Emulate>(
        &self,
        provider: &Provider,
        request: &mut E,
        stream: bool,
    ) -> Result<(Produced<E>, Vec<String>), Error> {
        let capabilities = provider.client.get().capabilities().clone();
        if capabilities.supports(Feature::Images) && !capabilities.supports(Feature::RemoteImages) {
            self.inline_images(request).await?;
        }
        let choices = request.choices();
        let (adapted, plan) =
            emulate::plan(&*request, &capabilities, stream).map_err(|feature| unsupported(&provider.name, feature))?;
        let mut adapted = adapted;
        let target = match &mut adapted {
            Some(adapted) => adapted,
            None => request,
        };
        let upstream_streams = plan.upstream_streams(stream);
        if upstream_streams && capabilities.supports(Feature::StreamUsage) {
            // To record the usage; it is hidden again if the consumer did not ask.
            target.stream_options_mut().get_or_insert_default().include_usage = Some(true);
        }

        let produced = if plan.copies > 1 {
            let copies = join_all((0..plan.copies).map(|_| {
                let mut copy = target.clone();
                async move { call(provider, &mut copy, upstream_streams).await }
            }))
            .await;
            let copies = copies
                .into_iter()
                .collect::<Result<Vec<_>, _>>()
                .map_err(upstream_error)?;
            if upstream_streams {
                let streams = copies.into_iter().filter_map(|copy| match copy {
                    Produced::Stream(chunks) => Some(chunks),
                    Produced::Whole(_) => None,
                });
                Produced::Stream(Box::pin(FanIn::new(streams.collect())))
            } else {
                let answers = copies.into_iter().filter_map(|copy| match copy {
                    Produced::Whole(answer) => Some(answer),
                    Produced::Stream(_) => None,
                });
                Produced::Whole(merge(answers.collect()).expect("there are copies"))
            }
        } else {
            call(provider, target, upstream_streams).await.map_err(upstream_error)?
        };

        // The answer in the form the consumer asked for.
        let produced = match (produced, stream) {
            (Produced::Whole(mut answer), false) => {
                fix_whole(&plan, &mut answer);
                Produced::Whole(answer)
            }
            (Produced::Whole(answer), true) => {
                let chunk = E::into_chunk(answer);
                Produced::Stream(Box::pin(futures_util::stream::iter([Ok(chunk)])))
            }
            (Produced::Stream(mut chunks), false) => {
                let mut whole = None;
                while let Some(chunk) = chunks.next().await {
                    E::accumulate(&mut whole, chunk.map_err(upstream_error)?);
                }
                let mut answer = whole.ok_or_else(|| Error::bad_gateway("the provider streamed no answer"))?;
                fix_whole(&plan, &mut answer);
                Produced::Whole(answer)
            }
            (Produced::Stream(chunks), true) => Produced::Stream(chunks),
        };
        let produced = match produced {
            Produced::Stream(chunks) if plan.fixes_answers() => {
                let choices = plan.copies.max(choices);
                let wants_usage = stream && capabilities.supports(Feature::StreamUsage);
                Produced::Stream(Box::pin(Fixed::new(chunks, plan.clone(), choices, wants_usage)))
            }
            produced => produced,
        };
        Ok((produced, plan.ignored.iter().map(ToString::to_string).collect()))
    }
}

impl Service for Gateway {
    type Caller = Option<Arc<Caller>>;

    fn authenticate(&self, api_key: Option<&str>) -> Result<Self::Caller, Error> {
        let Some(clients) = &self.clients else { return Ok(None) };
        let table = clients.get();
        let caller = api_key
            .and_then(|key| table.get(key))
            .ok_or_else(|| Error::unauthorized("invalid or missing API key"))?;
        if caller.expires.is_some_and(|expires| SystemTime::now() >= expires) {
            return Err(Error::unauthorized("the API key has expired"));
        }
        Ok(Some(caller.clone()))
    }

    async fn chat(&self, caller: Self::Caller, request: ChatRequest) -> Result<Reply<ChatRequest>, Error> {
        self.generate(caller, request).await
    }

    async fn completion(
        &self,
        caller: Self::Caller,
        request: CompletionRequest,
    ) -> Result<Reply<CompletionRequest>, Error> {
        self.generate(caller, request).await
    }

    async fn models(&self, caller: Self::Caller) -> Result<ModelList, Error> {
        let listed = join_all(self.providers.values().map(|provider| async move {
            list_models(provider)
                .await
                .unwrap_or_else(|error| {
                    tracing::warn!(provider = &*provider.name, %error, "cannot list models");
                    Vec::new()
                })
                .into_iter()
                .map(|mut model| {
                    model.id = format!("{}/{}", provider.name, model.id);
                    model
                })
                .collect::<Vec<_>>()
        }))
        .await;
        let aliases = self.aliases.keys().map(|alias| Model::new(alias, "slopfarm"));
        let mut models: Vec<_> = aliases
            .chain(listed.into_iter().flatten())
            .filter(|model| permit(&caller, &model.id).is_ok())
            .collect();
        models.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(ModelList::new(models))
    }

    async fn model(&self, caller: Self::Caller, id: String) -> Result<Model, Error> {
        permit(&caller, &id)?;
        if self.aliases.contains_key(&id) {
            return Ok(Model::new(id, "slopfarm"));
        }
        let (provider, name) = id
            .split_once('/')
            .and_then(|(provider, name)| Some((self.providers.get(provider)?, name)))
            .ok_or_else(|| model_not_found(&id))?;
        let found = list_models(provider).await?.into_iter().find(|model| model.id == name);
        let mut model = found.ok_or_else(|| model_not_found(&id))?;
        model.id = id;
        Ok(model)
    }

    async fn stored(&self, caller: Self::Caller, request: Stored) -> Result<Bytes, Error> {
        let (provider, path_and_query) = if request.path.trim_matches('/').is_empty() {
            self.stored_list(&caller, request.query.as_deref().unwrap_or_default())?
        } else {
            let id = request
                .path
                .trim_start_matches('/')
                .split('/')
                .next()
                .unwrap_or_default();
            let record = self
                .store
                .find(id)
                .await
                .map_err(|e| Error::bad_gateway(format!("cannot read the journal: {e}")))?;
            // Clients only see their own completions; others get the answer for unknown IDs.
            let owner = |record: &Record| {
                caller
                    .as_ref()
                    .is_none_or(|c| record.client.as_deref() == Some(&*c.name))
            };
            let provider = record
                .filter(owner)
                .and_then(|record| self.providers.get(&*record.provider));
            let provider = provider.ok_or_else(|| Error::not_found(format!("no stored chat completion {id:?}")))?;
            let query = request.query.map(|q| format!("?{q}")).unwrap_or_default();
            (provider, format!("{}{query}", request.path))
        };
        let client = provider.client.get();
        client
            .stored(request.method, &path_and_query, request.body)
            .await
            .map_err(upstream_error)
    }
}

async fn list_models(provider: &Provider) -> Result<Vec<Model>, Error> {
    match tokio::time::timeout(MODELS_TIMEOUT, provider.client.get().models()).await {
        Ok(Ok(list)) => Ok(list.data),
        Ok(Err(error)) => Err(upstream_error(error)),
        Err(_) => Err(Error::gateway_timeout("listing the models took too long")),
    }
}

fn model_not_found(model: &str) -> Error {
    let mut error = Error::not_found(format!("unknown model {model:?}; use <provider>/<model> or an alias"));
    error.body.code = Some("model_not_found".into());
    error
}

/// The error that consumers see for a failed upstream request.
pub(crate) fn upstream_error(error: slopfarm_upstream::Error) -> Error {
    use slopfarm_upstream::Error as Upstream;
    match error {
        // The provider rejected the gateway's credentials, not the consumer's.
        Upstream::Api {
            status: StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN,
            body,
            ..
        } => Error::bad_gateway(format!("the provider rejected the gateway: {}", body.message)),
        Upstream::Api {
            status,
            body,
            retry_after,
        } if status.is_client_error() || status.is_server_error() => Error {
            status,
            body,
            retry_after,
        },
        Upstream::Api { status, body, .. } => Error::bad_gateway(format!(
            "the provider answered {status}; check its base_url: {}",
            body.message
        )),
        Upstream::Reported(body) => Error::from_body(StatusCode::BAD_GATEWAY, body),
        Upstream::Unsupported(feature) => unsupported("of this model", feature),
        Upstream::Timeout => Error::gateway_timeout("the provider did not answer in time"),
        Upstream::Stalled => Error::gateway_timeout("the provider stopped sending"),
        other => Error::bad_gateway(chain(&other)),
    }
}

/// An error with all its sources.
fn chain(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut source = error.source();
    while let Some(error) = source {
        message = format!("{message}: {error}");
        source = error.source();
    }
    message
}
