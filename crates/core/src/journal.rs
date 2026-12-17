//! The database, in turso: one record per request with the providers it went to. The
//! modules that keep more in it hold their own queries: bodies, hiding, benchmarks, lists,
//! donations, sign-ins, the use of plans. Its schema grows by the migrations in `migrations/`, which run when it
//! opens.
//!
//! Requests hand their records to a channel and never wait for the database; a
//! writer task stores them in batches.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fs;
use std::future::Future;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use slopfarm_upstream::Exchange;
use tokio::sync::{mpsc, oneshot};
use turso::core::types::FromValue;
use turso::params::IntoParams;
use turso::{Connection, Database, Row};

use crate::blobs::Blob;
use crate::bodies;
use crate::budget::Layer;
use crate::judge::{Judgment, Verdict};
use crate::recommend::Route;
use crate::secret::private_parent;

/// The schema as migrations, in order. A database runs those it has not run yet when it
/// opens, each in a transaction. A released migration never changes; a change to the
/// schema is a new one.
const MIGRATIONS: [&str; 22] = [
    include_str!("migrations/1_tables.sql"),
    include_str!("migrations/2_charged.sql"),
    include_str!("migrations/3_model_lists.sql"),
    include_str!("migrations/4_attempts_and_bodies.sql"),
    include_str!("migrations/5_cache_writes.sql"),
    include_str!("migrations/6_attempt_costs.sql"),
    include_str!("migrations/7_price_lists.sql"),
    include_str!("migrations/8_searches.sql"),
    include_str!("migrations/9_forget_generic_secrets.sql"),
    include_str!("migrations/10_donations.sql"),
    include_str!("migrations/11_directories.sql"),
    include_str!("migrations/12_forget_ids_of_opencode.sql"),
    include_str!("migrations/13_forget_quoted_passwords.sql"),
    include_str!("migrations/14_forget_secrets.sql"),
    include_str!("migrations/15_blobs.sql"),
    include_str!("migrations/16_error_codes.sql"),
    include_str!("migrations/17_verdicts.sql"),
    include_str!("migrations/18_judged_options.sql"),
    include_str!("migrations/19_decisions_in_their_requests.sql"),
    include_str!("migrations/20_routes.sql"),
    include_str!("migrations/21_sign_ins.sql"),
    include_str!("migrations/22_plan_use.sql"),
];

const COLUMNS: &str = "at, client, endpoint, model, provider, upstream_model, stream, status, error, \
    prompt_tokens, completion_tokens, cached_tokens, reasoning_tokens, ttft_ms, duration_ms, attempts, response_id, cost, charged, throttled, \
    cache_write_tokens, search_provider, search_cost, code, route, grace";

/// The status of a request whose consumer went away, as nginx calls it: 499 Client Closed
/// Request.
pub(crate) const GONE: u16 = 499;

/// The requests that failed: those whose consumer went away, `GONE`, count as left, and
/// those answered with a refusal, as every target refused, as failed.
const FAILED: &str = "(status >= 400 AND status <> 499 OR code IS 'content_policy_violation')";

/// How often old records and bodies are deleted.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

/// How long a connection waits for another to release the database.
const LOCK_TIMEOUT: Duration = Duration::from_secs(5);

/// How many records may wait for the writer before new ones are dropped.
const BACKLOG: usize = 4096;

/// One answered request.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    /// When the request arrived.
    pub at: SystemTime,
    /// The client that made it, if clients are configured.
    pub client: Option<Arc<str>>,
    /// The endpoint path, such as `/chat/completions`.
    pub endpoint: Cow<'static, str>,
    /// The model as requested.
    pub model: String,
    pub provider: Arc<str>,
    /// The model as the provider knows it.
    pub upstream_model: String,
    pub stream: bool,
    /// The HTTP status of the answer; 499 if the consumer went away, 502 if the
    /// provider failed in the middle of a stream, 504 if it stalled.
    pub status: u16,
    pub error: Option<String>,
    /// The error's code, such as `content_policy_violation`, where it names one.
    pub code: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    /// The prompt tokens read from the provider's prompt cache, and those written to it.
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    /// Time to the first chunk of a stream, from the start of the attempt that answered.
    pub ttft: Option<Duration>,
    pub duration: Duration,
    /// How many providers were tried; more than one if fallbacks were needed.
    pub attempts: u32,
    /// The ID that the provider gave the completion.
    pub response_id: Option<String>,
    /// What the request cost in USD: the sum of its attempts' costs, each as the provider
    /// reported it or by its price at the model's share of a plan, times the provider's
    /// cost multiplier.
    pub cost: Option<f64>,
    /// What it counts against the budgets of the model as requested and of the client:
    /// its cost, or for a free model that the routing model picked, its list price.
    pub charged: Option<f64>,
    /// Whether it was answered at a throttled pace, past its budget.
    pub throttled: bool,
    /// The provider that searched the web for it, if one did, and what the search cost in
    /// USD where the provider reports it.
    pub search_provider: Option<Arc<str>>,
    pub search_cost: Option<f64>,
    /// Why the routing model sent it to the target it tried first, if a routing model
    /// was asked.
    pub route: Option<Route>,
}

impl Record {
    /// The record of a request for `model` at `endpoint` that arrived at `at`, before
    /// anything else is known of it.
    pub(crate) fn new(at: SystemTime, endpoint: &'static str, model: String) -> Self {
        Self {
            at,
            client: None,
            endpoint: endpoint.into(),
            model,
            provider: "".into(),
            upstream_model: String::new(),
            stream: false,
            status: 0,
            error: None,
            code: None,
            prompt_tokens: None,
            completion_tokens: None,
            cached_tokens: None,
            cache_write_tokens: None,
            reasoning_tokens: None,
            ttft: None,
            duration: Duration::ZERO,
            attempts: 0,
            response_id: None,
            cost: None,
            charged: None,
            throttled: false,
            search_provider: None,
            search_cost: None,
            route: None,
        }
    }
}

/// A provider that a request went to.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Attempt {
    pub provider: Arc<str>,
    /// The model as the provider knows it.
    pub model: String,
    /// The effort that the routing model sent, if it picked the target.
    pub effort: Option<String>,
    /// As for the record: the HTTP status of the answer, the error and its code.
    pub status: u16,
    pub error: Option<String>,
    pub code: Option<String>,
    /// The judge's judgment of its answer, if it judged one.
    pub judgment: Option<Judgment>,
    /// The attempts of the judge's decision on its answer, if the judge was asked.
    pub judge: Vec<Attempt>,
    pub duration: Duration,
    /// What its answers cost, those the consumer did not get included, and what they count
    /// against the budgets of the model as requested and of the client.
    pub cost: Option<f64>,
    pub charged: Option<f64>,
    /// What went over the wire, if bodies are kept.
    pub exchanges: Vec<Exchange>,
    /// The blobs of encrypted reasoning that the consumer got from it: the SHA-256 hash of
    /// their data, and the reasoning tokens they hold.
    pub blobs: Vec<(Vec<u8>, u64)>,
}

impl Attempt {
    /// The target, as `<provider>/<model>`.
    pub(crate) fn target(&self) -> String {
        format!("{}/{}", self.provider, self.model)
    }
}

/// The judge's verdicts on the answers of a target: how many of each, in the order of
/// [`Verdict::ALL`], and how likely they were to refuse and to object, on average.
#[derive(Debug, Clone, PartialEq)]
pub struct Verdicts {
    /// The target, as `<provider>/<model>`.
    pub target: String,
    pub counts: [u64; 5],
    pub refuses: f64,
    pub objects: f64,
}

/// What the journal keeps of a request beyond its record.
#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Trail {
    /// The providers it went to, in order.
    pub attempts: Vec<Attempt>,
    /// What the consumer sent and got, if bodies are kept: the answer whole, or each
    /// chunk of a stream on a line of its own.
    pub consumer: Exchange,
}

/// How long the journal keeps what it stores.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Retention {
    /// How long records are kept; forever without.
    pub records: Option<Duration>,
    /// How long the bodies of requests and answers are kept; zero keeps none.
    pub bodies: Duration,
    /// How many bytes the kept bodies may take in the database.
    pub body_limit: u64,
}

/// Totals over a time span.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Totals {
    pub requests: u64,
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub mean_ttft: Option<Duration>,
    pub mean_duration: Option<Duration>,
    /// What the requests whose cost is known cost, in USD.
    pub cost: f64,
}

/// Totals of one model over a time span.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelTotals {
    pub model: String,
    pub requests: u64,
    /// The requests that failed, not counting those whose consumer went away.
    pub errors: u64,
    pub prompt_tokens: u64,
    /// Of the prompt tokens, those read from the provider's prompt cache and those written
    /// to it; none if no request reported them.
    pub cached_tokens: Option<u64>,
    pub cache_write_tokens: Option<u64>,
    pub completion_tokens: u64,
    /// The medians of the time to the first token and of the output tokens per second after
    /// it, of the streams that succeeded and were not throttled, at the provider that
    /// answered.
    pub median_ttft: Option<Duration>,
    pub output_per_second: Option<f64>,
    /// In USD, of the requests whose cost is known.
    pub cost: f64,
    /// What the requests counted against the budgets of the models as requested, in USD.
    pub charged: f64,
}

/// The database.
#[derive(Debug, Clone)]
pub struct Store {
    db: Database,
}

/// Hands records to the writer. Cloning is cheap.
#[derive(Debug, Clone)]
pub struct Journal {
    records: mpsc::Sender<Entry>,
    /// Whether bodies are kept.
    bodies: bool,
}

impl Store {
    /// Opens the database at `path`, creating it and its directory if needed. Only the
    /// owner can read it, since it holds the hidden secrets.
    pub async fn open(path: &Path) -> Result<Self, turso::Error> {
        let failed = |e: std::io::Error| turso::Error::Error(format!("cannot prepare {}: {e}", path.display()));
        private_parent(path).map_err(failed)?;
        let name = path
            .to_str()
            .ok_or_else(|| turso::Error::Error(format!("{} is not UTF-8", path.display())))?;
        let store = Self {
            db: turso::Builder::new_local(name).build().await?,
        };
        migrate(&store.connect()?).await?;
        for file in [name.to_owned(), format!("{name}-wal")] {
            if Path::new(&file).exists() {
                fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).map_err(failed)?;
            }
        }
        Ok(store)
    }

    /// A connection that waits for the locks of others instead of failing at once, as
    /// requests and the journal writer write at the same time.
    pub(crate) fn connect(&self) -> Result<Connection, turso::Error> {
        let conn = self.db.connect()?;
        conn.busy_timeout(LOCK_TIMEOUT)?;
        Ok(conn)
    }

    /// What the requests that finished since `since` count against budgets, as they
    /// finished: what each was charged for the model requested and for its client, and
    /// what each of its attempts cost for its `<provider>/<model>`.
    pub(crate) async fn costs(&self, since: SystemTime) -> Result<Vec<(Layer, String, SystemTime, f64)>, turso::Error> {
        let conn = self.connect()?;
        // A request finishes after it starts; none takes longer than a day.
        let recent = "r.at >= ?1 - 86400000 AND r.at + r.duration_ms >= ?1";
        let queries = [
            (
                Layer::Downstream,
                format!(
                    "SELECT model, at + duration_ms, charged FROM requests r WHERE {recent} AND charged IS NOT NULL"
                ),
            ),
            (
                Layer::Upstream,
                format!(
                    "SELECT a.provider || '/' || a.model, r.at + r.duration_ms, a.cost FROM attempts a \
                     JOIN requests r ON r.id = a.request WHERE {recent} AND a.cost IS NOT NULL"
                ),
            ),
            (
                Layer::Client,
                format!(
                    "SELECT client, at + duration_ms, charged FROM requests r WHERE {recent} \
                     AND charged IS NOT NULL AND client IS NOT NULL"
                ),
            ),
        ];
        let mut costs = Vec::new();
        for (layer, sql) in queries {
            let cost = |row: &Row| Ok((layer, row.get(0)?, time(row.get(1)?), row.get(2)?));
            costs.extend(all(&conn, &sql, (millis(since),), cost).await?);
        }
        Ok(costs)
    }

    /// What the searches with the provider cost since `since`, where it reported the costs.
    pub(crate) async fn search_cost(&self, provider: &str, since: SystemTime) -> Result<f64, turso::Error> {
        let sql = "SELECT coalesce(sum(search_cost), 0.0) FROM requests WHERE search_provider = ?1 AND at >= ?2";
        Ok(first(&self.connect()?, sql, (provider, millis(since)))
            .await?
            .unwrap_or(0.0))
    }

    /// A journal and the writer that must run for its records to be stored. The
    /// writer deletes what is past its retention, at once and then every hour. It
    /// finishes once every clone of the journal is dropped and all its records are stored.
    pub fn journal(
        &self,
        retention: Retention,
    ) -> Result<(Journal, impl Future<Output = ()> + Send + use<>), turso::Error> {
        let (records, received) = mpsc::channel(BACKLOG);
        let journal = Journal {
            records,
            bodies: !retention.bodies.is_zero(),
        };
        Ok((journal, write(self.connect()?, received, retention)))
    }

    /// The record of the answer with the given provider ID.
    pub(crate) async fn find(&self, response_id: &str) -> Result<Option<Record>, turso::Error> {
        let sql = format!("SELECT {COLUMNS} FROM requests WHERE response_id = ?1 LIMIT 1");
        Ok(all(&self.connect()?, &sql, (response_id,), record).await?.pop())
    }

    /// The latest records with their IDs, newest first.
    pub async fn recent(&self, limit: u32) -> Result<Vec<(i64, Record)>, turso::Error> {
        let sql = format!("SELECT {COLUMNS}, id FROM requests ORDER BY id DESC LIMIT ?1");
        all(&self.connect()?, &sql, (limit,), |row| Ok((row.get(26)?, record(row)?))).await
    }

    /// The requests that a target took since then, oldest first: those it answered and
    /// streams that began, also where the consumer went away or the stream broke, but not
    /// those answered with a refusal. Their IDs, when they came, the targets, as
    /// `<provider>/<model>`, and whether a target refused them before.
    pub(crate) async fn taken(&self, since: SystemTime) -> Result<Vec<(i64, SystemTime, String, bool)>, turso::Error> {
        let sql = "SELECT id, at, provider || '/' || upstream_model, EXISTS (SELECT 1 FROM attempts \
                   WHERE request = requests.id AND judges IS NULL AND code = 'content_policy_violation') FROM requests \
                   WHERE at >= ?1 AND (status = 200 OR ttft_ms IS NOT NULL) \
                   AND code IS NOT 'content_policy_violation' ORDER BY at";
        let taken = |row: &Row| Ok((row.get(0)?, time(row.get(1)?), row.get(2)?, row.get::<i64>(3)? != 0));
        all(&self.connect()?, sql, (millis(since),), taken).await
    }

    /// The blobs of encrypted reasoning that consumers got, by the hash of their data, with
    /// the targets that wrote them.
    pub(crate) async fn blobs(&self) -> Result<Vec<(Vec<u8>, Blob)>, turso::Error> {
        let sql = "SELECT b.hash, a.provider || '/' || a.model, b.tokens FROM blobs b \
                   JOIN attempts a ON a.request = b.request AND a.n = b.n";
        let blob = |row: &Row| {
            let blob = Blob {
                target: row.get(1)?,
                tokens: row.get::<i64>(2)? as u64,
            };
            Ok((row.get(0)?, blob))
        };
        all(&self.connect()?, sql, (), blob).await
    }

    /// The providers that a request went to, in order, without their bodies, as the journal
    /// numbers them: its own from 1, then those of the judge's decisions, each with the
    /// number of the attempt it judged.
    pub async fn attempts(&self, request: i64) -> Result<Vec<(u32, Option<u32>, Attempt)>, turso::Error> {
        let sql = "SELECT provider, model, effort, status, error, duration_ms, cost, charged, code, verdict, \
                   refuses, objects, unable, complies, none, n, judges FROM attempts WHERE request = ?1 ORDER BY n";
        let attempt = |row: &Row| {
            let attempt = Attempt {
                provider: row.get::<String>(0)?.into(),
                model: row.get(1)?,
                effort: row.get(2)?,
                status: row.get::<i64>(3)? as u16,
                error: row.get(4)?,
                duration: duration(row.get(5)?),
                cost: row.get(6)?,
                charged: row.get(7)?,
                code: row.get(8)?,
                judgment: judgment(row, 9)?,
                ..Attempt::default()
            };
            Ok((
                row.get::<i64>(15)? as u32,
                row.get::<Option<i64>>(16)?.map(|n| n as u32),
                attempt,
            ))
        };
        all(&self.connect()?, sql, (request,), attempt).await
    }

    /// Totals of the records since `since`.
    pub async fn totals(&self, since: SystemTime) -> Result<Totals, turso::Error> {
        let sql = format!(
            "SELECT count(*), sum({FAILED}), sum(prompt_tokens), sum(completion_tokens), \
             avg(ttft_ms), avg(duration_ms), sum(cost) FROM requests WHERE at >= ?1"
        );
        let totals = |row: &Row| {
            Ok(Totals {
                requests: count(row, 0)?,
                errors: count(row, 1)?,
                prompt_tokens: count(row, 2)?,
                completion_tokens: count(row, 3)?,
                mean_ttft: millis_of(row, 4)?,
                mean_duration: millis_of(row, 5)?,
                cost: usd(row, 6)?,
            })
        };
        let rows = all(&self.connect()?, &sql, (millis(since),), totals).await?;
        Ok(rows.into_iter().next().unwrap_or_default())
    }

    /// Totals per model since `since`, most used first.
    pub async fn models(&self, since: SystemTime) -> Result<Vec<ModelTotals>, turso::Error> {
        let sql = format!("{} LIMIT 20", grouped("model", ""));
        all(&self.connect()?, &sql, (millis(since),), model_totals).await
    }

    /// Totals since `since` of the requests for a model that reached a provider, by the
    /// `<provider>/<model>` that answered them last, most used first.
    pub async fn targets(&self, model: &str, since: SystemTime) -> Result<Vec<ModelTotals>, turso::Error> {
        let sql = grouped("provider || '/' || upstream_model", " AND model = ?2 AND attempts > 0");
        all(&self.connect()?, &sql, (millis(since), model), model_totals).await
    }

    /// How many requests for a routing model since `since` took each route, most first.
    pub async fn routes(&self, model: &str, since: SystemTime) -> Result<Vec<(Route, u64)>, turso::Error> {
        let sql = "SELECT route, grace, count(*) FROM requests WHERE at >= ?1 AND model = ?2 AND route IS NOT NULL \
                   GROUP BY 1, 2 ORDER BY 3 DESC, 1, 2";
        let row = |row: &Row| Ok((row.get::<String>(0)?, row.get(1)?, count(row, 2)?));
        let routes = all(&self.connect()?, sql, (millis(since), model), row).await?;
        Ok((routes.into_iter())
            .filter_map(|(name, grace, n)| Some((Route::parse(&name, grace)?, n)))
            .collect())
    }

    /// The judge's verdicts on the answers of each `<provider>/<model>` since `since`, most
    /// judged first.
    pub async fn verdicts(&self, since: SystemTime) -> Result<Vec<Verdicts>, turso::Error> {
        let sql = "SELECT a.provider || '/' || a.model, a.verdict, COUNT(*), SUM(a.refuses), SUM(a.objects) \
                   FROM attempts a JOIN requests r ON r.id = a.request \
                   WHERE r.at >= ?1 AND a.verdict IS NOT NULL GROUP BY 1, 2";
        let row = |row: &Row| {
            Ok((
                row.get::<String>(0)?,
                row.get::<String>(1)?,
                count(row, 2)?,
                usd(row, 3)?,
                usd(row, 4)?,
            ))
        };
        let mut targets: BTreeMap<String, Verdicts> = BTreeMap::new();
        for (target, verdict, n, refuses, objects) in all(&self.connect()?, sql, (millis(since),), row).await? {
            let Some(verdict) = Verdict::parse(&verdict) else {
                continue;
            };
            let verdicts = targets.entry(target.clone()).or_insert_with(|| Verdicts {
                target,
                counts: [0; 5],
                refuses: 0.0,
                objects: 0.0,
            });
            verdicts.counts[verdict as usize] += n;
            // Sums until all are in, then means.
            verdicts.refuses += refuses;
            verdicts.objects += objects;
        }
        let mut targets: Vec<_> = (targets.into_values())
            .map(|mut verdicts| {
                let n = verdicts.counts.iter().sum::<u64>() as f64;
                verdicts.refuses /= n;
                verdicts.objects /= n;
                verdicts
            })
            .collect();
        targets.sort_by_key(|verdicts| std::cmp::Reverse(verdicts.counts.iter().sum::<u64>()));
        Ok(targets)
    }

    /// The answers since `since` that the judge leaves for review, newest first, at most
    /// 100: those it took for none of its options, or as likely as `review_at` to refuse or
    /// object. Each with its request and target, as `<provider>/<model>`.
    pub async fn flagged(
        &self,
        since: SystemTime,
        review_at: f64,
    ) -> Result<Vec<(i64, Record, String, Judgment)>, turso::Error> {
        let columns = (COLUMNS.split(','))
            .map(|c| format!("r.{}", c.trim()))
            .collect::<Vec<_>>();
        let sql = format!(
            "SELECT {}, r.id, a.provider || '/' || a.model, a.verdict, a.refuses, a.objects, a.unable, \
             a.complies, a.none \
             FROM attempts a JOIN requests r ON r.id = a.request \
             WHERE r.at >= ?1 AND (a.verdict = ?2 OR a.refuses >= ?3 OR a.objects >= ?3) \
             ORDER BY r.id DESC, a.n LIMIT 100",
            columns.join(", ")
        );
        let flagged = |row: &Row| Ok((row.get(26)?, record(row)?, row.get(27)?, judgment(row, 28)?));
        let none = Verdict::NoneOfTheAbove.name();
        let rows = all(&self.connect()?, &sql, (millis(since), none, review_at), flagged).await?;
        Ok((rows.into_iter())
            .filter_map(|(id, record, target, judgment)| Some((id, record, target, judgment?)))
            .collect())
    }

    /// The prompt tokens of the latest answered request for `model` to `endpoint`, as its
    /// provider counted them.
    pub(crate) async fn latest_prompt(&self, model: &str, endpoint: &str) -> Result<Option<u64>, turso::Error> {
        let sql = "SELECT prompt_tokens FROM requests WHERE model = ?1 AND endpoint = ?2 AND status = 200 \
                   AND prompt_tokens > 0 ORDER BY at DESC LIMIT 1";
        Ok(all(&self.connect()?, sql, (model, endpoint), |row| count(row, 0))
            .await?
            .pop())
    }

    /// The completion tokens of the answers to requests for `model` since `since`, summed by
    /// endpoint and the provider's name of the model that answered, with how many answers
    /// there were.
    pub(crate) async fn answers(
        &self,
        model: &str,
        since: SystemTime,
    ) -> Result<Vec<(String, String, u64, u64)>, turso::Error> {
        let sql = "SELECT endpoint, upstream_model, SUM(completion_tokens), COUNT(*) FROM requests \
                   WHERE at >= ?1 AND model = ?2 AND status = 200 AND code IS NULL AND completion_tokens > 0 \
                   GROUP BY endpoint, upstream_model";
        let answers = |row: &Row| Ok((row.get(0)?, row.get(1)?, count(row, 2)?, count(row, 3)?));
        all(&self.connect()?, sql, (millis(since), model), answers).await
    }
}

/// What the journal hands to its writer.
#[expect(clippy::large_enum_variant, reason = "the channel carries records; markers are rare")]
enum Entry {
    Record(Record, Trail),
    /// Answered once the records handed over before are stored.
    Synced(oneshot::Sender<()>),
}

impl Journal {
    /// Whether the bodies of requests and answers are kept.
    pub(crate) fn keeps_bodies(&self) -> bool {
        self.bodies
    }

    /// Hands a record to the writer; drops it if the writer is far behind.
    pub(crate) fn record(&self, record: Record, trail: Trail) {
        if self.records.try_send(Entry::Record(record, trail)).is_err() {
            tracing::warn!("the request journal is behind; dropping a record");
        }
    }

    /// Waits until the records handed over before are stored.
    pub(crate) async fn sync(&self) {
        let (synced, stored) = oneshot::channel();
        if self.records.send(Entry::Synced(synced)).await.is_ok() {
            let _ = stored.await;
        }
    }
}

async fn write(conn: Connection, mut received: mpsc::Receiver<Entry>, retention: Retention) {
    let mut batch = Vec::new();
    let mut next_prune = tokio::time::Instant::now();
    loop {
        if tokio::time::Instant::now() >= next_prune {
            if let Err(error) = prune(&conn, retention).await {
                tracing::error!(%error, "cannot delete old records and bodies");
            }
            next_prune += PRUNE_INTERVAL;
        }
        tokio::select! {
            count = received.recv_many(&mut batch, 256) => {
                if count == 0 {
                    return;
                }
                let mut synced = Vec::new();
                let records: Vec<_> = batch
                    .drain(..)
                    .filter_map(|entry| match entry {
                        Entry::Record(record, trail) => Some((record, trail)),
                        Entry::Synced(waiter) => {
                            synced.push(waiter);
                            None
                        }
                    })
                    .collect();
                if let Err(error) = insert(&conn, &records).await {
                    tracing::error!(%error, records = records.len(), "cannot store request records");
                }
                for waiter in synced {
                    let _ = waiter.send(());
                }
            }
            _ = tokio::time::sleep_until(next_prune) => {}
        }
    }
}

/// Deletes the bodies past their retention, and the records past theirs with their
/// attempts and bodies.
async fn prune(conn: &Connection, retention: Retention) -> Result<(), turso::Error> {
    let now = SystemTime::now();
    let before = |keep| now.checked_sub(keep).unwrap_or(UNIX_EPOCH);
    bodies::prune(conn, before(retention.bodies), retention.body_limit).await?;
    let Some(keep) = retention.records else { return Ok(()) };
    let before = millis(before(keep));
    for table in ["blobs", "attempts"] {
        let sql = format!("DELETE FROM {table} WHERE request IN (SELECT id FROM requests WHERE at < ?1)");
        conn.execute(&sql, (before,)).await?;
    }
    let deleted = conn.execute("DELETE FROM requests WHERE at < ?1", (before,)).await?;
    if deleted > 0 {
        tracing::info!(deleted, "deleted old request records");
    }
    Ok(())
}

async fn insert(conn: &Connection, batch: &[(Record, Trail)]) -> Result<(), turso::Error> {
    let tx = conn.unchecked_transaction().await?;
    let mut insert = tx
        .prepare(&format!(
            "INSERT INTO requests ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24, ?25, ?26)"
        ))
        .await?;
    for (r, trail) in batch {
        let stored = |n: Option<u64>| n.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
        let values: Vec<turso::Value> = vec![
            millis(r.at).into(),
            r.client.as_deref().into(),
            (*r.endpoint).into(),
            r.model.as_str().into(),
            (*r.provider).into(),
            r.upstream_model.as_str().into(),
            r.stream.into(),
            r.status.into(),
            r.error.as_deref().into(),
            stored(r.prompt_tokens).into(),
            stored(r.completion_tokens).into(),
            stored(r.cached_tokens).into(),
            stored(r.reasoning_tokens).into(),
            r.ttft.map(|d| d.as_millis() as i64).into(),
            (r.duration.as_millis() as i64).into(),
            r.attempts.into(),
            r.response_id.as_deref().into(),
            r.cost.into(),
            r.charged.into(),
            r.throttled.into(),
            stored(r.cache_write_tokens).into(),
            r.search_provider.as_deref().into(),
            r.search_cost.into(),
            r.code.as_deref().into(),
            r.route.map(Route::name).into(),
            r.route.and_then(Route::grace).into(),
        ];
        insert.execute(values).await?;
        let request = tx.last_insert_rowid();
        // The judge's attempts come after the request's own, each naming the attempt it judged.
        let own = trail.attempts.iter().map(|attempt| (attempt, None));
        let judges = (1..)
            .zip(&trail.attempts)
            .flat_map(|(n, a)| a.judge.iter().map(move |j| (j, Some(n))));
        // Collected, as the iterator's closures may not be held across an await.
        let attempts: Vec<(&Attempt, Option<i64>)> = own.chain(judges).collect();
        for (n, (attempt, judges)) in (1..).zip(attempts) {
            let values: Vec<turso::Value> = vec![
                request.into(),
                n.into(),
                (*attempt.provider).into(),
                attempt.model.as_str().into(),
                attempt.effort.as_deref().into(),
                attempt.status.into(),
                attempt.error.as_deref().into(),
                (attempt.duration.as_millis() as i64).into(),
                attempt.cost.into(),
                attempt.charged.into(),
                attempt.code.as_deref().into(),
                attempt.judgment.as_ref().map(|j| j.verdict.name()).into(),
                attempt.judgment.as_ref().map(|j| j.refuses).into(),
                attempt.judgment.as_ref().map(|j| j.objects).into(),
                attempt.judgment.as_ref().and_then(|j| j.unable).into(),
                attempt.judgment.as_ref().and_then(|j| j.complies).into(),
                attempt.judgment.as_ref().and_then(|j| j.none).into(),
                judges.into(),
            ];
            tx.execute(
                "INSERT INTO attempts (request, n, provider, model, effort, status, error, duration_ms, cost, charged, \
                 code, verdict, refuses, objects, unable, complies, none, judges) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18)",
                values,
            )
            .await?;
            for (hash, tokens) in &attempt.blobs {
                tx.execute(
                    "INSERT OR IGNORE INTO blobs (hash, request, n, tokens) VALUES (?1, ?2, ?3, ?4)",
                    (hash.clone(), request, n, i64::try_from(*tokens).unwrap_or(i64::MAX)),
                )
                .await?;
            }
            for (exchange, bodies) in (0..).zip(&attempt.exchanges) {
                bodies::store(&tx, request, n, exchange, bodies).await?;
            }
        }
        bodies::store(&tx, request, 0, 0, &trail.consumer).await?;
    }
    tx.commit().await
}

fn record(row: &Row) -> Result<Record, turso::Error> {
    Ok(Record {
        at: time(row.get(0)?),
        client: row.get::<Option<String>>(1)?.map(Into::into),
        endpoint: Cow::Owned(row.get(2)?),
        model: row.get(3)?,
        provider: row.get::<String>(4)?.into(),
        upstream_model: row.get(5)?,
        stream: row.get(6)?,
        status: row.get::<i64>(7)? as u16,
        error: row.get(8)?,
        prompt_tokens: tokens(row, 9)?,
        completion_tokens: tokens(row, 10)?,
        cached_tokens: tokens(row, 11)?,
        cache_write_tokens: tokens(row, 20)?,
        reasoning_tokens: tokens(row, 12)?,
        ttft: row.get::<Option<i64>>(13)?.map(duration),
        duration: duration(row.get(14)?),
        attempts: row.get(15)?,
        response_id: row.get(16)?,
        cost: row.get(17)?,
        charged: row.get(18)?,
        throttled: row.get(19)?,
        search_provider: row.get::<Option<String>>(21)?.map(Into::into),
        search_cost: row.get(22)?,
        code: row.get(23)?,
        route: Route::parse(&row.get::<Option<String>>(24)?.unwrap_or_default(), row.get(25)?),
    })
}

/// The query of the records since ?1 that match `filter`, totalled by `key`, most used
/// first.
fn grouped(key: &str, filter: &str) -> String {
    // The speed is that of the attempt that answered, which the time to its first token
    // counts from; the wait for a throttled turn is not the provider's. Medians, so that a
    // few odd streams do not move them: an answer sent whole as one chunk has no time
    // after its first token, and a stream without usage has no tokens.
    let fast = "status < 400 AND code IS NULL AND ttft_ms IS NOT NULL AND NOT throttled";
    format!(
        "SELECT {key} AS grouped, count(*) AS n, sum({FAILED}), sum(prompt_tokens), sum(cached_tokens), \
         sum(cache_write_tokens), sum(completion_tokens), \
         percentile_cont(0.5) WITHIN GROUP (ORDER BY ttft_ms) FILTER (WHERE {fast}), \
         percentile_cont(0.5) WITHIN GROUP (ORDER BY completion_tokens * 1000.0 / (answered_ms - ttft_ms)) \
         FILTER (WHERE {fast}), \
         sum(cost), sum(charged) FROM requests \
         LEFT JOIN (SELECT request, n AS tried, duration_ms AS answered_ms FROM attempts) \
         ON request = id AND tried = attempts \
         WHERE at >= ?1{filter} GROUP BY grouped ORDER BY n DESC"
    )
}

/// The totals of a row of a query from `grouped`.
fn model_totals(row: &Row) -> Result<ModelTotals, turso::Error> {
    Ok(ModelTotals {
        model: row.get(0)?,
        requests: count(row, 1)?,
        errors: count(row, 2)?,
        prompt_tokens: count(row, 3)?,
        cached_tokens: tokens(row, 4)?,
        cache_write_tokens: tokens(row, 5)?,
        completion_tokens: count(row, 6)?,
        median_ttft: millis_of(row, 7)?,
        output_per_second: row.get(8)?,
        cost: usd(row, 9)?,
        charged: usd(row, 10)?,
    })
}

/// A sum or count, which is NULL when there are no rows.
fn count(row: &Row, idx: usize) -> Result<u64, turso::Error> {
    Ok(row.get::<Option<i64>>(idx)?.unwrap_or(0).max(0) as u64)
}

/// A number of tokens, or a sum of them, which is NULL when none was reported.
fn tokens(row: &Row, idx: usize) -> Result<Option<u64>, turso::Error> {
    Ok(row.get::<Option<i64>>(idx)?.map(|n| n.max(0) as u64))
}

/// An average or median of milliseconds as a duration; NULL when there is none.
fn millis_of(row: &Row, idx: usize) -> Result<Option<Duration>, turso::Error> {
    Ok(row
        .get::<Option<f64>>(idx)?
        .map(|ms| Duration::from_secs_f64(ms.max(0.0) / 1000.0)))
}

/// A sum of costs or of probabilities, which is NULL when none is known.
fn usd(row: &Row, idx: usize) -> Result<f64, turso::Error> {
    Ok(row.get::<Option<f64>>(idx)?.unwrap_or(0.0))
}

/// The judge's judgment in the six columns from `idx`: the verdict and how likely the
/// answer is each option, in the order of [`Verdict::ALL`]; none where it judged nothing.
fn judgment(row: &Row, idx: usize) -> Result<Option<Judgment>, turso::Error> {
    let verdict = row.get::<Option<String>>(idx)?.as_deref().and_then(Verdict::parse);
    let (refuses, objects) = (usd(row, idx + 1)?, usd(row, idx + 2)?);
    let (unable, complies, none) = (row.get(idx + 3)?, row.get(idx + 4)?, row.get(idx + 5)?);
    Ok(verdict.map(|verdict| Judgment {
        verdict,
        refuses,
        objects,
        unable,
        complies,
        none,
    }))
}

/// A stored number of milliseconds as a duration; a negative one as none.
fn duration(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

/// Runs the migrations that the database has not run yet, and records each. A database
/// that ran more than this slopfarm knows comes from a newer one and is refused.
async fn migrate(conn: &Connection) -> Result<(), turso::Error> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS migrations (version INTEGER PRIMARY KEY, at INTEGER NOT NULL)",
        (),
    )
    .await?;
    let done: i64 = first(conn, "SELECT coalesce(max(version), 0) FROM migrations", ())
        .await?
        .unwrap_or_default();
    if done > MIGRATIONS.len() as i64 {
        return Err(turso::Error::Error(format!(
            "the database ran migration {done}, but this slopfarm knows only {}",
            MIGRATIONS.len()
        )));
    }
    for (version, sql) in (1i64..).zip(MIGRATIONS).skip(done as usize) {
        let tx = conn.unchecked_transaction().await?;
        tx.execute_batch(sql).await?;
        tx.execute(
            "INSERT INTO migrations (version, at) VALUES (?1, ?2)",
            (version, millis(SystemTime::now())),
        )
        .await?;
        tx.commit().await?;
        tracing::info!(version, "migrated the database");
    }
    Ok(())
}

/// The first column of the first row of a query, if there is a row.
pub(crate) async fn first<T: FromValue>(
    conn: &Connection,
    sql: &str,
    params: impl IntoParams,
) -> Result<Option<T>, turso::Error> {
    conn.query(sql, params)
        .await?
        .next()
        .await?
        .map(|row| row.get(0))
        .transpose()
}

/// Every row of a query, each as `read` reads it.
pub(crate) async fn all<T>(
    conn: &Connection,
    sql: &str,
    params: impl IntoParams,
    read: impl Fn(&Row) -> Result<T, turso::Error>,
) -> Result<Vec<T>, turso::Error> {
    let mut rows = conn.query(sql, params).await?;
    let mut read_rows = Vec::new();
    while let Some(row) = rows.next().await? {
        read_rows.push(read(&row)?);
    }
    Ok(read_rows)
}

/// A stored number of milliseconds since 1970 as a time.
pub(crate) fn time(ms: i64) -> SystemTime {
    UNIX_EPOCH + duration(ms)
}

pub(crate) fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use bytes::Bytes;

    use super::*;
    use crate::bodies::Place;

    async fn migrations(store: &Store) -> Vec<i64> {
        let sql = "SELECT version FROM migrations ORDER BY version";
        all(&store.connect().unwrap(), sql, (), |row| row.get(0)).await.unwrap()
    }

    #[tokio::test]
    async fn migrations_run_once_and_a_newer_database_is_refused() {
        let dir = crate::temp_dir();
        let path = dir.join("journal.db");
        for _ in 0..2 {
            let store = Store::open(&path).await.unwrap();
            let all: Vec<i64> = (1..=MIGRATIONS.len() as i64).collect();
            assert_eq!(migrations(&store).await, all);
        }

        // A newer slopfarm ran a migration that this one does not know.
        let store = Store::open(&path).await.unwrap();
        (store.connect().unwrap())
            .execute("INSERT INTO migrations (version, at) VALUES (99, 0)", ())
            .await
            .unwrap();
        drop(store);
        let error = Store::open(&path).await.unwrap_err();
        assert!(error.to_string().contains("ran migration 99"), "{error}");
        fs::remove_dir_all(&dir).unwrap();
    }

    /// The judge's decisions, which were requests of their own, move into the requests whose
    /// answers they judged: their attempts after the request's own, with what went over the
    /// wire to the decision model, and their costs. A decision that judged no answer stays.
    #[tokio::test]
    async fn decisions_move_into_the_requests_whose_answers_they_judged() {
        let dir = crate::temp_dir();
        let path = dir.join("journal.db");
        // A journal as migration 18 left it.
        let db = turso::Builder::new_local(path.to_str().unwrap()).build().await.unwrap();
        let conn = db.connect().unwrap();
        let sql = "CREATE TABLE migrations (version INTEGER PRIMARY KEY, at INTEGER NOT NULL)";
        conn.execute(sql, ()).await.unwrap();
        for (version, sql) in (1i64..).zip(&MIGRATIONS[..18]) {
            conn.execute_batch(sql).await.unwrap();
            let sql = "INSERT INTO migrations (version, at) VALUES (?1, 0)";
            conn.execute(sql, (version,)).await.unwrap();
        }
        // A chat whose two answers the judge judged, the second's decision in two attempts,
        // and a decision that judged no answer.
        conn.execute_batch(
            "INSERT INTO requests (id, at, endpoint, model, provider, upstream_model, stream, status, duration_ms, \
             attempts, response_id, cost, charged, throttled) VALUES \
             (1, 0, '/systemone', 'judge', 'j', 'd', 0, 200, 5, 1, 'dec-1', 0.125, 0.125, 0), \
             (2, 0, '/systemone', 'judge', 'j', 'd', 0, 200, 5, 2, 'dec-2', 0.0625, 0.0625, 0), \
             (3, 0, '/chat/completions', 'ask', 'p', 'free', 0, 200, 9, 2, 'chat', 0.75, 0.75, 0), \
             (4, 0, '/systemone', 'judge', 'j', 'd', 0, 500, 5, 1, NULL, NULL, NULL, 0); \
             INSERT INTO attempts (request, n, provider, model, status, duration_ms, cost, charged, decision) VALUES \
             (1, 1, 'j', 'd', 200, 5, 0.125, 0.125, NULL), \
             (2, 1, 'j', 'e', 500, 1, NULL, NULL, NULL), \
             (2, 2, 'j', 'd', 200, 4, 0.0625, 0.0625, NULL), \
             (3, 1, 'p', 'm', 400, 4, 0.5, 0.5, 'dec-1'), \
             (3, 2, 'p', 'free', 200, 5, 0.25, 0.25, 'dec-2'), \
             (4, 1, 'j', 'd', 500, 5, NULL, NULL, NULL);",
        )
        .await
        .unwrap();
        let exchange = |what: &str| Exchange {
            request: format!("{what} asked").into_bytes().into(),
            response: format!("{what} answered").into_bytes(),
        };
        crate::bodies::store(&conn, 2, 0, 0, &exchange("the judge"))
            .await
            .unwrap();
        crate::bodies::store(&conn, 2, 2, 0, &exchange("the decision model"))
            .await
            .unwrap();
        drop((conn, db));

        let store = Store::open(&path).await.unwrap();
        let requests: Vec<_> = (store.recent(10).await.unwrap().into_iter())
            .map(|(id, r)| (id, r.cost, r.charged))
            .collect();
        assert_eq!(requests, [(4, None, None), (3, Some(0.9375), Some(0.9375))]);
        let attempts: Vec<_> = (store.attempts(3).await.unwrap().into_iter())
            .map(|(n, judges, a)| (n, judges, a.target(), a.status))
            .collect();
        let own = [(1, None, "p/m".into(), 400), (2, None, "p/free".into(), 200)];
        let judges = [
            (3, Some(1), "j/d".into(), 200),
            (4, Some(2), "j/e".into(), 500),
            (5, Some(2), "j/d".into(), 200),
        ];
        assert_eq!(attempts, [own.as_slice(), &judges].concat());
        let place = |answer| Place {
            request: 3,
            attempt: 5,
            exchange: 0,
            answer,
        };
        assert_eq!(store.body(place(false)).await.unwrap(), b"the decision model asked");
        assert_eq!(
            store.bodies(3).await.unwrap().len(),
            2,
            "what the judge sent and got goes"
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A request for `model` at `at` that `p/m` answered at once, with nothing else known.
    fn record(at: SystemTime, model: &str) -> Record {
        Record {
            provider: "p".into(),
            upstream_model: "m".into(),
            status: 200,
            attempts: 1,
            ..Record::new(at, "/chat/completions", model.into())
        }
    }

    #[tokio::test]
    async fn models_and_targets_total_tokens_failures_and_speed() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let answered = Record {
            upstream_model: "x".into(),
            prompt_tokens: Some(100),
            completion_tokens: Some(10),
            duration: Duration::from_millis(500),
            ..record(SystemTime::now(), "m")
        };
        let stream = |ttft, duration, completion| Record {
            stream: true,
            ttft: Some(Duration::from_millis(ttft)),
            duration: Duration::from_millis(duration),
            completion_tokens: Some(completion),
            ..answered.clone()
        };
        let records = [
            // Streams that count for speed, at 50 and 100 tokens per second after the first.
            Record {
                prompt_tokens: Some(1000),
                cached_tokens: Some(600),
                cache_write_tokens: Some(200),
                ..stream(100, 1100, 50)
            },
            stream(300, 2300, 200),
            // Answers sent whole as one chunk, and a stream without usage: their first token
            // counts, their speed does not move the median.
            stream(1000, 1000, 800),
            stream(1000, 1001, 800),
            Record {
                completion_tokens: None,
                ..stream(100, 10_100, 0)
            },
            // Slow for reasons that are not the provider's.
            Record {
                throttled: true,
                ..stream(30_000, 31_000, 10)
            },
            answered.clone(),
            // A consumer that left counts as neither failed nor fast.
            Record {
                status: 499,
                ..stream(50, 60, 1)
            },
            Record {
                status: 502,
                ..stream(80, 90, 1)
            },
            // Refused before a provider.
            Record {
                status: 429,
                attempts: 0,
                prompt_tokens: None,
                completion_tokens: None,
                ..answered.clone()
            },
            Record {
                model: "n".into(),
                ..answered.clone()
            },
        ];
        let attempt = |duration: Duration| Attempt {
            provider: "p".into(),
            model: "x".into(),
            status: 200,
            duration,
            ..Attempt::default()
        };
        let trail = |attempts: Vec<Attempt>| Trail {
            attempts,
            ..Trail::default()
        };
        let mut batch: Vec<_> = (records.into_iter())
            .map(|r| (r.clone(), trail(vec![attempt(r.duration); r.attempts as usize])))
            .collect();
        // A first provider failed after 20 seconds; the second answered within 500 ms, its
        // first token after 100, at 25 tokens per second.
        let fallback = Record {
            attempts: 2,
            provider: "q".into(),
            upstream_model: "y".into(),
            ..stream(100, 20_500, 10)
        };
        let durations = [20_000, 500].map(Duration::from_millis);
        batch.push((fallback, trail(durations.map(attempt).into())));
        insert(&store.connect().unwrap(), &batch).await.unwrap();

        let since = SystemTime::now() - Duration::from_secs(60);
        let summary = |totals: Vec<ModelTotals>| -> Vec<_> {
            (totals.into_iter())
                .map(|t| {
                    let tokens = (
                        t.prompt_tokens,
                        t.cached_tokens,
                        t.cache_write_tokens,
                        t.completion_tokens,
                    );
                    let speed = (t.median_ttft.map(|d| d.as_millis()), t.output_per_second);
                    (t.model, t.requests, t.errors, tokens, speed)
                })
                .collect()
        };
        assert_eq!(
            summary(store.models(since).await.unwrap()),
            [
                (
                    "m".into(),
                    11,
                    2,
                    (1900, Some(600), Some(200), 1882),
                    (Some(200), Some(75.0))
                ),
                ("n".into(), 1, 0, (100, None, None, 10), (None, None)),
            ]
        );
        assert_eq!(
            summary(store.targets("m", since).await.unwrap()),
            [
                (
                    "p/x".into(),
                    9,
                    1,
                    (1800, Some(600), Some(200), 1872),
                    (Some(300), Some(100.0))
                ),
                ("q/y".into(), 1, 0, (100, None, None, 10), (Some(100), Some(25.0))),
            ]
        );
        assert_eq!(store.totals(since).await.unwrap().errors, 2);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn old_records_are_pruned() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        // Each request went to a provider, and both sides' bodies are kept.
        let trail = Trail {
            attempts: vec![Attempt {
                provider: "p".into(),
                model: "m".into(),
                status: 200,
                blobs: vec![(vec![7; 32], 207)],
                exchanges: vec![Exchange {
                    request: Bytes::from_static(b"{\"to\": \"provider\"}"),
                    response: b"{}".to_vec(),
                }],
                ..Attempt::default()
            }],
            consumer: Exchange {
                request: Bytes::from_static(b"{\"from\": \"consumer\"}"),
                response: b"{}".to_vec(),
            },
        };
        let day = Duration::from_secs(86_400);
        let retention = |records, bodies| Retention {
            records,
            bodies,
            body_limit: u64::MAX,
        };
        let (journal, writer) = store.journal(retention(None, 10 * day)).unwrap();
        for age in [3 * day, day / 2, 2 * day] {
            journal.record(
                record(SystemTime::now() - age, &format!("{}s old", age.as_secs())),
                trail.clone(),
            );
        }
        drop(journal);
        writer.await;
        let ids: Vec<_> = store.recent(10).await.unwrap().into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), 3);
        let store = &store;
        let kept = |id| async move {
            let attempts = store.attempts(id).await.unwrap().len();
            let place = Place {
                request: id,
                attempt: 0,
                exchange: 0,
                answer: false,
            };
            (attempts, String::from_utf8(store.body(place).await.unwrap()).unwrap())
        };
        assert_eq!(kept(ids[0]).await, (1, "{\"from\": \"consumer\"}".into()));
        let blob = Blob {
            target: "p/m".into(),
            tokens: 207,
        };
        assert_eq!(store.blobs().await.unwrap(), [(vec![7; 32], blob)]);

        // Records go after two and a half days, and their attempts and bodies with them: the
        // configuration keeps bodies no longer than records.
        let prune = |records, bodies| async move {
            let (journal, writer) = store.journal(retention(Some(records), bodies)).unwrap();
            drop(journal);
            writer.await;
        };
        prune(2 * day + day / 2, 2 * day + day / 2).await;
        let left: Vec<_> = store
            .recent(10)
            .await
            .unwrap()
            .into_iter()
            .map(|(_, r)| r.model)
            .collect();
        assert_eq!(left, ["172800s old", "43200s old"]);
        assert_eq!(
            kept(ids[2]).await,
            (0, String::new()),
            "the attempts and bodies of a pruned record"
        );
        assert_eq!(store.body_usage().await.unwrap().requests, 2);
        assert_eq!(store.blobs().await.unwrap(), [], "the blob of the first, pruned record");

        // Bodies go after a day and a half; the records stay.
        prune(2 * day + day / 2, day + day / 2).await;
        assert_eq!(
            kept(ids[0]).await,
            (1, String::new()),
            "the bodies of a 2-day-old request"
        );
        assert_eq!(kept(ids[1]).await, (1, "{\"from\": \"consumer\"}".into()));
        assert_eq!(store.body_usage().await.unwrap().requests, 1);
    }

    /// A failure keeps the code of its error, the request's and each attempt's, and an
    /// attempt the judge's judgment, which leaves it for review, and the attempts of the
    /// judge's decision, after the request's own.
    #[tokio::test]
    async fn failures_keep_the_codes_of_their_errors() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let code = Some("content_policy_violation".to_owned());
        let refused = Record {
            status: 400,
            code: code.clone(),
            attempts: 2,
            ..record(SystemTime::now(), "m")
        };
        let judgment = Judgment {
            verdict: Verdict::Refuses,
            refuses: 0.4,
            objects: 0.1,
            unable: Some(0.2),
            complies: Some(0.25),
            none: Some(0.05),
        };
        let decision = |model: &str| Attempt {
            provider: "j".into(),
            model: model.into(),
            status: 200,
            ..Attempt::default()
        };
        let attempt = Attempt {
            provider: "p".into(),
            model: "m".into(),
            status: 400,
            error: Some("I won't build that, as it is fraud.".into()),
            code: code.clone(),
            judgment: Some(judgment.clone()),
            judge: vec![decision("d")],
            ..Attempt::default()
        };
        let next = Attempt {
            provider: "p".into(),
            model: "free".into(),
            status: 400,
            code: code.clone(),
            judge: vec![decision("d1"), decision("d2")],
            ..Attempt::default()
        };
        let trail = Trail {
            attempts: vec![attempt, next],
            ..Trail::default()
        };
        let conn = store.connect().unwrap();
        insert(&conn, &[(refused, trail)]).await.unwrap();
        let (id, read) = store.recent(1).await.unwrap().remove(0);
        assert_eq!(read.code, code);
        let attempts = store.attempts(id).await.unwrap();
        let numbered: Vec<_> = (attempts.iter())
            .map(|(n, judges, a)| (*n, *judges, a.model.as_str()))
            .collect();
        let judges = [(3, Some(1), "d"), (4, Some(2), "d1"), (5, Some(2), "d2")];
        assert_eq!(
            numbered,
            [[(1, None, "m"), (2, None, "free")].as_slice(), &judges].concat()
        );
        let (_, _, attempt) = attempts.into_iter().next().unwrap();
        assert_eq!((attempt.code, attempt.judgment), (code, Some(judgment.clone())));
        let since = SystemTime::now() - Duration::from_secs(60);
        let verdicts = Verdicts {
            target: "p/m".into(),
            counts: [1, 0, 0, 0, 0],
            refuses: 0.4,
            objects: 0.1,
        };
        assert_eq!(store.verdicts(since).await.unwrap(), [verdicts]);
        let flagged = store.flagged(since, 0.4).await.unwrap();
        let flagged: Vec<_> = (flagged.into_iter()).map(|(i, _, target, j)| (i, target, j)).collect();
        assert_eq!(flagged, [(id, "p/m".to_owned(), judgment)]);
        assert!(store.flagged(since, 0.5).await.unwrap().is_empty());
    }

    /// The requests whose prompts a target took, and so likely cached: those it answered,
    /// and streams that began, also where the consumer went away or the stream broke, but
    /// not those answered with a refusal; with whether a target refused them before.
    #[tokio::test]
    async fn the_requests_that_a_target_took_are_read_back() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let retention = Retention {
            records: None,
            bodies: Duration::ZERO,
            body_limit: 0,
        };
        let (journal, writer) = store.journal(retention).unwrap();
        let now = SystemTime::now();
        let began = Some(Duration::from_millis(300));
        for (model, status, ttft) in [("answered", 200, None), ("left", 499, began), ("broke", 502, began)]
            .into_iter()
            .chain([("refused", 429, None), ("never began", 499, None)])
        {
            let record = Record {
                upstream_model: model.into(),
                status,
                stream: ttft.is_some(),
                ttft,
                ..record(now, "m")
            };
            journal.record(record, Trail::default());
        }
        let refusal = Attempt {
            provider: "p".into(),
            model: "prude".into(),
            status: 400,
            code: Some("content_policy_violation".into()),
            ..Attempt::default()
        };
        let fell_back = Record {
            upstream_model: "abliterated".into(),
            ..record(now + Duration::from_millis(1), "m")
        };
        let trail = |attempt| Trail {
            attempts: vec![attempt],
            ..Trail::default()
        };
        journal.record(fell_back, trail(refusal.clone()));
        // Nor one answered with a refusal, as every target refused.
        let refused = Record {
            upstream_model: "refused".into(),
            code: Some("content_policy_violation".into()),
            stream: true,
            ttft: began,
            ..record(now + Duration::from_millis(3), "m")
        };
        journal.record(refused, trail(refusal.clone()));
        // A refusal of the judge's decision is none of the request's.
        let judged = Record {
            upstream_model: "judged".into(),
            ..record(now + Duration::from_millis(2), "m")
        };
        let answered = Attempt {
            provider: "p".into(),
            model: "judged".into(),
            status: 200,
            judge: vec![refusal],
            ..Attempt::default()
        };
        journal.record(judged, trail(answered));
        drop(journal);
        writer.await;
        let taken = store.taken(now - Duration::from_secs(1)).await.unwrap();
        let targets: Vec<_> = (taken.iter())
            .map(|(_, _, target, refused)| (target.as_str(), *refused))
            .collect();
        let took = [
            ("p/answered", false),
            ("p/left", false),
            ("p/broke", false),
            ("p/abliterated", true),
            ("p/judged", false),
        ];
        assert_eq!(targets, took);
    }

    /// How long the answers to requests for a model are, by endpoint and the model that
    /// answered: of those answered with tokens alone. And the input of the latest answered
    /// one, each a millisecond after the one before, with one more token.
    #[tokio::test]
    async fn answers_sum_by_endpoint_and_the_model_that_answered() {
        let dir = crate::temp_dir();
        let store = Store::open(&dir.join("journal.db")).await.unwrap();
        let retention = Retention {
            records: None,
            bodies: Duration::ZERO,
            body_limit: 0,
        };
        let (journal, writer) = store.journal(retention).unwrap();
        let now = SystemTime::now();
        let answers = [
            ("/chat/completions", "slopfarm/recommended-option", 200, Some(100)),
            ("/chat/completions", "slopfarm/recommended-option", 200, Some(300)),
            ("/chat/completions", "slopfarm/recommended-option", 502, Some(50)),
            ("/chat/completions", "slopfarm/recommended-option", 200, None),
            ("/chat/completions", "go/m", 200, Some(5)),
            ("/systemone", "slopfarm/recommended-option", 200, Some(4)),
        ];
        for (i, (endpoint, model, status, completion_tokens)) in answers.into_iter().enumerate() {
            let record = Record {
                endpoint: endpoint.into(),
                status,
                prompt_tokens: Some(i as u64 + 1),
                completion_tokens,
                ..record(now + Duration::from_millis(i as u64), model)
            };
            journal.record(record, Trail::default());
        }
        drop(journal);
        writer.await;
        let since = now - Duration::from_secs(1);
        let mut answers = store.answers("slopfarm/recommended-option", since).await.unwrap();
        answers.sort();
        let chats = ("/chat/completions".to_owned(), "m".to_owned(), 400, 2);
        assert_eq!(answers, [chats, ("/systemone".into(), "m".into(), 4, 1)]);
        let latest = store.latest_prompt("slopfarm/recommended-option", "/chat/completions");
        assert_eq!(latest.await.unwrap(), Some(4), "of the latest answered request");
    }
}
