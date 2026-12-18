//! The configuration file.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};
use std::{env, fs, io};

use chrono::{NaiveDate, TimeDelta};
use serde::Deserialize;
use slopfarm_types::ReasoningEffort;
use slopfarm_upstream::Price;

use crate::journal::Retention;
use crate::recommend::{Role, Scoring};

/// The configuration that applies when there is no configuration file.
pub const BUILTIN: &str = include_str!("builtin.toml");

/// Whether a name matches a pattern of the configuration: alternatives separated by
/// `|`, in which `*` stands for any text, such as `smart|go/*` or `*/kimi-*`.
pub(crate) fn matches(pattern: &str, name: &str) -> bool {
    pattern.split('|').any(|alternative| {
        let mut parts = alternative.split('*');
        let Some(mut rest) = parts.next().and_then(|first| name.strip_prefix(first)) else {
            return false;
        };
        let mut parts: Vec<_> = parts.collect();
        let Some(last) = parts.pop() else {
            return rest.is_empty();
        };
        for part in parts {
            let Some(at) = rest.find(part) else { return false };
            rest = &rest[at + part.len()..];
        }
        rest.ends_with(last)
    })
}

/// The prefix of the model names that go straight to a provider, for internal clients:
/// `internal/<provider>/<model>`.
pub(crate) const INTERNAL: &str = "internal/";

/// What the `*` of a pattern with one `*` stands for in a name that matches it, such as
/// `kimi-k3` for `go/*` and `go/kimi-k3`.
pub(crate) fn capture<'a>(pattern: &str, name: &'a str) -> Option<&'a str> {
    let (prefix, suffix) = pattern.split_once('*')?;
    name.strip_prefix(prefix)?.strip_suffix(suffix)
}

/// The configuration of slopfarm. See [`BUILTIN`] for a commented example.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Where the API and the dashboard listen.
    #[serde(default = "localhost")]
    pub listen: SocketAddr,
    /// The log filter, such as `info` or `info,slopfarm_core=debug`.
    #[serde(default = "info")]
    pub log: String,
    /// Where metrics, logs and traces go over OTLP/HTTP, such as `http://127.0.0.1:4318`;
    /// below it are `/v1/metrics`, `/v1/logs` and `/v1/traces`.
    #[serde(default, deserialize_with = "plain_http")]
    pub otlp: Option<url::Url>,
    /// The file with the password of the dashboard at `/stats`; defaults to `password` in
    /// the state directory, which is created with a random password if it is missing.
    pub password_file: Option<PathBuf>,
    /// Whether secrets in requests, such as API keys, are replaced by placeholders of
    /// the same format before they reach a provider, and put back in the answers.
    #[serde(default = "yes")]
    pub hide_secrets: bool,
    /// The private networks that slopfarm fetches images from besides public addresses,
    /// for providers that take images only inline; by default dn42's.
    #[serde(default = "dn42")]
    pub image_networks: Vec<ipnet::IpNet>,
    #[serde(default)]
    pub database: Database,
    #[serde(default)]
    pub providers: BTreeMap<String, Provider>,
    /// Alternative model names, each naming a `<provider>/<model>`, or a list of them
    /// to try in order.
    #[serde(default)]
    pub aliases: BTreeMap<String, Targets>,
    /// The consumers allowed to use the API. Without clients, the API is open.
    #[serde(default)]
    pub clients: BTreeMap<String, Client>,
    /// What models cost, by patterns of `<provider>/<model>`. They take precedence over
    /// the prices that providers publish, for a key, in their model lists or as slopfarm
    /// knows them.
    #[serde(default)]
    pub prices: BTreeMap<String, Price>,
    #[serde(default)]
    pub budgets: Budgets,
    /// Benchmarks from Artificial Analysis, if it is configured.
    pub artificial_analysis: Option<ArtificialAnalysis>,
    /// models.dev's list of every provider's models and prices, mirrored if it is configured.
    pub models_dev: Option<ModelsDev>,
    /// DecisionBench's scores of decision models, which the routing models' decisions go
    /// by, if it is configured.
    pub decision_bench: Option<DecisionBench>,
    /// How the routing models weigh the benchmarks' scores.
    #[serde(default)]
    pub recommended_option: RecommendedOption,
    /// The decision model that tells refusals in answers, if it is configured.
    pub judge: Option<Judge>,
}

/// The decision model that reads each answer of text alone and tells whether it refuses;
/// one that likely does goes to the next target, as other refusals do.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Judge {
    /// The model that judges the answers to aliases and `internal/` names, as consumers
    /// name it: a routing model, whose providers in the role `judge` judge, an alias or an
    /// `internal/<provider>/<model>`. A routing model's own answers go to those providers.
    pub model: String,
    /// How likely an answer must refuse to count as a refusal; 0.5 if not set.
    #[serde(default = "refuse_at")]
    pub refuse_at: f64,
    /// How likely an answer must object to count as a refusal; 0.75 if not set.
    #[serde(default = "object_at")]
    pub object_at: f64,
    /// How likely an answer must refuse or object for the dashboard to show it for review,
    /// as it shows those that fit none of the options; 0.25 if not set.
    #[serde(default = "review_at")]
    pub review_at: f64,
}

/// Where models.dev's list comes from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelsDev {
    /// Where the list is; `https://models.dev/api.json` if not set.
    pub url: Option<String>,
}

/// Where the scores of decision models come from, and which the routing models take.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DecisionBench {
    /// Where its leaderboard is; `https://www.decisionbench.lol/leaderboard.json` if not set.
    pub url: Option<String>,
}

/// How the routing models weigh the scores of each endpoint's benchmark.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RecommendedOption {
    /// Chats, by Artificial Analysis's Intelligence Index at a model's best setting; at
    /// least 29 if no floor is set.
    #[serde(default)]
    pub chats: Scores,
    /// Decisions, by DecisionBench's score; at least 60 if no floor is set.
    #[serde(default)]
    pub decisions: Scores,
}

/// The score that an endpoint's candidates have at least, and one that its picks prefer:
/// a model's chance grows from 5 points below it to 4 times at it and above.
#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Scores {
    pub floor: Option<f64>,
    pub preference: Option<f64>,
}

impl RecommendedOption {
    /// How chats weigh the scores.
    pub(crate) fn chat_scoring(&self) -> Scoring {
        self.chats.scoring(29.0)
    }

    /// How decisions weigh the scores.
    pub(crate) fn decision_scoring(&self) -> Scoring {
        self.decisions.scoring(60.0)
    }
}

impl Scores {
    /// How the scores weigh, with `floor` where none is set.
    fn scoring(self, floor: f64) -> Scoring {
        Scoring {
            floor: self.floor.unwrap_or(floor),
            preference: self.preference,
        }
    }
}

/// Where the benchmarks of Artificial Analysis come from.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtificialAnalysis {
    /// The file that holds an API key of its Insights Platform.
    pub api_key_file: PathBuf,
    /// Where its API is; `https://artificialanalysis.ai/api/v2` if not set.
    pub base_url: Option<String>,
    /// Ratings of models by model name, for the routing models: of models that it does not
    /// list, like one that it does; of models that it lists, corrections of their scores.
    /// They replace slopfarm's own of the same models, such as Muse Spark 1.3's -6.
    #[serde(default)]
    pub ratings: BTreeMap<String, Rating>,
}

/// A model rated like one that Artificial Analysis lists: at that model's settings, at its
/// own price, and with points added to its score. Without `like`, the model's
/// own scores count with the points, such as for one that does worse in use than they say.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rating {
    /// The name of the model it is like, such as `glm-5.3`. A model's own scores count
    /// before those of another.
    pub like: Option<String>,
    /// How many points of the Intelligence Index it scores more; fewer if negative.
    pub points: f64,
    /// The effort it runs at unless the request asks for one, instead of that of its best
    /// setting, such as for a provider that limits its output.
    pub effort: Option<ReasoningEffort>,
}

/// Rolling budgets, by patterns of model or client names.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Budgets {
    /// The share of its limit that a window of a downstream or client budget waits to be
    /// free again once it is used up, from 0 to below 1; 0.1 if not set. Upstream budgets
    /// take requests again once any money is free.
    pub free_again: Option<f64>,
    /// For the `<provider>/<model>` that answers, such as to keep to a provider's own
    /// limits: the most its requests may cost in USD within windows such as `1h`. Past a
    /// limit, an alias tries its next target.
    #[serde(default)]
    pub upstream: BTreeMap<String, BTreeMap<String, f64>>,
    /// For the models as consumers request them: aliases, routing models and
    /// `internal/<provider>/<model>`, which counts as its `<provider>/<model>` too.
    #[serde(default)]
    pub downstream: BTreeMap<String, Budget>,
    /// For clients, by patterns of their names, such as for a key given to someone else:
    /// the most their requests may count in USD within windows such as `1h`, as downstream
    /// budgets count them. Past a limit, their requests get 429.
    #[serde(default)]
    pub clients: BTreeMap<String, BTreeMap<String, f64>>,
}

/// The most the requests for some models may cost.
#[derive(Debug, Clone, Deserialize)]
pub struct Budget {
    /// Past a limit, the models answer at this pace in characters per second, one
    /// request at a time, instead of refusing requests.
    pub chars_per_second: Option<f64>,
    /// The most the requests may cost in USD within windows such as `1m` or `1h`.
    #[serde(flatten)]
    pub limits: BTreeMap<String, f64>,
}

/// The request journal.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// The database file; defaults to `slopfarm.db` in the state directory.
    pub path: Option<PathBuf>,
    /// How long records are kept, such as `90d`. Without it, records are kept forever.
    /// Budgets count from them after a restart, so it is at least twice the longest budget
    /// window.
    #[serde(default, deserialize_with = "duration_of")]
    pub keep: Option<Duration>,
    /// How long the bodies of requests and answers are kept, on both sides of slopfarm, at
    /// most `keep`; `7d` if not set, and `0d` keeps none.
    #[serde(default, deserialize_with = "duration_of")]
    pub keep_bodies: Option<Duration>,
    /// How many MB the kept bodies may take, deduplicated and compressed; 2000 if not
    /// set. Past it, the oldest go.
    pub body_limit_mb: Option<u64>,
}

/// An OpenAI-compatible API, or an API that searches the web.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// The URL below which `/chat/completions` is, such as `https://api.openai.com/v1`;
    /// for a provider that only searches, that of its API, such as `https://api.tavily.com`.
    pub base_url: String,
    /// The file that holds the API key. slopfarm reads it again when it changes. A
    /// provider whose key is a sign-in to an account, Codex, takes none: it signs in on
    /// the dashboard.
    pub api_key_file: Option<PathBuf>,
    /// Headers to send with each request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Headers whose values are secrets, by the files that hold them, such as
    /// `cf-aig-authorization` for Cloudflare or `x-portkey-api-key` for Portkey.
    #[serde(default)]
    pub secret_headers: BTreeMap<String, PathBuf>,
    /// How long a whole answer, or the start of a stream, may take; the client's `10m` if
    /// not set.
    #[serde(default, deserialize_with = "duration_of")]
    pub timeout: Option<Duration>,
    /// How long a stream may be silent before it counts as stalled; the client's `5m` if
    /// not set.
    #[serde(default, deserialize_with = "duration_of")]
    pub idle_timeout: Option<Duration>,
    /// How the provider speaks the API; detected from the base URL if not set.
    pub dialect: Option<slopfarm_upstream::Dialect>,
    /// Features the provider lacks, beyond what its dialect says.
    #[serde(default)]
    pub lacks: Vec<slopfarm_upstream::Feature>,
    /// Features the provider has, although its dialect says otherwise.
    #[serde(default)]
    pub supports: Vec<slopfarm_upstream::Feature>,
    /// What all its models answer that most models refuse, beyond what its dialect says:
    /// any of `abliterated`, whose refusals were taken out and which slopfarm tries first
    /// after a refusal, `nsfw` and `cyber`. Each counts as written, so a provider of
    /// abliterated models names all three.
    #[serde(default)]
    pub uncensored: Vec<slopfarm_upstream::Uncensored>,
    /// How much the requests to the provider count against budgets, as a multiple of
    /// what they cost.
    #[serde(default)]
    pub cost_multiplier: CostMultiplier,
    /// Whether a subscription pays for the requests, such as a coding plan. The routing
    /// models count what its requests cost at the plan's pace, how fast its windows are
    /// used for how fast they pass, the more so the dearer the model. OpenCode Go's models
    /// count as on a plan without it; a provider that publishes no allowance needs
    /// `plan_price`.
    #[serde(default)]
    pub plan: bool,
    /// What the plan costs a month in USD, which a plan needs where the provider publishes
    /// no allowance, such as MiniMax. It puts the provider on a plan. slopfarm counts a
    /// request at the share of the plan seen live, and sizes the plan's windows by this
    /// price. Of Codex, whose shares are not known, the longest window holds its part of
    /// the price, and slopfarm learns one share from what its requests used of it.
    pub plan_price: Option<f64>,
    /// The routing models that it serves, each a name below `slopfarm/` that exists while a
    /// provider of models names it, with its roles there: its chat models answer chats, its
    /// decision models decisions, or judge the answers, and it searches the web. Every role
    /// in `slopfarm/recommended-option` if not set; `{}` keeps it out of all.
    #[serde(default = "recommended")]
    pub routing_models: BTreeMap<String, Vec<Role>>,
    /// What its model list does not say of its models, by name.
    #[serde(default)]
    pub models: BTreeMap<String, Model>,
}

/// A provider's model.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// Features the model lacks beyond what its provider and its model list say, such
    /// as `images` for a model that takes text only.
    #[serde(default)]
    pub lacks: Vec<slopfarm_upstream::Feature>,
    /// The most tokens of input it takes, in place of what its model list says. The
    /// routing models take only chat models known to take 350,000, and decision models
    /// whose context is known.
    pub context: Option<u64>,
    /// What it answers that most models refuse, beyond what its provider and its name say,
    /// such as `["nsfw", "cyber"]`.
    #[serde(default)]
    pub uncensored: Vec<slopfarm_upstream::Uncensored>,
    /// How long its prompt cache likely keeps a prompt after the last one that had it, in
    /// place of what slopfarm saw live of the model, or `10m`.
    #[serde(default, deserialize_with = "duration_of")]
    pub cache_life: Option<Duration>,
}

/// Factors for the costs of a provider's requests, such as 0.2 for a subscription key
/// that costs a fifth of the API price.
#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct CostMultiplier {
    /// For costs estimated from prices, when the answer reports none.
    pub estimated: f64,
    /// For costs that answers report.
    pub reported: f64,
}

impl Default for CostMultiplier {
    fn default() -> Self {
        Self {
            estimated: 1.0,
            reported: 1.0,
        }
    }
}

impl Provider {
    /// The dialect: as configured, else as the base URL tells.
    pub fn dialect(&self) -> slopfarm_upstream::Dialect {
        self.dialect
            .unwrap_or_else(|| slopfarm_upstream::Dialect::detect(&self.base_url))
    }

    /// Whether the provider is on a plan: with `plan = true` or a `plan_price`.
    pub fn on_plan(&self) -> bool {
        self.plan || self.plan_price.is_some()
    }

    /// What the provider supports: what its dialect supports, adjusted by `lacks` and
    /// `supports`.
    pub fn capabilities(&self) -> slopfarm_upstream::Capabilities {
        let mut capabilities = self.dialect().capabilities();
        capabilities.remove(self.lacks.iter().copied());
        capabilities.add(self.supports.iter().copied());
        capabilities
    }
}

/// One target or several to try in order.
#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum Targets {
    One(String),
    Fallbacks(Vec<String>),
}

impl Targets {
    pub fn list(&self) -> &[String] {
        match self {
            Self::One(target) => std::slice::from_ref(target),
            Self::Fallbacks(targets) => targets,
        }
    }
}

/// A consumer of the API.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Client {
    /// The file that holds the client's key. If it does not exist, slopfarm creates it
    /// with a new random key. Defaults to `keys/<name>` in the state directory.
    pub key_file: Option<PathBuf>,
    /// The models that the client may use, by patterns such as `fast` or `go/*`; the
    /// routing models, `slopfarm/*`, if not set.
    #[serde(default = "routing_models")]
    pub models: Vec<String>,
    /// Whether the client may also use every provider's models as
    /// `internal/<provider>/<model>`, which go straight to the provider, whatever
    /// `models` says.
    #[serde(default)]
    pub internal: bool,
    /// When the key stops working, as a TOML date or date-time; dates are UTC.
    pub expires: Option<toml::value::Datetime>,
}

/// Where the configuration came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    File(PathBuf),
    Builtin,
}

impl std::fmt::Display for Source {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::File(path) => path.display().fmt(f),
            Self::Builtin => f.write_str("the builtin default configuration"),
        }
    }
}

/// Why the configuration is unusable.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read {}: {source}", path.display())]
    Read { path: PathBuf, source: io::Error },
    #[error("invalid configuration in {source_name}: {error}")]
    Parse {
        source_name: Source,
        error: toml::de::Error,
    },
    #[error("{0}")]
    Invalid(String),
}

impl Config {
    /// Loads the configuration from `path`, else from the first file in the standard
    /// locations, else the builtin one.
    pub fn load(path: Option<&Path>) -> Result<(Self, Source), ConfigError> {
        let Some(path) = path
            .map(Path::to_path_buf)
            .or_else(|| standard_paths().find(|p| p.is_file()))
        else {
            return Ok((Self::parse(BUILTIN, Source::Builtin)?, Source::Builtin));
        };
        let text = fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.clone(),
            source,
        })?;
        let source = Source::File(path);
        Ok((Self::parse(&text, source.clone())?, source))
    }

    pub fn parse(text: &str, source: Source) -> Result<Self, ConfigError> {
        toml::from_str(text).map_err(|error| ConfigError::Parse {
            source_name: source,
            error,
        })
    }

    /// The database file.
    pub fn database_path(&self) -> PathBuf {
        self.database
            .path
            .clone()
            .unwrap_or_else(|| state_dir().join("slopfarm.db"))
    }

    /// How long the journal keeps records and bodies, and how much room the bodies get.
    pub fn retention(&self) -> Retention {
        let records = self.database.keep;
        let bodies = (self.database.keep_bodies).unwrap_or(Duration::from_secs(7 * 24 * 60 * 60));
        Retention {
            records,
            bodies: records.map_or(bodies, |records| bodies.min(records)),
            body_limit: self.database.body_limit_mb.unwrap_or(2000) * 1_000_000,
        }
    }

    /// The file with the key of the named client.
    pub fn key_file(&self, client: &str) -> PathBuf {
        let configured = self.clients.get(client).and_then(|c| c.key_file.clone());
        configured.unwrap_or_else(|| state_dir().join("keys").join(client))
    }

    /// The file with the password of the dashboard.
    pub fn password_file(&self) -> PathBuf {
        self.password_file
            .clone()
            .unwrap_or_else(|| state_dir().join("password"))
    }
}

/// `$XDG_CONFIG_HOME/slopfarm/config.toml`, then `/etc/slopfarm/config.toml`.
pub fn standard_paths() -> impl Iterator<Item = PathBuf> {
    [
        xdg_dir("XDG_CONFIG_HOME", ".config").join("slopfarm/config.toml"),
        PathBuf::from("/etc/slopfarm/config.toml"),
    ]
    .into_iter()
}

/// `$STATE_DIRECTORY` under systemd, else `$XDG_STATE_HOME/slopfarm`.
fn state_dir() -> PathBuf {
    // systemd sets STATE_DIRECTORY for services with `StateDirectory=`.
    if let Some(dirs) = env::var_os("STATE_DIRECTORY")
        && let Some(dir) = env::split_paths(&dirs).next()
    {
        return dir;
    }
    xdg_dir("XDG_STATE_HOME", ".local/state").join("slopfarm")
}

fn xdg_dir(var: &str, fallback: &str) -> PathBuf {
    env::var_os(var)
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env::var_os("HOME").unwrap_or_default()).join(fallback))
}

/// The moment a TOML date or date-time names; dates and local times count as UTC.
pub(crate) fn instant(datetime: &toml::value::Datetime) -> Option<SystemTime> {
    let (date, time) = (datetime.date?, datetime.time);
    let (hour, minute, second) = time.map_or((0, 0, 0), |t| (t.hour, t.minute, t.second.unwrap_or(0)));
    let moment = NaiveDate::from_ymd_opt(date.year.into(), date.month.into(), date.day.into())?
        .and_hms_opt(hour.into(), minute.into(), second.into())?
        .and_utc();
    let offset = match datetime.offset {
        Some(toml::value::Offset::Custom { minutes }) => minutes,
        _ => 0,
    };
    Some((moment - TimeDelta::minutes(offset.into())).into())
}

/// A duration as the configuration writes it: a whole number and a unit, `s`, `m`, `h`
/// or `d`, such as `30s`, `10m`, `1h` or `7d`.
pub(crate) fn duration(text: &str) -> Option<Duration> {
    let (number, unit) = text.split_at(text.find(|c: char| !c.is_ascii_digit())?);
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 60 * 60,
        "d" => 24 * 60 * 60,
        _ => return None,
    };
    number
        .parse::<u64>()
        .ok()?
        .checked_mul(seconds)
        .map(Duration::from_secs)
}

/// A [`duration`] in the configuration.
fn duration_of<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<Duration>, D::Error> {
    let text = String::deserialize(deserializer)?;
    let wrong = || serde::de::Error::custom(format!("{text:?} is no duration such as 30s, 10m, 1h or 7d"));
    duration(&text).map(Some).ok_or_else(wrong)
}

/// A URL that slopfarm reaches over plain HTTP, as it does an OTLP endpoint.
fn plain_http<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<url::Url>, D::Error> {
    let url = url::Url::deserialize(deserializer)?;
    if url.scheme() != "http" {
        return Err(serde::de::Error::custom(
            "slopfarm sends OTLP over plain HTTP; give an http:// URL",
        ));
    }
    Ok(Some(url))
}

fn yes() -> bool {
    true
}

/// The networks of dn42.
fn dn42() -> Vec<ipnet::IpNet> {
    ["172.20.0.0/14", "fd00::/8"]
        .map(|net| net.parse().expect("the networks are valid"))
        .into()
}

fn localhost() -> SocketAddr {
    SocketAddr::from(([127, 0, 0, 1], 8484))
}

fn info() -> String {
    "info".into()
}

fn refuse_at() -> f64 {
    0.5
}

fn object_at() -> f64 {
    0.75
}

fn review_at() -> f64 {
    0.25
}

fn recommended() -> BTreeMap<String, Vec<Role>> {
    [("slopfarm/recommended-option".into(), Role::ALL.to_vec())].into()
}

fn routing_models() -> Vec<String> {
    vec!["slopfarm/*".into()]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::UNIX_EPOCH;

    #[test]
    fn patterns_match_names() {
        let cases = [
            ("smart", "smart", true),
            ("smart", "smarter", false),
            ("go/*", "go/kimi-k3", true),
            ("go/*", "openrouter/go/x", false),
            ("*", "anything", true),
            ("*/kimi-*", "go/kimi-k3", true),
            ("*/kimi-*", "go/glm-5.3", false),
            ("openrouter/*:free", "openrouter/x/y:free", true),
            ("openrouter/*:free", "openrouter/x/y", false),
            ("a*a", "a", false),
            ("coder|go/*", "coder", true),
            ("coder|go/*", "go/glm-5.3", true),
            ("coder|go/*", "smart", false),
        ];
        for (pattern, name, expected) in cases {
            assert_eq!(matches(pattern, name), expected, "{pattern} {name}");
        }
        assert_eq!(capture("go/*", "go/kimi-k3"), Some("kimi-k3"));
        assert_eq!(capture("*:free", "x/y:free"), Some("x/y"));
        assert_eq!(capture("go/*", "other/kimi-k3"), None);
        assert_eq!(capture("go", "go"), None, "no *");
    }

    #[test]
    fn builtin_configuration_is_valid() {
        let config = Config::parse(BUILTIN, Source::Builtin).unwrap();
        assert_eq!(config.listen, "127.0.0.1:8484".parse().unwrap());
        assert_eq!(config.providers["ollama"].base_url, "http://127.0.0.1:11434/v1");
        assert!(config.clients.is_empty());
        assert_eq!(config.retention().records, None);

        // So are its commented examples: the lines that hold a table or a key.
        let toml = |line: &str| {
            (line.starts_with('[') && !line.starts_with("[]"))
                || line.split_once(" = ").is_some_and(|(key, _)| !key.contains(' '))
        };
        let examples: String = (BUILTIN.lines())
            .map(|line| line.strip_prefix("# ").filter(|line| toml(line)).unwrap_or(line))
            .flat_map(|line| [line, "\n"])
            .collect();
        let examples = Config::parse(&examples, Source::Builtin).unwrap();
        let providers: Vec<_> = examples.providers.keys().collect();
        assert_eq!(
            providers,
            [
                "ablitron",
                "codex",
                "entrim",
                "exa",
                "firecrawl",
                "ollama",
                "openlux",
                "tavily",
                "typesafe"
            ]
        );
        use slopfarm_upstream::Feature::{ChatCompletions, TextCompletions};
        assert_eq!(examples.providers["typesafe"].lacks, [ChatCompletions, TextCompletions]);
        let dialect = |name: &str| examples.providers[name].dialect().to_string();
        assert_eq!(
            ["exa", "firecrawl", "tavily"].map(dialect),
            ["exa", "firecrawl", "tavily"]
        );
        let pro = &examples.providers["ablitron"].models["ablitron-pro"];
        assert_eq!(
            (&pro.lacks[..], pro.context),
            (&[slopfarm_upstream::Feature::Images][..], Some(1_000_000))
        );
        let codex = &examples.providers["codex"];
        assert_eq!(
            (codex.dialect(), codex.plan_price),
            (slopfarm_upstream::Dialect::Codex, Some(500.0))
        );
        let entrim = &examples.providers["entrim"];
        assert_eq!(entrim.dialect(), slopfarm_upstream::Dialect::Entrim);
        assert_eq!(
            entrim.models["zai-org/GLM-5.3-Uncensored"].lacks,
            [slopfarm_upstream::Feature::Images]
        );
        let ollama = &examples.providers["ollama"];
        assert_eq!(ollama.dialect(), slopfarm_upstream::Dialect::Ollama);
        assert_eq!(ollama.models["qwen3.5:9b"].cache_life, Some(Duration::from_secs(300)));
        assert_eq!(examples.artificial_analysis.unwrap().ratings.len(), 3);
        let (chats, decisions) = (
            examples.recommended_option.chat_scoring(),
            examples.recommended_option.decision_scoring(),
        );
        assert_eq!(
            (chats.floor, chats.preference, decisions.floor),
            (29.0, Some(45.0), 60.0)
        );
        let models_dev = examples.models_dev.unwrap().url;
        assert_eq!(models_dev.as_deref(), Some("https://models.dev/api.json"));
        let decisions = examples.decision_bench.unwrap();
        assert_eq!(
            decisions.url.as_deref(),
            Some("https://www.decisionbench.lol/leaderboard.json")
        );
        let judge = examples.judge.unwrap();
        assert_eq!(
            (judge.model.as_str(), judge.refuse_at, judge.object_at, judge.review_at),
            (
                "internal/openrouter/perplexity/pplx-decider-flash-v1.2",
                0.5,
                0.75,
                0.25
            )
        );
        assert_eq!(examples.budgets.free_again, Some(0.1));
        assert_eq!(examples.budgets.upstream.len(), 3);
        assert_eq!(examples.budgets.clients["alice"].len(), 3);
        assert_eq!(examples.clients["alice"].models.len(), 3);
    }

    #[test]
    fn typos_are_errors() {
        let error = Config::parse("listen = \"127.0.0.1:1\"\nlistn = 1", Source::Builtin).unwrap_err();
        assert!(error.to_string().contains("listn"), "{error}");
        let error = Config::parse(
            "[providers.x]\nbase_url = \"http://x\"\napi_key = \"sk\"",
            Source::Builtin,
        );
        assert!(error.is_err());
        let error = Config::parse("[clients.x]\nkey = \"sk\"", Source::Builtin);
        assert!(error.is_err());
    }

    #[test]
    fn otlp_takes_plain_http() {
        let parse = |url: &str| Config::parse(&format!("otlp = \"{url}\""), Source::Builtin);
        let config = parse("http://127.0.0.1:4318").unwrap();
        assert_eq!(config.otlp.map(String::from).as_deref(), Some("http://127.0.0.1:4318/"));
        let error = parse("https://otlp.example").unwrap_err().to_string();
        assert!(error.contains("plain HTTP"), "{error}");
    }

    #[test]
    fn providers_name_their_routing_models() {
        let parse = |extra: &str| {
            let config = Config::parse(
                &format!("[providers.p]\nbase_url = \"http://p\"\n{extra}"),
                Source::Builtin,
            );
            config.map(|config| config.providers["p"].routing_models.clone())
        };
        let recommended = |roles: &[Role]| [("slopfarm/recommended-option".to_owned(), roles.to_vec())].into();
        assert_eq!(parse("").unwrap(), recommended(&Role::ALL));
        assert!(parse("routing_models = {}").unwrap().is_empty());
        let judge = parse("routing_models = { \"slopfarm/recommended-option\" = [\"judge\"] }");
        assert_eq!(judge.unwrap(), recommended(&[Role::Judge]));
        let error = parse("routing_models = { \"slopfarm/a\" = [\"chat\"] }")
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown variant `chat`"), "{error}");
    }

    #[test]
    fn paths_default_to_the_state_directory() {
        let config = Config::parse("[clients.alice]", Source::Builtin).unwrap();
        assert!(config.database_path().ends_with("slopfarm/slopfarm.db"));
        assert!(config.key_file("alice").ends_with("slopfarm/keys/alice"));
        assert!(config.password_file().ends_with("slopfarm/password"));
        let day = Duration::from_secs(86_400);
        let retention = Retention {
            records: None,
            bodies: 7 * day,
            body_limit: 2_000_000_000,
        };
        assert_eq!(config.retention(), retention);
        let config = Config::parse(
            "[database]\npath = \"/x.db\"\nkeep = \"2d\"\nkeep_bodies = \"0d\"\nbody_limit_mb = 1\n\
             [clients.a]\nkey_file = \"/k\"",
            Source::Builtin,
        )
        .unwrap();
        assert_eq!(config.database_path(), Path::new("/x.db"));
        let retention = Retention {
            records: Some(2 * day),
            bodies: Duration::ZERO,
            body_limit: 1_000_000,
        };
        assert_eq!(config.retention(), retention);
        assert_eq!(config.key_file("a"), Path::new("/k"));
        // Bodies go with their records at the latest.
        let config = Config::parse("[database]\nkeep = \"2d\"", Source::Builtin).unwrap();
        assert_eq!(config.retention().bodies, 2 * day);
    }

    #[test]
    fn durations_have_a_unit() {
        assert_eq!(duration("30s"), Some(Duration::from_secs(30)));
        assert_eq!(duration("10m"), Some(Duration::from_secs(600)));
        assert_eq!(duration("1h"), Some(Duration::from_secs(3600)));
        assert_eq!(duration("7d"), Some(Duration::from_secs(7 * 86_400)));
        assert_eq!(duration("0d"), Some(Duration::ZERO));
        for wrong in ["", "m", "1", "1 m", "1w", "-1m", "1.5h", "99999999999999999999d"] {
            assert_eq!(duration(wrong), None, "{wrong}");
        }
        let error = Config::parse("[database]\nkeep = 90", Source::Builtin).unwrap_err();
        assert!(error.to_string().contains("expected a string"), "{error}");
        let error = Config::parse(
            "[providers.p]\nbase_url = \"http://p\"\ntimeout = \"10 min\"",
            Source::Builtin,
        );
        let error = error.unwrap_err().to_string();
        assert!(
            error.contains("\"10 min\" is no duration such as 30s, 10m, 1h or 7d"),
            "{error}"
        );
    }

    #[test]
    fn aliases_take_one_target_or_several() {
        let config = Config::parse("[aliases]\na = \"p/x\"\nb = [\"p/y\", \"q/z\"]", Source::Builtin).unwrap();
        assert_eq!(config.aliases["a"].list(), ["p/x"]);
        assert_eq!(config.aliases["b"].list(), ["p/y", "q/z"]);
    }

    #[test]
    fn dates_are_instants() {
        let parse = |text: &str| {
            let config = Config::parse(&format!("[clients.a]\nexpires = {text}"), Source::Builtin).unwrap();
            instant(config.clients["a"].expires.as_ref().unwrap()).unwrap()
        };
        let seconds = |t: SystemTime| t.duration_since(UNIX_EPOCH).unwrap().as_secs();
        assert_eq!(seconds(parse("1970-01-02")), 86_400);
        assert_eq!(seconds(parse("2000-03-01")), 951_868_800);
        assert_eq!(seconds(parse("2027-01-01T12:30:00Z")), 1_798_806_600);
        assert_eq!(seconds(parse("2027-01-01T12:30:00+02:00")), 1_798_806_600 - 7200);
        assert_eq!(seconds(parse("2027-01-01T12:30:00")), 1_798_806_600);
    }
}
