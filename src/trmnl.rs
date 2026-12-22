//! Today's menu on a TRMNL display (feature 30): a background task that sends the menu to a TRMNL
//! private plugin's webhook at startup, when a saved plan changes it, and when the date changes.
use crate::calendar::{self, Clock};
use crate::model::Meal;
use crate::queries;
use axum::http::Uri;
use chrono::NaiveDate;
use serde::Serialize;
use sqlx::SqlitePool;
use std::ffi::OsStr;
use std::fmt;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Notify, oneshot};
use tokio::time::{MissedTickBehavior, interval};

const VARIABLE: &str = "SOUS_TRMNL_WEBHOOK_URL";

/// A TRMNL webhook URL. It is a secret: no Display, and Debug prints a placeholder.
#[derive(Clone)]
pub struct WebhookUrl(Uri);

impl fmt::Debug for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("WebhookUrl(<secret>)")
    }
}

/// Parse `SOUS_TRMNL_WEBHOOK_URL`. Unset or empty is `Ok(None)`: the feature is off.
/// The error names the variable and never contains the value.
pub fn parse_webhook_url(value: Option<&OsStr>) -> Result<Option<WebhookUrl>, String> {
    let Some(value) = value.filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    value
        .to_str()
        .and_then(|text| text.parse::<Uri>().ok())
        .filter(|uri| {
            matches!(uri.scheme_str(), Some("http" | "https"))
                && uri.host().is_some_and(|host| !host.is_empty())
        })
        .map(|uri| Some(WebhookUrl(uri)))
        .ok_or_else(|| format!("invalid {VARIABLE}: expected an absolute http or https URL"))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Menu {
    weekday: String,
    date: String,
    short_date: String,
    meals: Vec<MenuMeal>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MenuMeal {
    #[serde(rename = "type")]
    kind: &'static str,
    dishes: Vec<String>,
}

impl Menu {
    /// Breakfast, lunch and dinner in that order, each with its dishes in plan order. Snacks are left out.
    pub fn new(date: NaiveDate, meals: &[Meal]) -> Self {
        let meals = ["Breakfast", "Lunch", "Dinner"]
            .into_iter()
            .filter_map(|kind| {
                let dishes: Vec<String> = meals
                    .iter()
                    .filter(|meal| meal.kind == kind)
                    .map(|meal| meal.name.clone())
                    .collect();
                (!dishes.is_empty()).then_some(MenuMeal { kind, dishes })
            })
            .collect();
        Menu {
            weekday: date.format("%A").to_string(),
            date: date.format("%B %-d").to_string(),
            short_date: calendar::short_date(date),
            meals,
        }
    }
}

/// How often the date is checked, and how long one send may take.
pub struct Timing {
    pub check_interval: Duration,
    pub send_timeout: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            check_interval: Duration::from_secs(5 * 60),
            send_timeout: Duration::from_secs(10),
        }
    }
}

enum SendError {
    Status(u16),
    Failed(String),
}

/// Runs until dropped. `saved` is notified after every successful `save_week`.
///
/// `accepted` is the last menu TRMNL accepted, with its date. A failed send or read clears it, so the next
/// check tries again even on the same day.
pub async fn run(
    url: WebhookUrl,
    pool: SqlitePool,
    clock: Clock,
    saved: Arc<Notify>,
    timing: Timing,
) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(timing.send_timeout))
        .max_redirects(0)
        .max_redirects_will_error(false)
        .http_status_as_error(false)
        .proxy(None)
        .max_idle_connections(0)
        .build()
        .into();
    let mut accepted: Option<(NaiveDate, Menu)> = None;
    let mut ticker = interval(timing.check_interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    loop {
        let after_save = tokio::select! {
            _ = saved.notified() => true,
            _ = ticker.tick() => false,
        };
        if !after_save
            && accepted
                .as_ref()
                .is_some_and(|(date, _)| *date == clock.today())
        {
            continue;
        }
        let today = clock.today();
        let menu = match load_menu(&pool, today).await {
            Ok(menu) => menu,
            Err(error) => {
                tracing::error!(%error, "reading today's menu for TRMNL failed");
                accepted = None;
                continue;
            }
        };
        if accepted
            .as_ref()
            .is_some_and(|(date, last)| *date == today && *last == menu)
        {
            continue;
        }
        match send(&agent, &url, &menu).await {
            Ok(()) => {
                tracing::debug!("TRMNL accepted today's menu");
                accepted = Some((today, menu));
            }
            Err(SendError::Status(status)) => {
                tracing::error!(status, "TRMNL rejected today's menu");
                accepted = None;
            }
            Err(SendError::Failed(reason)) => {
                tracing::error!(reason, "sending today's menu to TRMNL failed");
                accepted = None;
            }
        }
    }
}

async fn load_menu(pool: &SqlitePool, today: NaiveDate) -> Result<Menu, sqlx::Error> {
    let (iso_year, iso_week) = calendar::iso_week_of(today);
    let week = queries::load_week(pool, iso_year, iso_week).await?;
    let date = today.format("%Y-%m-%d").to_string();
    let meals = week
        .as_ref()
        .and_then(|week| week.days.iter().find(|day| day.date == date))
        .map_or(&[][..], |day| &day.meals[..]);
    Ok(Menu::new(today, meals))
}

/// `ureq` blocks, so each send runs on its own thread. Not `spawn_blocking`: dropping the Tokio runtime waits
/// for blocking tasks, so a send in progress would delay shutdown by up to the send timeout. A plain thread
/// ends with the process.
async fn send(agent: &ureq::Agent, url: &WebhookUrl, menu: &Menu) -> Result<(), SendError> {
    let body = serde_json::json!({ "merge_variables": menu }).to_string();
    let (tx, rx) = oneshot::channel();
    let agent = agent.clone();
    let uri = url.0.clone();
    std::thread::Builder::new()
        .name("trmnl-send".into())
        .spawn(move || {
            let _ = tx.send(post(&agent, uri, body));
        })
        .map_err(|_| SendError::Failed("could not start the send".into()))?;
    rx.await
        .unwrap_or_else(|_| Err(SendError::Failed("send ended without a result".into())))
}

fn post(agent: &ureq::Agent, uri: Uri, body: String) -> Result<(), SendError> {
    let response = agent
        .post(uri)
        .content_type("application/json")
        .send(body)
        .map_err(|error| SendError::Failed(describe(&error)))?;
    let status = response.status().as_u16();
    if (200..300).contains(&status) {
        Ok(())
    } else {
        Err(SendError::Status(status))
    }
}

/// A short text for a failed request. A `ureq::Error` is never formatted: `BadUri` carries the URL.
fn describe(error: &ureq::Error) -> String {
    match error {
        ureq::Error::Timeout(_) => "timeout".into(),
        ureq::Error::HostNotFound => "host not found".into(),
        ureq::Error::ConnectionFailed => "connection failed".into(),
        ureq::Error::Io(error) => format!("I/O error: {:?}", error.kind()),
        ureq::Error::Tls(_) | ureq::Error::Rustls(_) | ureq::Error::Pem(_) => "TLS error".into(),
        _ => "request failed".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(value: &str) -> Result<Option<WebhookUrl>, String> {
        parse_webhook_url(Some(OsStr::new(value)))
    }

    #[test]
    fn unset_and_empty_turn_the_feature_off() {
        assert!(parse_webhook_url(None).unwrap().is_none());
        assert!(parse("").unwrap().is_none());
    }

    #[test]
    fn http_and_https_urls_are_accepted() {
        assert!(parse("https://example.test/hook/abc").unwrap().is_some());
        assert!(parse("http://127.0.0.1:8080/hook").unwrap().is_some());
    }

    #[test]
    fn other_values_are_invalid_and_the_error_hides_them() {
        for value in [
            "/api/custom_plugins/secret-1",
            "https:///secret-2",
            "ftp://example.test/secret-3",
            "not a url secret-4",
            " https://example.test/secret-5",
            "example.test/secret-6",
        ] {
            let error = parse(value)
                .err()
                .unwrap_or_else(|| panic!("accepted {value:?}"));
            assert_eq!(
                error,
                "invalid SOUS_TRMNL_WEBHOOK_URL: expected an absolute http or https URL"
            );
            assert!(!error.contains("secret-"), "{error}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_value_that_is_not_utf8_is_invalid() {
        use std::os::unix::ffi::OsStrExt;
        let value = OsStr::from_bytes(b"https://example.test/\xff");
        let error = parse_webhook_url(Some(value)).err().unwrap();
        assert!(error.contains("SOUS_TRMNL_WEBHOOK_URL"));
    }

    #[test]
    fn debug_hides_the_url() {
        let url = parse("https://example.test/secret-path").unwrap().unwrap();
        assert!(!format!("{url:?}").contains("secret-path"));
    }

    fn meal(kind: &str, name: &str) -> Meal {
        Meal {
            id: format!("id-{name}"),
            kind: kind.into(),
            name: name.into(),
            description: "never sent".into(),
            kcal: 1.0,
            protein_g: 1.0,
            fat_g: 1.0,
            carbs_g: 1.0,
            fiber_g: 1.0,
            for_two: false,
            assembly_time: None,
            cook_time: None,
            tip: None,
            steps: vec![],
        }
    }

    fn day() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 11, 11).unwrap()
    }

    #[test]
    fn menu_names_the_day() {
        let menu = Menu::new(day(), &[]);
        assert_eq!(
            serde_json::to_value(&menu).unwrap(),
            serde_json::json!({
                "weekday": "Wednesday",
                "date": "November 11",
                "short_date": "Wed, Nov 11th",
                "meals": []
            })
        );
        let menu = Menu::new(NaiveDate::from_ymd_opt(2026, 3, 2).unwrap(), &[]);
        assert_eq!(menu.date, "March 2");
        assert_eq!(menu.short_date, "Mon, Mar 2nd");
    }

    #[test]
    fn menu_orders_types_and_keeps_plan_order_within_one() {
        let menu = Menu::new(
            day(),
            &[
                meal("Dinner", "Soup"),
                meal("Snack", "Apple"),
                meal("Breakfast", "Oats"),
                meal("Dinner", "Salad"),
            ],
        );
        assert_eq!(
            serde_json::to_value(&menu).unwrap()["meals"],
            serde_json::json!([
                {"type": "Breakfast", "dishes": ["Oats"]},
                {"type": "Dinner", "dishes": ["Soup", "Salad"]},
            ])
        );
    }

    #[test]
    fn menu_with_only_a_snack_has_no_meals() {
        assert!(Menu::new(day(), &[meal("Snack", "Apple")]).meals.is_empty());
    }
}
