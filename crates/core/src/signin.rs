//! The providers whose key is a sign-in to an account, Codex's. The dashboard starts a
//! sign-in by device code, or takes the sign-in of a Codex CLI's `auth.json`. The database
//! keeps the tokens; a day before the access token expires, slopfarm refreshes them, and
//! the provider's client takes the new access token at once.

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime};

use serde::Deserialize;
use slopfarm_upstream::{Client, Device, ISSUER, Tokens, Web};

use crate::gateway::Provider;
use crate::journal::{Store, all};

/// How long before the access token expires slopfarm refreshes it.
const AHEAD: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the sign-ins are checked for a refresh, also after one failed.
const CHECK: Duration = Duration::from_secs(60 * 60);

/// The sign-ins of the providers whose key is one, by provider. Cloning is cheap.
#[derive(Clone)]
pub struct SignIns(Arc<Inner>);

struct Inner {
    web: Web,
    /// Where OpenAI signs in; a mock in tests.
    issuer: String,
    store: Store,
    providers: BTreeMap<String, Signing>,
}

/// A provider that signs in, with its sign-in.
struct Signing {
    provider: Arc<Provider>,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    tokens: Option<Tokens>,
    /// The device code that the provider waits for.
    device: Option<Device>,
    /// Why the last sign-in or refresh failed.
    error: Option<String>,
}

/// A sign-in, as the dashboard shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct SignInStatus {
    pub provider: String,
    /// The ChatGPT account and its plan, once signed in.
    pub account: Option<String>,
    pub plan: Option<String>,
    /// When the access token expires.
    pub expires: Option<SystemTime>,
    /// The code to enter at the URL, while slopfarm waits for it.
    pub device: Option<(String, String)>,
    /// Why the last sign-in or refresh failed.
    pub error: Option<String>,
}

impl SignIns {
    /// The sign-ins of these providers as the database keeps them, each in its provider's
    /// client.
    pub(crate) async fn new(store: Store, providers: impl IntoIterator<Item = Arc<Provider>>) -> Self {
        Self::at(ISSUER.into(), store, providers).await
    }

    async fn at(issuer: String, store: Store, providers: impl IntoIterator<Item = Arc<Provider>>) -> Self {
        let mut kept = store.sign_ins().await.unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read the sign-ins");
            HashMap::new()
        });
        let providers = (providers.into_iter())
            .map(|provider| {
                let state = Mutex::default();
                (provider.name.to_string(), Signing { provider, state })
            })
            .collect();
        let inner = Inner {
            web: Web::default(),
            issuer,
            store,
            providers,
        };
        for (name, signing) in &inner.providers {
            if let Some(Err(error)) = kept.remove(name).map(|tokens| signing.sign_in(tokens)) {
                tracing::warn!(provider = name, error, "cannot use the sign-in");
            }
        }
        Self(Arc::new(inner))
    }

    /// Refreshes the tokens in the background from now on, once due.
    pub(crate) fn keep_fresh(&self) {
        for provider in self.0.providers.keys() {
            let (inner, provider) = (self.0.clone(), provider.clone());
            tokio::spawn(async move {
                loop {
                    inner.refresh(&provider).await;
                    tokio::time::sleep(CHECK).await;
                }
            });
        }
    }

    /// Starts a sign-in of a provider by device code: the code to enter and where.
    /// slopfarm waits for it in the background for 15 minutes.
    pub async fn start(&self, provider: &str) -> Result<Device, String> {
        let inner = &self.0;
        let signing = inner.signing(provider)?;
        let device = (inner.web.device_code(&inner.issuer).await).map_err(|e| e.to_string())?;
        let mut state = signing.state();
        (state.device, state.error) = (Some(device.clone()), None);
        drop(state);
        let (inner, provider, waited) = (inner.clone(), provider.to_owned(), device.clone());
        tokio::spawn(async move {
            let error = match inner.web.signed_in(&inner.issuer, &waited).await {
                Ok(tokens) => inner.keep(&provider, tokens).await.err(),
                Err(error) => Some(error.to_string()),
            };
            let mut state = inner.providers[&provider].state();
            // Unless a newer sign-in of the provider took over.
            if state.device.as_ref().is_some_and(|device| device.code == waited.code) {
                match &error {
                    Some(error) => tracing::warn!(provider, error, "the sign-in failed"),
                    None => tracing::info!(provider, "signed in"),
                }
                (state.device, state.error) = (None, error);
            }
        });
        Ok(device)
    }

    /// Takes the sign-in of a Codex CLI's `auth.json` and refreshes it at once, so that its
    /// refresh token is slopfarm's alone. The CLI that it came from cannot refresh it then,
    /// and has to sign in again once its access token expires.
    pub async fn import(&self, provider: &str, auth: &str) -> Result<(), String> {
        #[derive(Deserialize)]
        struct Auth {
            tokens: Tokens,
        }
        let inner = &self.0;
        let signing = inner.signing(provider)?;
        // The error would quote the tokens.
        let Ok(Auth { tokens }) = serde_json::from_str(auth) else {
            return Err("not a Codex CLI's auth.json with tokens".into());
        };
        let tokens = (inner.web.refresh(&inner.issuer, &tokens).await).map_err(|e| e.to_string())?;
        inner.keep(provider, tokens).await?;
        signing.state().error = None;
        tracing::info!(provider, "took a sign-in");
        Ok(())
    }

    /// The sign-ins as they stand.
    pub fn status(&self) -> Vec<SignInStatus> {
        (self.0.providers.iter())
            .map(|(provider, signing)| {
                let state = signing.state();
                let tokens = state.tokens.as_ref();
                SignInStatus {
                    provider: provider.clone(),
                    account: tokens.and_then(Tokens::account),
                    plan: tokens.and_then(Tokens::plan),
                    expires: tokens.and_then(Tokens::expires),
                    device: (state.device.as_ref()).map(|d| (d.code.clone(), d.url.clone())),
                    error: state.error.clone(),
                }
            })
            .collect()
    }
}

impl fmt::Debug for SignIns {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("SignIns").field(&self.0.providers.keys()).finish()
    }
}

impl Inner {
    fn signing(&self, provider: &str) -> Result<&Signing, String> {
        (self.providers.get(provider)).ok_or_else(|| format!("{provider} does not sign in"))
    }

    /// Signs the provider in with the tokens, and keeps them in the database in place of
    /// the ones before.
    async fn keep(&self, provider: &str, tokens: Tokens) -> Result<(), String> {
        self.providers[provider].sign_in(tokens.clone())?;
        let kept = self.store.sign_in(provider, &tokens).await;
        kept.map_err(|e| format!("cannot keep the sign-in: {e}"))
    }

    /// Refreshes the tokens of a provider that are due, keeping why it failed.
    async fn refresh(&self, provider: &str) {
        let tokens = self.providers[provider].state().tokens.clone();
        let Some(tokens) = tokens.filter(|t| t.expires().is_none_or(|at| at <= SystemTime::now() + AHEAD)) else {
            return;
        };
        let error = match self.web.refresh(&self.issuer, &tokens).await {
            Ok(tokens) => self.keep(provider, tokens).await.err(),
            Err(error) => Some(error.to_string()),
        };
        match &error {
            Some(error) => tracing::warn!(
                provider,
                error,
                "cannot refresh the sign-in; sign in again on the dashboard"
            ),
            None => tracing::info!(provider, "refreshed the sign-in"),
        }
        self.providers[provider].state().error = error;
    }
}

impl Signing {
    fn state(&self) -> MutexGuard<'_, State> {
        crate::lock(&self.state)
    }

    /// Gives the provider's client the access token of `tokens`.
    fn sign_in(&self, tokens: Tokens) -> Result<(), String> {
        let client = Client::clone(&self.provider.client.get()).signed_in(&tokens);
        self.provider.client.set(client.map_err(|e| e.to_string())?);
        self.state().tokens = Some(tokens);
        Ok(())
    }
}

/// The table `sign_ins`.
impl Store {
    /// Keeps the sign-in of a provider in place of the one before.
    pub async fn sign_in(&self, provider: &str, tokens: &Tokens) -> Result<(), turso::Error> {
        let tokens = serde_json::to_string(tokens).expect("tokens serialize");
        let sql = "INSERT OR REPLACE INTO sign_ins (provider, tokens) VALUES (?1, ?2)";
        self.connect()?.execute(sql, (provider, tokens.as_str())).await?;
        Ok(())
    }

    /// The sign-ins by provider.
    async fn sign_ins(&self) -> Result<HashMap<String, Tokens>, turso::Error> {
        let sign_in = |row: &turso::Row| {
            let tokens = serde_json::from_str(&row.get::<String>(1)?)
                .map_err(|e| turso::Error::Error(format!("a sign-in is not valid: {e}")))?;
            Ok((row.get(0)?, tokens))
        };
        let sign_ins = all(&self.connect()?, "SELECT provider, tokens FROM sign_ins", (), sign_in).await?;
        Ok(sign_ins.into_iter().collect())
    }
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::routing::post;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};
    use slopfarm_upstream::Dialect;

    use super::*;
    use crate::config::CostMultiplier;
    use crate::secret::Watched;

    /// An access token that expires in `seconds`, unsigned.
    fn access(seconds: u64) -> String {
        let exp = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs()
            + seconds;
        let claims = json!({"exp": exp, "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1"}});
        format!("e30.{}.", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    fn tokens(access: String, refresh: &str) -> Tokens {
        Tokens {
            id_token: None,
            access_token: access,
            refresh_token: refresh.into(),
        }
    }

    /// Codex without a sign-in.
    fn codex() -> Arc<Provider> {
        let client = Client::new("https://chatgpt.com/backend-api/codex").unwrap();
        Arc::new(Provider {
            name: "codex".into(),
            dialect: Dialect::Codex,
            multiplier: CostMultiplier::default(),
            plan: true,
            plan_price: None,
            learned: Default::default(),
            client: Watched::new(Vec::new(), move |_| Ok(client.clone())).unwrap(),
            uncensored: Vec::new(),
            models: BTreeMap::new(),
        })
    }

    /// The issuer, which refreshes the refresh token `old` alone, to `new`.
    async fn issuer() -> String {
        let router = Router::new().route(
            "/oauth/token",
            post(|body: axum::Json<Value>| async move {
                assert_eq!(body["refresh_token"], "old");
                axum::Json(json!({"access_token": access(10 * 24 * 60 * 60), "refresh_token": "new"}))
            }),
        );
        crate::serve(router).await
    }

    #[tokio::test]
    async fn tokens_are_refreshed_a_day_before_they_expire_and_kept() {
        let issuer = issuer().await;
        let store = Store::open(&crate::temp_dir().join("slopfarm.db")).await.unwrap();
        let provider = codex();
        let start = |access: String| {
            let store = store.clone();
            let (issuer, provider) = (issuer.clone(), provider.clone());
            async move {
                store.sign_in("codex", &tokens(access, "old")).await.unwrap();
                SignIns::at(issuer, store, [provider]).await
            }
        };
        let kept = async || store.sign_ins().await.unwrap()["codex"].refresh_token.clone();

        let sign_ins = start(access(2 * 24 * 60 * 60)).await;
        sign_ins.0.refresh("codex").await;
        assert_eq!(kept().await, "old", "two days before it expires");
        assert_eq!(sign_ins.status()[0].account.as_deref(), Some("acct-1"));

        let sign_ins = start(access(60 * 60)).await;
        let old = provider.client.get();
        sign_ins.0.refresh("codex").await;
        assert_eq!(kept().await, "new");
        assert!(
            !Arc::ptr_eq(&old, &provider.client.get()),
            "the client takes the new token"
        );
        let [status] = &sign_ins.status()[..] else {
            panic!("one sign-in")
        };
        assert_eq!((status.account.as_deref(), &status.error), (Some("acct-1"), &None));
        assert!(status.expires.unwrap() > SystemTime::now() + Duration::from_secs(9 * 24 * 60 * 60));
    }

    #[tokio::test]
    async fn a_sign_in_of_the_codex_cli_is_refreshed_when_taken() {
        let store = Store::open(&crate::temp_dir().join("slopfarm.db")).await.unwrap();
        let sign_ins = SignIns::at(issuer().await, store.clone(), [codex()]).await;
        assert_eq!(sign_ins.status()[0].account, None);
        assert!(sign_ins.start("openrouter").await.is_err(), "no sign-in");
        let error = sign_ins
            .import("codex", r#"{"tokens": "sk-secret"}"#)
            .await
            .unwrap_err();
        assert!(!error.contains("sk-secret"));

        let auth = json!({"OPENAI_API_KEY": null, "tokens": {"access_token": access(0), "refresh_token": "old",
            "account_id": "acct-1"}, "last_refresh": "2026-12-14T10:00:00Z"});
        sign_ins.import("codex", &auth.to_string()).await.unwrap();
        assert_eq!(store.sign_ins().await.unwrap()["codex"].refresh_token, "new");
        assert!(sign_ins.status()[0].expires.unwrap() > SystemTime::now());
    }

    #[tokio::test]
    async fn a_failed_refresh_is_shown() {
        let issuer = crate::serve(Router::new()).await;
        let store = Store::open(&crate::temp_dir().join("slopfarm.db")).await.unwrap();
        store.sign_in("codex", &tokens(access(0), "old")).await.unwrap();
        let sign_ins = SignIns::at(issuer, store, [codex()]).await;
        sign_ins.0.refresh("codex").await;
        assert!(sign_ins.status()[0].error.as_ref().is_some_and(|e| e.contains("404")));
    }
}
