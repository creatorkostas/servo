/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/. */

use std::path::Path;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use log::error;
use malloc_size_of_derive::MallocSizeOf;
use parking_lot::Mutex;
use rusqlite::{Connection, OptionalExtension, params};
use servo_config::pref;
use tokio::sync::{Mutex as TokioMutex, RwLock as TokioRwLock};

use crate::http_cache::{CacheEntry, CacheKey, CachedResource, HttpCacheAssignment};

/// Increase this when the stored form of [`CachedResource`] changes. Older files are emptied.
const FORMAT_VERSION: i64 = 1;

struct Writer {
    db: Connection,
    /// How many bytes were written since the last look at the size of the cache.
    since_eviction: Option<usize>,
}

/// Complete responses of the public [`HttpCache`](crate::http_cache::HttpCache), kept in a
/// database so that they are still there after a restart. Every response is written when it is
/// complete. No other instance may use the same file.
#[derive(MallocSizeOf)]
pub(crate) struct DiskCache {
    max_size: usize,
    /// Reading has its own connection, so that it does not wait for writing.
    #[ignore_malloc_size_of = "Find a better way"]
    reader: Mutex<Connection>,
    #[ignore_malloc_size_of = "Find a better way"]
    writer: Mutex<Writer>,
    /// Lets one response at a time be written, so that many of them do not take a thread each.
    #[ignore_malloc_size_of = "Contains nothing"]
    turn: TokioMutex<()>,
}

fn create_table(db: &Connection) -> rusqlite::Result<()> {
    let version: i64 = db.query_row("PRAGMA user_version", (), |row| row.get(0))?;
    if version != FORMAT_VERSION {
        db.execute_batch(&format!(
            "DROP TABLE IF EXISTS disk_cache; PRAGMA user_version = {FORMAT_VERSION};"
        ))?;
    }
    // The index lets us find the oldest entries without reading through their data.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS disk_cache (
            key TEXT NOT NULL PRIMARY KEY,
            size INTEGER NOT NULL,
            stored_at INTEGER NOT NULL,
            data BLOB NOT NULL
        );
        CREATE INDEX IF NOT EXISTS disk_cache_age ON disk_cache (stored_at, key, size);",
    )
}

fn open(path: &Path) -> rusqlite::Result<(Connection, Connection)> {
    let writer = Connection::open(path)?;
    // Losing the last responses in a power failure is fine for a cache.
    writer.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
    create_table(&writer)?;
    Ok((Connection::open(path)?, writer))
}

/// Keeps the newest entries, up to `size` bytes.
fn evict(db: &Connection, size: usize) -> rusqlite::Result<usize> {
    db.execute(
        "DELETE FROM disk_cache WHERE key IN (
            SELECT key FROM (
                SELECT key, SUM(size) OVER (ORDER BY stored_at DESC, key DESC) AS total
                FROM disk_cache
            ) WHERE total > ?1
        )",
        params![size as i64],
    )
}

impl DiskCache {
    /// Opens the disk cache if the `network_http_disk_cache` preference names a file for it.
    pub(crate) fn new(cache_assignment: HttpCacheAssignment) -> Option<Arc<DiskCache>> {
        let path = pref!(network_http_disk_cache);
        // Private browsing and temporary storage must not leave anything on the disk.
        if path.is_empty() ||
            cache_assignment == HttpCacheAssignment::Private ||
            servo_config::opts::get().temporary_storage
        {
            return None;
        }
        let max_size = pref!(network_http_disk_cache_size).try_into().ok()?;
        let path = Path::new(&path);
        let (reader, writer) = open(path)
            .or_else(|error| {
                error!("Starting with an empty disk cache, could not open the old one: {error}");
                let _ = std::fs::remove_file(path);
                open(path)
            })
            .inspect_err(|error| error!("Could not create the disk cache: {error}"))
            .ok()?;
        Some(Arc::new(DiskCache {
            max_size,
            reader: Mutex::new(reader),
            writer: Mutex::new(Writer {
                db: writer,
                since_eviction: None,
            }),
            turn: TokioMutex::new(()),
        }))
    }

    /// Reads the responses for `key`, if there are any.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) fn get(&self, key: &CacheKey) -> Option<CacheEntry> {
        // Decode while the SQLite row is alive, avoiding a second owned
        // copy of the serialized response on each disk hit.
        let resources: Vec<CachedResource> = self
            .reader
            .lock()
            .prepare_cached("SELECT data FROM disk_cache WHERE key = ?1")
            .and_then(|mut statement| {
                statement
                    .query_row(params![key.as_ref()], |row| {
                        Ok(postcard::from_bytes(row.get_ref(0)?.as_blob()?))
                    })
                    .optional()
            })
            .inspect_err(|error| error!("Could not read from the disk cache: {error}"))
            .ok()??
            .inspect_err(|error| error!("Could not deserialize cached resource: {error}"))
            .ok()?;
        Some(Arc::new(TokioRwLock::new(resources)))
    }

    /// Writes the complete responses of a [`CacheEntry`].
    pub(crate) async fn store(self: &Arc<Self>, key: CacheKey, entry: CacheEntry) -> bool {
        let _turn = self.turn.lock().await;
        let this = self.clone();
        tokio::task::spawn_blocking(move || this.store_blocking(key, entry))
            .await
            .unwrap_or(false)
    }

    fn store_blocking(&self, key: CacheKey, entry: CacheEntry) -> bool {
        let data = {
            let resources = entry.blocking_read();
            let complete: Vec<&CachedResource> = resources
                .iter()
                .filter(|resource| resource.is_complete())
                .collect();
            if complete.is_empty() {
                return false;
            }
            match postcard::to_stdvec(&complete) {
                Ok(data) => data,
                Err(error) => {
                    error!("Could not serialize cached resource: {error}");
                    return false;
                },
            }
        };
        // One large file should not push out everything else.
        if data.len() > self.max_size / 8 {
            self.remove(&key);
            return false;
        }
        let stored_at = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |duration| duration.as_secs());
        let mut writer = self.writer.lock();
        let result = writer
            .db
            .prepare_cached(
                "INSERT OR REPLACE INTO disk_cache (key, size, stored_at, data)
                VALUES (?1, ?2, ?3, ?4)",
            )
            .and_then(|mut statement| {
                statement.execute(params![
                    key.as_ref(),
                    data.len() as i64,
                    stored_at as i64,
                    data
                ])
            });
        if let Err(error) = result {
            error!("Could not write to the disk cache: {error}");
            return false;
        }
        // Look at the size of the whole cache only now and then, starting with the first write.
        let tenth = self.max_size / 10;
        writer.since_eviction = match writer.since_eviction {
            Some(written) if written + data.len() < tenth => Some(written + data.len()),
            _ => {
                if let Err(error) = evict(&writer.db, self.max_size - tenth) {
                    error!("Could not delete from the disk cache: {error}");
                }
                Some(0)
            },
        };
        true
    }

    /// Removes the responses for `key`.
    pub(crate) fn remove(&self, key: &CacheKey) {
        if let Err(error) = self.writer.lock().db.execute(
            "DELETE FROM disk_cache WHERE key = ?1",
            params![key.as_ref()],
        ) {
            error!("Could not delete from the disk cache: {error}");
        }
    }

    /// Clears the disk cache, and gives its space back.
    #[servo_tracing::instrument(skip(self))]
    pub(crate) fn clear(&self) {
        if let Err(error) = self.writer.lock().db.execute_batch(
            "DELETE FROM disk_cache; VACUUM; PRAGMA wal_checkpoint(TRUNCATE);",
        ) {
            error!("Could not clear the disk cache: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_evicts_the_oldest_entries() {
        let db = Connection::open_in_memory().unwrap();
        create_table(&db).unwrap();
        for n in 0..12 {
            db.execute(
                "INSERT INTO disk_cache VALUES (?1, 10, ?2, x'')",
                params![format!("https://servo.org/{n}"), n],
            )
            .unwrap();
        }
        assert_eq!(evict(&db, 120).unwrap(), 0);
        assert_eq!(evict(&db, 95).unwrap(), 3);
        let oldest: i64 = db
            .query_row("SELECT MIN(stored_at) FROM disk_cache", (), |row| row.get(0))
            .unwrap();
        assert_eq!(oldest, 3);
    }
}
