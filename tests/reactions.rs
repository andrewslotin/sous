//! Meal reactions (feature 23): storage, `PUT`/`DELETE /api/meals/{mealId}/reactions/{memberId}`,
//! preservation on full-week replacement, and the week page payload.
use axum::Router;
use axum::body::Body;
use axum::http::{HeaderMap, Method, Request, StatusCode};
use chrono::TimeZone;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sous::calendar::Clock;
use sous::model::WeekInput;
use sous::{McpConfig, db, queries, save};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use std::path::PathBuf;
use tempfile::TempDir;
use tower::ServiceExt;

const FIXTURE: &str = include_str!("../fixtures/2026-w44.sql");
const OPENAPI: &str = include_str!("../docs/openapi.json");

const ANA: &str = "000000c1-0000-4000-8000-000000000001";
const BEN: &str = "000000c1-0000-4000-8000-000000000002";
const ZED: &str = "000000c1-0000-4000-8000-000000000fff";
const MON_BREAKFAST: &str = "00000003-0000-4000-8000-000000000011";
const MISSING: &str = "00000003-0000-4000-8000-0000000000ff";

struct Env {
    _dir: TempDir,
    path: PathBuf,
    read: SqlitePool,
    write: SqlitePool,
}

impl Env {
    /// Migrated, with week 44 and members Ana and Ben (and Zed, whose id sorts first but name last).
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        db::migrate(&path).await.unwrap();
        let env = Env {
            read: db::open_read_pool(&path).await.unwrap(),
            write: db::open_write_pool(&path).await.unwrap(),
            _dir: dir,
            path,
        };
        let mut c = env.writer().await;
        sqlx::raw_sql(FIXTURE).execute(&mut c).await.unwrap();
        for (id, name, key) in [
            (ANA, "Ana", "ana"),
            (BEN, "Ben", "ben"),
            (ZED, "Zed", "zed"),
        ] {
            sqlx::query(
                "INSERT INTO household_members (id, display_name, name_key) VALUES (?, ?, ?)",
            )
            .bind(id)
            .bind(name)
            .bind(key)
            .execute(&mut c)
            .await
            .unwrap();
        }
        env
    }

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

    async fn exec(&self, sql: impl Into<String>) {
        let mut c = self.writer().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(sql.into()))
            .execute(&mut c)
            .await
            .unwrap();
    }

    async fn stored(&self) -> Vec<(String, String, String)> {
        sqlx::query_as(
            "SELECT meal_id, member_id, value FROM meal_reactions ORDER BY meal_id, member_id",
        )
        .fetch_all(&self.read)
        .await
        .unwrap()
    }

    /// Week 44's meal ids by weekday, then position.
    async fn meal_ids(&self) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT m.id FROM meals m JOIN days d ON d.id = m.day_id ORDER BY d.weekday, m.position",
        )
        .fetch_all(&self.read)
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

const JSON_HEADERS: [(&str, &str); 2] =
    [("host", "localhost"), ("content-type", "application/json")];

fn uri(meal: &str, member: &str) -> String {
    format!("/api/meals/{meal}/reactions/{member}")
}

async fn raw(
    app: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> Reply {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    send(app, builder.body(body).unwrap()).await
}

async fn put_text(app: &Router, meal: &str, member: &str, body: &str) -> Reply {
    raw(
        app,
        Method::PUT,
        &uri(meal, member),
        &JSON_HEADERS,
        Body::from(body.to_owned()),
    )
    .await
}

async fn put(app: &Router, meal: &str, member: &str, value: &str) -> Reply {
    put_text(app, meal, member, &json!({ "value": value }).to_string()).await
}

async fn delete(app: &Router, meal: &str, member: &str) -> Reply {
    raw(
        app,
        Method::DELETE,
        &uri(meal, member),
        &[("host", "localhost")],
        Body::empty(),
    )
    .await
}

fn page_json(html: &str) -> Value {
    let marker = "<script id=\"sous-page\" type=\"application/json\">";
    let start = html.find(marker).expect("sous-page script") + marker.len();
    let end = start + html[start..].find("</script>").unwrap();
    serde_json::from_str(&html[start..end]).unwrap()
}

async fn page(app: &Router, path: &str) -> (StatusCode, Value) {
    let reply = send(
        app,
        Request::get(path)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    (reply.status, page_json(&reply.text))
}

fn reaction(meal: &str, member: &str, value: &str) -> Value {
    json!({"mealId": meal, "memberId": member, "value": value})
}

// ---- Set, replace, clear ----

#[tokio::test]
async fn set_replace_and_clear() {
    let env = Env::new().await;
    let app = env.app();

    let reply = put(&app, MON_BREAKFAST, ANA, "like").await;
    assert_eq!(reply.status, StatusCode::OK);
    assert_eq!(reply.json(), reaction(MON_BREAKFAST, ANA, "like"));
    assert_eq!(
        env.stored().await,
        [(MON_BREAKFAST.into(), ANA.into(), "like".into())]
    );

    // The same value again changes nothing.
    let reply = put(&app, MON_BREAKFAST, ANA, "like").await;
    assert_eq!(reply.json(), reaction(MON_BREAKFAST, ANA, "like"));
    assert_eq!(env.stored().await.len(), 1);

    let reply = put(&app, MON_BREAKFAST, ANA, "dislike").await;
    assert_eq!(reply.json(), reaction(MON_BREAKFAST, ANA, "dislike"));
    assert_eq!(env.stored().await[0].2, "dislike");

    // A body and content type on DELETE are ignored.
    let reply = raw(
        &app,
        Method::DELETE,
        &uri(MON_BREAKFAST, ANA),
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::from("garbage"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::NO_CONTENT);
    assert_eq!(reply.text, "");
    assert!(env.stored().await.is_empty());

    // Clearing again still succeeds.
    assert_eq!(
        delete(&app, MON_BREAKFAST, ANA).await.status,
        StatusCode::NO_CONTENT
    );
}

#[tokio::test]
async fn reactions_are_independent() {
    let env = Env::new().await;
    let app = env.app();
    let meals = env.meal_ids().await;
    put(&app, &meals[0], ANA, "like").await;
    put(&app, &meals[0], BEN, "dislike").await;
    put(&app, &meals[1], ANA, "dislike").await;
    assert_eq!(env.stored().await.len(), 3);

    delete(&app, &meals[0], ANA).await;
    let stored = env.stored().await;
    assert_eq!(stored.len(), 2);
    assert!(
        stored
            .iter()
            .any(|r| r.0 == meals[0] && r.1 == BEN && r.2 == "dislike")
    );
    assert!(
        stored
            .iter()
            .any(|r| r.0 == meals[1] && r.1 == ANA && r.2 == "dislike")
    );

    // Meals with the same name are separate occurrences; nothing is copied.
    env.exec(&format!(
        "UPDATE meals SET name = (SELECT name FROM meals WHERE id = '{}') WHERE id = '{}'",
        meals[0], meals[2]
    ))
    .await;
    assert!(!env.stored().await.iter().any(|r| r.0 == meals[2]));
}

// ---- Status order and malformed input ----

#[tokio::test]
async fn status_order() {
    let env = Env::new().await;
    let app = env.app_with(&[], &[]);
    let big = format!("{{\"value\":\"{}\"}}", "x".repeat(70 * 1024));

    // 403 beats a bad id.
    let reply = raw(
        &app,
        Method::PUT,
        &uri("bad", "bad"),
        &[
            ("host", "evil.example"),
            ("content-type", "application/json"),
        ],
        Body::from("{}"),
    )
    .await;
    assert_eq!(
        (reply.status, reply.code()),
        (StatusCode::FORBIDDEN, "forbidden".into())
    );

    // 400 (path) beats 415.
    let reply = raw(
        &app,
        Method::PUT,
        &uri("bad", MISSING),
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.code(), "invalid_input");

    // meal_not_found beats member_not_found.
    let missing_member = "000000c1-0000-4000-8000-0000000000ff";
    let reply = put(&app, MISSING, missing_member, "like").await;
    assert_eq!(
        (reply.status, reply.code()),
        (StatusCode::NOT_FOUND, "meal_not_found".into())
    );

    // member_not_found beats 415.
    let reply = raw(
        &app,
        Method::PUT,
        &uri(MON_BREAKFAST, missing_member),
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::from("x"),
    )
    .await;
    assert_eq!(reply.code(), "member_not_found");

    // 415 beats 413; 413 beats 400.
    let reply = raw(
        &app,
        Method::PUT,
        &uri(MON_BREAKFAST, ANA),
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::from(big.clone()),
    )
    .await;
    assert_eq!(reply.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);
    let reply = put_text(&app, MON_BREAKFAST, ANA, &big).await;
    assert_eq!(
        (reply.status, reply.code()),
        (StatusCode::PAYLOAD_TOO_LARGE, "payload_too_large".into())
    );

    // DELETE: 404s come before nothing else it ignores.
    let reply = delete(&app, MISSING, missing_member).await;
    assert_eq!(reply.code(), "meal_not_found");
    let reply = delete(&app, MON_BREAKFAST, missing_member).await;
    assert_eq!(reply.code(), "member_not_found");
    assert!(env.stored().await.is_empty());
}

#[tokio::test]
async fn malformed_input_is_rejected() {
    let env = Env::new().await;
    let app = env.app();

    for (meal, member) in [
        ("%FF", ANA),
        (MON_BREAKFAST, "%FF"),
        (MON_BREAKFAST, &ANA.to_uppercase()),
        ("nope", ANA),
    ] {
        let reply = put(&app, meal, member, "like").await;
        assert_eq!(
            (reply.status, reply.code()),
            (StatusCode::BAD_REQUEST, "invalid_input".into()),
            "{meal} {member}"
        );
        assert_eq!(
            delete(&app, meal, member).await.status,
            StatusCode::BAD_REQUEST
        );
    }

    for body in [
        "",
        "not json",
        "[]",
        r#"[{"value":"like"}]"#,
        r#"{"value":"Like"}"#,
        r#"{"value":"LIKE"}"#,
        r#"{"value":null}"#,
        r#"{"value":1}"#,
        r#"{}"#,
        r#"{"value":"like","extra":1}"#,
        r#""like""#,
    ] {
        let reply = put_text(&app, MON_BREAKFAST, ANA, body).await;
        assert_eq!(
            (reply.status, reply.code()),
            (StatusCode::BAD_REQUEST, "invalid_input".into()),
            "{body}"
        );
    }
    assert!(env.stored().await.is_empty());

    // Media type: case-insensitive, with parameters.
    let reply = raw(
        &app,
        Method::PUT,
        &uri(MON_BREAKFAST, ANA),
        &[
            ("host", "localhost"),
            ("content-type", "Application/JSON; charset=utf-8"),
        ],
        Body::from(r#"{"value":"like"}"#),
    )
    .await;
    assert_eq!(reply.status, StatusCode::OK);
}

#[tokio::test]
async fn host_and_origin_checks() {
    let env = Env::new().await;
    let app = env.app_with(&["sous.test"], &["https://app.test"]);
    let body = || Body::from(r#"{"value":"like"}"#);
    let go = |headers: Vec<(&'static str, &'static str)>| {
        let app = app.clone();
        async move {
            let mut h = vec![("content-type", "application/json")];
            h.extend(headers);
            raw(&app, Method::PUT, &uri(MON_BREAKFAST, ANA), &h, body())
                .await
                .status
        }
    };
    assert_eq!(go(vec![("host", "sous.test")]).await, StatusCode::OK);
    assert_eq!(
        go(vec![("host", "sous.test"), ("origin", "http://sous.test")]).await,
        StatusCode::OK
    );
    assert_eq!(
        go(vec![("host", "sous.test"), ("origin", "https://sous.test")]).await,
        StatusCode::OK
    );
    assert_eq!(
        go(vec![("host", "sous.test"), ("origin", "https://app.test")]).await,
        StatusCode::OK
    );
    assert_eq!(
        go(vec![("host", "sous.test"), ("origin", "https://evil.test")]).await,
        StatusCode::FORBIDDEN
    );
    assert_eq!(go(vec![("host", "evil.test")]).await, StatusCode::FORBIDDEN);
    let reply = raw(
        &app,
        Method::DELETE,
        &uri(MON_BREAKFAST, ANA),
        &[("host", "sous.test"), ("origin", "https://evil.test")],
        Body::empty(),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

/// PUT and DELETE with the given `Host` and `Origin` (either may be absent); both must answer alike.
async fn both_from(app: &Router, host: Option<&str>, origin: Option<&str>, allowed: bool) {
    let mut headers = vec![("content-type", "application/json")];
    headers.extend(host.map(|host| ("host", host)));
    headers.extend(origin.map(|origin| ("origin", origin)));
    let (put_status, delete_status) = if allowed {
        (StatusCode::OK, StatusCode::NO_CONTENT)
    } else {
        (StatusCode::FORBIDDEN, StatusCode::FORBIDDEN)
    };
    let put = raw(
        app,
        Method::PUT,
        &uri(MON_BREAKFAST, ANA),
        &headers,
        Body::from(r#"{"value":"like"}"#),
    )
    .await;
    assert_eq!(put.status, put_status, "PUT {host:?} {origin:?}");
    let delete = raw(
        app,
        Method::DELETE,
        &uri(MON_BREAKFAST, ANA),
        &headers,
        Body::empty(),
    )
    .await;
    assert_eq!(delete.status, delete_status, "DELETE {host:?} {origin:?}");
}

#[tokio::test]
async fn ip_literal_hosts_are_accepted_by_default() {
    let env = Env::new().await;
    let app = env.app();
    let lan = "192.168.1.20:3000";
    let lan_origin = "http://192.168.1.20:3000";
    for (host, origin, allowed) in [
        // C1, C2, C3.
        (Some(lan), Some(lan_origin), true),
        (Some("[fe80::1]:3000"), Some("http://[fe80::1]:3000"), true),
        (Some("[::1]:3000"), Some("http://[::1]:3000"), true),
        (Some(lan), None, true),
        // C4.
        (Some("sous.example"), Some("http://sous.example"), false),
        (
            Some("kitchen.local:3000"),
            Some("http://kitchen.local:3000"),
            false,
        ),
        // C5.
        (Some("localhost"), None, true),
        (Some("localhost:3000"), Some("http://localhost:3000"), true),
        // C6.
        (Some(lan), Some("http://192.168.1.50:8000"), false),
        (Some(lan), Some("http://192.168.1.20:8080"), false),
        (Some(lan), Some("https://evil.example"), false),
        (Some(lan), Some("null"), false),
        // C7.
        (
            Some("192.168.1.20.sous.example"),
            Some("http://192.168.1.20.sous.example"),
            false,
        ),
        (Some("999.1.1.1"), Some("http://999.1.1.1"), false),
        (Some("1.2.3"), Some("http://1.2.3"), false),
        (Some("0x7f.1"), Some("http://0x7f.1"), false),
        (Some(""), None, false),
        (None, None, false),
    ] {
        both_from(&app, host, origin, allowed).await;
    }

    // C6: a listed origin is accepted.
    let listed = env.app_with(&[], &["http://192.168.1.50:8000"]);
    both_from(&listed, Some(lan), Some("http://192.168.1.50:8000"), true).await;

    // C8: a listed host replaces the defaults and turns the IP literal rule off.
    let named = env.app_with(&["sous.example"], &[]);
    both_from(
        &named,
        Some("sous.example"),
        Some("http://sous.example"),
        true,
    )
    .await;
    both_from(&named, Some("localhost"), Some("http://localhost"), false).await;
    both_from(&named, Some(lan), Some(lan_origin), false).await;
    let both = env.app_with(&["sous.example", "192.168.1.20"], &[]);
    both_from(&both, Some(lan), Some(lan_origin), true).await;
    for blank in ["", " "] {
        let app = env.app_with(&[blank], &[]);
        both_from(&app, Some(lan), Some(lan_origin), true).await;
        both_from(&app, Some("localhost"), None, true).await;
        both_from(
            &app,
            Some("sous.example"),
            Some("http://sous.example"),
            false,
        )
        .await;
    }

    // C9: Host and Origin are still the first answer, even for an unknown meal or a bad body.
    let headers = [
        ("host", lan),
        ("origin", "https://evil.example"),
        ("content-type", "text/plain"),
    ];
    let reply = raw(
        &app,
        Method::PUT,
        &uri(MISSING, ANA),
        &headers,
        Body::from("not json"),
    )
    .await;
    assert_eq!(reply.status, StatusCode::FORBIDDEN);
}

#[tokio::test]
async fn unavailable_cases() {
    let env = Env::new().await;

    // No write configuration.
    let app = sous::app(env.read.clone(), clock());
    for reply in [
        put(&app, MON_BREAKFAST, ANA, "like").await,
        delete(&app, MON_BREAKFAST, ANA).await,
    ] {
        assert_eq!(
            (reply.status, reply.code()),
            (
                StatusCode::SERVICE_UNAVAILABLE,
                "service_unavailable".into()
            )
        );
    }

    // A failing table is 503 without details, and the write lock is released.
    let app = env.app();
    env.exec("ALTER TABLE meal_reactions RENAME TO meal_reactions_gone")
        .await;
    let reply = put(&app, MON_BREAKFAST, ANA, "like").await;
    assert_eq!(reply.status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(!reply.text.contains("meal_reactions"));
    assert_eq!(
        delete(&app, MON_BREAKFAST, ANA).await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
    env.exec("ALTER TABLE meal_reactions_gone RENAME TO meal_reactions")
        .await;
    assert_eq!(
        put(&app, MON_BREAKFAST, ANA, "like").await.status,
        StatusCode::OK
    );

    // A closed write pool.
    env.write.close().await;
    assert_eq!(
        put(&app, MON_BREAKFAST, ANA, "dislike").await.status,
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn other_methods_get_405() {
    let env = Env::new().await;
    let app = env.app();
    for method in [Method::GET, Method::HEAD, Method::POST, Method::PATCH] {
        let reply = raw(
            &app,
            method.clone(),
            &uri(MON_BREAKFAST, ANA),
            &[("host", "localhost")],
            Body::empty(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::METHOD_NOT_ALLOWED, "{method}");
        assert_eq!(reply.headers["allow"], "PUT,DELETE");
        assert_eq!(reply.text, "");
    }
}

// ---- Constraints and cascades ----

#[tokio::test]
async fn constraints_and_cascades() {
    let env = Env::new().await;
    let app = env.app();
    let meals = env.meal_ids().await;
    for meal in &meals[..3] {
        put(&app, meal, ANA, "like").await;
        put(&app, meal, BEN, "dislike").await;
    }
    assert_eq!(env.stored().await.len(), 6);

    let mut c = env.writer().await;
    assert!(
        sqlx::query("INSERT INTO meal_reactions (meal_id, member_id, value) VALUES (?, ?, 'meh')")
            .bind(&meals[3])
            .bind(ANA)
            .execute(&mut c)
            .await
            .is_err()
    );
    assert!(
        sqlx::query("INSERT INTO meal_reactions (meal_id, member_id, value) VALUES (?, ?, 'like')")
            .bind(&meals[0])
            .bind(ANA)
            .execute(&mut c)
            .await
            .is_err(),
        "primary key"
    );
    assert!(
        sqlx::query("INSERT INTO meal_reactions (meal_id, member_id, value) VALUES (?, ?, 'like')")
            .bind(MISSING)
            .bind(ANA)
            .execute(&mut c)
            .await
            .is_err(),
        "foreign key"
    );

    sqlx::query("DELETE FROM household_members WHERE id = ?")
        .bind(BEN)
        .execute(&mut c)
        .await
        .unwrap();
    assert!(env.stored().await.iter().all(|r| r.1 == ANA));
    assert_eq!(env.stored().await.len(), 3);

    sqlx::query("DELETE FROM meals WHERE id = ?")
        .bind(&meals[0])
        .execute(&mut c)
        .await
        .unwrap();
    assert_eq!(env.stored().await.len(), 2);

    sqlx::query("DELETE FROM days WHERE id = (SELECT day_id FROM meals WHERE id = ?)")
        .bind(&meals[1])
        .execute(&mut c)
        .await
        .unwrap();
    assert!(env.stored().await.iter().all(|r| r.0 != meals[1]));
}

// ---- Full-week replacement ----

async fn week_input(env: &Env, week: u32) -> Value {
    let revised = queries::get_week(&env.read, 2026, week).await.unwrap();
    let mut doc = serde_json::to_value(&revised.document).unwrap();
    let root = doc.as_object_mut().unwrap();
    root.remove("schemaVersion");
    let w = root["week"].as_object_mut().unwrap();
    for key in ["isoYear", "isoWeek", "startDate", "endDate"] {
        w.remove(key);
    }
    let days = root["days"].as_array_mut().unwrap();
    days.retain(|d| !d["id"].is_null());
    for day in days {
        day.as_object_mut().unwrap().remove("date");
    }
    doc
}

fn parse(input: &Value) -> WeekInput {
    serde_json::from_value(input.clone()).unwrap()
}

#[tokio::test]
async fn replacement_keeps_reactions_of_kept_meals() {
    let env = Env::new().await;
    let app = env.app();
    let before = queries::get_week(&env.read, 2026, 44).await.unwrap();
    let mut input = week_input(&env, 44).await;

    // Move the Monday breakfast to the end of Tuesday; replace Tuesday's dinner by a clone with a new id.
    let days = input["days"].as_array_mut().unwrap();
    let moved = days[0]["meals"].as_array_mut().unwrap().remove(0);
    assert_eq!(moved["id"], MON_BREAKFAST);
    let removed_id = "00000003-0000-4000-8000-000000000015";
    let tue = days[1]["meals"].as_array_mut().unwrap();
    let dinner_index = tue.iter().position(|m| m["id"] == removed_id).unwrap();
    let mut clone = tue[dinner_index].clone();
    clone["id"] = json!("00000003-0000-4000-8000-0000000000aa");
    for step in clone["steps"].as_array_mut().unwrap() {
        step["id"] = json!(format!(
            "00000004-0000-4000-8000-{:012x}",
            0xa000 + step["text"].as_str().unwrap().len()
        ));
    }
    tue[dinner_index] = clone;
    tue.push(moved);

    put(&app, MON_BREAKFAST, ANA, "like").await;
    put(&app, MON_BREAKFAST, BEN, "dislike").await;
    put(&app, removed_id, ANA, "like").await;

    save::save_week(&env.write, 2026, 44, Some(&before.revision), parse(&input))
        .await
        .unwrap();

    assert_eq!(
        env.stored().await,
        [
            (MON_BREAKFAST.into(), ANA.into(), "like".into()),
            (MON_BREAKFAST.into(), BEN.into(), "dislike".into()),
        ]
    );
}

#[tokio::test]
async fn rejected_replacement_changes_nothing() {
    let env = Env::new().await;
    let app = env.app();
    let before = queries::get_week(&env.read, 2026, 44).await.unwrap();
    put(&app, MON_BREAKFAST, ANA, "like").await;

    // A stale revision.
    let input = week_input(&env, 44).await;
    let stale = save::save_week(&env.write, 2026, 44, Some("stale"), parse(&input)).await;
    assert!(stale.is_err());
    assert_eq!(env.stored().await.len(), 1);

    // A kept id from another week is rejected.
    let foreign = "00000003-0000-4000-8000-0000000000bb";
    env.exec(format!(
        "INSERT INTO weeks (id, iso_year, iso_week) VALUES ('00000001-0000-4000-8000-0000000000c2', 2026, 45); \
         INSERT INTO days (id, week_id, weekday) VALUES ('00000002-0000-4000-8000-0000000000c1', '00000001-0000-4000-8000-0000000000c2', 1); \
         INSERT INTO meals (id, day_id, position, type, name, description, kcal, protein_g, fat_g, carbs_g, fiber_g, for_two) \
         VALUES ('{foreign}', '00000002-0000-4000-8000-0000000000c1', 0, 'Dinner', 'Other', 'x', 1, 1, 1, 1, 1, 0);"
    ))
    .await;
    let mut bad = input.clone();
    let monday = bad["days"][0]["meals"].as_array_mut().unwrap();
    monday.truncate(1);
    monday[0]["id"] = json!(foreign);
    for (i, step) in monday[0]["steps"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .enumerate()
    {
        step["id"] = json!(format!("00000004-0000-4000-8000-{:012x}", 0xb000 + i));
    }
    let result = save::save_week(&env.write, 2026, 44, Some(&before.revision), parse(&bad)).await;
    assert!(result.is_err());
    assert_eq!(env.stored().await.len(), 1);
    let after = queries::get_week(&env.read, 2026, 44).await.unwrap();
    assert_eq!(after.revision, before.revision);
}

#[tokio::test]
async fn reactions_do_not_change_the_revision() {
    let env = Env::new().await;
    let app = env.app();
    let before = queries::get_week(&env.read, 2026, 44).await.unwrap();
    put(&app, MON_BREAKFAST, ANA, "like").await;
    put(&app, MON_BREAKFAST, ANA, "dislike").await;
    let mid = queries::get_week(&env.read, 2026, 44).await.unwrap();
    delete(&app, MON_BREAKFAST, ANA).await;
    let after = queries::get_week(&env.read, 2026, 44).await.unwrap();
    assert_eq!(before.revision, mid.revision);
    assert_eq!(before.revision, after.revision);

    let input = week_input(&env, 44).await;
    save::save_week(&env.write, 2026, 44, Some(&before.revision), parse(&input))
        .await
        .unwrap();
}

// ---- The page payload ----

#[tokio::test]
async fn week_page_embeds_members_and_ordered_reactions() {
    let env = Env::new().await;
    let app = env.app();
    let meals = env.meal_ids().await;
    // Scrambled insertion order.
    put(&app, &meals[3], BEN, "dislike").await;
    put(&app, &meals[0], ZED, "like").await;
    put(&app, &meals[0], BEN, "like").await;
    put(&app, &meals[0], ANA, "dislike").await;
    put(&app, &meals[5], ANA, "like").await;
    put(&app, &meals[1], ANA, "like").await;

    for path in ["/2026/44", "/2026-10-26"] {
        let (status, data) = page(&app, path).await;
        assert_eq!(status, StatusCode::OK);
        let member_names: Vec<&str> = data["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["displayName"].as_str().unwrap())
            .collect();
        assert_eq!(member_names, ["Ana", "Ben", "Zed"]);
        let got: Vec<(&str, &str, &str)> = data["reactions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| {
                (
                    r["mealId"].as_str().unwrap(),
                    r["memberId"].as_str().unwrap(),
                    r["value"].as_str().unwrap(),
                )
            })
            .collect();
        let want = [
            (meals[0].as_str(), ANA, "dislike"),
            (meals[0].as_str(), BEN, "like"),
            (meals[0].as_str(), ZED, "like"),
            (meals[1].as_str(), ANA, "like"),
            (meals[3].as_str(), BEN, "dislike"),
            (meals[5].as_str(), ANA, "like"),
        ];
        assert_eq!(got, want, "{path}");
    }

    // A missing plan carries neither key.
    let (_, data) = page(&app, "/2026/46").await;
    assert!(data.get("members").is_none() && data.get("reactions").is_none());
}

#[tokio::test]
async fn week_page_without_members_or_reactions() {
    let env = Env::new().await;
    env.exec("DELETE FROM household_members").await;
    let (status, data) = page(&env.app(), "/2026/44").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["members"], json!([]));
    assert_eq!(data["reactions"], json!([]));
}

#[tokio::test]
async fn page_read_is_one_snapshot() {
    let env = Env::new().await;
    let app = env.app();
    let result = queries::load_week_page_with_pause(&env.read, 2026, 44, async {
        put(&app, MON_BREAKFAST, ANA, "like").await;
    })
    .await
    .unwrap();
    assert!(result.reactions.is_empty());
    let next = queries::load_week_page(&env.read, 2026, 44).await.unwrap();
    assert_eq!(next.reactions.len(), 1);
}

fn contains_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|v| contains_key(v, key)),
        Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
        _ => false,
    }
}

#[tokio::test]
async fn page_embeds_only_its_own_weeks_reactions() {
    let env = Env::new().await;
    let other = "00000003-0000-4000-8000-0000000000bb";
    env.exec(format!(
        "INSERT INTO weeks (id, iso_year, iso_week) VALUES ('00000001-0000-4000-8000-0000000000c2', 2026, 45); \
         INSERT INTO days (id, week_id, weekday) VALUES ('00000002-0000-4000-8000-0000000000c1', '00000001-0000-4000-8000-0000000000c2', 1); \
         INSERT INTO meals (id, day_id, position, type, name, description, kcal, protein_g, fat_g, carbs_g, fiber_g, for_two) \
         VALUES ('{other}', '00000002-0000-4000-8000-0000000000c1', 0, 'Dinner', 'Other', 'x', 1, 1, 1, 1, 1, 0);"
    ))
    .await;
    let app = env.app();
    put(&app, MON_BREAKFAST, ANA, "like").await;
    put(&app, other, BEN, "dislike").await;

    let (status, data) = page(&app, "/2026/44").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        data["reactions"],
        json!([reaction(MON_BREAKFAST, ANA, "like")])
    );
    let (status, data) = page(&app, "/2026/45").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(data["reactions"], json!([reaction(other, BEN, "dislike")]));
}

#[tokio::test]
async fn week_api_has_no_reactions() {
    let env = Env::new().await;
    let app = env.app();
    put(&app, MON_BREAKFAST, ANA, "like").await;
    for path in ["/api/2026/44", "/api/2026-10-26"] {
        let reply = send(
            &app,
            Request::get(path)
                .header("host", "localhost")
                .body(Body::empty())
                .unwrap(),
        )
        .await;
        assert_eq!(reply.status, StatusCode::OK);
        let data = reply.json();
        assert!(
            !contains_key(&data, "reactions") && !contains_key(&data, "members"),
            "{path}"
        );
    }
    let revised = queries::get_week(&env.read, 2026, 44).await.unwrap();
    let doc = serde_json::to_value(&revised.document).unwrap();
    assert!(!contains_key(&doc, "reactions"));
}

// ---- Migration ----

#[tokio::test]
async fn upgrade_keeps_data_and_adds_empty_table() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("old.db");
    {
        let mut c = SqliteConnection::connect_with(
            &SqliteConnectOptions::new()
                .filename(&path)
                .create_if_missing(true)
                .foreign_keys(true),
        )
        .await
        .unwrap();
        let mut migrator = sqlx::migrate!();
        migrator.migrations = migrator
            .migrations
            .iter()
            .filter(|m| m.version <= 7)
            .cloned()
            .collect::<Vec<_>>()
            .into();
        migrator.run(&mut c).await.unwrap();
        sqlx::raw_sql(FIXTURE).execute(&mut c).await.unwrap();
        sqlx::query(
            "INSERT INTO household_members (id, display_name, name_key) VALUES (?, 'Ana', 'ana')",
        )
        .bind(ANA)
        .execute(&mut c)
        .await
        .unwrap();
    }
    db::migrate(&path).await.unwrap();
    let read = db::open_read_pool(&path).await.unwrap();
    let meals: i64 = sqlx::query_scalar("SELECT count(*) FROM meals")
        .fetch_one(&read)
        .await
        .unwrap();
    let members: i64 = sqlx::query_scalar("SELECT count(*) FROM household_members")
        .fetch_one(&read)
        .await
        .unwrap();
    let reactions: i64 = sqlx::query_scalar("SELECT count(*) FROM meal_reactions")
        .fetch_one(&read)
        .await
        .unwrap();
    assert!(meals > 0);
    assert_eq!((members, reactions), (1, 0));
}

// ---- OpenAPI ----

#[tokio::test]
async fn openapi_documents_the_reaction_route_as_served() {
    let spec: Value = serde_json::from_str(OPENAPI).unwrap();
    let path = &spec["paths"]["/api/meals/{mealId}/reactions/{memberId}"];
    assert_eq!(path["put"]["operationId"], "setMealReaction");
    assert_eq!(path["delete"]["operationId"], "clearMealReaction");
    for status in ["200", "400", "403", "404", "405", "413", "415", "503"] {
        assert!(path["put"]["responses"][status].is_object(), "put {status}");
    }
    for status in ["204", "400", "403", "404", "405", "503"] {
        assert!(
            path["delete"]["responses"][status].is_object(),
            "delete {status}"
        );
    }
    let codes: Vec<&str> =
        spec["components"]["schemas"]["Error"]["properties"]["error"]["properties"]["code"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c.as_str().unwrap())
            .collect();
    assert!(codes.contains(&"meal_not_found") && codes.contains(&"member_not_found"));

    let env = Env::new().await;
    let app = env.app();
    let validator = |name: &str| {
        let schema = json!({
            "$ref": format!("#/components/schemas/{name}"),
            "components": spec["components"],
        });
        jsonschema::validator_for(&schema).unwrap()
    };
    let ok = put(&app, MON_BREAKFAST, ANA, "like").await;
    assert!(validator("Reaction").is_valid(&ok.json()));
    assert!(validator("SetReaction").is_valid(&json!({"value": "dislike"})));
    assert!(!validator("SetReaction").is_valid(&json!({"value": "meh"})));
    assert!(!validator("SetReaction").is_valid(&json!({"value": "like", "x": 1})));

    // Documented examples equal the live error bodies.
    let missing_member = "000000c1-0000-4000-8000-0000000000ff";
    let examples = &path["put"]["responses"]["404"]["content"]["application/json"]["examples"];
    let live = put(&app, MISSING, ANA, "like").await.json();
    assert_eq!(examples["meal_not_found"]["value"], live);
    let live = put(&app, MON_BREAKFAST, missing_member, "like")
        .await
        .json();
    assert_eq!(examples["member_not_found"]["value"], live);
    let live = put_text(&app, MON_BREAKFAST, ANA, "[]").await.json();
    assert_eq!(
        path["put"]["responses"]["400"]["content"]["application/json"]["examples"]["invalid_input"]
            ["value"],
        live
    );
    let live = delete(&app, "x", "y").await.json();
    assert_eq!(
        path["delete"]["responses"]["400"]["content"]["application/json"]["examples"]["invalid_input"]
            ["value"],
        live
    );
    let live = raw(
        &app,
        Method::PUT,
        &uri(MON_BREAKFAST, ANA),
        &[("host", "nope.test"), ("content-type", "application/json")],
        Body::from("{}"),
    )
    .await
    .json();
    assert_eq!(
        path["put"]["responses"]["403"]["content"]["application/json"]["examples"]["forbidden"]["value"],
        live
    );
    let live = raw(
        &app,
        Method::PUT,
        &uri(MON_BREAKFAST, ANA),
        &[("host", "localhost"), ("content-type", "text/plain")],
        Body::empty(),
    )
    .await
    .json();
    assert_eq!(
        path["put"]["responses"]["415"]["content"]["application/json"]["examples"]["unsupported_media_type"]
            ["value"],
        live
    );
    let big = format!("{{\"value\":\"{}\"}}", "x".repeat(70 * 1024));
    let live = put_text(&app, MON_BREAKFAST, ANA, &big).await.json();
    assert_eq!(
        path["put"]["responses"]["413"]["content"]["application/json"]["examples"]["payload_too_large"]
            ["value"],
        live
    );
    let unconfigured = sous::app(env.read.clone(), clock());
    let live = put(&unconfigured, MON_BREAKFAST, ANA, "like").await.json();
    assert_eq!(
        path["put"]["responses"]["503"]["content"]["application/json"]["examples"]["service_unavailable"]
            ["value"],
        live
    );
}
