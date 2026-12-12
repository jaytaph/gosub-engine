use anyhow::Result;
use r2d2::{Pool, PooledConnection};
use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use std::sync::Arc;
use std::time::Duration;

use crate::engine::storage::area::{LocalStore, StorageArea};
use crate::engine::storage::local::file_store::{partition_from_name, partition_name, within_zone_quota};
use crate::engine::storage::sqlite_key::{SqliteConnectionManager, SqliteKey};
use crate::engine::storage::types::{parse_origin, parse_top_level, PartitionKey};
use crate::zone::ZoneId;

/// How long a statement waits for another connection's lock before failing. Another process
/// on the same profile (a second browser instance) can hold it for a while.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// SQLite-based local storage implementation
pub struct SqliteLocalStore {
    pool: Pool<SqliteConnectionManager>,
}

impl SqliteLocalStore {
    /// Creates a new SQLite local store with the specified database file path.
    pub fn new(path: &str) -> Result<Self> {
        Self::open(path, None)
    }

    /// Like [`new`](Self::new), encrypted with `key` when given.
    pub fn open(path: &str, key: Option<SqliteKey>) -> Result<Self> {
        let flags = OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE | OpenFlags::SQLITE_OPEN_URI;

        // One-time setup on a single connection, before the pool exists. Both steps take the
        // write lock, and the pool opens all its connections at once: done per connection,
        // they queued on each other, and any that outwaited the busy timeout failed and were
        // logged by r2d2 as a bare "database is locked" before it retried. WAL mode is a
        // property of the file, so setting it once is enough.
        let mut setup = Connection::open_with_flags(path, flags)?;
        if let Some(key) = &key {
            key.apply(&setup)?;
        }
        setup.busy_timeout(BUSY_TIMEOUT)?;
        setup.pragma_update(None, "journal_mode", "WAL")?;
        create_and_migrate(&mut setup)?;
        drop(setup);

        // Per-connection settings only; none takes a lock. The key goes first.
        let manager = SqliteConnectionManager::file(path)
            .with_flags(flags)
            .with_init(move |c| {
                if let Some(key) = &key {
                    key.apply(c)?;
                }
                c.busy_timeout(BUSY_TIMEOUT)?;
                c.pragma_update(None, "foreign_keys", "ON")
            });

        let pool = Pool::builder()
            .max_size(16)
            .connection_timeout(std::time::Duration::from_secs(5))
            .build(manager)?;

        Ok(Self { pool })
    }
}

/// Creates the table and moves the rows of a database written before it into it.
///
/// `local_storage` named a partition `""` for `None`, `top:<origin>` for `TopLevel` and the bare
/// string for `Custom`, so `Custom("top:<origin>")` was the same area as `TopLevel(<origin>)`.
/// `local_items` names it as [`partition_name`] does. Each old row becomes the key the old
/// listing read it as: an ambiguous `top:<origin>` row is a `TopLevel`, the only key the engine
/// itself wrote that way. The old table is dropped in the same transaction, so this runs once;
/// rows an older engine wrote to a new `local_storage` since then are moved on the next open,
/// and give way to a row `local_items` already has for the same key.
///
/// Only a create or a move takes the write lock: an open of a moved database does not wait for
/// another writer. A second open during a move waits for it up to the busy timeout, and fails
/// when the move takes longer.
fn create_and_migrate(conn: &mut Connection) -> Result<()> {
    if table_exists(conn, "local_items")? && !table_exists(conn, "local_storage")? {
        return Ok(());
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(
        "CREATE TABLE IF NOT EXISTS local_items (
            zone TEXT NOT NULL,
            partition TEXT NOT NULL,
            origin TEXT NOT NULL,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
            PRIMARY KEY(zone, partition, origin, key)
        );",
    )?;
    // Again under the lock: another open may have moved the rows meanwhile.
    if table_exists(&tx, "local_storage")? {
        let partitions: Vec<String> = tx
            .prepare("SELECT DISTINCT partition FROM local_storage")?
            .query_map([], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        // Old name -> new name, joined in one pass: `partition` is not the first column of
        // the old key, so a statement per partition would scan the whole table each time.
        tx.execute_batch("CREATE TEMP TABLE partition_names (old TEXT PRIMARY KEY, new TEXT NOT NULL);")?;
        {
            let mut insert = tx.prepare("INSERT INTO partition_names(old,new) VALUES (?1,?2)")?;
            for old in &partitions {
                insert.execute(params![old, partition_name(&legacy_partition(old))])?;
            }
        }
        // `WHERE true` tells the parser that `ON CONFLICT` is the upsert, not a join clause.
        tx.execute_batch(
            "INSERT INTO local_items(zone,partition,origin,key,value,updated_at)
             SELECT s.zone,n.new,s.origin,s.key,s.value,s.updated_at
             FROM local_storage s JOIN partition_names n ON n.old = s.partition WHERE true
             ON CONFLICT(zone,partition,origin,key) DO NOTHING;
             DROP TABLE partition_names;
             DROP TABLE local_storage;",
        )?;
    }
    tx.commit()?;
    Ok(())
}

fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
        params![name],
        |row| row.get(0),
    )?)
}

/// A `local_storage` partition as that table's listing read it.
fn legacy_partition(name: &str) -> PartitionKey {
    if name.is_empty() {
        PartitionKey::None
    } else if let Some(top) = name.strip_prefix("top:").and_then(parse_top_level) {
        PartitionKey::TopLevel(top)
    } else {
        PartitionKey::Custom(name.to_string())
    }
}

impl LocalStore for SqliteLocalStore {
    fn area(&self, zone: ZoneId, part: &PartitionKey, origin: &url::Origin) -> Result<Arc<dyn StorageArea>> {
        Ok(Arc::new(SqliteLocalArea {
            pool: self.pool.clone(),
            zone,
            partition: partition_name(part),
            origin: origin.ascii_serialization(),
        }))
    }

    fn areas(&self, zone: ZoneId) -> Result<Vec<(PartitionKey, url::Origin)>> {
        let conn = self.pool.get()?;
        let mut stmt = conn.prepare("SELECT DISTINCT partition, origin FROM local_items WHERE zone=?1")?;
        let rows = stmt.query_map(params![zone.to_string()], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut areas = Vec::new();
        for row in rows {
            let (partition, origin) = row?;
            let (Some(part), Some(origin)) = (partition_from_name(&partition), parse_origin(&origin)) else {
                continue;
            };
            areas.push((part, origin));
        }
        Ok(areas)
    }
}

struct SqliteLocalArea {
    pool: Pool<SqliteConnectionManager>,
    zone: ZoneId,
    /// As [`partition_name`] writes it.
    partition: String,
    origin: String,
}

impl SqliteLocalArea {
    fn conn(&self) -> Result<PooledConnection<SqliteConnectionManager>> {
        Ok(self.pool.get()?)
    }
}

impl StorageArea for SqliteLocalArea {
    fn get_item(&self, key: &str) -> Option<String> {
        let conn = self.conn().ok()?;
        conn.query_row(
            "SELECT value FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3 AND key=?4",
            params![self.zone.to_string(), self.partition, self.origin, key],
            |row| row.get::<_, String>(0),
        )
        .ok()
    }

    fn set_item(&self, key: &str, value: &str) -> Result<()> {
        let mut conn = self.conn()?;
        // Immediate: the write lock is taken before the zone is counted, so two
        // first items cannot both take the last place.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let zone = self.zone.to_string();
        let holds_items: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3)",
            params![zone, self.partition, self.origin],
            |row| row.get(0),
        )?;
        if !holds_items {
            let (areas, name_bytes): (i64, i64) = tx.query_row(
                "SELECT COUNT(*), COALESCE(SUM(LENGTH(CAST(partition AS BLOB)) + LENGTH(CAST(origin AS BLOB))), 0)
                 FROM (SELECT DISTINCT partition, origin FROM local_items WHERE zone=?1)",
                params![zone],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?;
            within_zone_quota(areas as usize, name_bytes as usize, &self.partition, &self.origin)?;
        }
        tx.execute(
            "INSERT INTO local_items(zone,partition,origin,key,value) VALUES (?1,?2,?3,?4,?5)
             ON CONFLICT(zone,partition,origin,key) DO UPDATE
             SET value=excluded.value, updated_at=strftime('%s','now')",
            params![zone, self.partition, self.origin, key, value],
        )?;
        tx.commit()?;
        Ok(())
    }

    fn remove_item(&self, key: &str) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3 AND key=?4",
            params![self.zone.to_string(), self.partition, self.origin, key],
        )?;
        Ok(())
    }

    fn clear(&self) -> Result<()> {
        let conn = self.conn()?;
        conn.execute(
            "DELETE FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3",
            params![self.zone.to_string(), self.partition, self.origin],
        )?;
        Ok(())
    }

    fn len(&self) -> usize {
        let conn = match self.conn() {
            Ok(c) => c,
            Err(_) => return 0,
        };
        conn.query_row::<u32, _, _>(
            "SELECT COUNT(*) FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3",
            params![self.zone.to_string(), self.partition, self.origin],
            |row| row.get(0),
        )
        .unwrap_or(0) as usize
    }

    fn keys(&self) -> Vec<String> {
        let conn = match self.conn() {
            Ok(c) => c,
            Err(_) => return vec![],
        };
        let mut stmt = match conn
            .prepare("SELECT key FROM local_items WHERE zone=?1 AND partition=?2 AND origin=?3 ORDER BY key")
        {
            Ok(s) => s,
            Err(_) => return vec![],
        };

        let rows = match stmt.query_map(params![self.zone.to_string(), self.partition, self.origin], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(r) => r,
            Err(_) => return vec![],
        };

        rows.filter_map(Result::ok).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::storage::local::file_store::{
        MAX_PARTITION_NAME_BYTES, MAX_ZONE_AREAS, MAX_ZONE_AREA_NAME_BYTES,
    };

    fn o(s: &str) -> url::Origin {
        url::Url::parse(s).expect("valid URL").origin()
    }

    /// Every partition kind reads back as itself; areas with no items, and other
    /// zones' areas, are not listed.
    #[test]
    fn a_zone_lists_the_areas_that_hold_items() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        let parts = [
            PartitionKey::None,
            PartitionKey::TopLevel(o("https://top.test:8443")),
            PartitionKey::Custom("profile".into()),
            PartitionKey::Custom("top:work".into()),
            PartitionKey::Custom("top:https://example.com/work".into()),
        ];
        for part in &parts {
            store
                .area(zone, part, &o("https://a.test"))
                .unwrap()
                .set_item("k", "v")
                .unwrap();
        }
        store
            .area(zone, &PartitionKey::None, &o("https://visited.test"))
            .unwrap();
        let emptied = store
            .area(zone, &PartitionKey::None, &o("https://emptied.test"))
            .unwrap();
        emptied.set_item("k", "v").unwrap();
        emptied.remove_item("k").unwrap();
        store
            .area(ZoneId::new(), &PartitionKey::None, &o("https://other-zone.test"))
            .unwrap()
            .set_item("k", "v")
            .unwrap();

        let areas = store.areas(zone).unwrap();
        assert_eq!(areas.len(), parts.len(), "{areas:?}");
        for part in &parts {
            assert!(
                areas.contains(&(part.clone(), o("https://a.test"))),
                "{part:?} in {areas:?}"
            );
        }
    }

    /// A custom partition that spells another kind's name is its own area.
    #[test]
    fn a_custom_partition_is_not_the_area_its_name_spells() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        let pairs = [
            (
                PartitionKey::TopLevel(o("https://top.test")),
                PartitionKey::Custom("top:https://top.test".into()),
            ),
            (PartitionKey::None, PartitionKey::Custom(String::new())),
        ];
        for (kind, custom) in &pairs {
            let a = store.area(zone, kind, &o("https://a.test")).unwrap();
            let b = store.area(zone, custom, &o("https://a.test")).unwrap();
            a.set_item("k", "kind").unwrap();
            b.set_item("k", "custom").unwrap();
            assert_eq!(a.get_item("k").as_deref(), Some("kind"), "{kind:?}");
            assert_eq!(b.get_item("k").as_deref(), Some("custom"), "{custom:?}");
            let areas = store.areas(zone).unwrap();
            assert!(areas.contains(&(kind.clone(), o("https://a.test"))), "{areas:?}");
            assert!(areas.contains(&(custom.clone(), o("https://a.test"))), "{areas:?}");
            a.clear().unwrap();
            assert_eq!(b.get_item("k").as_deref(), Some("custom"), "{custom:?} kept");
            assert_eq!(store.areas(zone).unwrap(), vec![(custom.clone(), o("https://a.test"))]);
            b.clear().unwrap();
        }
    }

    const ITEMS_SCHEMA: &str = "(
        zone TEXT NOT NULL,
        partition TEXT NOT NULL,
        origin TEXT NOT NULL,
        key TEXT NOT NULL,
        value TEXT NOT NULL,
        updated_at INTEGER NOT NULL DEFAULT (strftime('%s','now')),
        PRIMARY KEY(zone, partition, origin, key)
    )";

    /// Rows `(zone, partition, key, value)` of origin `https://a.test`, written at
    /// time 1000, in `table` of a file as an engine of that table's time left it.
    fn write_rows(path: &std::path::Path, table: &str, rows: &[(ZoneId, &str, &str, &str)]) {
        let mut conn = Connection::open(path).unwrap();
        // Every engine set WAL mode before it created a table.
        conn.pragma_update(None, "journal_mode", "WAL").unwrap();
        let tx = conn.transaction().unwrap();
        tx.execute_batch(&format!("CREATE TABLE IF NOT EXISTS {table} {ITEMS_SCHEMA};"))
            .unwrap();
        for (zone, partition, key, value) in rows {
            tx.execute(
                &format!(
                    "INSERT INTO {table}(zone,partition,origin,key,value,updated_at)
                     VALUES (?1,?2,'https://a.test',?3,?4,1000)"
                ),
                params![zone.to_string(), partition, key, value],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    fn has_table(path: &std::path::Path, table: &str) -> bool {
        Connection::open(path)
            .unwrap()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                params![table],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// Every row of `local_items`, `updated_at` included, in a fixed order.
    fn moved_rows(path: &std::path::Path) -> Vec<(String, String, String, String, String, i64)> {
        let conn = Connection::open(path).unwrap();
        let mut stmt = conn
            .prepare("SELECT zone,partition,origin,key,value,updated_at FROM local_items ORDER BY 1,2,3,4")
            .unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    }

    fn open(path: &std::path::Path) -> SqliteLocalStore {
        SqliteLocalStore::new(path.to_str().unwrap()).unwrap()
    }

    /// Each old row reads as the key the old listing gave it; an old `top:` row
    /// that names an origin is a `TopLevel`, whichever key wrote it. Every zone,
    /// key and time of writing moves with it.
    #[test]
    fn an_old_database_is_moved_to_the_prefixed_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        let zone = ZoneId::new();
        let other = ZoneId::new();
        let rows = [
            ("", PartitionKey::None),
            (
                "top:https://top.test:8443",
                PartitionKey::TopLevel(o("https://top.test:8443")),
            ),
            ("top:work", PartitionKey::Custom("top:work".into())),
            (
                "top:https://top.test/path",
                PartitionKey::Custom("top:https://top.test/path".into()),
            ),
            ("profile", PartitionKey::Custom("profile".into())),
            ("none", PartitionKey::Custom("none".into())),
            ("custom:x", PartitionKey::Custom("custom:x".into())),
        ];
        let mut planted: Vec<(ZoneId, &str, &str, &str)> =
            rows.iter().map(|(old, _)| (zone, *old, "k", *old)).collect();
        planted.push((zone, "top:null", "k", "opaque"));
        planted.push((zone, "profile", "k2", "second key"));
        planted.push((other, "profile", "k", "other zone"));
        write_rows(&path, "local_storage", &planted);

        let store = open(&path);
        assert!(!has_table(&path, "local_storage"));
        for (old, part) in &rows {
            let area = store.area(zone, part, &o("https://a.test")).unwrap();
            assert_eq!(area.get_item("k").as_deref(), Some(*old), "{old:?} as {part:?}");
        }
        let opaque = PartitionKey::TopLevel(url::Url::parse("data:,x").unwrap().origin());
        let area = store.area(zone, &opaque, &o("https://a.test")).unwrap();
        assert_eq!(area.get_item("k").as_deref(), Some("opaque"));
        let ambiguous = store
            .area(
                zone,
                &PartitionKey::Custom("top:https://top.test:8443".into()),
                &o("https://a.test"),
            )
            .unwrap();
        assert!(ambiguous.is_empty(), "an old top: row is the TopLevel area");
        let profile = PartitionKey::Custom("profile".into());
        let area = store.area(zone, &profile, &o("https://a.test")).unwrap();
        assert_eq!(area.keys(), ["k", "k2"]);
        let area = store.area(other, &profile, &o("https://a.test")).unwrap();
        assert_eq!(area.get_item("k").as_deref(), Some("other zone"));

        let areas = store.areas(zone).unwrap();
        assert_eq!(areas.len(), rows.len() + 1, "{areas:?}");
        for (_, part) in &rows {
            assert!(
                areas.contains(&(part.clone(), o("https://a.test"))),
                "{part:?} in {areas:?}"
            );
        }
        assert_eq!(store.areas(other).unwrap(), vec![(profile, o("https://a.test"))]);
        let moved = moved_rows(&path);
        assert_eq!(moved.len(), planted.len());
        assert!(moved.iter().all(|row| row.5 == 1000), "{moved:?}");
    }

    /// Once moved, an open changes nothing.
    #[test]
    fn a_second_open_leaves_moved_rows_as_they_are() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        let zone = ZoneId::new();
        write_rows(&path, "local_storage", &[(zone, "", "k", "old")]);
        let store = open(&path);
        assert!(has_table(&path, "local_items"), "moved");
        store
            .area(zone, &PartitionKey::None, &o("https://a.test"))
            .unwrap()
            .set_item("k2", "new")
            .unwrap();
        drop(store);
        let before = moved_rows(&path);

        open(&path);
        assert_eq!(moved_rows(&path), before);
        assert!(!has_table(&path, "local_storage"));
    }

    /// The open of a moved database does not take the write lock, so another
    /// writer that holds it past the busy timeout does not make it fail.
    #[test]
    fn an_open_does_not_wait_for_another_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        drop(open(&path));
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        writer
            .execute(
                "INSERT INTO local_items(zone,partition,origin,key,value) VALUES ('z','none','https://a.test','k','v')",
                [],
            )
            .unwrap();
        let store = SqliteLocalStore::new(path.to_str().unwrap()).expect("opens while another connection writes");
        drop(store);
        writer.execute_batch("COMMIT").unwrap();
    }

    /// An older engine run on a moved database writes a new `local_storage`; the
    /// next open moves it too, and keeps a row `local_items` has for the same key.
    #[test]
    fn rows_an_older_engine_wrote_since_are_moved() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        let zone = ZoneId::new();
        write_rows(&path, "local_items", &[(zone, "none", "k", "moved")]);
        write_rows(
            &path,
            "local_storage",
            &[(zone, "", "k", "older engine"), (zone, "profile", "k", "p")],
        );

        let store = open(&path);
        let none = store.area(zone, &PartitionKey::None, &o("https://a.test")).unwrap();
        assert_eq!(none.get_item("k").as_deref(), Some("moved"));
        let profile = store
            .area(zone, &PartitionKey::Custom("profile".into()), &o("https://a.test"))
            .unwrap();
        assert_eq!(profile.get_item("k").as_deref(), Some("p"));
        assert!(!has_table(&path, "local_storage"));
    }

    /// Two opens of an old database at once both succeed and move each row once.
    #[test]
    fn two_opens_at_once_move_the_rows_once() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        let zone = ZoneId::new();
        let planted: Vec<(ZoneId, String)> = (0..500).map(|i| (zone, format!("p{i}"))).collect();
        let rows: Vec<(ZoneId, &str, &str, &str)> = planted.iter().map(|(z, p)| (*z, p.as_str(), "k", "v")).collect();
        write_rows(&path, "local_storage", &rows);

        let start = std::sync::Barrier::new(2);
        std::thread::scope(|s| {
            let opens: Vec<_> = (0..2)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        SqliteLocalStore::new(path.to_str().unwrap()).map(drop)
                    })
                })
                .collect();
            for opened in opens {
                opened.join().unwrap().expect("both opens succeed");
            }
        });
        assert!(!has_table(&path, "local_storage"));
        assert_eq!(moved_rows(&path).len(), rows.len());
        assert_eq!(open(&path).areas(zone).unwrap().len(), rows.len());
    }

    /// The rows move in one pass over the old table, not one per partition: twice a
    /// full zone of old areas moves well within the busy timeout a second open waits
    /// for (a pass per partition took over half a minute here).
    #[test]
    fn old_areas_move_in_one_pass() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("local.db");
        let zone = ZoneId::new();
        let names: Vec<String> = (0..2 * MAX_ZONE_AREAS).map(|i| format!("p{i}")).collect();
        let rows: Vec<(ZoneId, &str, &str, &str)> = names.iter().map(|p| (zone, p.as_str(), "k", "v")).collect();
        write_rows(&path, "local_storage", &rows);

        let start = std::time::Instant::now();
        let store = open(&path);
        let took = start.elapsed();
        assert!(took < BUSY_TIMEOUT, "the move took {took:?}");
        assert_eq!(store.areas(zone).unwrap().len(), rows.len());
    }

    /// Rows for `areas` as `(partition, origin)` in the stored form, one item each.
    fn plant(store: &SqliteLocalStore, zone: ZoneId, areas: impl Iterator<Item = (String, String)>) {
        let mut conn = store.pool.get().unwrap();
        let tx = conn.transaction().unwrap();
        for (partition, origin) in areas {
            tx.execute(
                "INSERT INTO local_items(zone,partition,origin,key,value) VALUES (?1,?2,?3,'k','v')",
                params![zone.to_string(), partition, origin],
            )
            .unwrap();
        }
        tx.commit().unwrap();
    }

    /// A zone at its cap of areas refuses a new area's first item; its areas
    /// keep taking items, one cleared makes room, and another zone is not held.
    #[test]
    fn a_full_zone_refuses_a_new_area() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        plant(
            &store,
            zone,
            (0..MAX_ZONE_AREAS).map(|i| ("none".to_string(), format!("https://s{i}.test"))),
        );
        let new = store.area(zone, &PartitionKey::None, &o("https://new.test")).unwrap();
        let refused = new.set_item("k", "v").expect_err("the zone is full");
        assert!(refused.to_string().contains("quota"), "{refused}");
        assert!(new.is_empty());
        assert_eq!(store.areas(zone).unwrap().len(), MAX_ZONE_AREAS);
        store
            .area(ZoneId::new(), &PartitionKey::None, &o("https://new.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("another zone");

        let indexed = store.area(zone, &PartitionKey::None, &o("https://s0.test")).unwrap();
        indexed.set_item("k2", "v").expect("an area with items takes more");
        indexed.clear().unwrap();
        new.set_item("k", "v").expect("the cleared area made room");
    }

    /// The names of a zone's areas are capped in bytes, a partition name on its own.
    #[test]
    fn a_new_area_past_the_name_caps_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteLocalStore::new(dir.path().join("local.db").to_str().unwrap()).unwrap();
        let zone = ZoneId::new();
        // Stored name + 16-byte origin, leaving 18 bytes: `none` + `https://a.test`.
        let big = "x".repeat(MAX_ZONE_AREA_NAME_BYTES - 18 - 16);
        plant(&store, zone, std::iter::once((big, "https://big.test".to_string())));
        store
            .area(zone, &PartitionKey::None, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("exactly at the bytes");
        let past = store.area(zone, &PartitionKey::None, &o("https://b.test")).unwrap();
        assert!(past.set_item("k", "v").is_err(), "past the bytes");

        let other = ZoneId::new();
        let at_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 7));
        let past_cap = PartitionKey::Custom("p".repeat(MAX_PARTITION_NAME_BYTES - 6));
        store
            .area(other, &at_cap, &o("https://a.test"))
            .unwrap()
            .set_item("k", "v")
            .expect("a partition name at the cap");
        let area = store.area(other, &past_cap, &o("https://a.test")).unwrap();
        assert!(area.set_item("k", "v").is_err(), "a partition name past the cap");
        assert_eq!(store.areas(other).unwrap(), vec![(at_cap, o("https://a.test"))]);
    }
}
