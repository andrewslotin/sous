//! TRMNL menu tests (feature 30): the background task against a local recording server, and the binary
//! with the webhook variable set, unset and invalid. No test contacts an outside host.
use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::State;
use axum::http::{HeaderMap, Method, Request, StatusCode, header};
use axum::response::Response;
use axum::routing::any;
use chrono::{DateTime, TimeZone, Utc};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use sous::calendar::Clock;
use sous::trmnl::{Timing, parse_webhook_url, run};
use sous::{McpConfig, db};
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection, SqlitePool};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, Semaphore};
use tokio::task::JoinHandle;
use tower::ServiceExt;
use tracing::instrument::WithSubscriber;

// ---- Recording server ----

struct Recorded {
    method: Method,
    headers: HeaderMap,
    body: Vec<u8>,
}

struct ServerState {
    requests: Mutex<Vec<Recorded>>,
    status: AtomicU16,
    /// While set, an answer waits for a permit.
    hold: Mutex<Option<Arc<Semaphore>>>,
    answered_ok: AtomicUsize,
    redirected: AtomicUsize,
}

struct Server {
    state: Arc<ServerState>,
    addr: SocketAddr,
    task: JoinHandle<()>,
}

impl Drop for Server {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn hook(
    State(state): State<Arc<ServerState>>,
    method: Method,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    state.requests.lock().unwrap().push(Recorded {
        method,
        headers,
        body: body.to_vec(),
    });
    let hold = state.hold.lock().unwrap().clone();
    if let Some(hold) = hold {
        hold.acquire().await.unwrap().forget();
    }
    let status = state.status.load(Ordering::SeqCst);
    if (200..300).contains(&status) {
        state.answered_ok.fetch_add(1, Ordering::SeqCst);
    }
    let mut response = Response::builder().status(status);
    if (300..400).contains(&status) {
        response = response.header(header::LOCATION, "/redirected");
    }
    response.body(Body::empty()).unwrap()
}

async fn redirected(State(state): State<Arc<ServerState>>) -> StatusCode {
    state.redirected.fetch_add(1, Ordering::SeqCst);
    StatusCode::OK
}

impl Server {
    async fn start() -> Self {
        Self::on("127.0.0.1:0".parse().unwrap()).await
    }

    async fn on(addr: SocketAddr) -> Self {
        let state = Arc::new(ServerState {
            requests: Mutex::new(Vec::new()),
            status: AtomicU16::new(200),
            hold: Mutex::new(None),
            answered_ok: AtomicUsize::new(0),
            redirected: AtomicUsize::new(0),
        });
        let app = Router::new()
            .route("/redirected", any(redirected))
            .fallback(any(hook))
            .with_state(state.clone());
        let listener = tokio::net::TcpListener::bind(addr).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Server { state, addr, task }
    }

    fn url(&self) -> String {
        format!("http://{}/hook", self.addr)
    }

    fn set_status(&self, status: u16) {
        self.state.status.store(status, Ordering::SeqCst);
    }

    /// Answers wait until `release` adds permits.
    fn hold(&self) -> Arc<Semaphore> {
        let hold = Arc::new(Semaphore::new(0));
        *self.state.hold.lock().unwrap() = Some(hold.clone());
        hold
    }

    fn unhold(&self) {
        *self.state.hold.lock().unwrap() = None;
    }

    fn count(&self) -> usize {
        self.state.requests.lock().unwrap().len()
    }

    fn body(&self, index: usize) -> Value {
        let requests = self.state.requests.lock().unwrap();
        serde_json::from_slice(&requests[index].body).unwrap()
    }

    fn ok_count(&self) -> usize {
        self.state.answered_ok.load(Ordering::SeqCst)
    }
}

// ---- Helpers ----

async fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Long enough for many 50 ms checks.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(400)).await;
}

#[derive(Clone, Default)]
struct Logs(Arc<Mutex<Vec<u8>>>);

impl Write for Logs {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Logs {
    type Writer = Logs;

    fn make_writer(&'a self) -> Logs {
        self.clone()
    }
}

impl Logs {
    fn errors(&self) -> Vec<String> {
        let text = String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned();
        text.lines()
            .filter(|line| line.contains("ERROR"))
            .map(str::to_owned)
            .collect()
    }

    fn text(&self) -> String {
        String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
    }
}

fn next_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    format!(
        "00000030-0000-4000-8000-{:012x}",
        NEXT.fetch_add(1, Ordering::SeqCst)
    )
}

/// `(type, name)`.
type Dish = (&'static str, &'static str);

/// A week document. `days` is `(weekday, dishes)`; `description` is the description of every meal.
fn document(week: u32, days: &[(u32, &[Dish])], description: &str) -> Value {
    let days: Vec<Value> = days
        .iter()
        .map(|(weekday, dishes)| {
            let meals: Vec<Value> = dishes
                .iter()
                .map(|(kind, name)| {
                    json!({
                        "id": next_id(), "type": kind, "name": name, "description": description,
                        "kcal": 400, "proteinG": 20, "fatG": 10, "carbsG": 40, "fiberG": 5,
                        "forTwo": false, "assemblyTime": null, "cookTime": null, "tip": null,
                        "steps": [],
                    })
                })
                .collect();
            json!({
                "id": next_id(), "weekday": weekday, "meals": meals,
                "shoppingListIds": [], "reminder": null,
            })
        })
        .collect();
    json!({
        "week": {"id": format!("00000030-0000-4000-9000-{week:012x}"), "subtitle": null, "prepIntro": null},
        "days": days,
        "shoppingLists": [],
        "prepSessions": [],
    })
}

fn call_body(args: Value) -> String {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "tools/call",
        "params": {
            "name": "save_week", "arguments": args,
            "_meta": {
                "io.modelcontextprotocol/protocolVersion": "2026-07-28",
                "io.modelcontextprotocol/clientInfo": {"name": "sous-test", "version": "1.0.0"},
                "io.modelcontextprotocol/clientCapabilities": {},
            },
        },
    })
    .to_string()
}

/// Wednesday 2026-11-04 (ISO week 45), 13:00 in Berlin.
fn wednesday() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 11, 4, 12, 0, 0).unwrap()
}

const FAST: Duration = Duration::from_millis(50);
const HOUR: Duration = Duration::from_secs(3600);

fn timing(check_interval: Duration) -> Timing {
    Timing {
        check_interval,
        send_timeout: Duration::from_secs(5),
    }
}

struct Fixture {
    _dir: tempfile::TempDir,
    path: PathBuf,
    read: SqlitePool,
    app: Router,
    now: Arc<Mutex<DateTime<Utc>>>,
    clock: Clock,
    saved: Arc<Notify>,
    revisions: Mutex<HashMap<u32, String>>,
    logs: Logs,
    task: Option<JoinHandle<()>>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if let Some(task) = &self.task {
            task.abort();
        }
    }
}

impl Fixture {
    async fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.db");
        db::migrate(&path).await.unwrap();
        let read = db::open_read_pool(&path).await.unwrap();
        let write = db::open_write_pool(&path).await.unwrap();
        let now = Arc::new(Mutex::new(wednesday()));
        let source = now.clone();
        let clock = Clock::new("Europe/Berlin".parse().unwrap(), move || {
            *source.lock().unwrap()
        });
        let saved = Arc::new(Notify::new());
        let app = sous::app_with_save_notify(
            read.clone(),
            clock.clone(),
            McpConfig {
                write_pool: write,
                allowed_hosts: vec![],
                allowed_origins: vec![],
            },
            saved.clone(),
        );
        Fixture {
            _dir: dir,
            path,
            read,
            app,
            now,
            clock,
            saved,
            revisions: Mutex::new(HashMap::new()),
            logs: Logs::default(),
            task: None,
        }
    }

    /// Starts the task against `url`; its log lines go to `self.logs`.
    fn start(&mut self, url: &str, timing: Timing) {
        let url = parse_webhook_url(Some(OsStr::new(url))).unwrap().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .with_writer(self.logs.clone())
            .finish();
        let task = run(
            url,
            self.read.clone(),
            self.clock.clone(),
            self.saved.clone(),
            timing,
        )
        .with_subscriber(subscriber);
        self.task = Some(tokio::spawn(task));
    }

    /// `save_week` over `/mcp`; returns the tool result.
    async fn try_save(&self, week: u32, document: Value) -> Value {
        let mut args = json!({"isoYear": 2026, "isoWeek": week, "document": document});
        if let Some(revision) = self.revisions.lock().unwrap().get(&week) {
            args["expectedRevision"] = json!(revision);
        }
        let request = Request::post("/mcp")
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .header("mcp-protocol-version", "2026-07-28")
            .header("mcp-method", "tools/call")
            .header("mcp-name", "save_week")
            .body(Body::from(call_body(args)))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: Value = serde_json::from_slice(&bytes).unwrap();
        body["result"].clone()
    }

    async fn save(&self, week: u32, document: Value) {
        let result = self.try_save(week, document).await;
        assert_eq!(result["isError"], false, "{result}");
        let revision = result["structuredContent"]["revision"].as_str().unwrap();
        self.revisions
            .lock()
            .unwrap()
            .insert(week, revision.to_owned());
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

    fn set_now(&self, instant: DateTime<Utc>) {
        *self.now.lock().unwrap() = instant;
    }
}

fn menu(weekday: &str, date: &str, short_date: &str, meals: Value) -> Value {
    json!({"merge_variables": {
        "weekday": weekday, "date": date, "short_date": short_date, "meals": meals,
    }})
}

/// Wednesday's plan used by most tests.
const WED_PLAN: &[Dish] = &[
    ("Breakfast", "Oats with Berries"),
    ("Snack", "Apple"),
    ("Dinner", "Lentil Soup"),
];

fn wed_menu(dinner: &str) -> Value {
    menu(
        "Wednesday",
        "November 4",
        "Wed, Nov 4th",
        json!([
            {"type": "Breakfast", "dishes": ["Oats with Berries"]},
            {"type": "Dinner", "dishes": [dinner]},
        ]),
    )
}

async fn started(plan: &[(u32, &[Dish])], interval: Duration) -> (Fixture, Server) {
    let mut fixture = Fixture::new().await;
    let server = Server::start().await;
    if !plan.is_empty() {
        fixture.save(45, document(45, plan, "Warm")).await;
    }
    fixture.start(&server.url(), timing(interval));
    (fixture, server)
}

// ---- Criterion 2: first send ----

#[tokio::test]
async fn startup_sends_one_post_with_the_menu() {
    let (_fixture, server) = started(&[(3, WED_PLAN)], HOUR).await;
    wait_until("the first request", || server.count() >= 1).await;
    settle().await;
    assert_eq!(server.count(), 1);
    {
        let requests = server.state.requests.lock().unwrap();
        assert_eq!(requests[0].method, Method::POST);
        assert_eq!(requests[0].headers["content-type"], "application/json");
    }
    assert_eq!(server.body(0), wed_menu("Lentil Soup"));
}

// ---- Criterion 3: push on save ----

#[tokio::test]
async fn a_save_that_changes_todays_dinner_sends_once() {
    let (fixture, server) = started(&[(3, WED_PLAN)], HOUR).await;
    wait_until("the first request", || server.count() == 1).await;
    let changed: &[Dish] = &[
        ("Breakfast", "Oats with Berries"),
        ("Snack", "Apple"),
        ("Dinner", "Mushroom Stew"),
    ];
    fixture
        .save(45, document(45, &[(3, changed)], "Warm"))
        .await;
    wait_until("the second request", || server.count() == 2).await;
    settle().await;
    assert_eq!(server.count(), 2);
    assert_eq!(server.body(1), wed_menu("Mushroom Stew"));
}

#[tokio::test]
async fn saves_that_leave_todays_menu_alone_send_nothing() {
    let (fixture, server) = started(&[(3, WED_PLAN)], HOUR).await;
    wait_until("the first request", || server.count() == 1).await;

    // Another day of this week.
    let thursday: &[Dish] = &[("Dinner", "Pasta")];
    fixture
        .save(45, document(45, &[(3, WED_PLAN), (4, thursday)], "Warm"))
        .await;
    // Only the description of today's meals.
    fixture
        .save(45, document(45, &[(3, WED_PLAN), (4, thursday)], "Cold"))
        .await;
    // Only a snack of today.
    let other_snack: &[Dish] = &[
        ("Breakfast", "Oats with Berries"),
        ("Snack", "Pear"),
        ("Dinner", "Lentil Soup"),
    ];
    fixture
        .save(45, document(45, &[(3, other_snack), (4, thursday)], "Cold"))
        .await;
    // Another week.
    fixture
        .save(46, document(46, &[(3, thursday)], "Warm"))
        .await;
    settle().await;
    assert_eq!(server.count(), 1);
}

// ---- Criterion 5 and 6: meals and gaps ----

#[tokio::test]
async fn meals_arrive_in_fixed_order_with_dishes_in_plan_order() {
    let plan: &[Dish] = &[
        ("Dinner", "Lentil Soup"),
        ("Snack", "Apple"),
        ("Breakfast", "Oats with Berries"),
        ("Lunch", "Tomato Sandwich"),
        ("Dinner", "Green Salad"),
    ];
    let (_fixture, server) = started(&[(3, plan)], HOUR).await;
    wait_until("the first request", || server.count() == 1).await;
    assert_eq!(
        server.body(0),
        menu(
            "Wednesday",
            "November 4",
            "Wed, Nov 4th",
            json!([
                {"type": "Breakfast", "dishes": ["Oats with Berries"]},
                {"type": "Lunch", "dishes": ["Tomato Sandwich"]},
                {"type": "Dinner", "dishes": ["Lentil Soup", "Green Salad"]},
            ])
        )
    );
}

#[tokio::test]
async fn a_missing_lunch_has_no_entry() {
    let (_fixture, server) = started(&[(3, WED_PLAN)], HOUR).await;
    wait_until("the first request", || server.count() == 1).await;
    let body = server.body(0);
    let types: Vec<&str> = body["merge_variables"]["meals"]
        .as_array()
        .unwrap()
        .iter()
        .map(|meal| meal["type"].as_str().unwrap())
        .collect();
    assert_eq!(types, ["Breakfast", "Dinner"]);
}

#[tokio::test]
async fn days_without_meals_send_an_empty_list() {
    let snack_only: &[Dish] = &[("Snack", "Apple")];
    let nothing: &[Dish] = &[];
    let thursday: &[Dish] = &[("Dinner", "Pasta")];
    let plans: [&[(u32, &[Dish])]; 4] =
        [&[(3, snack_only)], &[(3, nothing)], &[(4, thursday)], &[]];
    for plan in plans {
        let (_fixture, server) = started(plan, HOUR).await;
        wait_until("the first request", || server.count() == 1).await;
        assert_eq!(
            server.body(0),
            menu("Wednesday", "November 4", "Wed, Nov 4th", json!([]))
        );
    }
}

// ---- Criterion 7: new day ----

#[tokio::test]
async fn the_first_check_after_midnight_sends_the_new_day_once() {
    let thursday: &[Dish] = &[("Dinner", "Mushroom Stew")];
    let (fixture, server) = started(&[(3, WED_PLAN), (4, thursday)], FAST).await;
    wait_until("the first request", || server.count() == 1).await;
    settle().await;
    assert_eq!(server.count(), 1, "checks on the same day send nothing");

    // 00:30 in Berlin on Thursday, still Wednesday in UTC.
    fixture.set_now(Utc.with_ymd_and_hms(2026, 11, 4, 23, 30, 0).unwrap());
    wait_until("the second request", || server.count() == 2).await;
    settle().await;
    assert_eq!(server.count(), 2);
    assert_eq!(
        server.body(1),
        menu(
            "Thursday",
            "November 5",
            "Thu, Nov 5th",
            json!([{"type": "Dinner", "dishes": ["Mushroom Stew"]}])
        )
    );
}

#[tokio::test]
async fn checks_on_the_same_day_do_not_read_the_database() {
    let (fixture, server) = started(&[(3, WED_PLAN)], FAST).await;
    wait_until("the accepted send", || {
        fixture.logs.text().contains("TRMNL accepted")
    })
    .await;

    // Any read would now fail and log an error.
    let mut conn = fixture.writer().await;
    sqlx::query("ALTER TABLE weeks RENAME TO weeks_away")
        .execute(&mut conn)
        .await
        .unwrap();
    settle().await;
    assert!(
        fixture.logs.errors().is_empty(),
        "{:?}",
        fixture.logs.errors()
    );
    assert_eq!(server.count(), 1);
}

// ---- Criterion 8: saves during a send ----

#[tokio::test]
async fn saves_during_a_send_lead_to_one_more_send_with_the_last_menu() {
    let mut fixture = Fixture::new().await;
    let server = Server::start().await;
    fixture
        .save(45, document(45, &[(3, WED_PLAN)], "Warm"))
        .await;
    let hold = server.hold();
    fixture.start(&server.url(), timing(HOUR));
    wait_until("the held request", || server.count() == 1).await;

    for dinner in ["Mushroom Stew", "Baked Beans"] {
        let plan: &[Dish] = &[("Breakfast", "Oats with Berries"), ("Dinner", dinner)];
        fixture.save(45, document(45, &[(3, plan)], "Warm")).await;
    }
    settle().await;
    assert_eq!(server.count(), 1, "sends never overlap");

    server.unhold();
    hold.add_permits(1);
    wait_until("the second request", || server.count() == 2).await;
    settle().await;
    assert_eq!(server.count(), 2);
    assert_eq!(server.body(1), wed_menu("Baked Beans"));
}

// ---- Criterion 9: failures ----

fn assert_errors_hide_the_url(logs: &Logs) {
    assert!(!logs.text().contains("/hook"), "{}", logs.text());
}

#[tokio::test]
async fn failed_sends_are_retried_at_the_next_check_on_the_same_day() {
    for status in [403, 422, 429, 500, 302, 307] {
        let mut fixture = Fixture::new().await;
        let server = Server::start().await;
        server.set_status(status);
        fixture
            .save(45, document(45, &[(3, WED_PLAN)], "Warm"))
            .await;
        fixture.start(&server.url(), timing(FAST));

        wait_until("a failed attempt", || fixture.logs.errors().len() >= 2).await;
        server.set_status(200);
        wait_until("an accepted send", || server.ok_count() == 1).await;
        settle().await;

        assert_eq!(server.ok_count(), 1, "status {status}");
        assert_eq!(server.state.redirected.load(Ordering::SeqCst), 0);
        let errors = fixture.logs.errors();
        assert_eq!(
            errors.len(),
            server.count() - 1,
            "status {status}: {errors:?}"
        );
        assert!(
            errors
                .iter()
                .all(|line| line.contains(&format!("status={status}"))),
            "status {status}: {errors:?}"
        );
        assert_eq!(server.body(server.count() - 1), wed_menu("Lentil Soup"));
        assert_errors_hide_the_url(&fixture.logs);
    }
}

#[tokio::test]
async fn a_refused_connection_is_retried_at_the_next_check() {
    let addr = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap()
    };
    let mut fixture = Fixture::new().await;
    fixture
        .save(45, document(45, &[(3, WED_PLAN)], "Warm"))
        .await;
    fixture.start(&format!("http://{addr}/hook"), timing(FAST));
    wait_until("a failed attempt", || fixture.logs.errors().len() >= 2).await;
    for line in fixture.logs.errors() {
        assert!(line.contains("I/O error: ConnectionRefused"), "{line}");
    }

    let server = Server::on(addr).await;
    wait_until("an accepted send", || server.ok_count() == 1).await;
    settle().await;
    assert_eq!(server.count(), 1);
    assert_errors_hide_the_url(&fixture.logs);
}

#[tokio::test]
async fn a_timeout_is_retried_at_the_next_check() {
    let mut fixture = Fixture::new().await;
    let server = Server::start().await;
    server.hold();
    fixture
        .save(45, document(45, &[(3, WED_PLAN)], "Warm"))
        .await;
    fixture.start(
        &server.url(),
        Timing {
            check_interval: FAST,
            send_timeout: Duration::from_millis(200),
        },
    );
    wait_until("a timed out attempt", || fixture.logs.errors().len() >= 2).await;
    for line in fixture.logs.errors() {
        assert!(line.contains("timeout"), "{line}");
    }

    server.unhold();
    wait_until("an accepted send", || server.ok_count() == 1).await;
    settle().await;
    assert_eq!(server.ok_count(), 1);
    assert_eq!(fixture.logs.errors().len(), server.count() - 1);
    assert_errors_hide_the_url(&fixture.logs);
}

#[tokio::test]
async fn a_failed_send_after_a_save_is_retried_at_the_next_check() {
    let (fixture, server) = started(&[(3, WED_PLAN)], FAST).await;
    wait_until("the first send", || server.ok_count() == 1).await;
    settle().await;
    assert_eq!(server.count(), 1);

    server.set_status(500);
    let changed: &[Dish] = &[
        ("Breakfast", "Oats with Berries"),
        ("Dinner", "Mushroom Stew"),
    ];
    fixture
        .save(45, document(45, &[(3, changed)], "Warm"))
        .await;
    wait_until("the failed send", || !fixture.logs.errors().is_empty()).await;

    server.set_status(200);
    wait_until("the retry", || server.ok_count() == 2).await;
    settle().await;
    assert_eq!(server.ok_count(), 2);
    assert_eq!(server.body(server.count() - 1), wed_menu("Mushroom Stew"));
}

#[tokio::test]
async fn save_week_succeeds_while_a_send_hangs() {
    let mut fixture = Fixture::new().await;
    let server = Server::start().await;
    server.hold();
    fixture
        .save(45, document(45, &[(3, WED_PLAN)], "Warm"))
        .await;
    fixture.start(&server.url(), timing(HOUR));
    wait_until("the hanging request", || server.count() == 1).await;

    let changed: &[Dish] = &[("Dinner", "Mushroom Stew")];
    tokio::time::timeout(
        Duration::from_secs(5),
        fixture.save(45, document(45, &[(3, changed)], "Warm")),
    )
    .await
    .expect("save_week waited for the send");
}

// ---- Criterion 10: database failure ----

#[tokio::test]
async fn a_failed_read_sends_nothing_logs_one_error_per_attempt_and_recovers() {
    let (fixture, server) = started(&[(3, WED_PLAN)], HOUR).await;
    wait_until("the first request", || server.count() == 1).await;

    let mut conn = fixture.writer().await;
    sqlx::query("ALTER TABLE weeks RENAME TO weeks_away")
        .execute(&mut conn)
        .await
        .unwrap();
    for attempt in 1..=2 {
        fixture.saved.notify_one();
        wait_until("an error line", || fixture.logs.errors().len() == attempt).await;
    }
    settle().await;
    assert_eq!(fixture.logs.errors().len(), 2);
    assert_eq!(
        server.count(),
        1,
        "a failed read must not look like an empty day"
    );

    sqlx::query("ALTER TABLE weeks_away RENAME TO weeks")
        .execute(&mut conn)
        .await
        .unwrap();
    fixture.saved.notify_one();
    wait_until("the retry", || server.count() == 2).await;
    assert_eq!(server.body(1), wed_menu("Lentil Soup"));
}

#[tokio::test]
async fn a_failed_read_is_tried_again_at_the_next_check() {
    let (fixture, server) = started(&[(3, WED_PLAN)], Duration::from_millis(300)).await;
    wait_until("the first request", || server.count() == 1).await;

    let mut conn = fixture.writer().await;
    sqlx::query("ALTER TABLE weeks RENAME TO weeks_away")
        .execute(&mut conn)
        .await
        .unwrap();
    fixture.saved.notify_one();
    wait_until("an error line", || !fixture.logs.errors().is_empty()).await;
    assert_eq!(server.count(), 1);

    sqlx::query("ALTER TABLE weeks_away RENAME TO weeks")
        .execute(&mut conn)
        .await
        .unwrap();
    wait_until("the retry at the next check", || server.count() == 2).await;
}

// ---- Binary tests ----

struct Proc {
    child: Child,
    output: Arc<Mutex<String>>,
    readers: Vec<std::thread::JoinHandle<()>>,
    addr: SocketAddr,
    _dir: tempfile::TempDir,
}

impl Drop for Proc {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Proc {
    fn spawn(url: Option<&str>, rust_log: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        // `listening` logs the configured address, so the port must be known up front.
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_sous"));
        command
            .env("SOUS_DATABASE", dir.path().join("sous.db"))
            .env("SOUS_ADDR", addr.to_string())
            .env("RUST_LOG", rust_log)
            .env("NO_COLOR", "1")
            .env_remove("APP_TIMEZONE")
            .env_remove("HTTP_PROXY")
            .env_remove("http_proxy")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        match url {
            Some(url) => command.env("SOUS_TRMNL_WEBHOOK_URL", url),
            None => command.env_remove("SOUS_TRMNL_WEBHOOK_URL"),
        };
        let mut child = command.spawn().unwrap();
        let output = Arc::new(Mutex::new(String::new()));
        let mut readers = Vec::new();
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();
        readers.push(collect(stdout, output.clone()));
        readers.push(collect(stderr, output.clone()));
        Proc {
            child,
            output,
            readers,
            addr,
            _dir: dir,
        }
    }

    fn output(&self) -> String {
        self.output.lock().unwrap().clone()
    }

    async fn wait_for_output(&self, needle: &str) {
        wait_until(needle, || self.output().contains(needle)).await;
    }

    async fn addr(&self) -> String {
        self.wait_for_output("listening").await;
        self.addr.to_string()
    }

    /// SIGTERM, then everything the process wrote up to its exit.
    fn stop(mut self) -> String {
        let pid = self.child.id().to_string();
        let sent = Command::new("kill").args(["-TERM", &pid]).status().unwrap();
        assert!(sent.success());
        let deadline = Instant::now() + Duration::from_secs(10);
        let status = loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                break status;
            }
            assert!(Instant::now() < deadline, "sous did not exit");
            std::thread::sleep(Duration::from_millis(20));
        };
        assert!(status.success(), "exit status: {status}");
        for reader in std::mem::take(&mut self.readers) {
            reader.join().unwrap();
        }
        self.output()
    }
}

fn collect(
    stream: impl Read + Send + 'static,
    output: Arc<Mutex<String>>,
) -> std::thread::JoinHandle<()> {
    std::thread::spawn(move || {
        use std::io::BufRead;
        for line in std::io::BufReader::new(stream)
            .lines()
            .map_while(Result::ok)
        {
            let mut output = output.lock().unwrap();
            output.push_str(&line);
            output.push('\n');
        }
    })
}

/// A blocking `save_week` over HTTP to a running binary; returns the whole response.
fn save_over_http(addr: &str) -> String {
    let args =
        json!({"isoYear": 2026, "isoWeek": 45, "document": document(45, &[(3, WED_PLAN)], "Warm")});
    let body = call_body(args);
    let request = format!(
        "POST /mcp HTTP/1.1\r\nHost: localhost\r\nContent-Type: application/json\r\n\
         Accept: application/json, text/event-stream\r\nmcp-protocol-version: 2026-07-28\r\n\
         mcp-method: tools/call\r\nmcp-name: save_week\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut response = String::new();
    stream.read_to_string(&mut response).unwrap();
    response
}

#[tokio::test]
async fn without_a_url_nothing_is_sent_or_logged_by_the_task() {
    for value in [None, Some("")] {
        let process = Proc::spawn(value, "trace");
        let addr = process.addr().await;
        let response = save_over_http(&addr);
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert!(response.contains("\"isError\":false"), "{response}");
        settle().await;
        let output = process.stop();
        assert!(output.contains("listening"), "{output}");
        assert!(!output.contains("sous::trmnl"), "{output}");
    }
}

#[test]
fn an_invalid_url_stops_startup_without_echoing_it() {
    for value in ["/hooks/secret-relative", "ftp://example.test/secret-ftp"] {
        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_sous"))
            .env("SOUS_DATABASE", dir.path().join("sous.db"))
            .env("SOUS_ADDR", "127.0.0.1:0")
            .env("RUST_LOG", "trace")
            .env("SOUS_TRMNL_WEBHOOK_URL", value)
            .env_remove("APP_TIMEZONE")
            .output()
            .unwrap();
        assert!(!output.status.success(), "{value}");
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(stderr.contains("SOUS_TRMNL_WEBHOOK_URL"), "{stderr}");
        assert!(!stderr.contains("secret-"), "{stderr}");
        assert!(!stdout.contains("secret-"), "{stdout}");
    }
}

#[tokio::test]
async fn the_url_never_reaches_the_output_at_any_level() {
    for (status, line) in [(200, "TRMNL accepted"), (500, "TRMNL rejected")] {
        let server = Server::start().await;
        server.set_status(status);
        let url = format!("http://{}/marker-4f1c9a7e-secret", server.addr);
        let process = Proc::spawn(Some(&url), "trace,ureq=trace,ureq_proto=trace,sous=trace");
        wait_until("the request", || server.count() >= 1).await;
        process.wait_for_output(line).await;
        let output = process.stop();
        assert!(!output.contains("marker-4f1c9a7e"), "{output}");
        assert!(output.contains(line), "{output}");
    }
}
