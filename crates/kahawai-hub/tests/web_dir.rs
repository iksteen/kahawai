//! `--web-dir` serves a bundle this binary does not carry.
//!
//! The embedded assets are empty in a Rust-only checkout, which is what makes
//! this measurable: every byte the directory source returns is a byte the
//! embedded source could not have produced. The SPA rules are asserted against
//! the directory too, because they are the part that would silently diverge —
//! an `assets/` miss must stay a 404 rather than becoming the shell, or a hub
//! upgrade breaks every open tab.
//!
//! The traversal cases are the reason this file exists at all: a URI path is
//! the only untrusted string that reaches a filesystem here.

use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use axum::response::Response;
use tower::ServiceExt;

const CSP: &str = "default-src 'none'; base-uri 'none'; object-src 'none'; frame-src 'none'; frame-ancestors 'none'; form-action 'self'; script-src 'self' 'wasm-unsafe-eval'; script-src-attr 'none'; style-src-elem 'self'; style-src-attr 'unsafe-inline'; img-src 'self' data:; font-src 'self'; media-src 'self' blob:; connect-src 'self' https://api.theintrodb.org; worker-src 'self' blob:;";
const PERMISSIONS: &str = "accelerometer=(), aria-notify=(), attribution-reporting=(), autoplay=(self), browsing-topics=(), camera=(), captured-surface-control=(), ch-device-memory=(), ch-downlink=(), ch-dpr=(), ch-ect=(), ch-prefers-color-scheme=(), ch-prefers-reduced-motion=(), ch-prefers-reduced-transparency=(), ch-rtt=(), ch-save-data=(), ch-ua=(), ch-ua-arch=(), ch-ua-bitness=(), ch-ua-form-factors=(), ch-ua-full-version=(), ch-ua-full-version-list=(), ch-ua-high-entropy-values=(), ch-ua-mobile=(), ch-ua-model=(), ch-ua-platform=(), ch-ua-platform-version=(), ch-ua-wow64=(), ch-viewport-height=(), ch-viewport-width=(), ch-width=(), clipboard-read=(), clipboard-write=(self), compute-pressure=(), cross-origin-isolated=(), deferred-fetch=(), deferred-fetch-minimal=(), digital-credentials-create=(), digital-credentials-get=(), display-capture=(), encrypted-media=(), focus-without-user-activation=(), fullscreen=(self), gamepad=(), geolocation=(), gyroscope=(), hid=(), identity-credentials-get=(), idle-detection=(), interest-cohort=(), join-ad-interest-group=(), keyboard-map=(), language-detector=(), language-model=(), local-fonts=(), local-network=(), local-network-access=(), loopback-network=(), magnetometer=(), media-playback-while-not-visible=(self), microphone=(), midi=(), on-device-speech-recognition=(), otp-credentials=(), payment=(), picture-in-picture=(self), private-aggregation=(), private-state-token-issuance=(), private-state-token-redemption=(), publickey-credentials-create=(), publickey-credentials-get=(), run-ad-auction=(), screen-wake-lock=(), serial=(), shared-storage=(), shared-storage-select-url=(), speaker-selection=(), storage-access=(), summarizer=(), sync-xhr=(), translator=(), unload=(), usb=(), web-app-installation=(), window-management=(), xr-spatial-tracking=()";

/// Through `resolve_dir`, as the hub does. The containment check compares
/// resolved paths, so a router handed an unresolved root would refuse
/// everything — on a box where the temp dir is reached through a symlink, a
/// helper that skipped this would fail every test for the wrong reason.
async fn response(dir: &std::path::Path, path: &str) -> Response {
    kahawai_hub::web::router(kahawai_hub::web::resolve_dir(dir).ok())
        .oneshot(Request::builder().uri(path).body(Body::empty()).unwrap())
        .await
        .unwrap()
}

async fn get(dir: &std::path::Path, path: &str) -> (StatusCode, String) {
    let response = response(dir, path).await;
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, String::from_utf8_lossy(&body).into_owned())
}

fn assert_browser_policy(headers: &HeaderMap) {
    assert_eq!(
        headers
            .get("content-security-policy")
            .and_then(|value| value.to_str().ok()),
        Some(CSP)
    );
    assert_eq!(
        headers
            .get("permissions-policy")
            .and_then(|value| value.to_str().ok()),
        Some(PERMISSIONS)
    );
    assert_eq!(
        headers
            .get("referrer-policy")
            .and_then(|value| value.to_str().ok()),
        Some("no-referrer")
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|value| value.to_str().ok()),
        Some("nosniff")
    );

    // These are the security distinctions most likely to disappear in an
    // innocent-looking policy edit. In particular, plain `unsafe-eval` also
    // enables JavaScript evaluation; JASSUB needs only the narrower WASM token.
    assert!(CSP.contains("script-src 'self' 'wasm-unsafe-eval'"));
    assert!(!CSP.split_whitespace().any(|token| token == "'unsafe-eval'"));
    assert!(!CSP.contains("script-src 'self' 'unsafe-inline'"));
    assert!(CSP.contains("frame-ancestors 'none'"));
    assert!(CSP.contains("connect-src 'self' https://api.theintrodb.org"));
    assert!(CSP.contains("worker-src 'self' blob:"));
    assert!(CSP.contains("style-src-elem 'self'"));
    assert!(CSP.contains("style-src-attr 'unsafe-inline'"));
}

fn bundle() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "<!doctype html>from disk").unwrap();
    std::fs::create_dir(dir.path().join("assets")).unwrap();
    std::fs::write(dir.path().join("assets/app-abc123.js"), "export {}").unwrap();
    std::fs::write(dir.path().join("assets/app-abc123.css"), "body{}").unwrap();
    std::fs::write(dir.path().join("assets/worker-abc123.js"), "self.close()").unwrap();
    std::fs::write(dir.path().join("assets/subtitles-abc123.wasm"), b"\0asm").unwrap();
    // Reachable, and meant to be: pointing the hub at a directory serves
    // everything readable under it. Here to pin that down — an earlier draft
    // of this file claimed `safe_rel` was an allowlist of build artefacts,
    // which would invite pointing `--web-dir` at `web/` instead of `web/dist`
    // and publishing `.env` and `src/` on an unauthenticated route.
    std::fs::write(dir.path().join("plain.txt"), "served").unwrap();
    // Vite keeps a source basename, so a bundle importing `café.png` ships one
    // — and it arrives percent-encoded. Refusing `%` outright made the two
    // serving modes disagree about which builds they could serve.
    std::fs::write(dir.path().join("assets/café-a1b2c3.png"), "not ascii").unwrap();
    dir
}

#[tokio::test]
async fn every_web_response_has_the_exact_browser_policy() {
    let dir = bundle();
    for path in [
        "/",
        "/app",
        "/app/",
        "/app/library/films/item/7",
        "/app/assets/app-abc123.js",
        "/app/assets/app-abc123.css",
        "/app/assets/worker-abc123.js",
        "/app/assets/subtitles-abc123.wasm",
        "/app/assets/gone-999.js",
    ] {
        let response = response(dir.path(), path).await;
        assert_browser_policy(response.headers());
    }
}

#[tokio::test]
async fn serves_the_directory_rather_than_the_embedded_bundle() {
    let dir = bundle();
    assert_eq!(
        get(dir.path(), "/app/").await,
        (StatusCode::OK, "<!doctype html>from disk".into())
    );
    assert_eq!(
        get(dir.path(), "/app/assets/app-abc123.js").await,
        (StatusCode::OK, "export {}".into())
    );
}

#[tokio::test]
async fn client_routes_fall_back_to_the_shell_but_assets_do_not() {
    let dir = bundle();
    let (status, body) = get(dir.path(), "/app/library/films/item/7").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<!doctype html>from disk");

    let (status, body) = get(dir.path(), "/app/assets/gone-999.js").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body: serde_json::Value = serde_json::from_str(&body).unwrap();
    assert_eq!(body["code"], "not_found");
    assert!(body["request_id"].is_string());
}

#[tokio::test]
async fn a_request_path_cannot_climb_out_of_the_directory() {
    let dir = bundle();
    let outside = dir.path().parent().unwrap().join("outside.txt");
    std::fs::write(&outside, "escaped").unwrap();

    // Anything that is not a plain descending name is refused before it
    // reaches the filesystem, so a refusal is indistinguishable from a miss:
    // these answer the SPA shell, or the `assets/` 404 for the one that is
    // spelled like a build artefact. Never a file.
    // Percent-encoding is DECODED before the check now, so the encoded
    // spellings are the ones that matter: each of these is a traversal only a
    // decoder can see, and refusing `%` wholesale is no longer what stops
    // them.
    for path in [
        "/app/../outside.txt",
        "/app/assets/../../outside.txt",
        "/app/%2e%2e/outside.txt",
        "/app/%2E%2E%2Foutside.txt",
        "/app/assets/%2e%2e/%2e%2e/outside.txt",
        // A separator hidden as %2F, which the segment split would not see.
        "/app/assets%2f..%2foutside.txt",
        "/app/secret.txt%00.js",
        "/app/%00",
        // Malformed encoding is not a path this serves. `%+A` and `%-0` are
        // here because `from_str_radix` accepts a sign, so they decoded to a
        // newline and a NUL instead of being refused — two spellings of one
        // path is not something a path should allow.
        "/app/%zz",
        "/app/%2",
        "/app/%+A",
        "/app/%-0",
        "/app/assets/%+A.js",
        "/app//etc/hostname",
    ] {
        let (status, body) = get(dir.path(), path).await;
        assert_ne!(body, "escaped", "{path} escaped the web directory");
        match status {
            StatusCode::OK => assert_eq!(body, "<!doctype html>from disk", "{path}"),
            StatusCode::NOT_FOUND => {}
            other => panic!("{path} answered {other}"),
        }
    }
    std::fs::remove_file(outside).unwrap();
}

#[tokio::test]
async fn every_readable_file_under_the_directory_is_served() {
    let dir = bundle();
    assert_eq!(
        get(dir.path(), "/app/plain.txt").await,
        (StatusCode::OK, "served".into())
    );
    // Percent-encoded, as a browser sends it. `rust_embed` applies no name
    // filter, so refusing this made the same bundle serve from one mode and
    // 404 from the other.
    assert_eq!(
        get(dir.path(), "/app/assets/caf%C3%A9-a1b2c3.png").await,
        (StatusCode::OK, "not ascii".into())
    );
}

/// A bundle being rebuilt under a running hub is not a build without a UI.
///
/// `--web-dir` exists so the bundle can be rebuilt while the hub runs, and
/// `vite build` clears `dist` before writing it. Answering 200 "the web UI was
/// not embedded in this build" there blames the binary for a state that lasts
/// a second — the same false diagnosis `resolve_dir` was written to stop, one
/// layer down.
#[tokio::test]
async fn a_bundle_mid_rebuild_says_so_rather_than_blaming_the_build() {
    let dir = bundle();
    // Resolved while the bundle is whole and held, exactly as the hub does it:
    // `resolve_dir` runs once at startup and the router keeps the path. The
    // rebuild happens underneath a router that already exists — resolving
    // after the delete would test the startup check instead, which is a
    // different guard with its own test below.
    let router = kahawai_hub::web::router(Some(kahawai_hub::web::resolve_dir(dir.path()).unwrap()));
    std::fs::remove_file(dir.path().join("index.html")).unwrap();

    let response = router
        .oneshot(Request::builder().uri("/app/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_browser_policy(response.headers());
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["code"], "web_unavailable");
    assert!(
        body["message"].as_str().unwrap().contains("rebuilt"),
        "{body}"
    );
    assert!(!body.to_string().contains("not embedded"), "{body}");
    assert!(body["request_id"].is_string());
}

/// The case a string filter cannot see. `safe_rel` refuses a `..` in the
/// request; a link inside the bundle is a `..` the request never spells.
#[tokio::test]
async fn a_symlink_out_of_the_directory_does_not_escape_it() {
    let dir = bundle();
    let outside = dir.path().parent().unwrap().join("linked-outside.txt");
    std::fs::write(&outside, "escaped").unwrap();
    std::os::unix::fs::symlink(&outside, dir.path().join("link.txt")).unwrap();
    std::os::unix::fs::symlink(&outside, dir.path().join("assets/link-abc.js")).unwrap();

    let (status, body) = get(dir.path(), "/app/link.txt").await;
    assert_ne!(body, "escaped", "a symlink escaped the web directory");
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, "<!doctype html>from disk");

    let (status, body) = get(dir.path(), "/app/assets/link-abc.js").await;
    assert_ne!(body, "escaped", "a symlink escaped the web directory");
    assert_eq!(status, StatusCode::NOT_FOUND);
    std::fs::remove_file(outside).unwrap();
}

/// A project root is not a build, and it has an `index.html` too.
///
/// `--web-dir web` is `web/dist` with the last segment dropped — one slip from
/// what `AGENTS.md` documents — and the first cut of the guard accepted it.
/// Everything readable under the root is served, on an unauthenticated route,
/// on a bind that is usually 0.0.0.0: that is `package.json`, `src/`, any
/// `.env`, and `node_modules` entire.
#[test]
fn a_project_root_is_refused_even_though_it_has_an_index() {
    let dir = bundle();
    // Exactly what a Vite project has beside its index.
    std::fs::write(dir.path().join("package.json"), "{}").unwrap();
    let refused = kahawai_hub::web::resolve_dir(dir.path()).unwrap_err();
    assert!(
        format!("{refused:#}").contains("project rather than a build"),
        "{refused:#}"
    );

    std::fs::remove_file(dir.path().join("package.json")).unwrap();
    std::fs::create_dir(dir.path().join("node_modules")).unwrap();
    assert!(kahawai_hub::web::resolve_dir(dir.path()).is_err());

    // And the build output it was pointed at by mistake still works.
    std::fs::remove_dir(dir.path().join("node_modules")).unwrap();
    assert!(kahawai_hub::web::resolve_dir(dir.path()).is_ok());
}

/// A wrong `--web-dir` is refused at startup, where the mistake was made.
/// Serving it and answering "the web UI was not embedded in this build" is
/// what this replaces: a 200, no log line, and the diagnosis pointed at the
/// binary instead of the flag.
#[test]
fn a_web_dir_that_is_not_a_directory_is_refused() {
    let dir = bundle();
    assert!(kahawai_hub::web::resolve_dir(&dir.path().join("nope")).is_err());
    assert!(kahawai_hub::web::resolve_dir(&dir.path().join("index.html")).is_err());

    // And a good one comes back absolute, so the containment check below has
    // something it can compare against.
    let resolved = kahawai_hub::web::resolve_dir(dir.path()).unwrap();
    assert!(resolved.is_absolute(), "{}", resolved.display());
}
