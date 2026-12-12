//! The bodies of requests and answers on both sides of slopfarm: what consumers send and
//! get, and what goes to providers and comes back. A body is cut where its content says
//! (content-defined chunking), so that what bodies share, such as the conversation that
//! each turn sends again, makes the same chunks and is stored once. Each chunk is
//! compressed with zstd.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use fastcdc::v2020::FastCDC;
use ring::digest::{SHA256, digest};
use ruzstd::decoding::FrameDecoder;
use ruzstd::encoding::{CompressionLevel, compress_to_vec};
use slopfarm_upstream::Exchange;
use turso::{Connection, Row};

use crate::cache::{Cache, Fetch};
use crate::journal::{Store, all, first, millis, time};

/// The sizes of chunks: the least, the average and the most.
const MIN: u32 = 2 * 1024;
const AVG: u32 = 8 * 1024;
const MAX: u32 = 32 * 1024;

/// Where a body belongs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Place {
    /// The request's record.
    pub request: i64,
    /// The attempt, from 1; 0 for what the consumer sent and got.
    pub attempt: u32,
    /// The HTTP request of the attempt, from 0: a retry with a new key, or each copy of
    /// a request, is another.
    pub exchange: u32,
    /// Whether it is the answer rather than the request.
    pub answer: bool,
}

/// How much room the kept bodies take.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BodyUsage {
    /// The requests whose bodies are kept.
    pub requests: u64,
    /// The bytes of the bodies as they went over the wire.
    pub size: u64,
    /// The bytes they take in the database, deduplicated and compressed.
    pub stored: u64,
    /// When the oldest request with kept bodies arrived.
    pub oldest: Option<SystemTime>,
}

/// How much room the kept bodies take, counted again once the count is a minute old: it
/// reads every row of them.
#[derive(Debug)]
pub struct BodyCount {
    store: Store,
    usage: Arc<Cache<BodyUsage>>,
}

impl BodyCount {
    pub fn new(store: Store) -> Self {
        Self {
            store,
            usage: Cache::new(None, UNIX_EPOCH),
        }
    }

    /// The room as counted last; the first count is waited for, up to 10 seconds.
    pub async fn usage(&self) -> BodyUsage {
        let store = self.store.clone();
        let count = |_| async move {
            let value = store.body_usage().await.map_err(|e| e.to_string());
            if let Err(error) = &value {
                tracing::warn!(%error, "cannot count the kept bodies");
            }
            let next = Duration::from_secs(60);
            Fetch { value, next }
        };
        let latest = self.usage.wait(count, Duration::from_secs(10)).await;
        latest.value.map(|(_, usage)| usage).unwrap_or_default()
    }
}

/// Stores both bodies of an exchange.
pub(crate) async fn store(
    conn: &Connection,
    request: i64,
    attempt: u32,
    exchange: u32,
    bodies: &Exchange,
) -> Result<(), turso::Error> {
    for (answer, body) in [(false, &bodies.request[..]), (true, &bodies.response[..])] {
        for (seq, cut) in (0i64..).zip(FastCDC::new(body, MIN, AVG, MAX)) {
            let chunk = chunk(conn, &body[cut.offset..][..cut.length]).await?;
            conn.execute(
                "INSERT INTO bodies (request, attempt, exchange, answer, seq, chunk, size) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                (request, attempt, exchange, answer, seq, chunk, cut.length as i64),
            )
            .await?;
        }
    }
    Ok(())
}

/// The ID of the chunk with these bytes, stored if it is new.
async fn chunk(conn: &Connection, piece: &[u8]) -> Result<i64, turso::Error> {
    let hash = digest(&SHA256, piece).as_ref().to_vec();
    if let Some(id) = first(conn, "SELECT id FROM chunks WHERE hash = ?1", (hash.clone(),)).await? {
        return Ok(id);
    }
    let data = compress_to_vec(piece, CompressionLevel::Fastest);
    conn.execute(
        "INSERT INTO chunks (hash, size, data) VALUES (?1, ?2, ?3)",
        (hash, data.len() as i64, data),
    )
    .await?;
    Ok(conn.last_insert_rowid())
}

/// Deletes the bodies of the requests that arrived before `before`, then the oldest
/// bodies while they take more than `limit` bytes, a tenth of the requests at a time,
/// and with them the chunks that no body needs any more.
pub(crate) async fn prune(conn: &Connection, before: SystemTime, limit: u64) -> Result<(), turso::Error> {
    conn.execute(
        "DELETE FROM bodies WHERE request IN (SELECT id FROM requests WHERE at < ?1)",
        (millis(before),),
    )
    .await?;
    let mut collected = collect(conn).await?;
    while stored(conn).await? > limit {
        let requests = count(conn, "SELECT count(DISTINCT request) FROM bodies").await?;
        conn.execute(
            "DELETE FROM bodies WHERE request IN (SELECT DISTINCT request FROM bodies ORDER BY request LIMIT ?1)",
            (requests / 10 + 1,),
        )
        .await?;
        collected += collect(conn).await?;
    }
    if collected > 0 {
        tracing::info!(chunks = collected, "deleted the bodies of old requests");
    }
    Ok(())
}

/// Deletes the chunks that no body needs; how many.
async fn collect(conn: &Connection) -> Result<u64, turso::Error> {
    conn.execute(
        "DELETE FROM chunks WHERE NOT EXISTS (SELECT 1 FROM bodies WHERE chunk = chunks.id)",
        (),
    )
    .await
}

/// The bytes that the chunks take.
async fn stored(conn: &Connection) -> Result<u64, turso::Error> {
    count(conn, "SELECT sum(size) FROM chunks").await
}

/// The number that a query of a count or a sum gives.
async fn count(conn: &Connection, sql: &str) -> Result<u64, turso::Error> {
    Ok(first::<Option<i64>>(conn, sql, ()).await?.flatten().unwrap_or(0) as u64)
}

impl Store {
    /// A body, whole again; empty if none is kept.
    pub async fn body(&self, place: Place) -> Result<Vec<u8>, turso::Error> {
        let conn = self.connect()?;
        let mut rows = conn
            .query(
                "SELECT b.size, c.data FROM bodies b JOIN chunks c ON c.id = b.chunk WHERE b.request = ?1 \
                 AND b.attempt = ?2 AND b.exchange = ?3 AND b.answer = ?4 ORDER BY b.seq",
                (place.request, place.attempt, place.exchange, place.answer),
            )
            .await?;
        let (mut body, mut decoder) = (Vec::new(), FrameDecoder::new());
        while let Some(row) = rows.next().await? {
            body.reserve(row.get::<i64>(0)? as usize);
            (decoder.decode_all_to_vec(&row.get::<Vec<u8>>(1)?, &mut body))
                .map_err(|e| turso::Error::Corrupt(format!("a chunk of a body does not decompress: {e}")))?;
        }
        Ok(body)
    }

    /// The bodies kept of a request, with their sizes in bytes.
    pub async fn bodies(&self, request: i64) -> Result<Vec<(Place, u64)>, turso::Error> {
        let sql = "SELECT attempt, exchange, answer, sum(size) FROM bodies WHERE request = ?1 \
                   GROUP BY attempt, exchange, answer ORDER BY attempt, exchange, answer";
        let body = |row: &Row| {
            let place = Place {
                request,
                attempt: row.get(0)?,
                exchange: row.get(1)?,
                answer: row.get(2)?,
            };
            Ok((place, row.get::<i64>(3)? as u64))
        };
        all(&self.connect()?, sql, (request,), body).await
    }

    /// How much room the kept bodies take.
    pub async fn body_usage(&self) -> Result<BodyUsage, turso::Error> {
        let conn = self.connect()?;
        let oldest = "SELECT at FROM requests WHERE id = (SELECT min(request) FROM bodies)";
        let oldest: Option<i64> = first(&conn, oldest, ()).await?;
        Ok(BodyUsage {
            requests: count(&conn, "SELECT count(DISTINCT request) FROM bodies").await?,
            size: count(&conn, "SELECT sum(size) FROM bodies").await?,
            stored: stored(&conn).await?,
            oldest: oldest.map(time),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// A conversation of `turns` turns, as an agent sends it: each turn sends every
    /// message before it again. The messages are 4 kB of hex digits, which compress to
    /// about half.
    fn conversation(turns: u64) -> Vec<u8> {
        let messages: Vec<_> = (0..turns)
            .map(|turn| {
                let words = (0..256u64).map(|word| (turn * 1000 + word).wrapping_mul(0x9e37_79b9_7f4a_7c15));
                let text = words.map(|word| format!("{word:016x}")).collect::<Vec<_>>().concat();
                serde_json::json!({"role": "user", "content": text})
            })
            .collect();
        serde_json::to_vec(&serde_json::json!({"model": "m", "messages": messages})).unwrap()
    }

    async fn store_with_requests(requests: i64) -> (Store, Connection) {
        let store = Store::open(&crate::temp_dir().join("bodies.db")).await.unwrap();
        let conn = store.connect().unwrap();
        for at in 0..requests {
            conn.execute(
                "INSERT INTO requests (at, endpoint, model, provider, upstream_model, stream, status, duration_ms, \
                 attempts, throttled) VALUES (?1, '/chat/completions', 'm', 'p', 'm', 0, 200, 1, 1, 0)",
                (at,),
            )
            .await
            .unwrap();
        }
        (store, conn)
    }

    #[tokio::test]
    async fn bodies_that_share_a_conversation_are_stored_once_and_read_back_whole() {
        let (db, conn) = store_with_requests(20).await;
        let turns: Vec<_> = (1..=20).map(conversation).collect();
        for (request, body) in (1..).zip(&turns) {
            let exchange = Exchange {
                request: body.clone().into(),
                response: b"data: {\"choices\":[]}\n\ndata: [DONE]\n\n".to_vec(),
            };
            store(&conn, request, 1, 0, &exchange).await.unwrap();
            // What the consumer sent is the same body; it costs nothing more.
            store(&conn, request, 0, 0, &exchange).await.unwrap();
        }
        for (request, body) in (1..).zip(&turns) {
            let place = Place {
                request,
                attempt: 1,
                exchange: 0,
                answer: false,
            };
            assert_eq!(&db.body(place).await.unwrap(), body);
        }
        let bodies = db.bodies(20).await.unwrap();
        let places: Vec<_> = bodies.iter().map(|(p, _)| (p.attempt, p.answer)).collect();
        assert_eq!(places, [(0, false), (0, true), (1, false), (1, true)]);
        assert_eq!(bodies[2].1, turns[19].len() as u64);

        let usage = db.body_usage().await.unwrap();
        let sent = turns.iter().map(Vec::len).sum::<usize>() as u64;
        assert_eq!((usage.requests, usage.oldest), (20, Some(time(0))));
        assert!(usage.size > 2 * sent);
        // Compression alone would store the two copies in about as much as was sent once.
        assert!(usage.stored * 4 < sent, "{} bytes stored of {sent}", usage.stored);
    }

    #[tokio::test]
    async fn old_bodies_go_first_and_past_the_limit_a_tenth_at_a_time() {
        let (db, conn) = store_with_requests(40).await;
        for request in 1..=40 {
            // Bodies that share nothing, so that each takes its own room.
            let body: Vec<u8> = (0..20_000u32)
                .flat_map(|i| (i * 7919 + request as u32 * 104_729).to_le_bytes())
                .collect();
            let exchange = Exchange {
                request: body.into(),
                response: Vec::new(),
            };
            store(&conn, request, 1, 0, &exchange).await.unwrap();
        }
        let all = db.body_usage().await.unwrap();
        assert_eq!(all.requests, 40);

        // The requests arrived 0 to 39 ms after 1970; those before 10 ms go.
        prune(&conn, time(10), u64::MAX).await.unwrap();
        let usage = db.body_usage().await.unwrap();
        assert_eq!((usage.requests, usage.oldest), (30, Some(time(10))));
        assert!(usage.stored < all.stored);

        // Past the limit, a tenth of the requests goes until the rest fits: 4 of 30 leave
        // 87%, 3 of 26 then 77%.
        prune(&conn, time(0), usage.stored * 8 / 10).await.unwrap();
        let usage = db.body_usage().await.unwrap();
        assert_eq!((usage.requests, usage.oldest), (23, Some(time(17))));

        prune(&conn, SystemTime::now() + Duration::from_secs(1), u64::MAX)
            .await
            .unwrap();
        assert_eq!(db.body_usage().await.unwrap(), BodyUsage::default());
    }
}
