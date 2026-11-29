//! Household members (feature 22): the storage, name rules and `/api/members`, through the router.
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Request, StatusCode};
use chrono::TimeZone;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sous::calendar::Clock;
use sous::members::{self, CreateError, NameError};
use sous::{McpConfig, db};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use std::path::PathBuf;
use tempfile::TempDir;
use tower::ServiceExt;

const OPENAPI: &str = include_str!("../docs/openapi.json");

const ANA_ID: &str = "000000c1-0000-4000-8000-000000000001";
const BEN_ID: &str = "000000c1-0000-4000-8000-000000000002";

// ---- Harness ----

struct Env {
    _dir: TempDir,
    path: PathBuf,
    read: SqlitePool,
    write: SqlitePool,
}

impl Env {
    async fn empty() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        db::migrate(&path).await.unwrap();
        let read = db::open_read_pool(&path).await.unwrap();
        let write = db::open_write_pool(&path).await.unwrap();
        Env {
            _dir: dir,
            path,
            read,
            write,
        }
    }

    /// A separate connection, like an external writer.
    async fn writer(&self) -> SqliteConnection {
        SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&self.path)
                .journal_mode(SqliteJournalMode::Wal)
                .foreign_keys(true),
        )
        .await
        .unwrap()
    }

    fn app(&self) -> Router {
        self.app_with(&[], &[])
    }

    fn app_with(&self, hosts: &[&str], origins: &[&str]) -> Router {
        sous::app_with_mcp(
            self.read.clone(),
            clock(),
            McpConfig {
                write_pool: self.write.clone(),
                allowed_hosts: hosts.iter().map(|s| s.to_string()).collect(),
                allowed_origins: origins.iter().map(|s| s.to_string()).collect(),
            },
        )
    }

    /// Insert a fixture row directly.
    async fn insert(&self, id: &str, display_name: &str, name_key: &str) {
        let mut c = self.writer().await;
        sqlx::query("INSERT INTO household_members (id, display_name, name_key) VALUES (?, ?, ?)")
            .bind(id)
            .bind(display_name)
            .bind(name_key)
            .execute(&mut c)
            .await
            .unwrap();
    }

    async fn rows(&self) -> i64 {
        sqlx::query_scalar("SELECT count(*) FROM household_members")
            .fetch_one(&self.read)
            .await
            .unwrap()
    }
}

fn clock() -> Clock {
    Clock::fixed(
        "Europe/Berlin".parse().unwrap(),
        chrono::Utc.with_ymd_and_hms(2026, 10, 26, 8, 0, 0).unwrap(),
    )
}

struct Reply {
    status: StatusCode,
    headers: HeaderMap,
    text: String,
}

impl Reply {
    fn json(&self) -> Value {
        serde_json::from_str(&self.text)
            .unwrap_or_else(|e| panic!("not JSON ({e}): {:?}", self.text))
    }

    fn code(&self) -> String {
        self.json()["error"]["code"].as_str().unwrap().to_owned()
    }
}

/// Send `request`; every response is `no-store` and carries no CORS header.
async fn send(app: &Router, request: Request<Body>) -> Reply {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    assert_eq!(headers["cache-control"], "no-store", "{status}");
    assert!(headers.get("access-control-allow-origin").is_none());
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    Reply {
        status,
        headers,
        text: String::from_utf8_lossy(&bytes).into_owned(),
    }
}

const BASE_HEADERS: [(&str, &str); 2] =
    [("host", "localhost"), ("content-type", "application/json")];

async fn get(app: &Router) -> Reply {
    send(
        app,
        Request::get("/api/members")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await
}

/// A POST with exactly these headers.
async fn post_raw(app: &Router, headers: &[(&str, &str)], body: Body) -> Reply {
    let mut builder = Request::post("/api/members");
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    send(app, builder.body(body).unwrap()).await
}

async fn post_json(app: &Router, body: Value) -> Reply {
    post_raw(app, &BASE_HEADERS, Body::from(body.to_string())).await
}

async fn post_name(app: &Router, name: &str) -> Reply {
    post_json(app, json!({ "displayName": name })).await
}

async fn post_text(app: &Router, text: &str) -> Reply {
    post_raw(app, &BASE_HEADERS, Body::from(text.to_owned())).await
}

fn streamed(text: &str) -> Body {
    let chunks: Vec<Result<Vec<u8>, std::io::Error>> = text
        .as_bytes()
        .chunks(8192)
        .map(|chunk| Ok(chunk.to_vec()))
        .collect();
    Body::from_stream(futures_util::stream::iter(chunks))
}

fn names(list: &Value) -> Vec<String> {
    list["members"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["displayName"].as_str().unwrap().to_owned())
        .collect()
}

/// Lowercase, hyphenated UUID v4.
fn is_uuid_v4(id: &str) -> bool {
    let groups: Vec<&str> = id.split('-').collect();
    let lengths = [8, 4, 4, 4, 12];
    groups.len() == 5
        && groups.iter().zip(lengths).all(|(g, n)| {
            g.len() == n
                && g.chars()
                    .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
        })
        && groups[2].starts_with('4')
        && matches!(groups[3].as_bytes()[0], b'8' | b'9' | b'a' | b'b')
}

// ---- Name rules ----

#[test]
fn names_are_trimmed_then_validated() {
    assert_eq!(members::validate_name("  Ana \t").as_deref(), Ok("Ana"));
    assert_eq!(members::validate_name("A  na").as_deref(), Ok("A  na"));
    assert_eq!(members::validate_name("A\tna").as_deref(), Ok("A\tna"));
    assert_eq!(
        members::validate_name("A\u{a0}na").as_deref(),
        Ok("A\u{a0}na")
    );
    assert_eq!(
        members::validate_name("\u{a0}\u{3000}Ana\u{3000}\u{a0}").as_deref(),
        Ok("Ana")
    );
    // Trimming comes first, so edge line breaks are only whitespace.
    for edge in [
        "\n", "\r\n", "\u{0B}", "\u{0C}", "\u{85}", "\u{2028}", "\u{2029}",
    ] {
        assert_eq!(
            members::validate_name(&format!("{edge}Ana{edge}")).as_deref(),
            Ok("Ana"),
            "{edge:?}"
        );
    }
    for line_break in [
        '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
    ] {
        assert_eq!(
            members::validate_name(&format!("An{line_break}a")),
            Err(NameError::LineBreak),
            "{line_break:?}"
        );
    }
    assert_eq!(members::validate_name(""), Err(NameError::Blank));
    assert_eq!(
        members::validate_name(" \t\u{a0}\u{3000}\n"),
        Err(NameError::Blank)
    );
    assert!(members::validate_name(&"é".repeat(80)).is_ok());
    assert!(members::validate_name(&"😀".repeat(80)).is_ok());
    assert_eq!(
        members::validate_name(&"é".repeat(81)),
        Err(NameError::TooLong)
    );
    assert_eq!(
        members::validate_name(&"😀".repeat(81)),
        Err(NameError::TooLong)
    );
    // The limit counts the trimmed name.
    assert!(members::validate_name(&format!("  {}  ", "x".repeat(80))).is_ok());
}

#[test]
fn name_keys_use_full_case_folding() {
    assert_eq!(members::name_key("Ana"), members::name_key("ANA"));
    assert_eq!(members::name_key("STRASSE"), members::name_key("straße"));
    assert_eq!(members::name_key("ΣΑΣ"), members::name_key("σας"));
    assert_ne!(members::name_key("Ana"), members::name_key("Anna"));
}

// ---- Listing ----

#[tokio::test]
async fn a_fresh_database_lists_no_members() {
    let env = Env::empty().await;
    let app = env.app();
    let reply = get(&app).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.headers["content-type"], "application/json");
    assert_eq!(reply.json(), json!({"members": []}));

    // HEAD answers like GET, without a body.
    let head = send(
        &app,
        Request::head("/api/members")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(head.status, StatusCode::OK);
    assert_eq!(head.headers["content-type"], "application/json");
    assert_eq!(head.text, "");
}

#[tokio::test]
async fn the_list_is_ordered_by_folded_name() {
    let env = Env::empty().await;
    let app = env.app();
    for name in ["bob", "Émile", "Ana"] {
        assert_eq!(post_name(&app, name).await.status, StatusCode::CREATED);
    }
    assert_eq!(names(&get(&app).await.json()), ["Ana", "bob", "Émile"]);

    // The same list from fixture rows inserted in another order, listed through the library.
    let other = Env::empty().await;
    other.insert(BEN_ID, "Ben", "ben").await;
    other.insert(ANA_ID, "Ana", "ana").await;
    let listed = members::list_members(&other.read).await.unwrap();
    assert_eq!(
        listed.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        [ANA_ID, BEN_ID]
    );
}

// ---- Creating ----

#[tokio::test]
async fn a_created_member_has_a_stable_uuid_and_the_trimmed_name() {
    let env = Env::empty().await;
    let app = env.app();
    let reply = post_name(&app, "  Ana \t").await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    assert_eq!(reply.headers["content-type"], "application/json");
    let created = reply.json();
    let id = created["id"].as_str().unwrap().to_owned();
    assert!(is_uuid_v4(&id), "{id}");
    assert_eq!(created["displayName"], "Ana");
    assert_eq!(created.as_object().unwrap().len(), 2);

    let listed = get(&app).await.json();
    assert_eq!(
        listed,
        json!({"members": [{"id": id, "displayName": "Ana"}]})
    );

    // Internal whitespace is kept.
    let reply = post_name(&app, "\u{3000}Mary  Jane\u{a0}").await;
    assert_eq!(reply.json()["displayName"], "Mary  Jane");
    assert_ne!(reply.json()["id"], created["id"]);

    // The same id and name after reopening the database with new pools.
    env.read.close().await;
    env.write.close().await;
    let read = db::open_read_pool(&env.path).await.unwrap();
    let write = db::open_write_pool(&env.path).await.unwrap();
    let app = sous::app_with_mcp(
        read,
        clock(),
        McpConfig {
            write_pool: write,
            allowed_hosts: vec![],
            allowed_origins: vec![],
        },
    );
    let listed = get(&app).await.json();
    assert!(
        listed["members"]
            .as_array()
            .unwrap()
            .contains(&json!({"id": id, "displayName": "Ana"}))
    );
}

#[tokio::test]
async fn the_name_length_counts_scalar_values() {
    let env = Env::empty().await;
    let app = env.app();
    for name in ["é".repeat(80), "😀".repeat(80), "x".repeat(80)] {
        let reply = post_name(&app, &name).await;
        assert_eq!(reply.status, StatusCode::CREATED, "{name}");
        assert_eq!(reply.json()["displayName"], name.as_str());
    }
    assert_eq!(env.rows().await, 3);
    for name in ["é".repeat(81), "😀".repeat(81), "z".repeat(81)] {
        let reply = post_name(&app, &name).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name}");
        assert_eq!(reply.code(), "invalid_input");
        assert_eq!(
            reply.json()["error"]["message"],
            "Your name must be at most 80 characters."
        );
    }
    assert_eq!(env.rows().await, 3);
}

#[tokio::test]
async fn blank_and_multi_line_names_are_invalid() {
    let env = Env::empty().await;
    let app = env.app();
    for name in ["", " ", " \t\u{a0}\u{3000} ", "\n", "\r\n\r\n"] {
        let reply = post_name(&app, name).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{name:?}");
        assert_eq!(reply.code(), "invalid_input");
        assert_eq!(
            reply.json()["error"]["message"],
            "Your name can't be blank."
        );
    }
    for line_break in [
        '\n', '\r', '\u{0B}', '\u{0C}', '\u{85}', '\u{2028}', '\u{2029}',
    ] {
        let reply = post_name(&app, &format!("An{line_break}a")).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{line_break:?}");
        assert_eq!(reply.code(), "invalid_input");
        assert_eq!(
            reply.json()["error"]["message"],
            "Your name must be on one line."
        );
    }
    assert_eq!(env.rows().await, 0);

    // A trailing line break is trimmed away, not rejected.
    let reply = post_name(&app, "Ana\n").await;
    assert_eq!(reply.status, StatusCode::CREATED);
    assert_eq!(reply.json()["displayName"], "Ana");
}

#[tokio::test]
async fn malformed_bodies_are_invalid_input() {
    let env = Env::empty().await;
    let app = env.app();
    let bodies = [
        json!({"displayName": 1}).to_string(),
        json!({"displayName": null}).to_string(),
        json!({"displayName": ["Ana"]}).to_string(),
        json!({}).to_string(),
        json!({"name": "Ana"}).to_string(),
        json!({"displayName": "Ana", "extra": true}).to_string(),
        json!({"displayName": "Ana", "id": ANA_ID}).to_string(),
        json!(["Ana"]).to_string(),
        json!("Ana").to_string(),
        "null".to_owned(),
        "{".to_owned(),
        "".to_owned(),
        "not json".to_owned(),
        r#"{"displayName":"Ana","displayName":"Ben"}"#.to_owned(),
    ];
    for text in bodies {
        let reply = post_text(&app, &text).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST, "{text:?}");
        assert_eq!(reply.code(), "invalid_input", "{text:?}");
    }
    // A raw invalid UTF-8 byte.
    let reply = post_raw(
        &app,
        &BASE_HEADERS,
        Body::from(vec![b'{', b'"', 0xff, b'"', b'}']),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
    assert_eq!(
        reply.json()["error"]["message"],
        "The body must be a JSON object with a displayName string, and no other fields."
    );
    assert_eq!(env.rows().await, 0);
}

// ---- Uniqueness ----

#[tokio::test]
async fn names_are_unique_under_case_folding() {
    for (first, second) in [
        ("Ana", "ANA"),
        ("ana", "Ana"),
        ("straße", "STRASSE"),
        ("STRASSE", "Straße"),
        ("ΣΑΣ", "σας"),
        ("Émile", "éMILE"),
    ] {
        let env = Env::empty().await;
        let app = env.app();
        let created = post_name(&app, first).await;
        assert_eq!(created.status, StatusCode::CREATED);
        let reply = post_name(&app, &format!("  {second}\t")).await;
        assert_eq!(reply.status, StatusCode::CONFLICT, "{first} / {second}");
        assert_eq!(
            reply.json(),
            json!({
                "error": {
                    "code": "member_name_taken",
                    "message": "That name is already in use."
                },
                "member": {"id": created.json()["id"], "displayName": first}
            })
        );
        assert_eq!(env.rows().await, 1);
        assert_eq!(names(&get(&app).await.json()), [first]);
    }
    // Different names stay different.
    let env = Env::empty().await;
    let app = env.app();
    assert_eq!(post_name(&app, "Ana").await.status, StatusCode::CREATED);
    assert_eq!(post_name(&app, "Anna").await.status, StatusCode::CREATED);
    assert_eq!(post_name(&app, "Ana B").await.status, StatusCode::CREATED);
    assert_eq!(env.rows().await, 3);
}

#[tokio::test]
async fn the_database_rejects_a_second_row_with_the_same_name_key() {
    let env = Env::empty().await;
    env.insert(ANA_ID, "Ana", "ana").await;
    let mut c = env.writer().await;
    let error =
        sqlx::query("INSERT INTO household_members (id, display_name, name_key) VALUES (?, ?, ?)")
            .bind(BEN_ID)
            .bind("ANA")
            .bind("ana")
            .execute(&mut c)
            .await
            .unwrap_err();
    assert!(
        error
            .as_database_error()
            .is_some_and(|e| e.is_unique_violation()),
        "{error}"
    );
    assert_eq!(env.rows().await, 1);
}

#[tokio::test]
async fn an_existing_row_is_returned_as_stored() {
    let env = Env::empty().await;
    env.insert(ANA_ID, "Ana", "ana").await;
    let reply = post_name(&env.app(), " ANA ").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(
        reply.json()["member"],
        json!({"id": ANA_ID, "displayName": "Ana"})
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_creations_make_exactly_one_member() {
    let env = Env::empty().await;
    // Two separate write pools, like two processes sharing the file.
    let first_pool = db::open_write_pool(&env.path).await.unwrap();
    let second_pool = db::open_write_pool(&env.path).await.unwrap();
    let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();

    let first = tokio::spawn(async move {
        members::create_member_with_pause(&first_pool, "ana", async move {
            let _ = entered_tx.send(());
            let _ = release_rx.await;
        })
        .await
    });
    // The first request holds the write lock between its lookup and its insert.
    entered_rx.await.unwrap();
    let second = tokio::spawn(async move { members::create_member(&second_pool, "ANA").await });
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    assert!(
        !second.is_finished(),
        "the second request must wait for the lock"
    );
    release_tx.send(()).unwrap();

    let first = first.await.unwrap();
    let second = second.await.unwrap();
    let created = first.expect("the first request wins");
    assert_eq!(created.display_name, "ana");
    match second {
        Err(CreateError::Taken { existing }) => assert_eq!(existing, created),
        other => panic!("expected Taken, got {other:?}"),
    }
    assert_eq!(env.rows().await, 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn competing_posts_give_one_201_and_one_409() {
    let env = Env::empty().await;
    let app = env.app();
    let (a, b) = tokio::join!(post_name(&app, "Cleo"), post_name(&app, "CLEO"));
    let mut statuses = [a.status, b.status];
    statuses.sort();
    assert_eq!(statuses, [StatusCode::CREATED, StatusCode::CONFLICT]);
    let (created, taken) = if a.status == StatusCode::CREATED {
        (a, b)
    } else {
        (b, a)
    };
    assert_eq!(taken.code(), "member_name_taken");
    assert_eq!(taken.json()["member"], created.json());
    assert_eq!(env.rows().await, 1);
}

// ---- Request checks ----

#[tokio::test]
async fn checks_run_in_the_documented_order() {
    let env = Env::empty().await;
    let app = env.app();
    let oversized = " ".repeat(70_000);

    // 403 beats 415, 413 and 400.
    let reply = post_raw(
        &app,
        &[("host", "evil.example"), ("content-type", "text/plain")],
        Body::from(oversized.clone()),
    )
    .await;
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (StatusCode::FORBIDDEN, "forbidden")
    );
    assert_eq!(
        reply.json()["error"]["message"],
        "This request is not allowed."
    );
    // 415 beats 413 and 400.
    let reply = post_raw(
        &app,
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::from(oversized.clone()),
    )
    .await;
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_media_type")
    );
    // 413 beats 400.
    let reply = post_text(&app, &oversized).await;
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large")
    );
    // 400 beats 409.
    assert_eq!(post_name(&app, "Ana").await.status, StatusCode::CREATED);
    let reply = post_json(&app, json!({"displayName": "ana", "extra": 1})).await;
    assert_eq!(
        (reply.status, reply.code().as_str()),
        (StatusCode::BAD_REQUEST, "invalid_input")
    );
    // 400 (blank) beats nothing else here, and 409 comes after validation.
    let reply = post_name(&app, "ana").await;
    assert_eq!(reply.status, StatusCode::CONFLICT);
    assert_eq!(env.rows().await, 1);
}

#[tokio::test]
async fn host_and_origin_are_checked() {
    let env = Env::empty().await;
    let app = env.app_with(&["sous.example"], &["https://app.example", "null"]);
    let body = || Body::from(json!({"displayName": "Ana"}).to_string());
    let ok = |host: &'static str| [("host", host), ("content-type", "application/json")];

    // Host.
    let reply = post_raw(&app, &ok("localhost"), body()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "not in the host list");
    let reply = post_raw(&app, &[("content-type", "application/json")], body()).await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN, "no host");
    let reply = post_raw(&app, &ok("sous.example"), body()).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);

    let with_origin = |origin: &'static str, name: &'static str| {
        let headers = vec![
            ("host", "sous.example"),
            ("content-type", "application/json"),
            ("origin", origin),
        ];
        (
            headers,
            Body::from(json!({"displayName": name}).to_string()),
        )
    };
    // The request's own origin, then a listed one.
    for (origin, name, status) in [
        ("http://sous.example", "Own http", StatusCode::CREATED),
        ("https://sous.example", "Own https", StatusCode::CREATED),
        ("https://app.example", "Listed", StatusCode::CREATED),
        ("null", "Opaque listed", StatusCode::CREATED),
        ("https://evil.example", "Foreign", StatusCode::FORBIDDEN),
        ("http://app.example", "Wrong scheme", StatusCode::FORBIDDEN),
    ] {
        let (headers, body) = with_origin(origin, name);
        let reply = post_raw(&app, &headers, body).await;
        assert_eq!(reply.status, status, "{origin}: {}", reply.text);
    }

    // `null` is rejected unless listed.
    let default = env.app();
    let reply = post_raw(
        &default,
        &[
            ("host", "localhost"),
            ("content-type", "application/json"),
            ("origin", "null"),
        ],
        body(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
    let reply = post_raw(
        &default,
        &[
            ("host", "localhost:3000"),
            ("content-type", "application/json"),
            ("origin", "http://localhost:3000"),
        ],
        Body::from(json!({"displayName": "Local"}).to_string()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    let foreign = post_raw(
        &default,
        &[
            ("host", "localhost"),
            ("content-type", "application/json"),
            ("origin", "http://evil.example"),
        ],
        body(),
    )
    .await;
    assert_eq!(foreign.status, StatusCode::FORBIDDEN);
    assert!(foreign.headers.get("access-control-allow-origin").is_none());

    // GET carries no such check.
    let reply = send(
        &app,
        Request::get("/api/members")
            .header("host", "sous.example")
            .header("origin", "https://evil.example")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

/// A POST with the given `Host` and `Origin` (either may be absent) and a valid body.
async fn post_from(app: &Router, host: Option<&str>, origin: Option<&str>, name: &str) -> Reply {
    let mut headers = vec![("content-type", "application/json")];
    headers.extend(host.map(|host| ("host", host)));
    headers.extend(origin.map(|origin| ("origin", origin)));
    post_raw(
        app,
        &headers,
        Body::from(json!({"displayName": name}).to_string()),
    )
    .await
}

/// Run `(host, origin, expected status)` rows against `app`, each with a fresh name.
async fn run_rows(app: &Router, rows: &[(Option<&str>, Option<&str>, StatusCode)]) {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    for (host, origin, status) in rows {
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let reply = post_from(app, *host, *origin, &format!("Cook {n}")).await;
        assert_eq!(reply.status, *status, "{host:?} {origin:?}: {}", reply.text);
        if *status == StatusCode::FORBIDDEN {
            assert!(reply.headers.get("access-control-allow-origin").is_none());
        }
    }
}

#[tokio::test]
async fn ip_literal_hosts_are_accepted_by_default() {
    const OK: StatusCode = StatusCode::CREATED;
    const NO: StatusCode = StatusCode::FORBIDDEN;
    let env = Env::empty().await;
    let app = env.app();
    run_rows(
        &app,
        &[
            // C1, C2, C3.
            (
                Some("192.168.1.20:3000"),
                Some("http://192.168.1.20:3000"),
                OK,
            ),
            (Some("[fe80::1]:3000"), Some("http://[fe80::1]:3000"), OK),
            (Some("[::1]:3000"), Some("http://[::1]:3000"), OK),
            (Some("192.168.1.20:3000"), None, OK),
            // C4.
            (Some("sous.example"), Some("http://sous.example"), NO),
            (
                Some("kitchen.local:3000"),
                Some("http://kitchen.local:3000"),
                NO,
            ),
            // C5.
            (Some("localhost"), None, OK),
            (Some("localhost:3000"), Some("http://localhost:3000"), OK),
            // C6.
            (
                Some("192.168.1.20:3000"),
                Some("http://192.168.1.50:8000"),
                NO,
            ),
            (
                Some("192.168.1.20:3000"),
                Some("http://192.168.1.20:8080"),
                NO,
            ),
            (Some("192.168.1.20:3000"), Some("https://evil.example"), NO),
            (Some("192.168.1.20:3000"), Some("null"), NO),
            // C7.
            (
                Some("192.168.1.20.sous.example"),
                Some("http://192.168.1.20.sous.example"),
                NO,
            ),
            (Some("999.1.1.1"), Some("http://999.1.1.1"), NO),
            (Some("1.2.3"), Some("http://1.2.3"), NO),
            (Some("0x7f.1"), Some("http://0x7f.1"), NO),
            (Some(""), None, NO),
            (None, None, NO),
        ],
    )
    .await;

    // C6: a listed origin is accepted.
    let listed = env.app_with(&[], &["http://192.168.1.50:8000"]);
    run_rows(
        &listed,
        &[(
            Some("192.168.1.20:3000"),
            Some("http://192.168.1.50:8000"),
            OK,
        )],
    )
    .await;

    // C8: a listed host replaces the defaults and turns the IP literal rule off.
    let named = env.app_with(&["sous.example"], &[]);
    run_rows(
        &named,
        &[
            (Some("sous.example"), Some("http://sous.example"), OK),
            (Some("localhost"), Some("http://localhost"), NO),
            (
                Some("192.168.1.20:3000"),
                Some("http://192.168.1.20:3000"),
                NO,
            ),
        ],
    )
    .await;
    let both = env.app_with(&["sous.example", "192.168.1.20"], &[]);
    run_rows(
        &both,
        &[(
            Some("192.168.1.20:3000"),
            Some("http://192.168.1.20:3000"),
            OK,
        )],
    )
    .await;
    // Blank entries count as no list.
    for blank in ["", " "] {
        let app = env.app_with(&[blank], &[]);
        run_rows(
            &app,
            &[
                (
                    Some("192.168.1.20:3000"),
                    Some("http://192.168.1.20:3000"),
                    OK,
                ),
                (Some("localhost"), None, OK),
                (Some("sous.example"), Some("http://sous.example"), NO),
            ],
        )
        .await;
    }

    // C9: Host and Origin are still the first answer.
    let reply = post_raw(
        &app,
        &[
            ("host", "192.168.1.20:3000"),
            ("origin", "https://evil.example"),
            ("content-type", "text/plain"),
        ],
        Body::from("not json"),
    )
    .await;
    assert_eq!(reply.status, NO);
}

#[tokio::test]
async fn the_media_type_is_checked_case_insensitively_with_parameters() {
    let env = Env::empty().await;
    let app = env.app();
    for (n, content_type) in [
        "application/json; charset=utf-8",
        "Application/JSON",
        "APPLICATION/JSON ; charset=UTF-8",
    ]
    .into_iter()
    .enumerate()
    {
        let reply = post_raw(
            &app,
            &[("host", "localhost"), ("content-type", content_type)],
            Body::from(json!({"displayName": format!("Name {n}")}).to_string()),
        )
        .await;
        assert_eq!(reply.status, StatusCode::CREATED, "{content_type}");
    }
    let body = || Body::from(json!({"displayName": "Other"}).to_string());
    for headers in [
        vec![("host", "localhost")],
        vec![("host", "localhost"), ("content-type", "text/plain")],
        vec![("host", "localhost"), ("content-type", "application/jsonx")],
        vec![
            ("host", "localhost"),
            ("content-type", "application/x-www-form-urlencoded"),
        ],
    ] {
        let reply = post_raw(&app, &headers, body()).await;
        assert_eq!(
            reply.status,
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "{headers:?}"
        );
        assert_eq!(reply.code(), "unsupported_media_type");
    }
    assert_eq!(env.rows().await, 3);
}

#[tokio::test]
async fn the_body_limit_is_64_kib() {
    let env = Env::empty().await;
    let app = env.app();
    let padded = |len: usize| {
        let core = r#"{"displayName":"Ana"}"#;
        format!("{core}{}", " ".repeat(len - core.len()))
    };
    for len in [65_537, 100_000] {
        let text = padded(len);
        let reply = post_raw(&app, &BASE_HEADERS, streamed(&text)).await;
        assert_eq!(
            (reply.status, reply.code().as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            "{len} bytes, no Content-Length"
        );
        let length = len.to_string();
        let reply = post_raw(
            &app,
            &[
                ("host", "localhost"),
                ("content-type", "application/json"),
                ("content-length", &length),
            ],
            Body::from(text),
        )
        .await;
        assert_eq!(
            (reply.status, reply.code().as_str()),
            (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large"),
            "{len} bytes, Content-Length"
        );
    }
    assert_eq!(env.rows().await, 0);
    // Exactly 64 KiB is accepted, with and without a Content-Length.
    let reply = post_raw(&app, &BASE_HEADERS, streamed(&padded(65_536))).await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
    let reply = post_raw(
        &app,
        &BASE_HEADERS,
        Body::from(padded(65_536).replace("Ana", "Ben")),
    )
    .await;
    assert_eq!(reply.status, StatusCode::CREATED, "{}", reply.text);
}

// ---- Methods, routing and failures ----

#[tokio::test]
async fn other_methods_are_405_with_the_allow_header() {
    let env = Env::empty().await;
    let app = env.app();
    for method in ["PUT", "DELETE", "PATCH", "OPTIONS"] {
        let reply = send(
            &app,
            Request::builder()
                .method(method)
                .uri("/api/members")
                .header("host", "localhost")
                .header("content-type", "application/json")
                .body(Body::from("{}"))
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(reply.headers["allow"], "GET,HEAD,POST", "{method}");
        assert_eq!(reply.text, "", "{method}");
    }
}

#[tokio::test]
async fn database_failures_are_503_without_details() {
    // Both pools closed.
    let env = Env::empty().await;
    let app = env.app();
    env.read.close().await;
    env.write.close().await;
    for reply in [get(&app).await, post_name(&app, "Ana").await] {
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(
            reply.json(),
            json!({"error": {
                "code": "service_unavailable",
                "message": "Meal plans are temporarily unavailable."
            }})
        );
    }

    // The table is gone.
    let env = Env::empty().await;
    let app = env.app();
    let mut c = env.writer().await;
    sqlx::query("DROP TABLE household_members")
        .execute(&mut c)
        .await
        .unwrap();
    for reply in [get(&app).await, post_name(&app, "Ana").await] {
        assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(reply.code(), "service_unavailable");
    }
}

#[tokio::test]
async fn a_failed_creation_releases_the_write_lock() {
    let env = Env::empty().await;
    let app = env.app();
    env.insert(ANA_ID, "Ana", "ana").await;
    // A duplicate, then a fresh name: the duplicate's transaction was rolled back.
    assert_eq!(post_name(&app, "ana").await.status, StatusCode::CONFLICT);
    assert_eq!(post_name(&app, "Ben").await.status, StatusCode::CREATED);
    let mut c = env.writer().await;
    sqlx::query(
        "INSERT INTO household_members (id, display_name, name_key) VALUES ('x', 'X', 'x')",
    )
    .execute(&mut c)
    .await
    .unwrap();
}

#[tokio::test]
async fn posting_without_a_write_configuration_is_503() {
    let env = Env::empty().await;
    let app = sous::app(env.read.clone(), clock());
    let reply = post_name(&app, "Ana").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(reply.code(), "service_unavailable");
    // Reading still works.
    assert_eq!(get(&app).await.json(), json!({"members": []}));
    assert_eq!(env.rows().await, 0);
}

#[tokio::test]
async fn existing_routes_are_untouched() {
    let env = Env::empty().await;
    let app = env.app();
    let request = |uri: &str| {
        Request::get(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap()
    };
    let reply = send(&app, request("/api/2026-11-11")).await;
    assert_eq!(reply.status, StatusCode::NOT_FOUND);
    assert_eq!(reply.code(), "week_not_found");
    let reply = send(&app, request("/api/profile")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json()["sections"].as_array().unwrap().len(), 5);
    let reply = send(&app, request("/api/2026")).await;
    assert_eq!(reply.status, StatusCode::OK);
    let reply = send(&app, request("/api/2026/44")).await;
    assert_eq!(reply.code(), "week_not_found");
    let reply = send(&app, request("/api/nothing")).await;
    assert_eq!(reply.code(), "not_found");
    // `members` is neither not_found nor an invalid week or date.
    let reply = send(&app, request("/api/members")).await;
    assert_eq!(reply.status, StatusCode::OK);
    assert!(reply.json().get("members").is_some());
    // Neither does the new route change the profile write.
    let reply = send(
        &app,
        Request::put("/api/profile/food")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(json!({"text": "x"}).to_string()))
            .unwrap(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::BAD_REQUEST);
}

// ---- OpenAPI ----

/// Whether `value` satisfies the component schema `name` of the OpenAPI document.
fn satisfies(spec: &Value, name: &str, value: &Value) -> bool {
    let schema = json!({
        "$ref": format!("#/components/schemas/{name}"),
        "components": spec["components"],
    });
    jsonschema::validator_for(&schema).unwrap().is_valid(value)
}

#[tokio::test]
async fn openapi_documents_the_member_routes_as_served() {
    let spec: Value = serde_json::from_str(OPENAPI).unwrap();
    let get_op = &spec["paths"]["/api/members"]["get"];
    let post_op = &spec["paths"]["/api/members"]["post"];
    assert_eq!(get_op["operationId"], "listMembers");
    assert_eq!(post_op["operationId"], "createMember");
    assert_eq!(
        get_op["responses"]["200"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MemberList"
    );
    assert_eq!(
        post_op["responses"]["201"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/Member"
    );
    assert_eq!(
        post_op["responses"]["409"]["content"]["application/json"]["schema"]["$ref"],
        "#/components/schemas/MemberNameTaken"
    );
    for status in ["201", "400", "403", "405", "409", "413", "415", "503"] {
        assert!(post_op["responses"][status].is_object(), "{status}");
    }
    let description = post_op["description"].as_str().unwrap();
    for needle in [
        "64 KiB",
        "trim",
        "80",
        "line break",
        "HEAD",
        "405",
        "case folding",
    ] {
        assert!(description.contains(needle), "{needle}");
    }
    assert!(
        get_op["description"].as_str().unwrap().contains("HEAD"),
        "HEAD is documented"
    );

    // Every object schema rejects additional properties, and the request has no length limits.
    let schemas = spec["components"]["schemas"].as_object().unwrap();
    for name in ["Member", "MemberList", "CreateMember", "MemberNameTaken"] {
        assert_eq!(schemas[name]["additionalProperties"], false, "{name}");
    }
    assert_eq!(
        schemas["MemberNameTaken"]["properties"]["error"]["additionalProperties"],
        false
    );
    let display_name = &schemas["CreateMember"]["properties"]["displayName"];
    assert_eq!(display_name["type"], "string");
    assert!(display_name.get("minLength").is_none() && display_name.get("maxLength").is_none());
    assert_eq!(schemas["CreateMember"]["required"], json!(["displayName"]));

    let env = Env::empty().await;
    let app = env.app();
    let mut emitted = Vec::new();
    let mut note = |reply: &Reply| {
        if let Some(code) = reply.json()["error"]["code"].as_str() {
            emitted.push(code.to_owned());
        }
    };

    // 200: the empty and the populated list.
    let empty = get(&app).await;
    assert!(satisfies(&spec, "MemberList", &empty.json()));
    let example = &get_op["responses"]["200"]["content"]["application/json"]["example"];
    assert!(satisfies(&spec, "MemberList", example));
    assert!(
        example["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| is_uuid_v4(m["id"].as_str().unwrap()))
    );

    // 201: the request example is accepted.
    let request_example = &post_op["requestBody"]["content"]["application/json"]["example"];
    assert!(satisfies(&spec, "CreateMember", request_example));
    let created = post_json(&app, request_example.clone()).await;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.text);
    assert!(satisfies(&spec, "Member", &created.json()));
    let created_example = &post_op["responses"]["201"]["content"]["application/json"]["example"];
    assert!(satisfies(&spec, "Member", created_example));
    assert_eq!(
        created_example["displayName"],
        created.json()["displayName"]
    );
    let populated = get(&app).await;
    assert!(satisfies(&spec, "MemberList", &populated.json()));
    // The schema is strict: an extra property is rejected.
    assert!(!satisfies(
        &spec,
        "Member",
        &json!({"id": created.json()["id"], "displayName": "Cleo", "x": 1})
    ));
    assert!(!satisfies(
        &spec,
        "MemberList",
        &json!({"members": [], "x": 1})
    ));
    assert!(!satisfies(
        &spec,
        "Member",
        &json!({"id": "not-a-uuid", "displayName": "Cleo"})
    ));

    // 409: the live body satisfies MemberNameTaken, and so does the example; neither is a plain Error.
    let taken = post_name(&app, "cleo").await;
    assert_eq!(taken.status, StatusCode::CONFLICT);
    note(&taken);
    assert!(satisfies(&spec, "MemberNameTaken", &taken.json()));
    assert!(!satisfies(&spec, "Error", &taken.json()));
    let taken_example = &post_op["responses"]["409"]["content"]["application/json"]["examples"]["member_name_taken"]
        ["value"];
    assert!(satisfies(&spec, "MemberNameTaken", taken_example));
    assert_eq!(taken_example["error"], taken.json()["error"]);
    assert_eq!(taken.json()["member"], created.json());

    // 400, 403, 413, 415: each documented example is what the server returns.
    let cases = [
        (
            post_json(&app, json!({"displayName": "x", "extra": 1})).await,
            "400",
            "invalid_input",
        ),
        (
            post_raw(
                &app,
                &[
                    ("host", "evil.example"),
                    ("content-type", "application/json"),
                ],
                Body::from(request_example.to_string()),
            )
            .await,
            "403",
            "forbidden",
        ),
        (
            post_text(&app, &" ".repeat(70_000)).await,
            "413",
            "payload_too_large",
        ),
        (
            post_raw(
                &app,
                &[("host", "localhost"), ("content-type", "text/plain")],
                Body::from("x"),
            )
            .await,
            "415",
            "unsupported_media_type",
        ),
    ];
    for (reply, status, code) in cases {
        assert_eq!(reply.status.as_str(), status, "{code}: {}", reply.text);
        assert_eq!(reply.code(), code);
        assert_eq!(
            post_op["responses"][status]["content"]["application/json"]["examples"][code]["value"],
            reply.json(),
            "{code}"
        );
        assert!(satisfies(&spec, "Error", &reply.json()), "{code}");
        note(&reply);
    }
    // The other 400 messages are valid Error bodies too.
    for name in ["", &"x".repeat(81), "A\nB"] {
        let reply = post_name(&app, name).await;
        assert_eq!(reply.status, StatusCode::BAD_REQUEST);
        assert!(satisfies(&spec, "Error", &reply.json()));
    }

    // 503 and 405.
    let closed = Env::empty().await;
    let dead = closed.app();
    closed.read.close().await;
    let unavailable = get(&dead).await;
    assert_eq!(unavailable.status, StatusCode::SERVICE_UNAVAILABLE);
    for (op, label) in [(get_op, "get"), (post_op, "post")] {
        assert_eq!(
            op["responses"]["503"]["content"]["application/json"]["examples"]["service_unavailable"]
                ["value"],
            unavailable.json(),
            "{label}"
        );
    }
    assert!(satisfies(&spec, "Error", &unavailable.json()));
    note(&unavailable);
    let put = send(
        &app,
        Request::put("/api/members")
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(put.status, StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(put.headers["allow"], "GET,HEAD,POST");
    assert!(
        post_op["responses"]["405"]["description"]
            .as_str()
            .unwrap()
            .contains("GET,HEAD,POST")
    );

    // The error-code enum holds every code this route emits.
    let codes = schemas["Error"]["properties"]["error"]["properties"]["code"]["enum"]
        .as_array()
        .unwrap();
    for code in [
        "forbidden",
        "unsupported_media_type",
        "payload_too_large",
        "invalid_input",
        "member_name_taken",
        "service_unavailable",
    ] {
        assert!(codes.contains(&json!(code)), "{code}");
        assert!(emitted.iter().any(|e| e == code), "{code} was not emitted");
    }
    for code in &emitted {
        assert!(codes.contains(&json!(code)), "{code}");
    }
}
