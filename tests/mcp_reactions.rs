//! Reaction-aware MCP planning (feature 24): members in `get_context`, reaction filters in `search_meals`,
//! and reactions in `search_meals`, `get_meal` and `get_week`, through the `/mcp` router.
use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use chrono::TimeZone;
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sous::calendar::Clock;
use sous::{McpConfig, db, queries};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, Row, SqliteConnection, SqlitePool};
use std::path::PathBuf;
use tempfile::TempDir;
use tower::ServiceExt;

const W44: &str = include_str!("../fixtures/2026-w44.sql");
const W44_WEEKLY: &str = include_str!("../fixtures/2026-w44-weekly.sql");
const HISTORY: &str = include_str!("../fixtures/2026-history.sql");

const ZED: &str = "000000d1-0000-4000-8000-000000000000";
const ANA: &str = "000000d1-0000-4000-8000-000000000001";
const BEN: &str = "000000d1-0000-4000-8000-000000000002";

const CASSEROLE_W41: &str = "000000c3-0000-4000-8000-000000000001";
const LEFTOVERS_W41: &str = "000000c3-0000-4000-8000-000000000002";
const RYE_W41: &str = "000000c3-0000-4000-8000-000000000003";
const CASSEROLE_W38: &str = "000000c3-0000-4000-8000-000000000004";
const MON_BREAKFAST: &str = "00000003-0000-4000-8000-000000000011";

const MEMBERS: [(&str, &str, &str); 3] = [
    (ZED, "Zed", "zed"),
    (ANA, "Ana", "ana"),
    (BEN, "Ben", "ben"),
];

/// The standard reactions: (meal, member, value).
const REACTIONS: [(&str, &str, &str); 6] = [
    (CASSEROLE_W41, ZED, "like"),
    (CASSEROLE_W41, ANA, "like"),
    (CASSEROLE_W41, BEN, "dislike"),
    (LEFTOVERS_W41, BEN, "like"),
    (RYE_W41, ANA, "dislike"),
    (MON_BREAKFAST, ZED, "like"),
];

// ---- Harness ----

struct Env {
    _dir: TempDir,
    path: PathBuf,
    read: SqlitePool,
    write: SqlitePool,
}

impl Env {
    /// Fixtures only: no members, no reactions.
    async fn fixtures() -> Self {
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
        for sql in [W44, W44_WEEKLY, HISTORY] {
            sqlx::raw_sql(sql).execute(&mut c).await.unwrap();
        }
        env
    }

    /// Fixtures, the three members and the standard reactions.
    async fn seeded() -> Self {
        let env = Self::fixtures().await;
        env.add_members().await;
        env.seed_reactions().await;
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

    async fn add_members(&self) {
        let mut c = self.writer().await;
        for (id, name, key) in MEMBERS {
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
    }

    async fn seed_reactions(&self) {
        let mut c = self.writer().await;
        for (meal, member, value) in REACTIONS {
            insert_reaction(&mut c, meal, member, value).await;
        }
    }

    async fn exec(&self, sql: &'static str) {
        let mut c = self.writer().await;
        sqlx::raw_sql(sql).execute(&mut c).await.unwrap();
    }

    fn app(&self) -> Router {
        sous::app_with_mcp(
            self.read.clone(),
            clock(),
            McpConfig {
                write_pool: self.write.clone(),
                allowed_hosts: vec![],
                allowed_origins: vec![],
            },
        )
    }

    /// Every row of every table, as text, for before/after comparisons.
    async fn dump(&self) -> Vec<String> {
        let mut c = self.writer().await;
        let tables: Vec<String> = sqlx::query(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .fetch_all(&mut c)
        .await
        .unwrap()
        .iter()
        .map(|row| row.get::<String, _>(0))
        .collect();
        let mut out = Vec::new();
        for table in tables {
            let columns: Vec<String> =
                sqlx::query("SELECT name FROM pragma_table_info(?) ORDER BY cid")
                    .bind(&table)
                    .fetch_all(&mut c)
                    .await
                    .unwrap()
                    .iter()
                    .map(|row| row.get::<String, _>(0))
                    .collect();
            let expr = columns
                .iter()
                .map(|c| format!("quote(\"{c}\")"))
                .collect::<Vec<_>>()
                .join(" || ',' || ");
            let sql = format!("SELECT {expr} FROM \"{table}\" ORDER BY 1");
            let rows = sqlx::query(sqlx::AssertSqlSafe(sql))
                .fetch_all(&mut c)
                .await
                .unwrap();
            out.push(format!("== {table}: {} rows", rows.len()));
            out.extend(rows.iter().map(|row| row.get::<String, _>(0)));
        }
        out
    }
}

async fn insert_reaction(c: &mut SqliteConnection, meal: &str, member: &str, value: &str) {
    sqlx::query("INSERT INTO meal_reactions (meal_id, member_id, value) VALUES (?, ?, ?)")
        .bind(meal)
        .bind(member)
        .bind(value)
        .execute(c)
        .await
        .unwrap();
}

/// Monday 2026-10-26, 2026-W44, in Berlin.
fn clock() -> Clock {
    Clock::fixed(
        "Europe/Berlin".parse().unwrap(),
        chrono::Utc.with_ymd_and_hms(2026, 10, 26, 8, 0, 0).unwrap(),
    )
}

fn meta() -> Value {
    json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientInfo": {"name": "sous-test", "version": "1.0.0"},
        "io.modelcontextprotocol/clientCapabilities": {},
    })
}

async fn raw(app: &Router, request: Request<Body>) -> (StatusCode, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// A 2026-07-28 stateless request; returns the JSON-RPC `result`.
async fn modern(app: &Router, method: &str, mut params: Value) -> Value {
    let name = params["name"].as_str().map(str::to_owned);
    params["_meta"] = meta();
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut builder = Request::post("/mcp")
        .header("host", "localhost")
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .header("mcp-protocol-version", "2026-07-28")
        .header("mcp-method", method);
    if let Some(name) = name.as_deref().filter(|_| method == "tools/call") {
        builder = builder.header("mcp-name", name);
    }
    let (status, text) = raw(app, builder.body(Body::from(body.to_string())).unwrap()).await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let reply: Value = serde_json::from_str(&text).unwrap();
    assert!(reply.get("error").is_none(), "{reply}");
    reply["result"].clone()
}

async fn call(app: &Router, tool: &str, args: Value) -> Value {
    modern(app, "tools/call", json!({"name": tool, "arguments": args})).await
}

/// A tool call that must succeed; returns `structuredContent` and checks the text block matches.
async fn ok(app: &Router, tool: &str, args: Value) -> Value {
    let result = call(app, tool, args).await;
    assert_eq!(result["isError"], false, "{tool}: {result}");
    let structured = result["structuredContent"].clone();
    let content = result["content"].as_array().unwrap();
    assert_eq!(content.len(), 1);
    let text: Value = serde_json::from_str(content[0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(text, structured, "text block must hold the same JSON");
    structured
}

/// A tool call that must fail as a tool error; returns the error code. The result holds nothing but the error.
async fn err(app: &Router, tool: &str, args: Value) -> String {
    let result = call(app, tool, args).await;
    assert_eq!(result["isError"], true, "{tool}: {result}");
    let structured = result["structuredContent"].as_object().unwrap();
    assert_eq!(structured.len(), 1, "only an error: {result}");
    let error = &structured["error"];
    let code = error["code"].as_str().unwrap().to_owned();
    let message = error["message"].as_str().unwrap();
    assert_eq!(
        result["content"][0]["text"],
        format!("{code}: {message}").as_str()
    );
    code
}

async fn get_json(app: &Router, uri: &str) -> Value {
    let (status, text) = raw(
        app,
        Request::get(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{uri}: {text}");
    serde_json::from_str(&text).unwrap()
}

/// `PUT` (a value) or `DELETE` (none) on the reaction API.
async fn http_reaction(app: &Router, meal: &str, member: &str, value: Option<&str>) {
    let uri = format!("/api/meals/{meal}/reactions/{member}");
    let request = match value {
        Some(value) => Request::builder()
            .method(Method::PUT)
            .uri(uri)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .body(Body::from(json!({"value": value}).to_string()))
            .unwrap(),
        None => Request::builder()
            .method(Method::DELETE)
            .uri(uri)
            .header("host", "localhost")
            .body(Body::empty())
            .unwrap(),
    };
    let (status, text) = raw(app, request).await;
    assert!(status.is_success(), "{status}: {text}");
}

fn ids(result: &Value) -> Vec<String> {
    result["meals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["id"].as_str().unwrap().to_owned())
        .collect()
}

fn strings(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

fn fact(member: &str, name: &str, reaction: &str) -> Value {
    json!({"memberId": member, "displayName": name, "reaction": reaction})
}

fn contains_key(value: &Value, key: &str) -> bool {
    match value {
        Value::Object(map) => map.contains_key(key) || map.values().any(|v| contains_key(v, key)),
        Value::Array(items) => items.iter().any(|v| contains_key(v, key)),
        _ => false,
    }
}

/// Turns a `get_week` document into a `save_week` document by dropping the derived fields.
fn to_input(document: &Value) -> Value {
    let mut doc = document.clone();
    let root = doc.as_object_mut().unwrap();
    root.remove("schemaVersion");
    let week = root["week"].as_object_mut().unwrap();
    for key in ["isoYear", "isoWeek", "startDate", "endDate"] {
        week.remove(key);
    }
    let days = root["days"].as_array_mut().unwrap();
    days.retain(|d| !d["id"].is_null());
    for day in days {
        day.as_object_mut().unwrap().remove("date");
    }
    doc
}

fn week44() -> Value {
    json!({"isoYear": 2026, "isoWeek": 44})
}

// ---- AC1: get_context ----

#[tokio::test]
async fn get_context_lists_members_in_display_order() {
    let env = Env::fixtures().await;
    let app = env.app();
    let before = ok(&app, "get_context", json!({})).await;
    assert_eq!(before["members"], json!([]));

    env.add_members().await;
    let after = ok(&app, "get_context", json!({})).await;
    assert_eq!(
        after["members"],
        json!([
            {"id": ANA, "displayName": "Ana"},
            {"id": BEN, "displayName": "Ben"},
            {"id": ZED, "displayName": "Zed"},
        ])
    );
    for key in ["today", "timezone", "currentWeek", "profile"] {
        assert!(!after[key].is_null(), "{key}");
    }
    assert_eq!(after["today"], "2026-10-26");
    assert_eq!(after["timezone"], "Europe/Berlin");
    let (mut a, mut b) = (before.clone(), after.clone());
    a.as_object_mut().unwrap().remove("members");
    b.as_object_mut().unwrap().remove("members");
    assert_eq!(a, b, "everything but members is unchanged");
}

#[tokio::test]
async fn get_context_members_are_empty_without_members() {
    let env = Env::fixtures().await;
    let app = env.app();
    let context = ok(&app, "get_context", json!({})).await;
    assert_eq!(context["members"], json!([]));
}

// ---- AC2: search filters ----

#[tokio::test]
async fn search_meals_filters_by_member_and_reaction() {
    let env = Env::seeded().await;
    let app = env.app();
    let search = |args: Value| {
        let app = app.clone();
        async move { ids(&ok(&app, "search_meals", args).await) }
    };
    assert_eq!(
        search(json!({"query": "casserole"})).await,
        strings(&[LEFTOVERS_W41, CASSEROLE_W41, CASSEROLE_W38])
    );
    assert_eq!(
        search(json!({"memberId": ANA})).await,
        strings(&[CASSEROLE_W41, RYE_W41])
    );
    assert_eq!(
        search(json!({"reaction": "like"})).await,
        strings(&[MON_BREAKFAST, LEFTOVERS_W41, CASSEROLE_W41])
    );
    assert_eq!(
        search(json!({"memberId": ANA, "reaction": "dislike"})).await,
        strings(&[RYE_W41])
    );
    assert_eq!(
        search(json!({"memberId": BEN, "reaction": "like"})).await,
        strings(&[LEFTOVERS_W41])
    );
    assert_eq!(
        search(json!({"query": "casserole", "reaction": "like"})).await,
        strings(&[LEFTOVERS_W41, CASSEROLE_W41])
    );
    assert_eq!(
        search(json!({"query": "casserole", "reaction": "like", "fromDate": "2026-10-08"})).await,
        strings(&[LEFTOVERS_W41])
    );
    assert_eq!(
        search(json!({"memberId": ANA, "toDate": "2026-10-06"})).await,
        strings(&[RYE_W41])
    );
    assert_eq!(
        search(json!({"memberId": ZED, "reaction": "dislike"})).await,
        Vec::<String>::new()
    );
}

#[tokio::test]
async fn search_meals_cursor_pages_through_reaction_filters() {
    let env = Env::seeded().await;
    let app = env.app();
    let mut seen = Vec::new();
    let mut cursor = Value::Null;
    for round in 0..3 {
        let mut args = json!({"reaction": "like", "limit": 1});
        if !cursor.is_null() {
            args["cursor"] = cursor.clone();
        }
        let page = ok(&app, "search_meals", args).await;
        seen.extend(ids(&page));
        cursor = page["nextCursor"].clone();
        assert_eq!(cursor.is_null(), round == 2, "round {round}");
    }
    assert_eq!(
        seen,
        strings(&[MON_BREAKFAST, LEFTOVERS_W41, CASSEROLE_W41])
    );

    // The same holds with a member filter.
    let first = ok(&app, "search_meals", json!({"memberId": ANA, "limit": 1})).await;
    assert_eq!(ids(&first), strings(&[CASSEROLE_W41]));
    let second = ok(
        &app,
        "search_meals",
        json!({"memberId": ANA, "limit": 1, "cursor": first["nextCursor"]}),
    )
    .await;
    assert_eq!(ids(&second), strings(&[RYE_W41]));
    assert!(second["nextCursor"].is_null());
}

// ---- AC3 / AC4: reactions in results ----

#[tokio::test]
async fn search_results_carry_every_reaction_in_roster_order() {
    let env = Env::seeded().await;
    let app = env.app();
    let found = ok(
        &app,
        "search_meals",
        json!({"memberId": BEN, "reaction": "dislike"}),
    )
    .await;
    assert_eq!(ids(&found), strings(&[CASSEROLE_W41]));
    assert_eq!(
        found["meals"][0]["reactions"],
        json!([
            fact(ANA, "Ana", "like"),
            fact(BEN, "Ben", "dislike"),
            fact(ZED, "Zed", "like"),
        ])
    );

    let found = ok(&app, "search_meals", json!({"query": "casserole"})).await;
    let by_id = |id: &str| {
        found["meals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()
            .clone()
    };
    assert_eq!(by_id(CASSEROLE_W38)["reactions"], json!([]));
    assert_eq!(
        by_id(LEFTOVERS_W41)["reactions"],
        json!([fact(BEN, "Ben", "like")])
    );
    for meal in found["meals"].as_array().unwrap() {
        for reaction in meal["reactions"].as_array().unwrap() {
            assert!(["like", "dislike"].contains(&reaction["reaction"].as_str().unwrap()));
            assert_eq!(reaction.as_object().unwrap().len(), 3);
        }
    }
    // Nothing is invented for members without a reaction.
    assert_eq!(
        by_id(CASSEROLE_W41)["reactions"].as_array().unwrap().len(),
        3
    );
    assert_eq!(
        by_id(LEFTOVERS_W41)["reactions"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test]
async fn get_meal_returns_its_reactions() {
    let env = Env::seeded().await;
    let app = env.app();
    let meal = ok(&app, "get_meal", json!({"mealId": CASSEROLE_W41})).await;
    let w41 = get_json(&app, "/api/2026/41").await;
    let mut expected = w41["days"][2]["meals"][0].clone();
    assert_eq!(expected["id"], CASSEROLE_W41);
    for (key, value) in [
        ("date", json!("2026-10-07")),
        ("weekday", json!(3)),
        ("isoYear", json!(2026)),
        ("isoWeek", json!(41)),
        ("weekPath", json!("/2026/41")),
    ] {
        expected[key] = value;
    }
    let mut without = meal.clone();
    let reactions = without
        .as_object_mut()
        .unwrap()
        .remove("reactions")
        .unwrap();
    assert_eq!(without, expected, "every existing field is unchanged");
    assert_eq!(
        reactions,
        json!([
            fact(ANA, "Ana", "like"),
            fact(BEN, "Ben", "dislike"),
            fact(ZED, "Zed", "like"),
        ])
    );

    let other = ok(&app, "get_meal", json!({"mealId": CASSEROLE_W38})).await;
    assert_eq!(other["reactions"], json!([]));
}

// ---- AC5 / AC6: get_week ----

#[tokio::test]
async fn get_week_lists_reactions_for_every_meal_in_document_order() {
    let env = Env::seeded().await;
    let app = env.app();
    let week = ok(&app, "get_week", week44()).await;
    let document_ids: Vec<Value> = week["document"]["days"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|day| day["meals"].as_array().unwrap())
        .map(|meal| meal["id"].clone())
        .collect();
    assert!(document_ids.len() > 1);
    let entries = week["mealReactions"].as_array().unwrap();
    let listed: Vec<Value> = entries.iter().map(|e| e["mealId"].clone()).collect();
    assert_eq!(listed, document_ids);
    for entry in entries {
        assert_eq!(entry.as_object().unwrap().len(), 2);
        if entry["mealId"] == MON_BREAKFAST {
            assert_eq!(entry["reactions"], json!([fact(ZED, "Zed", "like")]));
        } else {
            assert_eq!(entry["reactions"], json!([]), "{entry}");
        }
    }
    assert_eq!(week["document"], get_json(&app, "/api/2026/44").await);
    assert!(!contains_key(&week["document"], "reactions"));
}

#[tokio::test]
async fn changing_a_reaction_leaves_the_week_and_profile_alone() {
    let env = Env::seeded().await;
    let app = env.app();
    let original = ok(&app, "get_week", week44()).await;
    let profile = ok(&app, "get_context", json!({})).await["profile"].clone();

    http_reaction(&app, MON_BREAKFAST, ANA, Some("dislike")).await;
    let changed = ok(&app, "get_week", week44()).await;
    assert_ne!(changed["mealReactions"], original["mealReactions"]);
    assert_eq!(
        changed["mealReactions"][entry_index(&original, MON_BREAKFAST)]["reactions"],
        json!([fact(ANA, "Ana", "dislike"), fact(ZED, "Zed", "like")])
    );
    assert_eq!(changed["revision"], original["revision"]);
    assert_eq!(changed["document"], original["document"]);
    assert_eq!(ok(&app, "get_context", json!({})).await["profile"], profile);

    http_reaction(&app, MON_BREAKFAST, ZED, None).await;
    let cleared = ok(&app, "get_week", week44()).await;
    assert_eq!(
        cleared["mealReactions"][entry_index(&original, MON_BREAKFAST)]["reactions"],
        json!([fact(ANA, "Ana", "dislike")])
    );
    assert_eq!(cleared["revision"], original["revision"]);
    assert_eq!(cleared["document"], original["document"]);
    assert_eq!(ok(&app, "get_context", json!({})).await["profile"], profile);

    // The revision read before the changes still saves.
    let saved = ok(
        &app,
        "save_week",
        json!({
            "isoYear": 2026, "isoWeek": 44, "expectedRevision": original["revision"],
            "document": to_input(&original["document"]),
        }),
    )
    .await;
    let after = ok(&app, "get_week", week44()).await;
    assert_eq!(saved["revision"], after["revision"]);
    assert_eq!(after["mealReactions"], cleared["mealReactions"]);
}

fn entry_index(week: &Value, meal_id: &str) -> usize {
    week["mealReactions"]
        .as_array()
        .unwrap()
        .iter()
        .position(|e| e["mealId"] == meal_id)
        .unwrap()
}

#[tokio::test]
async fn save_week_keeps_reactions_of_retained_meals_only() {
    let env = Env::seeded().await;
    let app = env.app();
    let week = ok(&app, "get_week", week44()).await;
    let removed = week["mealReactions"].as_array().unwrap().last().unwrap()["mealId"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_ne!(removed, MON_BREAKFAST);
    {
        let mut c = env.writer().await;
        insert_reaction(&mut c, &removed, ANA, "dislike").await;
    }

    let mut input = to_input(&week["document"]);
    for day in input["days"].as_array_mut().unwrap() {
        day["meals"]
            .as_array_mut()
            .unwrap()
            .retain(|m| m["id"] != removed.as_str());
    }
    let saved = ok(
        &app,
        "save_week",
        json!({
            "isoYear": 2026, "isoWeek": 44, "expectedRevision": week["revision"], "document": input,
        }),
    )
    .await;
    assert!(!contains_key(&saved, "mealReactions"));
    assert!(!contains_key(&saved, "reactions"));

    let after = ok(&app, "get_week", week44()).await;
    let entries = after["mealReactions"].as_array().unwrap();
    assert_eq!(
        entries.len(),
        week["mealReactions"].as_array().unwrap().len() - 1
    );
    assert!(entries.iter().all(|e| e["mealId"] != removed.as_str()));
    assert_eq!(
        entries[entry_index(&after, MON_BREAKFAST)]["reactions"],
        json!([fact(ZED, "Zed", "like")])
    );
    let mut c = env.writer().await;
    for (meal, expected) in [(removed.as_str(), 0), (MON_BREAKFAST, 1)] {
        let count: i64 =
            sqlx::query_scalar("SELECT count(*) FROM meal_reactions WHERE meal_id = ?")
                .bind(meal)
                .fetch_one(&mut c)
                .await
                .unwrap();
        assert_eq!(count, expected, "{meal}");
    }

    // The save_week contract has no reactions or members.
    let listed = modern(&app, "tools/list", json!({})).await["tools"].clone();
    let tool = listed
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "save_week")
        .unwrap();
    for schema in [&tool["inputSchema"], &tool["outputSchema"]] {
        for key in ["reactions", "mealReactions", "members"] {
            assert!(!contains_key(schema, key), "{key}");
        }
    }
}

// ---- AC7: reactions stay on their meal record ----

#[tokio::test]
async fn reactions_stay_on_their_own_meal_record() {
    let env = Env::seeded().await;
    let app = env.app();
    let roster = ok(&app, "get_context", json!({})).await["members"].clone();
    let name_of = |id: &Value| {
        roster
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == *id)
            .unwrap()["displayName"]
            .clone()
    };

    let found = ok(&app, "search_meals", json!({"query": "casserole"})).await;
    let in_search = |id: &str| {
        found["meals"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["id"] == id)
            .unwrap()["reactions"]
            .clone()
    };
    assert_eq!(in_search(CASSEROLE_W41).as_array().unwrap().len(), 3);
    assert_eq!(in_search(CASSEROLE_W38), json!([]));

    let w41 = ok(&app, "get_week", json!({"isoYear": 2026, "isoWeek": 41})).await;
    let w38 = ok(&app, "get_week", json!({"isoYear": 2026, "isoWeek": 38})).await;
    let in_week =
        |week: &Value, id: &str| week["mealReactions"][entry_index(week, id)]["reactions"].clone();
    let reacted = ok(&app, "get_meal", json!({"mealId": CASSEROLE_W41})).await["reactions"].clone();
    let clean = ok(&app, "get_meal", json!({"mealId": CASSEROLE_W38})).await["reactions"].clone();
    assert_eq!(clean, json!([]));
    assert_eq!(in_week(&w38, CASSEROLE_W38), json!([]));
    assert_eq!(in_week(&w41, CASSEROLE_W41), reacted);
    assert_eq!(in_search(CASSEROLE_W41), reacted);

    for reaction in reacted.as_array().unwrap() {
        assert_eq!(reaction["displayName"], name_of(&reaction["memberId"]));
    }
}

// ---- AC8: bad input ----

#[tokio::test]
async fn search_meals_rejects_bad_member_and_reaction_arguments() {
    let env = Env::seeded().await;
    let app = env.app();
    let before = env.dump().await;

    assert_eq!(
        err(
            &app,
            "search_meals",
            json!({"memberId": "000000d1-0000-4000-8000-0000000000ff"})
        )
        .await,
        "member_not_found"
    );
    for args in [
        json!({"memberId": ANA.to_uppercase()}),
        json!({"memberId": "000000d1"}),
        json!({"memberId": 5}),
        json!({"reaction": "love"}),
        json!({"reaction": "Like"}),
        json!({"reaction": 1}),
        json!({"query": "casserole", "mood": "like"}),
        json!({}),
        json!({"query": ""}),
        json!({"memberId": "bad"}),
    ] {
        assert_eq!(
            err(&app, "search_meals", args.clone()).await,
            "invalid_input",
            "{args}"
        );
    }

    let like = ok(
        &app,
        "search_meals",
        json!({"reaction": "like", "limit": 1}),
    )
    .await["nextCursor"]
        .clone();
    let ana =
        ok(&app, "search_meals", json!({"memberId": ANA, "limit": 1})).await["nextCursor"].clone();
    assert!(like.is_string() && ana.is_string());
    for args in [json!({"reaction": "like", "limit": 1, "cursor": like})] {
        ok(&app, "search_meals", args).await;
    }
    for args in [
        json!({"reaction": "dislike", "limit": 1, "cursor": like}),
        json!({"query": "casserole", "limit": 1, "cursor": like}),
        json!({"fromDate": "2026-01-01", "limit": 1, "cursor": like}),
        json!({"reaction": "like", "memberId": ANA, "limit": 1, "cursor": like}),
        json!({"memberId": BEN, "limit": 1, "cursor": ana}),
        json!({"reaction": "like", "limit": 1, "cursor": ana}),
        json!({"memberId": ANA, "reaction": "like", "limit": 1, "cursor": ana}),
    ] {
        assert_eq!(
            err(&app, "search_meals", args.clone()).await,
            "invalid_input",
            "{args}"
        );
    }
    assert_eq!(env.dump().await, before, "nothing changed");
}

// ---- AC9: snapshots and failures ----

#[tokio::test]
async fn get_week_reactions_come_from_the_week_snapshot() {
    let env = Env::seeded().await;
    let paused = queries::get_week_with_reactions_paused(&env.read, 2026, 44, async {
        let mut c = env.writer().await;
        insert_reaction(&mut c, MON_BREAKFAST, ANA, "dislike").await;
    })
    .await
    .unwrap();
    let reactions = |week: &sous::model::WeekWithReactions| -> usize {
        week.meal_reactions
            .iter()
            .find(|e| e.meal_id == MON_BREAKFAST)
            .unwrap()
            .reactions
            .len()
    };
    assert_eq!(reactions(&paused), 1, "only Zed's like, from the snapshot");
    let fresh = queries::get_week_with_reactions(&env.read, 2026, 44)
        .await
        .unwrap();
    assert_eq!(reactions(&fresh), 2);
}

#[tokio::test]
async fn reaction_read_failures_are_service_unavailable() {
    let env = Env::seeded().await;
    let app = env.app();
    env.exec("DROP TABLE meal_reactions").await;
    assert_eq!(
        err(&app, "search_meals", json!({"query": "casserole"})).await,
        "service_unavailable"
    );
    assert_eq!(
        err(&app, "get_meal", json!({"mealId": CASSEROLE_W41})).await,
        "service_unavailable"
    );
    assert_eq!(err(&app, "get_week", week44()).await, "service_unavailable");
    // The context does not read reactions.
    ok(&app, "get_context", json!({})).await;

    env.exec("DROP TABLE household_members").await;
    assert_eq!(
        err(&app, "get_context", json!({})).await,
        "service_unavailable"
    );
}

// ---- AC10: schemas ----

#[tokio::test]
async fn reaction_fields_appear_in_the_tool_schemas() {
    let env = Env::seeded().await;
    let app = env.app();
    let listed = modern(&app, "tools/list", json!({})).await["tools"].clone();
    let tool = |name: &str| {
        listed
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == name)
            .unwrap()
            .clone()
    };

    let search = tool("search_meals");
    let input = &search["inputSchema"];
    assert_eq!(input["additionalProperties"], false);
    let member = &input["properties"]["memberId"];
    assert_eq!(
        member["pattern"],
        "^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$"
    );
    assert!(
        member["type"]
            .as_array()
            .unwrap()
            .contains(&json!("string"))
    );
    let values = input["properties"]["reaction"]["enum"].as_array().unwrap();
    assert!(values.contains(&json!("like")) && values.contains(&json!("dislike")));

    let validator = jsonschema::validator_for(input).unwrap();
    for ok_args in [
        json!({"memberId": ANA}),
        json!({"reaction": "like"}),
        json!({"query": "x"}),
    ] {
        assert!(validator.is_valid(&ok_args), "{ok_args}");
    }
    assert!(!validator.is_valid(&json!({"reaction": "love"})));

    let output = |name: &str| tool(name)["outputSchema"].clone();
    assert!(output("get_context")["properties"]["members"].is_object());
    assert!(
        output("search_meals")["properties"]["meals"]["items"]["properties"]["reactions"]
            .is_object()
    );
    assert!(output("get_meal")["properties"]["reactions"].is_object());
    assert!(output("get_week")["properties"]["mealReactions"].is_object());
    assert!(output("get_week")["properties"]["document"].is_object());
}
