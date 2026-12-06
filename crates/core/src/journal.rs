//! The database, in turso: one record per request with the providers it went to and,
//! for a while, its bodies; the secrets hidden from providers, settings, the benchmarks
//! of models and the providers' model lists. Its schema grows by the migrations in
//! `migrations/`, which run when it opens.
//!
//! Requests hand their records to a channel and never wait for the database; a
//! writer task stores them in batches.

use std::borrow::Cow;
use std::fs;
use std::future::Future;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use slopfarm_upstream::Exchange;
use tokio::sync::{mpsc, oneshot};
use turso::params::IntoParams;
use turso::{Connection, Database, Row};

use crate::bodies;
use crate::secret::random_hex;

/// The schema as migrations, in order. A database runs those it has not run yet when it
/// opens, each in a transaction. A released migration never changes; a change to the
/// schema is a new one.
const MIGRATIONS: [&str; 4] = [
    include_str!("migrations/1_tables.sql"),
    include_str!("migrations/2_charged.sql"),
    include_str!("migrations/3_model_lists.sql"),
    include_str!("migrations/4_attempts_and_bodies.sql"),
];

const COLUMNS: &str = "at, client, endpoint, model, provider, upstream_model, stream, status, error, \
    prompt_tokens, completion_tokens, cached_tokens, reasoning_tokens, ttft_ms, duration_ms, attempts, response_id, cost, charged, throttled";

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
    /// provider failed in the middle of a stream.
    pub status: u16,
    pub error: Option<String>,
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cached_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    /// Time to the first chunk of a stream.
    pub ttft: Option<Duration>,
    pub duration: Duration,
    /// How many providers were tried; more than one if fallbacks were needed.
    pub attempts: u32,
    /// The ID that the provider gave the completion.
    pub response_id: Option<String>,
    /// What the request cost in USD, as the provider reported it or by its price, times
    /// the provider's cost multiplier. It counts against the budgets of the
    /// `<provider>/<model>` that answered.
    pub cost: Option<f64>,
    /// What it counts against the budgets of the model as requested: its cost, except for
    /// the routing model, which charges the list price of the model that answered.
    pub charged: Option<f64>,
    /// Whether it was answered at a throttled pace, past its budget.
    pub throttled: bool,
}

/// A provider that a request went to.
#[derive(Debug, Clone, PartialEq)]
pub struct Attempt {
    pub provider: Arc<str>,
    /// The model as the provider knows it.
    pub model: String,
    /// The effort that the routing model sent, if it picked the target.
    pub effort: Option<String>,
    /// As for the record: the HTTP status of the answer, and the error.
    pub status: u16,
    pub error: Option<String>,
    pub duration: Duration,
    /// What went over the wire, if bodies are kept.
    pub exchanges: Vec<Exchange>,
}

/// What the journal keeps of a request beyond its record.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Trail {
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
    /// The requests that failed.
    pub errors: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// In USD, of the requests whose cost is known.
    pub cost: f64,
    /// What the requests counted against the budgets of the models as requested, in USD.
    pub charged: f64,
}

/// The database: the records of requests, the hidden secrets, settings and benchmarks.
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
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            fs::DirBuilder::new()
                .recursive(true)
                .mode(0o700)
                .create(dir)
                .map_err(failed)?;
        }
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

    /// The key that placeholders of hidden secrets derive from, made on first use.
    pub(crate) async fn hiding_key(&self) -> Result<String, turso::Error> {
        let conn = self.connect()?;
        let existing = (first(&conn, "SELECT value FROM settings WHERE name = 'hiding_key'", ()).await?)
            .map(|row| row.get::<String>(0))
            .transpose()?;
        if let Some(key) = existing {
            return Ok(key);
        }
        let key = random_hex(32).map_err(|e| turso::Error::Error(format!("no randomness for a key: {e}")))?;
        conn.execute(
            "INSERT INTO settings (name, value) VALUES ('hiding_key', ?1)",
            (key.as_str(),),
        )
        .await?;
        Ok(key)
    }

    /// What the requests that finished since `since` cost: the model requested, the
    /// `<provider>/<model>` that answered, when they finished, what they were charged for
    /// the model and what they cost.
    pub(crate) async fn costs(
        &self,
        since: SystemTime,
    ) -> Result<Vec<(String, String, SystemTime, Option<f64>, Option<f64>)>, turso::Error> {
        let conn = self.connect()?;
        // A request finishes after it starts; none takes longer than a day.
        let mut rows = conn
            .query(
                "SELECT model, provider || '/' || upstream_model, at + duration_ms, charged, cost FROM requests \
                 WHERE at >= ?1 - 86400000 AND at + duration_ms >= ?1 AND (charged IS NOT NULL OR cost IS NOT NULL)",
                (millis(since),),
            )
            .await?;
        let mut costs = Vec::new();
        while let Some(row) = rows.next().await? {
            let finished = time(row.get(2)?);
            costs.push((row.get(0)?, row.get(1)?, finished, row.get(3)?, row.get(4)?));
        }
        Ok(costs)
    }

    /// How many secrets of each kind were hidden, most first.
    pub async fn hidden_secrets(&self) -> Result<Vec<(String, u64)>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT kind, count(*) AS n FROM secrets GROUP BY kind ORDER BY n DESC, kind",
                (),
            )
            .await?;
        let mut kinds = Vec::new();
        while let Some(row) = rows.next().await? {
            kinds.push((row.get(0)?, count(&row, 1)?));
        }
        Ok(kinds)
    }

    /// Every placeholder made so far, with its secret.
    pub(crate) async fn placeholders(&self) -> Result<Vec<(String, String)>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn.query("SELECT placeholder, secret FROM secrets", ()).await?;
        let mut placeholders = Vec::new();
        while let Some(row) = rows.next().await? {
            placeholders.push((row.get(0)?, row.get(1)?));
        }
        Ok(placeholders)
    }

    /// Remembers a placeholder and the secret it hides.
    pub(crate) async fn remember(&self, kind: &str, placeholder: &str, secret: &str) -> Result<(), turso::Error> {
        self.connect()?
            .execute(
                "INSERT OR IGNORE INTO secrets (placeholder, secret, kind, at) VALUES (?1, ?2, ?3, ?4)",
                (placeholder, secret, kind, millis(SystemTime::now())),
            )
            .await?;
        Ok(())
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

    /// The record of the completion with the given provider ID.
    pub async fn find(&self, response_id: &str) -> Result<Option<Record>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                format!("SELECT {COLUMNS} FROM requests WHERE response_id = ?1 LIMIT 1"),
                (response_id,),
            )
            .await?;
        rows.next().await?.as_ref().map(record).transpose()
    }

    /// The latest records with their IDs, newest first.
    pub async fn recent(&self, limit: u32) -> Result<Vec<(i64, Record)>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                format!("SELECT {COLUMNS}, id FROM requests ORDER BY id DESC LIMIT ?1"),
                (limit,),
            )
            .await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push((row.get(20)?, record(&row)?));
        }
        Ok(records)
    }

    /// The providers that a request went to, in order, without their bodies.
    pub async fn attempts(&self, request: i64) -> Result<Vec<Attempt>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT provider, model, effort, status, error, duration_ms FROM attempts WHERE request = ?1 ORDER BY n",
                (request,),
            )
            .await?;
        let mut attempts = Vec::new();
        while let Some(row) = rows.next().await? {
            attempts.push(Attempt {
                provider: row.get::<String>(0)?.into(),
                model: row.get(1)?,
                effort: row.get(2)?,
                status: row.get::<i64>(3)? as u16,
                error: row.get(4)?,
                duration: duration(row.get(5)?),
                exchanges: Vec::new(),
            });
        }
        Ok(attempts)
    }

    /// Totals of the records since `since`.
    pub async fn totals(&self, since: SystemTime) -> Result<Totals, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT count(*), sum(status >= 400), sum(prompt_tokens), sum(completion_tokens), \
                 avg(ttft_ms), avg(duration_ms), sum(cost) FROM requests WHERE at >= ?1",
                (millis(since),),
            )
            .await?;
        let Some(row) = rows.next().await? else {
            return Ok(Totals::default());
        };
        let mean = |idx| {
            row.get::<Option<f64>>(idx)
                .map(|ms| ms.map(|ms| Duration::from_secs_f64(ms / 1000.0)))
        };
        Ok(Totals {
            requests: count(&row, 0)?,
            errors: count(&row, 1)?,
            prompt_tokens: count(&row, 2)?,
            completion_tokens: count(&row, 3)?,
            mean_ttft: mean(4)?,
            mean_duration: mean(5)?,
            cost: usd(&row, 6)?,
        })
    }

    /// Totals per model since `since`, most used first.
    pub async fn models(&self, since: SystemTime) -> Result<Vec<ModelTotals>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT model, count(*) AS n, sum(status >= 400), sum(prompt_tokens), sum(completion_tokens), \
                 sum(cost), sum(charged) FROM requests WHERE at >= ?1 GROUP BY model ORDER BY n DESC LIMIT 20",
                (millis(since),),
            )
            .await?;
        model_totals(&mut rows).await
    }

    /// Totals since `since` of the requests for a model, by the `<provider>/<model>` that
    /// answered them last, most used first.
    pub async fn targets(&self, model: &str, since: SystemTime) -> Result<Vec<ModelTotals>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT provider || '/' || upstream_model AS target, count(*) AS n, sum(status >= 400), \
                 sum(prompt_tokens), sum(completion_tokens), sum(cost), sum(charged) FROM requests \
                 WHERE at >= ?1 AND model = ?2 GROUP BY target ORDER BY n DESC",
                (millis(since), model),
            )
            .await?;
        model_totals(&mut rows).await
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
    pub fn keeps_bodies(&self) -> bool {
        self.bodies
    }

    /// Hands a record to the writer; drops it if the writer is far behind.
    pub fn record(&self, record: Record, trail: Trail) {
        if self.records.try_send(Entry::Record(record, trail)).is_err() {
            tracing::warn!("the request journal is behind; dropping a record");
        }
    }

    /// Waits until the records handed over before are stored.
    pub async fn sync(&self) {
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
    let bodies = (retention.records).map_or(retention.bodies, |records| records.min(retention.bodies));
    bodies::prune(conn, before(bodies), retention.body_limit).await?;
    let Some(keep) = retention.records else { return Ok(()) };
    let before = millis(before(keep));
    conn.execute(
        "DELETE FROM attempts WHERE request IN (SELECT id FROM requests WHERE at < ?1)",
        (before,),
    )
    .await?;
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
            "INSERT INTO requests ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)"
        ))
        .await?;
    for (r, trail) in batch {
        let tokens = |n: Option<u64>| n.map(|n| i64::try_from(n).unwrap_or(i64::MAX));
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
            tokens(r.prompt_tokens).into(),
            tokens(r.completion_tokens).into(),
            tokens(r.cached_tokens).into(),
            tokens(r.reasoning_tokens).into(),
            r.ttft.map(|d| d.as_millis() as i64).into(),
            (r.duration.as_millis() as i64).into(),
            r.attempts.into(),
            r.response_id.as_deref().into(),
            r.cost.into(),
            r.charged.into(),
            r.throttled.into(),
        ];
        insert.execute(values).await?;
        let request = tx.last_insert_rowid();
        for (n, attempt) in (1..).zip(&trail.attempts) {
            let values: Vec<turso::Value> = vec![
                request.into(),
                n.into(),
                (*attempt.provider).into(),
                attempt.model.as_str().into(),
                attempt.effort.as_deref().into(),
                attempt.status.into(),
                attempt.error.as_deref().into(),
                (attempt.duration.as_millis() as i64).into(),
            ];
            tx.execute(
                "INSERT INTO attempts (request, n, provider, model, effort, status, error, duration_ms) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                values,
            )
            .await?;
            for (exchange, bodies) in (0..).zip(&attempt.exchanges) {
                bodies::store(&tx, request, n, exchange, bodies).await?;
            }
        }
        bodies::store(&tx, request, 0, 0, &trail.consumer).await?;
    }
    tx.commit().await
}

fn record(row: &Row) -> Result<Record, turso::Error> {
    let tokens = |idx| row.get::<Option<i64>>(idx).map(|n| n.map(|n| n as u64));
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
        prompt_tokens: tokens(9)?,
        completion_tokens: tokens(10)?,
        cached_tokens: tokens(11)?,
        reasoning_tokens: tokens(12)?,
        ttft: row.get::<Option<i64>>(13)?.map(duration),
        duration: duration(row.get(14)?),
        attempts: row.get(15)?,
        response_id: row.get(16)?,
        cost: row.get(17)?,
        charged: row.get(18)?,
        throttled: row.get(19)?,
    })
}

/// The totals that a query grouped by model or target.
async fn model_totals(rows: &mut turso::Rows) -> Result<Vec<ModelTotals>, turso::Error> {
    let mut models = Vec::new();
    while let Some(row) = rows.next().await? {
        models.push(ModelTotals {
            model: row.get(0)?,
            requests: count(&row, 1)?,
            errors: count(&row, 2)?,
            prompt_tokens: count(&row, 3)?,
            completion_tokens: count(&row, 4)?,
            cost: usd(&row, 5)?,
            charged: usd(&row, 6)?,
        });
    }
    Ok(models)
}

/// A sum or count, which is NULL when there are no rows.
fn count(row: &Row, idx: usize) -> Result<u64, turso::Error> {
    Ok(row.get::<Option<i64>>(idx)?.unwrap_or(0).max(0) as u64)
}

/// A sum of costs, which is NULL when no cost is known.
fn usd(row: &Row, idx: usize) -> Result<f64, turso::Error> {
    Ok(row.get::<Option<f64>>(idx)?.unwrap_or(0.0))
}

/// A stored number of milliseconds as a duration; a negative one as none.
fn duration(ms: i64) -> Duration {
    Duration::from_millis(ms.max(0) as u64)
}

/// A stored number of milliseconds since 1970 as a time.
/// Runs the migrations that the database has not run yet, and records each. A database
/// that ran more than this slopfarm knows comes from a newer one and is refused.
async fn migrate(conn: &Connection) -> Result<(), turso::Error> {
    conn.execute(
        "CREATE TABLE IF NOT EXISTS migrations (version INTEGER PRIMARY KEY, at INTEGER NOT NULL)",
        (),
    )
    .await?;
    let done = (first(conn, "SELECT coalesce(max(version), 0) FROM migrations", ()).await?)
        .map(|row| row.get::<i64>(0))
        .transpose()?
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

/// The first row of a query, if any.
pub(crate) async fn first(conn: &Connection, sql: &str, params: impl IntoParams) -> Result<Option<Row>, turso::Error> {
    conn.query(sql, params).await?.next().await
}

pub(crate) fn time(ms: i64) -> SystemTime {
    UNIX_EPOCH + duration(ms)
}

pub(crate) fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn migrations(store: &Store) -> Vec<i64> {
        let conn = store.connect().unwrap();
        let mut rows = conn
            .query("SELECT version FROM migrations ORDER BY version", ())
            .await
            .unwrap();
        let mut versions = Vec::new();
        while let Some(row) = rows.next().await.unwrap() {
            versions.push(row.get::<i64>(0).unwrap());
        }
        versions
    }

    #[tokio::test]
    async fn a_database_from_before_migrations_is_migrated_once() {
        let dir = std::env::temp_dir().join(format!("slopfarm-migrations-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("old.db");
        let _ = fs::remove_file(&path);
        // The tables as the last slopfarm without migrations made them, with a request.
        {
            let db = turso::Builder::new_local(path.to_str().unwrap()).build().await.unwrap();
            let conn = db.connect().unwrap();
            conn.execute_batch(MIGRATIONS[0]).await.unwrap();
            conn.execute(
                "INSERT INTO requests (at, endpoint, model, provider, upstream_model, stream, status, \
                 duration_ms, attempts, cost, throttled) VALUES (1, '/chat/completions', 'm', 'p', 'm', 0, 200, 5, 1, 0.5, 0)",
                (),
            )
            .await
            .unwrap();
        }
        for _ in 0..2 {
            let store = Store::open(&path).await.unwrap();
            assert_eq!(migrations(&store).await, [1, 2, 3, 4]);
            let conn = store.connect().unwrap();
            let mut rows = conn.query("SELECT cost, charged FROM requests", ()).await.unwrap();
            let row = rows.next().await.unwrap().unwrap();
            assert_eq!(
                (row.get::<f64>(0).unwrap(), row.get::<Option<f64>>(1).unwrap()),
                (0.5, None)
            );
        }

        // A newer slopfarm ran a migration that this one does not know.
        let store = Store::open(&path).await.unwrap();
        (store.connect().unwrap())
            .execute("INSERT INTO migrations (version, at) VALUES (5, 0)", ())
            .await
            .unwrap();
        drop(store);
        let error = Store::open(&path).await.unwrap_err();
        assert!(error.to_string().contains("ran migration 5"), "{error}");

        let fresh = Store::open(&dir.join("fresh.db")).await.unwrap();
        assert_eq!(migrations(&fresh).await, [1, 2, 3, 4]);
        fs::remove_dir_all(&dir).unwrap();
    }
}
