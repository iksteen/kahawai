//! `GET …/items/{track}/audio` against a real mediahost and a real FLAC
//! (HUB-19): what is delivered, in which ranges, to whom, and what happens
//! when it cannot be.

mod common;

use std::path::Path;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use common::{Harness, body_bytes, harness_with, json_body};
use kahawai_hub::sessions::Sessions;
use tower::ServiceExt;

/// About ten seconds of tagged 44.1 kHz noise.
fn flac(path: &Path) {
    kahawai_media::testutil::render_flac(path, 430);
}

/// The same length again, as a 256 kbit/s MP3.
fn mp3(path: &Path) {
    let encode = "lamemp3enc target=bitrate cbr=true bitrate=256 ! id3v2mux";
    kahawai_media::testutil::render_track(path, 430, encode);
}

fn sessions() -> Sessions {
    Sessions::new(tempfile::tempdir().unwrap().keep())
}

struct Got {
    status: StatusCode,
    headers: axum::http::HeaderMap,
    body: Vec<u8>,
}

impl Got {
    fn header(&self, name: &str) -> &str {
        self.headers.get(name).map_or("", |v| v.to_str().unwrap())
    }
    fn code(&self) -> String {
        let v: serde_json::Value = serde_json::from_slice(&self.body).unwrap();
        v["code"].as_str().unwrap().into()
    }
}

struct Music {
    h: Harness,
    url: String,
}

impl Music {
    async fn new(sessions: Sessions) -> Self {
        Self::with("Band/Record/01 One.flac", flac, sessions).await
    }

    async fn with(path: &str, make: fn(&Path), sessions: Sessions) -> Self {
        let h = harness_with("music", path, make, sessions).await;
        let resp = h
            .api
            .clone()
            .oneshot(
                Request::get(format!(
                    "/api/v1/catalogue/libraries/{}/items/{}/children",
                    h.library_id, h.item_id
                ))
                .header("authorization", &h.bearer)
                .body(Body::empty())
                .unwrap(),
            )
            .await
            .unwrap();
        let children = json_body(resp).await;
        let track = children["children"][0]["id"]
            .as_str()
            .unwrap_or_else(|| panic!("no track in {children}"));
        let url = format!(
            "/api/v1/catalogue/libraries/{}/items/{track}/audio",
            h.library_id
        );
        Self { h, url }
    }

    async fn get_as(&self, bearer: &str, query: &str, extra: &[(&str, &str)]) -> Got {
        let mut request =
            Request::get(format!("{}{query}", self.url)).header("authorization", bearer);
        for (name, value) in extra {
            request = request.header(*name, *value);
        }
        let resp = self
            .h
            .api
            .clone()
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        Got {
            status: resp.status(),
            headers: resp.headers().clone(),
            body: body_bytes(resp).await,
        }
    }

    async fn get(&self, query: &str, extra: &[(&str, &str)]) -> Got {
        self.get_as(&self.h.bearer, query, extra).await
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_track_is_one_seekable_file_at_the_chosen_quality() {
    let m = Music::new(sessions()).await;

    let original = m.get("", &[]).await;
    assert_eq!(original.status, StatusCode::OK);
    assert!(original.body.starts_with(b"fLaC"));
    assert_eq!(original.header("content-type"), "audio/flac");
    assert_eq!(original.header("x-kahawai-audio"), "original");
    let part = m.get("?quality=original", &[("range", "bytes=4-9")]).await;
    assert_eq!(part.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(part.body, original.body[4..10]);

    // The tail first: a seek may land anywhere, rendered or not.
    let tail = m.get("?quality=192", &[("range", "bytes=-1000")]).await;
    assert_eq!(tail.status, StatusCode::PARTIAL_CONTENT);
    assert_eq!(tail.header("x-kahawai-audio"), "opus-192");
    let opus = m.get("?quality=192", &[]).await;
    assert_eq!(opus.status, StatusCode::OK);
    assert_eq!(opus.header("content-type"), "audio/mp4");
    assert_eq!(opus.header("accept-ranges"), "bytes");
    assert_eq!(
        opus.header("content-length"),
        opus.body.len().to_string(),
        "the length stated before the encode is the length sent"
    );
    assert_eq!(tail.body, opus.body[opus.body.len() - 1000..]);
    let saved = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(saved.path(), &opus.body).unwrap();
    let info = kahawai_media::discover(saved.path(), Duration::from_secs(10)).unwrap();
    assert_eq!(info.audio[0].codec, "opus");
    assert!(
        info.duration_ms
            .unwrap()
            .abs_diff(430 * 1024 * 1000 / 44_100)
            <= 1
    );

    let small = m.get("?quality=96&download=true", &[]).await;
    assert_eq!(small.header("x-kahawai-audio"), "opus-96");
    assert!(small.body.len() < opus.body.len() * 6 / 10);
    assert_ne!(small.header("etag"), opus.header("etag"));

    // A copy of one quality is not resumed with the tail of another.
    let etag = small.header("etag").to_owned();
    let range = ("range", "bytes=10-19");
    let same = m.get("?quality=96", &[range, ("if-range", &etag)]).await;
    assert_eq!(same.status, StatusCode::PARTIAL_CONTENT);
    let other = m.get("?quality=192", &[range, ("if-range", &etag)]).await;
    assert_eq!(other.status, StatusCode::OK);
    assert_eq!(other.body, opus.body);

    let past = m.get("?quality=96", &[("range", "bytes=99999999-")]).await;
    assert_eq!(past.status, StatusCode::RANGE_NOT_SATISFIABLE);
    let bad = m.get("?quality=191", &[]).await;
    assert_eq!(bad.status, StatusCode::BAD_REQUEST);

    // The account's own cap binds the original too.
    sqlx::query(
        "INSERT INTO user_prefs(user_id,scope,key,value)
         SELECT id,'','bandwidth_kbps','200' FROM users",
    )
    .execute(&m.h.db)
    .await
    .unwrap();
    let capped = m.get("?quality=original", &[]).await;
    assert_eq!(capped.header("x-kahawai-audio"), "opus-192");
    assert_eq!(
        capped.body, opus.body,
        "and shares the render already there"
    );

    // And is not exceeded where nothing fits under it.
    sqlx::query("UPDATE user_prefs SET value='64' WHERE key='bandwidth_kbps'")
        .execute(&m.h.db)
        .await
        .unwrap();
    for quality in ["original", "96"] {
        let refused = m.get(&format!("?quality={quality}"), &[]).await;
        assert_eq!(refused.status, StatusCode::CONFLICT);
        assert_eq!(refused.code(), "bandwidth_cap");
    }
}

/// A cap holds the file that is sent and not just the audio in it, at every
/// step of the ladder and one to either side.
#[tokio::test(flavor = "multi_thread")]
async fn no_file_averages_more_than_the_accounts_cap() {
    let m = Music::new(sessions()).await;
    sqlx::query(
        "INSERT INTO user_prefs(user_id,scope,key,value)
         SELECT id,'','bandwidth_kbps','1' FROM users",
    )
    .execute(&m.h.db)
    .await
    .unwrap();
    for (cap, want) in [
        (96, None),
        (97, Some("opus-96")),
        (128, Some("opus-96")),
        (129, Some("opus-128")),
        (192, Some("opus-128")),
        (193, Some("opus-192")),
        (256, Some("opus-192")),
        (257, Some("opus-256")),
        (320, Some("opus-256")),
        (321, Some("opus-320")),
    ] {
        sqlx::query("UPDATE user_prefs SET value=? WHERE key='bandwidth_kbps'")
            .bind(cap.to_string())
            .execute(&m.h.db)
            .await
            .unwrap();
        for quality in ["original", "320"] {
            let got = m.get(&format!("?quality={quality}"), &[]).await;
            let Some(want) = want else {
                assert_eq!(got.status, StatusCode::CONFLICT);
                assert_eq!(got.code(), "bandwidth_cap");
                continue;
            };
            assert_eq!(got.header("x-kahawai-audio"), want, "under {cap}");
            assert!(got.header("etag").ends_with(&format!("-{want}\"")));
            let kbps = got.body.len() as f64 * 8.0 / 1000.0 / seconds(430);
            assert!(kbps <= f64::from(cap), "{kbps} kbit/s under {cap}");
        }
    }

    // On one second of music the index weighs 12 kbit/s, and that is only
    // known once the length is.
    fn blip(path: &Path) {
        kahawai_media::testutil::render_flac(path, 43);
    }
    let m = Music::with("Band/Record/01 One.flac", blip, sessions()).await;
    let whole = m.get("?quality=320", &[]).await;
    assert_eq!(whole.header("x-kahawai-audio"), "opus-320");
    assert!(whole.body.len() as f64 * 8.0 / 1000.0 / seconds(43) > 325.0);
    sqlx::query(
        "INSERT INTO user_prefs(user_id,scope,key,value)
         SELECT id,'','bandwidth_kbps','325' FROM users",
    )
    .execute(&m.h.db)
    .await
    .unwrap();
    let capped = m.get("?quality=320", &[]).await;
    assert_eq!(capped.header("x-kahawai-audio"), "opus-256");
    assert!(capped.body.len() as f64 * 8.0 / 1000.0 / seconds(43) <= 325.0);
}

/// How long a fixture of this many buffers plays.
fn seconds(buffers: u32) -> f64 {
    f64::from(buffers) * 1024.0 / 44_100.0
}

/// The promise of HUB-19 where no header states a length: the same quality,
/// ranges and exact length as for a FLAC, and an original typed as what it is.
#[tokio::test(flavor = "multi_thread")]
async fn a_track_that_is_not_flac_is_served_the_same_way() {
    let m = Music::with("Band/Record/01 One.mp3", mp3, sessions()).await;
    let original = m.get("", &[]).await;
    assert_eq!(original.header("content-type"), "audio/mpeg");
    let first = m.get("?quality=96", &[("range", "bytes=0-99")]).await;
    assert_eq!(first.status, StatusCode::PARTIAL_CONTENT);
    let opus = m.get("?quality=96", &[]).await;
    assert_eq!(opus.header("x-kahawai-audio"), "opus-96");
    assert_eq!(opus.header("content-length"), opus.body.len().to_string());
    assert_eq!(first.body, opus.body[..100]);

    // A 256 kbit/s MP3 is a little more than that with its tags. Asked for at
    // its own rate it is the very same file; one rung down it is encoded.
    let rate = original.body.len() as u64 * 8 / (430 * 1024 * 1000 / 44_100);
    assert!((256..=260).contains(&rate), "{rate} kbit/s");
    let same = m.get("?quality=256", &[]).await;
    assert_eq!(same.header("x-kahawai-audio"), "original");
    assert_eq!(same.header("etag"), original.header("etag"));
    assert!(same.body == original.body, "byte for byte");
    let lower = m.get("?quality=192", &[]).await;
    assert_eq!(lower.header("x-kahawai-audio"), "opus-192");
    // A limit on the account has no such margin.
    sqlx::query(
        "INSERT INTO user_prefs(user_id,scope,key,value)
         SELECT id,'','bandwidth_kbps','256' FROM users",
    )
    .execute(&m.h.db)
    .await
    .unwrap();
    for quality in ["256", "original"] {
        let capped = m.get(&format!("?quality={quality}"), &[]).await;
        assert_eq!(capped.header("x-kahawai-audio"), "opus-192");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_withdrawn_library_and_an_offline_host_are_refused() {
    let mut m = Music::new(sessions()).await;
    m.h.auth
        .create_user("guest", "guest-password", false)
        .await
        .unwrap();
    let guest = m.h.auth.login("guest", "guest-password").await.unwrap();
    let guest = format!("Bearer {}", guest.access_token);
    let query = "?quality=128";
    assert_eq!(m.get_as(&guest, query, &[]).await.status, StatusCode::OK);
    sqlx::query("UPDATE users SET all_libraries=0 WHERE username='guest'")
        .execute(&m.h.db)
        .await
        .unwrap();
    // Even though the render itself is still there.
    let refused = m.get_as(&guest, query, &[]).await;
    assert_eq!(refused.status, StatusCode::NOT_FOUND);

    m.h.link = None;
    tokio::time::timeout(Duration::from_secs(10), async {
        while m.h.registry.is_connected("01HOST") {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the host never went offline");
    let offline = m.get("?quality=96", &[]).await;
    assert_eq!(offline.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(offline.code(), "source_offline");
}

/// A worker that dies is an error to the listener, never the original file in
/// disguise, and never a stuck entry the next request inherits.
#[tokio::test(flavor = "multi_thread")]
async fn a_dead_worker_is_reported_and_retried() {
    let dir = tempfile::tempdir().unwrap();
    let worker = dir.path().join("worker");
    let runs = dir.path().join("runs");
    std::fs::write(
        &worker,
        format!("#!/bin/sh\necho run >> {}\nexit 134\n", runs.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&worker, std::fs::Permissions::from_mode(0o755)).unwrap();

    let m = Music::new(sessions().with_worker_exe(Some(worker))).await;
    for attempt in 1..=2 {
        let failed = m.get("?quality=192", &[]).await;
        assert_eq!(failed.status, StatusCode::CONFLICT);
        assert_eq!(failed.code(), "unplayable");
        let ran = std::fs::read_to_string(&runs).unwrap().lines().count();
        assert_eq!(ran, attempt);
    }
    assert_eq!(m.get("", &[]).await.status, StatusCode::OK);
}

/// The index a player syncs, over HTTP: its version is the audio's, its pages
/// revalidate, and finishing a track in the web player counts as a play.
#[tokio::test(flavor = "multi_thread")]
async fn the_album_index_names_the_audio_and_a_finished_track_is_a_play() {
    let m = Music::new(sessions()).await;
    let call = async |method: &str, path: &str, body: serde_json::Value, held: Option<&str>| {
        let mut request = Request::builder()
            .method(method)
            .uri(path)
            .header("authorization", &m.h.bearer)
            .header("content-type", "application/json");
        if let Some(etag) = held {
            request = request.header("if-none-match", etag);
        }
        let body = if body.is_null() {
            Body::empty()
        } else {
            Body::from(body.to_string())
        };
        let api = m.h.api.clone();
        let resp = api.oneshot(request.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let etag = resp.headers().get("etag").cloned();
        let bytes = body_bytes(resp).await;
        let json = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, etag, json)
    };
    let null = serde_json::Value::Null;
    let index = format!(
        "/api/v1/catalogue/search?libraries={}&kinds=items&include=tracks&sort=id",
        m.h.library_id
    );
    // One album and room for one: there is no second page to promise.
    let (status, etag, found) = call("GET", &format!("{index}&limit=1"), null.clone(), None).await;
    assert_eq!(status, StatusCode::OK);
    let hits = &found["libraries"][0];
    assert_eq!(hits["library"]["id"], m.h.library_id);
    assert!(hits["items"].is_null());
    let page = &hits["albums"];
    assert!(page["next"].is_null());
    let album = &page["albums"][0];
    assert_eq!(
        (&album["title"], &album["artist"]),
        (&"Record".into(), &"Band".into())
    );
    let track = &album["tracks"][0];
    assert_eq!(
        (&track["title"], &track["codec"]),
        (&"One".into(), &"flac".into())
    );
    assert_eq!(track["sample_rate"], 44_100);
    let audio = m.get("?quality=original", &[("range", "bytes=0-0")]).await;
    let version = track["version"].as_str().unwrap();
    assert_eq!(audio.header("etag"), format!("\"{version}-original\""));
    let etag = etag.unwrap();
    let held = Some(etag.to_str().unwrap());
    let (status, again, _) = call("GET", &format!("{index}&limit=1"), null.clone(), held).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(again.unwrap(), etag);
    let search = "/api/v1/catalogue/search";
    let library = &m.h.library_id;
    for conflicting in [
        format!("{index}&limit=0"),
        format!("{index}&offset=1"),
        format!("{index}&q=one"),
        format!("{index}&artist=Band"),
        format!("{search}?kinds=items&include=tracks&sort=id"),
        format!("{search}?libraries={library},{library}&kinds=items&include=tracks&sort=id"),
        format!("{search}?libraries={library}&kinds=items&include=tracks"),
        format!("{search}?libraries={library}&kinds=tracks&include=tracks&sort=id"),
        format!("{search}?libraries={library}&kinds=items&include=albums&sort=id"),
        format!("{search}?libraries={library}&kinds=items&after=x"),
        format!("{search}?libraries={library}&kinds=items&sort=id"),
    ] {
        let (status, ..) = call("GET", &conflicting, null.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{conflicting}");
    }
    let absent = index.replace(library.as_str(), "absent");
    let (status, ..) = call("GET", &absent, null.clone(), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    // A listing that did not ask for tracks is what it always was.
    let plain = format!("{search}?libraries={library}&kinds=items");
    let (_, etag, found) = call("GET", &plain, null.clone(), None).await;
    assert!(etag.is_none() && found["libraries"][0].get("albums").is_none());
    assert_eq!(found["libraries"][0]["items"]["total"], 1);

    // The web player's own path: a session, reporting past 90 percent twice.
    let start = serde_json::json!({
        "library_id": m.h.library_id, "item_id": track["id"], "mode": "direct",
    });
    let (status, _, session) = call("POST", "/api/v1/playback/sessions", start, None).await;
    assert_eq!(status, StatusCode::CREATED);
    let progress = format!(
        "/api/v1/playback/sessions/{}/progress",
        session["session_id"].as_str().unwrap()
    );
    let recent = "/api/v1/catalogue/feeds?kind=recently-played";
    let unfinished = "/api/v1/catalogue/feeds?kind=continue-listening";
    let at = |ms: u64| serde_json::json!({ "position_ms": ms });
    call("POST", &progress, at(3000), None).await;
    let (_, _, none) = call("GET", recent, null.clone(), None).await;
    assert_eq!(none["albums"].as_array().unwrap().len(), 0);
    for _ in 0..2 {
        let (status, ..) = call("POST", &progress, at(9800), None).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (_, _, played) = call("GET", recent, null.clone(), None).await;
    assert_eq!(played["albums"][0]["album"]["id"], album["id"]);
    assert!(played["albums"][0]["played_ms"].is_i64());
    assert!(played["albums"][0]["resume"].is_null());
    let count: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM music_plays")
        .fetch_one(&m.h.db)
        .await
        .unwrap();
    assert_eq!(count, 1, "one session is one listen");
    let (_, _, rows) = call("GET", unfinished, null.clone(), None).await;
    assert_eq!(rows["albums"].as_array().unwrap().len(), 0);

    // And the native player's.
    let report = serde_json::json!({ "client_id": "phone", "events": [
        { "type": "progress", "track_id": track["id"], "position_ms": 4321, "at_ms": 1000, "seq": 1 },
    ]});
    let (status, ..) = call("POST", "/api/v1/playback/listening-events", report, None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, _, rows) = call("GET", unfinished, null.clone(), None).await;
    assert_eq!(rows["albums"][0]["resume"]["position_ms"], 4321);
    assert_eq!(rows["albums"][0]["library_id"], m.h.library_id);
    // Every feed pages, counts and filters alike.
    for (kind, listed) in [
        ("continue-listening", 1),
        ("recently-played", 1),
        ("rediscover", 0), // heard a moment ago
    ] {
        let feed = format!("/api/v1/catalogue/feeds?kind={kind}");
        let (_, _, row) = call(
            "GET",
            &format!("{feed}&library={library}"),
            null.clone(),
            None,
        )
        .await;
        assert_eq!(row["total"], listed, "{kind}");
        assert_eq!(row["albums"].as_array().unwrap().len(), listed);
        let past = format!("{feed}&limit=1&offset=1");
        let (_, _, row) = call("GET", &past, null.clone(), None).await;
        assert_eq!(row["albums"].as_array().unwrap().len(), 0, "{kind}");
        assert_eq!((&row["total"], &row["offset"]), (&listed.into(), &1.into()));
        let (status, ..) = call("GET", &format!("{feed}&library=absent"), null.clone(), None).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{kind}");
        let (status, ..) = call("GET", &format!("{feed}&limit=201"), null.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{kind}");
    }
    for bad in ["", "?kind=recent", "?kind=recently-played&seed=x"] {
        let feed = format!("/api/v1/catalogue/feeds{bad}");
        let (status, ..) = call("GET", &feed, null.clone(), None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{bad}");
    }
    let dismiss = serde_json::json!({ "client_id": "phone", "events": [
        { "type": "dismiss", "album_id": album["id"], "at_ms": 2000, "seq": 2 },
    ]});
    for _ in 0..2 {
        let events = "/api/v1/playback/listening-events";
        let (status, ..) = call("POST", events, dismiss.clone(), None).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    let (_, _, rows) = call("GET", unfinished, null.clone(), None).await;
    assert_eq!(rows["total"], 0);
    let nobody = serde_json::json!({ "client_id": "", "events": [] });
    let (status, ..) = call("POST", "/api/v1/playback/listening-events", nobody, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let bad = serde_json::json!({ "client_id": "phone", "events": [
        { "type": "play", "id": "x", "track_id": album["id"], "at_ms": 1 },
    ]});
    let (status, _, error) = call("POST", "/api/v1/playback/listening-events", bad, None).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        error["message"].as_str().unwrap().contains("event 0"),
        "{error}"
    );
}
