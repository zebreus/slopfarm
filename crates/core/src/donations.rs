//! The API keys that visitors of the farm donate, for inference, web search or anything
//! else, with the URL where each works and notes. The dashboard shows them.

use std::time::{Duration, SystemTime};

use crate::journal::{Store, all, first, millis, time};

/// How many keys the farm takes in a day, so that a flood of donations cannot fill the
/// database.
const DAILY: i64 = 100;

/// A donated key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Donation {
    pub key: String,
    /// Where the key works, such as an API's base URL.
    pub url: String,
    pub notes: String,
    /// When it was donated.
    pub at: SystemTime,
}

/// The table `donations`.
impl Store {
    /// Keeps a donated key, unless the farm took its fill of keys in the last day.
    /// Returns whether it kept the key.
    pub async fn donate(&self, donation: &Donation) -> Result<bool, turso::Error> {
        let conn = self.connect()?;
        let day = millis(donation.at - Duration::from_secs(24 * 60 * 60));
        let taken: Option<i64> = first(&conn, "SELECT count(*) FROM donations WHERE at >= ?1", (day,)).await?;
        if taken.unwrap_or_default() >= DAILY {
            return Ok(false);
        }
        let Donation { key, url, notes, at } = donation;
        conn.execute(
            "INSERT INTO donations (at, key, url, notes) VALUES (?1, ?2, ?3, ?4)",
            (millis(*at), key.as_str(), url.as_str(), notes.as_str()),
        )
        .await?;
        Ok(true)
    }

    /// The donated keys, newest first.
    pub async fn donations(&self) -> Result<Vec<Donation>, turso::Error> {
        let donation = |row: &turso::Row| {
            Ok(Donation {
                key: row.get(0)?,
                url: row.get(1)?,
                notes: row.get(2)?,
                at: time(row.get(3)?),
            })
        };
        let sql = "SELECT key, url, notes, at FROM donations ORDER BY at DESC, id DESC";
        all(&self.connect()?, sql, (), donation).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_farm_keeps_a_day_of_donations() {
        let dir = std::env::temp_dir().join(format!("slopfarm-donations-test-{}", std::process::id()));
        let store = Store::open(&dir.join("slopfarm.db")).await.unwrap();
        let t0 = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
        let donation = |n: u64, at: SystemTime| Donation {
            key: format!("sk-{n}"),
            url: "https://api.example.com/v1".into(),
            notes: String::new(),
            at,
        };
        for n in 0..DAILY as u64 {
            assert!(store.donate(&donation(n, t0 + Duration::from_secs(n))).await.unwrap());
        }
        let late = t0 + Duration::from_secs(60 * 60);
        assert!(!store.donate(&donation(100, late)).await.unwrap(), "the day is full");
        assert!(
            store
                .donate(&donation(101, late + Duration::from_secs(24 * 60 * 60)))
                .await
                .unwrap()
        );

        let kept = store.donations().await.unwrap();
        assert_eq!(kept.len(), 101);
        assert_eq!(
            (kept[0].key.as_str(), kept[1].key.as_str()),
            ("sk-101", "sk-99"),
            "newest first"
        );
        assert_eq!(kept[0], donation(101, late + Duration::from_secs(24 * 60 * 60)));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
