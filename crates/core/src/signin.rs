//! The providers whose key is a sign-in to an account, Codex's. The dashboard starts a
//! sign-in by device code; once a day before the access token expires, slopfarm refreshes
//! the tokens. A sign-in lives in its provider's key file, in the shape of Codex's
//! `auth.json`. slopfarm creates the file without tokens where it is missing, writes it
//! anew for each sign-in and refresh, and the provider's client takes the new access
//! token within a second.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use slopfarm_upstream::{Device, ISSUER, SignIn, Tokens, Web};

use crate::config::ConfigError;
use crate::secret::create_file;

/// How long before the access token expires slopfarm refreshes it. The Codex CLI
/// refreshes its own 2 days before, so a copy of its sign-in is never refreshed first.
const AHEAD: Duration = Duration::from_secs(24 * 60 * 60);
/// How often the sign-ins are checked for a refresh, also after one failed.
const CHECK: Duration = Duration::from_secs(60 * 60);

/// The sign-ins of the providers whose key is one, by provider. Cloning is cheap.
#[derive(Debug, Clone, Default)]
pub struct SignIns(Arc<Inner>);

#[derive(Debug, Default)]
struct Inner {
    web: Web,
    /// Where OpenAI signs in; a mock in tests.
    issuer: String,
    files: BTreeMap<String, PathBuf>,
    /// The device code that each provider waits for, and its last error.
    states: Mutex<HashMap<String, State>>,
}

#[derive(Debug, Default)]
struct State {
    device: Option<Device>,
    error: Option<String>,
}

/// A sign-in, as the dashboard shows it.
#[derive(Debug, Clone, PartialEq)]
pub struct SignInStatus {
    pub provider: String,
    pub file: PathBuf,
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
    /// The sign-ins in these files, by provider, created without tokens where missing.
    pub(crate) fn new(files: BTreeMap<String, PathBuf>) -> Result<Self, ConfigError> {
        for file in files.values() {
            create_file(file, "{}\n")?;
        }
        Ok(Self(Arc::new(Inner {
            issuer: ISSUER.into(),
            files,
            ..Inner::default()
        })))
    }

    /// Refreshes the tokens in the background from now on, once due.
    pub(crate) fn keep_fresh(&self) {
        for provider in self.0.files.keys() {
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
        if !inner.files.contains_key(provider) {
            return Err(format!("{provider} does not sign in"));
        }
        let device = (inner.web.device_code(&inner.issuer).await).map_err(|e| e.to_string())?;
        inner.set(provider, Some(device.clone()), None);
        let (inner, provider, waited) = (inner.clone(), provider.to_owned(), device.clone());
        tokio::spawn(async move {
            let signed_in = inner.web.signed_in(&inner.issuer, &waited).await;
            let error = (signed_in.map_err(|e| e.to_string()))
                .and_then(|tokens| inner.write(&provider, tokens))
                .err();
            // A newer sign-in of the provider took over.
            let current = crate::lock(&inner.states).get(&provider).and_then(|s| s.device.clone());
            if current.is_some_and(|device| device.code == waited.code) {
                match &error {
                    Some(error) => tracing::warn!(provider, error, "the sign-in failed"),
                    None => tracing::info!(provider, "signed in"),
                }
                inner.set(&provider, None, error);
            }
        });
        Ok(device)
    }

    /// The sign-ins as they stand.
    pub fn status(&self) -> Vec<SignInStatus> {
        let states = crate::lock(&self.0.states);
        (self.0.files.iter())
            .map(|(provider, file)| {
                let tokens = read(file).ok().and_then(|sign_in| sign_in.tokens);
                let state = states.get(provider);
                SignInStatus {
                    provider: provider.clone(),
                    file: file.clone(),
                    account: tokens.as_ref().and_then(Tokens::account),
                    plan: tokens.as_ref().and_then(Tokens::plan),
                    expires: tokens.as_ref().and_then(Tokens::expires),
                    device: (state.and_then(|s| s.device.as_ref())).map(|d| (d.code.clone(), d.url.clone())),
                    error: state.and_then(|s| s.error.clone()),
                }
            })
            .collect()
    }
}

impl Inner {
    fn set(&self, provider: &str, device: Option<Device>, error: Option<String>) {
        crate::lock(&self.states).insert(provider.to_owned(), State { device, error });
    }

    /// Refreshes the tokens of a provider that are due, keeping why it failed.
    async fn refresh(&self, provider: &str) {
        let file = &self.files[provider];
        let tokens = match read(file) {
            Ok(SignIn { tokens: Some(tokens) }) => tokens,
            Ok(_) => return,
            Err(error) => return tracing::warn!(provider, %error, "cannot read the sign-in"),
        };
        if tokens.expires().is_some_and(|at| at > SystemTime::now() + AHEAD) {
            return;
        }
        let refreshed = self.web.refresh(&self.issuer, &tokens).await.map_err(|e| e.to_string());
        let error = refreshed.and_then(|tokens| self.write(provider, tokens)).err();
        match &error {
            Some(error) => tracing::warn!(
                provider,
                error,
                "cannot refresh the sign-in; sign in again on the dashboard"
            ),
            None => tracing::info!(provider, "refreshed the sign-in"),
        }
        let mut states = crate::lock(&self.states);
        states.entry(provider.to_owned()).or_default().error = error;
    }

    /// Replaces the sign-in in the provider's file with one of `tokens`, as a whole: a
    /// new file that takes the old one's place.
    fn write(&self, provider: &str, tokens: Tokens) -> Result<(), String> {
        let file = &self.files[provider];
        let text = serde_json::to_string_pretty(&SignIn { tokens: Some(tokens) }).expect("tokens serialize");
        let new = file.with_extension("new");
        let written = (fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600))
        .open(&new)
        .and_then(|mut f| f.write_all(text.as_bytes()))
        .and_then(|()| fs::rename(&new, file));
        written.map_err(|e| format!("cannot write {}: {e}", file.display()))
    }
}

fn read(file: &Path) -> io::Result<SignIn> {
    serde_json::from_slice(&fs::read(file)?).map_err(io::Error::other)
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::routing::post;
    use base64::Engine;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use serde_json::{Value, json};

    use super::*;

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

    fn sign_ins(files: BTreeMap<String, PathBuf>, issuer: String) -> SignIns {
        SignIns(Arc::new(Inner {
            issuer,
            files,
            ..Inner::default()
        }))
    }

    #[tokio::test]
    async fn tokens_are_refreshed_a_day_before_they_expire() {
        let fresh = access(2 * 24 * 60 * 60);
        let router = Router::new().route(
            "/oauth/token",
            post(|body: axum::Json<Value>| async move {
                assert_eq!(body["refresh_token"], "old");
                axum::Json(json!({"access_token": access(10 * 24 * 60 * 60), "refresh_token": "new"}))
            }),
        );
        let issuer = crate::serve(router).await;
        let dir = crate::temp_dir();
        let file = dir.join("codex.json");
        let sign_ins = sign_ins([("codex".to_owned(), file.clone())].into(), issuer);
        let write = |access: &str| {
            let tokens = json!({"tokens": {"access_token": access, "refresh_token": "old"}});
            fs::write(&file, tokens.to_string()).unwrap();
        };
        let refresh_token = || read(&file).unwrap().tokens.unwrap().refresh_token;

        write(&fresh);
        sign_ins.0.refresh("codex").await;
        assert_eq!(refresh_token(), "old", "two days before it expires");

        write(&access(60 * 60));
        sign_ins.0.refresh("codex").await;
        assert_eq!(refresh_token(), "new");
        assert!(!dir.join("codex.new").exists());
        let [status] = &sign_ins.status()[..] else {
            panic!("one sign-in")
        };
        assert_eq!((status.account.as_deref(), &status.error), (Some("acct-1"), &None));
        assert!(status.expires.unwrap() > SystemTime::now() + Duration::from_secs(9 * 24 * 60 * 60));
    }

    #[tokio::test]
    async fn a_failed_refresh_is_shown_and_a_missing_file_created() {
        let issuer = crate::serve(Router::new()).await;
        let dir = crate::temp_dir();
        let file = dir.join("sign-ins").join("codex.json");
        let files = BTreeMap::from([("codex".to_owned(), file.clone())]);
        let created = SignIns::new(files.clone()).unwrap();
        assert!(read(&file).unwrap().tokens.is_none());
        assert_eq!(created.status()[0].account, None);
        assert!(created.start("openrouter").await.is_err(), "no sign-in");

        let sign_ins = sign_ins(files, issuer);
        let expired = json!({"tokens": {"access_token": access(0), "refresh_token": "old"}});
        fs::write(&file, expired.to_string()).unwrap();
        sign_ins.0.refresh("codex").await;
        assert!(sign_ins.status()[0].error.as_ref().is_some_and(|e| e.contains("404")));
    }
}
