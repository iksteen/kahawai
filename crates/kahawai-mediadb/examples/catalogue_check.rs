//! Runnable, separate-process persistence proof and reproducible scale fixture.
#[path = "../tests/common/mod.rs"]
mod common;
use anyhow::{Context, Result, ensure};
use kahawai_mediadb::*;
use sqlx::{Connection, Row};
use std::path::Path;

#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().collect();
    let mode = args
        .get(1)
        .context("usage: catalogue_check create|migrate|seed|verify|archive|verify-archive|resurrect|verify-restored|scale DATABASE")?;
    let path = Path::new(args.get(2).context("missing database path")?);
    match mode.as_str() {
        "create" | "migrate" => {
            let s = if mode == "create" {
                Store::create(path).await?
            } else {
                Store::open(path).await?
            };
            s.close().await;
            verify_migrations(path).await?;
        }
        "seed" => seed(path).await?,
        "verify" => verify(path).await?,
        "archive" => archive(path).await?,
        "verify-archive" => verify_lifecycle(path, true).await?,
        "resurrect" => resurrect(path).await?,
        "verify-restored" => verify_lifecycle(path, false).await?,
        "scale" => scale(path).await?,
        _ => anyhow::bail!("unknown mode"),
    }
    Ok(())
}
async fn seed(path: &Path) -> Result<()> {
    let s = Store::create(path).await?;
    s.put_mediahost("host", "Persistence fixture").await?;
    let c = common::collection(
        &s,
        "fixture",
        MediaType::Movies,
        &["Film.2000.CD1.mkv", "Film.2000.CD2.mkv", "Other.2001.mkv"],
    )
    .await;
    let items = s.collection_items(&c).await?;
    let film = items
        .iter()
        .find(|i| i.detected.title == "Film")
        .context("missing film")?;
    let mut p = common::record(
        "tmdb",
        "fixture",
        "Assigned film",
        Some(2002),
        MediaType::Movies,
    );
    p.description.overview = Some("Durable description".into());
    let record = s.put_provider_record(&p).await?;
    s.assign_metadata(&film.id, Some(&record)).await?;
    s.create_library("Persistence fixture", MediaType::Movies, &[c])
        .await?;
    s.close().await;
    let ids = stored_ids(path).await?;
    std::fs::write(
        path.with_extension("identities.json"),
        serde_json::to_vec(&ids)?,
    )?;
    println!("seed committed and database closed: {}", path.display());
    Ok(())
}
async fn verify(path: &Path) -> Result<()> {
    // Read the actual rows independently, then exercise the public operations.
    let mut c = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true),
    )
    .await?;
    verify_migrations(path).await?;
    let collection: String =
        sqlx::query_scalar("SELECT id FROM collections WHERE remote_id='fixture'")
            .fetch_one(&mut c)
            .await?;
    let library: String =
        sqlx::query_scalar("SELECT id FROM libraries WHERE name='Persistence fixture'")
            .fetch_one(&mut c)
            .await?;
    let assignment: String = sqlx::query_scalar("SELECT item_id FROM metadata_assignments")
        .fetch_one(&mut c)
        .await?;
    let parts=sqlx::query("SELECT ordinal FROM media_parts p JOIN media_entries e ON e.id=p.entry_id WHERE e.item_id=? ORDER BY ordinal").bind(&assignment).fetch_all(&mut c).await?;
    ensure!(
        parts
            .iter()
            .map(|p| p.get::<i64, _>("ordinal"))
            .collect::<Vec<_>>()
            == [1, 2],
        "persisted parts changed"
    );
    c.close().await?;
    let s = Store::open(path).await?;
    ensure!(
        s.collections("host").await?[0].id == collection,
        "collection cannot be rediscovered"
    );
    let libraries = s.libraries().await?;
    ensure!(
        libraries.len() == 1
            && libraries[0].id == library
            && libraries[0].collection_ids == [collection.clone()],
        "library composition did not persist"
    );
    ensure!(
        s.roots(&collection).await?[0].active,
        "root did not persist"
    );
    let item = s
        .collection_items(&collection)
        .await?
        .into_iter()
        .find(|item| item.id == assignment)
        .context("missing assigned occurrence")?;
    ensure!(
        s.provider_record(
            item.selected_record
                .as_deref()
                .context("missing provider assignment")?
        )
        .await?
        .external_id
            == "fixture",
        "provider record did not persist"
    );
    ensure!(
        s.catalogue_cursor(&collection).await?.version == 3,
        "cursor did not persist"
    );
    let page = s.browse(&library, 0, 100).await?;
    ensure!(page.len() == 2, "wrong persisted groups");
    let movie = page
        .iter()
        .find(|g| g.representative_id == assignment)
        .context("assignment disappeared")?;
    ensure!(
        movie.title == "Assigned film" && movie.year == Some(2002),
        "wrong assigned identity"
    );
    ensure!(
        movie.metadata.description.overview.as_deref() == Some("Durable description"),
        "description did not persist"
    );
    ensure!(s.files(&collection).await?.len() == 3, "source loss");
    s.close().await;
    println!(
        "verified in a new process: schema, cursor, assignment, description, ordered parts, files, browse"
    );
    Ok(())
}
async fn verify_migrations(path: &Path) -> Result<()> {
    let mut c = reader(path).await?;
    let rows =
        sqlx::query("SELECT version,checksum,success FROM _sqlx_migrations ORDER BY version")
            .fetch_all(&mut c)
            .await?;
    let expected = sqlx::migrate!("./migrations");
    ensure!(
        rows.len() == expected.iter().len(),
        "missing or unknown migration history"
    );
    for (row, migration) in rows.iter().zip(expected.iter()) {
        ensure!(
            row.get::<i64, _>("version") == migration.version
                && row.get::<bool, _>("success")
                && row.get::<Vec<u8>, _>("checksum").as_slice() == migration.checksum.as_ref(),
            "migration history differs from embedded migrations"
        );
    }
    println!(
        "verified migration history through version {}: {}",
        rows.last()
            .context("empty migration history")?
            .get::<i64, _>("version"),
        path.display()
    );
    c.close().await?;
    Ok(())
}
async fn reader(path: &Path) -> Result<sqlx::SqliteConnection> {
    Ok(sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .read_only(true),
    )
    .await?)
}
async fn stored_ids(path: &Path) -> Result<Vec<String>> {
    let mut c = reader(path).await?;
    Ok(
        sqlx::query_scalar("SELECT id FROM library_items ORDER BY id")
            .fetch_all(&mut c)
            .await?,
    )
}
async fn archive(path: &Path) -> Result<()> {
    let s = Store::open(path).await?;
    let collection = s.collections("host").await?.remove(0).id;
    s.remove_collection(&collection).await?;
    s.close().await;
    println!("last copies removed and database closed");
    Ok(())
}
async fn resurrect(path: &Path) -> Result<()> {
    let s = Store::open(path).await?;
    // Current detected identities bring back all three rows, without restoring
    // the deleted copy's old primary assignment or relying on its old ID/path.
    let c = common::collection(
        &s,
        "fixture",
        MediaType::Movies,
        &[
            "Film.2000.CD1.mkv",
            "Film.2000.CD2.mkv",
            "Other.2001.mkv",
            "Assigned.film.2002.mkv",
        ],
    )
    .await;
    let library = s.libraries().await?.remove(0).id;
    s.set_library_collections(&library, &[c]).await?;
    s.close().await;
    println!("current identities reimported and database closed");
    Ok(())
}
async fn verify_lifecycle(path: &Path, archived: bool) -> Result<()> {
    let saved: Vec<String> =
        serde_json::from_slice(&std::fs::read(path.with_extension("identities.json"))?)?;
    ensure!(
        saved.len() == 3 && stored_ids(path).await? == saved,
        "persistent library IDs changed"
    );
    let mut c = reader(path).await?;
    let assignments: i64 = sqlx::query_scalar("SELECT count(*) FROM metadata_assignments")
        .fetch_one(&mut c)
        .await?;
    ensure!(assignments == 0, "deleted metadata assignment was restored");
    let provider_count: i64 = sqlx::query_scalar("SELECT count(*) FROM provider_records")
        .fetch_one(&mut c)
        .await?;
    ensure!(provider_count == 1, "provider evidence was lost");
    let copies: i64 = sqlx::query_scalar("SELECT count(*) FROM collection_items")
        .fetch_one(&mut c)
        .await?;
    let files: i64 = sqlx::query_scalar("SELECT count(*) FROM files")
        .fetch_one(&mut c)
        .await?;
    ensure!(copies == if archived { 0 } else { 3 }, "wrong copy count");
    ensure!(files == if archived { 0 } else { 4 }, "wrong source count");
    let empty: i64 = sqlx::query_scalar("SELECT count(*) FROM library_items w WHERE NOT EXISTS(SELECT 1 FROM collection_items i WHERE i.library_item_id=w.id)").fetch_one(&mut c).await?;
    ensure!(
        empty == if archived { 3 } else { 0 },
        "wrong derived archival state"
    );
    c.close().await?;
    let s = Store::open(path).await?;
    for id in saved {
        ensure!(
            s.library_item_record(&id).await?.archived == archived,
            "public archival state differs"
        );
    }
    let library = s.libraries().await?.remove(0).id;
    ensure!(
        s.browse(&library, 0, 100).await?.len() == if archived { 0 } else { 3 },
        "wrong visible item count"
    );
    s.close().await;
    println!(
        "verified in a new process: unchanged IDs, derived archival={archived}, sources, browse, no restored assignments"
    );
    Ok(())
}
/// How often each page is timed; the worst is the verdict. A pool hands out its
/// readers in turn, and one timing says nothing about the others: a cache too
/// small for the query left two of three readers eight times slower for good.
const RUNS: usize = 9;

async fn scale(path: &Path) -> Result<()> {
    let s = Store::create(path).await?;
    s.close().await;
    // Synthetic relational fixture: 50k title occurrences (half provider-assigned) and 250k physical
    // files, five parts each, plus 50k interleaved archived identities. Import correctness is covered by seed/verify and
    // integration tests; direct seeding keeps this a browse benchmark.
    let mut c = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .foreign_keys(true),
    )
    .await?;
    let mut tx = c.begin().await?;
    sqlx::raw_sql("INSERT INTO mediahosts VALUES('scale','Scale');
        INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch,version) VALUES('scale','scale','scale','movies','scale',250000);
        INSERT INTO collection_roots VALUES('scale','scale','scale','/scale',1);
        INSERT INTO libraries VALUES('scale','Scale','movies'); INSERT INTO library_collections VALUES('scale','scale','movies',0);
        WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<50000)
        INSERT INTO library_items(id,media_type,title,title_key,year,singleton)
        SELECT 'w'||x,'movies',printf('Movie %06d',x),printf('movie %06d',x),2000,'' FROM n;
        INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,year,library_item_id,description_json)
        SELECT 'i'||substr(id,2),'scale','scale','copy'||id,title,year,id,'{}' FROM library_items;
        INSERT INTO provider_records(id,provider,namespace,external_id,language,media_type,title,year,description_json)
        SELECT 'p'||id,'tmdb','movie',id,'en','movies',title,year,'{\"overview\":\"Provider description\"}'
        FROM collection_items WHERE CAST(substr(id,2) AS INTEGER)%2=0;
        INSERT INTO metadata_assignments(item_id,record_id) SELECT substr(id,2),id FROM provider_records;
        INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title)
        SELECT 'e'||id,'scale',id,occurrence,'movie',title FROM collection_items;
        WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<250000)
        INSERT INTO files(id,collection_id,root_id,path,version,size,mtime,media_json)
        SELECT 'f'||x,'scale','scale','file'||x,1,123,456,'{}' FROM n;
        WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<250000)
        INSERT INTO media_parts SELECT 'ei'||(((x-1)/5)+1),'scale',((x-1)%5)+1,'f'||x FROM n;
        INSERT INTO library_items(id,media_type,title,title_key,year,singleton)
        SELECT 'archived-'||id,media_type,title||' archived',title_key||' archived',year,'' FROM library_items;").execute(&mut *tx).await?;
    tx.commit().await?;
    let counts: (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM library_items),
            (SELECT count(*) FROM collection_items),
            (SELECT count(*) FROM files),
            (SELECT count(*) FROM metadata_assignments)",
    )
    .fetch_one(&mut c)
    .await?;
    ensure!(
        counts == (100_000, 50_000, 250_000, 25_000),
        "wrong scale fixture counts: {counts:?}"
    );
    c.close().await?;
    let s = Store::open(path).await?;
    for offset in [0, 25000, 49900] {
        let mut runs = Vec::new();
        for _ in 0..RUNS {
            let started = std::time::Instant::now();
            let page = s.browse("scale", offset, 100).await?;
            runs.push(started.elapsed().as_millis());
            ensure!(page.len() == 100, "wrong scale page count");
            for (position, item) in page.iter().enumerate() {
                ensure!(
                    item.id == format!("w{}", offset as usize + position + 1)
                        && item.copy_ids.len() == 1,
                    "wrong scale page membership"
                );
            }
        }
        println!(
            "50k active + 50k archived items / 25k assignments / 250k files: offset {offset}, 100 results, {runs:?} ms",
        );
        let worst = runs.into_iter().max().unwrap_or_default();
        ensure!(
            worst <= 200,
            "browse exceeded the 200 ms target: {worst} ms"
        );
    }
    s.close().await;
    watched_series(path).await?;
    track_search(path).await
}

/// A page of series with whether each is watched, against the same target
/// (NFR-1), at the largest page the API gives. The state is worked out from the
/// episodes on the page, so what matters is how many those are and not how many
/// the library holds: 50k series of five, and as the adversarial case 50k
/// episodes in 250 series of two hundred, where one page reads most of the
/// library. Everything is watched, because a series nobody started costs nothing.
/// The IDs are shaped like the real ones, for a hub to serve this database too.
async fn watched_series(path: &Path) -> Result<()> {
    let mut c = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .foreign_keys(true),
    )
    .await?;
    let shapes = [("wide", 50_000, 5), ("deep", 250, 200)];
    let mut tx = c.begin().await?;
    for (name, series, episodes) in shapes {
        let id = |kind: &str| format!("'01{kind}{}'||printf('%020d',x)", name[..1].to_uppercase());
        let (work, copy, entry) = (id("AAA"), id("BBB"), id("CCC"));
        let of = format!("((x-1)/{episodes}+1)");
        let copy_of = copy.replace("',x)", &format!("',{of})"));
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!("
            INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch,version) VALUES('{name}','scale','{name}','series','scale',1);
            INSERT INTO collection_roots VALUES('root-{name}','{name}','{name}','/{name}',1);
            INSERT INTO libraries VALUES('{name}','{name}','series'); INSERT INTO library_collections VALUES('{name}','{name}','series',0);
            WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<{series})
            INSERT INTO library_items(id,media_type,title,title_key,year,singleton)
            SELECT {work},'series',printf('{name} %06d',x),printf('{name} %06d',x),2000,'' FROM n;
            WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<{series})
            INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,year,library_item_id,description_json)
            SELECT {copy},'{name}','root-{name}','copy'||x,printf('{name} %06d',x),2000,{work},'{{}}' FROM n;
            WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<{series}*{episodes})
            INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title)
            SELECT {entry},'{name}',{copy_of},'e'||x,'episode','Episode '||x FROM n;
            WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<{series}*{episodes})
            INSERT INTO media_entry_episodes(entry_id,ordinal,numbering,season,episode)
            SELECT {entry},1,'season',(x-1)%{episodes}/25+1,(x-1)%{episodes}%25+1 FROM n;"))).execute(&mut *tx).await?;
    }
    tx.commit().await?;
    c.close().await?;
    let s = Store::open(path).await?;
    let mut misses = Vec::new();
    for (library, series, episodes) in shapes {
        for offset in [0, series / 2, series - 200] {
            let mut runs = Vec::new();
            for _ in 0..RUNS {
                let started = std::time::Instant::now();
                let page = s
                    .browse_page(library, offset, 200, "", "title", None)
                    .await?
                    .0;
                let listed = started.elapsed();
                ensure!(page.len() as u32 == 200.min(series - offset), "wrong page");
                let mut played: std::collections::BTreeMap<_, _> = page
                    .iter()
                    .map(|item| {
                        let all: std::collections::BTreeSet<_> = (0..episodes)
                            .map(|n: u32| (Some(n / 25 + 1), n % 25 + 1))
                            .collect();
                        (item.id.clone(), all)
                    })
                    .collect();
                // One is short of its last episode, so the answer is looked at.
                let short = page[page.len() / 2].id.clone();
                played.get_mut(&short).context("series")?.pop_last();
                let started = std::time::Instant::now();
                let finished = s.finished_series(library, &played).await?;
                let judged = started.elapsed();
                ensure!(
                    finished.len() == page.len() - 1 && !finished.contains(&short),
                    "wrong finished series"
                );
                runs.push((listed.as_millis(), judged.as_millis()));
            }
            println!(
                "{series} series of {episodes}, all watched: offset {offset} limit 200, page + state {runs:?} ms"
            );
            let worst = runs.iter().map(|(a, b)| a + b).max().unwrap_or_default();
            if worst > 200 {
                misses.push(format!("{library} offset {offset}: {worst} ms"));
            }
        }
    }
    s.close().await;
    ensure!(
        misses.is_empty(),
        "watched series exceeded the 200 ms target: {misses:?}"
    );
    Ok(())
}

/// Song search against the same 200 ms target (NFR-1), at NFR-1's 50k and at
/// 250k tracks — ten per album, the shape of a real collection. Two
/// collections (5k and 20k albums) back two libraries: one over the first, one
/// over both. A substring match cannot use an index, so every needle scans the
/// library's tracks: "song" is the adversarial one (it matches every track, so
/// the grouping and the count see everything), a full title the rare one, and
/// "zzz" matches nothing. Titles are scrambled against insertion order (7919 is
/// coprime to both collection sizes, so each is a permutation): stored in title
/// order, the sorter got presorted input and flattered every ascending page.
/// Every case is printed before any is judged.
async fn track_search(path: &Path) -> Result<()> {
    let mut c = sqlx::SqliteConnection::connect_with(
        &sqlx::sqlite::SqliteConnectOptions::new()
            .filename(path)
            .foreign_keys(true),
    )
    .await?;
    let mut tx = c.begin().await?;
    sqlx::raw_sql("INSERT INTO collections(id,mediahost_id,remote_id,media_type,epoch,version) VALUES
            ('songs-a','scale','songs-a','music','scale',1),('songs-b','scale','songs-b','music','scale',1);
        INSERT INTO collection_roots VALUES('root-a','songs-a','songs-a','/a',1),('root-b','songs-b','songs-b','/b',1);
        INSERT INTO libraries VALUES('music50k','Music 50k','music'),('music250k','Music 250k','music');
        INSERT INTO library_collections VALUES('music50k','songs-a','music',0),('music250k','songs-a','music',0),('music250k','songs-b','music',1);
        WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<25000)
        INSERT INTO library_items(id,media_type,title,title_key,year,singleton)
        SELECT 'a'||x,'music',printf('Album %05d',x),printf('album %05d',x),2000,'a'||x FROM n;
        INSERT INTO collection_items(id,collection_id,root_id,occurrence,title,year,library_item_id,artist,description_json)
        SELECT 'c'||substr(id,2),
            CASE WHEN CAST(substr(id,2) AS INTEGER)<=5000 THEN 'songs-a' ELSE 'songs-b' END,
            CASE WHEN CAST(substr(id,2) AS INTEGER)<=5000 THEN 'root-a' ELSE 'root-b' END,
            'occ'||id,title,year,id,printf('Artist %04d',CAST(substr(id,2) AS INTEGER)%2000),'{}'
        FROM library_items WHERE media_type='music';
        WITH RECURSIVE n(x) AS(VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<250000)
        INSERT INTO media_entries(id,collection_id,item_id,occurrence,kind,title,disc,track)
        SELECT 'e'||x,CASE WHEN x<=50000 THEN 'songs-a' ELSE 'songs-b' END,'c'||(((x-1)/10)+1),'t'||x,'track',
            printf('Song %06d',CASE WHEN x<=50000 THEN (x*7919)%50000 ELSE 50000+((x*7919)%200000) END),
            1,((x-1)%10)+1 FROM n;").execute(&mut *tx).await?;
    tx.commit().await?;
    c.close().await?;
    let s = Store::open(path).await?;
    let mut misses = Vec::new();
    for (library, size) in [("music50k", 50_000), ("music250k", 250_000)] {
        for (needle, expected) in [("song", size), ("Song 012345", 1), ("zzz", 0)] {
            for (offset, limit) in [(0, 5), (0, 100), (size / 2, 100), (size * 4 / 5, 100)] {
                let started = std::time::Instant::now();
                let hits = s.search_tracks(library, needle, offset, limit).await?;
                let elapsed = started.elapsed();
                ensure!(
                    hits.total == expected,
                    "wrong track total for {needle:?} in {library}: {}",
                    hits.total
                );
                println!(
                    "{size} tracks: {needle:?} offset {offset} limit {limit}, {} of {} hits, {} ms",
                    hits.tracks.len(),
                    hits.total,
                    elapsed.as_millis()
                );
                if elapsed > std::time::Duration::from_millis(200) {
                    misses.push(format!(
                        "{size} tracks {needle:?} offset {offset}: {elapsed:?}"
                    ));
                }
            }
        }
    }
    s.close().await;
    ensure!(
        misses.is_empty(),
        "track search exceeded the 200 ms target: {misses:?}"
    );
    Ok(())
}
