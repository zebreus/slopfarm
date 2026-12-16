//! Signing in to a ChatGPT account for OpenAI's Codex backend, as the Codex CLI does: by a
//! device code that the user enters on OpenAI's site, with tokens that are refreshed before
//! they expire. A file keeps the sign-in in the shape of Codex's `auth.json`.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use http::StatusCode;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::stream::parse;
use crate::{Error, Web};

/// Where OpenAI signs in to ChatGPT.
pub const ISSUER: &str = "https://auth.openai.com";
/// The Codex CLI's OAuth client.
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
/// How long a device code is valid.
const DEVICE_CODE_LIFE: Duration = Duration::from_secs(15 * 60);
const JSON: &str = "application/json";
const FORM: &str = "application/x-www-form-urlencoded";

/// A sign-in as its file keeps it: the tokens, once signed in. Codex's `auth.json` has this
/// shape; slopfarm reads only the tokens of it.
#[derive(Default, Serialize, Deserialize)]
pub struct SignIn {
    pub tokens: Option<Tokens>,
}

/// The tokens of a sign-in: the access token, a JWT that requests carry and that names the
/// account and when it expires, and the refresh token that gets new ones once. `Debug`
/// is left out, so that they are never logged.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub struct Tokens {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    pub access_token: String,
    pub refresh_token: String,
}

impl Tokens {
    /// The ChatGPT account of the access token, which requests name in `chatgpt-account-id`.
    pub fn account(&self) -> Option<String> {
        Some(self.auth()?["chatgpt_account_id"].as_str()?.to_owned())
    }

    /// The ChatGPT plan of the account when the access token was issued, such as `plus`.
    pub fn plan(&self) -> Option<String> {
        Some(self.auth()?["chatgpt_plan_type"].as_str()?.to_owned())
    }

    /// When the access token expires.
    pub fn expires(&self) -> Option<SystemTime> {
        Some(UNIX_EPOCH + Duration::from_secs(claims(&self.access_token)?["exp"].as_u64()?))
    }

    /// What the access token says about the ChatGPT account.
    fn auth(&self) -> Option<Value> {
        Some(claims(&self.access_token)?["https://api.openai.com/auth"].take())
    }
}

/// The claims of a JWT, unverified: slopfarm got it from OpenAI.
fn claims(jwt: &str) -> Option<Value> {
    let payload = URL_SAFE_NO_PAD.decode(jwt.split('.').nth(1)?).ok()?;
    serde_json::from_slice(&payload).ok()
}

/// A device code that the user enters at `url` to sign in, valid for 15 minutes.
#[derive(Debug, Clone)]
pub struct Device {
    pub code: String,
    pub url: String,
    id: String,
    interval: Duration,
}

impl Web {
    /// A new device code to sign in to ChatGPT with, from the `issuer` of sign-ins.
    pub async fn device_code(&self, issuer: &str) -> Result<Device, Error> {
        #[derive(Deserialize)]
        struct UserCode {
            device_auth_id: String,
            #[serde(alias = "usercode")]
            user_code: String,
            /// Seconds, as a number or a string.
            #[serde(default)]
            interval: Value,
        }
        let url = format!("{issuer}/api/accounts/deviceauth/usercode");
        let answer: UserCode = parse(
            &self
                .post(&url, JSON, json!({"client_id": CLIENT_ID}).to_string())
                .await?,
        )?;
        let interval = (answer.interval.as_u64()).or_else(|| answer.interval.as_str()?.parse().ok());
        Ok(Device {
            code: answer.user_code,
            url: format!("{issuer}/codex/device"),
            id: answer.device_auth_id,
            interval: Duration::from_secs(interval.unwrap_or(5).max(1)),
        })
    }

    /// The tokens of the sign-in once the user entered the device code, asked for at the
    /// interval that the issuer set; fails once the code expired.
    pub async fn signed_in(&self, issuer: &str, device: &Device) -> Result<Tokens, Error> {
        #[derive(Deserialize)]
        struct Code {
            authorization_code: String,
            code_verifier: String,
        }
        let url = format!("{issuer}/api/accounts/deviceauth/token");
        let body = json!({"device_auth_id": device.id, "user_code": device.code}).to_string();
        let expires = tokio::time::Instant::now() + DEVICE_CODE_LIFE;
        let code: Code = loop {
            match self.post(&url, JSON, body.clone()).await {
                Ok(answer) => break parse(&answer)?,
                // The issuer answers 403 or 404 until the user entered the code.
                Err(Error::Api {
                    status: StatusCode::FORBIDDEN | StatusCode::NOT_FOUND,
                    ..
                }) if tokio::time::Instant::now() + device.interval < expires => {
                    tokio::time::sleep(device.interval).await;
                }
                Err(error) => return Err(error),
            }
        };
        let form = url::form_urlencoded::Serializer::new(String::new())
            .extend_pairs([
                ("grant_type", "authorization_code"),
                ("client_id", CLIENT_ID),
                ("code", &code.authorization_code),
                ("redirect_uri", &format!("{issuer}/deviceauth/callback")),
                ("code_verifier", &code.code_verifier),
            ])
            .finish();
        parse(&self.post(&format!("{issuer}/oauth/token"), FORM, form).await?)
    }

    /// New tokens for `tokens`, whose refresh token they use up. The issuer may leave out
    /// tokens that stay as they were.
    pub async fn refresh(&self, issuer: &str, tokens: &Tokens) -> Result<Tokens, Error> {
        #[derive(Deserialize)]
        struct Refreshed {
            id_token: Option<String>,
            access_token: Option<String>,
            refresh_token: Option<String>,
        }
        let body = json!({"client_id": CLIENT_ID, "grant_type": "refresh_token",
            "refresh_token": tokens.refresh_token, "refresh_reason": "proactive_expiry"});
        let new: Refreshed = parse(
            &self
                .post(&format!("{issuer}/oauth/token"), JSON, body.to_string())
                .await?,
        )?;
        let old = tokens.clone();
        Ok(Tokens {
            id_token: new.id_token.or(old.id_token),
            access_token: new.access_token.unwrap_or(old.access_token),
            refresh_token: new.refresh_token.unwrap_or(old.refresh_token),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A JWT whose payload is `claims`, unsigned.
    fn jwt(claims: &Value) -> String {
        format!("e30.{}.", URL_SAFE_NO_PAD.encode(claims.to_string()))
    }

    #[test]
    fn the_access_token_names_the_account_its_plan_and_its_expiry() {
        let access = jwt(&json!({"exp": 1_800_000_000,
            "https://api.openai.com/auth": {"chatgpt_account_id": "acct-1", "chatgpt_plan_type": "pro"}}));
        let file = json!({"OPENAI_API_KEY": null, "last_refresh": "2026-12-16T00:00:00Z",
            "tokens": {"id_token": "i", "access_token": access, "refresh_token": "r", "account_id": "acct-1"}});
        let tokens = serde_json::from_value::<SignIn>(file).unwrap().tokens.unwrap();
        assert_eq!(tokens.account().as_deref(), Some("acct-1"));
        assert_eq!(tokens.plan().as_deref(), Some("pro"));
        assert_eq!(tokens.expires(), Some(UNIX_EPOCH + Duration::from_secs(1_800_000_000)));

        let broken = Tokens {
            access_token: "not a jwt".into(),
            ..tokens
        };
        assert_eq!((broken.account(), broken.expires()), (None, None));
        assert!(serde_json::from_str::<SignIn>("{}").unwrap().tokens.is_none());
    }
}
