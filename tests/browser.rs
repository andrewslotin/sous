//! Browser tests against the compiled, embedded web assets (headless Google Chrome).
//!
//! Run with: `cargo test --test browser -- --ignored`

use chrono::TimeZone;
use headless_chrome::protocol::cdp::Emulation::{
    MediaFeature, SetDeviceMetricsOverride, SetEmulatedMedia, SetTimezoneOverride,
};
use headless_chrome::{Browser, LaunchOptions, Tab};
use sous::calendar::Clock;
use sous::db;
use sqlx::sqlite::{SqliteConnectOptions, SqliteJournalMode};
use sqlx::{Connection, SqliteConnection};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;

const FIXTURE: &str = include_str!("../fixtures/2026-w44.sql");
const WEEKLY_FIXTURE: &str = include_str!("../fixtures/2026-w44-weekly.sql");
const PREP_DAYS_FIXTURE: &str = include_str!("../fixtures/2026-w44-prep-days.sql");
/// The days of the fixture week 2026-W44, Monday to Sunday.
const W44_DATES: [&str; 7] = [
    "2026-10-26",
    "2026-10-27",
    "2026-10-28",
    "2026-10-29",
    "2026-10-30",
    "2026-10-31",
    "2026-11-01",
];
const IGNORE: &str = "requires Google Chrome; run: cargo test --test browser -- --ignored";
const XSS_NAME: &str = "</script><script>window.pwned=1</script> <b>x</b>";

/// Deterministic UUID-shaped id: `kind` distinguishes tables, `n` the row.
fn id(kind: u32, n: u32) -> String {
    format!("{kind:08x}-0000-4000-8000-{n:012x}")
}

/// SQL for a week (ISO 2026-W`week`) whose Monday has the given meals:
/// (name, [kcal, protein, fat, carbs, fiber]).
fn crafted_week(week: u32, meals: &[(&str, [f64; 5])]) -> String {
    let base = 1000 * week;
    let mut sql = format!(
        "INSERT INTO weeks (id, iso_year, iso_week) VALUES ('{}', 2026, {week});\n\
         INSERT INTO days (id, week_id, weekday) VALUES ('{}', '{}', 1);\n",
        id(0xa1, base),
        id(0xa2, base),
        id(0xa1, base)
    );
    for (i, (name, v)) in meals.iter().enumerate() {
        sql += &format!(
            "INSERT INTO meals (id, day_id, position, type, name, description, kcal, protein_g, fat_g, carbs_g, fiber_g, for_two) \
             VALUES ('{}', '{}', {i}, 'Lunch', '{}', 'd', {}, {}, {}, {}, {}, 0);\n",
            id(0xa3, base + i as u32),
            id(0xa2, base),
            name.replace('\'', "''"),
            v[0],
            v[1],
            v[2],
            v[3],
            v[4]
        );
    }
    sql
}

/// Bare weeks (no days, no meals) for the given (ISO year, week) pairs.
fn bare_weeks(weeks: &[(i32, u32)]) -> String {
    weeks
        .iter()
        .map(|(y, w)| {
            format!(
                "INSERT INTO weeks (id, iso_year, iso_week) VALUES ('{}', {y}, {w});\n",
                id(0xb1, (*y as u32) * 100 + w)
            )
        })
        .collect()
}

/// What the server's database looks like for a test.
#[derive(Clone, Copy, PartialEq)]
enum Db {
    /// Migrated, with the 2026-W44 fixture.
    Fixture,
    /// Migrated, no rows.
    Empty,
    /// A valid SQLite file without the application tables (queries fail).
    NoTables,
    /// Fixture loaded, but the read pool is closed before serving (queries fail).
    ClosedPool,
}

/// Harness configuration. Defaults: fixture DB, `test_clock()`, 1280 px wide, start at `/2026/44`.
struct Opts {
    sql: String,
    width: u32,
    clock: Clock,
    db: Db,
    path: &'static str,
    /// Serve `/mcp` too (with a writable pool).
    mcp: bool,
    /// Listen on the machine's non-loopback IPv4 address instead of `127.0.0.1`.
    lan: Option<std::net::Ipv4Addr>,
}

/// The machine's outbound IPv4 address, when it has a usable one. The UDP socket sends nothing.
fn lan_address() -> Option<std::net::Ipv4Addr> {
    let socket = std::net::UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("192.0.2.1:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        std::net::IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_unspecified() => Some(ip),
        _ => None,
    }
}

impl Opts {
    fn new() -> Self {
        Opts {
            sql: String::new(),
            width: 1280,
            clock: test_clock(),
            db: Db::Fixture,
            path: "/2026/44",
            mcp: false,
            lan: None,
        }
    }

    /// Serve on `ip`, a non-loopback address of this machine.
    fn lan(mut self, ip: std::net::Ipv4Addr) -> Self {
        self.lan = Some(ip);
        self
    }

    fn mcp(mut self) -> Self {
        self.mcp = true;
        self
    }

    fn sql(mut self, sql: &str) -> Self {
        self.sql = sql.to_string();
        self
    }

    fn width(mut self, width: u32) -> Self {
        self.width = width;
        self
    }

    fn clock(mut self, clock: Clock) -> Self {
        self.clock = clock;
        self
    }

    fn db(mut self, db: Db) -> Self {
        self.db = db;
        self
    }

    fn path(mut self, path: &'static str) -> Self {
        self.path = path;
        self
    }

    /// Fresh DB, in-process server and Chrome, then load `path` and wait for any rendered page.
    fn launch(self) -> Harness {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.db");
        let Opts {
            sql,
            width,
            clock,
            db: mode,
            path,
            mcp,
            lan,
        } = self;
        let base = rt.block_on(async {
            let pool = if mode == Db::NoTables {
                let mut c = SqliteConnection::connect_with(&writer_options(&db_path))
                    .await
                    .unwrap();
                sqlx::raw_sql("CREATE TABLE unrelated (x INTEGER)")
                    .execute(&mut c)
                    .await
                    .unwrap();
                c.close().await.unwrap();
                db::open_read_pool(&db_path).await.unwrap()
            } else {
                db::migrate(&db_path).await.unwrap();
                let mut c = SqliteConnection::connect_with(&writer_options(&db_path))
                    .await
                    .unwrap();
                if mode != Db::Empty {
                    sqlx::raw_sql(FIXTURE).execute(&mut c).await.unwrap();
                    sqlx::raw_sql(WEEKLY_FIXTURE).execute(&mut c).await.unwrap();
                    sqlx::raw_sql(PREP_DAYS_FIXTURE)
                        .execute(&mut c)
                        .await
                        .unwrap();
                }
                sqlx::raw_sql(sqlx::AssertSqlSafe(sql))
                    .execute(&mut c)
                    .await
                    .unwrap();
                c.close().await.unwrap();
                let pool = db::open_read_pool(&db_path).await.unwrap();
                if mode == Db::ClosedPool {
                    pool.close().await;
                }
                pool
            };
            let ip = lan.unwrap_or(std::net::Ipv4Addr::LOCALHOST);
            let listener = tokio::net::TcpListener::bind((ip, 0)).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let app = if mcp {
                sous::app_with_mcp(
                    pool,
                    clock,
                    sous::McpConfig {
                        write_pool: db::open_write_pool(&db_path).await.unwrap(),
                        allowed_hosts: vec![],
                        allowed_origins: vec![],
                    },
                )
            } else {
                sous::app(pool, clock)
            };
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            format!("http://{addr}")
        });
        // No path: headless_chrome uses $CHROME, then searches PATH and standard install locations.
        // Report a mouse (fine pointer that can hover) on every platform: headless Chrome on a Linux
        // runner has no pointer device and would otherwise match `(hover: none)`.
        let browser = Browser::new(LaunchOptions {
            headless: true,
            sandbox: false,
            args: vec![std::ffi::OsStr::new(
                "--blink-settings=primaryHoverType=2,availableHoverTypes=2,primaryPointerType=4,availablePointerTypes=4",
            )],
            ..Default::default()
        })
        .expect("launch Chrome");
        let tab = browser.new_tab().unwrap();
        tab.call_method(SetDeviceMetricsOverride {
            width,
            height: 900,
            device_scale_factor: 1.0,
            mobile: false,
            scale: None,
            screen_width: None,
            screen_height: None,
            position_x: None,
            position_y: None,
            dont_set_visible_size: None,
            screen_orientation: None,
            viewport: None,
            display_feature: None,
            device_posture: None,
        })
        .unwrap();
        // The page follows the device's colour scheme; start from a known one.
        emulate_color_scheme(&tab, "light");
        let h = Harness {
            rt,
            _dir: dir,
            db_path,
            _browser: browser,
            tab,
            base,
        };
        h.goto_page(path);
        // Every launch is a fresh profile on its own origin; clear the theme key anyway so none can leak.
        h.js("localStorage.removeItem('sous-theme')");
        h
    }
}

/// Emulate `prefers-color-scheme` ("light" or "dark") in the tab (CDP `Emulation.setEmulatedMedia`).
fn emulate_color_scheme(tab: &Tab, scheme: &str) {
    tab.call_method(SetEmulatedMedia {
        media: None,
        features: Some(vec![MediaFeature {
            name: "prefers-color-scheme".to_string(),
            value: scheme.to_string(),
        }]),
    })
    .unwrap();
}

fn writer_options(path: &std::path::Path) -> SqliteConnectOptions {
    SqliteConnectOptions::new()
        .filename(path)
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .foreign_keys(true)
}

struct Harness {
    rt: tokio::runtime::Runtime,
    _dir: TempDir,
    db_path: PathBuf,
    _browser: Browser,
    tab: Arc<Tab>,
    base: String,
}

impl Harness {
    /// Fresh DB (migrated, fixture + `extra_sql`), in-process server, Chrome at `width` px.
    fn start(extra_sql: &str, width: u32) -> Self {
        Opts::new().sql(extra_sql).width(width).launch()
    }

    /// Run SQL through a separate writer connection (a change made by "another process").
    fn exec(&self, sql: &str) {
        self.rt.block_on(async {
            let mut c = SqliteConnection::connect_with(&writer_options(&self.db_path))
                .await
                .unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(sql.to_string()))
                .execute(&mut c)
                .await
                .unwrap();
            c.close().await.unwrap();
        });
    }

    /// Switch the emulated colour scheme to "light" or "dark".
    fn set_color_scheme(&self, scheme: &str) {
        emulate_color_scheme(&self.tab, scheme);
        self.wait_for(&format!(
            "matchMedia('(prefers-color-scheme: {scheme})').matches"
        ));
    }

    /// Override the browser's timezone (CDP `Emulation.setTimezoneOverride`).
    fn set_browser_timezone(&self, tz: &str) {
        self.tab
            .call_method(SetTimezoneOverride {
                timezone_id: tz.to_string(),
            })
            .unwrap();
        assert_eq!(
            self.js("Intl.DateTimeFormat().resolvedOptions().timeZone"),
            tz
        );
    }

    /// Navigate and wait for the day view (its heading).
    fn goto(&self, path: &str) {
        self.navigate(path);
        self.wait_for("document.querySelector('.day-heading') !== null");
    }

    /// The day view's heading, e.g. "Wednesday, October 28".
    fn heading(&self) -> String {
        self.text(".day-heading")
    }

    /// Follow the "Previous day" / "Next day" link and wait for `path`.
    fn step_day(&self, label: &str, path: &str) {
        self.click(&format!("a[aria-label='{label}']"));
        self.wait_page(path);
    }

    /// Navigate and wait for any rendered page.
    fn goto_page(&self, path: &str) {
        self.navigate(path);
        self.wait_for("document.querySelector('#root > *') !== null");
    }

    fn navigate(&self, path: &str) {
        self.tab
            .navigate_to(&format!("{}{path}", self.base))
            .unwrap()
            .wait_until_navigated()
            .unwrap();
    }

    /// Wait until the browser is on `path` and a page has rendered (after a click or key press).
    fn wait_page(&self, path: &str) {
        self.wait_for(&format!(
            "location.pathname === '{path}' && document.querySelector('#root > *') !== null"
        ));
    }

    fn pathname(&self) -> String {
        self.js("location.pathname").as_str().unwrap().to_string()
    }

    /// HTTP status of the current document's response.
    fn status(&self) -> u64 {
        self.js("performance.getEntriesByType('navigation')[0].responseStatus")
            .as_u64()
            .unwrap()
    }

    /// Text content of every element matching `selector`, in DOM order.
    fn texts(&self, selector: &str) -> Vec<String> {
        let v = self.js(&format!(
            "[...document.querySelectorAll('{selector}')].map(e => e.textContent)"
        ));
        serde_json::from_value(v).unwrap()
    }

    /// Evaluate a JS expression and return its JSON-serialised result.
    fn js(&self, expr: &str) -> serde_json::Value {
        let wrapped = format!("JSON.stringify(({expr}) ?? null)");
        let v = self.tab.evaluate(&wrapped, false).unwrap().value.unwrap();
        serde_json::from_str(v.as_str().unwrap_or("null")).unwrap()
    }

    fn wait_for(&self, cond: &str) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            if self.js(cond) == serde_json::Value::Bool(true) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("timed out waiting for: {cond}");
    }

    fn click(&self, selector: &str) {
        self.tab.find_element(selector).unwrap().click().unwrap();
    }

    /// Summary values as displayed, in order: kcal, protein, fat, carbs, fiber (unit stripped).
    fn summary(&self) -> Vec<String> {
        let v = self.js(
            "[...document.querySelectorAll('.summary-value')].map(e => e.firstChild.textContent)",
        );
        serde_json::from_value(v).unwrap()
    }

    fn text(&self, selector: &str) -> String {
        self.js(&format!("document.querySelector('{selector}').textContent"))
            .as_str()
            .unwrap()
            .to_string()
    }

    fn press(&self, key: &str) {
        self.tab.press_key(key).unwrap();
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn monday_shown_with_exact_fixture_totals() {
    let _ = IGNORE;
    let h = Harness::start("", 1280);
    assert_eq!(h.heading(), "Monday, October 26");
    assert_eq!(h.summary(), ["1570.5", "73.3", "74.4", "149", "28.5"]);

    // FOR TWO meals (Dinner 560 kcal, Lunch 380.5 kcal) are counted once, not doubled:
    // raw sums of the fixture rows vs. what is displayed.
    let raw_kcal = 200.0 + 560.0 + 380.5 + 430.0;
    assert_eq!(raw_kcal, 1570.5);
    let doubled_kcal = raw_kcal + 560.0 + 380.5;
    assert_ne!(h.summary()[0], format!("{doubled_kcal}"));
    assert_eq!(h.summary()[0], format!("{raw_kcal}"));
    let for_two = h.js("document.querySelectorAll('.badge-two').length");
    assert_eq!(for_two, 2);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn sums_before_rounding_and_trims_trailing_zero() {
    let sql = crafted_week(
        45,
        &[
            ("A", [0.04, 0.04, 0.5, 10.04, 0.04]),
            ("B", [0.04, 0.04, 0.5, 9.96, 0.04]),
        ],
    );
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/45");
    // Per-meal rounding would give 0 for kcal/protein/fiber; summing first gives 0.08 -> 0.1.
    // Fat 1.0 and carbs 20.0 are whole numbers and show without ".0".
    assert_eq!(h.summary(), ["0.1", "0.1", "1", "20", "0.1"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn day_pages_show_empty_states_and_meals_again() {
    let h = Harness::start("", 1280);
    let monday_names =
        h.js("[...document.querySelectorAll('.meal-toggle')].map(e => e.textContent)");
    assert_eq!(monday_names.as_array().unwrap().len(), 4);

    // Wednesday has a day record but no meals.
    h.goto("/2026-10-28");
    assert_eq!(h.heading(), "Wednesday, October 28");
    assert_eq!(h.text(".empty"), "No meals planned for this day.");
    assert_eq!(h.js("document.querySelectorAll('.summary').length"), 0);
    assert_eq!(h.js("document.querySelectorAll('.meal').length"), 0);

    // Friday has no day record at all.
    h.goto("/2026-10-30");
    assert_eq!(h.heading(), "Friday, October 30");
    assert_eq!(h.text(".empty"), "No meals planned for this day.");
    assert_eq!(h.js("document.querySelectorAll('.summary').length"), 0);
    assert_eq!(h.js("document.querySelectorAll('.meal').length"), 0);

    // Monday shows its meals and summary again.
    h.goto("/2026-10-26");
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal-toggle')].map(e => e.textContent)"),
        monday_names
    );
    assert_eq!(h.summary(), ["1570.5", "73.3", "74.4", "149", "28.5"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn pointer_expands_and_collapses_meal() {
    let h = Harness::start("", 1280);
    let expanded = "document.querySelector('.meal-toggle').getAttribute('aria-expanded')";
    assert_eq!(h.js(expanded), "false");
    assert_eq!(h.js("document.querySelectorAll('.meal-details').length"), 0);

    h.click(".meal-toggle");
    h.wait_for(&format!("{expanded} === 'true'"));
    assert_eq!(h.js("document.querySelectorAll('.meal-details').length"), 1);
    assert_eq!(
        h.js("document.querySelector('.meal-details').getBoundingClientRect().height > 0"),
        true
    );

    h.click(".meal-toggle");
    h.wait_for(&format!("{expanded} === 'false'"));
    assert_eq!(h.js("document.querySelectorAll('.meal-details').length"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keyboard_follows_day_link_and_expands_meal() {
    let h = Harness::start("", 1280);

    // Enter on the focused "Next day" link opens Tuesday.
    h.js("document.querySelector(\"a[aria-label='Next day']\").focus()");
    h.press("Enter");
    h.wait_page("/2026-10-27");
    assert_eq!(h.heading(), "Tuesday, October 27");

    // Back to Monday, then Space on a focused meal toggle expands it.
    h.goto("/2026-10-26");
    let expanded = "document.querySelector('.meal-toggle').getAttribute('aria-expanded')";
    h.js("document.querySelector('.meal-toggle').focus()");
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'true'"));
    assert_eq!(h.js("document.querySelectorAll('.meal-details').length"), 1);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn script_terminating_names_render_as_text() {
    let sql = crafted_week(46, &[(XSS_NAME, [100.0, 1.0, 1.0, 1.0, 1.0])]);
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/46");
    assert_eq!(h.text(".meal-toggle"), XSS_NAME);
    assert_eq!(h.js("typeof window.pwned"), "undefined");
    assert_eq!(
        h.js("document.querySelectorAll('.meal-toggle b').length"),
        0
    );
    assert_eq!(
        h.js("document.querySelectorAll('.meal-toggle *').length"),
        0
    );
}

/// No overlapping summary items, values fit their boxes, no horizontal page overflow.
fn assert_summary_layout(h: &Harness) {
    let report = h.js(
        r#"(() => {
          const items = [...document.querySelectorAll('.summary-item')];
          const r = items.map(e => e.getBoundingClientRect());
          const overlaps = [];
          for (let i = 0; i < r.length; i++) for (let j = i + 1; j < r.length; j++) {
            const w = Math.min(r[i].right, r[j].right) - Math.max(r[i].left, r[j].left);
            const hh = Math.min(r[i].bottom, r[j].bottom) - Math.max(r[i].top, r[j].top);
            if (w > 0.5 && hh > 0.5) overlaps.push([i, j]);
          }
          const overflowing = items.map((item, i) => {
            const v = item.querySelector('.summary-value');
            const range = document.createRange();
            range.selectNodeContents(v);
            const t = range.getBoundingClientRect();
            return (v.scrollWidth > v.clientWidth + 0.5) || t.left < r[i].left - 0.5 || t.right > r[i].right + 0.5;
          });
          return {
            count: items.length,
            overlaps,
            overflowing,
            pageOverflow: document.documentElement.scrollWidth > window.innerWidth,
            innerWidth: window.innerWidth,
          };
        })()"#,
    );
    assert_eq!(report["count"], 5, "{report}");
    assert_eq!(report["overlaps"], serde_json::json!([]), "{report}");
    assert_eq!(
        report["overflowing"],
        serde_json::json!([false, false, false, false, false]),
        "{report}"
    );
    assert_eq!(report["pageOverflow"], false, "{report}");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn summary_layout_at_375px() {
    let h = Harness::start("", 375);
    assert_eq!(h.js("window.innerWidth"), 375);
    assert_summary_layout(&h);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn summary_layout_at_1280px() {
    let h = Harness::start("", 1280);
    assert_eq!(h.js("window.innerWidth"), 1280);
    assert_summary_layout(&h);
}

fn clock_at(y: i32, mo: u32, d: u32, h: u32, mi: u32, sec: u32) -> Clock {
    Clock::fixed(
        sous::calendar::DEFAULT_TIMEZONE,
        chrono::Utc.with_ymd_and_hms(y, mo, d, h, mi, sec).unwrap(),
    )
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn day_page_document_title_is_the_servers() {
    // 23:30 UTC on Nov 10 is already Nov 11 in Berlin, whatever the browser's own timezone.
    let h = Opts::new()
        .clock(clock_at(2026, 11, 10, 23, 30, 0))
        .path("/2026-11-11")
        .launch();
    assert_eq!(h.js("document.title"), "Meal plan for Wed, Nov 11th");
    h.goto_page("/");
    assert_eq!(h.js("document.title"), "Meal plan for Wed, Nov 11th");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn plan_header_range_and_no_all_weeks_link() {
    let h = Harness::start("", 1280);
    assert_eq!(h.text(".title"), "Meal Plan: Oct 26 – Nov 1");
    // The only header link is the Today link (the harness's today is another week).
    assert_eq!(h.texts("a.all-weeks"), ["Today"]);
    assert_eq!(h.count("a.all-weeks.today-link"), 1);
    assert_eq!(
        h.js("document.body.textContent.includes('All weeks')"),
        false
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn year_page_orders_weeks_and_links_navigate() {
    let sql = bare_weeks(&[(2026, 1), (2027, 1), (2025, 52), (2026, 53)]);
    let h = Harness::start(&sql, 1280);
    h.goto_page("/2026");
    assert_eq!(h.status(), 200);
    assert_eq!(h.text(".title"), "Meal Plan: 2026");
    assert_eq!(h.js("document.title"), "2026 — Meal Plan");
    // Only 2026 weeks, newest first, with the week that starts in 2025 (W1) included.
    assert_eq!(
        h.texts(".week-list > li > a.week-link .week-link-title"),
        ["Week 53 · 2026", "Week 44 · 2026", "Week 1 · 2026"]
    );
    assert_eq!(
        h.texts(".week-link-range"),
        [
            "Dec 28, 2026 – Jan 3, 2027",
            "Oct 26 – Nov 1, 2026",
            "Dec 29, 2025 – Jan 4, 2026",
        ]
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('.week-link')].map(a => a.getAttribute('href'))"),
        serde_json::json!(["/2026/53", "/2026/44", "/2026/1"])
    );

    // A change made by another connection shows up on reload; a future week is allowed.
    h.exec(&bare_weeks(&[(2026, 52)]));
    h.goto_page("/2026");
    let titles = h.texts(".week-link-title");
    assert_eq!(titles.len(), 4);
    assert_eq!(titles[0], "Week 53 · 2026");
    assert_eq!(titles[1], "Week 52 · 2026");

    // Following an entry opens that week; a stored future week shows its Monday and the URL stays put.
    h.exec(&bare_weeks(&[(2027, 2)]));
    h.goto_page("/2027");
    h.click(".week-link[href='/2027/2']");
    h.wait_page("/2027/2");
    assert_eq!(h.status(), 200);
    assert_eq!(h.text(".title"), "Meal Plan: Jan 11 – Jan 17");
    assert_eq!(h.heading(), "Monday, January 11");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn year_header_links_in_order_same_style_one_row_right_aligned() {
    let sql = bare_weeks(&[(2025, 52), (2027, 1)]);
    let h = Harness::start(&sql, 1280);
    h.goto_page("/2026");
    assert_eq!(h.texts("a.all-weeks"), ["← 2025", "This week", "2027 →"]);
    assert_eq!(
        h.js("[...document.querySelectorAll('a.all-weeks')].map(a => a.getAttribute('href'))"),
        serde_json::json!(["/2025", "/", "/2027"])
    );
    assert_eq!(
        h.js("document.querySelectorAll('.header a.all-weeks').length"),
        3
    );
    let style = |prop: &str| {
        h.js(&format!(
            "new Set([...document.querySelectorAll('a.all-weeks')].map(a => getComputedStyle(a).{prop})).size"
        ))
    };
    assert_eq!(style("fontSize"), 1);
    assert_eq!(style("color"), 1);
    // One row: baseline alignment may shift boxes by a pixel or two when the arrow glyph
    // comes from a fallback font, but never by a line.
    assert_eq!(
        h.js("(() => { const t = [...document.querySelectorAll('a.all-weeks')].map(a => a.getBoundingClientRect().top); return Math.max(...t) - Math.min(...t) < 4; })()"),
        true
    );
    // Right-aligned: the last link ends at the right edge of the header, the first is not at the left edge.
    assert_eq!(
        h.js("Math.abs(document.querySelectorAll('a.all-weeks')[2].getBoundingClientRect().right - document.querySelector('.header').getBoundingClientRect().right) < 1"),
        true
    );
    assert_eq!(
        h.js("document.querySelectorAll('a.all-weeks')[0].getBoundingClientRect().left > document.querySelector('.header').getBoundingClientRect().left + 100"),
        true
    );

    h.click("a.all-weeks[href='/2025']");
    h.wait_page("/2025");
    assert_eq!(h.text(".title"), "Meal Plan: 2025");
    assert_eq!(h.texts("a.all-weeks"), ["This week", "2026 →"]);
    h.click("a.all-weeks[href='/']");
    h.wait_page("/");
    assert_eq!(h.text(".title"), "Meal Plan: Nov 30 – Dec 6, 2026");
    h.goto_page("/2026");
    h.click("a.all-weeks[href='/2027']");
    h.wait_page("/2027");
    assert_eq!(h.text(".title"), "Meal Plan: 2027");
    assert_eq!(h.texts("a.all-weeks"), ["← 2026", "This week"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn year_links_skip_gap_years_and_empty_year_keeps_links() {
    let sql = bare_weeks(&[(2024, 10)]);
    let h = Opts::new().sql(&sql).launch();
    // Plans exist in 2024 and 2026 only: neither is adjacent to the other.
    h.goto_page("/2026");
    assert_eq!(h.status(), 200);
    assert_eq!(h.texts("a.all-weeks"), ["This week"]);
    h.goto_page("/2024");
    assert_eq!(h.texts("a.all-weeks"), ["This week"]);

    // An empty year (404) still shows its adjacent links and the empty message.
    let sql = bare_weeks(&[(2024, 10), (2026, 1)]);
    let h = Opts::new().db(Db::Empty).sql(&sql).launch();
    h.goto_page("/2025");
    assert_eq!(h.status(), 404);
    assert_eq!(h.text(".title"), "Meal Plan: 2025");
    assert_eq!(h.texts(".empty"), ["No meal plans available yet."]);
    assert_eq!(h.texts("a.all-weeks"), ["← 2024", "This week", "2026 →"]);
    assert_eq!(h.js("document.querySelectorAll('.week-link').length"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_is_on_plan_pages_only_and_all_weeks_is_gone() {
    let h = Harness::start("", 1280);
    let present = |h: &Harness| h.js("document.querySelectorAll('#calendar').length");
    let no_all_weeks = |h: &Harness, what: &str| {
        assert_eq!(
            h.js("document.body.textContent.includes('All weeks')"),
            false,
            "{what}"
        );
    };
    for (path, status) in [
        ("/2026/44", 200),
        ("/2026/45", 404),
        ("/2026/54", 404),
        ("/2026-10-28", 200),
        ("/2026-11-11", 404),
        ("/2026-02-30", 404),
    ] {
        h.goto_page(path);
        assert_eq!(h.status(), status, "{path}");
        assert_eq!(present(&h), 1, "{path}");
        no_all_weeks(&h, path);
    }
    assert_eq!(h.texts("a.nav-link"), ["This week"]);

    // `/` with an empty database is a 200 missing-plan page with the calendar.
    let e = Opts::new().db(Db::Empty).path("/").launch();
    assert_eq!(e.status(), 200);
    assert_eq!(present(&e), 1);
    no_all_weeks(&e, "/ (empty)");

    // Year pages and the 503 page have no calendar.
    h.goto_page("/2026");
    assert_eq!(present(&h), 0);
    let u = Opts::new().db(Db::ClosedPool).path("/").launch();
    assert_eq!(u.status(), 503);
    assert_eq!(present(&u), 0);
    no_all_weeks(&u, "503");
}

impl Harness {
    fn cal_heading(&self) -> String {
        self.text(".cal-title")
    }

    /// The text of every cell of every calendar row: the week number, then the seven day numbers.
    fn cal_rows(&self) -> Vec<Vec<String>> {
        let v = self.js(
            "[...document.querySelectorAll('#calendar .cal-row')].map(r => [...r.children].map(c => c.textContent))",
        );
        serde_json::from_value(v).unwrap()
    }

    /// The `href` of every calendar date link, in DOM order.
    fn cal_hrefs(&self) -> Vec<String> {
        let v = self.js(
            "[...document.querySelectorAll('#calendar a.cal-cell')].map(a => a.getAttribute('href'))",
        );
        serde_json::from_value(v).unwrap()
    }

    /// `[href, aria-label]` of every date link carrying at least one mark.
    fn cal_marked(&self) -> Vec<(String, String)> {
        let v = self.js(
            "[...document.querySelectorAll('#calendar a.cal-cell')].filter(a => a.querySelector('.cal-mark')).map(a => [a.getAttribute('href'), a.getAttribute('aria-label')])",
        );
        serde_json::from_value(v).unwrap()
    }

    /// The `href` of every date link with `aria-current`.
    fn cal_current(&self) -> Vec<String> {
        let v = self.js(
            "[...document.querySelectorAll('#calendar [aria-current]')].map(a => a.getAttribute('aria-current') + ':' + a.getAttribute('href'))",
        );
        serde_json::from_value(v).unwrap()
    }

    /// The `[x, y]` day-of-month texts of the cells carrying the today mark.
    fn cal_today_cells(&self) -> Vec<String> {
        let v = self.js("[...document.querySelectorAll('#calendar .cal-today')].map(c => c.textContent + (c.classList.contains('cal-out') ? ' out' : ''))");
        serde_json::from_value(v).unwrap()
    }

    /// Click one of the calendar's month buttons, opening the calendar first when it is closed.
    fn cal_click(&self, label: &str) {
        self.open_calendar();
        self.click(&format!("#calendar button[aria-label='{label}']"));
    }

    /// Open the calendar with the day heading's button when the page has one and the calendar is closed.
    fn open_calendar(&self) {
        self.js("(() => { const t = document.querySelector('.day-toggle'); \
                 if (t && t.getAttribute('aria-expanded') === 'false') t.click(); })()");
        self.wait_for("document.querySelector('#calendar').offsetParent !== null");
    }
}

/// Expected date-link hrefs of a month's grid (whole Monday-first rows), from chrono.
fn expected_month_hrefs(year: i32, month: u32) -> Vec<String> {
    use chrono::{Datelike, NaiveDate};
    let first = NaiveDate::from_ymd_opt(year, month, 1).unwrap();
    let next = if month == 12 {
        NaiveDate::from_ymd_opt(year + 1, 1, 1)
    } else {
        NaiveDate::from_ymd_opt(year, month + 1, 1)
    }
    .unwrap();
    let mut monday = first - chrono::Duration::days(first.weekday().num_days_from_monday() as i64);
    let mut hrefs = vec![];
    while monday < next {
        for i in 0..7 {
            let date = monday + chrono::Duration::days(i);
            hrefs.push(format!(
                "/{:04}-{:02}-{:02}",
                date.year(),
                date.month(),
                date.day()
            ));
        }
        monday += chrono::Duration::days(7);
    }
    hrefs
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_opens_on_the_expected_month() {
    let sql = bare_weeks(&[(2026, 1)]);
    let h = Opts::new().sql(&sql).launch();
    assert_eq!(h.cal_heading(), "October 2026");
    h.goto_page("/2026/1");
    assert_eq!(h.cal_heading(), "January 2026");
    h.goto_page("/2026/45");
    assert_eq!(h.cal_heading(), "November 2026");

    // A date page opens on the month of its date, also when the week's Thursday is in another month:
    // 2025-12-29 is in 2026-W1, whose Thursday is January 1, 2026.
    h.goto_page("/2025-12-29");
    assert_eq!(h.status(), 200);
    assert_eq!(h.cal_heading(), "December 2025");
    h.goto_page("/2026-01-01");
    assert_eq!(h.cal_heading(), "January 2026");
    h.goto_page("/2026-11-01");
    assert_eq!(h.status(), 200);
    assert_eq!(h.cal_heading(), "November 2026");
    // `/2026/44` and `/` keep the Thursday's month (October 29).
    h.goto_page("/2026/44");
    assert_eq!(h.cal_heading(), "October 2026");

    // The missing-plan page of a date opens on the date's month too.
    let h = Opts::new().launch();
    h.goto_page("/2025-12-29");
    assert_eq!(h.status(), 404);
    assert_eq!(h.cal_heading(), "December 2025");
    h.goto_page("/2026/1");
    assert_eq!(h.status(), 404);
    assert_eq!(h.cal_heading(), "January 2026");

    // The invalid date page and the invalid week page open on today's month (December 2, 2026).
    h.goto_page("/2026-02-30");
    assert_eq!(h.status(), 404);
    assert_eq!(h.cal_heading(), "December 2026");
    h.goto_page("/2026/54");
    assert_eq!(h.cal_heading(), "December 2026");

    // Today's month follows the server's clock and not the browser's:
    // 2026-11-30 23:30Z is already December 1 in Berlin.
    let h = Opts::new()
        .clock(clock_at(2026, 11, 30, 23, 30, 0))
        .path("/2026/54")
        .launch();
    h.set_browser_timezone("America/Los_Angeles");
    for path in ["/2026/54", "/2026-02-30"] {
        h.goto_page(path);
        assert_eq!(h.status(), 404);
        assert_eq!(h.cal_heading(), "December 2026", "{path}");
        assert_eq!(h.cal_today_cells(), ["1"], "{path}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_dates_link_to_date_paths_and_rows_are_not_links() {
    let h = Opts::new().launch();
    h.goto_page("/2026/1");
    assert_eq!(h.cal_heading(), "January 2026");
    // Every date of the grid is a link, including the dimmed ones of December 2025 and February 2026.
    let expected = expected_month_hrefs(2026, 1);
    assert_eq!(expected.len(), 35);
    assert_eq!(h.cal_hrefs(), expected);
    assert_eq!(h.cal_hrefs()[0], "/2025-12-29");
    assert_eq!(h.cal_hrefs()[34], "/2026-02-01");
    // Week rows are plain elements.
    assert_eq!(h.count("#calendar a.cal-row"), 0);
    assert_eq!(h.count("#calendar div.cal-row"), 5);
    assert_eq!(h.count("#calendar .cal-row a:not(.cal-cell)"), 0);
    let rows = h.cal_rows();
    assert_eq!(rows[0][..3], ["1", "29", "30"]);

    h.goto_page("/2026/44");
    assert_eq!(h.cal_heading(), "October 2026");
    assert_eq!(h.cal_hrefs(), expected_month_hrefs(2026, 10));
    // Each row shows its week number and seven dates, in the expected layout.
    let rows = h.cal_rows();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4], ["44", "26", "27", "28", "29", "30", "31", "1"]);

    // December 2020, then January 2021, whose first row is ISO 2020-W53.
    h.goto_page("/2020/53");
    // Its Thursday is December 31, 2020.
    assert_eq!(h.cal_heading(), "December 2020");
    assert_eq!(h.cal_hrefs(), expected_month_hrefs(2020, 12));
    h.cal_click("Next month");
    assert_eq!(h.cal_heading(), "January 2021");
    assert_eq!(h.cal_hrefs(), expected_month_hrefs(2021, 1));
    assert_eq!(h.cal_rows()[0][0], "53");
    assert_eq!(h.cal_hrefs()[4], "/2021-01-01");

    // A date of an unplanned week opens the missing-plan page; a date of a planned week opens its plan,
    // also from a dimmed cell.
    h.goto_page("/2026/44");
    h.cal_click("Next month");
    h.click("#calendar a[href='/2026-11-11']");
    h.wait_page("/2026-11-11");
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    // The missing-plan page has the day row of its date, with the calendar closed.
    assert_eq!(h.count(".day-row"), 1);
    assert_eq!(h.heading(), "Wednesday, November 11");
    assert!(!h.calendar_shown());
    h.goto_page("/2026/45");
    h.cal_click("Previous month");
    h.click("#calendar a[href='/2026-10-28']");
    h.wait_page("/2026-10-28");
    assert_eq!(h.status(), 200);
    assert_eq!(h.text(".title"), "Meal Plan: Oct 26 – Nov 1");
    assert_eq!(h.heading(), "Wednesday, October 28");
    // Sunday, November 1 is a dimmed cell of the November grid but a date of the displayed week.
    h.goto_page("/2026-10-28");
    h.open_calendar();
    h.click("#calendar a[href='/2026-11-01']");
    h.wait_page("/2026-11-01");
    assert_eq!(h.heading(), "Sunday, November 1");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_marks_planned_weeks_and_the_displayed_week() {
    let sql = bare_weeks(&[(2026, 46), (2026, 1)]);
    let h = Opts::new().sql(&sql).launch();
    let planned = |h: &Harness| -> Vec<String> {
        let v = h.js("[...document.querySelectorAll('#calendar .cal-planned')].map(r => r.querySelector('.cal-wk').textContent)");
        serde_json::from_value(v).unwrap()
    };
    assert_eq!(planned(&h), ["44"]);
    // `/2026/44` displays its Monday (the clock is outside the week).
    assert_eq!(h.cal_current(), ["page:/2026-10-26"]);
    // The planned dot is visible.
    assert_eq!(
        h.js("getComputedStyle(document.querySelector('.cal-planned .cal-dot')).backgroundColor !== 'rgba(0, 0, 0, 0)'"),
        true
    );
    h.cal_click("Next month");
    assert_eq!(h.cal_heading(), "November 2026");
    assert_eq!(planned(&h), ["44", "46"]);
    // Only the displayed date is current, in the dimmed part of the grid.
    assert_eq!(h.cal_current(), ["page:/2026-10-26"]);
    assert_eq!(
        h.js("document.querySelector('#calendar [aria-current]').classList.contains('cal-out')"),
        true
    );
    // Week rows are not links and carry no label of their own.
    assert_eq!(h.count("#calendar .cal-row[aria-label]"), 0);
    // The displayed date is the blue fill.
    assert_eq!(
        h.js(
            "getComputedStyle(document.querySelector('#calendar [aria-current]')).backgroundColor"
        ),
        LIGHT.rgb("blue")
    );
    assert_eq!(h.count("#calendar .cal-selected"), 1);

    h.goto_page("/2026/1");
    assert_eq!(h.cal_rows()[0][0], "1");
    assert_eq!(planned(&h), ["1"]);
    assert_eq!(h.cal_current(), ["page:/2025-12-29"]);

    // The date page of another day of the week marks that day.
    h.goto_page("/2026-01-03");
    assert_eq!(h.cal_current(), ["page:/2026-01-03"]);

    // Today follows the server clock (Berlin Dec 2), not the browser (Kiritimati: Dec 3).
    let h = Opts::new()
        .clock(clock_at(2026, 12, 2, 10, 30, 0))
        .path("/2026/49")
        .launch();
    h.set_browser_timezone("Pacific/Kiritimati");
    h.goto_page("/2026/49");
    assert_eq!(h.cal_heading(), "December 2026");
    assert_eq!(h.cal_today_cells(), ["2"]);
    h.cal_click("Previous month");
    assert_eq!(h.cal_heading(), "November 2026");
    assert_eq!(h.cal_today_cells(), ["2 out"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_month_navigation_is_local() {
    let h = Opts::new().launch();
    // An expanded meal, before navigating.
    h.click(".meal-toggle");
    h.wait_for("document.querySelectorAll('.meal-details').length === 1");
    let urls = h.requested_urls();
    let href = h.js("location.href");
    h.cal_click("Previous month");
    h.cal_click("Previous month");
    assert_eq!(h.cal_heading(), "August 2026");
    // No row of August 2026 is the displayed week.
    assert_eq!(
        h.js("document.querySelectorAll('#calendar [aria-current]').length"),
        0
    );
    // Keyboard: focus the next button and press Enter and Space.
    h.js("document.querySelector(\"#calendar button[aria-label='Next month']\").focus()");
    h.press("Enter");
    h.press(" ");
    assert_eq!(h.cal_heading(), "October 2026");
    h.cal_click("Next month");
    assert_eq!(h.cal_heading(), "November 2026");
    assert_eq!(
        h.js("document.querySelectorAll('#calendar [aria-current]').length"),
        1
    );
    h.cal_click("Previous month");
    assert_eq!(h.cal_heading(), "October 2026");
    assert_eq!(
        h.js("document.querySelector('#calendar [aria-current]').getAttribute('href')"),
        "/2026-10-26"
    );

    assert_eq!(h.requested_urls(), urls);
    assert_eq!(h.js("location.href"), href);
    // The expanded meal stays expanded.
    assert_eq!(h.js("document.querySelectorAll('.meal-details').length"), 1);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_range_limits() {
    let h = Opts::new().path("/0001/1").launch();
    assert_eq!(h.status(), 404);
    assert_eq!(h.cal_heading(), "January 0001");
    assert_eq!(
        h.js("document.querySelector(\"#calendar button[aria-label='Previous month']\").disabled"),
        true
    );
    assert_eq!(
        h.js("document.querySelector(\"#calendar button[aria-label='Next month']\").disabled"),
        false
    );
    assert_eq!(h.cal_hrefs()[0], "/0001-01-01");
    assert_eq!(h.cal_rows()[0][..3], ["1", "1", "2"]);
    h.js("document.querySelector(\"#calendar button[aria-label='Previous month']\").click()");
    assert_eq!(h.cal_heading(), "January 0001");
    assert_eq!(h.pathname(), "/0001/1");

    h.goto_page("/9999/51");
    assert_eq!(h.status(), 404);
    assert_eq!(h.cal_heading(), "December 9999");
    assert_eq!(
        h.js("document.querySelector(\"#calendar button[aria-label='Next month']\").disabled"),
        true
    );
    assert_eq!(
        h.js("document.querySelector(\"#calendar button[aria-label='Previous month']\").disabled"),
        false
    );
    let rows = h.cal_rows();
    let (last, others) = rows.split_last().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(last, &["52", "27", "28", "29", "30", "31", "1", "2"]);
    // The last week ends in year 10000: its dates are plain text, the other four weeks are links.
    assert_eq!(h.count("#calendar .cal-row:last-child a"), 0);
    assert_eq!(h.count("#calendar .cal-row:last-child .cal-cell"), 7);
    assert_eq!(h.count("#calendar a.cal-cell"), 28);
    assert_eq!(h.cal_hrefs().last().unwrap(), "/9999-12-26");
    assert_eq!(others.len(), 4);
    h.js("document.querySelector(\"#calendar button[aria-label='Next month']\").click()");
    assert_eq!(h.cal_heading(), "December 9999");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_reflects_committed_weeks_on_reload() {
    let h = Opts::new().launch();
    let planned =
        "[...document.querySelectorAll('#calendar .cal-planned .cal-wk')].map(r => r.textContent)";
    assert_eq!(h.js(planned), serde_json::json!(["44"]));
    h.exec(&bare_weeks(&[(2026, 43)]));
    h.goto_page("/2026/44");
    assert_eq!(h.js(planned), serde_json::json!(["43", "44"]));
}

impl Harness {
    fn calendar_shown(&self) -> bool {
        self.js("getComputedStyle(document.querySelector('#calendar')).display !== 'none'")
            .as_bool()
            .unwrap()
    }

    /// The day heading button's `aria-expanded`.
    fn expanded(&self) -> String {
        self.js("document.querySelector('.day-toggle').getAttribute('aria-expanded')")
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Open and close once with the pointer, asserting `aria-expanded` and that the page still fits.
    fn toggle_once(&self) {
        assert!(!self.calendar_shown());
        assert_eq!(self.expanded(), "false");
        self.click(".day-toggle");
        self.wait_for("document.querySelector('#calendar').offsetParent !== null");
        assert_eq!(self.expanded(), "true");
        assert_eq!(
            self.js("document.documentElement.scrollWidth <= window.innerWidth"),
            true
        );
        self.click(".day-toggle");
        self.wait_for("document.querySelector('#calendar').offsetParent === null");
        assert_eq!(self.expanded(), "false");
    }

    /// `[left, right, top, bottom]` of the first element matching `selector`.
    fn rect(&self, selector: &str) -> [f64; 4] {
        let v = self.js(&format!(
            "(() => {{ const r = document.querySelector('{selector}').getBoundingClientRect(); \
             return [r.left, r.right, r.top, r.bottom]; }})()"
        ));
        serde_json::from_value(v).unwrap()
    }
}

/// One centred column of at most 560px on every page kind, with no sidebar and no header "Calendar" button.
fn assert_one_column(width: u32) {
    let h = Opts::new().width(width).launch();
    for path in [
        "/2026/44",
        "/2026-10-28",
        "/2026-11-11",
        "/2026/54",
        "/2026-02-30",
        "/2026",
    ] {
        h.goto_page(path);
        // Classic scrollbars consume layout width on Linux; overlay scrollbars do not.
        let viewport = h
            .js("document.documentElement.clientWidth")
            .as_f64()
            .unwrap();
        let column = viewport.min(560.0);
        let [left, right, _, _] = h.rect(".app");
        assert!(right - left <= 560.0, "{path}: column {}", right - left);
        assert_eq!(right - left, column, "{path}: column width");
        assert!((left - (viewport - right)).abs() <= 1.0, "{path}: centred");
        assert_eq!(h.count(".calendar-toggle"), 0, "{path}: header button");
        assert_eq!(h.count(".sidebar"), 0, "{path}: sidebar");
        assert_eq!(
            h.js("document.documentElement.scrollWidth <= window.innerWidth"),
            true,
            "{path}: overflow"
        );
        if h.count("#calendar") == 1 {
            // The calendar is inside the column, never beside it.
            h.open_calendar();
            let [cl, cr, _, _] = h.rect("#calendar");
            assert!(cl >= left - 0.5 && cr <= right + 0.5, "{path}: calendar");
            assert_eq!(
                h.js("getComputedStyle(document.querySelector('#calendar')).position"),
                "static",
                "{path}"
            );
        }
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn every_page_is_one_column_of_at_most_560px_at_1280px() {
    assert_one_column(1280);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn every_page_is_one_column_of_at_most_560px_at_900px() {
    assert_one_column(900);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn every_page_is_one_column_of_at_most_560px_at_375px() {
    assert_one_column(375);
}

/// The calendar is hidden by default on a day page; the day heading's button shows and hides it.
fn assert_calendar_toggle(width: u32) {
    let h = Opts::new().width(width).launch();
    assert!(!h.calendar_shown());
    assert_eq!(h.count("#calendar:not(.is-open)"), 1);
    assert_eq!(h.expanded(), "false");
    assert_eq!(h.count(".calendar-toggle"), 0);
    // The heading is a button with the heading text, controlling the calendar.
    assert_eq!(
        h.count("h2.day-heading > button.day-toggle[type=button]"),
        1
    );
    assert_eq!(
        h.js("document.querySelector('.day-toggle').getAttribute('aria-controls')"),
        "calendar"
    );
    assert_eq!(
        h.js("document.querySelector('.day-toggle').getAttribute('aria-label')"),
        format!("{}, calendar", h.heading())
    );
    // A dashed underline marks it as a link.
    assert_eq!(
        h.js("getComputedStyle(document.querySelector('.day-toggle')).textDecorationStyle"),
        "dashed"
    );

    // Pointer: opens below the day row and above the content; closes again.
    h.click(".day-toggle");
    h.wait_for("document.querySelector('#calendar').offsetParent !== null");
    assert_eq!(h.expanded(), "true");
    assert_eq!(h.count("#calendar.is-open"), 1);
    assert!(h.rect("#calendar")[2] >= h.rect(".day-row")[3]);
    assert!(h.rect("#calendar")[3] <= h.rect(".summary")[2]);
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
    h.click(".day-toggle");
    h.wait_for("document.querySelector('#calendar').offsetParent === null");
    assert_eq!(h.expanded(), "false");

    // Keyboard: Enter and Space on the focused button toggle too.
    h.js("document.querySelector('.day-toggle').focus()");
    h.press("Enter");
    h.wait_for("document.querySelector('#calendar').offsetParent !== null");
    assert_eq!(h.expanded(), "true");
    h.press(" ");
    h.wait_for("document.querySelector('#calendar').offsetParent === null");
    assert_eq!(h.expanded(), "false");
    // Picking a date opens that page with the calendar closed, as does a reload.
    h.press("Enter");
    h.wait_for("document.querySelector('#calendar').offsetParent !== null");
    h.click("#calendar a[href='/2026-10-28']");
    h.wait_page("/2026-10-28");
    assert!(!h.calendar_shown());
    assert_eq!(h.expanded(), "false");
    h.goto("/2026/44");
    assert!(!h.calendar_shown());

    // The missing-plan page toggles too, and fits when open.
    h.goto_page("/2026/45");
    h.toggle_once();
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_toggles_from_the_day_heading_at_375px() {
    assert_calendar_toggle(375);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_toggles_from_the_day_heading_at_1280px() {
    assert_calendar_toggle(1280);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn invalid_pages_always_show_the_calendar_below_the_message_without_a_toggle() {
    let h = Opts::new().launch();
    for path in ["/2026/54", "/2026-02-30"] {
        h.goto_page(path);
        assert_eq!(h.status(), 404, "{path}");
        assert_eq!(h.count(".day-row"), 0, "{path}");
        assert_eq!(h.count(".day-toggle"), 0, "{path}");
        assert_eq!(h.count("#calendar.calendar.is-open"), 1, "{path}");
        assert!(h.calendar_shown(), "{path}");
        // The message and its "This week" link come first, then the calendar.
        assert_eq!(
            h.js("[...document.querySelector('.app').children].map(e => e.className)"),
            serde_json::json!(["header", "empty", "nav", "calendar is-open", "footer"]),
            "{path}"
        );
        assert!(h.rect(".nav")[3] <= h.rect("#calendar")[2], "{path}");
        assert_eq!(h.texts("a.nav-link"), ["This week"], "{path}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn year_link_appears_after_another_connection_commits_adjacent_plan() {
    let h = Harness::start("", 1280);
    h.goto_page("/2026");
    assert_eq!(h.texts("a.all-weeks"), ["This week"]);
    h.exec(&bare_weeks(&[(2027, 1)]));
    h.goto_page("/2026");
    assert_eq!(h.texts("a.all-weeks"), ["This week", "2027 →"]);
    h.exec(&bare_weeks(&[(2025, 1)]));
    h.goto_page("/2026");
    assert_eq!(h.texts("a.all-weeks"), ["← 2025", "This week", "2027 →"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn past_week_shows_monday_and_keeps_url() {
    // The default clock is in W49, so W44 is in the past.
    let h = Harness::start("", 1280);
    assert_eq!(h.pathname(), "/2026/44");
    assert_eq!(h.heading(), "Monday, October 26");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn missing_week_pages_have_the_calendar_and_no_links() {
    let h = Harness::start("", 1280);

    // Explicit missing week, across an ISO year boundary: 404 with the full range and years.
    h.goto_page("/2026/53");
    assert_eq!(h.status(), 404);
    assert_eq!(h.pathname(), "/2026/53");
    assert_eq!(h.text(".title"), "Meal Plan: Dec 28, 2026 – Jan 3, 2027");
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    assert_eq!(
        h.js("document.querySelectorAll('.week-list, .week-link').length"),
        0
    );
    assert_eq!(h.js("document.querySelectorAll('a.nav-link').length"), 0);
    // The only header link is the Today link.
    assert_eq!(h.texts("a.all-weeks"), ["Today"]);
    assert_eq!(h.count("a.all-weeks.today-link"), 1);
    assert_eq!(h.cal_heading(), "December 2026");
    // The day row of the displayed date (the week's Monday) with working steps and the calendar closed.
    assert_eq!(h.count(".day-row"), 1);
    assert_eq!(h.heading(), "Monday, December 28");
    assert_eq!(
        h.js(
            "[...document.querySelectorAll('.day-row a.day-step')].map(a => a.getAttribute('href'))"
        ),
        serde_json::json!(["/2026-12-27", "/2026-12-29"])
    );
    assert!(!h.calendar_shown());
    h.click("a.day-step[aria-label='Next day']");
    h.wait_page("/2026-12-29");
    assert_eq!(h.status(), 404);
    assert_eq!(h.heading(), "Tuesday, December 29");

    // `/` with the current week (W49: Nov 30 - Dec 6) not stored is a 200 and stays at `/`.
    h.goto_page("/");
    assert_eq!(h.status(), 200);
    assert_eq!(h.pathname(), "/");
    assert_eq!(h.text(".title"), "Meal Plan: Nov 30 – Dec 6, 2026");
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    assert_eq!(
        h.js("document.querySelectorAll('.week-list, .week-link').length"),
        0
    );
    assert_eq!(h.js("document.querySelectorAll('a.all-weeks').length"), 0);
    assert_eq!(h.cal_heading(), "December 2026");
    // Today is the displayed date.
    assert_eq!(h.heading(), "Wednesday, December 2");
    assert_eq!(h.count("a.day-step[href]"), 2);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn empty_database_pages() {
    let h = Opts::new().db(Db::Empty).path("/").launch();
    assert_eq!(h.status(), 200);
    // Missing page without any stored weeks: the message and a calendar without planned weeks.
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    assert_eq!(h.js("document.querySelectorAll('.week-list').length"), 0);
    assert_eq!(h.js("document.querySelectorAll('a.all-weeks').length"), 0);
    assert_eq!(h.cal_heading(), "December 2026");
    assert_eq!(h.js("document.querySelectorAll('.cal-planned').length"), 0);
    // The current year page is a 200 without plans.
    h.goto_page("/2026");
    assert_eq!(h.status(), 200);
    assert_eq!(h.texts(".empty"), ["No meal plans available yet."]);
    assert_eq!(h.js("document.querySelectorAll('.week-link').length"), 0);
    assert_eq!(h.texts("a.all-weeks"), ["This week"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn invalid_week_page_and_zero_padded_redirect() {
    let h = Harness::start("", 1280);
    h.goto_page("/2025/53");
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["Invalid week."]);
    assert_eq!(h.texts("a.nav-link"), ["This week"]);
    assert_eq!(h.text(".title"), "Meal Plan");

    h.goto_page("/2025/53");
    h.click("a.nav-link[href='/']");
    h.wait_page("/");
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);

    // Zero-padded paths redirect to the canonical path.
    h.goto_page("/2026/044");
    assert_eq!(h.pathname(), "/2026/44");
    assert_eq!(h.status(), 200);
    assert_eq!(h.text(".title"), "Meal Plan: Oct 26 – Nov 1");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn invalid_date_page() {
    let h = Harness::start("", 1280);
    for path in ["/2026-02-30", "/0000-01-01", "/9999-12-31"] {
        h.goto_page(path);
        assert_eq!(h.status(), 404, "{path}");
        assert_eq!(h.pathname(), path);
        assert_eq!(h.texts(".empty"), ["Invalid date."], "{path}");
        assert_eq!(h.texts("a.nav-link"), ["This week"], "{path}");
        assert_eq!(h.text(".title"), "Meal Plan", "{path}");
        assert_eq!(h.js("document.title"), "Invalid date — Meal Plan", "{path}");
        assert_eq!(h.count(".day-row, .day-heading, .day-step"), 0, "{path}");
        // The calendar is there, shown, on today's month (December 2, 2026).
        assert!(h.calendar_shown(), "{path}");
        assert_eq!(h.cal_heading(), "December 2026", "{path}");
        assert_eq!(h.cal_today_cells(), ["2"], "{path}");
    }
    h.click("a.nav-link[href='/']");
    h.wait_page("/");
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);

    // A malformed date is not a date path at all: a plain 404 without the app.
    h.navigate("/2026-1-5");
    assert_eq!(h.status(), 404);
    assert_eq!(h.count("#sous-page"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn database_failure_shows_unavailable_not_missing() {
    for mode in [Db::NoTables, Db::ClosedPool] {
        let h = Opts::new().db(mode).path("/").launch();
        for path in ["/", "/2026/44", "/2026", "/2026-10-28", "/2026-02-30"] {
            h.goto_page(path);
            assert_eq!(h.status(), 503, "{path}");
            assert_eq!(h.pathname(), path);
            assert_eq!(
                h.texts(".empty"),
                ["Meal plans are temporarily unavailable."],
                "{path}"
            );
            assert_eq!(h.text(".title"), "Meal Plan");
            assert_eq!(h.js("document.querySelectorAll('.week-link').length"), 0);
        }
        // The retry link goes to `/`, which is still unavailable.
        h.click("a.nav-link");
        h.wait_page("/");
        assert_eq!(h.status(), 503);
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn current_day_comes_from_server_clock_not_browser_timezone() {
    // 2026-11-01T22:30Z is Sunday 23:30 in Berlin (W44). The browser zones below are on
    // Monday (UTC+14) and Sunday (UTC-11) at that instant; neither may influence the shown day.
    let h = Opts::new()
        .clock(clock_at(2026, 11, 1, 22, 30, 0))
        .path("/")
        .launch();
    for tz in ["Pacific/Kiritimati", "Pacific/Pago_Pago"] {
        h.set_browser_timezone(tz);
        h.goto("/");
        assert_eq!(h.pathname(), "/");
        assert_eq!(h.text(".title"), "Meal Plan: Oct 26 – Nov 1");
        assert_eq!(h.heading(), "Sunday, November 1", "{tz}");
        // The same week at its permanent URL shows today too.
        h.goto("/2026/44");
        assert_eq!(h.heading(), "Sunday, November 1", "{tz}");
        assert_eq!(h.count(".tabs, .tab-button, .days, .day-button"), 0);
    }

    // The day changes at Berlin midnight (2026-10-27 23:00Z -> Wednesday), not at the browser's.
    for (clock, expected) in [
        (clock_at(2026, 10, 27, 22, 59, 59), "Tuesday, October 27"),
        (clock_at(2026, 10, 27, 23, 0, 0), "Wednesday, October 28"),
    ] {
        let h = Opts::new().clock(clock).path("/").launch();
        for tz in ["Pacific/Kiritimati", "Pacific/Pago_Pago"] {
            h.set_browser_timezone(tz);
            h.goto("/");
            assert_eq!(h.heading(), expected, "{tz}");
        }
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn year_boundary_week_shows_saturday() {
    // 2027-01-02 is a Saturday in ISO 2026-W53.
    let sql = bare_weeks(&[(2026, 53)]);
    let h = Opts::new()
        .sql(&sql)
        .clock(clock_at(2027, 1, 2, 12, 0, 0))
        .path("/")
        .launch();
    assert_eq!(h.pathname(), "/");
    assert_eq!(h.text(".title"), "Meal Plan: Dec 28 – Jan 3");
    assert_eq!(h.heading(), "Saturday, January 2");
    // The day links cross the year boundary.
    assert_eq!(
        h.js("document.querySelector(\"a[aria-label='Previous day']\").getAttribute('href')"),
        "/2027-01-01"
    );
    assert_eq!(
        h.js("document.querySelector(\"a[aria-label='Next day']\").getAttribute('href')"),
        "/2027-01-03"
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn list_pages_fit_375px() {
    let sql = bare_weeks(&[(2026, 53), (2027, 1)]);
    let h = Opts::new().sql(&sql).width(375).launch();
    for path in ["/2026", "/2026/52", "/2025/53", "/", "/2026-02-30"] {
        h.goto_page(path);
        assert_eq!(h.js("window.innerWidth"), 375);
        assert_eq!(
            h.js("document.documentElement.scrollWidth <= window.innerWidth"),
            true,
            "{path}"
        );
    }
    // A year page with all three header links fits too.
    h.exec(&bare_weeks(&[(2025, 1), (2027, 3)]));
    h.goto_page("/2026");
    assert_eq!(h.texts("a.all-weeks").len(), 3);
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
    // The plan page fits closed and open.
    h.goto("/2026/44");
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
    h.click(".day-toggle");
    h.wait_for("document.querySelector('#calendar').offsetParent !== null");
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
}

/// Feature 2 stub: fixed clock in ISO 2026-W49 (Wed), outside the fixture week.
fn test_clock() -> sous::calendar::Clock {
    use chrono::TimeZone;
    sous::calendar::Clock::fixed(
        sous::calendar::DEFAULT_TIMEZONE,
        chrono::Utc.with_ymd_and_hms(2026, 12, 2, 12, 0, 0).unwrap(),
    )
}

// ---- Feature 3: shopping lists -------------------------------------------------------------

const L1_LABEL: &str = "🛒 Monday Shop → covers Mon–Wed";
const L1_NOTE: &str = "You have: salmon, oats, walnuts, almonds, chia, miso, spices.";
const L2_LABEL: &str = "🧴 Household";
const L1_CATEGORIES: [&str; 3] = ["Produce", "Dairy / Chilled", "Bakery"];
const L1_ITEMS: [&str; 8] = [
    "1 cucumber",
    "1 courgette",
    "1 bag baby spinach (200g)",
    "200g mixed berries",
    "Fresh ginger",
    "2L oat milk",
    "Skyr (400g)",
    "1 loaf dark rye bread",
];
const L1_ID: &str = "00000005-0000-4000-8000-00000000001f";

/// SQL for ISO 2026-W`week` with a Monday linked to one shopping list:
/// (label, note, [(category, [item])]).
fn shop_week(week: u32, label: &str, note: Option<&str>, cats: &[(&str, &[&str])]) -> String {
    let q = |s: &str| s.replace('\'', "''");
    let base = 1000 * week;
    let list = id(0xc5, base);
    let mut sql = format!(
        "INSERT INTO weeks (id, iso_year, iso_week) VALUES ('{}', 2026, {week});\n\
         INSERT INTO days (id, week_id, weekday) VALUES ('{}', '{}', 1);\n\
         INSERT INTO shopping_lists (id, week_id, position, label, note) VALUES ('{list}', '{}', 0, '{}', {});\n\
         INSERT INTO day_shopping_lists (day_id, shopping_list_id, position) VALUES ('{}', '{list}', 0);\n",
        id(0xa1, base),
        id(0xa2, base),
        id(0xa1, base),
        id(0xa1, base),
        q(label),
        note.map_or("NULL".to_string(), |n| format!("'{}'", q(n))),
        id(0xa2, base),
    );
    for (ci, (name, items)) in cats.iter().enumerate() {
        let cat = id(0xc6, base + ci as u32);
        sql += &format!(
            "INSERT INTO shopping_categories (id, shopping_list_id, position, name) VALUES ('{cat}', '{list}', {ci}, '{}');\n",
            q(name)
        );
        for (ii, item) in items.iter().enumerate() {
            sql += &format!(
                "INSERT INTO shopping_items (id, category_id, position, text) VALUES ('{}', '{cat}', {ii}, '{}');\n",
                id(0xc7, base + (ci * 100 + ii) as u32),
                q(item)
            );
        }
    }
    sql
}

impl Harness {
    fn expand_all_shops(&self) {
        self.js("document.querySelectorAll('.shop-toggle[aria-expanded=false]').forEach(b => b.click())");
        self.wait_for(
            "[...document.querySelectorAll('.shop-toggle')].every(b => b.getAttribute('aria-expanded') === 'true')",
        );
    }

    fn count(&self, selector: &str) -> u64 {
        self.js(&format!("document.querySelectorAll('{selector}').length"))
            .as_u64()
            .unwrap()
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn monday_shows_two_shopping_cards_after_the_meals() {
    let h = Harness::start("", 1280);
    assert_eq!(h.texts(".shop-label"), [L2_LABEL, L1_LABEL]);
    assert_eq!(h.count(".shop"), 2);
    assert_eq!(
        h.js(
            "[...document.querySelectorAll('.shop')].every(s => \
             (s.compareDocumentPosition(document.querySelector('.meals')) & Node.DOCUMENT_POSITION_PRECEDING) !== 0)"
        ),
        true
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shared_list_appears_on_wednesday_and_unassigned_nowhere() {
    let h = Harness::start("", 1280);
    h.expand_all_shops();
    let monday_l1 = h.js(&format!(
        "document.getElementById('shop-{L1_ID}').textContent"
    ));

    h.goto("/2026-10-28");
    assert_eq!(h.texts(".shop-label"), [L1_LABEL]);
    assert_eq!(h.texts(".shop-note"), [L1_NOTE]);
    h.click(".shop-toggle");
    h.wait_for("document.querySelector('.shop-body') !== null");
    assert_eq!(h.texts(".shop-cat-name"), L1_CATEGORIES);
    assert_eq!(h.texts(".shop-items li"), L1_ITEMS);
    assert_eq!(
        h.js(&format!(
            "document.getElementById('shop-{L1_ID}').textContent"
        )),
        monday_l1
    );
    // The card comes after the empty-day message.
    assert_eq!(h.text(".empty"), "No meals planned for this day.");
    assert_eq!(
        h.js(
            "(document.querySelector('.shop').compareDocumentPosition(document.querySelector('.empty')) \
             & Node.DOCUMENT_POSITION_PRECEDING) !== 0"
        ),
        true
    );

    // Tuesday and Sunday have no cards, and no day shows the unassigned list.
    for (day, date) in W44_DATES.iter().enumerate() {
        h.goto(&format!("/{date}"));
        if day == 1 || day == 6 {
            assert_eq!(h.count(".shop"), 0, "day {day}");
        }
        assert!(
            !h.texts(".shop-label")
                .iter()
                .any(|t| t.contains("Thursday Top-Up")),
            "day {day}"
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_content_matches_fixture_and_reloads_changes() {
    let h = Harness::start("", 1280);
    // Collapsed: the note is exactly the stored note; the note-less card has no note element.
    assert_eq!(h.texts(".shop-note"), [L1_NOTE]);
    assert_eq!(
        h.js("document.querySelectorAll('.shop')[0].querySelector('.shop-note')"),
        serde_json::Value::Null
    );
    assert_eq!(h.count(".shop-body"), 0);

    h.expand_all_shops();
    assert_eq!(
        h.texts(".shop-cat-name"),
        ["Cleaning", "Spices", "Produce", "Dairy / Chilled", "Bakery"]
    );
    let mut items = vec!["Dish soap"];
    items.extend(L1_ITEMS);
    assert_eq!(h.texts(".shop-items li"), items);

    h.exec(&format!(
        "UPDATE shopping_items SET text = 'Fresh ginger root' WHERE text = 'Fresh ginger';\n\
         UPDATE shopping_lists SET note = 'Changed note.' WHERE id = '{L1_ID}';"
    ));
    h.goto("/2026/44");
    assert_eq!(h.texts(".shop-note"), ["Changed note."]);
    h.expand_all_shops();
    let items = h.texts(".shop-items li");
    assert!(items.contains(&"Fresh ginger root".to_string()));
    assert!(!items.contains(&"Fresh ginger".to_string()));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_items_are_plain_rows() {
    let h = Harness::start("", 1280);
    h.expand_all_shops();
    assert_eq!(h.count("[role=checkbox]"), 0);
    let items = h.count(".shop li");
    assert!(items > 0);
    assert_eq!(h.count(".shop li input[type=checkbox]"), items);
    assert_eq!(
        h.js("/\\d+\\/\\d+ items/.test(document.body.textContent)"),
        false
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('.shop li')].every(li => li.parentElement.tagName === 'UL' \
              && getComputedStyle(li).listStyleType === 'none')"),
        true
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('.shop li')].some(li => getComputedStyle(li).textDecorationLine.includes('line-through'))"),
        false
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_empty_states() {
    let sql = shop_week(45, "Empty list", None, &[]);
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/45");
    assert_eq!(h.count(".shop-body"), 0);
    h.click(".shop-toggle");
    h.wait_for("document.querySelector('.shop-body') !== null");
    assert_eq!(h.text(".shop-empty"), "No shopping items.");
    assert_eq!(h.count(".shop-cat"), 0);

    // The fixture's empty `Spices` category shows only its heading.
    h.goto("/2026/44");
    h.expand_all_shops();
    assert_eq!(
        h.js("(() => { const c = [...document.querySelectorAll('.shop-cat')].find(c => c.querySelector('.shop-cat-name').textContent === 'Spices'); \
              return [c.querySelectorAll('li').length, c.children.length]; })()"),
        serde_json::json!([0, 1])
    );
    assert_eq!(h.count(".shop-empty"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_pointer_toggle() {
    let h = Harness::start("", 1280);
    let expanded = "document.querySelector('.shop-toggle').getAttribute('aria-expanded')";
    let indicator = "document.querySelector('.shop-indicator').textContent";
    assert_eq!(h.js(expanded), "false");
    assert_eq!(h.js(indicator), "+");
    assert_eq!(h.count(".shop-body"), 0);

    h.click(".shop-toggle");
    h.wait_for(&format!("{expanded} === 'true'"));
    assert_eq!(h.js(indicator), "−");
    assert_eq!(h.count(".shop-body"), 1);
    assert_eq!(
        h.js("document.querySelector('.shop-toggle').getAttribute('aria-controls') === document.querySelector('.shop-body').id"),
        true
    );
    assert_eq!(
        h.js("document.querySelector('.shop-body').getBoundingClientRect().height > 0"),
        true
    );

    h.click(".shop-toggle");
    h.wait_for(&format!("{expanded} === 'false'"));
    assert_eq!(h.js(indicator), "+");
    assert_eq!(h.count(".shop-body"), 0);

    // Expansion resets when the day changes.
    h.click(".shop-toggle");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.step_day("Next day", "/2026-10-27");
    h.step_day("Previous day", "/2026-10-26");
    assert_eq!(h.count(".shop-body"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_keyboard_toggle() {
    let h = Harness::start("", 1280);
    // Tab reaches the first shopping toggle after the meals.
    h.tab_to(".shop-toggle");
    let expanded = "document.querySelector('.shop-toggle').getAttribute('aria-expanded')";
    h.press("Enter");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.press("Enter");
    h.wait_for(&format!("{expanded} === 'false'"));
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'false'"));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_text_renders_literally() {
    let sql = shop_week(46, XSS_NAME, Some(XSS_NAME), &[(XSS_NAME, &[XSS_NAME])]);
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/46");
    h.click(".shop-toggle");
    h.wait_for("document.querySelector('.shop-body') !== null");
    assert_eq!(h.text(".shop-label"), XSS_NAME);
    assert_eq!(h.text(".shop-note"), XSS_NAME);
    assert_eq!(h.text(".shop-cat-name"), XSS_NAME);
    assert_eq!(h.text(".shop li"), XSS_NAME);
    assert_eq!(h.js("typeof window.pwned"), "undefined");
    assert_eq!(h.count(".shop b"), 0);
}

fn assert_shop_layout(width: u32) {
    let h = Harness::start("", width);
    h.expand_all_shops();
    assert_eq!(h.js("window.innerWidth"), width);
    let report = h.js(
        "(() => { const app = document.querySelector('.app').getBoundingClientRect(); \
          return { fits: [...document.querySelectorAll('.shop')].every(s => { const r = s.getBoundingClientRect(); \
            return r.left >= app.left - 0.5 && r.right <= app.right + 0.5 && r.width <= 560; }), \
            appWidth: app.width, \
            noScroll: document.documentElement.scrollWidth <= window.innerWidth, \
            bg: getComputedStyle(document.querySelector('.shop')).backgroundColor, \
            open: document.querySelector('.shop').classList.contains('is-open'), \
            border: getComputedStyle(document.querySelector('.shop')).borderTopColor }; })()",
    );
    assert_eq!(report["fits"], true);
    assert!(report["appWidth"].as_f64().unwrap() <= 560.0);
    assert_eq!(report["noScroll"], true);
    assert_eq!(report["bg"], LIGHT.rgb("surface"));
    // A closed card has a line border; an open one is ringed in ink.
    let border = if report["open"] == true {
        "ink"
    } else {
        "line"
    };
    assert_eq!(report["border"], LIGHT.rgb(border));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_layout_at_375px() {
    assert_shop_layout(375);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_layout_at_1280px() {
    assert_shop_layout(1280);
}

// ---- Feature 4: prep, reminders --------------------------------------------------

/// Content for a crafted week (ISO 2026-W`week`) whose Monday carries a reminder.
struct Content<'a> {
    subtitle: Option<&'a str>,
    intro: Option<&'a str>,
    /// (title, body, icon)
    reminder: Option<(&'a str, Option<&'a str>, Option<&'a str>)>,
    /// (title, covers, [(name, time, instructions)])
    session: Option<(&'a str, Option<&'a str>, [&'a str; 3])>,
}

fn content_week(week: u32, c: &Content) -> String {
    let lit = |s: Option<&str>| {
        s.map_or("NULL".to_string(), |s| {
            format!("'{}'", s.replace('\'', "''"))
        })
    };
    let base = 1000 * week;
    let (rt, rb, ri) = c
        .reminder
        .map_or((None, None, None), |(t, b, i)| (Some(t), b, i));
    let mut sql = format!(
        "INSERT INTO weeks (id, iso_year, iso_week, subtitle, prep_intro) VALUES ('{}', 2026, {week}, {}, {});\n\
         INSERT INTO days (id, week_id, weekday, reminder_title, reminder_body, reminder_icon) \
         VALUES ('{}', '{}', 1, {}, {}, {});\n",
        id(0xa1, base),
        lit(c.subtitle),
        lit(c.intro),
        id(0xa2, base),
        id(0xa1, base),
        lit(rt),
        lit(rb),
        lit(ri),
    );
    if let Some((title, covers, [name, time, instructions])) = c.session {
        sql += &format!(
            "INSERT INTO prep_sessions (id, week_id, position, title, covers, weekday) VALUES ('{}', '{}', 0, {}, {}, 1);\n\
             INSERT INTO prep_tasks (id, session_id, position, name, time, instructions) \
             VALUES ('{}', '{}', 0, {}, {}, {});\n",
            id(0xd1, base),
            id(0xa1, base),
            lit(Some(title)),
            lit(covers),
            id(0xd2, base),
            id(0xd1, base),
            lit(Some(name)),
            lit(Some(time)),
            lit(Some(instructions)),
        );
    }
    sql
}

impl Harness {
    /// Computed styles of the first element matching `selector`, as `[property, ...]` values.
    fn styles(&self, selector: &str, props: &[&str]) -> Vec<String> {
        let v = self.js(&format!(
            "(() => {{ const s = getComputedStyle(document.querySelector('{selector}')); \
             return {props:?}.map(p => s[p]); }})()"
        ));
        serde_json::from_value(v).unwrap()
    }
}

#[test]
fn app_jsx_has_no_sample_content() {
    let src = include_str!("../web/app.jsx");
    for sample in [
        "Salmon week",
        "Sunday covers",
        "Weekly Variety",
        "Air Fryer Features",
        "Salmon Plan",
        "This Week",
        "Time for next week",
        "Ask Claude",
        "Oily fish",
    ] {
        assert!(!src.contains(sample), "app.jsx hardcodes {sample:?}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn no_tabs_or_day_bar() {
    let h = Harness::start("", 1280);
    for path in ["/2026-10-26", "/2026-10-28", "/2026-10-30", "/2026/44"] {
        h.goto(path);
        assert_eq!(
            h.count(".tabs, .tab-button, .days, .day-button"),
            0,
            "{path}"
        );
        assert_eq!(h.count("button[aria-pressed]"), 0, "{path}");
        let text = h.text(".app");
        for banned in ["Daily Plan", "Prep Sessions", "No prep sessions planned"] {
            assert!(!text.contains(banned), "{path}: {text}");
        }
    }
}

#[test]
fn app_sources_have_no_tabs_or_day_bar() {
    let jsx = include_str!("../web/app.jsx");
    for banned in [
        "tab-button",
        "day-button",
        "Daily Plan",
        "Prep Sessions",
        "No prep sessions planned",
        "selectedWeekday",
    ] {
        assert!(!jsx.contains(banned), "app.jsx still has {banned:?}");
    }
    let css = include_str!("../web/styles.css");
    for banned in [".tabs", ".tab-button", ".days", ".day-button"] {
        assert!(!css.contains(banned), "styles.css still has {banned:?}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn plan_page_order_is_day_row_calendar_summary_meals_then_tasks() {
    let h = Harness::start("", 1280);
    let order = "[...document.querySelector('.app').children].map(e => e.className.split(' ')[0])";
    let tasks =
        "[...document.querySelector('.tasks').children].map(e => e.className.split(' ')[0])";
    h.goto("/2026-10-26");
    assert_eq!(
        h.js(order),
        serde_json::json!([
            "header", "day-row", "calendar", "summary", "meals", "tasks", "footer"
        ])
    );
    assert_eq!(h.count(".meals > .meal"), 4);
    assert_eq!(
        h.js(tasks),
        serde_json::json!(["shop", "shop", "prep-intro", "prep"])
    );
    // The reminder of Monday has no title and is not shown.
    h.goto("/2026-10-28");
    assert_eq!(
        h.js(order),
        serde_json::json!(["header", "day-row", "calendar", "empty", "tasks", "footer"])
    );
    assert_eq!(
        h.js(tasks),
        serde_json::json!(["shop", "prep-intro", "prep", "reminder"])
    );
    assert_eq!(h.text(".reminder-title"), "Shop day");

    // The prep card of Monday expands and collapses with the pointer and the keyboard,
    // and shows every task's name, time and instructions.
    h.goto("/2026-10-26");
    let expanded = "document.querySelector('.prep-toggle').getAttribute('aria-expanded')";
    assert_eq!(h.js(expanded), "false");
    assert_eq!(h.count(".prep-body"), 0);
    h.click(".prep-toggle");
    h.wait_for(&format!("{expanded} === 'true'"));
    assert_eq!(h.count(".prep-task"), 3);
    assert_eq!(h.count(".prep-task-name"), 3);
    assert_eq!(h.count(".prep-task-time"), 3);
    assert_eq!(h.count(".prep-task-instructions"), 3);
    h.click(".prep-toggle");
    h.wait_for(&format!("{expanded} === 'false'"));
    assert_eq!(h.count(".prep-body"), 0);
    h.js("document.querySelector('.prep-toggle').focus()");
    h.press("Enter");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'false'"));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn prep_sessions_render_and_toggle() {
    let h = Harness::start("", 1280);
    assert_eq!(h.texts(".prep-title"), ["Monday Prep Session (~1.5 hours)"]);
    // Covers: present for Monday.
    assert_eq!(h.texts(".prep-covers"), ["Covers Monday through Wednesday"]);
    assert_eq!(h.count(".prep-body"), 0);
    // Wednesday shows its own session, which has no covers element at all.
    h.goto("/2026-10-28");
    assert_eq!(h.texts(".prep-title"), ["Wednesday Evening Prep (~45 min)"]);
    assert_eq!(h.count(".prep-covers"), 0);
    assert_eq!(
        h.text(".prep-intro"),
        "Monday covers Mon–Wed. Wednesday is a smaller session for Thu–Sun."
    );
    h.click(".prep-toggle");
    h.wait_for("document.querySelectorAll('.prep-task').length === 2");
    h.goto("/2026-10-26");

    let toggle = ".prep-toggle";
    let expanded = "document.querySelector('.prep-toggle').getAttribute('aria-expanded')";
    assert_eq!(h.js(expanded), "false");
    h.click(toggle);
    h.wait_for(&format!("{expanded} === 'true'"));
    assert_eq!(
        h.texts(".prep-task-name"),
        [
            "Start the Gravlax",
            "Air-Fryer Roasted Chickpeas",
            "Cook Brown Rice"
        ]
    );
    assert_eq!(h.texts(".prep-task-time"), ["15 min", "20 min", "25 min"]);
    assert_eq!(
        h.texts(".prep-task-instructions")[1],
        "Toss chickpeas with oil and paprika; air-fry at 200°C for 12–15 min."
    );
    assert_eq!(
        h.js("document.querySelector('.prep-toggle').getAttribute('aria-controls') === document.querySelector('.prep-body').id"),
        true
    );

    // A square surface card (ringed in ink while open), a solid yellow band and on-yellow text.
    assert_eq!(
        h.styles(
            ".prep",
            &["backgroundColor", "borderTopColor", "borderRadius"]
        ),
        [LIGHT.rgb("surface"), LIGHT.rgb("ink"), "0px".to_string()]
    );
    assert_eq!(
        h.styles(".prep-toggle", &["backgroundColor"]),
        [LIGHT.rgb("yellow")]
    );
    let title = h.styles(
        ".prep-title",
        &["fontSize", "fontWeight", "color", "fontFamily"],
    );
    assert_eq!(title[..3], ["17px", "600", &LIGHT.rgb("on-yellow")]);
    assert!(title[3].contains("Jost"));
    assert_eq!(
        h.styles(".prep-covers", &["fontSize", "color"]),
        ["14px".to_string(), LIGHT.rgb("on-yellow")]
    );
    let badge = h.styles(
        ".prep-task-time",
        &[
            "fontSize",
            "fontWeight",
            "color",
            "backgroundColor",
            "padding",
            "borderRadius",
            "fontFamily",
        ],
    );
    assert_eq!(
        badge[..6],
        [
            "11px".to_string(),
            "600".to_string(),
            LIGHT.rgb("ink"),
            LIGHT.rgb("yellow-soft"),
            "1px 6px".to_string(),
            "2px".to_string()
        ]
    );
    assert!(badge[6].contains("JetBrains Mono"));
    assert_eq!(
        h.styles(".prep-task", &["backgroundColor", "borderRadius"]),
        [LIGHT.rgb("surface-sunken"), "0px".to_string()]
    );
    assert_eq!(
        h.styles(".prep-task-name", &["fontSize", "fontWeight", "color"]),
        ["16px".to_string(), "600".to_string(), LIGHT.rgb("ink")]
    );
    assert_eq!(
        h.styles(
            ".prep-task-instructions",
            &["fontSize", "color", "lineHeight"]
        ),
        [
            "16px".to_string(),
            LIGHT.rgb("ink-muted"),
            "24px".to_string()
        ]
    );

    h.click(toggle);
    h.wait_for(&format!("{expanded} === 'false'"));
    assert_eq!(h.count(".prep-body"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn prep_card_keyboard_toggle() {
    let h = Harness::start("", 1280);
    let expanded = "document.querySelector('.prep-toggle').getAttribute('aria-expanded')";
    h.js("document.querySelector('.prep-toggle').focus()");
    h.press("Enter");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.press("Enter");
    h.wait_for(&format!("{expanded} === 'false'"));
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'true'"));
    h.press(" ");
    h.wait_for(&format!("{expanded} === 'false'"));
}

#[test]
fn app_sources_have_no_strategy_text() {
    for (name, src) in [
        ("app.jsx", include_str!("../web/app.jsx")),
        ("styles.css", include_str!("../web/styles.css")),
    ] {
        assert!(
            !src.to_lowercase().contains("strateg"),
            "{name} still mentions strategy"
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn page_has_no_strategy_remnants() {
    let h = Harness::start("", 1280);
    let check = |h: &Harness, what: &str| {
        assert_eq!(h.count("[class*=strategy]"), 0, "{what}: strategy element");
        let text = h.text(".app");
        assert!(!text.to_lowercase().contains("strategy"), "{what}: {text}");
    };
    for date in W44_DATES {
        h.goto(&format!("/{date}"));
        check(&h, date);
    }
    let page = "JSON.parse(document.getElementById('sous-page').textContent).document";
    assert_eq!(h.js(&format!("'strategyCards' in {page}")), false);
    assert_eq!(h.js(&format!("{page}.schemaVersion")), 3);
    let selectors = h.js(
        "[...document.styleSheets].flatMap(s => [...s.cssRules]).map(r => r.selectorText || '')\
         .filter(s => s.toLowerCase().includes('strategy'))",
    );
    assert_eq!(selectors, serde_json::json!([]));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_013() {
    let h = Opts::new().width(375).path("/2026-10-26").launch();
    h.capture_file("013-day-375-closed.png");
    h.open_calendar();
    h.capture_file("013-day-375-open.png");
    let h = Opts::new().width(1280).path("/2026-10-26").launch();
    h.capture_file("013-day-1280.png");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reminders_show_only_on_days_with_a_title() {
    let h = Harness::start("", 1280);
    // Monday has a body but no title: no reminder.
    assert_eq!(h.count(".reminder"), 0);

    // Wednesday: no meals, so the empty message comes first, then the reminder.
    h.goto("/2026-10-28");
    assert_eq!(h.text(".empty"), "No meals planned for this day.");
    assert_eq!(h.text(".reminder-icon"), "🧾");
    assert_eq!(h.text(".reminder-title"), "Shop day");
    assert_eq!(
        h.text(".reminder-body"),
        "Pick up the Thursday top-up list after work."
    );
    assert_eq!(
        h.js("!!(document.querySelector('.empty').compareDocumentPosition(document.querySelector('.reminder')) & Node.DOCUMENT_POSITION_FOLLOWING)"),
        true
    );
    // A sunken, square block with a dashed strong border, no gradient.
    let r = h.styles(
        ".reminder",
        &[
            "backgroundImage",
            "backgroundColor",
            "borderTopColor",
            "borderTopStyle",
            "borderRadius",
            "padding",
            "display",
        ],
    );
    assert_eq!(r[0], "none");
    assert_eq!(r[1], LIGHT.rgb("surface-sunken"));
    assert_eq!(r[2], LIGHT.rgb("line-strong"));
    assert_eq!(r[3], "dashed");
    assert_eq!(r[4], "0px");
    assert_eq!(r[5], "12px 16px");
    assert_eq!(r[6], "flex");
    assert_eq!(h.styles(".reminder-icon", &["fontSize"]), ["20px"]);
    assert_eq!(
        h.styles(".reminder-title", &["fontSize", "fontWeight", "color"]),
        ["16px".to_string(), "600".to_string(), LIGHT.rgb("ink")]
    );
    assert_eq!(
        h.styles(".reminder-body", &["fontSize", "color"]),
        ["14px".to_string(), LIGHT.rgb("ink-muted")]
    );

    // Sunday: title only, no icon or body elements.
    h.goto("/2026-11-01");
    assert_eq!(h.text(".reminder-title"), "Plan next week");
    assert_eq!(h.count(".reminder-icon"), 0);
    assert_eq!(h.count(".reminder-body"), 0);

    // Tuesday (no reminder columns), Saturday (no day row).
    for date in ["2026-10-27", "2026-10-31"] {
        h.goto(&format!("/{date}"));
        assert_eq!(h.count(".reminder"), 0, "{date}");
    }
    // Monday has meals: nothing reminder-like after them either.
    h.goto("/2026-10-26");
    assert_eq!(h.count(".reminder"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn optional_text_is_omitted_when_null() {
    let sql = content_week(
        48,
        &Content {
            subtitle: None,
            intro: None,
            reminder: Some(("Only a title", None, None)),
            session: Some(("Bare session", None, ["Task", "5 min", "Do it."])),
        },
    );
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/48");
    assert_eq!(h.text(".reminder-title"), "Only a title");
    assert_eq!(h.count(".reminder-body"), 0);
    assert_eq!(h.count(".reminder-icon"), 0);
    assert_eq!(h.count(".prep-intro"), 0);
    assert_eq!(h.count(".prep-covers"), 0);
    assert_eq!(h.text(".prep-title"), "Bare session");
}

/// SQL adding prep sessions (title, has_task, weekday) at positions 0.. to the week made by
/// `crafted_week(week, ..)`.
fn prep_sessions_sql(week: u32, sessions: &[(&str, bool, Option<u32>)]) -> String {
    let base = 1000 * week;
    let mut sql = String::new();
    for (i, (title, has_task, weekday)) in sessions.iter().enumerate() {
        let sid = id(0xe1, base + i as u32);
        sql += &format!(
            "INSERT INTO prep_sessions (id, week_id, position, title, weekday) VALUES ('{sid}', '{}', {i}, '{title}', {});\n",
            id(0xa1, base),
            weekday.map_or("NULL".to_string(), |d| d.to_string())
        );
        if *has_task {
            sql += &format!(
                "INSERT INTO prep_tasks (id, session_id, position, name, time, instructions) \
                 VALUES ('{}', '{sid}', 0, 'Task {i}', '5 min', 'Do it.');\n",
                id(0xe2, base + i as u32)
            );
        }
    }
    sql
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn prep_sessions_without_tasks_are_hidden() {
    let sql = crafted_week(52, &[])
        + &prep_sessions_sql(
            52,
            &[
                ("Session A", true, Some(1)),
                ("Session B", false, Some(1)),
                ("Session C", true, Some(1)),
            ],
        );
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/52");
    assert_eq!(h.texts(".prep-title"), ["Session A", "Session C"]);
    assert_eq!(
        h.js("document.getElementById('root').textContent.includes('Session B')"),
        false
    );

    // A day whose only sessions have no tasks shows neither the sessions nor the week's intro.
    let sql = crafted_week(53, &[])
        + &prep_sessions_sql(
            53,
            &[
                ("Taskless one", false, Some(1)),
                ("Taskless two", false, Some(1)),
            ],
        )
        + "UPDATE weeks SET prep_intro = 'An intro' WHERE iso_week = 53;";
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/53");
    assert_eq!(h.count(".prep"), 0);
    assert_eq!(h.count(".prep-intro"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn prep_intro_only_on_days_with_shown_sessions() {
    let h = Harness::start("", 1280);
    for (i, date) in W44_DATES.iter().enumerate() {
        h.goto(&format!("/{date}"));
        let shown = i == 0 || i == 2;
        assert_eq!(h.count(".prep-intro"), u64::from(shown), "{date}");
        assert_eq!(h.count(".prep") > 0, shown, "{date}");
        assert!(
            !h.text(".app").contains("No prep sessions planned"),
            "{date}"
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn sessions_without_a_weekday_or_tasks_are_never_shown_and_marks_match() {
    let sql = crafted_week(47, &[])
        + &prep_sessions_sql(
            47,
            &[
                ("No day", true, None),
                ("No tasks", false, Some(1)),
                ("Tuesday prep", true, Some(2)),
            ],
        );
    let h = Harness::start(&sql, 1280);
    for date in [
        "2026-11-16",
        "2026-11-17",
        "2026-11-18",
        "2026-11-19",
        "2026-11-20",
        "2026-11-21",
        "2026-11-22",
    ] {
        h.goto(&format!("/{date}"));
        let text = h.text(".app");
        assert!(
            !text.contains("No day") && !text.contains("No tasks"),
            "{date}"
        );
        if date == "2026-11-17" {
            assert_eq!(h.texts(".prep-title"), ["Tuesday prep"]);
        } else {
            assert_eq!(h.count(".prep"), 0, "{date}");
        }
    }
    // The November calendar marks the fixture's two days and the Tuesday.
    let marked: Vec<String> = h.cal_marked().into_iter().map(|(href, _)| href).collect();
    assert_eq!(marked, ["/2026-10-26", "/2026-10-28", "/2026-11-17"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn crafted_week_content_is_what_renders() {
    let sql = content_week(
        50,
        &Content {
            subtitle: Some("Crafted subtitle"),
            intro: Some("Crafted intro"),
            reminder: Some(("Crafted reminder", Some("Crafted body"), Some("🔔"))),
            session: Some((
                "Crafted session",
                Some("Crafted covers"),
                ["Crafted task", "9 min", "Crafted steps."],
            )),
        },
    );
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/50");
    assert_eq!(h.text(".subtitle"), "Crafted subtitle");
    assert_eq!(h.text(".reminder-title"), "Crafted reminder");
    assert_eq!(h.text(".reminder-body"), "Crafted body");
    assert_eq!(h.text(".reminder-icon"), "🔔");
    assert_eq!(h.text(".prep-intro"), "Crafted intro");
    assert_eq!(h.text(".prep-title"), "Crafted session");
    assert_eq!(h.text(".prep-covers"), "Crafted covers");
    h.click(".prep-toggle");
    h.wait_for("document.querySelector('.prep-body') !== null");
    assert_eq!(h.text(".prep-task-name"), "Crafted task");
    assert_eq!(h.text(".prep-task-time"), "9 min");
    assert_eq!(h.text(".prep-task-instructions"), "Crafted steps.");
    let body = h.text(".app");
    for sample in ["Sunday covers", "Weekly Variety", "Salmon"] {
        assert!(!body.contains(sample), "{sample}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn weekly_content_reloads_committed_changes() {
    let h = Harness::start("", 1280);
    h.exec(
        "UPDATE weeks SET prep_intro = 'Changed intro' WHERE iso_week = 44;\n\
         UPDATE prep_tasks SET name = 'Start the Gravlax today' WHERE name = 'Start the Gravlax';\n\
         UPDATE days SET reminder_title = 'Changed reminder' WHERE reminder_title = 'Shop day';",
    );
    h.goto("/2026-10-28");
    assert_eq!(h.text(".reminder-title"), "Changed reminder");
    assert_eq!(h.text(".prep-intro"), "Changed intro");
    h.goto("/2026-10-26");
    h.click(".prep-toggle");
    h.wait_for("document.querySelector('.prep-body') !== null");
    assert_eq!(h.texts(".prep-task-name")[0], "Start the Gravlax today");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn weekly_text_renders_literally() {
    let x = XSS_NAME;
    let sql = content_week(
        51,
        &Content {
            subtitle: Some(x),
            intro: Some(x),
            reminder: Some((x, Some(x), Some(x))),
            session: Some((x, Some(x), [x, x, x])),
        },
    );
    let h = Harness::start(&sql, 1280);
    h.goto("/2026/51");
    assert_eq!(h.text(".reminder-title"), x);
    assert_eq!(h.text(".reminder-body"), x);
    assert_eq!(h.text(".reminder-icon"), x);
    assert_eq!(h.text(".prep-intro"), x);
    assert_eq!(h.text(".prep-title"), x);
    assert_eq!(h.text(".prep-covers"), x);
    h.click(".prep-toggle");
    h.wait_for("document.querySelector('.prep-body') !== null");
    assert_eq!(h.text(".prep-task-name"), x);
    assert_eq!(h.text(".prep-task-time"), x);
    assert_eq!(h.text(".prep-task-instructions"), x);
    assert_eq!(h.js("typeof window.pwned"), "undefined");
    assert_eq!(h.count(".app b"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn day_links_work_by_keyboard() {
    let h = Harness::start("", 1280);
    h.js("document.querySelector(\"a[aria-label='Previous day']\").focus()");
    // The calendar is closed, so the heading's button sits between the two steps.
    h.press("Tab");
    assert_eq!(
        h.js("document.activeElement === document.querySelector('.day-toggle')"),
        true
    );
    h.press("Tab");
    assert_eq!(
        h.js("document.activeElement === document.querySelector(\"a[aria-label='Next day']\")"),
        true
    );
    h.press("Enter");
    h.wait_page("/2026-10-27");
    assert_eq!(h.heading(), "Tuesday, October 27");
}

fn assert_weekly_layout(width: u32) {
    let h = Harness::start("", width);
    let long = "x".repeat(120);
    h.exec(&format!(
        "UPDATE prep_tasks SET time = '{long}', name = '{long}', instructions = '{long}';"
    ));
    let fits = "document.documentElement.scrollWidth <= window.innerWidth";
    for date in ["2026-10-26", "2026-10-28"] {
        h.goto(&format!("/{date}"));
        assert_eq!(h.js(fits), true, "{date} closed");
        h.js("document.querySelectorAll('.prep-toggle').forEach(b => b.click())");
        h.wait_for("document.querySelectorAll('.prep-body').length === 1");
        assert_eq!(h.js(fits), true, "{date} prep expanded");
    }

    // The day row of the longest heading fits: one line, with both steps inside the column.
    h.exec(&bare_weeks(&[(2026, 40)]));
    h.goto("/2026-09-30");
    assert_eq!(h.heading(), "Wednesday, September 30");
    assert_eq!(h.js(fits), true, "longest heading");
    let row = h.js("(() => { const app = document.querySelector('.app').getBoundingClientRect(); \
              const row = [...document.querySelectorAll('.day-row > *')].map(e => e.getBoundingClientRect()); \
              const h = document.querySelector('.day-heading'); \
              return { inside: row.every(r => r.left >= app.left - 0.5 && r.right <= app.right + 0.5), \
                height: h.getBoundingClientRect().height, font: parseFloat(getComputedStyle(h).fontSize), \
                lines: document.querySelector('.day-toggle').getClientRects().length }; })()");
    assert_eq!(row["inside"], true, "{row}");
    assert_eq!(row["lines"], 1, "{row}");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn weekly_layout_at_375px() {
    assert_weekly_layout(375);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn weekly_layout_at_1280px() {
    assert_weekly_layout(1280);
}

// ---- Feature 5: no third-party requests, visual capture -----------------------------------

impl Harness {
    /// Every URL the current document requested (navigation + subresources).
    fn requested_urls(&self) -> Vec<String> {
        let v = self.js(
            "[...performance.getEntriesByType('navigation'), ...performance.getEntriesByType('resource')].map(e => e.name)",
        );
        serde_json::from_value(v).unwrap()
    }

    /// Assert the current document made only same-origin requests and embeds no foreign URL.
    fn assert_same_origin_only(&self, what: &str) {
        let base = self.base.as_str();
        for url in self.requested_urls() {
            assert!(url.starts_with(base), "{what}: third-party request {url}");
        }
        let html = self
            .js("document.documentElement.outerHTML")
            .as_str()
            .unwrap()
            .to_string();
        for (i, _) in html.match_indices("http") {
            let rest = &html[i..];
            if rest.starts_with("http://") || rest.starts_with("https://") {
                assert!(
                    rest.starts_with(base),
                    "{what}: foreign URL in HTML: {}",
                    rest.chars().take(60).collect::<String>()
                );
            }
        }
    }

    /// Click every collapsed toggle matching `selector`.
    fn expand_all(&self, selector: &str) {
        self.js(&format!(
            "document.querySelectorAll('{selector}[aria-expanded=false]').forEach(b => b.click())"
        ));
        self.wait_for(&format!(
            "[...document.querySelectorAll('{selector}')].every(b => b.getAttribute('aria-expanded') === 'true')"
        ));
    }

    /// Wait for fonts, then write a full-page PNG to `target/visual/<width>-<name>.png`.
    fn capture(&self, width: u32, name: &str) {
        self.capture_file(&format!("{width}-{name}.png"));
    }

    /// Wait for fonts, then write a full-page PNG to `target/visual/<file>`.
    fn capture_file(&self, file: &str) {
        self.capture_png(file, true);
    }

    /// Like `capture_file`, but `beyond_viewport` false writes only the viewport.
    fn capture_png(&self, file: &str, beyond_viewport: bool) {
        use headless_chrome::protocol::cdp::Page::{
            CaptureScreenshot, CaptureScreenshotFormatOption,
        };
        self.tab
            .evaluate("document.fonts.ready.then(() => true)", true)
            .unwrap();
        let data = self
            .tab
            .call_method(CaptureScreenshot {
                format: Some(CaptureScreenshotFormatOption::Png),
                quality: None,
                clip: None,
                from_surface: Some(true),
                capture_beyond_viewport: Some(beyond_viewport),
                optimize_for_speed: None,
            })
            .unwrap()
            .data;
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/visual");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(file);
        std::fs::write(&path, base64_decode(&data)).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() > 0, "{file}");
    }
}

/// Minimal base64 decoder (the crate has no base64 dev-dependency).
fn base64_decode(s: &str) -> Vec<u8> {
    let (mut out, mut acc, mut bits) = (Vec::new(), 0u32, 0u32);
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => continue,
        };
        acc = (acc << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
            acc &= (1 << bits) - 1;
        }
    }
    out
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn no_third_party_requests_on_any_page() {
    // Plan page: every day, every card expanded.
    let h = Opts::new().launch();
    for date in W44_DATES {
        h.goto(&format!("/{date}"));
        for toggle in [".meal-toggle", ".shop-toggle", ".prep-toggle"] {
            if h.count(toggle) > 0 {
                h.expand_all(toggle);
            }
        }
    }
    h.wait_for("[...document.fonts].some(f => f.status === 'loaded')");
    let urls = h.requested_urls();
    assert!(
        urls.iter()
            .any(|u| u.starts_with(&format!("{}/assets/", h.base)) && u.ends_with(".woff2")),
        "no woff2 from /assets/: {urls:?}"
    );
    h.assert_same_origin_only("/2026/44");

    // Other pages of the same server.
    for path in [
        "/2026",
        "/2026/45",
        "/2025/53",
        "/2026-11-11",
        "/2026-02-30",
    ] {
        h.goto_page(path);
        h.assert_same_origin_only(path);
    }

    // `/` with the clock inside W44.
    let h = Opts::new()
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/")
        .launch();
    h.assert_same_origin_only("/");

    // Unavailable page.
    let h = Opts::new().db(Db::ClosedPool).path("/").launch();
    assert_eq!(h.status(), 503);
    h.assert_same_origin_only("unavailable");
}

/// Full-page screenshots at `width` for human review, with the selections and texts asserted.
fn visual_capture(w: u32) {
    // Current week: today (Wednesday 2026-10-28) is shown.
    let h = Opts::new()
        .width(w)
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/")
        .launch();
    assert_eq!(h.pathname(), "/");
    assert_eq!(h.heading(), "Wednesday, October 28");
    h.capture(w, "current-week-today");

    // Archived week (clock in W49): Monday is shown. Week 49 has no weekly content.
    let h = Opts::new().width(w).sql(&crafted_week(49, &[])).launch();
    assert_eq!(h.pathname(), "/2026/44");
    assert_eq!(h.heading(), "Monday, October 26");
    h.capture(w, "archived-week-monday");

    h.click(".meal-toggle");
    h.wait_for("document.querySelector('.meal-details') !== null");
    h.capture(w, "daily-meal-expanded");
    h.click(".meal-toggle");
    h.wait_for("document.querySelector('.meal-details') === null");

    h.click(".shop-toggle");
    h.wait_for("document.querySelector('.shop-body') !== null");
    h.capture(w, "daily-shopping-expanded");

    h.goto("/2026-10-29");
    assert_eq!(h.text(".empty"), "No meals planned for this day.");
    h.capture(w, "daily-empty-day");

    h.goto("/2026-10-28");
    assert_eq!(h.count(".prep-body"), 0);
    h.capture(w, "prep-day");
    h.click(".prep-toggle");
    h.wait_for("document.querySelector('.prep-body') !== null");
    h.capture(w, "prep-expanded");

    // A week without weekly content.
    h.goto("/2026/49");
    assert_eq!(h.count(".prep"), 0);
    h.capture(w, "no-prep-day");

    // A year page with both adjacent-year links.
    h.exec(&bare_weeks(&[(2025, 52), (2027, 1)]));
    h.goto_page("/2026");
    assert_eq!(h.text(".title"), "Meal Plan: 2026");
    assert_eq!(h.texts("a.all-weeks"), ["← 2025", "This week", "2027 →"]);
    h.capture(w, "year");
    h.goto_page("/2026/50");
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    h.capture(w, "missing-week");
    h.goto_page("/2025/53");
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["Invalid week."]);
    h.capture(w, "invalid-week");

    // The calendar on the plan page: closed by default, then open from the day heading.
    let sql = bare_weeks(&[(2026, 43), (2026, 46)]);
    let h = Opts::new().width(w).sql(&sql).launch();
    h.capture(w, "calendar-closed");
    h.open_calendar();
    assert_eq!(h.cal_heading(), "October 2026");
    h.capture(w, "calendar-open");
    h.goto_page("/2026/45");
    assert_eq!(h.status(), 404);
    h.open_calendar();
    h.capture(w, "missing-week-calendar");

    let h = Opts::new().width(w).db(Db::ClosedPool).path("/").launch();
    assert_eq!(h.status(), 503);
    assert_eq!(
        h.texts(".empty"),
        ["Meal plans are temporarily unavailable."]
    );
    h.capture(w, "unavailable");

    let h = Opts::new().width(w).db(Db::Empty).path("/2026").launch();
    assert_eq!(h.texts(".empty"), ["No meal plans available yet."]);
    h.capture(w, "empty-year");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_at_375px() {
    visual_capture(375);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_at_1280px() {
    visual_capture(1280);
}

/// Save a week through the real MCP endpoint of the in-process server.
fn mcp_save_week(h: &Harness, args: serde_json::Value) {
    use rmcp::ServiceExt;
    use rmcp::model::{CallToolRequestParams, ClientCapabilities, ClientConfig, Implementation};
    use rmcp::transport::StreamableHttpClientTransport;
    use rmcp::transport::streamable_http_client::StreamableHttpClientTransportConfig;

    let serde_json::Value::Object(arguments) = args else {
        panic!("arguments must be an object")
    };
    let url = format!("{}/mcp", h.base);
    let result = h.rt.block_on(async move {
        let client = ClientConfig::new(
            ClientCapabilities::default(),
            Implementation::new("sous-browser-test", "0.1.0"),
        )
        .serve(StreamableHttpClientTransport::from_config(
            StreamableHttpClientTransportConfig::with_uri(url),
        ))
        .await
        .expect("connect");
        let result = client
            .call_tool(CallToolRequestParams::new("save_week").with_arguments(arguments))
            .await
            .expect("save_week");
        client.cancel().await.ok();
        result
    });
    assert_ne!(result.is_error, Some(true), "{result:?}");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn week_saved_through_mcp_renders_in_the_browser() {
    use serde_json::json;
    let u = |n: u32| format!("e6000000-0000-4000-8000-{n:012x}");
    let meal = |n: u32, kind: &str, name: &str, steps: [&str; 2]| {
        json!({
            "id": u(n), "type": kind, "name": name, "description": "Per person",
            "kcal": 400, "proteinG": 30, "fatG": 10, "carbsG": 40, "fiberG": 8, "forTwo": true,
            "assemblyTime": "10 min", "cookTime": null, "tip": "Taste before serving.",
            "steps": [
                {"id": u(n + 1), "text": steps[0]},
                {"id": u(n + 2), "text": steps[1]},
            ],
        })
    };
    let document = json!({
        "week": {"id": u(1), "subtitle": "Saved by an assistant", "prepIntro": "Prep on Sunday."},
        "days": [{
            "id": u(2), "weekday": 1,
            "meals": [
                meal(10, "Breakfast", "Overnight Oats", ["Stir oats and milk.", "Chill overnight."]),
                meal(20, "Dinner", "Red Lentil Soup", ["Sweat the onion.", "Simmer the lentils."]),
            ],
            "shoppingListIds": [u(30)],
            "reminder": {"title": "Soak the oats", "body": null, "icon": "🌙"},
        }],
        "shoppingLists": [{
            "id": u(30), "label": "Monday Shop", "note": null,
            "categories": [{"id": u(40), "name": "Produce", "items": [
                {"id": u(41), "text": "2 onions"}, {"id": u(42), "text": "1 lemon"},
            ]}],
        }],
        "prepSessions": [{
            "id": u(50), "title": "Sunday prep", "covers": null, "weekday": 1,
            "tasks": [{"id": u(51), "name": "Soak oats", "time": "5 min", "instructions": "Cover with milk."}],
        }],
    });

    let h = Opts::new().db(Db::Empty).mcp().path("/").launch();
    mcp_save_week(
        &h,
        json!({"isoYear": 2026, "isoWeek": 45, "expectedRevision": null, "document": document}),
    );

    h.goto("/2026/45");
    assert_eq!(h.heading(), "Monday, November 2");
    assert_eq!(h.texts(".prep-title"), ["Sunday prep"]);
    assert_eq!(
        h.texts(".meal-toggle"),
        ["Overnight Oats", "Red Lentil Soup"]
    );
    assert_eq!(h.texts(".subtitle"), ["Saved by an assistant"]);
    assert_eq!(h.texts(".reminder-title"), ["Soak the oats"]);
    assert_eq!(h.texts(".shop-label"), ["Monday Shop"]);

    h.js("(() => { document.querySelectorAll('.meal-toggle').forEach(b => b.click()); return true; })()");
    h.wait_for("document.querySelectorAll('.steps').length === 2");
    assert_eq!(
        h.texts(".steps li"),
        [
            "Stir oats and milk.",
            "Chill overnight.",
            "Sweat the onion.",
            "Simmer the lentils."
        ]
    );

    h.click(".shop-toggle");
    h.wait_for("document.querySelector('.shop-items') !== null");
    assert_eq!(h.texts(".shop-cat-name"), ["Produce"]);
    assert_eq!(h.texts(".shop-items li"), ["2 onions", "1 lemon"]);
}

// ---- Feature 13: day view ------------------------------------------------------------------

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn root_and_week_pages_show_one_day_and_date_pages_show_that_day() {
    // Clock inside W44: `/` and `/2026/44` show today; the date page shows its own day.
    let h = Opts::new()
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/")
        .launch();
    assert_eq!(h.heading(), "Wednesday, October 28");
    assert_eq!(h.count(".day-heading"), 1);
    h.goto("/2026/44");
    assert_eq!(h.heading(), "Wednesday, October 28");
    h.goto("/2026-10-27");
    assert_eq!(h.heading(), "Tuesday, October 27");
    assert_eq!(h.pathname(), "/2026-10-27");

    // Clock outside W44: `/2026/44` shows its Monday, the date page still shows its own day.
    let h = Opts::new().launch();
    assert_eq!(h.heading(), "Monday, October 26");
    h.goto("/2026-10-28");
    assert_eq!(h.heading(), "Wednesday, October 28");
    assert_eq!(h.text(".title"), "Meal Plan: Oct 26 – Nov 1");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn day_links_cross_week_month_and_year_boundaries() {
    let sql = bare_weeks(&[(2025, 52), (2026, 1), (2026, 2), (2026, 53)]);
    let h = Opts::new().sql(&sql).launch();
    let href = |label: &str| {
        h.js(&format!(
            "document.querySelector(\"a[aria-label='{label}']\").getAttribute('href')"
        ))
    };

    // Week to week, and back across the year boundary.
    h.goto("/2026-01-04");
    assert_eq!(href("Next day"), "/2026-01-05");
    h.step_day("Next day", "/2026-01-05");
    assert_eq!(h.heading(), "Monday, January 5");
    h.goto("/2025-12-29");
    assert_eq!(href("Previous day"), "/2025-12-28");
    h.step_day("Previous day", "/2025-12-28");
    assert_eq!(h.heading(), "Sunday, December 28");

    // Inside the ISO week 2026-W53, across the new year.
    h.goto("/2026-12-31");
    assert_eq!(href("Previous day"), "/2026-12-30");
    h.step_day("Next day", "/2027-01-01");
    assert_eq!(h.heading(), "Friday, January 1");
    assert_eq!(h.status(), 200);

    // Into a week without a stored plan: the missing-plan page.
    h.goto("/2026-11-01");
    h.step_day("Next day", "/2026-11-02");
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    // The missing-plan page keeps the day row, so the steps go on.
    assert_eq!(h.heading(), "Monday, November 2");
    h.step_day("Next day", "/2026-11-03");
    assert_eq!(h.heading(), "Tuesday, November 3");
    h.step_day("Previous day", "/2026-11-02");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn day_step_is_disabled_at_the_ends_of_the_calendar() {
    let sql = bare_weeks(&[(1, 1), (9999, 51)]);
    let h = Opts::new().sql(&sql).path("/0001-01-01").launch();
    assert_eq!(h.status(), 200);
    assert_eq!(h.heading(), "Monday, January 1");
    let prev = "document.querySelector(\"a[aria-label='Previous day']\")";
    assert_eq!(h.js(&format!("{prev}.tagName")), "A");
    assert_eq!(h.js(&format!("{prev}.hasAttribute('href')")), false);
    assert_eq!(
        h.js(&format!("{prev}.getAttribute('aria-disabled')")),
        "true"
    );
    assert_eq!(
        h.js("document.querySelector(\"a[aria-label='Next day']\").getAttribute('href')"),
        "/0001-01-02"
    );
    // It looks like the calendar's disabled month button.
    let look = |sel: &str| {
        h.js(&format!(
            "(() => {{ const s = getComputedStyle({sel}); return [s.color, s.cursor]; }})()"
        ))
    };
    assert_eq!(
        look(prev),
        look("document.querySelector(\"#calendar button[aria-label='Previous month']\")")
    );
    // Activating it does nothing.
    h.js(&format!("{prev}.click()"));
    h.js(&format!("{prev}.focus()"));
    h.press("Enter");
    assert_eq!(h.pathname(), "/0001-01-01");

    h.goto("/9999-12-26");
    assert_eq!(h.heading(), "Sunday, December 26");
    let next = "document.querySelector(\"a[aria-label='Next day']\")";
    assert_eq!(h.js(&format!("{next}.tagName")), "A");
    assert_eq!(h.js(&format!("{next}.hasAttribute('href')")), false);
    assert_eq!(
        h.js(&format!("{next}.getAttribute('aria-disabled')")),
        "true"
    );
    assert_eq!(
        h.js("document.querySelector(\"a[aria-label='Previous day']\").getAttribute('href')"),
        "/9999-12-25"
    );
    assert_eq!(
        look(next),
        look("document.querySelector(\"#calendar button[aria-label='Next month']\")")
    );
    h.js(&format!("{next}.click()"));
    assert_eq!(h.pathname(), "/9999-12-26");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_marks_have_names_shapes_and_colors() {
    // The clock (Wednesday Oct 28) is today; the displayed day is Monday Oct 26.
    let h = Opts::new()
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/2026-10-26")
        .launch();
    assert_eq!(
        h.cal_marked(),
        [
            (
                "/2026-10-26".to_string(),
                "Monday, October 26, 2026, shopping, prep".to_string()
            ),
            (
                "/2026-10-28".to_string(),
                "Wednesday, October 28, 2026, shopping, prep".to_string()
            ),
        ]
    );
    assert_eq!(
        h.js(
            "document.querySelector(\"#calendar a[href='/2026-10-27']\").getAttribute('aria-label')"
        ),
        "Tuesday, October 27, 2026"
    );
    assert_eq!(h.cal_current(), ["page:/2026-10-26"]);
    assert_eq!(h.cal_today_cells(), ["28"]);
    assert_eq!(h.count("#calendar .cal-marks[aria-hidden=true]"), 2);

    h.open_calendar();
    let mark = |cell: &str, kind: &str| {
        h.js(&format!(
            "(() => {{ const m = document.querySelector(\"#calendar a[href='{cell}'] .cal-mark-{kind}\"); \
              const s = getComputedStyle(m); const r = m.getBoundingClientRect(); \
              return [s.backgroundColor, s.borderRadius, s.clipPath, r.width, r.height]; }})()"
        ))
    };
    let triangle = "polygon(50% 0px, 100% 100%, 0px 100%)";
    // Shopping is a small square and prep a small triangle, both ink; on the selected date, on-blue.
    assert_eq!(
        mark("/2026-10-28", "shopping"),
        serde_json::json!([LIGHT.rgb("ink"), "0px", "none", 6, 6])
    );
    assert_eq!(
        mark("/2026-10-28", "prep"),
        serde_json::json!([LIGHT.rgb("ink"), "0px", triangle, 7, 6])
    );
    assert_eq!(
        mark("/2026-10-26", "shopping"),
        serde_json::json!([LIGHT.rgb("on-blue"), "0px", "none", 6, 6])
    );
    assert_eq!(
        mark("/2026-10-26", "prep"),
        serde_json::json!([LIGHT.rgb("on-blue"), "0px", triangle, 7, 6])
    );
    // The planned-week mark is an ink-muted circle.
    h.cal_click("Next month");
    assert_eq!(
        h.styles(
            ".cal-planned .cal-dot",
            &["backgroundColor", "borderRadius"]
        ),
        [LIGHT.rgb("ink-muted"), "50%".to_string()]
    );
    h.cal_click("Previous month");
    // The today ring is an inset ink ring on the cell, and the selected cell is the blue fill.
    let ring = h.styles("#calendar .cal-today:not(.cal-selected)", &["boxShadow"]);
    assert!(ring[0].contains(&LIGHT.rgb("ink")), "{ring:?}");
    assert!(ring[0].contains("inset"), "{ring:?}");
    assert!(ring[0].contains("1.5px"), "{ring:?}");
    assert_eq!(h.count("#calendar .cal-selected"), 1);
    // Marks do not change the row height.
    assert_eq!(
        h.js("new Set([...document.querySelectorAll('#calendar .cal-row')].map(r => r.getBoundingClientRect().height)).size"),
        1
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn calendar_marks_follow_committed_changes() {
    let h = Opts::new().launch();
    assert_eq!(h.cal_marked().len(), 2);
    h.exec(&format!(
        "UPDATE prep_sessions SET weekday = 5 WHERE title LIKE 'Monday Prep%';\n\
         DELETE FROM prep_tasks WHERE session_id IN (SELECT id FROM prep_sessions WHERE title LIKE 'Wednesday Evening%');\n\
         INSERT INTO day_shopping_lists (day_id, shopping_list_id, position) \
         SELECT d.id, '{L1_ID}', 0 FROM days d JOIN weeks w ON w.id = d.week_id \
         WHERE w.iso_year = 2026 AND w.iso_week = 44 AND d.weekday = 2;"
    ));
    h.goto("/2026-10-26");
    let label = |href: &str| {
        h.cal_marked()
            .into_iter()
            .find(|(h, _)| h == href)
            .map(|(_, l)| l)
    };
    assert_eq!(
        label("/2026-10-26").as_deref(),
        Some("Monday, October 26, 2026, shopping")
    );
    assert_eq!(
        label("/2026-10-27").as_deref(),
        Some("Tuesday, October 27, 2026, shopping")
    );
    assert_eq!(
        label("/2026-10-28").as_deref(),
        Some("Wednesday, October 28, 2026, shopping")
    );
    assert_eq!(
        label("/2026-10-30").as_deref(),
        Some("Friday, October 30, 2026, prep")
    );
    assert_eq!(h.cal_marked().len(), 4);
    // The prep session moved to Friday, and Monday no longer shows it.
    assert_eq!(h.count(".prep"), 0);
    h.goto("/2026-10-30");
    assert_eq!(h.texts(".prep-title"), ["Monday Prep Session (~1.5 hours)"]);
}

// ---- Feature 14: redesign ---------------------------------------------------------------------

/// Every colour token of the design system: name, light hex, dark hex (as written in `web/styles.css`).
const TOKENS: [(&str, &str, &str); 20] = [
    ("paper", "#f1e9d8", "#0f1220"),
    ("surface", "#fbf7ee", "#181c2c"),
    ("surface-sunken", "#e9e0cc", "#0a0c16"),
    ("line", "#dcd1ba", "#2b3044"),
    ("line-strong", "#7a705c", "#737a96"),
    ("ink", "#17171c", "#f2ede1"),
    ("ink-muted", "#55514a", "#b0b2bf"),
    ("ink-faint", "#857c69", "#7f8499"),
    ("blue", "#1d3f9e", "#86a0ff"),
    ("blue-soft", "#dde3f4", "#1c2550"),
    ("on-blue", "#fbf7ee", "#0a0c16"),
    ("red", "#b8321b", "#ff7a5c"),
    ("on-red", "#fbf7ee", "#0a0c16"),
    ("yellow", "#f2c12e", "#f5c84a"),
    ("on-yellow", "#17171c", "#0a0c16"),
    ("yellow-soft", "#f8e8b0", "#3b310f"),
    ("macro-protein", "#a8430e", "#ff9b62"),
    ("macro-fat", "#755700", "#e6c05c"),
    ("macro-carbs", "#35652a", "#9fd27f"),
    ("macro-fiber", "#683d91", "#c8a3f2"),
];

/// A theme of the design system, by its `prefers-color-scheme` name.
struct Theme {
    scheme: &'static str,
}

const LIGHT: Theme = Theme { scheme: "light" };
const DARK: Theme = Theme { scheme: "dark" };

impl Theme {
    /// The token's hex value in this theme.
    fn hex(&self, name: &str) -> &'static str {
        let (_, light, dark) = TOKENS
            .iter()
            .find(|(n, _, _)| *n == name)
            .unwrap_or_else(|| panic!("no token --{name}"));
        if self.scheme == "dark" { dark } else { light }
    }

    /// The token as a computed `rgb()` string.
    fn rgb(&self, name: &str) -> String {
        let hex = self.hex(name).trim_start_matches('#');
        let channel = |i: usize| u8::from_str_radix(&hex[i..i + 2], 16).unwrap();
        format!("rgb({}, {}, {})", channel(0), channel(2), channel(4))
    }
}

/// A fixture day (Monday) with shopping, prep, meals with badges and a tip, and a reminder. The shopping
/// labels lose their emoji: those are household data, and this day checks the interface's own text.
fn redesign_day_sql() -> String {
    "UPDATE shopping_lists SET label = trim(replace(replace(label, '🛒', ''), '🧴', ''));\n\
     UPDATE days SET reminder_title = 'Shop day', reminder_body = 'Pick up the top-up list.', reminder_icon = '🧾' \
     WHERE id = '00000002-0000-4000-8000-000000000002';"
        .to_string()
}

/// Launch on the redesign day (Monday, October 26; today is Wednesday the 28th).
fn redesign_day(width: u32) -> Harness {
    Opts::new()
        .sql(&redesign_day_sql())
        .width(width)
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/2026-10-26")
        .launch()
}

impl Harness {
    /// Fetch `url` (same origin) as text in the page.
    fn fetch_text(&self, url: &str) -> String {
        self.tab
            .evaluate(&format!("fetch('{url}').then(r => r.text())"), true)
            .unwrap()
            .value
            .unwrap()
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Press Tab until the focused element matches `selector` (from the top of the page).
    fn tab_to(&self, selector: &str) {
        self.js("document.activeElement && document.activeElement.blur()");
        for _ in 0..150 {
            self.press("Tab");
            if self.js(&format!("document.activeElement.matches('{selector}')")) == true {
                return;
            }
        }
        panic!("Tab never reached {selector}");
    }

    /// Open the calendar on a narrow page and expand the first meal, every shopping list and every prep card.
    fn expand_redesign_day(&self) {
        self.click(".meal-toggle");
        self.wait_for("document.querySelectorAll('.meal-details').length === 1");
        self.expand_all(".shop-toggle");
        self.expand_all(".prep-toggle");
    }
}

/// Remove the first brace-delimited block that starts at `marker` (its own braces included).
fn strip_block(css: &str, marker: &str) -> String {
    let start = css.find(marker).unwrap_or_else(|| panic!("no {marker}"));
    let open = start + css[start..].find('{').unwrap();
    let mut depth = 0;
    for (i, c) in css[open..].char_indices() {
        match c {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return format!("{}{}", &css[..start], &css[open + i + 1..]);
                }
            }
            _ => {}
        }
    }
    panic!("unbalanced braces after {marker}");
}

/// The custom properties declared in the first block that starts at `marker`.
fn declared_properties(css: &str, marker: &str) -> Vec<String> {
    let start = css.find(marker).unwrap_or_else(|| panic!("no {marker}"));
    let open = start + css[start..].find('{').unwrap();
    let close = open + css[open..].find('}').unwrap();
    css[open + 1..close]
        .split(';')
        .filter_map(|d| d.trim().strip_prefix("--"))
        .map(|d| d.split(':').next().unwrap().trim().to_string())
        .collect()
}

impl Harness {
    /// Choose a theme through the footer toggle (as a user would) and wait for it to apply.
    fn choose_theme(&self, value: &str) {
        self.js(&format!(
            "document.querySelector('input[name=theme][value={value}]').click()"
        ));
        self.wait_for(&format!(
            "document.querySelector('input[name=theme]:checked').value === '{value}'"
        ));
    }

    /// Choose Light or Dark and wait until `data-theme` follows.
    fn use_theme(&self, t: &Theme) {
        self.choose_theme(t.scheme);
        self.wait_for(&format!(
            "document.documentElement.getAttribute('data-theme') === '{}'",
            t.scheme
        ));
    }

    fn theme_attr(&self) -> serde_json::Value {
        self.js("document.documentElement.getAttribute('data-theme')")
    }

    fn stored_theme(&self) -> serde_json::Value {
        self.js("localStorage.getItem('sous-theme')")
    }

    /// A custom property of the root element, as computed.
    fn token(&self, name: &str) -> String {
        self.js(&format!(
            "getComputedStyle(document.documentElement).getPropertyValue('--{name}').trim()"
        ))
        .as_str()
        .unwrap()
        .to_string()
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn tokens_apply_in_light_and_dark() {
    let h = redesign_day(1280);
    h.click(".meal-toggle");
    h.wait_for("document.querySelectorAll('.meal-details').length === 1");
    h.open_calendar();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let s = t.scheme;
        assert_eq!(
            h.js("getComputedStyle(document.documentElement).colorScheme"),
            s
        );
        // Every colour token has its design-system value on the root, in this theme.
        for (name, _, _) in TOKENS {
            assert_eq!(h.token(name), t.hex(name), "{s} --{name}");
        }
        assert_eq!(h.token("focus"), t.hex("ink"), "{s} --focus");
        // The shared, non-colour tokens are identical in both themes.
        for (name, value) in [
            ("space-1", "4px"),
            ("space-2", "8px"),
            ("space-3", "12px"),
            ("space-4", "16px"),
            ("space-5", "24px"),
            ("space-6", "32px"),
            ("radius-square", "0"),
            ("radius-soft", "2px"),
            ("radius-circle", "50%"),
            ("column-width", "560px"),
        ] {
            assert_eq!(h.token(name), value, "{s} --{name}");
        }
        assert!(h.token("font-sans").starts_with("\"Jost\""), "{s}");
        assert!(
            h.token("font-mono").starts_with("\"JetBrains Mono\""),
            "{s}"
        );
        // Components read the tokens.
        assert_eq!(
            h.js("getComputedStyle(document.body).backgroundColor"),
            t.rgb("paper"),
            "{s} body"
        );
        assert_eq!(
            h.styles(".meal-toggle", &["color"]),
            [t.rgb("ink")],
            "{s} text"
        );
        assert_eq!(
            h.styles(".meal", &["borderTopColor", "borderTopWidth"]),
            [t.rgb("ink"), "1px".to_string()],
            "{s} open card"
        );
        assert_eq!(
            h.styles(".shop", &["backgroundColor"]),
            [t.rgb("surface")],
            "{s} card"
        );
        // The selected date is the blue disc with on-blue text; today is ringed in ink.
        assert_eq!(
            h.styles("#calendar .cal-selected", &["backgroundColor", "color"]),
            [t.rgb("blue"), t.rgb("on-blue")],
            "{s} selected date"
        );
        let ring = h.styles("#calendar .cal-today:not(.cal-selected)", &["boxShadow"]);
        assert!(ring[0].contains(&t.rgb("ink")), "{s} today ring {ring:?}");
        // No gradient on any card.
        assert_eq!(h.styles(".meal", &["backgroundImage"]), ["none"]);
    }
}

#[test]
fn stylesheet_holds_every_colour_in_the_token_blocks() {
    let css = std::fs::read_to_string(
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("web/styles.css"),
    )
    .unwrap();
    let light = declared_properties(&css, ":root {");
    let dark = declared_properties(&css, ":root[data-theme=\"dark\"] {");
    // Every colour token is on :root, redefined by the dark block, and agrees with the table here.
    for (name, light_hex, dark_hex) in TOKENS {
        assert!(light.iter().any(|p| p == name), "--{name} missing on :root");
        assert!(dark.iter().any(|p| p == name), "--{name} missing in dark");
        assert!(css.contains(&format!("--{name}: {light_hex};")), "{name}");
        assert!(css.contains(&format!("--{name}: {dark_hex};")), "{name}");
    }
    // The dark block holds colours only; the sizes and fonts are shared.
    for p in &dark {
        assert!(
            TOKENS.iter().any(|(n, _, _)| n == p) || p == "focus" || p == "shadow",
            "--{p} in the dark block is not a colour token"
        );
    }
    for token in [
        "space-1",
        "space-6",
        "radius-square",
        "radius-soft",
        "radius-circle",
        "column-width",
        "font-sans",
        "font-mono",
    ] {
        assert!(light.iter().any(|p| p == token), "--{token} is not a token");
    }
    // The theme follows `data-theme`, never a media query, and there is no sidebar width.
    assert!(!css.contains("prefers-color-scheme"));
    assert!(!css.contains("sidebar"));
    assert!(css.contains("color-scheme: light;") && css.contains("color-scheme: dark;"));

    // Outside the two token blocks there is no raw colour.
    let rest = strip_block(
        &strip_block(&css, ":root[data-theme=\"dark\"] {"),
        ":root {",
    );
    let bytes = rest.as_bytes();
    for (i, _) in rest.match_indices('#') {
        let run = bytes[i + 1..]
            .iter()
            .take_while(|b| b.is_ascii_alphanumeric())
            .count();
        let word = &rest[i + 1..i + 1 + run];
        assert!(
            !(matches!(run, 3 | 4 | 6 | 8) && word.bytes().all(|b| b.is_ascii_hexdigit())),
            "hex colour #{word} outside the token blocks"
        );
    }
    for func in [
        "rgb(", "rgba(", "hsl(", "hsla(", "hwb(", "lab(", "lch(", "oklab(", "oklch(", "color(",
        "gradient",
    ] {
        assert!(!rest.contains(func), "{func} outside the token blocks");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn theme_toggle_defaults_to_system_and_remembers_the_choice() {
    let h = Opts::new().launch();
    // A labelled group of three radios in the footer, System checked, nothing stored.
    assert_eq!(h.count("footer.footer .theme[role=radiogroup]"), 1);
    assert_eq!(h.text(".theme-label"), "Theme");
    assert_eq!(h.texts(".theme-option"), ["Light", "Dark", "System"]);
    assert_eq!(
        h.js("[...document.querySelectorAll('input[type=radio][name=theme]')].map(i => i.value)"),
        serde_json::json!(["light", "dark", "system"])
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('input[name=theme]')].filter(i => i.checked).map(i => i.value)"),
        serde_json::json!(["system"])
    );
    assert_eq!(h.stored_theme(), serde_json::Value::Null);
    // System resolves through the emulated device preference (light here).
    assert_eq!(h.theme_attr(), "light");

    // Dark sets data-theme and is stored; it survives a reload even though the device says light.
    h.choose_theme("dark");
    h.wait_for("document.documentElement.getAttribute('data-theme') === 'dark'");
    assert_eq!(h.stored_theme(), "dark");
    h.goto("/2026/44");
    assert_eq!(h.theme_attr(), "dark");
    assert_eq!(h.stored_theme(), "dark");
    assert_eq!(
        h.js("document.querySelector('input[name=theme]:checked').value"),
        "dark"
    );
    assert_eq!(
        h.js("getComputedStyle(document.body).backgroundColor"),
        DARK.rgb("paper")
    );

    // Light is stored and wins over a dark device.
    h.set_color_scheme("dark");
    h.choose_theme("light");
    h.wait_for("document.documentElement.getAttribute('data-theme') === 'light'");
    assert_eq!(h.stored_theme(), "light");
    h.goto("/2026/44");
    assert_eq!(h.theme_attr(), "light");

    // System removes the key and follows the device again (dark here).
    h.choose_theme("system");
    h.wait_for("document.documentElement.getAttribute('data-theme') === 'dark'");
    assert_eq!(h.stored_theme(), serde_json::Value::Null);
    h.goto("/2026/44");
    assert_eq!(h.theme_attr(), "dark");
    assert_eq!(
        h.js("document.querySelector('input[name=theme]:checked').value"),
        "system"
    );

    // The footer is last on pages of every kind, and carries the toggle.
    for path in ["/2026/44", "/2026/45", "/2026-02-30", "/2026"] {
        h.goto_page(path);
        assert_eq!(
            h.js("document.querySelector('.app').lastElementChild.className"),
            "footer",
            "{path}"
        );
        assert_eq!(h.count(".footer input[name=theme]"), 3, "{path}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn system_theme_follows_the_device_without_a_reload() {
    let h = Opts::new().launch();
    h.js("window.__marker = 1");
    for scheme in ["dark", "light", "dark"] {
        h.set_color_scheme(scheme);
        h.wait_for(&format!(
            "document.documentElement.getAttribute('data-theme') === '{scheme}'"
        ));
        assert_eq!(
            h.js("getComputedStyle(document.body).backgroundColor"),
            Theme { scheme }.rgb("paper")
        );
        // The same document: nothing reloaded.
        assert_eq!(h.js("window.__marker"), 1);
    }
    // A stored choice does not follow the device.
    h.choose_theme("light");
    h.set_color_scheme("dark");
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(h.theme_attr(), "light");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn theme_is_set_before_the_stylesheet_and_the_app_script() {
    let h = Opts::new().launch();
    let html = h.fetch_text("/2026/44");
    let theme = html
        .find("setAttribute(\"data-theme\"")
        .expect("theme script");
    let sheet = html.find("rel=\"stylesheet\"").expect("stylesheet");
    let app = html.find("/app.").expect("app script");
    assert!(
        theme < sheet,
        "the theme script comes before the stylesheet"
    );
    assert!(sheet < app);
    assert!(
        html[..theme].rfind("<script").is_some() && !html[..theme].contains("defer"),
        "the theme script is inline and not deferred"
    );
    // Before the app runs, the stored choice is already applied: the first thing a reload shows.
    h.choose_theme("dark");
    h.navigate("/2026/44");
    assert_eq!(
        h.js("document.documentElement.getAttribute('data-theme')"),
        "dark"
    );
    // An unreadable value falls back to the device preference.
    h.js("localStorage.setItem('sous-theme', 'sepia')");
    h.goto("/2026/44");
    assert_eq!(h.theme_attr(), "light");
    assert_eq!(
        h.js("document.querySelector('input[name=theme]:checked').value"),
        "system"
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn interface_has_no_emoji_and_carries_its_labels() {
    let h = redesign_day(1280);
    h.expand_redesign_day();
    h.expand_all(".meal-toggle");
    // Only the reminder's own icon (household data) is an emoji.
    assert_eq!(h.text(".reminder-icon"), "🧾");
    assert_eq!(
        h.js("(() => { const icon = document.querySelector('.reminder-icon').innerText; \
              return /\\p{Extended_Pictographic}/u.test(document.body.innerText.split(icon).join('')); })()"),
        false
    );
    // No pictographic character in the interface's own text on the other pages either.
    for path in ["/2026", "/2026/45", "/2026-02-30"] {
        h.goto_page(path);
        assert_eq!(
            h.js("/\\p{Extended_Pictographic}/u.test(document.body.innerText)"),
            false,
            "{path}"
        );
    }
    h.goto("/2026-10-26");
    h.expand_redesign_day();
    h.expand_all(".meal-toggle");
    // Badges and labels are uppercased by CSS; their text stays in sentence case.
    let inner = |sel: &str| -> Vec<String> {
        serde_json::from_value(h.js(&format!(
            "[...document.querySelectorAll('{sel}')].map(e => e.innerText)"
        )))
        .unwrap()
    };
    assert_eq!(inner(".badge-two"), ["FOR TWO", "FOR TWO"]);
    assert_eq!(h.texts(".badge-two"), ["For two", "For two"]);
    assert_eq!(
        inner(".badge-assembly"),
        ["ASSEMBLE 2 MIN", "ASSEMBLE 10 MIN", "ASSEMBLE 1 MIN"]
    );
    assert_eq!(
        h.texts(".badge-assembly"),
        ["Assemble 2 min", "Assemble 10 min", "Assemble 1 min"]
    );
    assert_eq!(inner(".badge-cook"), ["COOK 25 MIN"]);
    assert_eq!(h.texts(".badge-cook"), ["Cook 25 min"]);
    assert_eq!(inner(".tip-label"), ["TIP", "TIP", "TIP"]);
    assert_eq!(h.texts(".tip-label"), ["Tip", "Tip", "Tip"]);
    assert_eq!(h.count(".tip-label .shape.shape-circle"), 3);
    assert_eq!(h.texts(".tip > span:last-child").len(), 3);
    assert_eq!(inner(".shop .band-label"), ["SHOPPING", "SHOPPING"]);
    assert_eq!(h.texts(".shop .band-label"), ["Shopping", "Shopping"]);
    assert_eq!(h.count(".shop .band-label .shape-square"), 2);
    assert_eq!(inner(".prep .band-label"), ["PREP"]);
    assert_eq!(h.texts(".prep .band-label"), ["Prep"]);
    assert_eq!(h.count(".prep .band-label .shape-triangle"), 1);
    assert_eq!(
        inner(".meal-type"),
        ["BREAKFAST", "LUNCH", "DINNER", "SNACK"]
    );
    // The kcal figure has its unit in its own element; no icon element is left.
    assert_eq!(h.texts(".meal-kcal-unit"), ["kcal", "kcal", "kcal", "kcal"]);
    assert_eq!(h.count(".meal-icon"), 0);
    // The expand indicator is a plain plus or minus.
    assert_eq!(h.texts(".meal-indicator"), ["−", "−", "−", "−"]);
    // The band label sits above the list label and the prep title.
    assert_eq!(
        h.js("(() => { const l = document.querySelector('.shop .band-label').getBoundingClientRect(); \
              const t = document.querySelector('.shop-label').getBoundingClientRect(); return l.bottom <= t.top + 0.5; })()"),
        true
    );
    assert_eq!(
        h.js("(() => { const l = document.querySelector('.prep .band-label').getBoundingClientRect(); \
              const t = document.querySelector('.prep-title').getBoundingClientRect(); return l.bottom <= t.top + 0.5; })()"),
        true
    );
    // The year page's week links carry a decorative arrow.
    h.goto_page("/2026");
    assert_eq!(h.count(".week-link .week-link-arrow[aria-hidden=true]"), 1);
    assert_eq!(h.text(".week-link-arrow"), "›");
}

/// JS defining the WCAG contrast ratios of the design system's pairs on the current page.
const CONTRAST_JS: &str = r#"(() => {
  const parse = c => c.match(/[\d.]+/g).map(Number);
  const lin = v => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); };
  const lum = c => 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]);
  const ratio = (a, b) => { const [hi, lo] = [lum(a), lum(b)].sort((x, y) => y - x); return (hi + 0.05) / (lo + 0.05); };
  const bgOf = el => {
    for (let e = el; e; e = e.parentElement) {
      const p = parse(getComputedStyle(e).backgroundColor);
      if (p.length < 4 || p[3] > 0) return p;
    }
    return [255, 255, 255];
  };
  const q = sel => document.querySelector(sel);
  const text = sel => ratio(parse(getComputedStyle(q(sel)).color), bgOf(q(sel)));
  const bg = (sel, ground) => ratio(parse(getComputedStyle(q(sel)).backgroundColor), ground);
  const ring = sel => ratio(parse(getComputedStyle(q(sel)).boxShadow), bgOf(q(sel).parentElement));
  const cal = bgOf(q('#calendar'));
  const blue = bgOf(q('#calendar .cal-selected'));
  return {
    body: text('.meal-toggle'),
    bodyOnPaper: text('.day-heading'),
    mealType: text('.meal-type'),
    mealKcalUnit: text('.meal-kcal-unit'),
    subtitle: text('.subtitle'),
    tip: text('.tip-label'),
    shopTitle: text('.shop-label'),
    shopLabel: text('.shop .band-label'),
    shopNote: text('.shop-note'),
    prepTitle: text('.prep-title'),
    prepLabel: text('.prep .band-label'),
    prepCovers: text('.prep-covers'),
    badgeTwo: text('.badge-two'),
    summaryLabel: text('.summary-label'),
    reminderBody: text('.reminder-body'),
    footer: text('.theme-label'),
    selectedDate: text('#calendar .cal-selected'),
    weekNumber: Math.min(...[...document.querySelectorAll('#calendar .cal-row .cal-wk')]
      .map(e => ratio(parse(getComputedStyle(e).color), bgOf(e)))),
    todayRing: ring('#calendar .cal-today:not(.cal-selected)'),
    stepBorder: ratio(parse(getComputedStyle(q('a.day-step[href]')).borderTopColor), bgOf(q('.day-row'))),
    shopMark: bg('#calendar a[href="/2026-10-28"] .cal-mark-shopping', cal),
    prepMark: bg('#calendar a[href="/2026-10-28"] .cal-mark-prep', cal),
    shopMarkSelected: bg('#calendar .cal-selected .cal-mark-shopping', blue),
    prepMarkSelected: bg('#calendar .cal-selected .cal-mark-prep', blue),
  };
})()"#;

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn text_and_marks_meet_contrast_in_both_themes() {
    let h = redesign_day(1280);
    h.open_calendar();
    h.expand_redesign_day();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let scheme = t.scheme;
        let r = h.js(CONTRAST_JS);
        let ratio = |name: &str| {
            r[name]
                .as_f64()
                .unwrap_or_else(|| panic!("{name} missing: {r}"))
        };
        for name in [
            "body",
            "bodyOnPaper",
            "mealType",
            "mealKcalUnit",
            "subtitle",
            "tip",
            "shopTitle",
            "shopLabel",
            "shopNote",
            "prepTitle",
            "prepLabel",
            "prepCovers",
            "badgeTwo",
            "summaryLabel",
            "reminderBody",
            "footer",
            "selectedDate",
            "weekNumber",
        ] {
            assert!(ratio(name) >= 4.5, "{scheme}: {name} {}", ratio(name));
        }
        for name in [
            "todayRing",
            "stepBorder",
            "shopMark",
            "prepMark",
            "shopMarkSelected",
            "prepMarkSelected",
        ] {
            assert!(ratio(name) >= 3.0, "{scheme}: {name} {}", ratio(name));
        }
    }
}

/// The focused element's outline as [style, width, colour]; its offset must be 2px.
fn focus_outline(h: &Harness, what: &str) -> Vec<String> {
    let mut o: Vec<String> = serde_json::from_value(h.js(
        "(() => { const s = getComputedStyle(document.activeElement); \
          return [s.outlineStyle, s.outlineWidth, s.outlineColor, s.outlineOffset]; })()",
    ))
    .unwrap_or_else(|_| panic!("{what}"));
    assert_eq!(o[3], "2px", "{what} outline offset");
    o.truncate(3);
    o
}

/// No ancestor of the focused element clips (its overflow is `visible`), so an outside outline shows whole.
fn assert_no_clipping_ancestor(h: &Harness) {
    let clipped = h.js("(() => { const out = []; \
        for (let e = document.activeElement.parentElement; e; e = e.parentElement) { \
          const s = getComputedStyle(e); \
          if (s.overflowX !== 'visible' || s.overflowY !== 'visible') out.push(e.className || e.tagName); } \
        return out; })()");
    assert_eq!(clipped, serde_json::json!([]), "clipping ancestors");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn summary_figures_stay_inside_their_columns_at_every_width() {
    for width in [320, 375, 421, 480, 768, 900, 1280] {
        let h = redesign_day(width);
        let r = h.js("(() => { const items = [...document.querySelectorAll('.summary-item')]; \
            const boxes = items.map(i => i.getBoundingClientRect()); \
            const bad = []; \
            items.forEach((item, k) => { \
              const v = item.querySelector('.summary-value'); \
              if (v.scrollWidth > v.clientWidth) bad.push(`scroll ${k}`); \
              const range = document.createRange(); range.selectNodeContents(v); \
              const c = range.getBoundingClientRect(); const b = boxes[k]; \
              if (c.left < b.left - 0.5 || c.right > b.right + 0.5 || c.top < b.top - 2 || c.bottom > b.bottom + 0.5) bad.push(`outside ${k}`); \
              if (k > 0 && boxes[k - 1].right > b.left + 0.5) bad.push(`overlap ${k}`); }); \
            return bad; })()");
        assert_eq!(r, serde_json::json!([]), "width {width}");
        assert_eq!(h.count(".summary-value"), 5);
    }
}

/// The open calendar's layout problems on the current page: overflow of the column or viewport, cells outside
/// the calendar, and day cells that are not circles.
const CALENDAR_FIT_JS: &str = r#"(() => {
  const bad = [];
  const cal = document.querySelector('#calendar').getBoundingClientRect();
  const app = document.querySelector('.app');
  const a = app.getBoundingClientRect(), s = getComputedStyle(app);
  const left = a.left + parseFloat(s.borderLeftWidth) + parseFloat(s.paddingLeft);
  const right = a.right - parseFloat(s.borderRightWidth) - parseFloat(s.paddingRight);
  if (cal.left < left - 0.5 || cal.right > right + 0.5) bad.push(`calendar ${cal.left}..${cal.right} not in ${left}..${right}`);
  if (document.documentElement.scrollWidth > window.innerWidth) bad.push(`scrollWidth ${document.documentElement.scrollWidth} > ${window.innerWidth}`);
  const cells = [...document.querySelectorAll('#calendar .cal-row a, #calendar .cal-row span.cal-cell')];
  if (cells.length < 28) bad.push(`only ${cells.length} cells`);
  cells.forEach(c => {
    const b = c.getBoundingClientRect();
    if (b.left < cal.left - 0.5 || b.right > cal.right + 0.5) bad.push(`cell ${c.textContent} outside calendar`);
    if (Math.abs(b.width - b.height) > 0.5) bad.push(`cell ${c.textContent} ${b.width}x${b.height}`);
  });
  return bad;
})()"#;

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn open_calendar_fits_the_column_at_phone_widths() {
    for width in [320, 375] {
        let h = redesign_day(width);
        h.open_calendar();
        assert_eq!(
            h.js(CALENDAR_FIT_JS),
            serde_json::json!([]),
            "day page {width}"
        );
        // The marks stay inside their cells.
        assert_eq!(
            h.js("[...document.querySelectorAll('#calendar .cal-marks')].filter(m => { \
                  const c = m.parentElement.getBoundingClientRect(), b = m.getBoundingClientRect(); \
                  return b.left < c.left - 0.5 || b.right > c.right + 0.5 || b.bottom > c.bottom + 0.5; }).length"),
            0,
            "marks {width}"
        );
    }
    let h = Opts::new().width(320).path("/2026-02-30").launch();
    assert_eq!(h.status(), 404);
    assert!(h.calendar_shown());
    assert_eq!(
        h.js(CALENDAR_FIT_JS),
        serde_json::json!([]),
        "invalid date 320"
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn selected_today_keeps_an_on_blue_ring() {
    let h = Opts::new().path("/").launch();
    h.open_calendar();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let cell = "#calendar .cal-selected.cal-today";
        assert_eq!(h.count(cell), 1, "{}", t.scheme);
        let shadow = |h: &Harness| h.styles(cell, &["boxShadow"])[0].clone();
        let resting = shadow(&h);
        assert_ne!(resting, "none", "{} resting", t.scheme);
        assert!(
            resting.contains(&t.rgb("on-blue")),
            "{} {resting}",
            t.scheme
        );
        assert_eq!(h.styles(cell, &["backgroundColor"]), [t.rgb("blue")]);
        h.tab.find_element(cell).unwrap().move_mouse_over().unwrap();
        assert_eq!(shadow(&h), resting, "{} hovered", t.scheme);
        let ratio = h.js(&format!(
            "(() => {{ const p = c => c.match(/[\\d.]+/g).map(Number); \
              const lin = v => {{ v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }}; \
              const lum = c => 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]); \
              const [hi, lo] = [lum(p('{}')), lum(p('{}'))].sort((x, y) => y - x); return (hi + 0.05) / (lo + 0.05); }})()",
            t.rgb("on-blue"),
            t.rgb("blue")
        ));
        assert!(ratio.as_f64().unwrap() >= 3.0, "{} {ratio}", t.scheme);
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keyboard_focus_shows_a_two_pixel_focus_outline() {
    let h = redesign_day(1280);
    h.open_calendar();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let ink = t.rgb("ink");
        // A link, a button and a radio, each with a 2px solid ink outline offset by 2px.
        for selector in [
            "#calendar a.cal-cell",
            "a.day-step[href]",
            ".day-toggle",
            ".shop-toggle",
            ".prep-toggle",
            "#calendar button",
        ] {
            h.tab_to(selector);
            let what = format!("{} {selector}", t.scheme);
            assert_eq!(
                focus_outline(&h, &what)[..],
                ["solid", "2px", &ink],
                "{what}"
            );
            assert_no_clipping_ancestor(&h);
        }
        // The meal toggle draws its ring on its ::after, which covers the whole row; its own outline is off.
        h.tab_to(".meal-toggle");
        let what = format!("{} meal toggle", t.scheme);
        assert_eq!(
            h.js(
                "(() => { const own = getComputedStyle(document.activeElement); \
                  const s = getComputedStyle(document.activeElement, '::after'); \
                  return [own.outlineStyle, s.outlineStyle, s.outlineWidth, s.outlineColor, s.outlineOffset]; })()"
            ),
            serde_json::json!(["none", "solid", "2px", ink, "2px"]),
            "{what}"
        );
        assert_no_clipping_ancestor(&h);
        // The closed toggle clips its own text, but not the ring: it is unpositioned, so the ::after's
        // containing block is the row, whose box the ring outlines.
        assert_eq!(
            h.js("(() => { const t = document.activeElement; \
                  return [t.closest('.meal').classList.contains('is-open'), getComputedStyle(t).position, \
                          getComputedStyle(t).overflow, getComputedStyle(t.parentElement).position]; })()"),
            serde_json::json!([false, "static", "hidden", "relative"]),
            "{what} closed row"
        );
        // The radio: its own outline and the label text beside it, which is what shows.
        h.tab_to("input[name=theme]");
        let what = format!("{} radio", t.scheme);
        assert_eq!(
            focus_outline(&h, &what)[..],
            ["solid", "2px", &ink],
            "{what}"
        );
        assert_eq!(
            h.js(
                "(() => { const s = getComputedStyle(document.activeElement.nextElementSibling); \
                  return [s.outlineStyle, s.outlineWidth, s.outlineColor, s.outlineOffset]; })()"
            ),
            serde_json::json!(["solid", "2px", ink, "2px"]),
            "{what} label"
        );
        assert_no_clipping_ancestor(&h);
    }
    // A card toggle expands with Enter and collapses again.
    h.tab_to(".prep-toggle");
    h.press("Enter");
    h.wait_for("document.querySelectorAll('.prep-body').length === 1");
    h.press("Enter");
    h.wait_for("document.querySelectorAll('.prep-body').length === 0");

    // Header links on the year page.
    let h = Opts::new().path("/2026").launch();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        for selector in ["a.all-weeks", "a.week-link"] {
            h.tab_to(selector);
            let what = format!("{} {selector}", t.scheme);
            assert_eq!(
                focus_outline(&h, &what)[..],
                ["solid", "2px", &t.rgb("ink")],
                "{what}"
            );
            assert_no_clipping_ancestor(&h);
        }
    }
    // The day toggle at a narrow width, and the meal toggle by pointer.
    let h = redesign_day(375);
    h.tab_to(".day-toggle");
    assert_eq!(
        h.js("(() => { const s = getComputedStyle(document.activeElement); return [s.outlineStyle, s.outlineWidth, s.outlineColor]; })()"),
        serde_json::json!(["solid", "2px", LIGHT.rgb("ink")])
    );
    h.tab_to(".meal-toggle");
    h.press("Enter");
    h.wait_for("document.querySelectorAll('.meal-details').length === 1");
    h.click(".meal-toggle");
    h.wait_for("document.querySelectorAll('.meal-details').length === 0");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_014() {
    let sql = bare_weeks(&[(2026, 43), (2026, 46)]);
    // Capture the page as loaded (light), then again after the toggle switches to dark.
    let both = |h: &Harness, page: &str, width: u32| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("014-{page}-{width}-{}.png", t.scheme));
        }
        h.use_theme(&LIGHT);
    };

    // The day with shopping, prep, an expanded meal and a reminder: calendar closed, then open.
    for width in [375, 1280] {
        let h = redesign_day(width);
        h.expand_redesign_day();
        assert!(!h.calendar_shown());
        both(&h, "day", width);
        h.open_calendar();
        both(&h, "day-calendar", width);
    }

    // The year page, the missing-plan page and an invalid date at phone width.
    let h = Opts::new().width(375).sql(&sql).path("/2026").launch();
    assert_eq!(h.count(".week-link"), 3);
    both(&h, "year", 375);
    let h = Opts::new().width(375).sql(&sql).path("/2026/45").launch();
    assert_eq!(h.status(), 404);
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    both(&h, "missing-plan", 375);
    h.open_calendar();
    both(&h, "missing-plan-calendar", 375);
    let h = Opts::new().width(375).path("/2026-02-30").launch();
    assert_eq!(h.status(), 404);
    both(&h, "invalid-date", 375);
}

// ---- Feature 16: today link ----

/// The Today link's `href` on the current page, or `None` when the page has no `.today-link`.
fn today_href(h: &Harness) -> Option<String> {
    let v = h.js("(() => { const a = document.querySelector('.today-link'); return a && a.getAttribute('href'); })()");
    v.as_str().map(str::to_string)
}

/// Whether the header has a `.header-meta` row.
fn has_header_meta(h: &Harness) -> bool {
    h.count(".header .header-meta") == 1
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn today_link_shows_on_other_days_weeks_and_missing_pages() {
    // The harness's today is Wednesday, December 2 (W49, no plan).
    let h = Opts::new().path("/2026-10-28").launch();
    for path in ["/2026-10-28", "/2026/44", "/2026/53", "/2026-11-11"] {
        h.goto_page(path);
        assert_eq!(h.count("a.today-link"), 1, "{path}");
        assert_eq!(
            h.js("(() => { const a = document.querySelector('a.today-link'); \
                  return [a.className, a.textContent, a.children.length, a.hasAttribute('aria-label'), \
                          a.getAttribute('href'), a === document.querySelector('.header-meta').lastElementChild]; })()"),
            serde_json::json!(["all-weeks today-link", "Today", 0, false, "/2026-12-02", true]),
            "{path}"
        );
    }
    // Following it opens today's missing-plan page with the calendar closed.
    h.click("a.today-link");
    h.wait_page("/2026-12-02");
    assert_eq!(h.heading(), "Wednesday, December 2");
    assert_eq!(h.texts(".empty"), ["No meal plan for this week yet."]);
    assert!(!h.calendar_shown());
    assert_eq!(h.count(".today-link"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn today_link_leads_to_todays_date_in_a_planned_week() {
    let h = Opts::new()
        .sql(&bare_weeks(&[(2026, 43)]))
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/2026-10-26")
        .launch();
    for path in ["/2026-10-26", "/2026/43"] {
        h.goto_page(path);
        assert_eq!(today_href(&h).as_deref(), Some("/2026-10-28"), "{path}");
        h.click("a.today-link");
        h.wait_page("/2026-10-28");
        assert_eq!(h.status(), 200, "{path}");
        assert_eq!(h.heading(), "Wednesday, October 28");
        assert!(!h.calendar_shown());
        assert_eq!(h.count(".today-link"), 0);
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn today_link_uses_the_server_today_not_the_browser_clock() {
    // 2026-11-01T22:30Z is Sunday, November 1 in Berlin.
    let h = Opts::new()
        .clock(clock_at(2026, 11, 1, 22, 30, 0))
        .path("/2026-10-28")
        .launch();
    for tz in ["Pacific/Kiritimati", "Pacific/Pago_Pago"] {
        h.set_browser_timezone(tz);
        h.goto("/2026-10-28");
        assert_eq!(today_href(&h).as_deref(), Some("/2026-11-01"), "{tz}");
        for path in ["/", "/2026-11-01"] {
            h.goto(path);
            assert_eq!(today_href(&h), None, "{tz} {path}");
        }
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn no_today_link_when_the_displayed_date_is_today() {
    // Missing-plan pages for today: no link and no header row at all (no subtitle).
    let h = Opts::new().path("/").launch();
    for path in ["/", "/2026/49", "/2026-12-02"] {
        h.goto_page(path);
        assert_eq!(today_href(&h), None, "{path}");
        assert!(!has_header_meta(&h), "{path}");
    }
    // A planned today: the row holds only the subtitle.
    let h = Opts::new()
        .clock(clock_at(2026, 10, 28, 11, 0, 0))
        .path("/")
        .launch();
    for path in ["/", "/2026/44", "/2026-10-28"] {
        h.goto_page(path);
        assert_eq!(today_href(&h), None, "{path}");
        assert_eq!(
            h.js("[...document.querySelector('.header-meta').children].map(e => e.tagName + '.' + e.className)"),
            serde_json::json!(["P.subtitle"]),
            "{path}"
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn other_pages_have_no_today_link() {
    let h = Opts::new().path("/2026").launch();
    assert_eq!(h.status(), 200);
    assert_eq!(h.count(".today-link"), 0);
    assert_eq!(h.texts("a.all-weeks"), ["This week"]);
    for (path, status) in [("/2026/54", 404), ("/2026-02-30", 404), ("/2031", 404)] {
        h.goto_page(path);
        assert_eq!(h.status(), status, "{path}");
        assert_eq!(h.count(".today-link"), 0, "{path}");
    }
    let h = Opts::new().db(Db::NoTables).path("/").launch();
    assert_eq!(h.status(), 503);
    assert_eq!(h.count(".today-link"), 0);
}

/// Distance in px between the link's right edge and the header's.
fn link_right_gap(h: &Harness) -> f64 {
    (h.rect(".today-link")[1] - h.rect(".header")[1]).abs()
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn today_link_sits_at_the_right_end_of_the_row() {
    for width in [1280, 375] {
        let h = Opts::new().width(width).path("/2026/44").launch();
        // With a subtitle.
        assert!(h.count(".header-meta > .subtitle") == 1);
        assert!(link_right_gap(&h) < 1.0, "{width} subtitle");
        // Without one: the row holds only the link, far from the left edge.
        h.goto_page("/2026/53");
        assert_eq!(h.count(".header-meta > *"), 1);
        assert!(link_right_gap(&h) < 1.0, "{width} no subtitle");
        assert!(
            h.rect(".today-link")[0] > h.rect(".header")[0] + 100.0,
            "{width} left"
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn a_long_subtitle_wraps_beside_the_today_link_at_320px() {
    let long = "A long week of batch cooking with several make-ahead dishes, freezer staples and snacks for school and work, planned around a busy schedule with guests on the weekend and leftovers on Monday evening.";
    let sql =
        format!("UPDATE weeks SET subtitle = '{long}' WHERE iso_year = 2026 AND iso_week = 44;");
    let h = Opts::new().width(320).sql(&sql).path("/2026/44").launch();
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
    let sub = h.rect(".subtitle");
    let link = h.rect(".today-link");
    assert!(sub[3] - sub[2] > 40.0, "subtitle wraps: {sub:?}");
    assert!(sub[1] <= link[0], "subtitle ends before the link");
    assert!(
        (link[2] - sub[2]).abs() < 20.0,
        "link on the subtitle's first line"
    );
    assert!(link_right_gap(&h) < 1.0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn today_link_matches_header_links_in_both_themes() {
    let year = Opts::new().path("/2026").launch();
    let h = Opts::new().path("/2026/44").launch();
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        year.use_theme(&t);
        // Move the pointer off the link (the previous round left it there).
        h.tab
            .find_element(".title")
            .unwrap()
            .move_mouse_over()
            .unwrap();
        let props = ["color", "fontSize", "textDecorationColor"];
        assert_eq!(
            h.styles(".today-link", &props),
            [t.rgb("ink-muted"), "14px".into(), t.rgb("line-strong")],
            "{}",
            t.scheme
        );
        assert_eq!(
            h.styles(".today-link", &["color", "fontSize"]),
            year.styles("a.all-weeks", &["color", "fontSize"]),
            "{} like the year page",
            t.scheme
        );
        // Contrast of the text on its background.
        let ratio = h.js(
            "(() => { const parse = c => c.match(/[\\d.]+/g).map(Number); \
              const lin = v => { v /= 255; return v <= 0.03928 ? v / 12.92 : Math.pow((v + 0.055) / 1.055, 2.4); }; \
              const lum = c => 0.2126 * lin(c[0]) + 0.7152 * lin(c[1]) + 0.0722 * lin(c[2]); \
              const el = document.querySelector('.today-link'); \
              let bg = [255, 255, 255]; \
              for (let e = el; e; e = e.parentElement) { const p = parse(getComputedStyle(e).backgroundColor); \
                if (p.length < 4 || p[3] > 0) { bg = p; break; } } \
              const [hi, lo] = [lum(parse(getComputedStyle(el).color)), lum(bg)].sort((x, y) => y - x); \
              return (hi + 0.05) / (lo + 0.05); })()",
        );
        assert!(ratio.as_f64().unwrap() >= 4.5, "{} {ratio}", t.scheme);
        // Hover turns it ink.
        h.tab
            .find_element(".today-link")
            .unwrap()
            .move_mouse_over()
            .unwrap();
        assert_eq!(
            h.styles(".today-link", &["color"]),
            [t.rgb("ink")],
            "{} hover",
            t.scheme
        );
        // Keyboard focus shows the shared outline.
        h.tab_to(".today-link");
        let what = format!("{} today link", t.scheme);
        assert_eq!(
            focus_outline(&h, &what)[..],
            ["solid", "2px", &t.rgb("ink")],
            "{what}"
        );
        assert_no_clipping_ancestor(&h);
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_016() {
    let both = |h: &Harness, page: &str, width: u32| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("016-{page}-{width}-{}.png", t.scheme));
        }
        h.use_theme(&LIGHT);
    };
    for width in [375, 1280] {
        // A day other than today.
        let h = redesign_day(width);
        assert_eq!(today_href(&h).as_deref(), Some("/2026-10-28"));
        both(&h, "other-day", width);
        // Today.
        let h = Opts::new()
            .width(width)
            .clock(clock_at(2026, 10, 28, 11, 0, 0))
            .path("/2026-10-28")
            .launch();
        assert_eq!(today_href(&h), None);
        both(&h, "today", width);
    }
    // A missing-plan page for another week: the link without a subtitle.
    let h = Opts::new().width(375).path("/2026/53").launch();
    assert_eq!(h.status(), 404);
    assert_eq!(today_href(&h).as_deref(), Some("/2026-12-02"));
    both(&h, "missing-plan", 375);
}

// ---- Features 17 and 18: household profile, read-first ----

const SECTION_KEYS: [&str; 5] = ["household", "food", "kitchen", "planning", "other"];
const SECTION_TITLES: [&str; 5] = [
    "People",
    "Food preferences",
    "Kitchen",
    "Planning habits",
    "Other context",
];
const SECTION_HINTS: [&str; 5] = [
    "Who eats, portions and dietary restrictions.",
    "Likes, dislikes and cuisines.",
    "Equipment, storage and limitations.",
    "Cooking time, shopping, budget, leftovers and batch prep.",
    "Anything else worth knowing.",
];
const PROFILE_XSS: &str = "</script><img src=x onerror=alert(1)>\nsecond line";

fn section_key(key: &str) -> sous::model::SectionKey {
    sous::model::SectionKey::parse(key).unwrap()
}

/// An empty database with the writer on, opened on the profile page.
fn profile_page(width: u32) -> Harness {
    Opts::new()
        .db(Db::Empty)
        .mcp()
        .width(width)
        .path("/profile")
        .launch()
}

impl Harness {
    /// The stored text of a section, read through a separate connection.
    fn profile_text(&self, key: &str) -> String {
        self.rt.block_on(async {
            let pool = db::open_read_pool(&self.db_path).await.unwrap();
            let profile = sous::profile::load_profile(&pool).await.unwrap();
            pool.close().await;
            profile
                .sections
                .into_iter()
                .find(|s| s.key.as_str() == key)
                .unwrap()
                .text
        })
    }

    /// Another writer replaces a section's text (with the right revision) through `profile::update_section`.
    fn profile_write(&self, key: &str, text: &str) {
        self.rt.block_on(async {
            let read = db::open_read_pool(&self.db_path).await.unwrap();
            let write = db::open_write_pool(&self.db_path).await.unwrap();
            let profile = sous::profile::load_profile(&read).await.unwrap();
            let current = profile
                .sections
                .into_iter()
                .find(|s| s.key.as_str() == key)
                .unwrap();
            sous::profile::update_section(&write, section_key(key), text, &current.revision)
                .await
                .unwrap_or_else(|_| panic!("update_section {key}"));
            read.close().await;
            write.close().await;
        });
    }

    /// Set a section's textarea as a user's edit would (React sees an input event).
    fn fill(&self, key: &str, text: &str) {
        self.js(&format!(
            "(() => {{ const t = document.getElementById('profile-{key}'); \
             const set = Object.getOwnPropertyDescriptor(HTMLTextAreaElement.prototype, 'value').set; \
             set.call(t, {}); t.dispatchEvent(new Event('input', {{ bubbles: true }})); }})()",
            serde_json::to_string(text).unwrap()
        ));
        self.wait_for(&format!(
            "document.getElementById('profile-{key}').value === {}",
            serde_json::to_string(text).unwrap()
        ));
    }

    fn draft(&self, key: &str) -> String {
        self.js(&format!("document.getElementById('profile-{key}').value"))
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The selector of a section.
    fn section(key: &str) -> String {
        format!("section.field[data-key=\"{key}\"]")
    }

    fn edit_selector(key: &str) -> String {
        format!("{} .field-row > button.button", Self::section(key))
    }

    fn save_selector(key: &str) -> String {
        format!(
            "{} .field-actions > button:nth-child(1)",
            Self::section(key)
        )
    }

    fn cancel_selector(key: &str) -> String {
        format!(
            "{} .field-actions > button:nth-child(2)",
            Self::section(key)
        )
    }

    /// Click Edit on a section and wait for its field.
    fn open(&self, key: &str) {
        self.click(&Self::edit_selector(key));
        self.wait_for(&format!(
            "document.getElementById('profile-{key}') !== null"
        ));
    }

    fn is_open(&self, key: &str) -> bool {
        self.js(&format!(
            "document.getElementById('profile-{key}') !== null"
        ))
        .as_bool()
        .unwrap()
    }

    /// The saved text a section shows in read mode, or `None` while it shows its hint or its field.
    fn shown_text(&self, key: &str) -> Option<String> {
        self.js(&format!(
            "(() => {{ const n = document.querySelector('{} .field-text'); return n ? n.textContent : null; }})()",
            Self::section(key)
        ))
        .as_str()
        .map(str::to_string)
    }

    fn selector_disabled(&self, selector: &str) -> bool {
        self.js(&format!("document.querySelector('{selector}').disabled"))
            .as_bool()
            .unwrap()
    }

    fn save_disabled(&self, key: &str) -> bool {
        self.selector_disabled(&Self::save_selector(key))
    }

    fn cancel_disabled(&self, key: &str) -> bool {
        self.selector_disabled(&Self::cancel_selector(key))
    }

    /// The text of a section's live region.
    fn status_text(&self, key: &str) -> String {
        self.js(&format!(
            "document.querySelector('{} [role=status]').textContent",
            Self::section(key)
        ))
        .as_str()
        .unwrap()
        .to_string()
    }

    /// The texts of every button in a section.
    fn section_buttons(&self, key: &str) -> Vec<String> {
        self.texts(&format!("{} button", Self::section(key)))
    }

    /// The selector of the conflict notice's "Keep mine" or "Use saved" button.
    fn notice_button(key: &str, label: &str) -> String {
        format!(
            "{} .notice-actions button:nth-child({})",
            Self::section(key),
            if label == "Keep mine" { 1 } else { 2 }
        )
    }

    /// The conflict notice's saved text, or `None` while no notice is open.
    fn notice_text(&self, key: &str) -> Option<String> {
        self.js(&format!(
            "(() => {{ const n = document.querySelector('{} .notice-text'); \
             return n ? n.textContent : null; }})()",
            Self::section(key)
        ))
        .as_str()
        .map(str::to_string)
    }

    fn wait_notice(&self, key: &str, text: &str) {
        self.wait_for(&format!(
            "(() => {{ const n = document.querySelector('{} .notice-text'); \
             return n !== null && n.textContent === {}; }})()",
            Self::section(key),
            serde_json::to_string(text).unwrap()
        ));
    }

    fn wait_status(&self, key: &str, text: &str) {
        self.wait_for(&format!(
            "document.querySelector('{} [role=status]').textContent === {}",
            Self::section(key),
            serde_json::to_string(text).unwrap()
        ));
    }

    /// Wait until a section's field is closed and its Edit button has focus.
    fn wait_closed_on_edit(&self, key: &str) {
        self.wait_for(&format!(
            "document.getElementById('profile-{key}') === null \
             && document.activeElement === document.querySelector('{}')",
            Self::edit_selector(key)
        ));
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_page_has_five_labelled_sections_in_order() {
    let h = profile_page(1280);
    assert_eq!(h.status(), 200);
    assert_eq!(h.js("document.title"), "Household — Meal Plan");
    assert_eq!(h.text(".title"), "Household");
    assert_eq!(h.count(".header-meta"), 0);
    assert_eq!(h.texts(".header > a.back-link"), ["Back to today"]);
    assert_eq!(h.count("a.all-weeks"), 0);
    assert_eq!(h.texts("h2.field-title"), SECTION_TITLES);
    assert_eq!(h.count("textarea"), 0);
    // Five section regions, and the footer's member selector region.
    assert_eq!(h.count(".field-status[role=status]"), 5);
    assert_eq!(h.count("[role=status]"), 6);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_sections_load_in_read_mode() {
    let h = profile_page(1280);
    assert_eq!(h.count("textarea"), 0);
    assert_eq!(h.texts("h2.field-title"), SECTION_TITLES);
    assert_eq!(h.texts(".field-row > button.button"), ["Edit"; 5]);
    assert_eq!(
        h.js("[...document.querySelectorAll('.field-row > button.button')].map(b => b.getAttribute('aria-label'))"),
        serde_json::json!([
            "Edit People",
            "Edit Food preferences",
            "Edit Kitchen",
            "Edit Planning habits",
            "Edit Other context"
        ])
    );
    assert_eq!(h.texts(".field-hint"), SECTION_HINTS);
    assert_eq!(h.count(".field-text"), 0);
    assert_eq!(h.count(".empty"), 0);
    assert_eq!(
        h.js("document.body.innerText.includes('No household details yet.')"),
        false
    );
    // Saved text replaces the hint, with its line breaks; the other sections keep theirs.
    h.profile_write("household", "Two adults\nOne toddler\n\nNo peanuts");
    h.profile_write("planning", "Shop on Saturday.\nBatch cook on Sunday.");
    h.goto_page("/profile");
    assert_eq!(
        h.shown_text("household").as_deref(),
        Some("Two adults\nOne toddler\n\nNo peanuts")
    );
    assert_eq!(
        h.shown_text("planning").as_deref(),
        Some("Shop on Saturday.\nBatch cook on Sunday.")
    );
    assert_eq!(
        h.js("document.querySelector('section[data-key=\"household\"] .field-text').innerText"),
        "Two adults\nOne toddler\n\nNo peanuts"
    );
    assert_eq!(h.count(".field-text"), 2);
    assert_eq!(h.count("textarea"), 0);
    for key in ["household", "planning"] {
        assert_eq!(
            h.count(&format!("{} .field-hint", Harness::section(key))),
            0,
            "{key}"
        );
    }
    assert_eq!(
        h.texts(".field-hint"),
        [SECTION_HINTS[1], SECTION_HINTS[2], SECTION_HINTS[4]]
    );
    assert_eq!(h.count(".empty"), 0);
    assert_eq!(
        h.js("document.body.innerText.includes('No household details yet.')"),
        false
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_fields_are_labelled_described_and_announce_status() {
    let h = profile_page(1280);
    for (i, key) in SECTION_KEYS.iter().enumerate() {
        let one_status_last = format!(
            "(() => {{ const s = document.querySelector('{}'); \
             return s.querySelectorAll('[role=status]').length === 1 \
             && s.lastElementChild.getAttribute('role') === 'status'; }})()",
            Harness::section(key)
        );
        assert_eq!(h.js(&one_status_last), true, "{key}: read mode");
        h.open(key);
        // The title is the textarea's label (its accessible name), the hint its description.
        assert_eq!(
            h.js(&format!(
                "(() => {{ const t = document.getElementById('profile-{key}'); \
                 return [t.labels.length, t.labels[0].textContent, \
                 document.getElementById(t.getAttribute('aria-describedby')).textContent, \
                 t.closest('.field').querySelectorAll('[role=status]').length]; }})()"
            )),
            serde_json::json!([1, SECTION_TITLES[i], SECTION_HINTS[i], 1]),
            "{key}"
        );
        assert_eq!(h.js(&one_status_last), true, "{key}: edit mode");
    }
    assert_eq!(
        h.js("document.querySelector('label.field-title').textContent"),
        "People"
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn edit_then_cancel_keeps_the_saved_text_and_focuses_edit() {
    let h = profile_page(1280);
    h.profile_write("kitchen", "Oven");
    h.goto_page("/profile");
    h.open("kitchen");
    h.wait_for("document.activeElement === document.getElementById('profile-kitchen')");
    assert_eq!(h.draft("kitchen"), "Oven");
    assert!(h.save_disabled("kitchen"));
    h.fill("kitchen", "Oven and hob");
    assert!(!h.save_disabled("kitchen"));
    assert!(!h.cancel_disabled("kitchen"));
    h.click(&Harness::cancel_selector("kitchen"));
    h.wait_closed_on_edit("kitchen");
    assert_eq!(h.count("textarea"), 0);
    assert_eq!(h.shown_text("kitchen").as_deref(), Some("Oven"));
    assert_eq!(h.profile_text("kitchen"), "Oven");
    assert_eq!(h.status_text("kitchen"), "");
    // The draft was dropped.
    h.open("kitchen");
    assert_eq!(h.draft("kitchen"), "Oven");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn edit_then_save_closes_the_field_with_saved_and_focuses_edit() {
    let h = profile_page(1280);
    // A real click and real typing.
    h.open("food");
    h.wait_for("document.activeElement === document.getElementById('profile-food')");
    assert!(h.save_disabled("food"));
    h.tab.type_str("Loves soup").unwrap();
    h.wait_for("document.getElementById('profile-food').value === 'Loves soup'");
    assert!(!h.save_disabled("food"));
    h.click(&Harness::save_selector("food"));
    h.wait_status("food", "Saved.");
    h.wait_closed_on_edit("food");
    assert_eq!(h.shown_text("food").as_deref(), Some("Loves soup"));
    assert_eq!(h.profile_text("food"), "Loves soup");
    // A multi-line edit in another section, kept with its line breaks.
    h.open("kitchen");
    h.fill("kitchen", "Oven\nSlow cooker\n\nSmall fridge");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_status("kitchen", "Saved.");
    h.wait_closed_on_edit("kitchen");
    assert_eq!(
        h.shown_text("kitchen").as_deref(),
        Some("Oven\nSlow cooker\n\nSmall fridge")
    );
    assert_eq!(h.status_text("food"), "Saved.");
    // The next Edit clears "Saved." in that section only.
    h.open("food");
    assert_eq!(h.status_text("food"), "");
    assert_eq!(h.status_text("kitchen"), "Saved.");
    // Reload: the text persists, and every section is back in read mode.
    h.goto_page("/profile");
    assert_eq!(h.count("textarea"), 0);
    assert_eq!(h.shown_text("food").as_deref(), Some("Loves soup"));
    assert_eq!(
        h.shown_text("kitchen").as_deref(),
        Some("Oven\nSlow cooker\n\nSmall fridge")
    );
    for key in ["household", "planning", "other"] {
        assert_eq!(h.shown_text(key), None, "{key}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn save_is_enabled_only_while_the_draft_differs_from_the_saved_text() {
    let h = profile_page(1280);
    h.open("other");
    assert!(h.save_disabled("other"));
    h.fill("other", "x");
    assert!(!h.save_disabled("other"));
    h.fill("other", "");
    assert!(h.save_disabled("other"));
    h.fill("other", "x");
    h.click(&Harness::save_selector("other"));
    h.wait_status("other", "Saved.");
    h.wait_closed_on_edit("other");
    h.open("other");
    assert!(h.save_disabled("other"));
    h.fill("other", "xy");
    assert!(!h.save_disabled("other"));
    h.fill("other", "x");
    assert!(h.save_disabled("other"));
    // A save in flight disables Save and Cancel: hold the request and look at the buttons.
    h.js("(() => { window.__release = null; const real = window.fetch; \
          window.fetch = (...args) => new Promise((resolve) => { window.__release = () => resolve(real(...args)); }); \
          return true; })()");
    h.fill("other", "xyz");
    h.click(&Harness::save_selector("other"));
    h.wait_for("window.__release !== null");
    assert!(h.save_disabled("other"));
    assert!(h.cancel_disabled("other"));
    h.js("window.__release()");
    h.wait_status("other", "Saved.");
    h.wait_closed_on_edit("other");
    assert_eq!(h.profile_text("other"), "xyz");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keyboard_opens_edits_and_saves_every_section() {
    let h = profile_page(1280);
    for (i, key) in SECTION_KEYS.iter().enumerate() {
        let enter_or_space = if i % 2 == 0 { "Enter" } else { " " };
        h.tab_to(&Harness::edit_selector(key));
        h.press(enter_or_space);
        h.wait_for(&format!(
            "document.activeElement === document.getElementById('profile-{key}')"
        ));
        h.tab.type_str("x").unwrap();
        h.wait_for(&format!(
            "document.getElementById('profile-{key}').value === 'x'"
        ));
        h.press("Tab");
        assert_eq!(
            h.js(&format!(
                "document.activeElement === document.querySelector('{}')",
                Harness::save_selector(key)
            )),
            true,
            "{key}: Save follows its field"
        );
        h.press(enter_or_space);
        h.wait_status(key, "Saved.");
        h.wait_closed_on_edit(key);
        assert_eq!(h.profile_text(key), "x", "{key}");
        assert_eq!(h.shown_text(key).as_deref(), Some("x"), "{key}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn several_sections_can_be_open_and_save_on_their_own() {
    let h = profile_page(1280);
    h.open("food");
    h.open("kitchen");
    h.fill("food", "Soups");
    h.fill("kitchen", "Oven");
    h.click(&Harness::save_selector("food"));
    h.wait_status("food", "Saved.");
    h.wait_closed_on_edit("food");
    assert!(h.is_open("kitchen"));
    assert_eq!(h.draft("kitchen"), "Oven");
    assert_eq!(h.status_text("kitchen"), "");
    assert_eq!(h.profile_text("food"), "Soups");
    assert_eq!(h.profile_text("kitchen"), "");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_status("kitchen", "Saved.");
    h.wait_closed_on_edit("kitchen");
    assert_eq!(h.profile_text("kitchen"), "Oven");
    assert_eq!(h.status_text("food"), "Saved.");
    assert_eq!(h.count("textarea"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn there_is_no_empty_state_whatever_is_saved() {
    let h = profile_page(1280);
    for text in ["", "Cook on Sundays"] {
        h.profile_write("planning", text);
        h.goto_page("/profile");
        assert_eq!(h.count(".empty"), 0);
        assert_eq!(
            h.js("document.body.innerText.includes('No household details yet.')"),
            false
        );
    }
    // Saving the only text away leaves the section showing its hint, and still no empty state.
    h.open("planning");
    h.fill("planning", "");
    h.click(&Harness::save_selector("planning"));
    h.wait_status("planning", "Saved.");
    h.wait_closed_on_edit("planning");
    assert_eq!(h.shown_text("planning"), None);
    assert_eq!(
        h.texts(&format!("{} .field-hint", Harness::section("planning"))),
        [SECTION_HINTS[3]]
    );
    assert_eq!(h.count(".empty"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn conflict_notice_shows_the_other_writers_text_and_use_saved_replaces_the_draft() {
    let h = profile_page(1280);
    h.open("household");
    h.fill("household", "mine");
    h.profile_write("household", "theirs\nsecond line");
    h.click(&Harness::save_selector("household"));
    h.wait_notice("household", "theirs\nsecond line");
    assert!(
        h.status_text("household")
            .starts_with("This section was changed elsewhere.")
    );
    assert_eq!(h.draft("household"), "mine", "the draft stays");
    assert_eq!(h.profile_text("household"), "theirs\nsecond line");
    // Save and Cancel are hidden: only Keep mine and Use saved are left.
    assert!(h.is_open("household"));
    assert_eq!(
        h.count(&format!("{} .field-actions", Harness::section("household"))),
        0
    );
    assert_eq!(h.section_buttons("household"), ["Keep mine", "Use saved"]);
    // Typing in the field leaves the notice open.
    h.fill("household", "mine, longer");
    assert_eq!(
        h.notice_text("household").as_deref(),
        Some("theirs\nsecond line")
    );
    assert_eq!(h.section_buttons("household"), ["Keep mine", "Use saved"]);
    // Line breaks are preserved in the display.
    assert_eq!(
        h.js("getComputedStyle(document.querySelector('.notice-text')).whiteSpace"),
        "pre-wrap"
    );
    assert_eq!(
        h.js("document.querySelector('.notice-text').getBoundingClientRect().height >= 2 * 24"),
        true
    );
    h.click(&Harness::notice_button("household", "Use saved"));
    h.wait_closed_on_edit("household");
    assert_eq!(h.count(".notice"), 0);
    assert_eq!(
        h.shown_text("household").as_deref(),
        Some("theirs\nsecond line")
    );
    assert_eq!(h.status_text("household"), "");
    // The revision is the other writer's: the next edit saves without a conflict.
    h.open("household");
    assert_eq!(h.draft("household"), "theirs\nsecond line");
    assert!(h.save_disabled("household"));
    h.fill("household", "later");
    h.click(&Harness::save_selector("household"));
    h.wait_status("household", "Saved.");
    assert_eq!(h.profile_text("household"), "later");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn conflict_notice_says_so_when_the_saved_version_is_empty() {
    let h = profile_page(1280);
    h.profile_write("kitchen", "Oven");
    h.goto_page("/profile");
    h.open("kitchen");
    assert_eq!(h.draft("kitchen"), "Oven");
    // Another writer clears the section; then this page edits and saves.
    h.profile_write("kitchen", "");
    h.fill("kitchen", "Oven and hob");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_notice("kitchen", "The saved version is empty.");
    assert_eq!(
        h.js("getComputedStyle(document.querySelector('section[data-key=\"kitchen\"] .notice-text')).color"),
        LIGHT.rgb("ink-muted")
    );
    assert_eq!(h.draft("kitchen"), "Oven and hob");
    h.click(&Harness::notice_button("kitchen", "Use saved"));
    h.wait_closed_on_edit("kitchen");
    assert_eq!(h.count(".notice"), 0);
    // Read mode shows the hint for the empty saved version.
    assert_eq!(h.shown_text("kitchen"), None);
    assert_eq!(
        h.texts(&format!("{} .field-hint", Harness::section("kitchen"))),
        [SECTION_HINTS[2]]
    );
    assert_eq!(h.status_text("kitchen"), "");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_mine_stays_open_on_a_second_conflict_and_closes_on_success() {
    let h = profile_page(1280);
    h.open("food");
    h.fill("food", "mine");
    h.profile_write("food", "second writer");
    h.click(&Harness::save_selector("food"));
    h.wait_notice("food", "second writer");
    // A third writer changes the section before "Keep mine" is pressed.
    h.profile_write("food", "third writer");
    h.click(&Harness::notice_button("food", "Keep mine"));
    h.wait_notice("food", "third writer");
    assert_eq!(h.draft("food"), "mine");
    assert_eq!(h.profile_text("food"), "third writer");
    assert!(h.is_open("food"), "the field stays open");
    assert!(h.notice_text("food").is_some(), "the notice stays open");
    // A further "Keep mine" saves against the newer revision and closes the notice and the field.
    h.click(&Harness::notice_button("food", "Keep mine"));
    h.wait_status("food", "Saved.");
    h.wait_closed_on_edit("food");
    assert_eq!(h.notice_text("food"), None);
    assert_eq!(h.count(".notice"), 0);
    assert_eq!(h.shown_text("food").as_deref(), Some("mine"));
    assert_eq!(h.profile_text("food"), "mine");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn a_failed_save_shows_the_error_and_keeps_the_draft() {
    let h = profile_page(1280);
    // Every profile update now aborts: the endpoint answers 503.
    h.exec(
        "CREATE TRIGGER no_profile_updates BEFORE UPDATE ON profile_sections \
         BEGIN SELECT RAISE(ABORT, 'x'); END;",
    );
    h.open("kitchen");
    h.fill("kitchen", "Gas hob");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_status("kitchen", "Couldn't save. Try again.");
    assert!(h.is_open("kitchen"));
    assert_eq!(h.draft("kitchen"), "Gas hob");
    assert!(!h.save_disabled("kitchen"), "Save can be pressed again");
    assert!(!h.cancel_disabled("kitchen"));
    assert_eq!(h.profile_text("kitchen"), "");
    // Once the failure is gone the same draft saves and the field closes.
    h.exec("DROP TRIGGER no_profile_updates");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_status("kitchen", "Saved.");
    h.wait_closed_on_edit("kitchen");
    assert_eq!(h.profile_text("kitchen"), "Gas hob");
    assert_eq!(h.shown_text("kitchen").as_deref(), Some("Gas hob"));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn cancel_after_a_failed_save_closes_the_field_with_the_old_text_and_no_status() {
    let h = profile_page(1280);
    h.profile_write("kitchen", "Oven");
    h.goto_page("/profile");
    h.exec(
        "CREATE TRIGGER no_profile_updates BEFORE UPDATE ON profile_sections \
         BEGIN SELECT RAISE(ABORT, 'x'); END;",
    );
    h.open("kitchen");
    h.fill("kitchen", "Gas hob");
    h.click(&Harness::save_selector("kitchen"));
    h.wait_status("kitchen", "Couldn't save. Try again.");
    h.click(&Harness::cancel_selector("kitchen"));
    h.wait_closed_on_edit("kitchen");
    assert_eq!(h.shown_text("kitchen").as_deref(), Some("Oven"));
    assert_eq!(h.status_text("kitchen"), "");
    assert_eq!(h.profile_text("kitchen"), "Oven");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn a_network_error_shows_the_error_and_keeps_the_draft() {
    let h = profile_page(1280);
    h.js("(window.fetch = () => Promise.reject(new TypeError('offline')), true)");
    h.open("other");
    h.fill("other", "Draft");
    h.click(&Harness::save_selector("other"));
    h.wait_status("other", "Couldn't save. Try again.");
    assert!(h.is_open("other"));
    assert_eq!(h.draft("other"), "Draft");
    assert!(!h.save_disabled("other"));
    assert!(!h.cancel_disabled("other"));
    // Typing clears the error.
    h.fill("other", "Draft 2");
    assert_eq!(h.status_text("other"), "");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_text_renders_as_literal_text_with_line_breaks() {
    let h = profile_page(1280);
    h.profile_write("other", PROFILE_XSS);
    h.goto_page("/profile");
    // Read mode: literal text, two lines.
    assert_eq!(h.shown_text("other").as_deref(), Some(PROFILE_XSS));
    assert_eq!(h.count("img"), 0);
    assert_eq!(h.js("window.pwned === undefined"), true);
    assert_eq!(
        h.js("document.querySelector('.field-text').children.length"),
        0
    );
    assert_eq!(
        h.js("document.querySelector('.field-text').innerText"),
        PROFILE_XSS
    );
    // The field after Edit holds it just as literally.
    h.open("other");
    assert_eq!(h.draft("other"), PROFILE_XSS);
    assert_eq!(h.count("img"), 0);
    // The conflict notice shows another writer's text just as literally.
    h.open("household");
    h.fill("household", "mine");
    h.profile_write("household", PROFILE_XSS);
    h.click(&Harness::save_selector("household"));
    h.wait_notice("household", PROFILE_XSS);
    assert_eq!(h.count("img"), 0);
    assert_eq!(
        h.js("document.querySelector('.notice-text').innerText"),
        PROFILE_XSS
    );
    assert_eq!(
        h.js("document.querySelector('.notice-text').children.length"),
        0
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn footer_link_is_on_every_page_but_the_profile() {
    for (mode, paths) in [
        (
            Db::Fixture,
            vec![
                ("/2026/44", "/profile?from=/2026-10-26"),
                ("/2026-10-28", "/profile?from=/2026-10-28"),
                ("/2026/53", "/profile?from=/2026-12-28"),
                ("/", "/profile?from=/2026-12-02"),
                ("/2026", "/profile?from=/2026"),
                ("/2026/54", "/profile"),
                ("/2026-02-30", "/profile"),
            ],
        ),
        (Db::ClosedPool, vec![("/2026/44", "/profile")]),
    ] {
        let h = Opts::new().db(mode).mcp().path(paths[0].0).launch();
        for (path, href) in paths {
            h.goto_page(path);
            assert_eq!(h.count("a.footer-link"), 1, "{path}");
            assert_eq!(h.text("a.footer-link"), "Household", "{path}");
            assert_eq!(
                h.js("document.querySelector('a.footer-link').getAttribute('href')"),
                href,
                "{path}"
            );
            // Inside the footer, above the theme toggle, centred in the column.
            assert_eq!(
                h.js("(() => { const f = document.querySelector('.footer'); \
                      return f.firstElementChild === f.querySelector('a.footer-link') \
                      && f.children[1].classList.contains('member') \
                      && (f.children[2].classList.contains('theme') \
                          || f.children[2].classList.contains('footer-row')); })()"),
                true,
                "{path}"
            );
            let [l, r, _, _] = h.rect("a.footer-link");
            let [al, ar, _, _] = h.rect(".app");
            assert!(
                ((l + r) / 2.0 - (al + ar) / 2.0).abs() <= 1.0,
                "{path}: centred"
            );
            assert_eq!(
                h.js("(() => { const s = getComputedStyle(document.querySelector('a.footer-link')); \
                      return [s.fontSize, s.color, s.textDecorationLine, s.textDecorationColor]; })()"),
                serde_json::json!(["14px", LIGHT.rgb("ink-muted"), "underline", LIGHT.rgb("line-strong")]),
                "{path}"
            );
        }
    }
    let h = Opts::new().mcp().path("/profile").launch();
    assert_eq!(h.count("a.footer-link"), 0);
    assert_eq!(h.count(".footer .theme"), 1);
    // The link leads to the profile page.
    h.goto_page("/2026/44");
    h.click("a.footer-link");
    h.wait_page("/profile");
    assert_eq!(h.text(".title"), "Household");
    assert_eq!(h.count("a.footer-link"), 0);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_page_is_one_column_without_overflow() {
    let long_word = "a".repeat(120);
    for width in [320, 375, 1280] {
        let h = profile_page(width);
        h.profile_write("food", &long_word);
        h.profile_write("household", "A long line with words\nand another line");
        h.goto_page("/profile");
        let viewport = h
            .js("document.documentElement.clientWidth")
            .as_f64()
            .unwrap();
        let [left, right, _, _] = h.rect(".app");
        assert!(right - left <= 560.0, "{width}: column {}", right - left);
        assert_eq!(right - left, viewport.min(560.0), "{width}");
        // Nothing overflows or leaves the column in this state.
        let fits = |state: &str| {
            assert_eq!(
                h.js(
                    "document.documentElement.scrollWidth <= document.documentElement.clientWidth"
                ),
                true,
                "{width}: {state}: overflow"
            );
            for sel in [
                ".field",
                ".field-row",
                ".field-title",
                ".field-text",
                ".field-hint",
                ".field-status",
                "textarea",
                ".notice",
                ".button",
            ] {
                assert_eq!(
                    h.js(&format!(
                        "[...document.querySelectorAll('{sel}')].every(e => {{ const r = e.getBoundingClientRect(); \
                         return r.left >= {left} - 0.5 && r.right <= {right} + 0.5; }})"
                    )),
                    true,
                    "{width}: {state}: {sel} inside the column"
                );
            }
        };
        // Read mode with a long unbroken word saved.
        fits("read");
        assert_eq!(h.shown_text("food").as_deref(), Some(long_word.as_str()));
        for key in SECTION_KEYS {
            // Edit sits at the row's right end, centred on the title.
            let section = Harness::section(key);
            let [_, edit_right, edit_top, edit_bottom] = h.rect(&Harness::edit_selector(key));
            let [_, row_right, _, _] = h.rect(&format!("{section} .field-row"));
            let [_, _, title_top, title_bottom] = h.rect(&format!("{section} h2.field-title"));
            assert!(
                (edit_right - row_right).abs() <= 1.0,
                "{width}: {key}: right edge"
            );
            assert!(
                ((edit_top + edit_bottom) / 2.0 - (title_top + title_bottom) / 2.0).abs() <= 1.0,
                "{width}: {key}: vertical centre"
            );
        }
        // With the long-word section open.
        h.open("food");
        fits("open");
        assert_eq!(
            h.js("getComputedStyle(document.querySelector('textarea')).resize"),
            "vertical"
        );
        assert_eq!(
            h.js("document.querySelector('textarea').getBoundingClientRect().height >= 4 * 24"),
            true
        );
        // During a conflict whose notice text is a long word.
        h.fill("food", "mine");
        h.profile_write("food", &"b".repeat(120));
        h.click(&Harness::save_selector("food"));
        h.wait_notice("food", &"b".repeat(120));
        fits("conflict");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_controls_use_the_design_system_tokens_in_both_themes() {
    let h = profile_page(1280);
    // household: saved text, read mode. food: saved, "Saved." showing. other: empty, shows its hint.
    h.profile_write("household", "Two adults\nOne toddler");
    h.goto_page("/profile");
    h.open("food");
    h.fill("food", "Soups");
    h.click(&Harness::save_selector("food"));
    h.wait_status("food", "Saved.");
    h.wait_closed_on_edit("food");
    // kitchen: open with a changed draft (Save enabled); planning: open and unchanged (Save disabled).
    h.open("kitchen");
    h.fill("kitchen", "x");
    h.open("planning");
    let near = |a: f64, b: f64, what: &str| assert!((a - b).abs() < 0.5, "{what}: {a} vs {b}");
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        h.js("(document.activeElement && document.activeElement.blur(), true)");
        let style = |sel: &str, props: &str| {
            h.js(&format!(
                "(() => {{ const s = getComputedStyle(document.querySelector('{sel}')); return [{props}]; }})()"
            ))
        };
        let sec = |key: &str, part: &str| format!("{} {part}", Harness::section(key));
        // Read mode: the title, the text and the hint.
        assert_eq!(
            style(
                &sec("household", "h2.field-title"),
                "s.fontSize, s.fontWeight, s.color, s.lineHeight"
            ),
            serde_json::json!(["17px", "600", t.rgb("ink"), "23px"]),
            "{}",
            t.scheme
        );
        assert_eq!(
            style(
                &sec("household", ".field-text"),
                "s.fontSize, s.fontWeight, s.color, s.lineHeight, s.whiteSpace, s.overflowWrap"
            ),
            serde_json::json!(["16px", "400", t.rgb("ink"), "24px", "pre-wrap", "anywhere"]),
            "{}",
            t.scheme
        );
        assert_eq!(
            style(
                &sec("other", ".field-hint"),
                "s.fontSize, s.color, s.lineHeight"
            ),
            serde_json::json!(["14px", t.rgb("ink-muted"), "20px"]),
            "{}",
            t.scheme
        );
        assert_eq!(
            style(
                &Harness::edit_selector("household"),
                "s.backgroundColor, s.borderTopColor, s.borderTopStyle, s.color, s.fontWeight, s.fontSize"
            ),
            serde_json::json!([
                t.rgb("surface"),
                t.rgb("ink"),
                "solid",
                t.rgb("ink"),
                "600",
                "14px"
            ]),
            "{}",
            t.scheme
        );
        assert_eq!(
            style(
                &sec("food", "[role=status]"),
                "s.fontSize, s.color, s.lineHeight"
            ),
            serde_json::json!(["14px", t.rgb("ink-muted"), "20px"]),
            "{}",
            t.scheme
        );
        // Edit mode: the label.
        assert_eq!(
            style(
                &sec("kitchen", "label.field-title"),
                "s.fontSize, s.fontWeight, s.color"
            ),
            serde_json::json!(["17px", "600", t.rgb("ink")]),
            "{}",
            t.scheme
        );
        // Spacing in read mode.
        let [_, _, _, row_bottom] = h.rect(&sec("household", ".field-row"));
        let [_, _, text_top, text_bottom] = h.rect(&sec("household", ".field-text"));
        near(text_top - row_bottom, 8.0, "text below the row");
        let [_, _, _, row_bottom] = h.rect(&sec("other", ".field-row"));
        let [_, _, hint_top, hint_bottom] = h.rect(&sec("other", ".field-hint"));
        near(hint_top - row_bottom, 8.0, "hint below the row");
        // An empty status takes no space.
        let [_, _, status_top, status_bottom] = h.rect(&sec("household", "[role=status]"));
        near(status_bottom - status_top, 0.0, "empty status height");
        let [_, _, _, section_bottom] = h.rect(&Harness::section("household"));
        near(section_bottom, text_bottom, "section ends with its text");
        let [_, _, _, section_bottom] = h.rect(&Harness::section("other"));
        near(section_bottom, hint_bottom, "section ends with its hint");
        // "Saved." sits 12px under the text.
        let [_, _, _, food_text_bottom] = h.rect(&sec("food", ".field-text"));
        let [_, _, saved_top, _] = h.rect(&sec("food", "[role=status]"));
        near(saved_top - food_text_bottom, 12.0, "status below the text");
        // Edit mode: the actions row, 12px under the field, Save before Cancel, 12px apart.
        let [_, _, _, field_bottom] = h.rect("#profile-kitchen");
        let [_, _, actions_top, _] = h.rect(&sec("kitchen", ".field-actions"));
        near(actions_top - field_bottom, 12.0, "actions below the field");
        let [_, save_right, _, _] = h.rect(&Harness::save_selector("kitchen"));
        let [cancel_left, _, _, _] = h.rect(&Harness::cancel_selector("kitchen"));
        near(cancel_left - save_right, 12.0, "Save and Cancel apart");
        assert_eq!(
            h.texts(&sec("kitchen", ".field-actions button")),
            ["Save", "Cancel"]
        );
        // Sections are 24px apart.
        for pair in SECTION_KEYS.windows(2) {
            let [_, _, _, above] = h.rect(&Harness::section(pair[0]));
            let [_, _, below, _] = h.rect(&Harness::section(pair[1]));
            near(below - above, 24.0, "sections apart");
        }
        // Text field: surface fill, 1px line border, body type in ink.
        assert_eq!(
            style(
                "#profile-kitchen",
                "s.backgroundColor, s.borderTopColor, s.borderTopWidth, s.color, s.fontSize, s.borderRadius"
            ),
            serde_json::json!([
                t.rgb("surface"),
                t.rgb("line"),
                "1px",
                t.rgb("ink"),
                "16px",
                "0px"
            ]),
            "{}",
            t.scheme
        );
        // Button, enabled: a 1.5px ink ring on surface.
        assert_eq!(
            style(
                &Harness::save_selector("kitchen"),
                "s.backgroundColor, s.borderTopColor, s.borderTopStyle, s.color, s.fontWeight, s.fontSize"
            ),
            serde_json::json!([
                t.rgb("surface"),
                t.rgb("ink"),
                "solid",
                t.rgb("ink"),
                "600",
                "14px"
            ]),
            "{}",
            t.scheme
        );
        // Button, disabled: line-strong ring, ink-faint text, no fill.
        assert_eq!(
            style(
                &Harness::save_selector("planning"),
                "s.backgroundColor, s.borderTopColor, s.color"
            ),
            serde_json::json!(["rgba(0, 0, 0, 0)", t.rgb("line-strong"), t.rgb("ink-faint")]),
            "{}",
            t.scheme
        );
        // Focus: the border turns ink and the standard outline shows.
        h.tab_to("#profile-kitchen");
        assert_eq!(
            style(
                "#profile-kitchen",
                "s.borderTopColor, s.outlineStyle, s.outlineWidth, s.outlineColor"
            ),
            serde_json::json!([t.rgb("ink"), "solid", "2px", t.rgb("ink")]),
            "{}",
            t.scheme
        );
    }
    h.use_theme(&LIGHT);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn profile_page_has_no_emoji() {
    let h = profile_page(1280);
    h.open("household");
    h.fill("household", "x");
    h.click(&Harness::save_selector("household"));
    h.wait_status("household", "Saved.");
    h.open("food");
    assert_eq!(
        h.js("/\\p{Extended_Pictographic}/u.test(document.body.innerText)"),
        false
    );
}

/// Full-page PNGs of the read-first profile page and a day page, at 375 and 1280 px, light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_018() {
    let both = |h: &Harness, name: &str, width: u32| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("{name}-{width}-{}.png", t.scheme));
        }
        h.use_theme(&LIGHT);
    };
    for width in [375, 1280] {
        // Read mode, all five empty.
        let h = profile_page(width);
        assert_eq!(h.count(".empty"), 0);
        assert_eq!(h.count("textarea"), 0);
        both(&h, "profile-read-empty", width);

        // Read mode with multi-line text in three sections, two empty, one showing "Saved.".
        h.profile_write(
            "household",
            "Two adults and a toddler.\nPortions: 2.5 adults.\nNo peanuts at home.",
        );
        h.profile_write(
            "food",
            "We like soups and stews.\n\nThe toddler avoids anything spicy.",
        );
        h.profile_write(
            "planning",
            "Shop on Saturday.\nBatch cook on Sunday evening.\nLeftovers for lunch.",
        );
        h.goto_page("/profile");
        h.open("food");
        h.fill(
            "food",
            "We like soups, stews and bread.\n\nThe toddler avoids anything spicy.",
        );
        h.click(&Harness::save_selector("food"));
        h.wait_status("food", "Saved.");
        h.wait_closed_on_edit("food");
        both(&h, "profile-read", width);

        // Edit mode: two sections open, one with a changed draft.
        h.open("household");
        h.open("planning");
        h.fill(
            "planning",
            "Shop on Saturday.\nBatch cook on Sunday evening.\nLeftovers for lunch and dinner.",
        );
        both(&h, "profile-edit", width);

        // A conflict with multi-line saved text, and another section showing the error.
        h.goto_page("/profile");
        let theirs = "We like soups and stews.\nThe toddler now eats mild curry.";
        h.open("food");
        h.fill("food", "We like soups, stews and bread.\nNo mushrooms.");
        h.profile_write("food", theirs);
        h.click(&Harness::save_selector("food"));
        h.wait_notice("food", theirs);
        h.exec(
            "CREATE TRIGGER no_profile_updates BEFORE UPDATE ON profile_sections \
             BEGIN SELECT RAISE(ABORT, 'x'); END;",
        );
        h.open("kitchen");
        h.fill("kitchen", "Oven, hob, slow cooker.\nSmall freezer.");
        h.click(&Harness::save_selector("kitchen"));
        h.wait_status("kitchen", "Couldn't save. Try again.");
        both(&h, "profile-conflict", width);

        // A day page with the footer link.
        let h = Opts::new()
            .width(width)
            .clock(clock_at(2026, 10, 28, 11, 0, 0))
            .path("/2026-10-28")
            .launch();
        assert_eq!(h.count("a.footer-link"), 1);
        both(&h, "day-footer", width);
    }
}

// ---- Feature 19: back link on the household page ------------------------------------------

/// The household page with a 2026-11-17 clock (today is Tuesday 2026-11-17).
fn back_page(path: &'static str, width: u32) -> Harness {
    Opts::new()
        .db(Db::Empty)
        .mcp()
        .width(width)
        .clock(clock_at(2026, 11, 17, 12, 0, 0))
        .path(path)
        .launch()
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn household_back_link_names_where_it_goes() {
    for (path, label, href) in [
        (
            "/profile?from=/2026-11-11",
            "Back to Wednesday, November 11",
            "/2026-11-11",
        ),
        ("/profile?from=/2026-11-17", "Back to today", "/2026-11-17"),
        ("/profile", "Back to today", "/2026-11-17"),
        (
            "/profile?from=//example.com",
            "Back to today",
            "/2026-11-17",
        ),
        ("/profile?from=/2026", "Back to 2026", "/2026"),
    ] {
        let h = back_page(path, 1280);
        assert_eq!(h.status(), 200, "{path}");
        assert_eq!(h.count("a.back-link"), 1, "{path}");
        assert_eq!(h.text("a.back-link"), label, "{path}");
        assert_eq!(
            h.js("document.querySelector('a.back-link').getAttribute('href')"),
            href,
            "{path}"
        );
        assert_eq!(
            h.js("(() => { const l = document.querySelector('a.back-link'); \
                  return l === document.querySelector('.header').firstElementChild \
                  && l.nextElementSibling === document.querySelector('h1'); })()"),
            true,
            "{path}"
        );
        assert_eq!(h.count(".header-meta"), 0, "{path}");
        assert_eq!(h.count("a.all-weeks"), 0, "{path}");
        assert_eq!(
            h.js("[...document.querySelectorAll('*')].filter(e => e.textContent.trim() === 'This week').length"),
            0,
            "{path}"
        );
        let text = h.text("a.back-link");
        assert!(!text.contains(['←', '‹', '→']), "{path}: {text}");
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn household_back_link_follows_the_design_system() {
    let h = back_page("/profile?from=/2026-11-11", 1280);
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        assert_eq!(
            h.js(
                "(() => { const s = getComputedStyle(document.querySelector('a.back-link')); \
                  return [s.fontSize, s.color, s.textDecorationLine, s.textDecorationColor]; })()"
            ),
            serde_json::json!([
                "14px",
                t.rgb("ink-muted"),
                "underline",
                t.rgb("line-strong")
            ]),
            "{}",
            t.scheme
        );
        let [ll, lr, _, lb] = h.rect("a.back-link");
        let [tl, _, tt, tb] = h.rect(".title");
        let [hl, hr, _, _] = h.rect(".header");
        let [_, _, ft, _] = h.rect(".fields");
        assert!(
            (tt - lb - 8.0).abs() <= 0.5,
            "{}: gap {}",
            t.scheme,
            tt - lb
        );
        assert!((ll - tl).abs() <= 0.5, "{}: left", t.scheme);
        assert!(lr - ll < hr - hl, "{}: sized to its text", t.scheme);
        assert!((ft - tb - 24.0).abs() <= 0.5, "{}: {}", t.scheme, ft - tb);
    }
    // Hover turns it ink (after the resting checks, as the pointer stays on the link).
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        h.tab
            .find_element("a.back-link")
            .unwrap()
            .move_mouse_over()
            .unwrap();
        assert_eq!(
            h.styles("a.back-link", &["color"]),
            [t.rgb("ink")],
            "{} hover",
            t.scheme
        );
    }
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn household_back_link_fits_at_320px() {
    let h = back_page("/profile?from=/2026-09-30", 320);
    assert_eq!(h.text("a.back-link"), "Back to Wednesday, September 30");
    let [_, _, top, bottom] = h.rect("a.back-link");
    assert_eq!(bottom - top, 20.0);
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= document.documentElement.clientWidth"),
        true
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn footer_link_and_back_link_round_trip() {
    for (start, from) in [("/2026-10-28", "/2026-10-28"), ("/2026", "/2026")] {
        let h = Opts::new().mcp().path(start).launch();
        h.click("a.footer-link");
        h.wait_page("/profile");
        assert_eq!(
            h.js("location.pathname + location.search"),
            format!("/profile?from={from}")
        );
        h.click("a.back-link");
        h.wait_page(from);
        if start == "/2026" {
            assert_eq!(h.text(".title"), "Meal Plan: 2026");
        } else {
            assert_eq!(h.text(".day-heading"), "Wednesday, October 28");
        }
    }
}

/// Full-page PNGs of the household page with its back link, at 375 and 1280 px, light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_019() {
    for width in [375, 1280] {
        let h = back_page("/profile?from=/2026-11-11", width);
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("profile-back-{width}-{}.png", t.scheme));
        }
        h.use_theme(&LIGHT);
    }
}

// ---- Feature 20: shopping checkboxes ---------------------------------------------------------

const TICKS_KEY: &str = "sous-shopping-ticks";
const GINGER: &str = "Fresh ginger";
const GINGER_ID: &str = "00000007-0000-4000-8000-00000000002c";
/// The fixture's "Produce" category, where the tests add an item.
const PRODUCE_ID: &str = "00000006-0000-4000-8000-000000000023";
/// Page script that records every script error, for `window.__errors`.
const ERROR_RECORDER: &str = "(() => { window.__errors = []; \
    window.addEventListener('error', e => window.__errors.push(String(e.message))); \
    window.addEventListener('unhandledrejection', e => window.__errors.push('rejection: ' + e.reason)); \
    const consoleError = console.error; \
    console.error = (...a) => { window.__errors.push(a.join(' ')); consoleError.apply(console, a); }; })();";

/// JS for the `.shop-item` row (label) whose text is exactly `text`.
fn row_js(text: &str) -> String {
    format!("[...document.querySelectorAll('.shop-item')].find(l => l.textContent === '{text}')")
}

fn text_xpath(text: &str) -> String {
    format!("//span[@class='shop-item-text'][.='{text}']")
}

fn tick_json(id: &str, text: &str, at: &str) -> serde_json::Value {
    serde_json::json!({ (id): { "text": text, "at": at } })
}

impl Harness {
    /// Run `source` in every document loaded from now on, before the page's own scripts.
    fn add_init_script(&self, source: &str) {
        use headless_chrome::protocol::cdp::Page::AddScriptToEvaluateOnNewDocument;
        self.tab
            .call_method(AddScriptToEvaluateOnNewDocument {
                source: source.to_string(),
                world_name: None,
                include_command_line_api: None,
                run_immediately: None,
            })
            .unwrap();
    }

    /// Monday with every shopping card open.
    fn open_monday(&self) {
        self.goto("/2026-10-26");
        self.expand_all_shops();
    }

    fn is_ticked(&self, text: &str) -> bool {
        self.js(&format!("{}.querySelector('input').checked", row_js(text))) == true
    }

    fn wait_ticked(&self, text: &str, ticked: bool) {
        self.wait_for(&format!(
            "{}.querySelector('input').checked === {ticked}",
            row_js(text)
        ));
    }

    /// Click the item's text.
    fn click_text(&self, text: &str) {
        self.tab
            .find_element_by_xpath(&text_xpath(text))
            .unwrap()
            .click()
            .unwrap();
    }

    /// Click the item's box.
    fn click_box(&self, text: &str) {
        self.tab
            .find_element_by_xpath(&format!("{}/preceding-sibling::input", text_xpath(text)))
            .unwrap()
            .click()
            .unwrap();
    }

    /// Tick or untick through the box and wait for the new state.
    fn toggle(&self, text: &str) {
        let want = !self.is_ticked(text);
        self.click_box(text);
        self.wait_ticked(text, want);
    }

    /// The stored ticks (`null` when nothing is stored).
    fn stored_ticks(&self) -> serde_json::Value {
        self.js(&format!("JSON.parse(localStorage.getItem('{TICKS_KEY}'))"))
    }

    /// Click the toggle of the card with the Monday Shop list.
    fn toggle_l1(&self) {
        self.js(&format!(
            "[...document.querySelectorAll('.shop')].find(s => s.querySelector('.shop-label').textContent === '{L1_LABEL}')\
             .querySelector('.shop-toggle').click()"
        ));
    }

    /// The box and text colours of an item.
    fn tick_styles(&self, text: &str) -> serde_json::Value {
        self.js(&format!(
            "(() => {{ const row = {}; const b = getComputedStyle(row.querySelector('input')); \
               const t = getComputedStyle(row.querySelector('.shop-item-text')); \
               return {{ bg: b.backgroundColor, ring: b.borderTopColor, color: t.color, line: t.textDecorationLine }}; }})()",
            row_js(text)
        ))
    }

    fn assert_tick_styles(&self, t: &Theme, text: &str, ticked: bool) {
        let s = self.tick_styles(text);
        let (bg, ring, color) = if ticked {
            ("red", "red", "ink-muted")
        } else {
            ("surface", "ink", "ink")
        };
        let at = format!("{text} ticked={ticked} {}", t.scheme);
        assert_eq!(s["bg"], t.rgb(bg), "{at}");
        assert_eq!(s["ring"], t.rgb(ring), "{at}");
        assert_eq!(s["color"], t.rgb(color), "{at}");
        assert_eq!(
            s["line"].as_str().unwrap().contains("line-through"),
            ticked,
            "{at}"
        );
    }
}

/// AC1: one native checkbox per item, named by the item's text, toggled by row, box and Space.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_checkboxes_are_named_and_toggle() {
    use headless_chrome::protocol::cdp::Accessibility::GetPartialAXTree;
    let h = Harness::start("", 1280);
    h.open_monday();
    let items = h.count(".shop li");
    assert_eq!(items, L1_ITEMS.len() as u64 + 1);
    assert_eq!(h.count(".shop li input[type=checkbox]"), items);
    assert_eq!(h.count(".shop li [role=checkbox]"), 0);
    assert_eq!(
        h.js("[...document.querySelectorAll('.shop li input')].every(i => i.labels.length === 1 \
              && i.labels[0].textContent === i.closest('li').textContent && i.labels[0].textContent !== '')"),
        true
    );

    // The accessibility tree names the box by the item's text.
    let el = h
        .tab
        .find_element_by_xpath(&format!("{}/preceding-sibling::input", text_xpath(GINGER)))
        .unwrap();
    let tree = h
        .tab
        .call_method(GetPartialAXTree {
            node_id: None,
            backend_node_id: Some(el.backend_node_id),
            object_id: None,
            fetch_relatives: Some(false),
        })
        .unwrap();
    let node = &tree.nodes[0];
    let name = serde_json::to_value(node.name.as_ref().unwrap().value.as_ref().unwrap()).unwrap();
    let role = serde_json::to_value(node.role.as_ref().unwrap().value.as_ref().unwrap()).unwrap();
    assert_eq!(name, GINGER);
    assert_eq!(role, "checkbox");

    assert!(!h.is_ticked(GINGER));
    h.click_text(GINGER);
    h.wait_ticked(GINGER, true);
    h.click_text(GINGER);
    h.wait_ticked(GINGER, false);
    h.click_box(GINGER);
    h.wait_ticked(GINGER, true);
    h.click_box(GINGER);
    h.wait_ticked(GINGER, false);
    h.js(&format!(
        "{}.querySelector('input').focus()",
        row_js(GINGER)
    ));
    h.press(" ");
    h.wait_ticked(GINGER, true);
    h.press(" ");
    h.wait_ticked(GINGER, false);

    // Tab moves from one box to the next, in list order.
    h.tab_to(".shop-check");
    let at = h.js("[...document.querySelectorAll('.shop-check')].indexOf(document.activeElement)");
    let at = at.as_u64().unwrap();
    h.press("Tab");
    assert_eq!(
        h.js(&format!(
            "document.activeElement === document.querySelectorAll('.shop-check')[{}]",
            at + 1
        )),
        true
    );
}

/// AC2: the box and text styles in light and dark, the order, the hover and the band.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_style_the_row_and_keep_the_order() {
    let h = Harness::start("", 1280);
    h.goto("/2026-10-26");
    let bands = h.texts(".shop-toggle");
    h.expand_all_shops();
    let order = h.texts(".shop-items li");
    let expanded =
        "[...document.querySelectorAll('.shop-toggle')].map(b => b.getAttribute('aria-expanded'))";
    let open = h.js(expanded);

    h.assert_tick_styles(&LIGHT, GINGER, false);
    h.toggle(GINGER);
    h.toggle("1 cucumber");
    h.assert_tick_styles(&LIGHT, GINGER, true);
    h.assert_tick_styles(&LIGHT, "1 cucumber", true);
    h.assert_tick_styles(&LIGHT, "Skyr (400g)", false);
    assert_eq!(h.texts(".shop-items li"), order);
    assert_eq!(h.js(expanded), open);

    h.use_theme(&DARK);
    h.assert_tick_styles(&DARK, GINGER, true);
    h.assert_tick_styles(&DARK, "Skyr (400g)", false);
    h.toggle(GINGER);
    // The pointer is still over the row, which fills its box: move it away first.
    h.tab
        .find_element(".day-heading")
        .unwrap()
        .move_mouse_over()
        .unwrap();
    h.assert_tick_styles(&DARK, GINGER, false);
    h.toggle(GINGER);
    assert_eq!(h.texts(".shop-items li"), order);
    h.use_theme(&LIGHT);

    // The collapsed band shows no ticks or counts.
    h.js("document.querySelectorAll('.shop-toggle').forEach(b => b.click())");
    h.wait_for("document.querySelectorAll('.shop-body').length === 0");
    assert_eq!(h.texts(".shop-toggle"), bands);

    // Hover fills an unticked box with surface-sunken and leaves a ticked box red.
    h.expand_all_shops();
    let box_bg = |text: &str| {
        h.js(&format!(
            "getComputedStyle({}.querySelector('input')).backgroundColor",
            row_js(text)
        ))
    };
    h.tab
        .find_element_by_xpath(&text_xpath("Skyr (400g)"))
        .unwrap()
        .move_mouse_over()
        .unwrap();
    h.wait_for(&format!(
        "getComputedStyle({}.querySelector('input')).backgroundColor === '{}'",
        row_js("Skyr (400g)"),
        LIGHT.rgb("surface-sunken")
    ));
    assert_eq!(box_bg("2L oat milk"), LIGHT.rgb("surface"));
    h.tab
        .find_element_by_xpath(&text_xpath("1 cucumber"))
        .unwrap()
        .move_mouse_over()
        .unwrap();
    h.wait_for(&format!(
        "getComputedStyle({}.querySelector('input')).backgroundColor === '{}'",
        row_js("Skyr (400g)"),
        LIGHT.rgb("surface")
    ));
    assert_eq!(box_bg("1 cucumber"), LIGHT.rgb("red"));
}

/// AC3: ticks survive closing the card, a reload and another day, and unticking removes the entry.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_persist() {
    let h = Harness::start("", 1280);
    h.open_monday();
    assert_eq!(h.stored_ticks(), serde_json::Value::Null);
    h.toggle(GINGER);

    h.toggle_l1();
    h.wait_for("document.querySelectorAll('.shop-body').length === 1");
    h.toggle_l1();
    h.wait_for("document.querySelectorAll('.shop-body').length === 2");
    assert!(h.is_ticked(GINGER));

    h.goto("/2026-10-26");
    h.expand_all_shops();
    assert!(h.is_ticked(GINGER));

    h.goto("/2026-10-28");
    h.expand_all_shops();
    assert_eq!(h.count(".shop"), 1);
    assert!(h.is_ticked(GINGER));
    assert!(!h.is_ticked("Skyr (400g)"));
    assert_eq!(h.stored_ticks(), tick_json(GINGER_ID, GINGER, "2026-12-02"));

    h.toggle(GINGER);
    assert_eq!(h.stored_ticks(), serde_json::json!({}));
    h.goto("/2026-10-28");
    h.expand_all_shops();
    assert!(!h.is_ticked(GINGER));
}

/// AC4: a rewritten item is unticked, and a new item starts unticked.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_tick_follows_item_text_and_id() {
    let h = Harness::start("", 1280);
    h.open_monday();
    h.toggle(GINGER);
    h.exec(&format!(
        "UPDATE shopping_items SET text = 'Fresh ginger root' WHERE id = '{GINGER_ID}'"
    ));
    h.exec(&format!(
        "INSERT INTO shopping_items (id, category_id, position, text) \
         VALUES ('00000007-0000-4000-8000-0000000000ff', '{PRODUCE_ID}', 50, 'Fennel')"
    ));
    h.open_monday();
    assert!(
        h.texts(".shop-item-text")
            .contains(&"Fresh ginger root".to_string())
    );
    assert!(h.texts(".shop-item-text").contains(&"Fennel".to_string()));
    assert!(!h.is_ticked("Fresh ginger root"));
    assert!(!h.is_ticked("Fennel"));
    // The stale entry stays until it expires, and ticking the new text overwrites it.
    assert_eq!(h.stored_ticks(), tick_json(GINGER_ID, GINGER, "2026-12-02"));
    h.toggle("Fresh ginger root");
    assert_eq!(
        h.stored_ticks(),
        tick_json(GINGER_ID, "Fresh ginger root", "2026-12-02")
    );
}

/// AC5: entries older than 30 days go on load, an entry exactly 30 days old stays.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_expire_after_30_days() {
    let h = Harness::start("", 1280);
    h.js(&format!(
        "localStorage.setItem('{TICKS_KEY}', JSON.stringify({{ \
           'aaaa': {{ text: 'x', at: '2026-11-01' }}, 'bbbb': {{ text: 'y', at: '2026-11-02' }} }}))"
    ));
    h.open_monday();
    assert_eq!(h.stored_ticks(), tick_json("bbbb", "y", "2026-11-02"));
}

/// AC6: storage that throws or holds junk never breaks the page.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_survive_broken_storage() {
    // (a) Every storage access throws: ticks last while the page is open.
    let h = Harness::start("", 1280);
    h.add_init_script(&format!(
        "{ERROR_RECORDER} Object.defineProperty(window, 'localStorage', \
         {{ configurable: true, get() {{ throw new Error('denied'); }} }});"
    ));
    h.open_monday();
    assert_eq!(h.count(".shop"), 2);
    assert_eq!(
        h.js("(() => { try { window.localStorage; return false; } catch (e) { return true; } })()"),
        true
    );
    h.toggle(GINGER);
    h.toggle("Skyr (400g)");
    h.toggle(GINGER);
    assert!(!h.is_ticked(GINGER));
    assert!(h.is_ticked("Skyr (400g)"));
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));

    // (b) Malformed JSON is treated as empty and replaced by the next tick.
    let h = Harness::start("", 1280);
    h.js(&format!(
        "localStorage.setItem('{TICKS_KEY}', '{{not json')"
    ));
    h.add_init_script(ERROR_RECORDER);
    h.open_monday();
    assert_eq!(h.count(".shop"), 2);
    assert!(!h.is_ticked(GINGER));
    h.toggle(GINGER);
    assert_eq!(h.stored_ticks(), tick_json(GINGER_ID, GINGER, "2026-12-02"));
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));
    // Values that are valid JSON but not an object count as empty too.
    for junk in ["null", "[1]", "5", "\"x\""] {
        h.js(&format!("localStorage.setItem('{TICKS_KEY}', '{junk}')"));
        h.open_monday();
        assert!(!h.is_ticked(GINGER), "{junk}");
        h.toggle(GINGER);
        assert_eq!(h.stored_ticks(), tick_json(GINGER_ID, GINGER, "2026-12-02"));
    }
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));

    // (c) One malformed entry is ignored, and the valid one next to it still shows.
    let h = Harness::start("", 1280);
    let skyr = "00000007-0000-4000-8000-000000000028";
    h.js(&format!(
        "localStorage.setItem('{TICKS_KEY}', JSON.stringify({{ '{skyr}': 5, \
           '00000007-0000-4000-8000-00000000002b': {{ text: 7, at: '2026-12-01' }}, \
           '00000007-0000-4000-8000-00000000002d': {{ text: '1 bag baby spinach (200g)', at: 'soon' }}, \
           '{GINGER_ID}': {{ text: '{GINGER}', at: '2026-12-01' }} }}))"
    ));
    h.add_init_script(ERROR_RECORDER);
    h.open_monday();
    assert!(h.is_ticked(GINGER));
    assert_eq!(h.count(".shop-check:checked"), 1);
    h.toggle("2L oat milk");
    let stored = h.stored_ticks();
    assert_eq!(stored.as_object().unwrap().len(), 2);
    assert_eq!(stored[GINGER_ID]["at"], "2026-12-01");
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));
}

/// AC6: an entry whose date matches the pattern but does not exist is ignored.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_ignore_impossible_dates() {
    let h = Harness::start("", 1280);
    let skyr = "00000007-0000-4000-8000-000000000028";
    h.js(&format!(
        "localStorage.setItem('{TICKS_KEY}', JSON.stringify({{ \
           '{GINGER_ID}': {{ text: '{GINGER}', at: '9999-99-99' }}, \
           '00000007-0000-4000-8000-00000000002b': {{ text: '1 cucumber', at: '2026-02-30' }}, \
           '{skyr}': {{ text: 'Skyr (400g)', at: '2026-12-01' }} }}))"
    ));
    h.add_init_script(ERROR_RECORDER);
    h.open_monday();
    assert!(!h.is_ticked(GINGER));
    assert!(!h.is_ticked("1 cucumber"));
    assert!(h.is_ticked("Skyr (400g)"));
    assert_eq!(h.count(".shop-check:checked"), 1);
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));
}

/// AC7: ticking sends nothing to the server.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_ticks_make_no_request() {
    let h = Harness::start("", 1280);
    h.add_init_script(
        "(() => { window.__net = 0; \
         const f = window.fetch; window.fetch = function (...a) { if (a[0] !== '/api/members') window.__net++; return f.apply(this, a); }; \
         const o = XMLHttpRequest.prototype.open; \
         XMLHttpRequest.prototype.open = function (...a) { window.__net++; return o.apply(this, a); }; \
         if (navigator.sendBeacon) { const b = navigator.sendBeacon; \
           navigator.sendBeacon = function (...a) { window.__net++; return b.apply(this, a); }; } })();",
    );
    h.open_monday();
    // The member selector's own list request (feature 22) has finished before the baseline.
    h.wait_for(
        "document.querySelector('.member-introduce, .member-greeting, .member-retry') !== null",
    );
    let before = h.requested_urls().len();
    for text in [GINGER, "1 cucumber", "Skyr (400g)", GINGER, "Dish soap"] {
        h.toggle(text);
    }
    h.click_text("1 cucumber");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.requested_urls().len(), before);
    assert_eq!(h.js("window.__net"), 0);
}

fn assert_checkbox_layout(width: u32) {
    let h = Harness::start("", width);
    h.open_monday();
    let report = h.js(
        "(() => { const rows = [...document.querySelectorAll('.shop-item')]; \
           const geo = rows.map(r => { const b = r.querySelector('input'); const t = r.querySelector('.shop-item-text'); \
             const rr = r.getBoundingClientRect(), br = b.getBoundingClientRect(), tr = t.getBoundingClientRect(); \
             return { height: rr.height, bw: br.width, bh: br.height, boxLeft: br.left - rr.left, \
                      gap: tr.left - br.right, appearance: getComputedStyle(b).appearance }; }); \
           return { count: rows.length, geo, noScroll: document.documentElement.scrollWidth <= window.innerWidth }; })()",
    );
    assert!(report["count"].as_u64().unwrap() > 0);
    assert_eq!(report["noScroll"], true);
    for g in report["geo"].as_array().unwrap() {
        assert!(g["height"].as_f64().unwrap() >= 40.0 - 0.01, "{width}: {g}");
        assert_eq!(g["bw"].as_f64().unwrap(), 18.0, "{width}: {g}");
        assert_eq!(g["bh"].as_f64().unwrap(), 18.0, "{width}: {g}");
        assert_eq!(g["boxLeft"].as_f64().unwrap(), 0.0, "{width}: {g}");
        assert!(
            (g["gap"].as_f64().unwrap() - 12.0).abs() < 0.01,
            "{width}: {g}"
        );
        assert_eq!(g["appearance"], "none");
    }

    // The keyboard focus outline: 2px, offset 2px, the focus token (ink).
    h.tab_to(".shop-check");
    let outline = h.js(
        "(() => { const s = getComputedStyle(document.activeElement); \
           return [s.outlineStyle, s.outlineWidth, s.outlineOffset, s.outlineColor]; })()",
    );
    assert_eq!(
        outline,
        serde_json::json!(["solid", "2px", "2px", LIGHT.rgb("ink")]),
        "{width}"
    );
}

/// AC8: layout at 320, 375 and 1280 px.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_checkbox_layout_at_320px() {
    assert_checkbox_layout(320);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_checkbox_layout_at_375px() {
    assert_checkbox_layout(375);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_checkbox_layout_at_1280px() {
    assert_checkbox_layout(1280);
}

/// AC8: a long item wraps beside the box, which stays on the first line.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn shopping_long_item_wraps_beside_the_box() {
    let long = "Organic heirloom tomatoes, fresh basil leaves, flat leaf parsley, a large jar of olives from the deli \
                counter, two sourdough loaves, a wedge of aged cheddar and a small bag of roasted hazelnuts for the salad";
    assert!(long.len() >= 200);
    let sql = shop_week(47, "Long", None, &[("Produce", &[long])]);
    let h = Opts::new().sql(&sql).width(320).launch();
    h.goto("/2026/47");
    h.expand_all_shops();
    let r = h.js(
        "(() => { const row = document.querySelector('.shop-item'); const b = row.querySelector('input').getBoundingClientRect(); \
           const span = row.querySelector('.shop-item-text'); const s = span.getBoundingClientRect(); \
           const range = document.createRange(); range.selectNodeContents(span); \
           const lefts = [...range.getClientRects()].map(x => x.left); \
           return { top: row.getBoundingClientRect().top, boxTop: b.top, textHeight: s.height, textLeft: s.left, lefts, \
                    noScroll: document.documentElement.scrollWidth <= window.innerWidth }; })()",
    );
    assert!(r["textHeight"].as_f64().unwrap() > 22.0);
    assert!((r["boxTop"].as_f64().unwrap() - (r["top"].as_f64().unwrap() + 11.0)).abs() <= 0.5);
    let text_left = r["textLeft"].as_f64().unwrap();
    let lefts = r["lefts"].as_array().unwrap();
    assert!(lefts.len() > 1);
    for left in lefts {
        let left = left.as_f64().unwrap();
        assert!(
            left >= text_left - 0.5,
            "wraps under the box: {left} < {text_left}"
        );
        assert!(
            (left - text_left).abs() <= 0.5,
            "ragged left edge: {left} vs {text_left}"
        );
    }
    assert_eq!(r["noScroll"], true);
}

/// Full-page PNGs of an open shopping card with some items ticked, at 375 and 1280 px, light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_020() {
    for width in [375, 1280] {
        let h = Opts::new().width(width).launch();
        h.open_monday();
        for text in [GINGER, "200g mixed berries", "2L oat milk"] {
            h.toggle(text);
        }
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture(width, &format!("shopping-ticks-{}", t.scheme));
        }
        h.use_theme(&LIGHT);
    }
}

// ---- Feature 21: keep the screen awake -------------------------------------------------------

const KEEP_AWAKE_KEY: &str = "sous-keep-awake";
/// The narrowest footer width (px) where Theme, the dot and Keep awake fit on one line; pinned in styles.css.
const KEEP_AWAKE_ROW_MIN: f64 = 376.0;

/// Init script: a `navigator.wakeLock` stub. `mode` is "resolve", "reject" or "late" (resolved by
/// `__wakeResolveAll()`); `window.__wake.mode` can change at runtime. Also `__setVisibility`.
fn wake_stub(mode: &str) -> String {
    r#"(() => {
  const w = window.__wake = { mode: "__MODE__", requests: 0, types: [], appReleases: 0, sentinels: [], resolvers: [],
    held() { return this.sentinels.filter((s) => !s.released).length; } };
  const make = (type) => {
    const s = new EventTarget();
    s.released = false;
    s.type = type;
    s.release = () => {
      if (!s.released) { w.appReleases++; s.released = true; s.dispatchEvent(new Event("release")); }
      return Promise.resolve();
    };
    w.sentinels.push(s);
    return s;
  };
  const api = {
    request(type) {
      w.requests++;
      w.types.push(type);
      if (w.mode === "reject") return Promise.reject(new DOMException("denied", "NotAllowedError"));
      if (w.mode === "late") return new Promise((resolve) => w.resolvers.push(() => resolve(make(type))));
      return Promise.resolve(make(type));
    },
  };
  Object.defineProperty(Navigator.prototype, "wakeLock", { configurable: true, get() { return api; } });
  window.__wakeResolveAll = () => w.resolvers.splice(0).forEach((f) => f());
  window.__wakeBrowserRelease = () => w.sentinels.forEach((s) => {
    if (!s.released) { s.released = true; s.dispatchEvent(new Event("release")); }
  });
  window.__setVisibility = (state) => {
    Object.defineProperty(document, "visibilityState", { configurable: true, get: () => state });
    Object.defineProperty(document, "hidden", { configurable: true, get: () => state === "hidden" });
    document.dispatchEvent(new Event("visibilitychange"));
  };
})();"#
        .replace("__MODE__", mode)
}

/// Init script: a browser without the Screen Wake Lock API.
fn no_wake_lock() -> &'static str {
    "delete Navigator.prototype.wakeLock;"
}

/// Init script: `(pointer: coarse)` fixed to `coarse`; one shared `(orientation: landscape)` list that
/// `window.__rotate(bool)` flips and fires `change` on. A reload keeps the device's current orientation.
fn media_stub(coarse: bool, landscape: bool) -> String {
    r#"(() => {
  const real = window.matchMedia.bind(window);
  const saved = sessionStorage.getItem("__landscape");
  let landscape = saved === null ? __LANDSCAPE__ : saved === "true";
  const land = new EventTarget();
  Object.defineProperty(land, "matches", { get: () => landscape });
  land.media = "(orientation: landscape)";
  land.addListener = (f) => land.addEventListener("change", f);
  land.removeListener = (f) => land.removeEventListener("change", f);
  const coarse = { matches: __COARSE__, media: "(pointer: coarse)", onchange: null,
    addEventListener() {}, removeEventListener() {}, addListener() {}, removeListener() {} };
  window.matchMedia = (q) => (q === "(orientation: landscape)" ? land : q === "(pointer: coarse)" ? coarse : real(q));
  window.__rotate = (value) => {
    landscape = value;
    sessionStorage.setItem("__landscape", String(value));
    const e = new Event("change");
    e.matches = value;
    land.dispatchEvent(e);
  };
})();"#
        .replace("__LANDSCAPE__", &landscape.to_string())
        .replace("__COARSE__", &coarse.to_string())
}

fn awake_json(on: bool, orientation: &str) -> String {
    serde_json::json!({ "on": on, "orientation": orientation }).to_string()
}

/// A short pause before asserting that something did NOT happen.
fn settle() {
    std::thread::sleep(Duration::from_millis(300));
}

impl Harness {
    fn wake(&self, expr: &str) -> serde_json::Value {
        self.js(&format!("window.__wake.{expr}"))
    }

    fn wake_requests(&self) -> u64 {
        self.wake("requests").as_u64().unwrap()
    }

    fn wake_held(&self) -> u64 {
        self.wake("held()").as_u64().unwrap()
    }

    fn wake_app_releases(&self) -> u64 {
        self.wake("appReleases").as_u64().unwrap()
    }

    fn wait_requests(&self, n: u64) {
        self.wait_for(&format!("window.__wake.requests === {n}"));
    }

    /// The checked Keep awake option: "on" or "off".
    fn awake(&self) -> String {
        self.js("document.querySelector('input[name=keep-awake]:checked').value")
            .as_str()
            .unwrap()
            .to_string()
    }

    fn wait_awake(&self, value: &str) {
        self.wait_for(&format!(
            "document.querySelector('input[name=keep-awake]:checked')?.value === '{value}'"
        ));
    }

    /// Tap Off or On and wait for it to be checked.
    fn choose_awake(&self, value: &str) {
        self.js(&format!(
            "document.querySelector('input[name=keep-awake][value={value}]').click()"
        ));
        self.wait_awake(value);
    }

    fn stored_awake(&self) -> serde_json::Value {
        self.js(&format!(
            "JSON.parse(localStorage.getItem('{KEEP_AWAKE_KEY}'))"
        ))
    }

    fn stored_awake_raw(&self) -> serde_json::Value {
        self.js(&format!("localStorage.getItem('{KEEP_AWAKE_KEY}')"))
    }

    fn store_awake_raw(&self, raw: &str) {
        self.js(&format!(
            "localStorage.setItem('{KEEP_AWAKE_KEY}', {})",
            serde_json::to_string(raw).unwrap()
        ));
    }

    fn rotate(&self, landscape: bool) {
        self.js(&format!("window.__rotate({landscape})"));
    }

    fn visibility(&self, state: &str) {
        self.js(&format!("window.__setVisibility('{state}')"));
    }

    /// A click on a non-interactive part of the page.
    fn click_page(&self) {
        self.js("document.body.click()");
    }

    /// Reload the day page in `landscape` (the device's orientation) with `stored` in storage.
    fn awake_load(&self, landscape: bool, stored: Option<&str>) {
        self.js(&format!(
            "sessionStorage.setItem('__landscape', '{landscape}')"
        ));
        match stored {
            Some(raw) => self.store_awake_raw(raw),
            None => {
                self.js(&format!("localStorage.removeItem('{KEEP_AWAKE_KEY}')"));
            }
        }
        self.goto("/2026-10-26");
        self.wait_for("document.querySelector('input[name=keep-awake]:checked') !== null");
    }

    fn set_viewport(&self, width: u32) {
        self.tab
            .call_method(SetDeviceMetricsOverride {
                width,
                height: 900,
                device_scale_factor: 1.0,
                mobile: false,
                scale: None,
                screen_width: None,
                screen_height: None,
                position_x: None,
                position_y: None,
                dont_set_visible_size: None,
                screen_orientation: None,
                viewport: None,
                display_feature: None,
                device_posture: None,
            })
            .unwrap();
    }
}

/// A harness on a phone or tablet (`coarse`) or a laptop, with the wake lock stub in `mode`.
fn awake_harness(coarse: bool, landscape: bool, mode: &str) -> Harness {
    let h = Harness::start("", 1280);
    h.add_init_script(&media_stub(coarse, landscape));
    h.add_init_script(&wake_stub(mode));
    h
}

/// AC1: the group, its dot and its place; absent on every other page kind.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_group_only_on_day_pages() {
    let h = Harness::start("", 1280);
    h.add_init_script(&wake_stub("resolve"));
    for path in ["/2026-10-26", "/2026/45"] {
        h.goto(path);
        assert_eq!(h.count(".keep-awake[role=radiogroup]"), 1, "{path}");
        assert_eq!(h.text(".keep-awake-label"), "Keep awake", "{path}");
        assert_eq!(
            h.js("document.querySelector('.keep-awake').getAttribute('aria-labelledby')"),
            "keep-awake-label"
        );
        assert_eq!(h.js("document.getElementById('keep-awake-label') === document.querySelector('.keep-awake-label')"), true);
        assert_eq!(h.texts(".keep-awake-option"), ["Off", "On"], "{path}");
        assert_eq!(
            h.js("[...document.querySelectorAll('input[name=keep-awake]')].map(i => i.type + ':' + i.value)"),
            serde_json::json!(["radio:off", "radio:on"])
        );
        assert_eq!(h.count(".footer-dot"), 1, "{path}");
        assert_eq!(h.text(".footer-dot"), "·");
        assert_eq!(
            h.js("document.querySelector('.footer-dot').getAttribute('aria-hidden')"),
            "true"
        );
        // Theme, the dot, Keep awake, in one row inside the footer, after the household link.
        assert_eq!(
            h.js("(() => { const r = document.querySelector('.footer-row'); \
                  return [r.parentElement.className, ...[...r.children].map(c => c.className)]; })()"),
            serde_json::json!(["footer", "choice theme", "footer-dot", "choice keep-awake"]),
            "{path}"
        );
        assert_eq!(h.count(".footer-row .theme input[name=theme]"), 3);
    }
    assert_eq!(h.count(".day-heading"), 1);

    for path in ["/2026", "/profile", "/2026-02-30", "/2025/53"] {
        h.goto_page(path);
        assert_eq!(
            h.count(".keep-awake, .footer-dot, .footer-row"),
            0,
            "{path}"
        );
        assert_eq!(h.count("input[name=keep-awake]"), 0, "{path}");
        assert_eq!(
            h.js("document.querySelector('.footer .theme').parentElement.className"),
            "footer",
            "{path}"
        );
        assert_eq!(h.count(".footer input[name=theme]"), 3, "{path}");
    }
}

/// AC2: without the API there is no group, no request, and rotation changes nothing.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_absent_without_the_api() {
    let h = Harness::start("", 1280);
    let stored = awake_json(true, "landscape");
    h.store_awake_raw(&stored);
    h.add_init_script(&media_stub(true, true));
    h.add_init_script(no_wake_lock());
    h.goto("/2026-10-26");
    assert_eq!(h.js("'wakeLock' in navigator"), false);
    assert_eq!(h.count(".keep-awake, .footer-dot, .footer-row"), 0);
    assert_eq!(
        h.js("document.querySelector('.footer .theme').parentElement.className"),
        "footer"
    );
    assert_eq!(h.count(".footer input[name=theme]"), 3);
    h.rotate(false);
    h.rotate(true);
    settle();
    assert_eq!(h.stored_awake_raw(), serde_json::json!(stored));
}

/// AC3: the load state on a touch device, with nothing stored, a matching tap and a mismatching one.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_touch_load_follows_orientation() {
    let h = awake_harness(true, true, "resolve");

    // Nothing stored.
    h.awake_load(true, None);
    assert_eq!(h.awake(), "on");
    h.wait_requests(1);
    assert_eq!(h.wake("types"), serde_json::json!(["screen"]));
    h.wait_for("window.__wake.held() === 1");
    h.awake_load(false, None);
    assert_eq!(h.awake(), "off");
    settle();
    assert_eq!(h.wake_requests(), 0);
    // Loading changes nothing in storage.
    assert_eq!(h.stored_awake_raw(), serde_json::Value::Null);

    // A tap made in this orientation holds.
    h.awake_load(true, Some(&awake_json(false, "landscape")));
    assert_eq!(h.awake(), "off");
    settle();
    assert_eq!(h.wake_requests(), 0);
    h.awake_load(false, Some(&awake_json(true, "portrait")));
    assert_eq!(h.awake(), "on");
    h.wait_requests(1);
    assert_eq!(h.wake_held(), 1);

    // A tap made in the other orientation is ignored, and stays stored.
    let stale = awake_json(false, "portrait");
    h.awake_load(true, Some(&stale));
    assert_eq!(h.awake(), "on");
    h.wait_requests(1);
    assert_eq!(h.stored_awake_raw(), serde_json::json!(stale));
    h.awake_load(false, Some(&awake_json(true, "landscape")));
    assert_eq!(h.awake(), "off");
    settle();
    assert_eq!(h.wake_requests(), 0);
}

/// AC4: a rotation sets the choice, takes or drops the lock, and clears the stored tap without moving focus.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_rotation_switches_and_clears_the_tap() {
    let h = awake_harness(true, false, "resolve");
    h.awake_load(false, Some(&awake_json(false, "portrait")));
    assert_eq!(h.awake(), "off");
    h.js("(() => { const i = document.querySelector('input[name=keep-awake][value=off]'); i.focus(); window.__focused = i; })()");
    assert_eq!(h.js("document.activeElement === window.__focused"), true);

    h.rotate(true);
    h.wait_awake("on");
    h.wait_requests(1);
    h.wait_for("window.__wake.held() === 1");
    assert_eq!(h.stored_awake_raw(), serde_json::Value::Null);
    assert_eq!(h.js("document.activeElement === window.__focused"), true);

    h.store_awake_raw(&awake_json(true, "landscape"));
    h.rotate(false);
    h.wait_awake("off");
    h.wait_for("window.__wake.appReleases === 1");
    assert_eq!(h.wake_held(), 0);
    assert_eq!(h.stored_awake_raw(), serde_json::Value::Null);
    assert_eq!(h.js("document.activeElement === window.__focused"), true);
}

/// AC5: on a touch device a tap holds across reloads and pages, until the next rotation.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_touch_tap_holds_until_rotation() {
    let h = awake_harness(true, true, "resolve");
    h.awake_load(true, None);
    h.wait_for("window.__wake.held() === 1");
    h.choose_awake("off");
    h.wait_for("window.__wake.held() === 0");
    assert_eq!(h.wake_app_releases(), 1);
    assert_eq!(
        h.stored_awake(),
        serde_json::json!({ "on": false, "orientation": "landscape" })
    );
    h.goto("/2026-10-26");
    assert_eq!(h.awake(), "off");
    h.goto("/2026-10-27");
    assert_eq!(h.awake(), "off");
    settle();
    assert_eq!(h.wake_requests(), 0);
    h.rotate(false);
    h.rotate(true);
    h.wait_awake("on");
    h.wait_requests(1);
    assert_eq!(h.stored_awake_raw(), serde_json::Value::Null);

    // The other round: a tap on On in portrait.
    h.awake_load(false, None);
    assert_eq!(h.awake(), "off");
    h.choose_awake("on");
    h.wait_requests(1);
    h.wait_for("window.__wake.held() === 1");
    assert_eq!(
        h.stored_awake(),
        serde_json::json!({ "on": true, "orientation": "portrait" })
    );
    h.goto("/2026-10-26");
    assert_eq!(h.awake(), "on");
    h.wait_requests(1);
    h.rotate(true);
    h.rotate(false);
    h.wait_awake("off");
    assert_eq!(h.stored_awake_raw(), serde_json::Value::Null);
}

/// AC6: on a desktop the stored choice rules, whatever the orientation.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_desktop_uses_the_stored_choice() {
    let h = awake_harness(false, true, "resolve");
    for landscape in [true, false] {
        h.awake_load(landscape, None);
        assert_eq!(h.awake(), "off");
    }
    settle();
    assert_eq!(h.wake_requests(), 0);

    let stored = awake_json(true, "portrait");
    for landscape in [true, false] {
        h.awake_load(landscape, Some(&stored));
        assert_eq!(h.awake(), "on", "landscape={landscape}");
        h.wait_requests(1);
    }
    h.rotate(true);
    h.rotate(false);
    settle();
    assert_eq!(h.awake(), "on");
    assert_eq!(h.wake_requests(), 1);
    assert_eq!(h.stored_awake_raw(), serde_json::json!(stored));

    // A tap survives a reload, in the other orientation too.
    h.awake_load(true, None);
    h.choose_awake("on");
    assert_eq!(
        h.stored_awake(),
        serde_json::json!({ "on": true, "orientation": "landscape" })
    );
    h.rotate(false);
    h.goto("/2026-10-26");
    assert_eq!(h.awake(), "on");

    // The default: real headless Chrome has a fine pointer.
    let h = Harness::start("", 1280);
    h.add_init_script(&wake_stub("resolve"));
    h.goto("/2026-10-26");
    assert_eq!(h.js("matchMedia('(pointer: coarse)').matches"), false);
    assert_eq!(h.awake(), "off");
    settle();
    assert_eq!(h.wake_requests(), 0);
}

/// AC7: a lock the browser released is asked for again when the page is visible, with On only.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_reacquires_when_visible() {
    let h = awake_harness(true, true, "resolve");
    h.awake_load(true, None);
    h.wait_for("window.__wake.held() === 1");
    h.js("window.__wakeBrowserRelease()");
    h.visibility("hidden");
    settle();
    assert_eq!(h.wake_requests(), 1);
    assert_eq!(h.wake_held(), 0);
    h.visibility("visible");
    h.wait_requests(2);
    h.wait_for("window.__wake.held() === 1");

    h.awake_load(false, None);
    assert_eq!(h.awake(), "off");
    h.visibility("hidden");
    h.visibility("visible");
    settle();
    assert_eq!(h.wake_requests(), 0);
}

/// AC8: a refused request shows and logs nothing, and the next visibility change or click asks again.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_rejected_requests_retry_quietly() {
    let h = Harness::start("", 1280);
    h.add_init_script(ERROR_RECORDER);
    h.add_init_script(&media_stub(true, true));
    h.add_init_script(&wake_stub("reject"));
    h.awake_load(true, None);
    h.wait_requests(1);
    settle();
    assert_eq!(h.awake(), "on");
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));
    h.visibility("hidden");
    h.visibility("visible");
    h.wait_requests(2);
    h.click_page();
    h.wait_requests(3);
    assert_eq!(h.awake(), "on");

    // Granted at last: a click while held, or with Off, asks for nothing.
    h.js("window.__wake.mode = 'resolve'");
    h.click_page();
    h.wait_requests(4);
    h.wait_for("window.__wake.held() === 1");
    h.click_page();
    settle();
    assert_eq!(h.wake_requests(), 4);
    h.choose_awake("off");
    h.wait_for("window.__wake.held() === 0");
    h.click_page();
    h.visibility("hidden");
    h.visibility("visible");
    settle();
    assert_eq!(h.wake_requests(), 4);
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));
}

/// AC8: one request at a time; a sentinel that arrives after Off is released.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_requests_never_overlap() {
    let h = awake_harness(true, true, "late");
    h.awake_load(true, None);
    h.wait_requests(1);
    h.visibility("visible");
    h.click_page();
    h.rotate(false);
    h.rotate(true);
    h.click_page();
    settle();
    assert_eq!(h.awake(), "on");
    assert_eq!(h.wake_requests(), 1);
    h.js("window.__wakeResolveAll()");
    h.wait_for("window.__wake.held() === 1");
    assert_eq!(h.wake_requests(), 1);

    // Off while the request is in flight: the sentinel is released on arrival.
    h.awake_load(true, None);
    h.wait_requests(1);
    h.choose_awake("off");
    h.js("window.__wakeResolveAll()");
    h.wait_for("window.__wake.appReleases === 1");
    assert_eq!(h.wake_held(), 0);
    settle();
    assert_eq!(h.wake_requests(), 1);
}

/// AC9: unreadable storage, and malformed stored values.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_survives_broken_storage() {
    // (a) Every storage access throws: choices and rotations still apply to the open page.
    let h = Harness::start("", 1280);
    h.add_init_script(&format!(
        "{ERROR_RECORDER} Object.defineProperty(window, 'localStorage', \
         {{ configurable: true, get() {{ throw new Error('denied'); }} }});"
    ));
    h.add_init_script(&media_stub(true, true));
    h.add_init_script(&wake_stub("resolve"));
    h.goto("/2026-10-26");
    assert_eq!(
        h.js("(() => { try { window.localStorage; return false; } catch (e) { return true; } })()"),
        true
    );
    assert_eq!(h.awake(), "on");
    h.wait_for("window.__wake.held() === 1");
    h.choose_awake("off");
    h.wait_for("window.__wake.held() === 0");
    h.choose_awake("on");
    h.wait_for("window.__wake.held() === 1");
    h.rotate(false);
    h.wait_awake("off");
    h.wait_for("window.__wake.held() === 0");
    h.rotate(true);
    h.wait_awake("on");
    h.wait_for("window.__wake.held() === 1");
    assert_eq!(h.js("window.__errors"), serde_json::json!([]));

    // (b) Malformed values count as nothing stored, are left alone on load, and the next tap replaces them.
    let junk = [
        "{not json",
        "[]",
        "\"on\"",
        "{\"on\":\"yes\",\"orientation\":\"landscape\"}",
        "{\"on\":true}",
        "{\"on\":true,\"orientation\":\"sideways\"}",
    ];
    for (coarse, nothing, tap, tapped) in [(true, "on", "off", false), (false, "off", "on", true)] {
        let h = awake_harness(coarse, true, "resolve");
        h.add_init_script(ERROR_RECORDER);
        for raw in junk {
            h.awake_load(true, Some(raw));
            assert_eq!(h.awake(), nothing, "coarse={coarse} {raw}");
            assert_eq!(h.stored_awake_raw(), serde_json::json!(raw));
            h.choose_awake(tap);
            assert_eq!(
                h.stored_awake(),
                serde_json::json!({ "on": tapped, "orientation": "landscape" }),
                "coarse={coarse} {raw}"
            );
        }
        assert_eq!(h.js("window.__errors"), serde_json::json!([]));
    }
}

/// AC10: choosing, rotating and taking or dropping the lock send nothing to the server.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_makes_no_request() {
    let h = awake_harness(true, true, "resolve");
    h.add_init_script(
        "(() => { window.__net = 0; \
         const f = window.fetch; window.fetch = function (...a) { if (a[0] !== '/api/members') window.__net++; return f.apply(this, a); }; \
         const o = XMLHttpRequest.prototype.open; \
         XMLHttpRequest.prototype.open = function (...a) { window.__net++; return o.apply(this, a); }; \
         if (navigator.sendBeacon) { const b = navigator.sendBeacon; \
           navigator.sendBeacon = function (...a) { window.__net++; return b.apply(this, a); }; } })();",
    );
    h.awake_load(true, None);
    h.wait_for("window.__wake.held() === 1");
    // The member selector's own list request (feature 22) has finished before the baseline.
    h.wait_for(
        "document.querySelector('.member-introduce, .member-greeting, .member-retry') !== null",
    );
    let before = h.requested_urls().len();
    h.choose_awake("off");
    h.choose_awake("on");
    h.rotate(false);
    h.wait_awake("off");
    h.rotate(true);
    h.wait_awake("on");
    h.js("window.__wakeBrowserRelease()");
    h.visibility("hidden");
    h.visibility("visible");
    h.click_page();
    h.wait_for("window.__wake.held() === 1");
    settle();
    assert_eq!(h.requested_urls().len(), before);
    assert_eq!(h.js("window.__net"), 0);
}

const AWAKE_LABEL_PROPS: [&str; 6] = [
    "fontSize",
    "lineHeight",
    "fontWeight",
    "letterSpacing",
    "textTransform",
    "color",
];
const AWAKE_OPTION_PROPS: [&str; 8] = [
    "fontSize",
    "lineHeight",
    "color",
    "textDecorationLine",
    "textDecorationStyle",
    "textDecorationThickness",
    "textUnderlineOffset",
    "textDecorationColor",
];

/// AC11: the group looks and behaves like the Theme group, in both themes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_matches_the_theme_toggle() {
    use headless_chrome::browser::tab::point::Point;
    let h = Harness::start("", 1280);
    h.add_init_script(&wake_stub("resolve"));
    h.goto("/2026-10-26");
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let what = t.scheme;
        assert_eq!(
            h.styles(".keep-awake-label", &AWAKE_LABEL_PROPS),
            h.styles(".theme-label", &AWAKE_LABEL_PROPS),
            "{what} label"
        );
        for (awake, theme, ink) in [
            (
                ".keep-awake-option input:checked + span",
                ".theme-option input:checked + span",
                "ink",
            ),
            (
                ".keep-awake-option input:not(:checked) + span",
                ".theme-option input:not(:checked) + span",
                "ink-muted",
            ),
        ] {
            let styles = h.styles(awake, &AWAKE_OPTION_PROPS);
            assert_eq!(
                styles,
                h.styles(theme, &AWAKE_OPTION_PROPS),
                "{what} {awake}"
            );
            assert_eq!(styles[2], t.rgb(ink), "{what} {awake}");
        }
        let chosen = h.styles(
            ".keep-awake-option input:checked + span",
            &AWAKE_OPTION_PROPS,
        );
        assert_eq!(
            chosen[3..7],
            ["underline", "solid", "1.5px", "5px"],
            "{what}"
        );

        // Hover turns an unchosen option to ink.
        h.tab
            .find_element("input[name=keep-awake][value=on]")
            .unwrap()
            .move_mouse_over()
            .unwrap();
        assert_eq!(
            h.styles(".keep-awake-option input[value=on] + span", &["color"]),
            [t.rgb("ink")],
            "{what} hover"
        );
        h.tab.move_mouse_to_point(Point { x: 2.0, y: 2.0 }).unwrap();

        // Keyboard focus: the standard 2px outline at a 2px offset, on the span.
        h.tab_to("input[name=keep-awake]");
        assert_eq!(
            h.js(
                "(() => { const s = getComputedStyle(document.activeElement.nextElementSibling); \
                  return [s.outlineStyle, s.outlineWidth, s.outlineColor, s.outlineOffset]; })()"
            ),
            serde_json::json!(["solid", "2px", t.rgb("ink"), "2px"]),
            "{what} focus"
        );
    }
    // Arrow keys move between the options.
    assert_eq!(h.awake(), "off");
    h.press("ArrowRight");
    h.wait_awake("on");
    h.wait_for("window.__wake.held() === 1");
}

/// The width of Theme, the dot and Keep awake side by side, plus the two 16px gaps, with Jost loaded.
fn measure_row_min(h: &Harness) -> f64 {
    h.wait_for("document.fonts.status === 'loaded' && document.fonts.check('14px Jost')");
    h.js(
        "(() => { const w = (s) => document.querySelector(s).getBoundingClientRect().width; \
         return w('.theme') + w('.footer-dot') + w('.keep-awake') + 32; })()",
    )
    .as_f64()
    .unwrap()
}

/// The footer's rectangles, for the layout checks.
fn footer_layout(h: &Harness) -> serde_json::Value {
    h.js(
        "(() => { const r = (s) => { const b = document.querySelector(s).getBoundingClientRect(); \
           return { left: b.left, right: b.right, top: b.top, bottom: b.bottom }; }; \
         return { footer: r('.footer'), theme: r('.theme'), awake: r('.keep-awake'), dot: r('.footer-dot'), \
           dotDisplay: getComputedStyle(document.querySelector('.footer-dot')).display, \
           noScroll: document.documentElement.scrollWidth <= window.innerWidth }; })()",
    )
}

fn edge(l: &serde_json::Value, name: &str, side: &str) -> f64 {
    l[name][side].as_f64().unwrap()
}

/// AC11: one line from the pinned footer width, two lines without the dot below it, nothing overflowing.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn keep_awake_layout_follows_the_breakpoint() {
    let h = Harness::start("", 1280);
    h.add_init_script(&wake_stub("resolve"));
    h.goto("/2026-10-26");
    let measured = measure_row_min(&h);
    assert_eq!(measured.ceil(), KEEP_AWAKE_ROW_MIN, "measured {measured}");
    let b = KEEP_AWAKE_ROW_MIN;

    // 1280px: one line.
    let l = footer_layout(&h);
    assert!((edge(&l, "theme", "top") - edge(&l, "awake", "top")).abs() <= 1.0);
    assert_ne!(l["dotDisplay"], "none");

    // The viewport that gives the footer `width`: the difference is the column's padding.
    h.set_viewport(375);
    let footer = footer_layout(&h);
    let diff = 375.0 - (edge(&footer, "footer", "right") - edge(&footer, "footer", "left"));
    let at = |width: f64| {
        h.set_viewport((width + diff) as u32);
        let l = footer_layout(&h);
        let got = edge(&l, "footer", "right") - edge(&l, "footer", "left");
        assert!((got - width).abs() < 0.01, "footer {got} for {width}");
        l
    };
    for width in [b + 1.0, b] {
        let l = at(width);
        let what = format!("footer {width}");
        assert!(
            (edge(&l, "theme", "top") - edge(&l, "awake", "top")).abs() <= 1.0,
            "{what} one line"
        );
        assert_ne!(l["dotDisplay"], "none", "{what}");
        assert!(
            (edge(&l, "dot", "left") - edge(&l, "theme", "right") - 16.0).abs() <= 0.5,
            "{what} dot gap left"
        );
        assert!(
            (edge(&l, "awake", "left") - edge(&l, "dot", "right") - 16.0).abs() <= 0.5,
            "{what} dot gap right"
        );
        let left = edge(&l, "theme", "left") - edge(&l, "footer", "left");
        let right = edge(&l, "footer", "right") - edge(&l, "awake", "right");
        assert!((left - right).abs() <= 1.0, "{what} centred {left} {right}");
        assert_eq!(l["noScroll"], true, "{what}");
    }
    let l = at(b - 1.0);
    assert_eq!(l["dotDisplay"], "none");
    assert!(
        (edge(&l, "awake", "top") - edge(&l, "theme", "bottom") - 16.0).abs() <= 0.5,
        "two lines, 16px apart"
    );
    let middle = (edge(&l, "footer", "left") + edge(&l, "footer", "right")) / 2.0;
    for name in ["theme", "awake"] {
        let centre = (edge(&l, name, "left") + edge(&l, name, "right")) / 2.0;
        assert!((centre - middle).abs() <= 0.5, "{name} centred");
    }

    // Phone widths: stacked, nothing overflows.
    for width in [375, 320] {
        h.set_viewport(width);
        let l = footer_layout(&h);
        assert_eq!(l["noScroll"], true, "{width}");
        assert_eq!(l["dotDisplay"], "none", "{width}");
        for name in ["theme", "awake"] {
            assert!(
                edge(&l, name, "left") >= edge(&l, "footer", "left") - 0.01,
                "{width} {name}"
            );
            assert!(
                edge(&l, name, "right") <= edge(&l, "footer", "right") + 0.01,
                "{width} {name}"
            );
        }
    }
}

/// Full-page PNGs of a day page's footer with Keep awake, at 375 and 1280 px, light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_021() {
    for width in [375, 1280] {
        let h = Opts::new().width(width).launch();
        h.add_init_script(&wake_stub("resolve"));
        h.goto("/2026-10-26");
        h.choose_awake("on");
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture(width, &format!("keep-awake-{}", t.scheme));
        }
        h.use_theme(&LIGHT);
    }
}

// ---- Feature 22: household members -------------------------------------------------------------

const ANA: &str = "000000c1-0000-4000-8000-000000000001";
const BEN: &str = "000000c1-0000-4000-8000-000000000002";
const LONG_ID: &str = "000000c1-0000-4000-8000-000000000003";

/// Exactly 80 scalar values with no spaces, so wrapping is forced.
fn long_member_name() -> String {
    format!("{}Ann", "Maximilian-".repeat(7))
}

fn member_row(id: &str, name: &str) -> String {
    format!(
        "INSERT INTO household_members (id, display_name, name_key) VALUES ('{id}', '{name}', '{}');\n",
        name.to_lowercase()
    )
}

/// Ana and Ben.
fn members_sql() -> String {
    member_row(ANA, "Ana") + &member_row(BEN, "Ben")
}

const CHIARA: &str = "000000c1-0000-4000-8000-000000000004";

/// Chiara, Ben and Ana, inserted in reverse: the list sorts by name, so the page shows Ana, Ben, Chiara.
fn members_three_sql() -> String {
    member_row(CHIARA, "Chiara") + &member_row(BEN, "Ben") + &member_row(ANA, "Ana")
}

/// Ana, Ben and the 80-character name.
fn members_with_long_sql() -> String {
    members_sql() + &member_row(LONG_ID, &long_member_name())
}

/// Makes `/api/members` POSTs wait until `window.__release()` is called.
const HOLD_POST: &str = "(() => { const f = window.fetch; window.__hold = false; \
    window.fetch = function (u, o) { \
      if (window.__hold && o && o.method === 'POST') { \
        return new Promise((resolve) => { window.__release = () => resolve(f.call(window, u, o)); }); } \
      return f.apply(this, arguments); }; })();";

/// Makes the first member-list request fail with a 503.
const FAIL_FIRST_LIST: &str = "(() => { window.__fail = 1; const f = window.fetch; \
    window.fetch = function (u, o) { \
      if (u === '/api/members' && !(o && o.method) && window.__fail > 0) { \
        window.__fail--; return Promise.resolve(new Response('{}', { status: 503 })); } \
      return f.apply(this, arguments); }; })();";

/// Records every fetch and XHR (method, URL, body) in session storage, which survives page loads.
const RECORD_REQUESTS: &str = "(() => { \
    const log = (s) => { const l = JSON.parse(sessionStorage.getItem('sent') || '[]'); l.push(s); \
      sessionStorage.setItem('sent', JSON.stringify(l)); }; \
    const f = window.fetch; \
    window.fetch = function (u, o) { log(((o && o.method) || 'GET') + ' ' + u + ' ' + ((o && o.body) || '')); \
      return f.apply(this, arguments); }; \
    const open = XMLHttpRequest.prototype.open; \
    XMLHttpRequest.prototype.open = function (m, u) { log(m + ' ' + u); return open.apply(this, arguments); }; \
    const send = XMLHttpRequest.prototype.send; \
    XMLHttpRequest.prototype.send = function (b) { log('XHR body ' + b); return send.apply(this, arguments); }; })();";

/// Reading or writing the member key throws, as unavailable storage does.
const BROKEN_MEMBER_STORAGE: &str = "(() => { for (const m of ['getItem', 'setItem', 'removeItem']) { \
    const o = Storage.prototype[m]; \
    Storage.prototype[m] = function (k, v) { \
      if (k === 'sous-member') throw new Error('storage unavailable'); return o.call(this, k, v); }; } })();";

impl Harness {
    /// Wait until the selector has either its link, its greeting or its load error.
    fn member_ready(&self) {
        self.wait_for(
            "document.querySelector('.member-introduce, .member-greeting, .member-retry') !== null",
        );
    }

    fn member_status(&self) -> String {
        self.text(".member-status")
    }

    /// The greeting line's text, e.g. "Hi, Ana! Not you?".
    fn member_greeting(&self) -> String {
        self.text(".member-greeting")
    }

    fn stored_member(&self) -> serde_json::Value {
        self.js("localStorage.getItem('sous-member')")
    }

    fn active_class(&self) -> String {
        self.js("document.activeElement.className")
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    /// Open the form ("Not you?" when someone is chosen, else "Introduce yourself") and wait for the field to take focus.
    fn open_member_form(&self) {
        // Clicked from the page: a real click after a CDP Escape key press finds no node in this driver.
        if self.count(".member-change") > 0 {
            self.js("document.querySelector('.member-change').click()");
        } else if self.count(".member-introduce") > 0 {
            self.js("document.querySelector('.member-introduce').click()");
        } else {
            // The form is already open: put the cursor in its field.
            self.js("document.getElementById('member-name').focus()");
        }
        self.wait_for("document.activeElement === document.getElementById('member-name')");
    }

    /// Open the form, then type `name` into the field.
    fn type_member_name(&self, name: &str) {
        self.open_member_form();
        self.tab.type_str(name).unwrap();
        self.wait_for(&format!(
            "document.getElementById('member-name').value === {}",
            serde_json::to_string(name).unwrap()
        ));
    }

    /// The suggestion rows' texts in DOM order (the best match first).
    fn options(&self) -> Vec<String> {
        self.texts(".member-option")
    }

    /// Wait until the suggestion rows read exactly `names` in DOM order (none: no list).
    fn wait_options(&self, names: &[&str]) {
        self.wait_for(&format!(
            "JSON.stringify([...document.querySelectorAll('.member-option')].map(o => o.textContent)) === {}",
            serde_json::to_string(&serde_json::to_string(names).unwrap()).unwrap()
        ));
    }

    /// The field's `aria-activedescendant`, or null when absent.
    fn active_option(&self) -> serde_json::Value {
        self.js("document.getElementById('member-name').getAttribute('aria-activedescendant')")
    }

    /// The text of the active row (`aria-selected=true`), or null.
    fn selected_option(&self) -> serde_json::Value {
        self.js(
            "(() => { const o = document.querySelector('.member-option[aria-selected=true]'); \
                 return o === null ? null : o.textContent; })()",
        )
    }

    /// Choose the household member `name` the way a person does: type it and click its suggestion.
    fn choose_member(&self, name: &str) {
        self.type_member_name(name);
        self.wait_for(&format!(
            "[...document.querySelectorAll('.member-option')].some(o => o.textContent === {})",
            serde_json::to_string(name).unwrap()
        ));
        self.js(&format!(
            "[...document.querySelectorAll('.member-option')].find(o => o.textContent === {}).click()",
            serde_json::to_string(name).unwrap()
        ));
        self.wait_using(name);
    }

    /// The server's list, as `(id, displayName)` pairs.
    fn server_members(&self) -> Vec<(String, String)> {
        let body: serde_json::Value =
            serde_json::from_str(&self.fetch_text("/api/members")).unwrap();
        body["members"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| {
                (
                    m["id"].as_str().unwrap().to_string(),
                    m["displayName"].as_str().unwrap().to_string(),
                )
            })
            .collect()
    }

    fn wait_using(&self, name: &str) {
        self.wait_for(&format!(
            "document.querySelector('.member-greeting .member-name') !== null \
             && document.querySelector('.member-greeting .member-name').textContent === {}",
            serde_json::to_string(name).unwrap()
        ));
    }
}

impl Harness {
    /// How many elements whose own text contains "Hi, " are actually visible.
    fn visible_using_count(&self) -> u64 {
        self.js("[...document.querySelectorAll('.member *')].filter(e => \
                 [...e.childNodes].some(n => n.nodeType === 3 && n.textContent.includes('Hi, ')) \
                 && (r => r.width > 1 && r.height > 1)(e.getBoundingClientRect())).length")
            .as_u64()
            .unwrap()
    }
}

/// The selection announcement is read out, not shown: the name appears once on screen.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selection_announcement_is_not_shown_twice() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.choose_member("Ana");
    assert_eq!(h.visible_using_count(), 1);
    assert_eq!(h.member_status(), "Hi, Ana!");
    assert_eq!(
        h.js("document.querySelector('.member-status').getAttribute('role')"),
        "status"
    );

    h.type_member_name("Cleo");
    h.press("Enter");
    h.wait_using("Cleo");
    assert_eq!(h.visible_using_count(), 1);
    assert_eq!(h.member_status(), "Hi, Cleo!");
}

/// (a) Cancel closes the form, clears the field and message, and focuses "Introduce yourself".
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_cancel_closes_the_form() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.type_member_name("Cleo");
    assert_eq!(h.texts(".member-form button"), ["Add", "Cancel"]);
    // A failed add (this router has no write configuration) leaves a message: Cancel clears it with the form.
    h.click(".member-add");
    h.wait_for("document.querySelector('.member-status').textContent !== ''");
    h.wait_for("document.querySelector('.member-cancel').disabled === false");
    h.click(".member-cancel");
    h.wait_for("document.querySelector('.member-form') === null");
    assert_eq!(h.member_status(), "");
    assert!(h.active_class().contains("member-introduce"));
    assert_eq!(h.texts(".member-introduce"), ["Introduce yourself"]);
    assert_eq!(h.stored_member(), serde_json::Value::Null);
    // Opening it again starts empty.
    h.click(".member-introduce");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
}

/// (b) Escape in the field does the same, and does nothing while a request is in flight.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_escape_closes_the_form() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.type_member_name("Dara");
    h.press("Escape");
    h.wait_for("document.querySelector('.member-form') === null");
    assert!(h.active_class().contains("member-introduce"));
    // (A real click after a CDP Escape key press finds no node in this driver; click from the page.)
    h.js("document.querySelector('.member-introduce').click()");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
}

/// (c) An empty list leaves no list and no text in its place.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_empty_list_shows_no_placeholder() {
    let h = Opts::new().mcp().path("/2026-10-28").launch();
    h.member_ready();
    assert_eq!(
        h.count(".member-empty, .member-suggestions, .member-form"),
        0
    );
    assert_eq!(
        h.js("document.querySelector('.member').textContent.includes('No one')"),
        false
    );
    assert_eq!(h.texts(".member-introduce"), ["Introduce yourself"]);
}

/// (d) The selected state greets by name and "Not you?" opens the form.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selected_state_greets_and_offers_not_you() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.choose_member("Ana");
    assert_eq!(h.member_greeting(), "Hi, Ana! Not you?");
    assert_eq!(h.texts(".member-change"), ["Not you?"]);
    assert_eq!(
        h.js("document.querySelector('.member').textContent.includes('Using Sous as')"),
        false
    );
    h.click(".member-change");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    assert_eq!(h.count(".member-choice, .member-group"), 0);
}

/// Footer children of every page kind: the selector is after the Household link and before the theme row,
/// and first on the household page.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selector_is_in_every_footer_and_empty_state_reads_right() {
    let h = Opts::new().mcp().path("/2026-10-28").launch();
    h.member_ready();
    // Empty list: the words, one live region that is empty, the page still works with no selection.
    assert_eq!(h.texts(".member-introduce"), ["Introduce yourself"]);
    assert_eq!(h.count(".member-suggestions, .member-form"), 0);
    assert_eq!(h.member_status(), "");
    assert_eq!(h.stored_member(), serde_json::Value::Null);
    assert_eq!(h.heading(), "Wednesday, October 28");
    h.step_day("Next day", "/2026-10-29");
    h.member_ready();
    assert_eq!(h.texts(".member-introduce"), ["Introduce yourself"]);

    for path in [
        "/2026/44",
        "/2026-10-28",
        "/",
        "/2026",
        "/2026/54",
        "/2025/53",
        "/2026-02-30",
    ] {
        h.goto_page(path);
        h.member_ready();
        assert_eq!(h.count(".member"), 1, "{path}");
        assert_eq!(
            h.js("(() => { const f = document.querySelector('.footer'); const m = f.querySelector('.member'); \
                  return m.tagName === 'SECTION' && m.getAttribute('aria-label') === 'Household member' \
                    && f.children[0].matches('a.footer-link') && f.children[1] === m \
                    && (f.children[2].classList.contains('theme') || f.children[2].classList.contains('footer-row')) \
                    && f.children.length === 3; })()"),
            true,
            "{path}"
        );
    }

    // The household page: first in the footer, before the theme toggle.
    h.goto_page("/profile");
    h.member_ready();
    assert_eq!(h.count(".member"), 1);
    assert_eq!(
        h.js("(() => { const f = document.querySelector('.footer'); \
              return f.children[0].matches('section.member') && f.children[1].classList.contains('theme') \
                && f.children.length === 2; })()"),
        true
    );
    assert_eq!(h.count("a.footer-link"), 0);

    // A page whose database is down: the selector is still in its place, with its load error.
    let h = Opts::new().db(Db::ClosedPool).path("/2026/44").launch();
    h.member_ready();
    assert_eq!(h.count(".member"), 1);
    assert_eq!(
        h.js("(() => { const f = document.querySelector('.footer'); \
              return f.children[0].matches('a.footer-link') && f.children[1].matches('section.member'); })()"),
        true
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_choice_by_keyboard_persists_without_navigation() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    // The live region is mounted, empty and polite before any action.
    assert_eq!(
        h.count("section.member > div.member-status[role=status]"),
        1
    );
    assert_eq!(h.member_status(), "");
    assert_eq!(
        h.js("document.querySelector('.member-status').hasAttribute('aria-live')"),
        false
    );
    assert_eq!(h.count(".member-empty"), 0);
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
    assert_eq!(h.stored_member(), serde_json::Value::Null);

    h.js("window.__marker = 'alive'");
    let url = h.js("location.href");
    // The keyboard alone: open the form, type, pick the suggestion with the arrow and Enter.
    h.tab_to(".member-introduce");
    h.press("Enter");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana"]);
    h.press("ArrowUp");
    h.wait_for("document.getElementById('member-name').hasAttribute('aria-activedescendant')");
    h.press("Enter");
    h.wait_using("Ana");
    assert_eq!(h.member_greeting(), "Hi, Ana! Not you?");
    assert_eq!(h.member_status(), "Hi, Ana!");
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
    assert_eq!(h.js("location.href"), url);
    assert_eq!(h.js("window.__marker"), "alive");
    assert!(h.active_class().contains("member-change"));
    assert_eq!(h.count(".member-introduce, .member-form"), 0);

    // "Not you?" opens the form with the field focused; Ana stays chosen until Ben is.
    h.press("Enter");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
    h.tab.type_str("be").unwrap();
    h.wait_options(&["Ben"]);
    h.press("ArrowUp");
    h.wait_for("document.getElementById('member-name').hasAttribute('aria-activedescendant')");
    h.press("Enter");
    h.wait_using("Ben");
    assert_eq!(h.stored_member(), serde_json::json!(BEN));
    assert_eq!(h.member_status(), "Hi, Ben!");
    assert_eq!(h.js("window.__marker"), "alive");
    assert_eq!(h.pathname(), "/2026-10-28");

    // A reload keeps the choice; cleared storage (a fresh browser) has none.
    h.goto_page("/2026-10-28");
    h.wait_using("Ben");
    assert_eq!(h.member_status(), "");
    h.js("localStorage.removeItem('sous-member')");
    h.goto_page("/2026-10-28");
    h.member_ready();
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_introduction_selects_the_new_member() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.js("window.__marker = 'alive'");
    h.type_member_name("  Cleo ");
    assert_eq!(h.count(".member-introduce"), 0);
    assert_eq!(h.texts(".member-field-label"), ["Your name"]);
    assert_eq!(
        h.js("document.querySelector('.member-field-label').htmlFor"),
        "member-name"
    );
    assert_eq!(h.texts(".member-form button[type=submit]"), ["Add"]);
    // Enter submits.
    h.press("Enter");
    h.wait_using("Cleo");
    assert_eq!(h.member_greeting(), "Hi, Cleo! Not you?");
    assert_eq!(h.member_status(), "Hi, Cleo!");
    assert_eq!(h.count(".member-form"), 0);
    assert!(h.active_class().contains("member-change"));
    let members = h.server_members();
    assert_eq!(members.len(), 3);
    let cleo = members
        .iter()
        .find(|(_, n)| n == "Cleo")
        .expect("Cleo stored");
    assert_eq!(h.stored_member(), serde_json::json!(cleo.0));
    assert_eq!(h.pathname(), "/2026-10-28");
    assert_eq!(h.js("window.__marker"), "alive");

    // The new member is in the local list (suggested like anyone), and the field starts empty next time.
    h.open_member_form();
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    h.tab.type_str("cleo").unwrap();
    h.wait_options(&["Cleo"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_existing_name_chooses_the_member() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    // (a) Ana is on the page's list: "ana" + Add chooses her, with no message and no new member.
    h.type_member_name("ana");
    h.click(".member-add");
    h.wait_using("Ana");
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
    assert_eq!(h.member_status(), "Hi, Ana!");
    assert_eq!(h.count(".member-form, .member-taken"), 0);
    assert_eq!(
        h.js("document.querySelector('.member').textContent.includes('already in use')"),
        false
    );
    assert!(h.active_class().contains("member-change"));
    assert_eq!(h.server_members().len(), 2);

    // (b) A member the page's list has not seen: the 409 body names them, and Add chooses them.
    h.js(
        "fetch('/api/members', { method: 'POST', headers: { 'Content-Type': 'application/json' }, \
          body: JSON.stringify({ displayName: 'Dara' }) })",
    );
    let mut dara = None;
    for _ in 0..100 {
        dara = h.server_members().into_iter().find(|(_, n)| n == "Dara");
        if dara.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let dara = dara.expect("Dara added on the server");
    assert_eq!(h.server_members().len(), 3);
    h.type_member_name("dARA");
    // The page does not know Dara: there is nothing to suggest.
    assert_eq!(h.options(), Vec::<String>::new());
    h.click(".member-add");
    h.wait_using("Dara");
    assert_eq!(h.stored_member(), serde_json::json!(dara.0));
    assert_eq!(h.member_greeting(), "Hi, Dara! Not you?");
    assert_eq!(h.member_status(), "Hi, Dara!");
    assert_eq!(
        h.js("document.querySelector('.member').textContent.includes('already in use')"),
        false
    );
    assert_eq!(h.server_members().len(), 3);
    // Dara is now on the page's list, suggested like anyone.
    h.type_member_name("dar");
    h.wait_options(&["Dara"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_add_failure_keeps_the_form_and_the_name() {
    // The plain router has no write configuration: the POST answers 503.
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.type_member_name("Cleo");
    h.click(".member-add");
    h.wait_for("document.querySelector('.member-status').textContent !== ''");
    assert_eq!(h.member_status(), "Couldn't add your name. Try again.");
    assert_eq!(h.count(".member-status button"), 0);
    assert_eq!(h.count(".member-form"), 1);
    assert_eq!(h.js("document.getElementById('member-name').value"), "Cleo");
    assert_eq!(h.stored_member(), serde_json::Value::Null);
    assert_eq!(h.count(".member-taken"), 0);
    // Nothing is held: the submit works again (and fails the same way).
    h.wait_for("document.querySelector('.member-add').disabled === false");

    // A blank name goes to the server, which refuses it; the browser shows the same text.
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.press("Enter");
    h.wait_for("document.querySelector('.member-status').textContent !== ''");
    assert_eq!(h.member_status(), "Couldn't add your name. Try again.");
    assert_eq!(h.server_members().len(), 2);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_saved_id_missing_from_the_list_is_removed() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.js("localStorage.setItem('sous-member', '000000c1-0000-4000-8000-0000000000ff')");
    h.goto_page("/2026-10-28");
    h.member_ready();
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
    assert_eq!(h.stored_member(), serde_json::Value::Null);
    assert_eq!(h.member_status(), "");
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_list_failure_keeps_the_page_and_the_stored_choice_until_retry() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.js(&format!("localStorage.setItem('sous-member', '{ANA}')"));
    h.add_init_script(FAIL_FIRST_LIST);
    h.goto_page("/2026-10-28");
    h.wait_for("document.querySelector('.member-retry') !== null");
    // Neither a link nor a greeting; the message and its link live in the region.
    assert_eq!(
        h.count(".member-introduce, .member-greeting, .member-form"),
        0
    );
    assert_eq!(
        h.texts(".member-status p"),
        ["Couldn't load household members. Try again"]
    );
    assert_eq!(h.texts(".member-retry"), ["Try again"]);
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
    // The rest of the page works.
    assert_eq!(h.heading(), "Wednesday, October 28");
    assert_eq!(h.count("a[aria-label=\"Next day\"]"), 1);
    assert_eq!(h.count(".footer input[name=theme]"), 3);
    h.click(".member-retry");
    h.wait_using("Ana");
    assert_eq!(h.member_status(), "");
    assert_eq!(h.stored_member(), serde_json::json!(ANA));

    // A list that stays down keeps the stored choice and the retry.
    let h = Opts::new().db(Db::ClosedPool).path("/2026/44").launch();
    h.js(&format!("localStorage.setItem('sous-member', '{ANA}')"));
    h.goto_page("/2026/44");
    h.wait_for("document.querySelector('.member-retry') !== null");
    h.click(".member-retry");
    h.wait_for("document.querySelector('.member-retry') !== null && !document.querySelector('.member-retry').disabled");
    assert_eq!(
        h.texts(".member-status p"),
        ["Couldn't load household members. Try again"]
    );
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selection_works_when_storage_is_unavailable() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.add_init_script(BROKEN_MEMBER_STORAGE);
    h.goto_page("/2026-10-28");
    h.member_ready();
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
    h.choose_member("Ana");
    assert_eq!(h.member_status(), "Hi, Ana!");
    h.choose_member("Ben");
    // Nothing persists across a reload.
    h.goto_page("/2026-10-28");
    h.member_ready();
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_buttons_are_disabled_while_a_request_is_in_flight() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.add_init_script(HOLD_POST);
    h.goto_page("/2026-10-28");
    h.member_ready();
    h.type_member_name("Cleo");
    h.js("window.__hold = true");
    h.click(".member-add");
    h.wait_for("document.querySelector('.member-add').disabled");
    assert_eq!(
        h.js(
            "(() => { const b = [...document.querySelectorAll('.member button')]; \
              return b.length === 2 && b.every(x => x.classList.contains('member-link') && x.disabled); })()"
        ),
        true
    );
    // The field is not disabled. Typing a draft that matches a member opens no list, and Escape does nothing.
    h.js("document.getElementById('member-name').focus()");
    assert_eq!(
        h.js("document.getElementById('member-name').disabled"),
        false
    );
    for _ in 0..4 {
        h.press("Backspace");
    }
    h.tab.type_str("an").unwrap();
    h.wait_for("document.getElementById('member-name').value === 'an'");
    assert_eq!(h.count(".member-suggestions"), 0);
    assert_eq!(
        h.js("document.getElementById('member-name').getAttribute('aria-expanded')"),
        "false"
    );
    h.press("Escape");
    assert_eq!(h.count(".member-form"), 1);
    assert_eq!(
        h.js("document.activeElement === document.getElementById('member-name')"),
        true
    );
    h.js("window.__release()");
    h.wait_using("Cleo");
    assert_eq!(
        h.js("[...document.querySelectorAll('.member button')].some(x => x.disabled)"),
        false
    );
    // Adding an existing name in flight: every link is disabled, and the 409 chooses Ana.
    h.type_member_name("ana");
    h.js("window.__hold = true");
    h.js("document.querySelector('.member-add').click()");
    h.wait_for("document.querySelector('.member-add').disabled");
    assert_eq!(
        h.js("document.querySelector('.member-cancel').disabled"),
        true
    );
    h.js("window.__release()");
    h.wait_using("Ana");
    assert_eq!(
        h.js("[...document.querySelectorAll('.member button')].some(x => x.disabled)"),
        false
    );
}

#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_names_render_as_text() {
    let h = Opts::new()
        .sql(&member_row(ANA, XSS_NAME))
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.type_member_name(XSS_NAME);
    h.wait_options(&[XSS_NAME]);
    assert_eq!(h.count(".member b, .member script"), 0);
    assert_eq!(h.js("window.pwned === undefined"), true);
    h.js("document.querySelector('.member-option').click()");
    h.wait_for("document.querySelector('.member-greeting .member-name') !== null");
    assert_eq!(h.text(".member-name"), XSS_NAME);
    assert_eq!(h.member_status(), format!("Hi, {XSS_NAME}!"));
    assert_eq!(h.count(".member b, .member script"), 0);
    assert_eq!(h.js("window.pwned === undefined"), true);
}

/// No horizontal overflow at 320px with the 80-character name, in every state, in both themes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selector_fits_320px_with_a_long_name() {
    let h = Opts::new()
        .mcp()
        .width(320)
        .sql(&members_with_long_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    let fits = |what: &str| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            assert_eq!(
                h.js("document.documentElement.scrollWidth <= 320"),
                true,
                "{what} {}",
                t.scheme
            );
            assert_eq!(
                h.js(
                    "(() => { const f = document.querySelector('.footer').getBoundingClientRect(); \
                      return [...document.querySelectorAll('.member *')].filter(e => { \
                        const r = e.getBoundingClientRect(); \
                        return r.width > 0 && !(r.left >= f.left - 0.5 && r.right <= f.right + 0.5); }) \
                        .map(e => e.className); })()"
                ),
                serde_json::json!([]),
                "{what} {}",
                t.scheme
            );
        }
    };
    fits("unselected");
    h.choose_member("Ana");
    fits("selected short");
    // The form, then the long name: the suggestion row wraps inside the column.
    h.type_member_name(&long_member_name());
    fits("form");
    h.wait_options(&[long_member_name().as_str()]);
    fits("list");
    // The long name is on the list: choosing it greets with the long name, wrapped.
    h.js("document.querySelector('.member-option').click()");
    h.wait_using(&long_member_name());
    fits("selected");
    // A failed add (a blank name is refused).
    h.open_member_form();
    h.press("Enter");
    h.wait_for("document.querySelector('.member-status').textContent.startsWith('Couldn')");
    fits("failed add");

    // The load error.
    let h = Opts::new()
        .mcp()
        .width(320)
        .sql(&members_with_long_sql())
        .path("/2026-10-28")
        .launch();
    h.add_init_script(FAIL_FIRST_LIST);
    h.goto_page("/2026-10-28");
    h.wait_for("document.querySelector('.member-retry') !== null");
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        assert_eq!(
            h.js("document.documentElement.scrollWidth <= 320"),
            true,
            "load error {}",
            t.scheme
        );
    }
}

/// The selection never leaves the device: no request but the member routes mentions it.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_selection_is_not_sent_with_other_requests() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.add_init_script(RECORD_REQUESTS);
    h.goto_page("/2026-10-28");
    h.member_ready();
    h.choose_member("Ana");
    // The day page, another day, and the profile editor with a save.
    h.step_day("Next day", "/2026-10-29");
    h.member_ready();
    h.wait_using("Ana");
    h.goto_page("/profile");
    h.member_ready();
    h.open("food");
    h.tab.type_str("Loves soup").unwrap();
    h.click(&Harness::save_selector("food"));
    h.wait_status("food", "Saved.");
    assert_eq!(h.profile_text("food"), "Loves soup");
    let sent: Vec<String> =
        serde_json::from_value(h.js("JSON.parse(sessionStorage.getItem('sent'))")).unwrap();
    assert!(sent.iter().any(|s| s.contains("/api/profile/")), "{sent:?}");
    for s in &sent {
        assert!(!s.contains(ANA), "{s}");
        assert!(!s.contains("sous-member"), "{s}");
    }
    assert_eq!(h.stored_member(), serde_json::json!(ANA));
}

/// Screenshots: unselected, the open form, and selected with the long name, at 375 and 1280 px, light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_022() {
    for width in [375, 1280] {
        let h = Opts::new()
            .mcp()
            .width(width)
            .sql(&members_with_long_sql())
            .path("/2026-10-26")
            .launch();
        h.member_ready();
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture(width, &format!("member-unselected-{}", t.scheme));
        }
        h.type_member_name("Cleo");
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture(width, &format!("member-form-{}", t.scheme));
        }
        h.press("Escape");
        h.wait_for("document.querySelector('.member-form') === null");
        h.choose_member(&long_member_name());
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture(width, &format!("member-selected-{}", t.scheme));
        }
    }
}

// ---- Feature 23: meal reactions ----------------------------------------------------------------

const BREAKFAST: &str = "00000003-0000-4000-8000-000000000011";
const LUNCH: &str = "00000003-0000-4000-8000-00000000000e";

fn reaction_row(meal: &str, member: &str, value: &str) -> String {
    format!(
        "INSERT INTO meal_reactions (meal_id, member_id, value) VALUES ('{meal}', '{member}', '{value}');\n"
    )
}

/// Holds reaction PUTs until `window.__release()` is called, while `window.__hold` is true.
const HOLD_REACTION: &str = "(() => { const f = window.fetch; window.__hold = false; \
    window.fetch = function (u, o) { \
      if (window.__hold && o && o.method === 'PUT' && String(u).includes('/reactions/')) { \
        return new Promise((resolve) => { window.__release = () => resolve(f.call(window, u, o)); }); } \
      return f.apply(this, arguments); }; })();";

/// Counts every reaction write (any method on a `/reactions/` URL) in `window.__writes`.
const COUNT_REACTION_WRITES: &str = "(() => { const f = window.fetch; window.__writes = 0; \
    window.fetch = function (u, o) { \
      if (o && o.method && String(u).includes('/reactions/')) window.__writes++; \
      return f.apply(this, arguments); }; })();";

/// Answers reaction writes with a 503 while `window.__fail` is true.
const FAIL_REACTION: &str = "(() => { const f = window.fetch; window.__fail = false; \
    window.fetch = function (u, o) { \
      if (window.__fail && o && o.method && String(u).includes('/reactions/')) { \
        return Promise.resolve(new Response('{}', { status: 503 })); } \
      return f.apply(this, arguments); }; })();";

impl Harness {
    /// Open the `index`th meal of the day and wait for its details.
    fn expand_meal(&self, index: usize) {
        self.js(&format!(
            "document.querySelectorAll('.meal-toggle')[{index}].click()"
        ));
        self.wait_for(&format!(
            "document.querySelectorAll('.meal-toggle')[{index}].getAttribute('aria-expanded') === 'true'"
        ));
    }

    /// Remember `id` as the chosen member, then reload the page and wait for the selector.
    fn reload_as(&self, id: Option<&str>, path: &str) {
        match id {
            Some(id) => self.js(&format!("localStorage.setItem('sous-member', '{id}')")),
            None => self.js("localStorage.removeItem('sous-member')"),
        };
        self.goto_page(path);
        self.member_ready();
    }

    /// The `aria-pressed` values of the `index`th meal's two buttons.
    fn pressed(&self, index: usize) -> Vec<String> {
        serde_json::from_value(self.js(&format!(
            "[...document.querySelectorAll('.meal')[{index}].querySelectorAll('.reaction-choice')] \
             .map(b => b.getAttribute('aria-pressed'))"
        )))
        .unwrap()
    }

    fn wait_pressed(&self, index: usize, like: bool, dislike: bool) {
        self.wait_for(&format!(
            "(() => {{ const b = [...document.querySelectorAll('.meal')[{index}].querySelectorAll('.reaction-choice')] \
               .map(x => x.getAttribute('aria-pressed') === 'true' && !x.disabled); \
               return b.length === 2 && b[0] === {like} && b[1] === {dislike}; }})()"
        ));
    }

    /// The summary sentence of the `index`th meal, or an empty string when it shows none.
    fn summary_text(&self, index: usize) -> String {
        self.js(&format!(
            "(() => {{ const p = document.querySelectorAll('.meal')[{index}].querySelector('.reaction-summary'); \
               return p ? p.textContent : ''; }})()"
        ))
        .as_str()
        .unwrap()
        .to_string()
    }

    /// Scroll the element (a JS expression) to the middle of the window and return its box as
    /// `[left, top, right, bottom]` in window coordinates.
    fn box_of(&self, expr: &str) -> [f64; 4] {
        let v = self.js(&format!(
            "(() => {{ const e = {expr}; e.scrollIntoView({{ block: 'center' }}); \
               const r = e.getBoundingClientRect(); return [r.left, r.top, r.right, r.bottom]; }})()"
        ));
        serde_json::from_value(v).unwrap()
    }

    /// A real mouse click at window coordinates (hit testing included).
    fn click_xy(&self, x: f64, y: f64) {
        use headless_chrome::browser::tab::point::Point;
        self.tab.click_point(Point { x, y }).unwrap();
    }

    /// The `aria-expanded` of the `index`th meal's toggle.
    fn meal_expanded(&self, index: usize) -> String {
        self.js(&format!(
            "document.querySelectorAll('.meal-toggle')[{index}].getAttribute('aria-expanded')"
        ))
        .as_str()
        .unwrap()
        .to_string()
    }

    /// Wait until the first meal's icon group is named for `name`.
    fn wait_group(&self, name: &str) {
        self.wait_for(&format!(
            "document.querySelector('.reaction-icons').getAttribute('aria-label') === 'Reaction for {name}'"
        ));
    }

    /// How many reaction writes the page has sent since it loaded (needs `COUNT_REACTION_WRITES`).
    fn reaction_writes(&self) -> u64 {
        self.js("window.__writes").as_u64().unwrap()
    }

    /// Use the footer to choose the member called `name` (opening the form first when needed).
    fn footer_choose(&self, name: &str) {
        self.choose_member(name);
    }

    fn disabled_buttons(&self, index: usize) -> Vec<bool> {
        serde_json::from_value(self.js(&format!(
            "[...document.querySelectorAll('.meal')[{index}].querySelectorAll('.reaction-choice')] \
             .map(b => b.disabled)"
        )))
        .unwrap()
    }

    fn reaction_status(&self) -> String {
        self.text(".reaction-status")
    }

    /// A day page with Ana, Ben and the breakfast expanded.
    fn reactions_page(sql: &str, member: Option<&str>) -> Harness {
        let h = Opts::new()
            .mcp()
            .sql(&(members_sql() + sql))
            .path("/2026-10-26")
            .launch();
        h.reload_as(member, "/2026-10-26");
        h.expand_meal(0);
        h
    }
}

/// One member's reaction is independent of another's, and survives a reload.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reactions_are_per_member_and_persist() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    h.expand_meal(0);
    h.footer_choose("Ana");
    h.wait_for("document.querySelector('.reaction-like') !== null");
    h.click(".reaction-like");
    h.wait_pressed(0, true, false);
    assert_eq!(h.summary_text(0), "Liked by Ana.");

    // Switching in the footer shows Ben's own, unpressed icons; Ana's reaction stays in the sentence.
    h.footer_choose("Ben");
    h.wait_group("Ben");
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.summary_text(0), "Liked by Ana.");
    h.click(".reaction-dislike");
    h.wait_pressed(0, false, true);
    assert_eq!(h.summary_text(0), "Liked by Ana. Disliked by Ben.");

    h.goto_page("/2026-10-26");
    h.member_ready();
    h.expand_meal(0);
    assert_eq!(h.summary_text(0), "Liked by Ana. Disliked by Ben.");
    assert_eq!(h.pressed(0), ["false", "true"]);
    h.footer_choose("Ana");
    h.wait_group("Ana");
    assert_eq!(h.pressed(0), ["true", "false"]);
}

/// Feature 28: a page loaded from the machine's LAN address (an IP literal `Host`) can save its writes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn writes_work_from_the_lan_address() {
    let Some(ip) = lan_address() else {
        println!("skipped: no non-loopback IPv4 address (the integration tests cover the rule)");
        return;
    };
    let h = Opts::new()
        .mcp()
        .lan(ip)
        .sql(&members_sql())
        .path("/profile")
        .launch();
    assert!(
        h.base.starts_with(&format!("http://{ip}:")),
        "{} is not the LAN address",
        h.base
    );
    assert_eq!(h.js("location.hostname"), ip.to_string());

    // The household page saves a section.
    h.open("food");
    h.fill("food", "Loves soup");
    h.click(&Harness::save_selector("food"));
    h.wait_status("food", "Saved.");
    h.wait_closed_on_edit("food");
    assert_eq!(h.profile_text("food"), "Loves soup");

    // A day page adds a member through the form.
    h.goto_page("/2026-10-26");
    assert_eq!(h.js("location.hostname"), ip.to_string());
    h.member_ready();
    h.type_member_name("Cleo");
    h.press("Enter");
    h.wait_using("Cleo");
    assert!(h.server_members().iter().any(|(_, name)| name == "Cleo"));

    // The new member rates a meal from its row.
    h.expand_meal(0);
    h.wait_for("document.querySelector('.reaction-like') !== null");
    h.click(".reaction-like");
    h.wait_pressed(0, true, false);
    assert_eq!(h.summary_text(0), "Liked by Cleo.");
    h.goto_page("/2026-10-26");
    h.member_ready();
    h.expand_meal(0);
    assert_eq!(h.summary_text(0), "Liked by Cleo.");
}

/// Names in the sentence follow the member order, whatever the order the rows were stored in.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_summary_lists_names_in_member_order() {
    let sql = reaction_row(BREAKFAST, BEN, "like") + &reaction_row(BREAKFAST, ANA, "like");
    let h = Harness::reactions_page(&sql, Some(ANA));
    assert_eq!(h.summary_text(0), "Liked by Ana and Ben.");
    assert_eq!(h.count(".reaction-summary"), 1);
    // No counts or totals in the sentence.
    assert_eq!(
        h.js("/\\d/.test(document.querySelector('.reaction-summary').textContent)"),
        false
    );
}

/// With nobody chosen the icons are outlines named Like and Dislike; choosing one leads to the member
/// selector, and choosing or introducing a member names the icons for that member without a navigation.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_leads_to_the_member_selector() {
    let h = Harness::reactions_page(&reaction_row(BREAKFAST, BEN, "like"), None);
    assert_eq!(h.summary_text(0), "Liked by Ben.");
    assert_eq!(h.count(".reaction-prompt"), 0);
    assert_eq!(h.count(".reaction-choice"), 8);
    h.js("window.__marker = 'alive'");

    h.click(".reaction-like");
    // The form opens with its field focused, and the selector is scrolled into view (smoothly, so wait for it).
    h.assert_prompted("icon");
    h.tab.type_str("ana").unwrap();
    h.wait_options(&["Ana"]);
    h.press("ArrowUp");
    h.wait_for("document.getElementById('member-name').hasAttribute('aria-activedescendant')");
    h.press("Enter");
    h.wait_group("Ana");
    // The heart chosen before Ana was kept and is now saved for her.
    h.wait_pressed(0, true, false);
    assert_eq!(h.summary_text(0), "Liked by Ana and Ben.");

    // Introducing a new member shows that member's controls.
    h.type_member_name("Cleo");
    h.press("Enter");
    h.wait_using("Cleo");
    h.wait_group("Cleo");
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.js("window.__marker"), "alive");
    assert_eq!(h.pathname(), "/2026-10-26");
}

/// Holds the member-list GET until `window.__release()` is called.
const HOLD_LIST: &str = "(() => { const f = window.fetch; \
    window.fetch = function (u, o) { \
      if (u === '/api/members' && !(o && o.method)) { \
        return new Promise((resolve) => { window.__release = () => resolve(f.call(window, u, o)); }); } \
      return f.apply(this, arguments); }; })();";

/// A day page with nobody selected, the breakfast open and the member list still pending.
fn pending_list_page() -> Harness {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-26")
        .launch();
    h.js("localStorage.removeItem('sous-member')");
    h.add_init_script(HOLD_LIST);
    h.goto_page("/2026-10-26");
    h.wait_for("window.__release !== undefined");
    h.expand_meal(0);
    h.wait_for("document.querySelector('.reaction-like') !== null");
    h
}

/// The prompt activated before the member list arrives opens the form and focuses its field once the list renders.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_focuses_the_selector_once_the_list_arrives() {
    let h = pending_list_page();
    h.click(".reaction-like");
    assert_eq!(h.count(".member-introduce, .member-form"), 0);
    h.js("window.__release()");
    // The outline and the message arrive with the focus, not at the click.
    h.assert_prompted("list arrived");
}

/// A pending prompt request is dropped when the user has moved focus elsewhere.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_request_is_dropped_when_focus_moved() {
    let h = pending_list_page();
    h.click(".reaction-dislike");
    h.js("document.querySelector('.meal-toggle').focus()");
    h.js("window.__release()");
    h.wait_for("document.querySelector('.member-introduce') !== null");
    assert_eq!(
        h.js("document.activeElement.classList.contains('meal-toggle')"),
        true
    );
    // Neither the form, the outline nor the message follows.
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(h.count(".member-form"), 0);
    assert_eq!(h.count("[data-prompted]"), 0);
    assert_eq!(h.member_status(), "");
    assert_eq!(h.count(".member-status.is-shown"), 0);
}

const PROMPT_MESSAGE: &str = "Choose who you are to rate meals.";

/// Logs every `scrollIntoView` and `focus` call (arguments and the element's class) and calls through.
const LOG_PROMPT_CALLS: &str = "(() => { window.__scrolls = []; window.__focuses = []; \
    const s = Element.prototype.scrollIntoView; \
    Element.prototype.scrollIntoView = function (a) { \
      window.__scrolls.push({ cls: String(this.className), arg: a }); return s.apply(this, arguments); }; \
    const f = HTMLElement.prototype.focus; \
    HTMLElement.prototype.focus = function (o) { \
      window.__focuses.push({ cls: String(this.className), preventScroll: !!(o && o.preventScroll) }); \
      return f.apply(this, arguments); }; })();";

/// Emulate light colours with `prefers-reduced-motion: reduce` (this replaces any other emulated feature).
fn emulate_reduced_motion(tab: &Tab) {
    tab.call_method(SetEmulatedMedia {
        media: None,
        features: Some(vec![
            MediaFeature {
                name: "prefers-color-scheme".to_string(),
                value: "light".to_string(),
            },
            MediaFeature {
                name: "prefers-reduced-motion".to_string(),
                value: "reduce".to_string(),
            },
        ]),
    })
    .unwrap();
}

impl Harness {
    /// A day page with members, nobody chosen, and the call logger installed.
    fn prompt_page(width: u32) -> Harness {
        day_with(&members_sql(), width, None, &[LOG_PROMPT_CALLS])
    }

    /// Wait until the name field has focus in an open form with the standard outline, the prompt message, and is in view.
    fn assert_prompted(&self, what: &str) {
        self.assert_prompted_at(what, "#member-name");
        assert_eq!(self.count(".member-form"), 1, "{what}");
        assert_eq!(self.count(".member-introduce"), 0, "{what}");
    }

    /// The same for the control matching `target`: the field or "Try again".
    fn assert_prompted_at(&self, what: &str, target: &str) {
        self.wait_for(&format!("document.activeElement.matches('{target}')"));
        assert_eq!(
            self.js("document.activeElement.hasAttribute('data-prompted')"),
            true,
            "{what}"
        );
        assert_eq!(
            self.js(
                "(() => { const s = getComputedStyle(document.activeElement); \
                     return [s.outlineStyle, s.outlineWidth, s.outlineColor]; })()"
            ),
            serde_json::json!(["solid", "2px", self.token_color("focus")]),
            "{what}"
        );
        self.wait_for("document.querySelector('.member-status').classList.contains('is-shown')");
        assert_eq!(self.member_status(), PROMPT_MESSAGE, "{what}");
        self.wait_for(
            "(() => { const r = document.querySelector('.member').getBoundingClientRect(); \
              return r.top >= 0 && r.bottom <= window.innerHeight; })()",
        );
    }
}

/// A pointer click on an icon with nobody chosen: focus, the standard outline, the message, and the
/// selector scrolled into view, in both themes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_after_a_pointer_click() {
    let h = Harness::prompt_page(375);
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        h.reload_as(None, "/2026-10-26");
        assert_eq!(h.member_status(), "");
        h.click(".reaction-like");
        h.assert_prompted(t.scheme);
    }
}

/// The scroll is smooth, or instant with reduced motion; focus never scrolls the page on its own.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_scroll_follows_reduced_motion() {
    let h = Harness::prompt_page(375);
    h.click(".reaction-dislike");
    h.assert_prompted("smooth");
    assert_eq!(
        h.js("window.__scrolls.filter(s => s.cls === 'member').map(s => s.arg)"),
        serde_json::json!([{ "behavior": "smooth", "block": "center" }])
    );
    assert_eq!(
        h.js("window.__focuses.filter(f => f.cls.includes('member-input'))"),
        serde_json::json!([{ "cls": "member-input", "preventScroll": true }])
    );

    emulate_reduced_motion(&h.tab);
    h.reload_as(None, "/2026-10-26");
    h.click(".reaction-like");
    h.assert_prompted("reduced");
    assert_eq!(
        h.js("window.__scrolls.filter(s => s.cls === 'member').map(s => s.arg)"),
        serde_json::json!([{ "behavior": "auto", "block": "center" }])
    );
    assert_eq!(
        h.js("window.__focuses.filter(f => f.cls.includes('member-input'))"),
        serde_json::json!([{ "cls": "member-input", "preventScroll": true }])
    );
}

/// The same by keyboard: Tab to a heart and press Enter.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_after_the_keyboard() {
    let h = Harness::prompt_page(375);
    h.tab_to(".reaction-like");
    h.press("Enter");
    h.assert_prompted("keyboard");
}

/// The outline goes with focus: it does not return on a later script focus after a mouse click.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_outline_goes_with_focus() {
    let h = Harness::prompt_page(375);
    h.click(".reaction-like");
    h.assert_prompted("first");
    // A real click on a meal toggle moves focus away.
    h.click(".meal-toggle");
    h.wait_for("document.activeElement.classList.contains('meal-toggle')");
    assert_eq!(h.count("[data-prompted]"), 0);
    h.js("document.getElementById('member-name').focus()");
    assert_eq!(
        h.js("document.activeElement === document.getElementById('member-name')"),
        true
    );
    assert_eq!(h.count("[data-prompted]"), 0);
}

/// The message goes when the selector says something else: a choice, or "Introduce yourself".
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_message_is_replaced() {
    let h = Harness::prompt_page(375);
    h.click(".reaction-like");
    h.assert_prompted("choose");
    h.choose_member("Ana");
    assert_eq!(h.member_status(), "Hi, Ana!");
    assert_eq!(h.count(".member-message"), 0);

    h.reload_as(None, "/2026-10-26");
    h.click(".reaction-dislike");
    h.assert_prompted("introduce");
    // Closing the form takes the message with it.
    h.press("Escape");
    h.wait_for("document.querySelector('.member-form') === null");
    assert!(h.active_class().contains("member-introduce"));
    assert_eq!(h.member_status(), "");
    assert_eq!(h.count(".member-status.is-shown"), 0);
}

/// Holds `/api/members` POSTs while `window.__hold` is true; `window.__release()` then answers with
/// `window.__answer` (a status) when set, else passes the request on to the server.
const HOLD_POST_ANSWER: &str = "(() => { const f = window.fetch; window.__hold = false; \
    window.fetch = function (u, o) { \
      if (window.__hold && o && o.method === 'POST') { \
        return new Promise((resolve) => { window.__release = () => resolve( \
          window.__answer ? new Response('{}', { status: window.__answer }) : f.call(window, u, o)); }); } \
      return f.apply(this, arguments); }; })();";

impl Harness {
    /// Open the add form, type `name`, hold the POST, press Add and click a heart while it is pending.
    /// Nothing may have focus or a message from the prompt yet.
    fn prompt_while_adding(&self, name: &str) {
        self.type_member_name(name);
        self.js("window.__hold = true");
        self.click(".member-add");
        self.wait_for("document.querySelector('.member-add').disabled");
        self.click(".reaction-like");
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(
            self.js("document.activeElement.id === 'member-name'"),
            false
        );
        assert_eq!(self.count("[data-prompted]"), 0);
        assert!(!self.member_status().contains(PROMPT_MESSAGE));
    }
}

/// The prompt waits while adding a name is in flight, and when the add fails it lands on the field,
/// with the form still open and the draft kept.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_waits_for_a_failed_add() {
    let h = day_with(&members_sql(), 375, None, &[HOLD_POST_ANSWER]);
    h.js("window.__answer = 500");
    h.prompt_while_adding("Cleo");
    h.js("(window.__hold = false, window.__release())");
    h.wait_for("!document.querySelector('.member-add').disabled");
    h.assert_prompted_at("failed add", "#member-name");
    assert_eq!(h.count(".member-form"), 1);
    assert_eq!(h.js("document.getElementById('member-name').value"), "Cleo");
}

/// The prompt is dropped when the add succeeds, whether it adds a new member (201) or finds an existing one (409):
/// the member is chosen and nothing is prompted.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_is_dropped_by_a_successful_add() {
    for name in ["Cleo", "ana"] {
        let h = day_with(&members_sql(), 375, None, &[HOLD_POST_ANSWER]);
        h.prompt_while_adding(name);
        h.js("(window.__hold = false, window.__release())");
        let chosen = if name == "ana" { "Ana" } else { "Cleo" };
        h.wait_using(chosen);
        h.wait_for("document.activeElement.classList.contains('member-change')");
        std::thread::sleep(Duration::from_millis(300));
        assert!(!h.member_status().contains(PROMPT_MESSAGE), "{name}");
        assert_eq!(h.count("[data-prompted]"), 0, "{name}");
        h.click(".member-change");
        h.wait_for("document.activeElement === document.getElementById('member-name')");
        assert_eq!(h.count("[data-prompted]"), 0, "{name}");
        assert!(!h.member_status().contains(PROMPT_MESSAGE), "{name}");
    }
}

/// With the form open the icon focuses the field; with it closed, it opens the form first; after a load error, "Try again".
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_focuses_the_open_field() {
    let h = Harness::prompt_page(375);
    h.open_member_form();
    h.tab.type_str("Dara").unwrap();
    h.wait_for("document.getElementById('member-name').value === 'Dara'");
    h.js("document.activeElement.blur()");
    h.click(".reaction-like");
    h.assert_prompted_at("open form", "#member-name");
    // The draft stays and the form is still open.
    assert_eq!(h.js("document.getElementById('member-name').value"), "Dara");
    assert_eq!(h.member_status(), PROMPT_MESSAGE);

    // The form closed: it opens, empty.
    h.reload_as(None, "/2026-10-26");
    h.click(".reaction-dislike");
    h.assert_prompted("closed form");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");

    // A load error: "Try again", and no form.
    let h = day_with(&members_sql(), 375, None, &[FAIL_FIRST_LIST]);
    h.wait_for("document.querySelector('.member-retry') !== null");
    h.click(".reaction-like");
    h.wait_for("document.activeElement.classList.contains('member-retry')");
    assert_eq!(h.count(".member-form"), 0);
}

/// A reaction icon with no one chosen opens the name form with its field focused, by pointer and by keyboard,
/// and the heart chosen before is saved for whoever is chosen next.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_opens_the_form() {
    let h = Harness::prompt_page(375);
    assert_eq!(h.count(".member-form"), 0);
    h.click(".reaction-like");
    h.wait_for("document.activeElement.id === 'member-name'");
    h.assert_prompted("pointer");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");

    h.reload_as(None, "/2026-10-26");
    h.tab_to(".reaction-dislike");
    h.press("Enter");
    h.wait_for("document.activeElement.id === 'member-name'");
    h.assert_prompted("keyboard");
}

/// With the footer's list failing, the icons still render from the page's members: focus goes to "Try again"
/// and the load error stays in place of the prompt.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_prompt_keeps_the_load_error() {
    let h = day_with(&members_sql(), 375, None, &[FAIL_FIRST_LIST]);
    h.wait_for("document.querySelector('.member-retry') !== null");
    assert_eq!(
        h.member_status(),
        "Couldn't load household members. Try again"
    );
    h.click(".reaction-like");
    h.wait_for("document.activeElement.classList.contains('member-retry')");
    assert_eq!(
        h.js("document.activeElement.hasAttribute('data-prompted')"),
        true
    );
    assert_eq!(
        h.js(
            "(() => { const s = getComputedStyle(document.activeElement); \
              return [s.outlineStyle, s.outlineWidth, s.outlineColor]; })()"
        ),
        serde_json::json!(["solid", "2px", h.token_color("focus")])
    );
    h.wait_for(
        "(() => { const r = document.querySelector('.member').getBoundingClientRect(); \
          return r.top >= 0 && r.bottom <= window.innerHeight; })()",
    );
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        h.member_status(),
        "Couldn't load household members. Try again"
    );
}

/// Records every reaction write as "METHOD url body" in `window.__sent`.
const LOG_REACTION_WRITES: &str = "(() => { const f = window.fetch; window.__sent = []; \
    window.fetch = function (u, o) { \
      if (o && o.method && String(u).includes('/reactions/')) \
        window.__sent.push(o.method + ' ' + u + (o.body ? ' ' + o.body : '')); \
      return f.apply(this, arguments); }; })();";

impl Harness {
    /// A day page with `sql`, nobody chosen, writes logged and failing while `window.__fail`.
    fn kept_page(sql: &str) -> Harness {
        day_with(
            &(members_sql() + sql),
            375,
            None,
            &[LOG_REACTION_WRITES, FAIL_REACTION],
        )
    }

    /// Click the `value` icon ("like" or "dislike") of the `index`th meal.
    fn click_icon(&self, index: usize, value: &str) {
        self.js(&format!(
            "document.querySelectorAll('.meal')[{index}].querySelector('.reaction-{value}').click()"
        ));
    }

    fn sent(&self) -> Vec<String> {
        serde_json::from_value(self.js("window.__sent")).unwrap()
    }

    fn put(meal: &str, member: &str, value: &str) -> String {
        format!("PUT /api/meals/{meal}/reactions/{member} {{\"value\":\"{value}\"}}")
    }

    /// Wait long enough that a write that was going to be sent has been.
    fn settle(&self) {
        std::thread::sleep(Duration::from_millis(400));
    }
}

/// K1: an icon chosen before a member is saved when one is chosen, and it survives a reload.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_is_saved_for_the_chosen_member() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.choose_member("Ana");
    h.wait_pressed(0, true, false);
    assert_eq!(h.sent(), [Harness::put(BREAKFAST, ANA, "like")]);
    h.reload_as(Some(ANA), "/2026-10-26");
    h.wait_pressed(0, true, false);
}

/// K2: the latest icon per meal is kept; other meals keep their own.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choices_keep_the_latest_per_meal() {
    let h = Harness::kept_page("");
    h.click_icon(0, "dislike");
    h.click_icon(0, "like");
    h.click_icon(1, "dislike");
    h.choose_member("Ana");
    h.wait_pressed(0, true, false);
    h.wait_pressed(1, false, true);
    let sent = h.sent();
    assert_eq!(sent.len(), 2, "{sent:?}");
    assert!(sent.iter().all(|s| s.starts_with("PUT ")), "{sent:?}");
    assert!(
        sent.contains(&Harness::put(BREAKFAST, ANA, "like")),
        "{sent:?}"
    );
}

/// K3: introducing a new name saves the kept choice for it.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_is_saved_for_an_introduced_member() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.type_member_name("Cleo");
    h.click(".member-add");
    h.wait_using("Cleo");
    h.wait_pressed(0, true, false);
    let sent = h.sent();
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(sent[0].starts_with(&format!("PUT /api/meals/{BREAKFAST}/reactions/")));
    assert!(sent[0].ends_with("{\"value\":\"like\"}"));
    assert!(!sent[0].contains(ANA) && !sent[0].contains(BEN), "{sent:?}");
}

/// K4: the same value already saved sends nothing and clears nothing.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_equal_to_the_saved_one_sends_nothing() {
    let h = Harness::kept_page(&reaction_row(BREAKFAST, ANA, "like"));
    h.click_icon(0, "like");
    h.choose_member("Ana");
    h.wait_pressed(0, true, false);
    h.settle();
    assert_eq!(h.sent(), Vec::<String>::new());
    h.wait_pressed(0, true, false);
}

/// K5: a different saved value is replaced.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_replaces_a_different_saved_one() {
    let h = Harness::kept_page(&reaction_row(BREAKFAST, ANA, "dislike"));
    h.click_icon(0, "like");
    h.choose_member("Ana");
    h.wait_pressed(0, true, false);
    assert_eq!(h.sent(), [Harness::put(BREAKFAST, ANA, "like")]);
}

/// K6: a failed save shows the notice on the row and keeps the confirmed state.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_failure_shows_the_notice() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.js("window.__fail = true");
    h.choose_member("Ana");
    h.wait_for("document.querySelector('.reaction-message') !== null");
    assert_eq!(h.reaction_status(), "Couldn't save. Try again.");
    assert_eq!(h.pressed(0), ["false", "false"]);
}

/// K7: a reload forgets the kept choice.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_is_forgotten_on_reload() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.reload_as(None, "/2026-10-26");
    h.choose_member("Ana");
    h.settle();
    assert_eq!(h.sent(), Vec::<String>::new());
    assert_eq!(h.pressed(0), ["false", "false"]);
}

/// K7b: leaving the page forgets the kept choice. Headless Chrome won't restore this page from the back/forward
/// cache (the server sends `Cache-Control: no-store`), so a real `pagehide` is fired on the window instead.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_is_forgotten_on_leaving_the_page() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.js("window.dispatchEvent(new PageTransitionEvent('pagehide', { persisted: true }))");
    h.choose_member("Ana");
    h.settle();
    assert_eq!(h.sent(), Vec::<String>::new());
    assert_eq!(h.pressed(0), ["false", "false"]);
}

/// K8: adding a taken name chooses that member, and the kept choice is applied for them too.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn kept_choice_is_saved_after_a_taken_name() {
    let h = Harness::kept_page("");
    h.click_icon(0, "like");
    h.type_member_name("ana");
    h.click(".member-add");
    h.wait_using("Ana");
    h.wait_pressed(0, true, false);
    assert_eq!(h.sent(), [Harness::put(BREAKFAST, ANA, "like")]);
}

/// Set, change and clear with the pointer; the icons and the sentence follow the server's answers.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reactions_set_change_and_clear_with_the_pointer() {
    let h = Harness::reactions_page("", Some(ANA));
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.count(".reaction-summary"), 0);
    h.click(".reaction-like");
    h.wait_pressed(0, true, false);
    assert_eq!(h.summary_text(0), "Liked by Ana.");
    h.click(".reaction-dislike");
    h.wait_pressed(0, false, true);
    assert_eq!(h.summary_text(0), "Disliked by Ana.");

    // Reload: the stored state is shown.
    h.goto_page("/2026-10-26");
    h.expand_meal(0);
    assert_eq!(h.pressed(0), ["false", "true"]);
    assert_eq!(h.summary_text(0), "Disliked by Ana.");

    // The pressed choice again clears it.
    h.click(".reaction-dislike");
    h.wait_pressed(0, false, false);
    assert_eq!(h.count(".reaction-summary"), 0);
    h.goto_page("/2026-10-26");
    h.expand_meal(0);
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.count(".reaction-summary"), 0);
}

/// The same by keyboard: Tab reaches Like then Dislike, Enter and Space act, focus stays on the button.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reactions_set_change_and_clear_with_the_keyboard() {
    let h = Harness::reactions_page("", Some(ANA));
    h.tab_to(".reaction-like");
    h.press("Enter");
    h.wait_pressed(0, true, false);
    h.wait_for("document.activeElement.classList.contains('reaction-like')");
    h.press("Tab");
    assert!(h.active_class().contains("reaction-dislike"));
    h.press(" ");
    h.wait_pressed(0, false, true);
    h.wait_for("document.activeElement.classList.contains('reaction-dislike')");
    h.press("Enter");
    h.wait_pressed(0, false, false);
    assert_eq!(h.count(".reaction-summary"), 0);
}

/// While a write is pending that member's two buttons for that meal are disabled, and nothing else is.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_buttons_are_disabled_while_a_write_is_pending() {
    let h = Opts::new()
        .mcp()
        .sql(&(members_sql() + &reaction_row(LUNCH, BEN, "dislike")))
        .path("/2026-10-26")
        .launch();
    h.js(&format!("localStorage.setItem('sous-member', '{ANA}')"));
    h.add_init_script(HOLD_REACTION);
    h.goto_page("/2026-10-26");
    h.member_ready();
    h.expand_meal(0);
    h.expand_meal(1);
    assert_eq!(h.count(".reaction-choice"), 8);
    // A reaction on the lunch is on the lunch only.
    assert_eq!(h.summary_text(1), "Disliked by Ben.");
    assert_eq!(h.summary_text(0), "");
    h.js("window.__hold = true");
    h.tab.find_elements(".reaction-like").unwrap()[0]
        .click()
        .unwrap();
    h.wait_for("document.querySelector('.reaction-choice').disabled");
    assert_eq!(h.disabled_buttons(0), [true, true]);
    for other in 1..4 {
        assert_eq!(h.disabled_buttons(other), [false, false], "meal {other}");
    }
    // Not optimistic: nothing is pressed yet.
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.summary_text(0), "");

    // Another member chosen meanwhile has their own enabled icons for the same meal.
    h.footer_choose("Ben");
    h.wait_group("Ben");
    assert_eq!(h.disabled_buttons(0), [false, false]);

    h.js("(window.__hold = false, window.__release())");
    h.wait_for("document.querySelectorAll('.meal')[0].querySelector('.reaction-summary') !== null");
    // The answer applies to Ana, the pair it was sent for; Ben's icons are untouched.
    assert_eq!(h.summary_text(0), "Liked by Ana.");
    assert_eq!(h.pressed(0), ["false", "false"]);
    assert_eq!(h.disabled_buttons(0), [false, false]);
    h.footer_choose("Ana");
    h.wait_pressed(0, true, false);
}

/// A failed write keeps the last confirmed state and says so; a later success clears the notice.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn a_failed_reaction_write_keeps_the_confirmed_state() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-26")
        .launch();
    h.js(&format!("localStorage.setItem('sous-member', '{ANA}')"));
    h.add_init_script(FAIL_REACTION);
    h.goto_page("/2026-10-26");
    h.member_ready();
    h.expand_meal(0);
    assert_eq!(h.reaction_status(), "");
    assert_eq!(
        h.js("document.querySelector('.reaction-status').getAttribute('role')"),
        "status"
    );
    h.click(".reaction-like");
    h.wait_pressed(0, true, false);

    h.js("window.__fail = true");
    h.click(".reaction-dislike");
    h.wait_for("document.querySelector('.reaction-status').textContent !== ''");
    assert_eq!(h.reaction_status(), "Couldn't save. Try again.");
    assert_eq!(h.count(".reaction-message"), 1);
    assert_eq!(h.count(".reaction-status .reaction-message"), 1);
    assert_eq!(h.count(".notice"), 0);
    h.wait_pressed(0, true, false);
    assert_eq!(h.summary_text(0), "Liked by Ana.");
    // Focus is back on the icon once it re-enables.
    h.wait_for("document.activeElement.classList.contains('reaction-dislike')");
    // The message sits space-2 (8px) under the name.
    assert_eq!(
        h.js(
            "(() => { const t = document.querySelector('.meal-toggle').getBoundingClientRect(); \
              const m = document.querySelector('.reaction-message').getBoundingClientRect(); \
              return Math.abs(m.top - t.bottom - 8) <= 0.5; })()"
        ),
        true
    );

    h.js("window.__fail = false");
    h.click(".reaction-dislike");
    h.wait_pressed(0, false, true);
    assert_eq!(h.reaction_status(), "");
    assert_eq!(h.count(".reaction-message"), 0);
    assert_eq!(h.summary_text(0), "Disliked by Ana.");
}

/// A household without members shows no reaction block at all, closed or open.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn no_members_means_no_reaction_block() {
    let h = Opts::new().mcp().path("/2026-10-26").launch();
    h.member_ready();
    let none = "document.querySelectorAll('.reactions, .reaction-icons, .reaction-status, .reaction-summary, [class*=reaction]').length";
    assert_eq!(h.count(".meal"), 4);
    assert_eq!(h.js(none), 0);
    h.expand_meal(0);
    h.expand_meal(1);
    assert_eq!(h.count(".meal-details"), 2);
    assert_eq!(h.js(none), 0);
    assert_eq!(
        h.js("document.body.textContent.includes('to react') || document.body.textContent.includes('Liked by')"),
        false
    );
}

/// Names and pressed state are exposed to assistive technology.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_controls_have_accessible_names_and_state() {
    let h = Harness::reactions_page(&reaction_row(BREAKFAST, ANA, "dislike"), Some(ANA));
    assert_eq!(
        h.js(
            "(() => { const g = document.querySelector('.reaction-icons'); \
              return [g.getAttribute('role'), g.getAttribute('aria-label')]; })()"
        ),
        serde_json::json!(["group", "Reaction for Ana"])
    );
    assert_eq!(
        h.js("[...document.querySelector('.meal').querySelectorAll('.reaction-choice')].map(b => [b.tagName, b.type, b.getAttribute('aria-label'), b.textContent.trim(), b.getAttribute('aria-pressed')])"),
        serde_json::json!([
            ["BUTTON", "button", "Like for Ana", "", "false"],
            ["BUTTON", "button", "Dislike for Ana", "", "true"]
        ])
    );
    // The member's name is not shown, and the glyph is hidden from assistive technology.
    assert_eq!(h.count(".reaction-member"), 0);
    assert_eq!(
        h.js("[...document.querySelectorAll('.reaction-glyph')].every(s => s.getAttribute('aria-hidden') === 'true' && s.getAttribute('focusable') === 'false')"),
        true
    );
    // Source order is Like, then Dislike.
    assert_eq!(
        h.js("document.querySelector('.reaction-like').compareDocumentPosition(document.querySelector('.reaction-dislike')) & Node.DOCUMENT_POSITION_FOLLOWING"),
        4
    );
}

/// AC8: the toggle is a button named by the meal, described by the type and the kcal, with `aria-expanded`.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn meal_toggle_name_and_description() {
    use headless_chrome::protocol::cdp::Accessibility::GetPartialAXTree;
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    let meal_name = h.text(".meal-toggle");
    let el = h.tab.find_element(".meal-toggle").unwrap();
    let tree = h
        .tab
        .call_method(GetPartialAXTree {
            node_id: None,
            backend_node_id: Some(el.backend_node_id),
            object_id: None,
            fetch_relatives: Some(false),
        })
        .unwrap();
    let node = &tree.nodes[0];
    let value = |v: &Option<headless_chrome::protocol::cdp::Accessibility::AXValue>| {
        serde_json::to_value(v.as_ref().unwrap().value.as_ref().unwrap()).unwrap()
    };
    assert_eq!(value(&node.role), "button");
    assert_eq!(value(&node.name), meal_name.as_str());
    let description = value(&node.description);
    let description = description.as_str().unwrap();
    assert!(
        description.to_lowercase().contains("breakfast"),
        "{description}"
    );
    assert!(description.contains("kcal"), "{description}");
    let properties = serde_json::to_value(node.properties.as_ref().unwrap()).unwrap();
    assert!(
        properties
            .as_array()
            .unwrap()
            .iter()
            .any(|p| p["name"] == "expanded"),
        "{properties}"
    );
    assert_eq!(
        h.js("document.querySelector('.meal-toggle').getAttribute('aria-describedby')"),
        format!("meal-{BREAKFAST}-meta meal-{BREAKFAST}-kcal")
    );
    // The toggle's only content is the name.
    assert_eq!(
        h.js("document.querySelector('.meal-toggle').children.length"),
        0
    );
}

/// An 80-character meal name made of letters and spaces.
fn long_meal_name() -> String {
    let name: String = "Slow roasted tomato soup with white beans and basil "
        .repeat(2)
        .chars()
        .take(80)
        .collect();
    assert_eq!(name.chars().count(), 80);
    name
}

/// AC12 and AC14: at 320px each icon is at least 44px square, the icons are 8px apart, nothing overflows
/// the page, and an 80-character meal name wraps in the left column with the icons beside its first line.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reactions_fit_320px_with_touch_targets() {
    let sql = reaction_row(BREAKFAST, LONG_ID, "like") + &reaction_row(BREAKFAST, ANA, "dislike");
    let h = Opts::new()
        .mcp()
        .width(320)
        .sql(&(members_with_long_sql() + &sql))
        .path("/2026-10-26")
        .launch();
    h.exec(&format!(
        "UPDATE meals SET name = '{}' WHERE id = '{BREAKFAST}';",
        long_meal_name()
    ));
    let check = |what: &str| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            let what = format!("{what} {}", t.scheme);
            assert_eq!(
                h.js("document.documentElement.scrollWidth <= window.innerWidth"),
                true,
                "{what} overflow"
            );
            assert_eq!(
                h.js("[...document.querySelectorAll('.reaction-choice')].every(b => { \
                        const r = b.getBoundingClientRect(); return r.height >= 44 && r.width >= 44; })"),
                true,
                "{what} touch targets"
            );
            assert_eq!(
                h.js("[...document.querySelectorAll('.reaction-icons')].every(g => { \
                        const [a, b] = g.querySelectorAll('.reaction-choice'); \
                        return Math.abs(b.getBoundingClientRect().left - a.getBoundingClientRect().right - 8) <= 0.5; })"),
                true,
                "{what} gap"
            );
            // The long name wraps inside the left column, and the icons sit beside its first line.
            assert_eq!(
                h.js("(() => { const t = document.querySelector('.meal-toggle').getBoundingClientRect(); \
                      const g = document.querySelector('.reaction-icons').getBoundingClientRect(); \
                      const open = document.querySelector('.meal').classList.contains('is-open'); \
                      return t.right <= g.left + 0.5 && (open ? t.height >= 2 * 23 - 0.5 : t.height <= 23.5); })()"),
                true,
                "{what} name column"
            );
            assert_eq!(
                h.js("(() => { const t = document.querySelector('.meal-toggle').getBoundingClientRect(); \
                      const c = document.querySelector('.reaction-like').getBoundingClientRect(); \
                      const mid = (c.top + c.bottom) / 2; \
                      return mid >= t.top && mid <= t.top + 23 + 12; })()"),
                true,
                "{what} icons on the first line"
            );
        }
    };
    h.reload_as(None, "/2026-10-26");
    assert_eq!(h.count(".reaction-choice"), 8);
    check("no member");
    h.reload_as(Some(LONG_ID), "/2026-10-26");
    h.expand_meal(0);
    assert_eq!(h.pressed(0), ["true", "false"]);
    check("long name chosen");
}

/// AC14: the icons, the failure message and the summary use the design system's tokens in both themes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_tokens_apply_in_light_and_dark() {
    let h = day_with(
        &(members_sql() + &reaction_row(BREAKFAST, ANA, "like")),
        1280,
        Some(ANA),
        &[HOLD_REACTION, FAIL_REACTION],
    );
    h.expand_meal(0);
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let s = t.scheme;
        let color = |sel: &str| h.styles(sel, &["color"])[0].clone();
        let fill = |sel: &str| h.styles(&format!("{sel} .reaction-glyph"), &["fill"])[0].clone();
        // Rest: ink-muted and an outline; pressed: ink and filled.
        assert_eq!(color(".reaction-dislike"), t.rgb("ink-muted"), "{s} rest");
        assert_eq!(fill(".reaction-dislike"), "none", "{s} rest fill");
        assert_eq!(color(".reaction-like"), t.rgb("ink"), "{s} pressed");
        assert_eq!(fill(".reaction-like"), t.rgb("ink"), "{s} pressed fill");
        let glyph = h.styles(
            ".reaction-glyph",
            &["strokeWidth", "strokeLinejoin", "width", "height"],
        );
        assert_eq!(glyph, ["1.5px", "round", "20px", "20px"], "{s} glyph");
        // The summary is small, ink-muted text.
        assert_eq!(
            h.styles(".reaction-summary", &["color", "fontSize"]),
            [t.rgb("ink-muted"), "14px".to_string()],
            "{s} summary"
        );
        // Hover: ink.
        h.tab
            .find_element(".reaction-dislike")
            .unwrap()
            .move_mouse_over()
            .unwrap();
        h.wait_for(&format!(
            "getComputedStyle(document.querySelector('.reaction-dislike')).color === '{}'",
            t.rgb("ink")
        ));
        {
            use headless_chrome::browser::tab::point::Point;
            h.tab.move_mouse_to_point(Point { x: 2.0, y: 2.0 }).unwrap();
        }
        // Pending: the unpressed icon is ink-faint, the pressed one stays ink.
        h.js("window.__hold = true");
        h.click(".reaction-dislike");
        h.wait_for("document.querySelector('.reaction-dislike').disabled");
        assert_eq!(
            color(".reaction-dislike"),
            t.rgb("ink-faint"),
            "{s} disabled"
        );
        assert_eq!(
            color(".reaction-like"),
            t.rgb("ink"),
            "{s} pressed disabled"
        );
        assert_eq!(
            fill(".reaction-like"),
            t.rgb("ink"),
            "{s} pressed disabled fill"
        );
        h.js("(window.__hold = false, window.__release())");
        h.wait_pressed(0, false, true);
        // Failure: the message is small and ink-muted.
        h.js("window.__fail = true");
        h.click(".reaction-like");
        h.wait_for("document.querySelector('.reaction-message') !== null");
        assert_eq!(
            h.styles(".reaction-message", &["color", "fontSize", "lineHeight"]),
            [t.rgb("ink-muted"), "14px".to_string(), "20px".to_string()],
            "{s} message"
        );
        h.js("window.__fail = false");
        h.click(".reaction-like");
        h.wait_pressed(0, true, false);
        assert_eq!(h.count(".reaction-message"), 0);
    }
}

/// A day page for `member` (or nobody) with the scripts running before the page's own, the meals closed.
fn day_with(sql: &str, width: u32, member: Option<&str>, scripts: &[&str]) -> Harness {
    let h = Opts::new()
        .mcp()
        .width(width)
        .sql(sql)
        .path("/2026-10-26")
        .launch();
    for script in scripts {
        h.add_init_script(script);
    }
    h.reload_as(member, "/2026-10-26");
    h
}

/// The centre of a box from `box_of`.
fn centre(b: [f64; 4]) -> (f64, f64) {
    ((b[0] + b[2]) / 2.0, (b[1] + b[3]) / 2.0)
}

/// AC1: with members every row shows two icons, closed and open.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn row_icons_show_closed_and_open() {
    let h = day_with(&members_sql(), 1280, Some(ANA), &[]);
    let every_row = "[...document.querySelectorAll('.meal')].every(m => \
        m.querySelectorAll('.reaction-icons').length === 1 \
        && m.querySelectorAll('.reaction-icons .reaction-choice').length === 2 \
        && m.querySelector('.meal-head').contains(m.querySelector('.reaction-icons')))";
    assert_eq!(h.count(".meal"), 4);
    assert_eq!(h.js(every_row), true, "closed");
    assert_eq!(h.count(".meal-details"), 0);
    h.expand_all(".meal-toggle");
    assert_eq!(h.count(".meal-details"), 4);
    assert_eq!(h.js(every_row), true, "open");
    assert_eq!(h.count(".reaction-choice"), 8);
}

/// AC2: choosing an icon rates the meal and never opens or closes it.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn choosing_an_icon_never_toggles_the_meal() {
    let h = day_with(&members_sql(), 1280, Some(ANA), &[]);
    assert_eq!(h.meal_expanded(0), "false");
    let (x, y) = centre(h.box_of("document.querySelectorAll('.reaction-like')[0]"));
    h.click_xy(x, y);
    h.wait_pressed(0, true, false);
    assert_eq!(h.meal_expanded(0), "false");
    assert_eq!(h.count(".meal-details"), 0);

    h.expand_meal(0);
    let (x, y) = centre(h.box_of("document.querySelectorAll('.reaction-dislike')[0]"));
    h.click_xy(x, y);
    h.wait_pressed(0, false, true);
    assert_eq!(h.meal_expanded(0), "true");
    assert_eq!(h.count(".meal-details"), 1);
}

/// AC3: a real click anywhere else on the row toggles the meal; Enter and Space on the toggle do too.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn the_rest_of_the_row_toggles() {
    let h = day_with(&members_sql(), 1280, Some(ANA), &[]);
    let meal = "document.querySelectorAll('.meal')[0]";
    // The breakfast has a badge; its row-1 empty spot lies between the label line's last element and the kcal.
    assert_eq!(
        h.js(&format!("{meal}.querySelectorAll('.badge').length")),
        1
    );
    let mut open = false;
    for target in [
        ".meal-type",
        ".badge",
        ".meal-toggle",
        ".meal-kcal",
        ".meal-indicator",
        "EMPTY",
    ] {
        let (x, y) = if target == "EMPTY" {
            let last = h.box_of(&format!("{meal}.querySelector('.badge')"));
            let kcal = h.box_of(&format!("{meal}.querySelector('.meal-kcal')"));
            assert!(last[2] + 8.0 < kcal[0], "there is room between them");
            ((last[2] + kcal[0]) / 2.0, (last[1] + last[3]) / 2.0)
        } else {
            centre(h.box_of(&format!("{meal}.querySelector('{target}')")))
        };
        // The point hits the toggle (its ::after covers the row).
        assert_eq!(
            h.js(&format!(
                "document.elementFromPoint({x}, {y}) === {meal}.querySelector('.meal-toggle')"
            )),
            true,
            "{target} hit"
        );
        h.click_xy(x, y);
        open = !open;
        h.wait_for(&format!(
            "{meal}.querySelector('.meal-toggle').getAttribute('aria-expanded') === '{open}'"
        ));
    }
    // Keyboard: Enter and Space on the focused toggle.
    h.js(&format!("{meal}.querySelector('.meal-toggle').focus()"));
    h.press("Enter");
    open = !open;
    h.wait_for(&format!(
        "{meal}.querySelector('.meal-toggle').getAttribute('aria-expanded') === '{open}'"
    ));
    h.press(" ");
    open = !open;
    h.wait_for(&format!(
        "{meal}.querySelector('.meal-toggle').getAttribute('aria-expanded') === '{open}'"
    ));
}

/// AC4: the gap between the icons and the apron to the left of the heart take clicks and do nothing.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn the_gap_and_apron_are_inert() {
    let h = day_with(&members_sql(), 1280, Some(ANA), &[COUNT_REACTION_WRITES]);
    let heart = h.box_of("document.querySelectorAll('.reaction-like')[0]");
    let thumb = h.box_of("document.querySelectorAll('.reaction-dislike')[0]");
    let y = (heart[1] + heart[3]) / 2.0;
    for (what, x) in [
        ("gap", (heart[2] + thumb[0]) / 2.0),
        ("apron", heart[0] - 4.0),
    ] {
        assert_eq!(
            h.js(&format!(
                "document.elementFromPoint({x}, {y}).classList.contains('reaction-icons')"
            )),
            true,
            "{what} hit"
        );
        h.click_xy(x, y);
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(h.meal_expanded(0), "false", "{what}");
        assert_eq!(h.pressed(0), ["false", "false"], "{what}");
        assert_eq!(h.reaction_writes(), 0, "{what}");
    }
    assert_eq!(h.count(".meal-details"), 0);
}

/// AC7: with nobody chosen the icons are named Like and Dislike, carry no `aria-pressed` and are never filled.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_icons_without_a_member() {
    let h = day_with(
        &(members_sql() + &reaction_row(BREAKFAST, BEN, "like")),
        1280,
        None,
        &[],
    );
    h.expand_meal(0);
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal')[0].querySelectorAll('.reaction-choice')].map(b => \
              [b.getAttribute('aria-label'), b.hasAttribute('aria-pressed'), b.disabled])"),
        serde_json::json!([["Like", false, false], ["Dislike", false, false]])
    );
    assert_eq!(
        h.js("document.querySelector('.reaction-icons').getAttribute('aria-label')"),
        "Reaction"
    );
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        assert_eq!(
            h.js("[...document.querySelectorAll('.reaction-glyph')].every(g => getComputedStyle(g).fill === 'none')"),
            true,
            "{}",
            t.scheme
        );
    }
    // Choosing never writes: it moves focus to the selector.
    assert_eq!(h.summary_text(0), "Liked by Ben.");
    for path in ["/2026-10-26", "/profile"] {
        h.goto_page(path);
        h.member_ready();
        assert_eq!(
            h.js("document.body.textContent.includes('Choose who you are to react.')"),
            false,
            "{path}"
        );
    }
}

/// AC9: the summary sentence's wording, its place at the end of the open meal, and that it follows writes.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn reaction_summary_wording() {
    let h = day_with(&members_three_sql(), 1280, None, &[]);
    let set = |rows: &[(&str, &str)]| {
        let mut sql = "DELETE FROM meal_reactions;\n".to_string();
        for (member, value) in rows {
            sql += &reaction_row(BREAKFAST, member, value);
        }
        h.exec(&sql);
        h.goto_page("/2026-10-26");
        h.member_ready();
        h.expand_meal(0);
    };
    set(&[]);
    assert_eq!(h.count(".reaction-summary"), 0);
    for (side, label) in [("like", "Liked by"), ("dislike", "Disliked by")] {
        set(&[(ANA, side)]);
        assert_eq!(h.summary_text(0), format!("{label} Ana."));
        set(&[(BEN, side), (ANA, side)]);
        assert_eq!(h.summary_text(0), format!("{label} Ana and Ben."));
        set(&[(CHIARA, side), (BEN, side), (ANA, side)]);
        assert_eq!(h.summary_text(0), format!("{label} Ana, Ben and Chiara."));
    }
    set(&[(CHIARA, "dislike"), (BEN, "like"), (ANA, "like")]);
    assert_eq!(
        h.summary_text(0),
        "Liked by Ana and Ben. Disliked by Chiara."
    );
    // Plain text, the open body's last child, 16px below the tip.
    assert_eq!(
        h.js("(() => { const d = document.querySelector('.meal-details'); const p = d.lastElementChild; \
              const tip = d.querySelector('.tip').getBoundingClientRect(); \
              return [p.classList.contains('reaction-summary'), p.tagName, p.children.length, \
                      Math.abs(p.getBoundingClientRect().top - tip.bottom - 16) <= 0.5]; })()"),
        serde_json::json!([true, "P", 0, true])
    );

    // It follows a confirmed write without a reload.
    set(&[]);
    h.reload_as(Some(ANA), "/2026-10-26");
    h.expand_meal(0);
    assert_eq!(h.count(".reaction-summary"), 0);
    h.click(".reaction-like");
    h.wait_for("document.querySelector('.reaction-summary') !== null");
    assert_eq!(h.summary_text(0), "Liked by Ana.");
    h.click(".reaction-dislike");
    h.wait_for("document.querySelector('.reaction-summary').textContent === 'Disliked by Ana.'");
}

/// AC10: a closed row is the same height with and without members, and the icon boxes stay inside it.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn the_row_height_does_not_change_with_members() {
    // The whole closed row, and the name's own height, so a name that wraps differently fails too.
    let heights = "[...document.querySelectorAll('.meal-head')].flatMap(e => \
        [e.getBoundingClientRect().height, e.querySelector('.meal-toggle').getBoundingClientRect().height])";
    for width in [320, 375, 1280] {
        let bare = Opts::new().mcp().width(width).path("/2026-10-26").launch();
        bare.member_ready();
        let without: Vec<f64> = serde_json::from_value(bare.js(heights)).unwrap();
        assert_eq!(without.len(), 8);
        assert_eq!(bare.count(".reaction-choice"), 0);

        let h = day_with(&members_sql(), width, Some(ANA), &[]);
        let with: Vec<f64> = serde_json::from_value(h.js(heights)).unwrap();
        assert_eq!(with.len(), 8);
        // Every closed row is as tall as every other, with and without members.
        for v in [&without, &with] {
            for pair in v.chunks(2) {
                assert!(
                    (pair[0] - v[0]).abs() <= 0.5 && (pair[1] - 23.0).abs() <= 0.5,
                    "{width}: {v:?}"
                );
            }
        }
        for (a, b) in without.iter().zip(&with) {
            assert!((a - b).abs() <= 0.5, "{width}: {without:?} vs {with:?}");
        }
        assert_eq!(
            h.js("[...document.querySelectorAll('.reaction-choice')].every(c => { \
                    const r = c.getBoundingClientRect(); const m = c.closest('.meal-head').getBoundingClientRect(); \
                    return r.top >= m.top - 0.5 && r.bottom <= m.bottom + 0.5; })"),
            true,
            "{width} inside the row"
        );
    }
}

/// Closed rows keep the label line and the name on one line each, with ellipses; open rows wrap.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn closed_rows_keep_one_line_and_open_rows_wrap() {
    let h = day_with(&members_sql(), 320, Some(ANA), &[]);
    let name = long_meal_name();
    h.exec(&format!(
        "UPDATE meals SET name = '{name}' WHERE id = '{BREAKFAST}';"
    ));
    h.reload_as(Some(ANA), "/2026-10-26");
    h.use_theme(&LIGHT);
    let meal = |i: usize| format!("document.querySelectorAll('.meal')[{i}]");
    let toggle = |i: usize| format!("{}.querySelector('.meal-toggle')", meal(i));
    let meta = |i: usize| format!("{}.querySelector('.meal-meta')", meal(i));
    // Closed.
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal-toggle')].every(t => Math.abs(t.getBoundingClientRect().height - 23) <= 0.5)"),
        true
    );
    assert_eq!(
        h.js(&format!(
            "(() => {{ const t = {}; const s = getComputedStyle(t); \
             return [t.scrollWidth > t.clientWidth, s.textOverflow, s.whiteSpace]; }})()",
            toggle(0)
        )),
        serde_json::json!([true, "ellipsis", "nowrap"])
    );
    assert_eq!(h.js(&format!("{}.textContent", toggle(0))), name.as_str());
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal-meta')].every(m => { \
                const mids = [...m.children].map(c => { const r = c.getBoundingClientRect(); return (r.top + r.bottom) / 2; }); \
                return mids.every(t => Math.abs(t - mids[0]) <= 0.5); })"),
        true,
        "one label line"
    );
    assert_eq!(
        h.js(&format!(
            "[...{}.querySelectorAll('.badge')].some(b => b.scrollWidth > b.clientWidth \
               && getComputedStyle(b).textOverflow === 'ellipsis')",
            meta(1)
        )),
        true,
        "lunch badge is cut"
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal-indicator, .meal-type')].every(e => e.scrollWidth <= e.clientWidth)"),
        true
    );
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal')].every(m => \
                m.querySelector('.meal-meta').getBoundingClientRect().right \
                <= m.querySelector('.meal-kcal').getBoundingClientRect().left - 12 + 0.5)"),
        true,
        "label line stays left of the kcal"
    );
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= window.innerWidth"),
        true
    );
    // Real clicks: the closed name, and the cut part of lunch's label line.
    let (x, y) = centre(h.box_of(&toggle(0)));
    assert_eq!(
        h.js(&format!(
            "document.elementFromPoint({x}, {y}) === {}",
            toggle(0)
        )),
        true
    );
    h.click_xy(x, y);
    h.wait_for(&format!(
        "{}.getAttribute('aria-expanded') === 'true'",
        toggle(0)
    ));
    h.click_xy(x, y);
    h.wait_for(&format!(
        "{}.getAttribute('aria-expanded') === 'false'",
        toggle(0)
    ));
    let badges = h.box_of(&format!("{}.querySelector('.badge:last-child')", meta(1)));
    let (x, y) = ((badges[0] + badges[2]) / 2.0, (badges[1] + badges[3]) / 2.0);
    assert_eq!(
        h.js(&format!(
            "document.elementFromPoint({x}, {y}) === {}",
            toggle(1)
        )),
        true
    );
    h.click_xy(x, y);
    h.wait_for(&format!(
        "{}.getAttribute('aria-expanded') === 'true'",
        toggle(1)
    ));
    h.click_xy(x, y);
    h.wait_for(&format!(
        "{}.getAttribute('aria-expanded') === 'false'",
        toggle(1)
    ));
    // Open: both wrap, nothing is cut.
    h.expand_meal(0);
    h.expand_meal(1);
    assert_eq!(
        h.js(&format!(
            "(() => {{ const t = {}; const r = t.getBoundingClientRect(); \
             return [r.height > 23.5, getComputedStyle(t).whiteSpace !== 'nowrap', t.scrollWidth <= t.clientWidth]; }})()",
            toggle(0)
        )),
        serde_json::json!([true, true, true])
    );
    assert_eq!(
        h.js(&format!(
            "(() => {{ const m = {}; const tops = new Set([...m.children].map(c => {{ const r = c.getBoundingClientRect(); return Math.round((r.top + r.bottom) / 2 / 8); }})); \
             return [tops.size, [...m.querySelectorAll('.badge')].every(b => b.scrollWidth <= b.clientWidth)]; }})()",
            meta(1)
        )),
        serde_json::json!([2, true])
    );
    // Closing returns them to one line.
    for i in [0, 1] {
        h.js(&format!("{}.click()", toggle(i)));
    }
    h.wait_for("document.querySelectorAll('.meal-details').length === 0");
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal-toggle')].every(t => Math.abs(t.getBoundingClientRect().height - 23) <= 0.5)"),
        true
    );
}

/// AC11: `+`/`−` leads the label line, and with a mouse the row's name underlines and `+`/`−` turns ink.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn leading_indicator_and_hover() {
    use headless_chrome::browser::tab::point::Point;
    let h = day_with(&members_sql(), 1280, Some(ANA), &[]);
    assert_eq!(h.js("matchMedia('(hover: hover)').matches"), true);
    // The indicator is the label line's first element child, and nothing follows the kcal and the icons.
    assert_eq!(
        h.js("[...document.querySelectorAll('.meal')].every(m => { \
                const meta = m.querySelector('.meal-meta'); const head = m.querySelector('.meal-head'); \
                return meta.firstElementChild.classList.contains('meal-indicator') \
                  && m.querySelectorAll('.meal-indicator').length === 1 \
                  && [...head.children].map(c => c.className.split(' ')[0]).join() === 'meal-meta,meal-kcal,meal-toggle,reactions'; })"),
        true
    );
    assert_eq!(h.texts(".meal-indicator"), ["+", "+", "+", "+"]);
    h.expand_meal(0);
    assert_eq!(
        h.js("document.querySelector('.meal-indicator').textContent"),
        "\u{2212}"
    );
    // The hover rule exists only inside `@media (hover: hover)`.
    assert_eq!(
        h.js("(() => { let top = 0, inside = 0; \
              for (const sheet of document.styleSheets) for (const r of sheet.cssRules) { \
                if (r.type === 1 && r.selectorText.includes('.meal-toggle:hover')) top++; \
                if (r.type === 4 && r.conditionText.includes('hover: hover')) \
                  for (const q of r.cssRules) if (q.selectorText && q.selectorText.includes('.meal-toggle:hover')) inside++; } \
              return [top, inside >= 1]; })()"),
        serde_json::json!([0, true])
    );
    let meal = "document.querySelectorAll('.meal')[0]";
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let s = t.scheme;
        let last = h.box_of(&format!("{meal}.querySelector('.badge')"));
        let kcal = h.box_of(&format!("{meal}.querySelector('.meal-kcal')"));
        let empty = Point {
            x: (last[2] + kcal[0]) / 2.0,
            y: (last[1] + last[3]) / 2.0,
        };
        h.tab.move_mouse_to_point(empty).unwrap();
        h.wait_for("getComputedStyle(document.querySelector('.meal-toggle')).textDecorationLine === 'underline'");
        assert_eq!(
            h.styles(
                ".meal-toggle",
                &[
                    "textDecorationLine",
                    "textDecorationColor",
                    "textUnderlineOffset",
                    "textDecorationThickness"
                ]
            ),
            ["underline", &t.rgb("line-strong"), "4px", "1px"],
            "{s} row hover"
        );
        assert_eq!(
            h.styles(".meal-indicator", &["color"]),
            [t.rgb("ink")],
            "{s} indicator"
        );
        // Over the heart: no underline, the indicator rests, the heart turns ink.
        let (x, y) = centre(h.box_of(&format!("{meal}.querySelector('.reaction-like')")));
        h.tab.move_mouse_to_point(Point { x, y }).unwrap();
        h.wait_for("getComputedStyle(document.querySelector('.meal-toggle')).textDecorationLine === 'none'");
        assert_eq!(
            h.styles(".meal-indicator", &["color"]),
            [t.rgb("ink-muted")],
            "{s} indicator at rest"
        );
        assert_eq!(
            h.styles(".reaction-like", &["color"]),
            [t.rgb("ink")],
            "{s} heart"
        );
        h.tab.move_mouse_to_point(Point { x: 2.0, y: 2.0 }).unwrap();
    }
}

/// AC13: none of the old controls render, and no icon shows visible text.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn no_old_reaction_controls() {
    let h = day_with(
        &(members_sql() + &reaction_row(BREAKFAST, BEN, "like")),
        1280,
        Some(ANA),
        &[],
    );
    let clean = |what: &str| {
        h.expand_all(".meal-toggle");
        assert_eq!(
            h.count(".reaction-groups, .reaction-button, .reaction-prompt"),
            0,
            "{what}"
        );
        assert_eq!(h.count(".reaction-choice"), 8, "{what}");
        assert_eq!(
            h.js("[...document.querySelectorAll('.reaction-choice')].every(b => b.textContent.trim() === '')"),
            true,
            "{what}"
        );
    };
    clean("Ana");
    h.reload_as(None, "/2026-10-26");
    clean("nobody");
}

/// Screenshots to `target/visual/027-<state>-<width>-<scheme>.png`: no member, Ana with a like, a pending
/// write, a failed write and an open meal with a summary at 375 and 1280px, plus 320px with an 80-character name.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_027() {
    let shoot = |h: &Harness, state: &str, width: u32| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("027-{state}-{width}-{}.png", t.scheme));
        }
    };
    let sql = members_three_sql()
        + &reaction_row(BREAKFAST, ANA, "like")
        + &reaction_row(BREAKFAST, BEN, "like")
        + &reaction_row(BREAKFAST, CHIARA, "dislike");
    for width in [375, 1280] {
        let h = day_with(&sql, width, None, &[HOLD_REACTION, FAIL_REACTION]);
        assert_eq!(h.count(".reaction-choice"), 8);
        shoot(&h, "none", width);

        // An icon with nobody chosen: the viewport after the jump, with the selector, message and outline.
        emulate_reduced_motion(&h.tab);
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.reload_as(None, "/2026-10-26");
            h.click(".reaction-like");
            h.assert_prompted(t.scheme);
            h.capture_png(&format!("027-prompt-{width}-{}.png", t.scheme), false);
        }
        emulate_color_scheme(&h.tab, "light");

        if width == 375 {
            // Pointing at a closed row: the underline must show under the one-line, clipped name.
            use headless_chrome::browser::tab::point::Point;
            h.use_theme(&LIGHT);
            let b = h.box_of("document.querySelectorAll('.meal-toggle')[0]");
            h.tab
                .move_mouse_to_point(Point {
                    x: b[0] + 40.0,
                    y: (b[1] + b[3]) / 2.0,
                })
                .unwrap();
            h.wait_for("getComputedStyle(document.querySelector('.meal-toggle')).textDecorationLine === 'underline'");
            h.capture_file("027-hover-375-light.png");
            h.tab.move_mouse_to_point(Point { x: 2.0, y: 2.0 }).unwrap();
        }

        h.reload_as(Some(ANA), "/2026-10-26");
        h.wait_pressed(0, true, false);
        shoot(&h, "like", width);

        h.js("window.__hold = true");
        h.click(".reaction-dislike");
        h.wait_for("document.querySelector('.reaction-dislike').disabled");
        shoot(&h, "pending", width);
        h.js("(window.__hold = false, window.__release())");
        h.wait_pressed(0, false, true);

        h.js("window.__fail = true");
        h.click(".reaction-like");
        h.wait_for("document.querySelector('.reaction-message') !== null");
        shoot(&h, "failed", width);
        h.js("window.__fail = false");

        h.exec(&format!(
            "UPDATE meal_reactions SET value = 'like' WHERE meal_id = '{BREAKFAST}' AND member_id = '{ANA}';"
        ));
        h.reload_as(Some(ANA), "/2026-10-26");
        h.expand_meal(0);
        assert_eq!(
            h.summary_text(0),
            "Liked by Ana and Ben. Disliked by Chiara."
        );
        shoot(&h, "summary", width);
    }

    let h = day_with(&sql, 320, Some(ANA), &[]);
    h.exec(&format!(
        "UPDATE meals SET name = '{}' WHERE id = '{BREAKFAST}';",
        long_meal_name()
    ));
    h.reload_as(Some(ANA), "/2026-10-26");
    shoot(&h, "long", 320);
    h.expand_meal(0);
    h.expand_meal(1);
    shoot(&h, "long-open", 320);
}

// ---- Feature 25: quiet member selector ---------------------------------------------------------

/// Defines `probe(token)`: the computed colour of `var(--token)`.
const PROBE_JS: &str = "const probe = (v) => { const e = document.createElement('span'); \
    e.style.color = 'var(--' + v + ')'; document.body.appendChild(e); \
    const c = getComputedStyle(e).color; e.remove(); return c; };";

impl Harness {
    /// Computed colour of the first element matching `selector`.
    fn color_of(&self, selector: &str) -> String {
        self.js(&format!(
            "getComputedStyle(document.querySelector('{selector}')).color"
        ))
        .as_str()
        .unwrap()
        .to_string()
    }

    /// Computed colour of `var(--token)`.
    fn token_color(&self, token: &str) -> String {
        self.js(&format!(
            "(() => {{ {PROBE_JS} return probe('{token}'); }})()"
        ))
        .as_str()
        .unwrap()
        .to_string()
    }

    /// Switch to light, then dark, and capture `<name>-<scheme>` each time.
    fn capture_themes(&self, width: u32, name: &str) {
        for t in [LIGHT, DARK] {
            self.use_theme(&t);
            self.capture(width, &format!("{name}-{}", t.scheme));
        }
    }
}

/// Nobody chosen: only "Introduce yourself", centred, with or without members.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_unselected_shows_only_introduce() {
    for width in [1280, 375] {
        let h = Opts::new()
            .width(width)
            .sql(&members_sql())
            .path("/2026-10-28")
            .launch();
        h.member_ready();
        assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
        assert_eq!(h.texts(".member-introduce"), ["Introduce yourself"]);
        assert_eq!(
            h.count(
                ".member-choice, .member-group, .member-dot, .member-label, .member-suggestions"
            ),
            0
        );
        let c = h.js("(() => { const i = document.querySelector('.member-introduce').getBoundingClientRect(), \
            f = document.querySelector('.footer').getBoundingClientRect(); \
            return (i.left + i.right) / 2 - (f.left + f.right) / 2; })()");
        assert!(c.as_f64().unwrap().abs() <= 1.0, "{width}: {c}");
    }

    // No members: the same single link.
    let h = Opts::new().path("/2026-10-28").launch();
    h.member_ready();
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
}

/// AC2: the greeting, the name in ink, one visible "Hi, ", one announcement, focus on "Not you?", persistence.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn quiet_member_greeting_and_single_announcement() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.choose_member("Ana");
    assert_eq!(h.member_greeting(), "Hi, Ana! Not you?");
    assert_eq!(h.color_of(".member-name"), h.token_color("ink"));
    assert_eq!(h.color_of(".member-greeting"), h.token_color("ink-muted"));
    assert_eq!(h.member_status(), "Hi, Ana!");
    assert_eq!(h.visible_using_count(), 1);
    h.wait_for("document.activeElement.classList.contains('member-change')");
    assert_eq!(h.count(".member-introduce"), 0);

    h.goto_page("/2026-10-28");
    h.wait_using("Ana");
    assert_eq!(h.member_greeting(), "Hi, Ana! Not you?");
    assert_eq!(h.member_status(), "");
}

/// "Not you?" opens the empty field with focus; the saved choice stays until another one is made.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_not_you_opens_the_form() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.choose_member("Ana");
    h.click(".member-change");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    assert_eq!(h.count(".member-greeting"), 0);
    assert_eq!(h.count(".member-suggestions"), 0);
    // The saved choice stays until another one is made.
    assert_eq!(h.stored_member(), serde_json::json!(ANA));

    h.choose_member("Ben");
    assert_eq!(h.stored_member(), serde_json::json!(BEN));
    assert_eq!(h.member_greeting(), "Hi, Ben! Not you?");
}

/// The field is a combobox with a listbox of options and an active descendant.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_combobox_semantics() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.member_ready();
    h.open_member_form();
    assert_eq!(
        h.js(
            "(() => { const i = document.getElementById('member-name'); \
              return [i.getAttribute('role'), i.getAttribute('aria-autocomplete'), \
                i.getAttribute('aria-expanded'), i.getAttribute('aria-controls'), \
                i.hasAttribute('aria-activedescendant')]; })()"
        ),
        serde_json::json!(["combobox", "list", "false", "member-suggestions", false])
    );
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana"]);
    assert_eq!(
        h.js("(() => { const i = document.getElementById('member-name'); \
              const l = document.getElementById('member-suggestions'); \
              const o = [...l.querySelectorAll('li')]; \
              return [i.getAttribute('aria-expanded'), l.getAttribute('role'), \
                o.map(x => x.getAttribute('role')), o.map(x => x.getAttribute('aria-selected'))]; })()"),
        serde_json::json!(["true", "listbox", ["option"], ["false"]])
    );
    h.press("ArrowDown");
    h.wait_for(
        "document.getElementById('member-name').getAttribute('aria-activedescendant') === \
         document.querySelector('.member-option').id",
    );
    assert_eq!(
        h.js("document.querySelector('.member-option').getAttribute('aria-selected')"),
        "true"
    );
    // Radios and pressed buttons are gone.
    assert_eq!(
        h.count(".member input[type=radio], .member [role=radio], .member [aria-pressed]"),
        0
    );
}

/// AC5 and the Focus section: every focus move.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn quiet_member_focus_moves() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    // With nobody chosen, a reaction icon on a day's first meal opens the form and focuses its field
    // (the 28th has no meals, so this step runs on the 26th).
    h.goto_page("/2026-10-26");
    h.member_ready();
    h.click(".reaction-like");
    h.wait_for("document.activeElement.id === 'member-name'");
    h.goto_page("/2026-10-28");
    h.member_ready();
    // Cancel closes the form, clears the field, and focuses "Introduce yourself".
    h.type_member_name("Dara");
    h.click(".member-cancel");
    h.wait_for("document.querySelector('.member-form') === null");
    assert!(h.active_class().contains("member-introduce"));
    h.click(".member-introduce");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    h.click(".member-cancel");
    h.wait_for("document.querySelector('.member-form') === null");
    // Add by its link adds and chooses, with focus on "Not Cleo?".
    h.type_member_name("Cleo");
    h.click(".member-add");
    h.wait_using("Cleo");
    h.wait_for("document.activeElement.classList.contains('member-change')");
    // Enter does the same, from "Not you?".
    h.type_member_name("Dara");
    h.press("Enter");
    h.wait_using("Dara");
    h.wait_for("document.activeElement.classList.contains('member-change')");
    // A taken name chooses that member.
    h.type_member_name("ana");
    h.click(".member-add");
    h.wait_using("Ana");
    h.wait_for("document.activeElement.classList.contains('member-change')");
    // Escape closes the form, clears the field, and focuses "Not you?" (last: a real click
    // after a CDP Escape key press finds no node in this driver).
    h.type_member_name("Dara");
    h.press("Escape");
    h.press("Escape");
    h.wait_for("document.querySelector('.member-form') === null");
    assert!(h.active_class().contains("member-change"));
    h.js("document.querySelector('.member-change').click()");
    h.wait_for("document.activeElement === document.getElementById('member-name')");
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
}

/// AC7: a failed list load names one link, "Try again", after a plain sentence.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn quiet_member_load_error_has_one_link() {
    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.add_init_script(FAIL_FIRST_LIST);
    h.goto_page("/2026-10-28");
    h.wait_for("document.querySelector('.member-retry') !== null");
    assert_eq!(
        h.member_status(),
        "Couldn't load household members. Try again"
    );
    assert_eq!(h.texts(".member-status button"), ["Try again"]);
    assert_eq!(h.count(".member-status a"), 0);
    assert_eq!(
        h.js("(() => { const p = document.querySelector('.member-status p'); const n = p.firstChild; \
              return [n.nodeType, n.textContent.trim(), n.parentElement === p]; })()"),
        serde_json::json!([3, "Couldn't load household members.", true])
    );
    h.click(".member-retry");
    h.wait_for("document.querySelector('.member-introduce') !== null");
    assert_eq!(h.texts(".member button"), ["Introduce yourself"]);
    assert_eq!(h.member_status(), "");
}

/// AC9: no Buttons or Text field in the selector in any state, and the old words are gone.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn quiet_member_renders_no_buttons() {
    let clean = |h: &Harness, what: &str| {
        assert_eq!(h.count(".member .button, .member .text-field"), 0, "{what}");
        assert_eq!(
            h.js("(() => { const t = document.body.textContent; \
                  return t.includes('Choose who you are') || t.includes('Add and choose'); })()"),
            false,
            "{what}"
        );
    };
    // A page with an open meal and nobody chosen: two outline icons, no prompt text.
    let h = Harness::reactions_page("", None);
    assert_eq!(h.texts(".reaction-choice"), [""; 8]);
    clean(&h, "unselected");
    h.open_member_form();
    clean(&h, "form");
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana"]);
    clean(&h, "suggestions");
    h.press("Escape");
    h.press("Escape");
    h.wait_for("document.querySelector('.member-form') === null");
    h.open_member_form();
    h.press("Enter");
    h.wait_for("document.querySelector('.member-status').textContent.startsWith('Couldn')");
    clean(&h, "failed add");
    h.js("document.querySelector('.member-cancel').click()");
    h.wait_for("document.querySelector('.member-form') === null");
    h.choose_member("Ana");
    clean(&h, "selected");
    h.open_member_form();
    clean(&h, "not you");

    let h = Opts::new().sql(&members_sql()).path("/2026-10-28").launch();
    h.add_init_script(FAIL_FIRST_LIST);
    h.goto_page("/2026-10-28");
    h.wait_for("document.querySelector('.member-retry') !== null");
    clean(&h, "load error");
}

/// AC10: in flight, every link is disabled and `ink-faint`, no list shows while typing, and Escape and Cancel do nothing.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn quiet_member_in_flight_styles() {
    let h = Opts::new()
        .mcp()
        .sql(&members_sql())
        .path("/2026-10-28")
        .launch();
    h.add_init_script(HOLD_POST);
    h.goto_page("/2026-10-28");
    h.member_ready();
    h.choose_member("Ana");
    h.type_member_name("Cleo");
    h.js("window.__hold = true");
    h.click(".member-add");
    h.wait_for("document.querySelector('.member-add').disabled");
    assert_eq!(
        h.js("[...document.querySelectorAll('.member button')].every(b => b.disabled && b.classList.contains('member-link'))"),
        true
    );
    let faint = h.token_color("ink-faint");
    assert_eq!(h.color_of(".member-add"), faint);
    assert_eq!(h.color_of(".member-cancel"), faint);
    // Typing a draft that matches a member opens no list.
    h.js("document.getElementById('member-name').focus()");
    for _ in 0..4 {
        h.press("Backspace");
    }
    h.tab.type_str("be").unwrap();
    h.wait_for("document.getElementById('member-name').value === 'be'");
    assert_eq!(h.count(".member-suggestions"), 0);
    h.press("Escape");
    // (A real click after a CDP Escape key press finds no node in this driver; click from the page.)
    h.js("document.querySelector('.member-cancel').click()");
    assert_eq!(h.count(".member-form"), 1);
    h.js("window.__release()");
    h.wait_using("Cleo");
}

// ---- Feature 29: member selector with name suggestions -----------------------------------------

const DANIEL: &str = "000000c1-0000-4000-8000-000000000005";
const JOANNA: &str = "000000c1-0000-4000-8000-000000000006";
const ILKER: &str = "000000c1-0000-4000-8000-000000000007";

/// Ana, Ben, DANIEL and Joanna.
fn members_suggest_sql() -> String {
    member_row(ANA, "Ana")
        + &member_row(BEN, "Ben")
        + &member_row(DANIEL, "DANIEL")
        + &member_row(JOANNA, "Joanna")
}

/// Eight names that contain "an": three start with it, five do not. Inserted out of order.
fn members_eight_sql() -> String {
    let names = [
        "Manny", "Anton", "Hannah", "Anabel", "Luanne", "Banana", "Anders", "Joanna",
    ];
    names
        .iter()
        .enumerate()
        .map(|(i, n)| member_row(&format!("000000c1-0000-4000-8000-0000000002{i:02}"), n))
        .collect()
}

impl Harness {
    /// Replace whatever the field holds with `text`.
    fn retype_member_name(&self, text: &str) {
        self.js("document.getElementById('member-name').select()");
        self.tab.type_str(text).unwrap();
        self.wait_for(&format!(
            "document.getElementById('member-name').value === {}",
            serde_json::to_string(text).unwrap()
        ));
    }

    /// For each row in DOM order, the texts of its `<mark>`s.
    fn option_marks(&self) -> serde_json::Value {
        self.js("[...document.querySelectorAll('.member-option')].map(o => [...o.querySelectorAll('mark')].map(m => m.textContent))")
    }

    /// The requests the page recorded (see `RECORD_REQUESTS`).
    fn recorded(&self) -> Vec<String> {
        serde_json::from_value(self.js("JSON.parse(sessionStorage.getItem('sent') || '[]')"))
            .unwrap()
    }

    fn field_is_focused(&self) -> bool {
        self.js("document.activeElement === document.getElementById('member-name')") == true
    }
}

/// AC3: matches are case-insensitive, best matches nearest the field, with the match marked.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_matching_marks_the_match() {
    let h = Opts::new()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("a").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    assert_eq!(h.option_marks(), serde_json::json!([["A"], ["A"], ["a"]]));
    // The best match is the row nearest the field, and the rows stack away from it.
    assert_eq!(
        h.js("(() => { const t = [...document.querySelectorAll('.member-option')].map(o => o.getBoundingClientRect().top); \
              return t[0] > t[1] && t[1] > t[2]; })()"),
        true
    );
    assert_eq!(
        h.js("document.getElementById('member-name').getAttribute('aria-expanded')"),
        "true"
    );
    assert_eq!(h.active_option(), serde_json::Value::Null);

    h.retype_member_name("BEN");
    h.wait_options(&["Ben"]);
    assert_eq!(h.option_marks(), serde_json::json!([["Ben"]]));

    // Surrounding spaces do not matter; nothing matching shows no list.
    h.retype_member_name(" an ");
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    h.retype_member_name("x");
    h.wait_options(&[]);
    assert_eq!(h.count(".member-suggestions"), 0);
    assert_eq!(
        h.js("document.getElementById('member-name').getAttribute('aria-expanded')"),
        "false"
    );
    h.retype_member_name("   ");
    h.wait_options(&[]);
}

/// AC4: names that start with the draft come first, each group in household order, at most six rows.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_order_and_limit() {
    let h = Opts::new()
        .sql(&members_eight_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Anabel", "Anders", "Anton", "Banana", "Hannah", "Joanna"]);
    assert_eq!(h.count(".member-option"), 6);
    // The seventh and eighth names never show, however the draft grows or shrinks.
    h.retype_member_name("n");
    h.wait_for("document.querySelectorAll('.member-option').length === 6");
}

/// A member added from the page (201), or chosen by a 409 for a name the page hadn't seen, takes the household's place in the list.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_add_keeps_household_order() {
    let h = Opts::new()
        .mcp()
        .sql(&(member_row(ANA, "Ana") + &member_row(BEN, "Ava")))
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.type_member_name("Aaron");
    h.click(".member-add");
    h.wait_using("Aaron");
    // The quiet reload reorders the list without touching the announcement.
    h.settle();
    assert_eq!(h.member_status(), "Hi, Aaron!");
    h.open_member_form();
    h.tab.type_str("a").unwrap();
    h.wait_options(&["Aaron", "Ana", "Ava"]);

    // A member the page hasn't seen, who sorts first.
    h.exec(&member_row(JOANNA, "Aa"));
    h.retype_member_name("aa");
    h.press("Enter");
    h.wait_using("Aa");
    h.open_member_form();
    h.tab.type_str("a").unwrap();
    h.wait_options(&["Aa", "Aaron", "Ana", "Ava"]);
}

/// The reload after an add is part of the add: until it lands, the links stay disabled and no list shows;
/// then focus reaches "Not you?" and the list is in household order.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_add_refresh_stays_in_flight() {
    let hold_get = "(() => { const f = window.fetch; window.__holdGet = false; \
        window.fetch = function (u, o) { \
          if (window.__holdGet && u === '/api/members' && !(o && o.method)) { \
            return new Promise((resolve) => { window.__releaseGet = () => resolve(f.call(window, u, o)); }); } \
          return f.apply(this, arguments); }; })();";
    let h = Opts::new()
        .mcp()
        .sql(&(member_row(ANA, "Ana") + &member_row(BEN, "Ava")))
        .path("/2026-10-28")
        .launch();
    h.add_init_script(hold_get);
    h.goto_page("/2026-10-28");
    h.member_ready();
    h.type_member_name("Aaron");
    h.js("window.__holdGet = true");
    h.click(".member-add");
    h.wait_using("Aaron");
    h.wait_for("window.__releaseGet !== undefined");
    // Announced at once, but still in flight.
    assert_eq!(h.member_status(), "Hi, Aaron!");
    assert_eq!(
        h.js("[...document.querySelectorAll('.member button')].every(b => b.disabled)"),
        true
    );
    assert_eq!(h.count(".member-form, .member-option"), 0);
    h.settle();
    assert_eq!(
        h.js("document.querySelector('.member-change').disabled"),
        true
    );
    assert_eq!(h.js("document.activeElement === document.body"), true);

    h.js("window.__releaseGet()");
    h.wait_for("!document.querySelector('.member-change').disabled");
    // Focus waits for the link to be enabled, then lands on it.
    h.wait_for("document.activeElement.classList.contains('member-change')");
    h.open_member_form();
    h.tab.type_str("a").unwrap();
    h.wait_options(&["Aaron", "Ana", "Ava"]);
}

/// A name whose length changes when lower-cased shows without a `<mark>`.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_length_changing_name_has_no_mark() {
    let h = Opts::new()
        .sql(&(members_suggest_sql() + &member_row(ILKER, "İlker")))
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("ker").unwrap();
    h.wait_options(&["İlker"]);
    assert_eq!(h.option_marks(), serde_json::json!([[]]));
    // Another name in the same list still gets its mark.
    h.retype_member_name("an");
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    assert_eq!(h.count(".member-option mark"), 3);
}

/// AC5: a row's mousedown keeps focus in the field; the click chooses, focuses "Not you?" and announces once.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_pointer_choice() {
    let h = Opts::new()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    assert_eq!(
        h.js("(() => { const e = new MouseEvent('mousedown', { bubbles: true, cancelable: true }); \
              document.querySelectorAll('.member-option')[1].dispatchEvent(e); return e.defaultPrevented; })()"),
        true
    );
    assert!(h.field_is_focused());
    assert_eq!(h.count(".member-option"), 3);

    h.tab.find_elements(".member-option").unwrap()[1]
        .click()
        .unwrap();
    h.wait_using("DANIEL");
    assert_eq!(h.stored_member(), serde_json::json!(DANIEL));
    assert_eq!(h.member_greeting(), "Hi, DANIEL! Not you?");
    h.wait_for("document.activeElement.classList.contains('member-change')");
    assert_eq!(h.count(".member-form, .member-suggestions"), 0);
    assert_eq!(h.member_status(), "Hi, DANIEL!");
    assert_eq!(h.visible_using_count(), 1);

    // The chosen member is suggested like anyone else, and the draft was cleared.
    h.open_member_form();
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    h.tab.type_str("dan").unwrap();
    h.wait_options(&["DANIEL"]);
}

/// AC6: ArrowUp and ArrowDown move the active row, wrap at both ends, keep focus in the field, and do nothing with no list.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_arrow_keys_wrap() {
    let h = Opts::new()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();

    // No list: the arrows do nothing.
    h.tab.type_str("x").unwrap();
    h.wait_options(&[]);
    for key in ["ArrowUp", "ArrowDown"] {
        h.press(key);
        assert_eq!(h.active_option(), serde_json::Value::Null, "{key}");
        assert_eq!(h.count(".member-suggestions"), 0, "{key}");
    }

    // Rows in DOM order: Ana (best), DANIEL, Joanna (farthest).
    h.retype_member_name("a");
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    let step = |key: &str, expected: &str| {
        h.press(key);
        h.wait_for(&format!(
            "(() => {{ const o = document.querySelector('.member-option[aria-selected=true]'); \
               return o !== null && o.textContent === '{expected}' \
                 && document.getElementById('member-name').getAttribute('aria-activedescendant') === o.id; }})()"
        ));
        assert_eq!(h.selected_option(), serde_json::json!(expected), "{key}");
        assert_eq!(
            h.js("document.querySelectorAll('.member-option[aria-selected=true]').length"),
            1
        );
        assert!(h.field_is_focused(), "{key}");
    };
    // ArrowUp: none -> best, then toward weaker matches, then wraps to the best.
    step("ArrowUp", "Ana");
    step("ArrowUp", "DANIEL");
    step("ArrowUp", "Joanna");
    step("ArrowUp", "Ana");
    // ArrowDown from the best wraps to the farthest, then toward the field.
    step("ArrowDown", "Joanna");
    step("ArrowDown", "DANIEL");
    step("ArrowDown", "Ana");
    step("ArrowDown", "Joanna");

    // Typing clears the active row; ArrowDown from no active row lands on the farthest.
    h.tab.type_str("n").unwrap();
    h.wait_for("document.getElementById('member-name').value === 'an'");
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    assert_eq!(h.active_option(), serde_json::Value::Null);
    assert_eq!(h.selected_option(), serde_json::Value::Null);
    step("ArrowDown", "Joanna");
}

/// AC6 and AC7: Enter on an active row chooses it without a request; Enter with none adds; Escape closes the list, then the form.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_enter_and_escape() {
    let h = Opts::new()
        .mcp()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.add_init_script(RECORD_REQUESTS);
    h.goto_page("/2026-10-28");
    h.member_ready();
    let members_before = h.server_members().len();
    let posts = |h: &Harness| {
        h.recorded()
            .iter()
            .filter(|s| s.starts_with("POST /api/members"))
            .count()
    };

    // Escape closes the list first, keeping the form and the draft; the next Escape cancels.
    h.open_member_form();
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    h.press("ArrowUp");
    h.wait_for("document.querySelector('.member-option[aria-selected=true]') !== null");
    h.press("Escape");
    h.wait_for("document.querySelector('.member-suggestions') === null");
    assert_eq!(h.count(".member-form"), 1);
    assert_eq!(h.js("document.getElementById('member-name').value"), "an");
    assert_eq!(h.active_option(), serde_json::Value::Null);
    assert!(h.field_is_focused());
    // With the list closed the arrows do nothing.
    h.press("ArrowDown");
    assert_eq!(h.count(".member-suggestions"), 0);
    h.press("Escape");
    h.wait_for("document.querySelector('.member-form') === null");
    assert!(h.active_class().contains("member-introduce"));

    // Enter with a row active chooses that member and sends nothing.
    h.open_member_form();
    assert_eq!(h.js("document.getElementById('member-name').value"), "");
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    h.press("ArrowUp");
    h.press("ArrowUp");
    h.wait_for("document.querySelector('.member-option[aria-selected=true]') !== null && document.querySelector('.member-option[aria-selected=true]').textContent === 'DANIEL'");
    h.press("Enter");
    h.wait_using("DANIEL");
    assert_eq!(posts(&h), 0);
    assert_eq!(h.stored_member(), serde_json::json!(DANIEL));
    h.wait_for("document.activeElement.classList.contains('member-change')");

    // Enter with no active row adds the draft; an existing name is chosen, not created.
    h.open_member_form();
    h.tab.type_str("ben").unwrap();
    h.wait_options(&["Ben"]);
    h.press("Enter");
    h.wait_using("Ben");
    assert_eq!(posts(&h), 1);
    assert_eq!(h.stored_member(), serde_json::json!(BEN));
    assert_eq!(h.server_members().len(), members_before);
    assert_eq!(h.member_status(), "Hi, Ben!");
}

/// Focus leaving the field closes the list; typing opens it again.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_blur_closes_the_list() {
    let h = Opts::new()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    h.press("ArrowUp");
    h.wait_for("document.querySelector('.member-option[aria-selected=true]') !== null");
    h.js("document.querySelector('a.footer-link').focus()");
    h.wait_for("document.querySelector('.member-suggestions') === null");
    assert_eq!(
        h.js("document.getElementById('member-name').getAttribute('aria-expanded')"),
        "false"
    );
    assert_eq!(h.active_option(), serde_json::Value::Null);
    assert_eq!(h.js("document.getElementById('member-name').value"), "an");
    assert_eq!(h.count(".member-form"), 1);

    h.js("document.getElementById('member-name').focus()");
    h.tab.type_str("a").unwrap();
    h.wait_options(&["Ana"]);
}

/// AC12: the list opens above the field, is not clipped, has rows of at least 44px, and never overflows the column.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_list_layout() {
    let measure = "(() => { \
        const l = document.querySelector('.member-suggestions'); \
        l.scrollIntoView({ block: 'center' }); \
        const f = document.getElementById('member-name').getBoundingClientRect(), r = l.getBoundingClientRect(); \
        const rows = [...l.querySelectorAll('.member-option')]; \
        const hit = rows.every((o) => { const b = o.getBoundingClientRect(); \
          const e = document.elementFromPoint((b.left + b.right) / 2, (b.top + b.bottom) / 2); \
          return e !== null && e.closest('.member-option') === o; }); \
        const clips = []; \
        for (let e = l.parentElement; e !== null; e = e.parentElement) { \
          const s = getComputedStyle(e); \
          if (s.overflowX !== 'visible' || s.overflowY !== 'visible') clips.push(e.className || e.tagName); } \
        const tops = rows.map((o) => o.getBoundingClientRect().top); \
        return { gap: f.top - r.bottom, left: r.left - f.left, right: r.right, left_edge: r.left, \
          width: innerWidth, rows: rows.map((o) => o.getBoundingClientRect().height), hit, clips, \
          ordered: tops.every((t, i) => i === 0 || tops[i - 1] > t), \
          overflow: document.documentElement.scrollWidth - document.documentElement.clientWidth, \
          position: getComputedStyle(l).position }; })()";

    for (width, sql, draft, rows) in [
        (375, members_suggest_sql(), "an", 3),
        (1280, members_suggest_sql(), "an", 3),
        (320, members_with_long_sql(), "maxi", 1),
    ] {
        let h = Opts::new()
            .width(width)
            .sql(&sql)
            .path("/2026-10-26")
            .launch();
        h.member_ready();
        h.open_member_form();
        h.tab.type_str(draft).unwrap();
        h.wait_for(&format!(
            "document.querySelectorAll('.member-option').length === {rows}"
        ));
        let m = h.js(measure);
        let num = |k: &str| m[k].as_f64().unwrap();
        assert_eq!(m["position"], "absolute", "{width}: {m}");
        assert!((num("gap") - 4.0).abs() <= 1.0, "{width}: {m}");
        assert!(num("left").abs() <= 1.0, "{width}: {m}");
        assert!(num("right") <= num("width") + 0.5, "{width}: {m}");
        assert!(num("left_edge") >= -0.5, "{width}: {m}");
        assert!(num("overflow") <= 0.0, "{width}: {m}");
        assert_eq!(m["hit"], true, "{width}: {m}");
        assert_eq!(m["clips"], serde_json::json!([]), "{width}: {m}");
        assert_eq!(m["ordered"], true, "{width}: {m}");
        for height in m["rows"].as_array().unwrap() {
            assert!(height.as_f64().unwrap() >= 44.0, "{width}: {m}");
        }
        assert!(h.field_is_focused());
    }

    // The 80-character name wraps in its row and in the greeting.
    let h = Opts::new()
        .width(320)
        .sql(&members_with_long_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    h.choose_member(&long_member_name());
    assert_eq!(
        h.js("document.documentElement.scrollWidth <= document.documentElement.clientWidth"),
        true
    );
}

/// AC13: the list, rows and mark follow the tokens in light and dark.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_styles_follow_tokens() {
    let h = Opts::new()
        .sql(&members_suggest_sql())
        .path("/2026-10-28")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("an").unwrap();
    h.wait_options(&["Ana", "DANIEL", "Joanna"]);
    h.press("ArrowUp");
    h.press("ArrowUp");
    h.wait_for("document.querySelector('.member-option[aria-selected=true]') !== null && document.querySelector('.member-option[aria-selected=true]').textContent === 'DANIEL'");
    for t in [LIGHT, DARK] {
        h.use_theme(&t);
        let s = h.js("(() => { const cs = (e) => getComputedStyle(e); \
            const l = document.querySelector('.member-suggestions'); \
            const rows = [...l.querySelectorAll('.member-option')]; \
            const mark = rows[0].querySelector('mark'); \
            return { bg: cs(l).backgroundColor, border: cs(l).borderTopColor, bw: cs(l).borderTopWidth, \
              radius: cs(l).borderTopLeftRadius, \
              rest: cs(rows[0]).color, restbg: cs(rows[0]).backgroundColor, \
              active: cs(rows[1]).color, activebg: cs(rows[1]).backgroundColor, \
              size: cs(rows[0]).fontSize, line: cs(rows[0]).lineHeight, \
              mark: cs(mark).color, markweight: cs(mark).fontWeight, markbg: cs(mark).backgroundColor }; })()");
        let what = t.scheme;
        assert_eq!(s["bg"], h.token_color("surface"), "{what}: {s}");
        assert_eq!(s["border"], h.token_color("line"), "{what}: {s}");
        assert_eq!(s["bw"], "1px", "{what}: {s}");
        assert_eq!(s["radius"], "0px", "{what}: {s}");
        assert_eq!(s["rest"], h.token_color("ink-muted"), "{what}: {s}");
        assert_eq!(s["restbg"], "rgba(0, 0, 0, 0)", "{what}: {s}");
        assert_eq!(s["active"], h.token_color("ink"), "{what}: {s}");
        assert_eq!(
            s["activebg"],
            h.token_color("surface-sunken"),
            "{what}: {s}"
        );
        assert_eq!(s["size"], "14px", "{what}: {s}");
        assert_eq!(s["line"], "20px", "{what}: {s}");
        assert_eq!(s["mark"], h.token_color("ink"), "{what}: {s}");
        assert_eq!(s["markweight"], "600", "{what}: {s}");
        assert_eq!(s["markbg"], "rgba(0, 0, 0, 0)", "{what}: {s}");
    }
}

/// Screenshots (day and household pages; 375 and 1280 px; light and dark): no one chosen, the form with
/// three suggestions, the form with no match, Ana chosen, the load error; then 320 px with the long name.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn member_suggest_screenshots() {
    let shoot = |h: &Harness, page: &str, state: &str, width: u32| {
        for t in [LIGHT, DARK] {
            h.use_theme(&t);
            h.capture_file(&format!("029-{page}-{state}-{width}-{}.png", t.scheme));
        }
    };
    for (page, path) in [("day", "/2026-10-26"), ("household", "/profile")] {
        for width in [375, 1280] {
            let h = Opts::new()
                .width(width)
                .sql(&members_suggest_sql())
                .path(path)
                .launch();
            h.member_ready();
            shoot(&h, page, "unselected", width);
            h.open_member_form();
            h.tab.type_str("an").unwrap();
            h.wait_options(&["Ana", "DANIEL", "Joanna"]);
            shoot(&h, page, "suggestions", width);
            h.retype_member_name("x");
            h.wait_options(&[]);
            shoot(&h, page, "no-match", width);
            h.press("Escape");
            h.wait_for("document.querySelector('.member-form') === null");
            h.choose_member("Ana");
            shoot(&h, page, "selected", width);

            let h = Opts::new()
                .width(width)
                .sql(&members_suggest_sql())
                .path(path)
                .launch();
            h.add_init_script(FAIL_FIRST_LIST);
            h.goto_page(path);
            h.wait_for("document.querySelector('.member-retry') !== null");
            shoot(&h, page, "load-error", width);
        }
    }

    let h = Opts::new()
        .width(320)
        .sql(&members_with_long_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    h.open_member_form();
    h.tab.type_str("maxi").unwrap();
    h.wait_for("document.querySelectorAll('.member-option').length === 1");
    shoot(&h, "day", "long-list", 320);
    h.js("document.querySelector('.member-option').click()");
    h.wait_using(&long_member_name());
    shoot(&h, "day", "long-greeting", 320);

    // The form a reaction icon opened, with the prompt message.
    let h = Opts::new()
        .width(375)
        .sql(&members_suggest_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    h.expand_meal(0);
    h.wait_for("document.querySelector('.reaction-like') !== null");
    h.click(".reaction-like");
    h.assert_prompted("screenshot");
    shoot(&h, "day", "prompted", 375);
}

/// Screenshots of the day page and the household page: unselected, selected, load error;
/// at 375 and 1280 px, light and dark. Then 320 px with the 80-character name.
#[test]
#[ignore = "requires Google Chrome; run: cargo test --test browser -- --ignored"]
fn visual_capture_025() {
    for (page, path) in [("day", "/2026-10-26"), ("profile", "/profile")] {
        for width in [375, 1280] {
            let h = Opts::new()
                .mcp()
                .width(width)
                .sql(&members_sql())
                .path(path)
                .launch();
            h.member_ready();
            h.capture_themes(width, &format!("member25-{page}-unselected"));
            h.choose_member("Ana");
            h.capture_themes(width, &format!("member25-{page}-selected"));

            let h = Opts::new()
                .width(width)
                .sql(&members_sql())
                .path(path)
                .launch();
            h.add_init_script(FAIL_FIRST_LIST);
            h.goto_page(path);
            h.wait_for("document.querySelector('.member-retry') !== null");
            h.capture_themes(width, &format!("member25-{page}-load-error"));
        }
    }

    let h = Opts::new()
        .mcp()
        .width(320)
        .sql(&members_with_long_sql())
        .path("/2026-10-26")
        .launch();
    h.member_ready();
    h.capture_themes(320, "member25-day-long-unselected");
    h.choose_member(&long_member_name());
    h.capture_themes(320, "member25-day-long-selected");
}
