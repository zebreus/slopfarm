//! The request journal: one record per answered request, kept in a turso database.
//!
//! Requests hand their records to a channel and never wait for the database; a
//! writer task stores them in batches.

use std::borrow::Cow;
use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc;
use turso::{Connection, Database, Row};

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS requests (
    id INTEGER PRIMARY KEY,
    at INTEGER NOT NULL,
    client TEXT,
    endpoint TEXT NOT NULL,
    model TEXT NOT NULL,
    provider TEXT NOT NULL,
    upstream_model TEXT NOT NULL,
    stream INTEGER NOT NULL,
    status INTEGER NOT NULL,
    error TEXT,
    prompt_tokens INTEGER,
    completion_tokens INTEGER,
    cached_tokens INTEGER,
    reasoning_tokens INTEGER,
    ttft_ms INTEGER,
    duration_ms INTEGER NOT NULL,
    attempts INTEGER NOT NULL,
    response_id TEXT
);
CREATE INDEX IF NOT EXISTS requests_at ON requests (at);
CREATE INDEX IF NOT EXISTS requests_response_id ON requests (response_id);
";

const COLUMNS: &str = "at, client, endpoint, model, provider, upstream_model, stream, status, error, \
    prompt_tokens, completion_tokens, cached_tokens, reasoning_tokens, ttft_ms, duration_ms, attempts, response_id";

/// How often old records are deleted.
const PRUNE_INTERVAL: Duration = Duration::from_secs(60 * 60);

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
}

/// Totals of one model over a time span.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelTotals {
    pub model: String,
    pub requests: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

/// The database of records.
#[derive(Debug, Clone)]
pub struct Store {
    db: Database,
}

/// Hands records to the writer. Cloning is cheap.
#[derive(Debug, Clone)]
pub struct Journal {
    records: mpsc::Sender<Record>,
}

impl Store {
    /// Opens the database at `path`, creating it and its directory if needed.
    pub async fn open(path: &Path) -> Result<Self, turso::Error> {
        if let Some(dir) = path.parent().filter(|dir| !dir.as_os_str().is_empty()) {
            std::fs::create_dir_all(dir)
                .map_err(|e| turso::Error::Error(format!("cannot create {}: {e}", dir.display())))?;
        }
        let path = path
            .to_str()
            .ok_or_else(|| turso::Error::Error(format!("{} is not UTF-8", path.display())))?;
        let db = turso::Builder::new_local(path).build().await?;
        db.connect()?.execute_batch(SCHEMA).await?;
        Ok(Self { db })
    }

    /// A journal and the writer that must run for its records to be stored. The
    /// writer deletes records older than `keep`, at once and then every hour. It
    /// finishes once every clone of the journal is dropped and all its records are stored.
    pub fn journal(
        &self,
        keep: Option<Duration>,
    ) -> Result<(Journal, impl Future<Output = ()> + Send + use<>), turso::Error> {
        let (records, received) = mpsc::channel(BACKLOG);
        Ok((Journal { records }, write(self.db.connect()?, received, keep)))
    }

    /// The record of the completion with the given provider ID.
    pub async fn find(&self, response_id: &str) -> Result<Option<Record>, turso::Error> {
        let conn = self.db.connect()?;
        let mut rows = conn
            .query(
                format!("SELECT {COLUMNS} FROM requests WHERE response_id = ?1 LIMIT 1"),
                (response_id,),
            )
            .await?;
        rows.next().await?.as_ref().map(record).transpose()
    }

    /// The latest records, newest first.
    pub async fn recent(&self, limit: u32) -> Result<Vec<Record>, turso::Error> {
        let conn = self.db.connect()?;
        let mut rows = conn
            .query(
                format!("SELECT {COLUMNS} FROM requests ORDER BY id DESC LIMIT ?1"),
                (limit,),
            )
            .await?;
        let mut records = Vec::new();
        while let Some(row) = rows.next().await? {
            records.push(record(&row)?);
        }
        Ok(records)
    }

    /// Totals of the records since `since`.
    pub async fn totals(&self, since: SystemTime) -> Result<Totals, turso::Error> {
        let conn = self.db.connect()?;
        let mut rows = conn
            .query(
                "SELECT count(*), sum(status >= 400), sum(prompt_tokens), sum(completion_tokens), \
                 avg(ttft_ms), avg(duration_ms) FROM requests WHERE at >= ?1",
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
        })
    }

    /// Totals per model since `since`, most used first.
    pub async fn models(&self, since: SystemTime) -> Result<Vec<ModelTotals>, turso::Error> {
        let conn = self.db.connect()?;
        let mut rows = conn
            .query(
                "SELECT model, count(*) AS n, sum(prompt_tokens), sum(completion_tokens) FROM requests \
                 WHERE at >= ?1 GROUP BY model ORDER BY n DESC LIMIT 20",
                (millis(since),),
            )
            .await?;
        let mut models = Vec::new();
        while let Some(row) = rows.next().await? {
            models.push(ModelTotals {
                model: row.get(0)?,
                requests: count(&row, 1)?,
                prompt_tokens: count(&row, 2)?,
                completion_tokens: count(&row, 3)?,
            });
        }
        Ok(models)
    }
}

impl Journal {
    /// Hands a record to the writer; drops it if the writer is far behind.
    pub fn record(&self, record: Record) {
        if self.records.try_send(record).is_err() {
            tracing::warn!("the request journal is behind; dropping a record");
        }
    }
}

async fn write(conn: Connection, mut received: mpsc::Receiver<Record>, keep: Option<Duration>) {
    let mut batch = Vec::new();
    let mut next_prune = tokio::time::Instant::now();
    loop {
        if let Some(keep) = keep
            && tokio::time::Instant::now() >= next_prune
        {
            prune(&conn, keep).await;
            next_prune += PRUNE_INTERVAL;
        }
        tokio::select! {
            count = received.recv_many(&mut batch, 256) => {
                if count == 0 {
                    return;
                }
                if let Err(error) = insert(&conn, &batch).await {
                    tracing::error!(%error, records = batch.len(), "cannot store request records");
                }
                batch.clear();
            }
            _ = tokio::time::sleep_until(next_prune), if keep.is_some() => {}
        }
    }
}

/// Deletes the records older than `keep`.
async fn prune(conn: &Connection, keep: Duration) {
    let before = SystemTime::now() - keep;
    match conn
        .execute("DELETE FROM requests WHERE at < ?1", (millis(before),))
        .await
    {
        Ok(0) => {}
        Ok(deleted) => tracing::info!(deleted, "deleted old request records"),
        Err(error) => tracing::error!(%error, "cannot delete old request records"),
    }
}

async fn insert(conn: &Connection, batch: &[Record]) -> Result<(), turso::Error> {
    let tx = conn.unchecked_transaction().await?;
    let mut insert = tx
        .prepare(&format!(
            "INSERT INTO requests ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17)"
        ))
        .await?;
    for r in batch {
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
        ];
        insert.execute(values).await?;
    }
    tx.commit().await
}

fn record(row: &Row) -> Result<Record, turso::Error> {
    let tokens = |idx| row.get::<Option<i64>>(idx).map(|n| n.map(|n| n as u64));
    let millis = |ms: i64| Duration::from_millis(ms.max(0) as u64);
    Ok(Record {
        at: UNIX_EPOCH + millis(row.get(0)?),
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
        ttft: row.get::<Option<i64>>(13)?.map(millis),
        duration: millis(row.get(14)?),
        attempts: row.get(15)?,
        response_id: row.get(16)?,
    })
}

/// A sum or count, which is NULL when there are no rows.
fn count(row: &Row, idx: usize) -> Result<u64, turso::Error> {
    Ok(row.get::<Option<i64>>(idx)?.unwrap_or(0).max(0) as u64)
}

fn millis(time: SystemTime) -> i64 {
    time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}
