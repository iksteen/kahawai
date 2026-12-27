//! Mediadb owns this database file and its SQLx migration history. The hub's
//! users, credentials and watch state live in a different file and are never
//! migrated here. Store::create requires a new path; Store::open checks ownership
//! read-only before acquiring a writer. The initial migration's recorded checksum
//! identifies the database, avoiding another marker/version table. Pre-migration
//! development databases have no such history and must be recreated explicitly.
//!
//! SQLx applies and records each migration transactionally, checks immutable
//! checksums and rejects unknown applied versions. A startup connection runs
//! migrations before the reader pool opens; no Store escapes until they finish.
//! A failed upgrade closes the
//! database and leaves earlier migrations intact, so a later open can retry.
//! An initial creation failure leaves an uninitialized file, not a usable Store.
//! Add numbered migrations; never edit an applied file or its history. Schema
//! meaning belongs beside the enforcing Rust operations, not in migration comments.

use crate::Store;
use anyhow::{Context, Result, ensure};
use kahawai_sqlite::Database;
use sqlx::Connection;
use sqlx::migrate::Migrator;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use std::path::Path;

const MIGRATOR: Migrator = sqlx::migrate!("./migrations");

impl Store {
    /// Open an existing mediadb and apply pending migrations before returning it.
    /// A foreign or pre-migration database is rejected without opening a writer.
    pub async fn open(path: &Path) -> Result<Self> {
        open(path, MIGRATOR).await
    }

    /// An isolated ephemeral catalogue, useful for embedding and tests.
    pub async fn in_memory() -> Result<Self> {
        let options = SqliteConnectOptions::new()
            .filename(format!("file:mediadb-{}", crate::id()))
            .in_memory(true)
            .shared_cache(true)
            .foreign_keys(true);
        initialized(options.clone(), options, 1, MIGRATOR).await
    }

    /// Create a new mediadb and run its migrations. Never overwrite an existing file.
    pub async fn create(path: &Path) -> Result<Self> {
        let file = kahawai_core::private::create(path)?;
        drop(file);
        connect(path, MIGRATOR).await
    }
}

async fn open(path: &Path, migrator: Migrator) -> Result<Store> {
    let mut reader = sqlx::SqliteConnection::connect_with(
        &SqliteConnectOptions::new().filename(path).read_only(true),
    )
    .await?;
    let initial = migrator
        .iter()
        .next()
        .context("missing initial mediadb migration")?;
    let checksum: Option<Vec<u8>> = sqlx::query_scalar(
        "SELECT checksum FROM _sqlx_migrations WHERE version=? AND success=true",
    )
    .bind(initial.version)
    .fetch_optional(&mut reader)
    .await
    .context("not a migrated mediadb database; recreate disposable pre-migration databases")?;
    ensure!(
        checksum.as_deref() == Some(initial.checksum.as_ref()),
        "not a compatible mediadb database: initial migration is missing or its checksum differs"
    );
    reader.close().await?;
    for suffix in ["", "-wal", "-shm"] {
        let mut owned_path = path.as_os_str().to_os_string();
        owned_path.push(suffix);
        kahawai_core::private::narrow(Path::new(&owned_path))?;
    }
    connect(path, migrator).await
}

async fn connect(path: &Path, migrator: Migrator) -> Result<Store> {
    let options = SqliteConnectOptions::new()
        .filename(path)
        .foreign_keys(true)
        .journal_mode(SqliteJournalMode::Wal)
        // 8 MiB of page cache per connection (negative = KiB), as in hub.db.
        // SQLite's default 2 MB is smaller than the index a browse page walks:
        // the last page of 50k films took 76 ms on one of the three readers
        // and 590 ms on the other two, for as long as they lived. Measured at
        // 2/4/8/16/64 MiB, all readers are the fast one from 8 up. The bundled
        // SQLite counts one budget over all connections in the process, so in a
        // hub this database used to live off hub.db's cache. These four
        // connections now add 4 x 8 MiB to that budget, taken as pages are read.
        .pragma("cache_size", "-8192");
    initialized(options.clone(), options.read_only(true), 3, migrator).await
}

async fn initialized(
    writer: SqliteConnectOptions,
    reader: SqliteConnectOptions,
    readers: u32,
    migrator: Migrator,
) -> Result<Store> {
    // Readers must not prepare against the pre-migration schema: an ALTER can
    // change SELECT *'s column count between preparation and execution. Keep the
    // startup connection until the writer opens, also retaining in-memory data.
    let mut startup = sqlx::SqliteConnection::connect_with(&writer).await?;
    let result = async {
        migrator
            .run_direct(None, &mut startup, false)
            .await
            .context("running mediadb migrations")?;
        Ok(Store {
            db: Database::connect_with(writer, reader, readers).await?,
        })
    }
    .await;
    startup.close().await?;
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MediaType;
    use sqlx::SqlSafeStr;
    use sqlx::migrate::{MigrateError, Migration, MigrationType};

    fn upgrade_version() -> i64 {
        MIGRATOR.iter().last().unwrap().version + 1
    }

    fn upgrade(sql: &'static str) -> Migrator {
        let mut migrations: Vec<_> = MIGRATOR.iter().cloned().collect();
        migrations.push(Migration::new(
            upgrade_version(),
            "test upgrade".into(),
            MigrationType::Simple,
            sql.into_sql_str(),
            false,
        ));
        Migrator::with_migrations(migrations)
    }

    async fn reader(path: &Path) -> sqlx::SqliteConnection {
        sqlx::SqliteConnection::connect_with(
            &SqliteConnectOptions::new().filename(path).read_only(true),
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn season_backfill_is_once_and_preserves_existing_work_and_evidence() {
        check_artwork_backfill(11, 12, 1).await;
    }

    #[tokio::test]
    async fn title_image_backfill_is_once_and_composes_with_the_season_backfill() {
        check_artwork_backfill(12, 13, 1).await;
        check_artwork_backfill(11, 13, 2).await;
    }

    async fn check_artwork_backfill(from: i64, through: i64, expected_generation: i64) {
        use crate::{EnrichmentAnswer, EnrichmentJob};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        std::fs::File::create(&path).unwrap();
        let old = Migrator::with_migrations(
            MIGRATOR
                .iter()
                .filter(|m| m.version <= from)
                .cloned()
                .collect(),
        );
        let s = connect(&path, old).await.unwrap();
        let mut tx = s.db.begin().await.unwrap();
        sqlx::raw_sql("INSERT INTO mediahosts VALUES('host','Fixture');
          INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch) VALUES('collection','host','shows','series','epoch');
          INSERT INTO collection_roots(id,collection_id,token,path) VALUES('root','collection','root','/media');
          INSERT INTO libraries(id,name,media_type) VALUES('library','Shows','series');
          INSERT INTO library_collections VALUES('library','collection','series',0);
          INSERT INTO provider_records(id,provider,namespace,external_id,language,media_type,title,description_json) VALUES('record','tmdb','show','1','en','series','Show','{}');
          INSERT INTO enrichment_cache VALUES('anidb-hash','ed2k:fixture','null',123);
          INSERT INTO enrichment_providers VALUES('tvdb',999,1,'configuration block');")
          .execute(&mut *tx).await.unwrap();
        for state in ["done", "running", "retry", "blocked", "pending"] {
            sqlx::query("INSERT INTO library_items(id,media_type,title,title_key,singleton) VALUES(?,'series','Show','show',?)").bind(state).bind(state).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,library_item_id,description_json) VALUES(?,'collection','root',?,'Show',?,'{}')").bind(state).bind(state).bind(state).execute(&mut *tx).await.unwrap();
            sqlx::query(
                "INSERT INTO files(id,collection_id,root_id,path) VALUES(?,'collection','root',?)",
            )
            .bind(state)
            .bind(state)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title) VALUES(?,'collection',?,?,'episode','Episode')").bind(state).bind(state).bind(state).execute(&mut *tx).await.unwrap();
            sqlx::query("INSERT INTO media_parts VALUES(?,'collection',1,?)")
                .bind(state)
                .bind(state)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("INSERT INTO metadata_assignments(item_id,record_id) VALUES(?,'record')")
                .bind(state)
                .execute(&mut *tx)
                .await
                .unwrap();
            sqlx::query("UPDATE enrichment_jobs SET state=?,force=1,attempts=6,due_at=123,token='lease',lease_until=999,error='failure' WHERE item_id=? AND provider='tmdb'").bind(state).bind(state).execute(&mut *tx).await.unwrap();
        }
        // A match without physical sources and an unmatched physical copy must
        // not consume provider budget merely because the schema upgraded.
        sqlx::raw_sql("INSERT INTO library_items(id,media_type,title,title_key,singleton) VALUES('empty','series','Empty','empty','empty'),('unmatched','series','Unknown','unknown','unmatched');
          INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,library_item_id,description_json) VALUES('empty','collection','root','empty','Empty','empty','{}'),('unmatched','collection','root','unmatched','Unknown','unmatched','{}');
          INSERT INTO metadata_assignments(item_id,record_id) VALUES('empty','record');
          INSERT INTO files(id,collection_id,root_id,path) VALUES('unmatched','collection','root','unmatched');
          INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title) VALUES('unmatched','collection','unmatched','unmatched','episode','Episode');
          INSERT INTO media_parts VALUES('unmatched','collection',1,'unmatched');
          UPDATE enrichment_jobs SET state='done' WHERE item_id IN ('empty','unmatched');")
          .execute(&mut *tx).await.unwrap();
        if from >= 12 {
            // The fixture's captured claims start at generation zero, as they
            // do when upgrading from the schema before this column existed.
            sqlx::query("UPDATE enrichment_jobs SET request_generation=0")
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        s.close().await;
        let s = open(
            &path,
            Migrator::with_migrations(
                MIGRATOR
                    .iter()
                    .filter(|m| m.version <= through)
                    .cloned()
                    .collect(),
            ),
        )
        .await
        .unwrap();
        let unaffected:i64=sqlx::query_scalar("SELECT count(*) FROM enrichment_jobs WHERE item_id IN ('empty','unmatched') AND (state<>'done' OR request_generation<>0)").fetch_one(s.db.read_pool()).await.unwrap();
        assert_eq!(unaffected, 0);
        for state in ["done", "running", "retry", "blocked", "pending"] {
            let row:(String,bool,i64,i64,String,i64,String,i64)=sqlx::query_as("SELECT state,force,attempts,due_at,token,lease_until,error,request_generation FROM enrichment_jobs WHERE item_id=? AND provider='tmdb'").bind(state).fetch_one(s.db.read_pool()).await.unwrap();
            assert_eq!(
                row,
                (
                    if state == "done" { "pending" } else { state }.into(),
                    true,
                    6,
                    if state == "done" { 0 } else { 123 },
                    "lease".into(),
                    999,
                    "failure".into(),
                    expected_generation
                )
            );
        }
        assert_eq!(
            s.cache_answer("anidb-hash", "ed2k:fixture")
                .await
                .unwrap()
                .as_deref(),
            Some("null")
        );
        assert_eq!(s.provider_pause("tvdb").await.unwrap(), Some((999, true)));
        let revision: i64 = sqlx::query_scalar(
            "SELECT enrichment_revision FROM collection_items WHERE id='running'",
        )
        .fetch_one(s.db.read_pool())
        .await
        .unwrap();
        let job = EnrichmentJob {
            item_id: "running".into(),
            provider: "tmdb".into(),
            revision,
            request_generation: 0,
            token: "lease".into(),
            force: true,
            attempts: 6,
        };
        assert!(
            s.finish_enrichment(&job, &EnrichmentAnswer::default())
                .await
                .unwrap()
        );
        let state: String = sqlx::query_scalar(
            "SELECT state FROM enrichment_jobs WHERE item_id='running' AND provider='tmdb'",
        )
        .fetch_one(s.db.read_pool())
        .await
        .unwrap();
        assert_eq!(state, "pending");
        let generations:Vec<(String,String,i64)>=sqlx::query_as("SELECT item_id,provider,request_generation FROM enrichment_jobs ORDER BY item_id,provider").fetch_all(s.db.read_pool()).await.unwrap();
        let mut tx = s.db.begin().await.unwrap();
        sqlx::query("UPDATE enrichment_jobs SET state='done'")
            .execute(&mut *tx)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        s.close().await;
        let s = open(
            &path,
            Migrator::with_migrations(
                MIGRATOR
                    .iter()
                    .filter(|m| m.version <= through)
                    .cloned()
                    .collect(),
            ),
        )
        .await
        .unwrap();
        let again:Vec<(String,String,i64)>=sqlx::query_as("SELECT item_id,provider,request_generation FROM enrichment_jobs ORDER BY item_id,provider").fetch_all(s.db.read_pool()).await.unwrap();
        assert_eq!(again, generations);
        let pending: i64 =
            sqlx::query_scalar("SELECT count(*) FROM enrichment_jobs WHERE state<>'done'")
                .fetch_one(s.db.read_pool())
                .await
                .unwrap();
        assert_eq!(pending, 0);
    }

    #[tokio::test]
    async fn subtitle_upgrade_removes_completion_and_preserves_outstanding_state() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        std::fs::File::create(&path).unwrap();
        let old =
            Migrator::with_migrations(MIGRATOR.iter().filter(|m| m.version < 9).cloned().collect());
        let store = connect(&path, old).await.unwrap();
        let mut tx = store.db.begin().await.unwrap();
        sqlx::raw_sql("INSERT INTO mediahosts VALUES('host','Fixture');
            INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch) VALUES('collection','host','films','movies','epoch');
            INSERT INTO collection_roots(id,collection_id,token,path) VALUES('root','collection','root','/media');")
            .execute(&mut *tx).await.unwrap();
        for state in ["done", "running", "retry", "blocked", "pending"] {
            sqlx::query(
                "INSERT INTO files(id,collection_id,root_id,path) VALUES(?,'collection','root',?)",
            )
            .bind(state)
            .bind(state)
            .execute(&mut *tx)
            .await
            .unwrap();
            sqlx::query("INSERT INTO subtitle_jobs(file_id,kind,state,attempts,token,lease_until,host,error,due_at) VALUES(?,'text',?,4,'lease',999,'host','failure',123)")
                .bind(state).bind(state).execute(&mut *tx).await.unwrap();
        }
        tx.commit().await.unwrap();
        store.close().await;
        for _ in 0..2 {
            let store = Store::open(&path).await.unwrap();
            let states: Vec<(String, i64)> = sqlx::query_as(
                "SELECT state,count(*) FROM subtitle_jobs GROUP BY state ORDER BY state",
            )
            .fetch_all(store.db.read_pool())
            .await
            .unwrap();
            assert_eq!(
                states,
                vec![
                    ("blocked".into(), 1),
                    ("pending".into(), 1),
                    ("retry".into(), 1),
                    ("running".into(), 1)
                ]
            );
            let lease: (i64,String,i64,String,i64) = sqlx::query_as("SELECT attempts,token,lease_until,error,due_at FROM subtitle_jobs WHERE state='running'")
                .fetch_one(store.db.read_pool()).await.unwrap();
            assert_eq!(lease, (4, "lease".into(), 999, "failure".into(), 123));
            assert!(
                sqlx::query("UPDATE subtitle_jobs SET state='done'")
                    .execute(&store.db)
                    .await
                    .is_err()
            );
            store.close().await;
        }
    }

    #[tokio::test]
    async fn provider_children_upgrade_preserves_records_and_cached_answers() {
        use serde_json::json;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        std::fs::File::create(&path).unwrap();
        let old =
            Migrator::with_migrations(MIGRATOR.iter().filter(|m| m.version < 5).cloned().collect());
        let s = connect(&path, old).await.unwrap();
        let children = json!([
            {"provider_id":"ep-1", "title":"First", "season":1, "episode":2,
             "absolute":14, "disc":null, "track":null, "overview":"Story",
             "artwork":"https://example.test/still.jpg", "release_date":"2000-01-02", "rating":8.5},
            {"title":"Track", "disc":2, "track":3}
        ]);
        let description = json!({"overview":"Show", "children":children});
        let provider = json!({"provider":"fixture", "namespace":"show", "external_id":"42",
            "language":"en", "media_type":"series", "title":"Show", "year":2000,
            "description":description});
        let mut empty_provider = provider.clone();
        empty_provider["description"] = json!({"children":[]});
        let mut tx = s.db.begin().await.unwrap();
        sqlx::query("INSERT INTO provider_records VALUES('record','fixture','show','42','en','series','Show',2000,?)")
            .bind(description.to_string()).execute(&mut *tx).await.unwrap();
        // The cache also contains unrelated raw-provider payloads. Preserve them,
        // and preserve explicit empty vs missing child catalogues in typed answers.
        for (key, answer) in [
            (
                "full",
                json!({"candidates":[{"record":provider,"strength":10,"complete":true}], "local":provider}),
            ),
            (
                "empty",
                json!({"candidates":[{"record":empty_provider, "strength":0}], "local":null}),
            ),
            ("raw", json!([{"title":"A raw episode", "episode":2}])),
        ] {
            sqlx::query("INSERT INTO enrichment_cache VALUES('fixture',?,?,123)")
                .bind(key)
                .bind(answer.to_string())
                .execute(&mut *tx)
                .await
                .unwrap();
        }
        tx.commit().await.unwrap();
        s.close().await;
        for _ in 0..2 {
            let s = Store::open(&path).await.unwrap();
            let record = s.provider_record("record").await.unwrap();
            let child = &record.children.as_ref().unwrap()[0];
            assert_eq!(child.provider_id.as_deref(), Some("ep-1"));
            assert_eq!(child.position.season, Some(1));
            assert_eq!(child.position.episode, Some(2));
            assert_eq!(child.position.absolute, Some(14));
            assert_eq!(
                child.description.artwork.as_ref().unwrap(),
                &["https://example.test/still.jpg"]
            );
            assert_eq!(child.description.overview.as_deref(), Some("Story"));
            assert_eq!(
                child.description.release_date.as_deref(),
                Some("2000-01-02")
            );
            assert_eq!(child.description.rating, Some(8.5));
            assert_eq!(record.children.as_ref().unwrap()[1].position.track, Some(3));
            assert_eq!(record.description.overview.as_deref(), Some("Show"));
            assert!(
                serde_json::to_value(&record.description)
                    .unwrap()
                    .get("children")
                    .is_none()
            );
            let cached: crate::EnrichmentAnswer =
                serde_json::from_str(&s.cache_answer("fixture", "full").await.unwrap().unwrap())
                    .unwrap();
            assert_eq!(cached.candidates[0].record.children, record.children);
            assert_eq!(cached.local.unwrap().children, record.children);
            assert_eq!(cached.candidates[0].strength, 10);
            let cached: crate::EnrichmentAnswer =
                serde_json::from_str(&s.cache_answer("fixture", "empty").await.unwrap().unwrap())
                    .unwrap();
            assert_eq!(cached.candidates[0].record.children, Some(vec![]));
            let raw: serde_json::Value =
                serde_json::from_str(&s.cache_answer("fixture", "raw").await.unwrap().unwrap())
                    .unwrap();
            assert_eq!(raw, json!([{"title":"A raw episode", "episode":2}]));
            let updated: i64 =
                sqlx::query_scalar("SELECT updated_at FROM enrichment_cache WHERE question='full'")
                    .fetch_one(s.db.read_pool())
                    .await
                    .unwrap();
            assert_eq!(updated, 123);
            s.close().await;
        }
    }

    #[tokio::test]
    async fn episode_table_rename_preserves_coverage_and_cascade() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        std::fs::File::create(&path).unwrap();
        let old =
            Migrator::with_migrations(MIGRATOR.iter().filter(|m| m.version < 4).cloned().collect());
        let s = connect(&path, old).await.unwrap();
        let mut tx = s.db.begin().await.unwrap();
        sqlx::raw_sql("INSERT INTO mediahosts VALUES('host','Host');
            INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch) VALUES('col','host','shows','series','epoch');
            INSERT INTO collection_roots(id,collection_id,token,path) VALUES('root','col','root','/shows');
            INSERT INTO library_items VALUES('show','series','Show','show',2000,'');
            INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,library_item_id,description_json)
                VALUES('copy','col','root','Show','Show','show','{}');
            INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title)
                VALUES('entry','col','copy','combined','episode','Combined');
            INSERT INTO entry_episodes VALUES('entry',1,'season',1,3,4),('entry',2,'absolute',NULL,123,NULL);")
            .execute(&mut *tx).await.unwrap();
        tx.commit().await.unwrap();
        s.close().await;

        for _ in 0..2 {
            let s = Store::open(&path).await.unwrap();
            let spans: Vec<(String, Option<i64>, i64, Option<i64>)> = sqlx::query_as(
                "SELECT numbering,season,episode,episode_end FROM media_entry_episodes ORDER BY ordinal",
            ).fetch_all(s.db.read_pool()).await.unwrap();
            assert_eq!(
                spans,
                vec![
                    ("season".into(), Some(1), 3, Some(4)),
                    ("absolute".into(), None, 123, None)
                ]
            );
            s.close().await;
        }
        let s = Store::open(&path).await.unwrap();
        let mut tx = s.db.begin().await.unwrap();
        sqlx::query("DELETE FROM media_entries WHERE id='entry'")
            .execute(&mut *tx)
            .await
            .unwrap();
        let count: i64 = sqlx::query_scalar("SELECT count(*) FROM media_entry_episodes")
            .fetch_one(&mut *tx)
            .await
            .unwrap();
        assert_eq!(count, 0);
        tx.commit().await.unwrap();
        s.close().await;
    }

    #[tokio::test]
    async fn pending_migrations_apply_once_before_store_is_exposed() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        let s = Store::create(&path).await.unwrap();
        s.put_mediahost("host", "Keep this host").await.unwrap();
        let library = s
            .create_library("Keep this library", MediaType::Movies, &[])
            .await
            .unwrap();
        s.close().await;
        let sql = "ALTER TABLE mediahosts ADD COLUMN migration_note TEXT NOT NULL DEFAULT 'preserved';
            CREATE TABLE migration_probe(value TEXT); INSERT INTO migration_probe VALUES('applied once');";
        for _ in 0..2 {
            let s = open(&path, upgrade(sql)).await.unwrap();
            assert_eq!(s.libraries().await.unwrap()[0].id, library);
            let host: (String, String) =
                sqlx::query_as("SELECT name,migration_note FROM mediahosts WHERE id='host'")
                    .fetch_one(s.db.read_pool())
                    .await
                    .unwrap();
            assert_eq!(host, ("Keep this host".into(), "preserved".into()));
            s.close().await;
        }
        let mut db = reader(&path).await;
        let history: Vec<(i64, bool)> =
            sqlx::query_as("SELECT version,success FROM _sqlx_migrations ORDER BY version")
                .fetch_all(&mut db)
                .await
                .unwrap();
        let expected: Vec<_> = MIGRATOR
            .iter()
            .map(|m| (m.version, true))
            .chain([(upgrade_version(), true)])
            .collect();
        assert_eq!(history, expected);
        let rows: Vec<String> = sqlx::query_scalar("SELECT value FROM migration_probe")
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert_eq!(rows, ["applied once"]);
    }

    #[tokio::test]
    async fn failed_migration_rolls_back_schema_and_history_and_can_retry() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        let s = Store::create(&path).await.unwrap();
        s.put_mediahost("host", "Keep").await.unwrap();
        s.close().await;
        let sql = "CREATE TABLE migration_probe(value TEXT); INSERT INTO migration_probe SELECT value FROM upgrade_input;";
        let error = open(&path, upgrade(sql)).await.err().unwrap();
        assert!(matches!(
            error.downcast_ref::<MigrateError>(),
            Some(MigrateError::ExecuteMigration(_, version)) if *version == upgrade_version()
        ));
        let mut db = reader(&path).await;
        assert!(
            sqlx::query("SELECT value FROM migration_probe")
                .fetch_all(&mut db)
                .await
                .is_err()
        );
        let versions: Vec<i64> = sqlx::query_scalar("SELECT version FROM _sqlx_migrations")
            .fetch_all(&mut db)
            .await
            .unwrap();
        assert_eq!(
            versions,
            MIGRATOR.iter().map(|m| m.version).collect::<Vec<_>>()
        );
        db.close().await.unwrap();
        // Supply the missing test input; retry exactly the same migration SQL.
        let mut writer =
            sqlx::SqliteConnection::connect_with(&SqliteConnectOptions::new().filename(&path))
                .await
                .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE upgrade_input(value TEXT); INSERT INTO upgrade_input VALUES('ready')",
        )
        .execute(&mut writer)
        .await
        .unwrap();
        writer.close().await.unwrap();
        let s = open(&path, upgrade(sql)).await.unwrap();
        let value: String = sqlx::query_scalar("SELECT value FROM migration_probe")
            .fetch_one(s.db.read_pool())
            .await
            .unwrap();
        assert_eq!(value, "ready");
        let host: String = sqlx::query_scalar("SELECT name FROM mediahosts WHERE id='host'")
            .fetch_one(s.db.read_pool())
            .await
            .unwrap();
        assert_eq!(host, "Keep");
        s.close().await;
    }

    #[tokio::test]
    async fn newer_and_modified_histories_are_rejected_without_rewriting_them() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mediadb.db");
        Store::create(&path).await.unwrap().close().await;
        let sql = "CREATE TABLE migration_probe(value TEXT);";
        open(&path, upgrade(sql)).await.unwrap().close().await;
        let before = std::fs::read(&path).unwrap();
        let error = Store::open(&path).await.err().unwrap();
        assert!(matches!(
            error.downcast_ref::<MigrateError>(),
            Some(MigrateError::VersionMissing(version)) if *version == upgrade_version()
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
        let error = open(&path, upgrade("CREATE TABLE changed_probe(value TEXT);"))
            .await
            .err()
            .unwrap();
        assert!(matches!(
            error.downcast_ref::<MigrateError>(),
            Some(MigrateError::VersionMismatch(version)) if *version == upgrade_version()
        ));
        assert_eq!(before, std::fs::read(&path).unwrap());
        open(&path, upgrade(sql)).await.unwrap().close().await;
    }

    #[tokio::test]
    async fn a_hub_migration_history_and_legacy_or_missing_files_are_not_adopted() {
        let dir = tempfile::tempdir().unwrap();
        let hub = dir.path().join("hub.db");
        let mut db = sqlx::SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&hub)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        let other = Migrator::with_migrations(vec![Migration::new(
            1,
            "hub users".into(),
            MigrationType::Simple,
            "CREATE TABLE users(name TEXT); INSERT INTO users VALUES('keep');".into_sql_str(),
            false,
        )]);
        other.run_direct(None, &mut db, false).await.unwrap();
        db.close().await.unwrap();
        let before = std::fs::read(&hub).unwrap();
        assert!(Store::open(&hub).await.is_err());
        assert!(Store::create(&hub).await.is_err());
        assert_eq!(before, std::fs::read(&hub).unwrap());
        let legacy = dir.path().join("legacy.db");
        let mut db = sqlx::SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&legacy)
                .create_if_missing(true),
        )
        .await
        .unwrap();
        sqlx::raw_sql(
            "CREATE TABLE schema_version(version INTEGER); INSERT INTO schema_version VALUES(1)",
        )
        .execute(&mut db)
        .await
        .unwrap();
        db.close().await.unwrap();
        let before = std::fs::read(&legacy).unwrap();
        assert!(Store::open(&legacy).await.is_err());
        assert_eq!(before, std::fs::read(&legacy).unwrap());
        let missing = dir.path().join("missing.db");
        assert!(Store::open(&missing).await.is_err());
        assert!(!missing.exists());
    }
}
