use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{Html, IntoResponse, Response},
    routing::{delete, get, post},
};
use chrono::{Datelike, Duration, NaiveDate, TimeZone, Utc};
use chrono_tz::Europe::Warsaw;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    net::SocketAddr,
    os::unix::fs::MetadataExt,
    path::{Path as FsPath, PathBuf},
    sync::{Arc, LazyLock, RwLock as StdRwLock},
    time::{Instant, SystemTime},
};
use tokio::sync::Mutex;

use crate::{archive, config, jsonl, jsonl_cache, overtime, pdf, report, schedule};

const INDEX_HTML: &str = include_str!("web/index.html");
static INDEX_ETAG: LazyLock<String> = LazyLock::new(|| {
    let mut hasher = DefaultHasher::new();
    INDEX_HTML.hash(&mut hasher);
    format!("\"{:016x}\"", hasher.finish())
});
type ApiError = (StatusCode, String);

#[derive(Clone)]
struct AppState {
    config: Arc<StdRwLock<config::Config>>,
    mutation: Arc<Mutex<()>>,
    serve_mode: bool,
}

impl AppState {
    fn config(&self) -> config::Config {
        self.config.read().unwrap().clone()
    }
}

fn etag_matches(headers: &HeaderMap, expected: &str) -> bool {
    let expected_strong = expected.strip_prefix("W/").unwrap_or(expected).trim();
    for raw in headers
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
    {
        let s = raw.trim();
        if s == "*" {
            return true;
        }
        // Dzielimy po przecinkach tylko poza cudzysłowami (zgodnie z RFC 9110: `"x,*,y"` to jeden tag).
        let mut in_quotes = false;
        let mut start = 0usize;
        for (i, ch) in s.char_indices() {
            match ch {
                '"' => in_quotes = !in_quotes,
                ',' if !in_quotes => {
                    let cand = s[start..i].trim();
                    if cand.strip_prefix("W/").unwrap_or(cand).trim() == expected_strong {
                        return true;
                    }
                    start = i + 1;
                }
                _ => {}
            }
        }
        let cand = s[start..].trim();
        if !cand.is_empty()
            && cand.strip_prefix("W/").unwrap_or(cand).trim() == expected_strong
        {
            return true;
        }
    }
    false
}

async fn get_index(headers: HeaderMap) -> Response {
    if etag_matches(&headers, INDEX_ETAG.as_str()) {
        return (
            StatusCode::NOT_MODIFIED,
            [
                (header::ETAG, INDEX_ETAG.as_str()),
                (header::CACHE_CONTROL, "no-cache"),
            ],
        )
            .into_response();
    }
    (
        [
            (header::ETAG, INDEX_ETAG.as_str()),
            (header::CACHE_CONTROL, "no-cache"),
        ],
        Html(INDEX_HTML),
    )
        .into_response()
}

pub fn router() -> Router {
    router_with_state(AppState {
        config: Arc::new(StdRwLock::new(config::load_config())),
        mutation: Arc::new(Mutex::new(())),
        serve_mode: false,
    })
}

fn router_with_state(state: AppState) -> Router {
    Router::new()
        .route("/", get(get_index))
        .route("/api/month/{month}", get(get_month))
        .route("/api/month/{month}/computed", get(get_month_computed))
        .route("/api/day/{date}", get(get_day).put(put_day))
        .route("/api/day/{date}/override", delete(delete_override))
        .route("/api/day/{date}/lock", post(lock_day))
        .route("/api/day/{date}/note", axum::routing::put(put_note))
        .route("/api/day/{date}/git", get(get_day_git))
        .route(
            "/api/day/{date}/git-summary",
            get(get_git_summary).post(post_git_summary),
        )
        .route("/api/rebuild", post(rebuild))
        .route("/api/shift", axum::routing::put(put_shift))
        .route("/api/projects", get(get_projects))
        .route(
            "/api/settlements",
            get(get_settlements).post(post_settlement),
        )
        .route("/api/settlements/{id}", axum::routing::put(put_settlement))
        .route("/api/settlements/import", post(import_settlements))
        .route("/api/months", get(get_months))
        .route("/api/report/{file}", get(get_pdf))
        .route("/api/invoice/history", get(get_invoice_history))
        .route(
            "/api/invoice/history/{id}",
            axum::routing::put(put_invoice_history).delete(delete_invoice_history),
        )
        .route(
            "/api/invoice/history/{id}/restore",
            post(restore_invoice_history),
        )
        .route(
            "/api/invoice/history/{id}/pdf",
            get(get_invoice_history_pdf),
        )
        .route(
            "/api/invoice/history/pdf",
            get(get_invoice_history_pdf_legacy),
        )
        .route("/api/invoice/{month}", get(get_invoice))
        .route(
            "/api/invoice/{month}/summaries",
            get(get_invoice_summaries)
                .post(post_invoice_summaries)
                .put(put_invoice_summary),
        )
        .route("/api/invoice/{month}/settled", post(post_invoice_settled))
        .with_state(state)
}

pub fn serve(bind: &str) {
    let address: SocketAddr = bind.parse().unwrap_or_else(|_| {
        eprintln!("[BŁĄD] Nieprawidłowy adres --bind: {bind}");
        std::process::exit(1);
    });
    let runtime = tokio::runtime::Runtime::new().expect("Nie można uruchomić Tokio");
    runtime.block_on(async move {
        let listener = tokio::net::TcpListener::bind(address)
            .await
            .unwrap_or_else(|e| {
                eprintln!("[BŁĄD] Nie można uruchomić serwera na {address}: {e}");
                std::process::exit(1);
            });
        println!("After15 web: http://{address}");
        let state = AppState {
            config: Arc::new(StdRwLock::new(config::load_config())),
            mutation: Arc::new(Mutex::new(())),
            serve_mode: true,
        };
        tokio::spawn(auto_summary_loop());
        tokio::spawn(background_refresh_loop(state.clone()));
        let warm_state = state.clone();
        tokio::task::spawn_blocking(move || warm_caches(&warm_state));
        axum::serve(listener, router_with_state(state))
            .await
            .unwrap_or_else(|e| {
                eprintln!("[BŁĄD] Serwer zakończył pracę: {e}");
            });
    });
}

fn bad_request(kind: &str, value: &str) -> ApiError {
    (
        StatusCode::BAD_REQUEST,
        format!("Nieprawidłowy {kind}: {value}"),
    )
}

fn parse_date(value: &str) -> Result<NaiveDate, ApiError> {
    if value.len() != 10 {
        return Err(bad_request("format daty (użyj YYYY-MM-DD)", value));
    }
    NaiveDate::parse_from_str(value, "%Y-%m-%d")
        .map_err(|_| bad_request("format daty (użyj YYYY-MM-DD)", value))
}

fn parse_month(value: &str) -> Result<NaiveDate, ApiError> {
    if value.len() != 7 {
        return Err(bad_request("format miesiąca (użyj YYYY-MM)", value));
    }
    NaiveDate::parse_from_str(&format!("{value}-01"), "%Y-%m-%d")
        .map_err(|_| bad_request("format miesiąca (użyj YYYY-MM)", value))
}

fn today() -> NaiveDate {
    Utc::now().with_timezone(&Warsaw).date_naive()
}

#[derive(Default, Serialize, Deserialize)]
struct Settlements {
    entries: Vec<Settlement>,
    legacy_imported: bool,
}

#[derive(Serialize, Deserialize)]
struct Settlement {
    id: u64,
    #[serde(flatten)]
    payment: SettlementInput,
}

#[derive(Serialize, Deserialize)]
struct SettlementInput {
    amount_grosz: i64,
    note: String,
    date: String,
}

impl SettlementInput {
    fn validate(&self) -> Result<(), ApiError> {
        if !(1..=100_000_000_000).contains(&self.amount_grosz) {
            return Err(bad_request(
                "kwota w groszach",
                &self.amount_grosz.to_string(),
            ));
        }
        if self.note.chars().count() > 2000 {
            return Err(bad_request("opis", "maksymalnie 2000 znaków"));
        }
        let date = parse_date(&self.date)?;
        if date.format("%Y-%m-%d").to_string() != self.date {
            return Err(bad_request("format daty", &self.date));
        }
        Ok(())
    }
}

fn settlements_path() -> Result<std::path::PathBuf, ApiError> {
    dirs::data_dir()
        .map(|dir| dir.join("claude-overtime/settlements.json"))
        .ok_or_else(|| internal("Nie można ustalić katalogu rozliczeń".into()))
}

fn load_settlements(path: &std::path::Path) -> Result<Settlements, ApiError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Settlements::default());
        }
        Err(error) => return Err(internal(error.to_string())),
    };
    let ledger: Settlements =
        serde_json::from_slice(&bytes).map_err(|e| internal(e.to_string()))?;
    let mut ids = std::collections::HashSet::new();
    for entry in &ledger.entries {
        entry
            .payment
            .validate()
            .map_err(|(_, message)| internal(message))?;
        if entry.id == 0 || !ids.insert(entry.id) {
            return Err(internal(
                "Uszkodzona historia rozliczeń: identyfikatory".into(),
            ));
        }
    }
    Ok(ledger)
}

async fn get_settlements() -> Result<Json<Settlements>, ApiError> {
    tokio::task::spawn_blocking(|| load_settlements(&settlements_path()?).map(Json))
        .await
        .map_err(join_error)?
}

async fn mutate_settlements<F>(operation: F) -> Result<Json<Settlements>, ApiError>
where
    F: FnOnce(&mut Settlements) -> Result<(), ApiError> + Send + 'static,
{
    tokio::task::spawn_blocking(move || {
        use fs2::FileExt;
        use std::io::Write;
        let path = settlements_path()?;
        let directory = path.parent().unwrap();
        fs::create_dir_all(directory).map_err(|e| internal(e.to_string()))?;
        let lock = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("lock"))
            .map_err(|e| internal(e.to_string()))?;
        lock.lock_exclusive().map_err(|e| internal(e.to_string()))?;
        let mut ledger = load_settlements(&path)?;
        operation(&mut ledger)?;
        let bytes = serde_json::to_vec_pretty(&ledger).map_err(|e| internal(e.to_string()))?;
        let temporary = path.with_extension("tmp");
        let mut file = fs::File::create(&temporary).map_err(|e| internal(e.to_string()))?;
        file.write_all(&bytes)
            .map_err(|e| internal(e.to_string()))?;
        file.sync_all().map_err(|e| internal(e.to_string()))?;
        fs::rename(&temporary, &path).map_err(|e| internal(e.to_string()))?;
        fs::File::open(directory)
            .and_then(|dir| dir.sync_all())
            .map_err(|e| internal(e.to_string()))?;
        Ok(Json(ledger))
    })
    .await
    .map_err(join_error)?
}

fn add_settlement(ledger: &mut Settlements, payment: SettlementInput) -> Result<(), ApiError> {
    payment.validate()?;
    let id = ledger
        .entries
        .iter()
        .map(|entry| entry.id)
        .max()
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| internal("Brak wolnych identyfikatorów rozliczeń".into()))?;
    ledger.entries.push(Settlement { id, payment });
    Ok(())
}

async fn post_settlement(
    Json(payment): Json<SettlementInput>,
) -> Result<Json<Settlements>, ApiError> {
    mutate_settlements(move |ledger| add_settlement(ledger, payment)).await
}

async fn put_settlement(
    Path(id): Path<u64>,
    Json(payment): Json<SettlementInput>,
) -> Result<Json<Settlements>, ApiError> {
    payment.validate()?;
    mutate_settlements(move |ledger| {
        let entry = ledger
            .entries
            .iter_mut()
            .find(|entry| entry.id == id)
            .ok_or_else(|| (StatusCode::NOT_FOUND, "Nie znaleziono rozliczenia".into()))?;
        entry.payment = payment;
        Ok(())
    })
    .await
}

#[derive(Deserialize)]
struct SettlementImport {
    amount_grosz: i64,
}

async fn import_settlements(
    Json(input): Json<SettlementImport>,
) -> Result<Json<Settlements>, ApiError> {
    mutate_settlements(move |ledger| {
        if !ledger.legacy_imported {
            add_settlement(
                ledger,
                SettlementInput {
                    amount_grosz: input.amount_grosz,
                    note: "Rozliczenia sprzed wprowadzenia historii".into(),
                    date: today().format("%Y-%m-%d").to_string(),
                },
            )?;
            ledger.legacy_imported = true;
        }
        Ok(())
    })
    .await
}

fn project_hours(entry: &archive::ProjectHoursEntry) -> jsonl::ProjectHours {
    jsonl::ProjectHours {
        weekday_hours: entry.weekday_hours,
        weekend_hours: entry.weekend_hours,
        regular_hours: entry.regular_hours,
    }
}

fn summary_projects(
    summary: &archive::DailySummaryFile,
) -> HashMap<NaiveDate, HashMap<String, jsonl::ProjectHours>> {
    summary
        .days
        .iter()
        .filter_map(|(date, day)| {
            let projects = day.projects.as_ref()?;
            // Manual day total overrides the computed one — scale project hours
            // proportionally so per-project sums (and PLN) match the correction.
            let computed: f64 = projects
                .values()
                .map(|hours| hours.weekday_hours + hours.weekend_hours)
                .sum();
            let factor = if day.manual_override && computed > 0.0 {
                day.hours / computed
            } else {
                1.0
            };
            Some((
                NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()?,
                projects
                    .iter()
                    .map(|(name, hours)| {
                        let mut hours = project_hours(hours);
                        hours.weekday_hours *= factor;
                        hours.weekend_hours *= factor;
                        (name.clone(), hours)
                    })
                    .collect(),
            ))
        })
        .collect()
}

#[derive(Serialize)]
struct MonthProject {
    name: String,
    display_hours: f64,
    weekday_hours: f64,
    weekend_hours: f64,
    regular_hours: f64,
    /// Kwota netto za dodatkowe godziny tego projektu w tym dniu (stawka dnia).
    pln: f64,
}

#[derive(Serialize)]
struct MonthDay {
    date: String,
    hours: f64,
    formatted: String,
    shift: String,
    shift_overridden: bool,
    manual_override: bool,
    has_note: bool,
    has_summary: bool,
    source: String,
    /// Kwota netto za dodatkowe godziny dnia: godziny x `config.day_rate(date)`.
    pln: f64,
    projects: Vec<MonthProject>,
}

#[derive(Serialize)]
struct Rates {
    weekday_pln: f64,
    weekend_pln: f64,
    b2b_pln: f64,
}

#[derive(Serialize)]
struct MonthResponse {
    days: Vec<MonthDay>,
    total_hours: f64,
    total_formatted: String,
    days_count: usize,
    average_hours: f64,
    average_formatted: String,
    average_months: usize,
    rates: Rates,
    total_pln: f64,
    /// Data przejscia na B2B (ISO) albo null.
    b2b_from: Option<String>,
}

/// Nazwa kubelka na godziny dnia, ktorych nie da sie przypisac do projektu:
/// reczne korekty i dni sprzed sledzenia projektow.
pub const UNASSIGNED: &str = "bez przypisania";

/// Godziny dnia poza projektami — dzieki temu suma po projektach = suma dnia.
fn unassigned_hours(hours: f64, projects: &HashMap<String, jsonl::ProjectHours>) -> f64 {
    let attributed: f64 = projects
        .values()
        .map(|entry| entry.weekday_hours + entry.weekend_hours)
        .sum();
    (hours - attributed).max(0.0)
}

/// Godziny i projekty kazdego dnia miesiaca tak, jak widzi je widok miesiaca:
/// archiwum, a dla dzisiaj (bez recznej korekty) swieze wyliczenie z jsonl.
fn month_day_data(
    summary: &archive::DailySummaryFile,
    first: NaiveDate,
    config: &config::Config,
) -> Vec<(NaiveDate, f64, HashMap<String, jsonl::ProjectHours>)> {
    let archived = summary_projects(summary);
    let live = (first.year() == today().year() && first.month() == today().month()).then(|| {
        computed_with_exclusions(
            today(),
            config,
            summary
                .days
                .get(&today().to_string())
                .map(|d| d.excluded_sessions.as_slice())
                .unwrap_or(&[]),
        )
    });
    let mut days = Vec::new();
    let mut date = first;
    while date.month() == first.month() {
        let stored = summary.days.get(&date.to_string());
        let use_live = date == today() && !stored.is_some_and(|day| day.manual_override);
        let (hours, projects) = match (use_live, live.as_ref()) {
            (true, Some(live)) => (live.hours, live.projects.clone()),
            _ => (
                stored.map(|day| day.hours).unwrap_or(0.0),
                archived.get(&date).cloned().unwrap_or_default(),
            ),
        };
        days.push((date, hours, projects));
        date += Duration::days(1);
    }
    days
}

fn month_project_rows(
    projects: &HashMap<String, jsonl::ProjectHours>,
    hours: f64,
    rate: f64,
    weekend: bool,
    b2b: bool,
    tracked_path: &str,
) -> Vec<MonthProject> {
    // Nazwy po normalizacji (worktree → repo główne), więc kilka surowych kluczy
    // może zlać się w jeden wiersz.
    let mut merged: HashMap<String, MonthProject> = HashMap::new();
    for (name, hours) in projects {
        let name = report::normalize_project_name(name, tracked_path);
        let row = merged.entry(name.clone()).or_insert(MonthProject {
            name,
            display_hours: 0.0,
            weekday_hours: 0.0,
            weekend_hours: 0.0,
            regular_hours: 0.0,
            pln: 0.0,
        });
        row.weekday_hours += hours.weekday_hours;
        row.weekend_hours += hours.weekend_hours;
        row.regular_hours += hours.regular_hours;
        row.pln += (hours.weekday_hours + hours.weekend_hours) * rate;
    }
    let mut rows: Vec<_> = merged.into_values().collect();
    // Tylko dni B2B — na starszych miesiacach kubelek zmienilby widok i kwoty,
    // a faktura i tak liczy wylacznie dni B2B.
    let rest = unassigned_hours(hours, projects);
    if b2b && rest > 0.0001 {
        rows.push(MonthProject {
            name: UNASSIGNED.to_string(),
            display_hours: 0.0,
            weekday_hours: if weekend { 0.0 } else { rest },
            weekend_hours: if weekend { rest } else { 0.0 },
            regular_hours: 0.0,
            pln: rest * rate,
        });
    }
    rows.sort_by(|a, b| {
        (b.weekday_hours + b.weekend_hours + b.regular_hours)
            .total_cmp(&(a.weekday_hours + a.weekend_hours + a.regular_hours))
            .then_with(|| a.name.cmp(&b.name))
    });
    // Round cumulative minutes so project labels add up to the displayed day.
    let mut minutes: f64 = 0.0;
    for row in &mut rows {
        let previous = minutes.round();
        minutes += (row.weekday_hours + row.weekend_hours) * 60.0;
        row.display_hours = (minutes.round() - previous) / 60.0;
    }
    rows
}

fn format_month_total(hours: impl Iterator<Item = f64>) -> String {
    // Sum the displayed daily minutes; keep raw hours for billing.
    archive::format_hm(hours.map(|h| (h * 60.0).round()).sum::<f64>() / 60.0)
}

async fn get_month(
    State(state): State<AppState>,
    Path(month): Path<String>,
) -> Result<Json<MonthResponse>, ApiError> {
    let first = parse_month(&month)?;
    let warm_state = state.clone();
    let response = tokio::task::spawn_blocking(move || {
        let config = state.config();
        let summary = archive::load_summary_cached().map_err(internal)?;
        // presence only — fingerprint check would need a git scan per day
        let git_summaries = load_git_summaries_cached();
        let mut days = Vec::new();
        for (date, hours, projects) in month_day_data(&summary, first, &config) {
            let key = date.to_string();
            let stored = summary.days.get(&key);
            let use_live = date == today() && !stored.is_some_and(|day| day.manual_override);
            days.push(MonthDay {
                date: key,
                hours,
                formatted: archive::format_hm(hours),
                shift: config.shift_label(date),
                shift_overridden: config.shift_override(date).is_some() && !config.is_b2b(date),
                manual_override: stored.is_some_and(|day| day.manual_override),
                has_note: stored
                    .is_some_and(|day| day.note.as_deref().is_some_and(|n| !n.is_empty())),
                has_summary: git_summaries.contains_key(&date.to_string()),
                source: if stored.is_some_and(|day| day.manual_override) {
                    "ręczne"
                } else if use_live {
                    "jsonl"
                } else {
                    "archiwum"
                }
                .to_string(),
                pln: hours * config.day_rate(date),
                projects: month_project_rows(
                    &projects,
                    hours,
                    config.day_rate(date),
                    schedule::is_weekend(date),
                    config.is_b2b(date),
                    &config.projects.tracked_path,
                ),
            });
        }
        let total_hours = days.iter().map(|day| day.hours).sum();
        let (average_hours, average_months) = month_average(&summary);
        Ok(Json(MonthResponse {
            days_count: days.iter().filter(|day| day.hours > 0.0).count(),
            total_hours,
            total_formatted: format_month_total(days.iter().map(|day| day.hours)),
            average_hours,
            average_formatted: archive::format_hm(average_hours),
            average_months,
            rates: Rates {
                weekday_pln: config.overtime_rate_weekday(),
                weekend_pln: config.overtime_rate_weekend(),
                b2b_pln: config.billing.hourly_net,
            },
            total_pln: days.iter().map(|day| day.pln).sum(),
            b2b_from: config.billing.b2b_from.map(|d| d.to_string()),
            days,
        }))
    })
    .await
    .map_err(join_error)??;
    // Po szybkim zwróceniu kalendarza dogrzewamy w tle aktywne dni i historię gita tego miesiąca,
    // żeby kliknięcie dowolnego dnia trafiło prosto w cache RAM.
    spawn_warm_month(first, warm_state);
    Ok(response)
}

#[derive(Serialize)]
struct MonthComputedResponse {
    total_hours: f64,
    total_formatted: String,
}

/// Suma miesiaca, jaka wyszlaby bez recznych korekt i wykluczonych segmentow.
/// Osobny endpoint, bo przeliczenie edytowanych dni z jsonl trwa sekundy,
/// a kalendarz ma sie pokazywac od razu.
async fn get_month_computed(
    State(state): State<AppState>,
    Path(month): Path<String>,
) -> Result<Json<MonthComputedResponse>, ApiError> {
    let first = parse_month(&month)?;
    tokio::task::spawn_blocking(move || {
        let summary = archive::load_summary_cached().map_err(internal)?;
        Ok(Json(month_computed(&summary, first, &state.config())))
    })
    .await
    .map_err(join_error)?
}

fn month_computed(
    summary: &archive::DailySummaryFile,
    first: NaiveDate,
    config: &config::Config,
) -> MonthComputedResponse {
    let days = month_day_data(summary, first, config);
    let edited = |date: &NaiveDate| {
        summary
            .days
            .get(&date.to_string())
            .is_some_and(|day| day.manual_override || !day.excluded_sessions.is_empty())
    };
    let edited_dates: Vec<NaiveDate> = days.iter().map(|(date, ..)| *date).filter(edited).collect();
    let computed_map: HashMap<NaiveDate, f64> = if edited_dates.is_empty() {
        HashMap::new()
    } else {
        let idx = jsonl_cache::index_for(config, JSONL_INDEX_MAX_AGE);
        // Dni miesiąca dzielą duże pliki — parsujemy je raz dla wszystkich dni naraz.
        jsonl_cache::prefetch(&idx, &edited_dates);
        compute_days_parallel(&idx, &edited_dates, config)
    };
    // Dni bez edycji zostają z archiwum jak w głównej sumie, więc różnica to tylko edycje.
    let hours: Vec<f64> = days
        .iter()
        .map(|(date, hours, _)| computed_map.get(date).copied().unwrap_or(*hours))
        .collect();
    let total_hours = hours.iter().sum();
    MonthComputedResponse {
        total_hours,
        total_formatted: format_month_total(hours.into_iter()),
    }
}

/// Równolegle wylicza (i zapisuje do `DAY_CACHE`) podane daty na wspólnej puli wątków.
fn compute_days_parallel(
    index: &Arc<jsonl_cache::JsonlIndex>,
    dates: &[NaiveDate],
    config: &config::Config,
) -> HashMap<NaiveDate, f64> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if dates.len() <= 2 {
        return dates
            .iter()
            .map(|&d| (d, cached_compute_day_with_index(index, d, config).hours))
            .collect();
    }
    let dates_arc: Arc<Vec<NaiveDate>> = Arc::new(dates.to_vec());
    let idx_arc = Arc::clone(index);
    let cfg_arc = Arc::new(config.clone());
    let next = Arc::new(AtomicUsize::new(0));
    let out: Arc<std::sync::Mutex<Vec<(NaiveDate, f64)>>> =
        Arc::new(std::sync::Mutex::new(Vec::with_capacity(dates.len())));
    let threads = jsonl::pool_size().min(dates.len());
    {
        let dates_arc = Arc::clone(&dates_arc);
        let idx_arc = Arc::clone(&idx_arc);
        let cfg_arc = Arc::clone(&cfg_arc);
        let next = Arc::clone(&next);
        let out = Arc::clone(&out);
        jsonl::run_parallel(threads, move || {
            let mut local = Vec::new();
            while let Some(&date) = dates_arc.get(next.fetch_add(1, Ordering::Relaxed)) {
                local.push((date, cached_compute_day_with_index(&idx_arc, date, &cfg_arc).hours));
            }
            if !local.is_empty() {
                out.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
            }
        });
    }
    match Arc::try_unwrap(out) {
        Ok(m) => m.into_inner().unwrap_or_else(|e| e.into_inner()),
        Err(arc) => std::mem::take(&mut *arc.lock().unwrap_or_else(|e| e.into_inner())),
    }
    .into_iter()
    .collect()
}

fn active_month_dates(summary: &archive::DailySummaryFile, first: NaiveDate) -> Vec<NaiveDate> {
    let mut dates = Vec::new();
    let mut date = first;
    let today = today();
    while date.month() == first.month() {
        let active = date == today
            || summary
                .days
                .get(&date.to_string())
                .is_some_and(|d| d.hours > 0.0 || d.manual_override || !d.excluded_sessions.is_empty());
        if active {
            dates.push(date);
        }
        date += Duration::days(1);
    }
    dates
}

fn warm_month_sync(first: NaiveDate, config: &config::Config) {
    let Ok(summary) = archive::load_summary_cached() else {
        return;
    };
    let dates = active_month_dates(&summary, first);
    if !dates.is_empty() {
        let index = jsonl_cache::index_for(config, JSONL_INDEX_MAX_AGE);
        jsonl_cache::prefetch(&index, &dates);
        let _ = compute_days_parallel(&index, &dates, config);
    }
    // Dogrzej git dla miesiąca (w miesiącu przejścia B2B oba filtry autora, jeśli się różnią).
    let last_day = month_last_day(first);
    let author_start = config.git_author_for(first);
    let author_end = config.git_author_for(last_day);
    let _ = get_month_git(first.year(), first.month(), None, author_end, config);
    if author_start != author_end {
        let _ = get_month_git(first.year(), first.month(), None, author_start, config);
    }
}

static WARMED_MONTHS: LazyLock<std::sync::Mutex<HashMap<(i32, u32), Instant>>> =
    LazyLock::new(Default::default);
static ACTIVE_WARMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

fn spawn_warm_month(first: NaiveDate, state: AppState) {
    use std::sync::atomic::Ordering;
    if !state.serve_mode {
        return;
    }
    const COOLDOWN: std::time::Duration = std::time::Duration::from_secs(45);
    const MAX_CONCURRENT_WARMS: usize = 2;
    let prev_active = ACTIVE_WARMS
        .fetch_update(Ordering::AcqRel, Ordering::Acquire, |n| {
            (n < MAX_CONCURRENT_WARMS).then_some(n + 1)
        });
    if prev_active.is_err() {
        return;
    }
    struct WarmGuard;
    impl Drop for WarmGuard {
        fn drop(&mut self) {
            ACTIVE_WARMS.fetch_sub(1, Ordering::AcqRel);
        }
    }
    let guard_token = WarmGuard;
    let key = (first.year(), first.month());
    {
        let mut guard = WARMED_MONTHS.lock().unwrap_or_else(|e| e.into_inner());
        if guard
            .get(&key)
            .is_some_and(|at| at.elapsed() < COOLDOWN)
        {
            return;
        }
        if guard.len() >= 24 {
            guard.retain(|_, at| at.elapsed() < COOLDOWN);
            if guard.len() >= 24 {
                guard.clear();
            }
        }
        guard.insert(key, Instant::now());
    }
    tokio::task::spawn_blocking(move || {
        let _guard = guard_token;
        warm_month_sync(first, &state.config());
    });
}

/// Po starcie serwera: wczytuje cache JSONL z dysku, rozgrzewa bieżący i poprzedni miesiąc
/// (dni + git), a potem w tle z niską współbieżnością uzupełnia resztę historii w `jsonl-records.bin`.
fn warm_caches(state: &AppState) {
    let config = state.config();
    let _ = crate::presence::current();
    let first = today().with_day(1).unwrap();
    warm_month_sync(first, &config);
    if let Some(prev) = first.checked_sub_months(chrono::Months::new(1)) {
        warm_month_sync(prev, &config);
    }
    jsonl_cache::save_if_dirty();
    // Raz po starcie dogrzewamy w tle pozostałe niesparsowane pliki historyczne (najnowsze najpierw),
    // żeby kliknięcie dowolnego starszego miesiąca trafiało od razu w cache na dysku/RAM.
    let index = jsonl_cache::index_for(&config, JSONL_INDEX_MAX_AGE);
    jsonl_cache::warm_all_files(&index, 4);
    jsonl_cache::save_if_dirty();
}

/// Utrzymuje indeks plików, obecność T3 i bieżący dzień zawsze ciepłe w tle,
/// żeby otwarcie panelu po godzinach nieużytkowania odpowiadało natychmiast.
async fn background_refresh_loop(state: AppState) {
    tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    loop {
        let refresh_state = state.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let config = refresh_state.config();
            let _ = crate::presence::current_with_max_age(std::time::Duration::ZERO);
            let index = jsonl_cache::index_for(&config, std::time::Duration::ZERO);
            cached_compute_day_with_index(&index, today(), &config);
        })
        .await;
        tokio::time::sleep(std::time::Duration::from_secs(15)).await;
    }
}

#[derive(Serialize, Clone)]
struct SessionProject {
    name: String,
    share: f64,
}

#[derive(Serialize, Clone)]
struct DaySession {
    key: String,
    excluded: bool,
    start: String,
    end: String,
    duration_s: i64,
    overtime_h: f64,
    source: &'static str,
    projects: Vec<SessionProject>,
}

#[derive(Serialize)]
struct WorkWindowResponse {
    start: String,
    end: String,
}

#[derive(Serialize)]
struct DayResponse {
    date: String,
    shift: String,
    shift_overridden: bool,
    work_window: Option<WorkWindowResponse>,
    sessions: Vec<DaySession>,
    computed_hours: f64,
    manual_override: bool,
    stored_hours: Option<f64>,
    excluded_sessions: Vec<String>,
    note: Option<String>,
}

#[derive(Default, Clone)]
struct ComputedDay {
    hours: f64,
    projects: HashMap<String, jsonl::ProjectHours>,
    sessions: Vec<DaySession>,
    raw_sessions: Vec<jsonl::Session>,
}

pub fn clip_session_to_date(session: &jsonl::Session, date: NaiveDate) -> Option<jsonl::Session> {
    let start = session.start_time.and_utc().with_timezone(&Warsaw);
    let end = session.end_time.and_utc().with_timezone(&Warsaw);
    let day_start = Warsaw
        .from_local_datetime(&date.and_hms_opt(0, 0, 0).unwrap())
        .single()?;
    let next_start = Warsaw
        .from_local_datetime(&(date + Duration::days(1)).and_hms_opt(0, 0, 0).unwrap())
        .single()?;
    let clipped_start = start.max(day_start);
    let clipped_end = end.min(next_start);
    if clipped_end <= clipped_start {
        return None;
    }
    Some(jsonl::Session {
        id: session.id.clone(),
        project: session.project.clone(),
        project_counts: session.project_counts.clone(),
        start_time: clipped_start.naive_utc(),
        end_time: clipped_end.naive_utc(),
        duration_seconds: (clipped_end - clipped_start).num_seconds(),
        has_claude: session.has_claude,
        has_codex: session.has_codex,
    })
}

fn session_projects(session: &jsonl::Session, tracked_path: &str) -> Vec<SessionProject> {
    let total: usize = session
        .project_counts
        .iter()
        .filter(|(name, _)| name.as_str() != "transcripts")
        .map(|(_, count)| count)
        .sum();
    if total == 0 {
        return vec![SessionProject {
            name: "unknown".to_string(),
            share: 1.0,
        }];
    }
    let mut projects: Vec<_> = session
        .project_counts
        .iter()
        .filter(|(name, _)| name.as_str() != "transcripts")
        .map(|(name, count)| SessionProject {
            name: report::normalize_project_name(name, tracked_path),
            share: *count as f64 / total as f64,
        })
        .collect();
    projects.sort_by(|a, b| b.share.total_cmp(&a.share));
    projects
}

struct CachedDay {
    base_fp: u64,
    max_record_ts: Option<i64>,
    presence_fp: (u8, i64, u64),
    computed: ComputedDay,
}

static DAY_CACHE: std::sync::LazyLock<std::sync::Mutex<HashMap<NaiveDate, CachedDay>>> =
    std::sync::LazyLock::new(Default::default);

/// Jak długo widoki tylko do odczytu korzystają z indeksu plików JSONL bez
/// ponownego skanu drzewa (pętla tła odświeża co 15s, mutacje skanują zawsze).
const JSONL_INDEX_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(20);

fn day_presence_fp(
    active_presence: Option<&(i64, Arc<crate::presence::Presence>)>,
    max_record_ts: Option<i64>,
) -> (u8, i64, u64) {
    match active_presence {
        None => (0, 0, 0),
        Some((from_sec, pres)) => {
            let lo_sec = from_sec.saturating_sub(crate::presence::AFTER_SECONDS);
            let hi_sec = match max_record_ts {
                Some(ts) => ts.saturating_add(crate::presence::BEFORE_SECONDS),
                None => lo_sec.saturating_sub(1),
            };
            (1, *from_sec, pres.fingerprint_for_range(lo_sec, hi_sec))
        }
    }
}

fn cached_compute_day(date: NaiveDate, config: &config::Config) -> ComputedDay {
    let index = jsonl_cache::index_for(config, JSONL_INDEX_MAX_AGE);
    cached_compute_day_with_index(&index, date, config)
}

fn cached_compute_day_with_index(
    index: &jsonl_cache::JsonlIndex,
    date: NaiveDate,
    config: &config::Config,
) -> ComputedDay {
    // Ten sam snapshot obecności zasila sprawdzenie cache i obliczenie sesji (brak TOCTOU),
    // a zakres obecności opiera się na faktycznym `max_record_ts` rekordów w tych plikach (bez heurystyki mtime).
    let active_presence = crate::presence::active_filter(config);
    let mut h = DefaultHasher::new();
    index.fingerprint(date).hash(&mut h);
    config.presence_from.hash(&mut h);
    config
        .effective_work_window(date)
        .map(|w| (w.start, w.end))
        .hash(&mut h);
    config.shift_label(date).hash(&mut h);
    config.is_b2b(date).hash(&mut h);
    config.projects.tracked_path.hash(&mut h);
    config.projects.excluded_projects.hash(&mut h);
    config.projects.excluded_sources.hash(&mut h);
    let base_fp = h.finish();
    if let Some(cached) = DAY_CACHE.lock().unwrap().get(&date)
        && cached.base_fp == base_fp
        && cached.presence_fp == day_presence_fp(active_presence.as_ref(), cached.max_record_ts)
    {
        return cached.computed.clone();
    }
    let presence_ref = active_presence
        .as_ref()
        .map(|(from_sec, pres)| (*from_sec, pres.as_ref()));
    let fetched = jsonl_cache::sessions_for_date_with_presence(index, date, config, presence_ref);
    let computed = compute_sessions(date, config, fetched.sessions, &[]);
    if fetched.complete {
        let presence_fp = day_presence_fp(active_presence.as_ref(), fetched.max_record_ts);
        let mut cache = DAY_CACHE.lock().unwrap();
        if cache.len() >= 128 && !cache.contains_key(&date) {
            cache.clear();
        }
        cache.insert(
            date,
            CachedDay {
                base_fp,
                max_record_ts: fetched.max_record_ts,
                presence_fp,
                computed: computed.clone(),
            },
        );
    }
    computed
}

/// Po rebuildzie i zmianie zmiany wszystko liczymy od nowa.
fn clear_day_caches(forget_disk: bool) {
    DAY_CACHE.lock().unwrap().clear();
    jsonl_cache::clear(forget_disk);
}

fn computed_with_exclusions(
    date: NaiveDate,
    config: &config::Config,
    excluded: &[String],
) -> ComputedDay {
    let raw = cached_compute_day(date, config);
    if excluded.is_empty() {
        return raw;
    }
    compute_sessions(date, config, raw.raw_sessions, excluded)
}

fn compute_sessions(
    date: NaiveDate,
    config: &config::Config,
    sessions: Vec<jsonl::Session>,
    excluded: &[String],
) -> ComputedDay {
    let mut result = ComputedDay {
        raw_sessions: sessions.clone(),
        ..Default::default()
    };
    let ranges: Vec<_> = excluded.iter().map(|key| (date, key.clone())).collect();
    let mut parts = Vec::new();
    for session in sessions {
        let Some(clipped) = clip_session_to_date(&session, date) else {
            continue;
        };
        let retained = overtime::exclude_session_ranges(&clipped, &ranges);
        let retained_ranges: Vec<_> = retained
            .iter()
            .map(|part| (date, overtime::session_exclusion_key(part, date)))
            .collect();
        parts.extend(
            overtime::exclude_session_ranges(&clipped, &retained_ranges)
                .into_iter()
                .map(|part| (part, true)),
        );
        parts.extend(retained.into_iter().map(|part| (part, false)));
    }
    parts.sort_by_key(|(session, _)| session.start_time);
    for (clipped, excluded) in parts {
        let overtime_h = overtime::calculate_session_overtime(&clipped, date, config, false)
            .get(&date)
            .copied()
            .unwrap_or(0.0);
        let regular_h = overtime::calculate_session_regular(&clipped, config)
            .get(&date)
            .copied()
            .unwrap_or(0.0);
        let projects = session_projects(&clipped, &config.projects.tracked_path);
        if !excluded {
            for project in &projects {
                let entry = result.projects.entry(project.name.clone()).or_default();
                if schedule::is_weekend(date) {
                    entry.weekend_hours += overtime_h * project.share;
                } else {
                    entry.weekday_hours += overtime_h * project.share;
                }
                entry.regular_hours += regular_h * project.share;
            }
            result.hours += overtime_h;
        }
        let start = clipped.start_time.and_utc().with_timezone(&Warsaw);
        let end = clipped.end_time.and_utc().with_timezone(&Warsaw);
        result.sessions.push(DaySession {
            key: overtime::session_exclusion_key(&clipped, date),
            excluded,
            start: start.format("%H:%M").to_string(),
            end: if end.date_naive() > date {
                "24:00".to_string()
            } else {
                end.format("%H:%M").to_string()
            },
            duration_s: clipped.duration_seconds,
            overtime_h,
            source: match (clipped.has_claude, clipped.has_codex) {
                (true, true) => "mixed",
                (false, true) => "codex",
                _ => "claude",
            },
            projects,
        });
    }
    result
}

async fn get_day(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<DayResponse>, ApiError> {
    let date = parse_date(&date)?;
    tokio::task::spawn_blocking(move || day_response(date, &state.config()))
        .await
        .map_err(join_error)?
}

fn day_response(date: NaiveDate, config: &config::Config) -> Result<Json<DayResponse>, ApiError> {
    let summary = archive::load_summary_cached().map_err(internal)?;
    Ok(Json(day_payload(&summary, date, config)))
}

fn day_payload(
    summary: &archive::DailySummaryFile,
    date: NaiveDate,
    config: &config::Config,
) -> DayResponse {
    let stored = summary.days.get(&date.to_string());
    let computed = computed_with_exclusions(
        date,
        config,
        stored
            .map(|d| d.excluded_sessions.as_slice())
            .unwrap_or(&[]),
    );
    let window = config.effective_work_window(date);
    DayResponse {
        date: date.to_string(),
        shift: config.shift_label(date),
        shift_overridden: config.shift_override(date).is_some() && !config.is_b2b(date),
        work_window: window.map(|window| WorkWindowResponse {
            start: window.start.format("%H:%M").to_string(),
            end: window.end.format("%H:%M").to_string(),
        }),
        sessions: computed.sessions,
        computed_hours: computed.hours,
        manual_override: stored.is_some_and(|day| day.manual_override),
        stored_hours: stored.map(|day| day.hours),
        excluded_sessions: stored
            .map(|day| day.excluded_sessions.clone())
            .unwrap_or_default(),
        note: stored.and_then(|day| day.note.clone()),
    }
}

#[derive(Deserialize)]
struct HoursInput {
    hours: Option<String>,
    #[serde(default)]
    exclude_session: Option<String>,
    /// Klucz wykluczonego segmentu z `DaySession.key` — zdejmuje wykluczenia, ktore go wycinaly.
    #[serde(default)]
    include_session: Option<String>,
}

async fn put_day(
    State(state): State<AppState>,
    Path(date): Path<String>,
    Json(input): Json<HoursInput>,
) -> Result<Json<DayResponse>, ApiError> {
    let date = parse_date(&date)?;
    if let Some(segment) = input.include_session {
        let Some((start, end)) = overtime::session_exclusion_range(date, &segment) else {
            return Err(bad_request("segment", &segment));
        };
        return mutate_day(state, date, move |summary, config| {
            if let Some(entry) = summary.days.get_mut(&date.to_string()) {
                entry
                    .excluded_sessions
                    .retain(|key| !overtime::exclusion_covers_segment(date, key, start, end));
            }
            store_computed_day(summary, date, config);
            Ok(())
        })
        .await;
    }
    if let Some(mut exclusion) = input.exclude_session {
        if overtime::session_exclusion_range(date, &exclusion).is_none() {
            return Err(bad_request("przedział wykluczenia", &exclusion));
        }
        return mutate_day(state, date, move |summary, config| {
            // Older clients send minute labels; store exact bounds whenever still available.
            if let Some(session) = cached_compute_day(date, config)
                .sessions
                .iter()
                .find(|s| format!("{}→{}", s.start, s.end) == exclusion)
            {
                exclusion = session.key.clone();
            }
            // Anchor to the selected segment so a still-running segment stays excluded.
            let (start, _) = overtime::session_exclusion_range(date, &exclusion).unwrap();
            exclusion = format!("{}→*", start.and_utc().to_rfc3339());
            let entry = summary
                .days
                .entry(date.to_string())
                .or_insert_with(|| archive::day_entry(date, 0.0, None, false, config));
            if !entry.excluded_sessions.contains(&exclusion) {
                entry.excluded_sessions.push(exclusion);
            }
            store_computed_day(summary, date, config);
            Ok(())
        })
        .await;
    }
    let hours = crate::tui::state::parse_hours(input.hours.as_deref().unwrap_or(""))
        .map_err(|e| (StatusCode::UNPROCESSABLE_ENTITY, e))?;
    mutate_day(state, date, move |summary, config| {
        let key = date.to_string();
        let entry = summary
            .days
            .entry(key)
            .or_insert_with(|| archive::day_entry(date, 0.0, None, false, config));
        entry.hours = hours;
        entry.formatted = archive::format_hm(hours);
        entry.processed = true;
        entry.manual_override = true;
        Ok(())
    })
    .await
}

fn store_computed_day(
    summary: &mut archive::DailySummaryFile,
    date: NaiveDate,
    config: &config::Config,
) {
    let previous = summary.days.get(&date.to_string());
    let exclusions = previous
        .map(|d| d.excluded_sessions.clone())
        .unwrap_or_default();
    let computed = computed_with_exclusions(date, config, &exclusions);
    let mut entry = archive::day_entry(
        date,
        computed.hours,
        Some(&computed.projects),
        false,
        config,
    );
    entry.note = previous.and_then(|d| d.note.clone());
    entry.excluded_sessions = exclusions;
    summary.days.insert(date.to_string(), entry);
}

async fn delete_override(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<DayResponse>, ApiError> {
    let date = parse_date(&date)?;
    mutate_day(state, date, move |summary, config| {
        store_computed_day(summary, date, config);
        Ok(())
    })
    .await
}

async fn lock_day(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<DayResponse>, ApiError> {
    let date = parse_date(&date)?;
    mutate_day(state, date, move |summary, config| {
        let key = date.to_string();
        store_computed_day(summary, date, config);
        summary.days.get_mut(&key).unwrap().manual_override = true;
        Ok(())
    })
    .await
}

#[derive(Clone, Serialize)]
struct GitCommit {
    time: String,
    subject: String,
}

#[derive(Clone, Serialize)]
struct GitProject {
    project: String,
    commits: Vec<GitCommit>,
}

#[derive(Clone)]
struct MonthGitCommit {
    committer_date: NaiveDate,
    author_datetime: String,
    subject: String,
}

#[derive(Clone)]
struct MonthGitProject {
    project: String,
    commits: Vec<MonthGitCommit>,
}

struct MonthGitData {
    by_day: HashMap<NaiveDate, Vec<GitProject>>,
    projects: Vec<MonthGitProject>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct MonthGitKey {
    from: NaiveDate,
    to: NaiveDate,
    author: Option<String>,
    repos_key: u64,
}

type MonthGitSlot = Arc<std::sync::Mutex<Option<(u64, Arc<MonthGitData>)>>>;

static GIT_MONTH_CACHE: LazyLock<std::sync::Mutex<HashMap<MonthGitKey, MonthGitSlot>>> =
    LazyLock::new(Default::default);

#[derive(Clone, PartialEq, Eq, Hash)]
struct RepoMonthKey {
    path: PathBuf,
    from: NaiveDate,
    to: NaiveDate,
    author: Option<String>,
}

type RepoMonthEntry = (u64, Option<MonthGitProject>);

static GIT_REPO_MONTH_CACHE: LazyLock<std::sync::Mutex<HashMap<RepoMonthKey, RepoMonthEntry>>> =
    LazyLock::new(Default::default);

struct ReposFingerprintCache {
    repos_key: u64,
    checked_at: Instant,
    repos: Vec<(PathBuf, u64)>,
    fingerprint: u64,
}

static REPOS_FP_CACHE: LazyLock<std::sync::Mutex<Option<ReposFingerprintCache>>> =
    LazyLock::new(Default::default);

fn month_last_day(first: NaiveDate) -> NaiveDate {
    first
        .with_day(1)
        .unwrap()
        .checked_add_months(chrono::Months::new(1))
        .map(|next| next - Duration::days(1))
        .unwrap_or(first)
}

fn repos_config_key(home: &FsPath, config: &config::Config) -> u64 {
    let mut h = DefaultHasher::new();
    home.hash(&mut h);
    config.projects.tracked_path.hash(&mut h);
    config.projects.extra_git_paths.hash(&mut h);
    h.finish()
}

fn hash_path_meta(path: &FsPath, h: &mut DefaultHasher) {
    if let Ok(m) = fs::metadata(path) {
        1u8.hash(h);
        m.ino().hash(h);
        m.len().hash(h);
        m.modified().ok().hash(h);
        m.ctime().hash(h);
        m.ctime_nsec().hash(h);
    } else {
        0u8.hash(h);
    }
}

fn hash_refs_dir(dir: &FsPath, max_depth: Option<usize>, skip_t3: bool, h: &mut DefaultHasher) {
    hash_path_meta(dir, h);
    let mut walk = walkdir::WalkDir::new(dir)
        .follow_links(false)
        .sort_by_file_name();
    if let Some(depth) = max_depth {
        walk = walk.max_depth(depth);
    }
    for entry in walk
        .into_iter()
        .filter_entry(|e| !(skip_t3 && e.depth() == 1 && e.file_name() == "t3"))
        .flatten()
    {
        if entry.depth() == 0 {
            continue;
        }
        entry
            .path()
            .strip_prefix(dir)
            .unwrap_or(entry.path())
            .hash(h);
        hash_path_meta(entry.path(), h);
    }
}

type ReposFingerprint = (u64, Vec<(PathBuf, u64)>, u64);

fn discover_git_repos_and_fp(config: &config::Config) -> Result<ReposFingerprint, ApiError> {
    const FP_TTL: std::time::Duration = std::time::Duration::from_secs(3);
    let home = dirs::home_dir().ok_or_else(|| internal("Brak katalogu domowego".into()))?;
    let rkey = repos_config_key(&home, config);
    {
        let guard = REPOS_FP_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cache) = guard.as_ref()
            && cache.repos_key == rkey
            && cache.checked_at.elapsed() < FP_TTL
        {
            return Ok((rkey, cache.repos.clone(), cache.fingerprint));
        }
    }
    // Brak katalogu z repo (świeża maszyna, test) = brak commitów, nie błąd.
    // Zachowujemy pierwszeństwo repo z `tracked_path` przed `extra_git_paths`.
    let mut tracked_repos: Vec<PathBuf> = fs::read_dir(home.join(&config.projects.tracked_path))
        .map(|entries| entries.flatten().map(|entry| entry.path()).collect())
        .unwrap_or_default();
    tracked_repos.retain(|path| path.join(".git").is_dir());
    tracked_repos.sort();

    let extra_repos: Vec<PathBuf> = config
        .projects
        .extra_git_paths
        .iter()
        .map(|p| home.join(p))
        .filter(|path| path.join(".git").is_dir())
        .collect();

    let mut raw_repos = tracked_repos;
    raw_repos.extend(extra_repos);

    let mut repos = Vec::with_capacity(raw_repos.len());
    let mut combined = DefaultHasher::new();
    for repo in raw_repos {
        let mut rh = DefaultHasher::new();
        repo.hash(&mut rh);
        let git_dir = repo.join(".git");
        hash_path_meta(&git_dir.join("HEAD"), &mut rh);
        hash_path_meta(&git_dir.join("packed-refs"), &mut rh);
        hash_path_meta(&git_dir.join("logs/HEAD"), &mut rh);
        hash_path_meta(&git_dir.join("shallow"), &mut rh);
        // Rekurencyjnie całe `.git/refs` bez limitu głębokości (z wyłączeniem `refs/t3/*`).
        hash_refs_dir(&git_dir.join("refs"), None, true, &mut rh);
        // Reftable i powiązane worktree (detached HEAD / ich reflogi).
        hash_refs_dir(&git_dir.join("reftable"), Some(3), false, &mut rh);
        hash_refs_dir(&git_dir.join("worktrees"), Some(3), false, &mut rh);
        let repo_fp = rh.finish();
        repo.hash(&mut combined);
        repo_fp.hash(&mut combined);
        repos.push((repo, repo_fp));
    }
    let fp = combined.finish();
    *REPOS_FP_CACHE.lock().unwrap_or_else(|e| e.into_inner()) = Some(ReposFingerprintCache {
        repos_key: rkey,
        checked_at: Instant::now(),
        repos: repos.clone(),
        fingerprint: fp,
    });
    Ok((rkey, repos, fp))
}

fn repo_commits_month(
    path: &FsPath,
    from: NaiveDate,
    to: NaiveDate,
    author: Option<&str>,
) -> Result<Option<MonthGitProject>, String> {
    let mut args: Vec<String> = vec![
        "log".into(),
        // t3 tworzy refs/t3/checkpoints/* przy każdej turze agenta. To nie są
        // commity użytkownika, zaśmiecałyby podsumowanie AI.
        "--exclude=refs/t3/*".into(),
        "--all".into(),
        "--since".into(),
        format!("{from} 00:00:00"),
        "--until".into(),
        format!("{to} 23:59:59"),
        "--date=format-local:%Y-%m-%d %H:%M".into(),
        // %cd = data committera (wg niej filtruje --since/--until), %ad = data autora (wyświetlana).
        "--pretty=format:%cd\t%ad\t%s".into(),
    ];
    if let Some(author) = author {
        args.push(format!("--author={author}"));
    } else {
        args.push("--no-merges".into());
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(&args)
        .output()
        .map_err(|e| format!("git log ({}): {e}", path.display()))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(format!(
            "git log ({}) zakończył się błędem {}: {}",
            path.display(),
            output.status,
            stderr.trim()
        ));
    }
    let commits: Vec<MonthGitCommit> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (cd, rest) = line.split_once('\t')?;
            let (ad, subject) = rest.split_once('\t')?;
            let committer_date = NaiveDate::parse_from_str(cd.get(..10)?, "%Y-%m-%d").ok()?;
            Some(MonthGitCommit {
                committer_date,
                author_datetime: ad.to_string(),
                subject: subject.chars().take(120).collect(),
            })
        })
        .collect();
    if commits.is_empty() {
        return Ok(None);
    }
    let Some(name) = path.file_name() else {
        return Ok(None);
    };
    Ok(Some(MonthGitProject {
        project: name.to_string_lossy().to_string(),
        commits,
    }))
}

fn build_month_git_data(
    repos: &[(PathBuf, u64)],
    first: NaiveDate,
    last: NaiveDate,
    author: Option<&str>,
    tracked_path: &str,
) -> (MonthGitData, bool) {
    use std::sync::atomic::{AtomicUsize, Ordering};
    if repos.is_empty() {
        return (
            MonthGitData {
                by_day: HashMap::new(),
                projects: Vec::new(),
            },
            true,
        );
    }
    let author_owned = author.map(str::to_owned);
    let mut found: Vec<Option<MonthGitProject>> = vec![None; repos.len()];
    let mut todo: Vec<(usize, &PathBuf, u64)> = Vec::new();
    {
        let cache = GIT_REPO_MONTH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, (path, repo_fp)) in repos.iter().enumerate() {
            let key = RepoMonthKey {
                path: path.clone(),
                from: first,
                to: last,
                author: author_owned.clone(),
            };
            if let Some((cached_fp, cached_proj)) = cache.get(&key)
                && *cached_fp == *repo_fp
            {
                found[idx] = cached_proj.clone();
            } else {
                todo.push((idx, path, *repo_fp));
            }
        }
    }

    let mut all_ok = true;
    if !todo.is_empty() {
        // Osobny scope zamiast jsonl::WORKER_POOL: blokujące podprocesy `git` nigdy nie głodują JSONL/dni.
        let next = AtomicUsize::new(0);
        let computed = std::sync::Mutex::new(Vec::with_capacity(todo.len()));
        let threads = todo.len().min(6);
        std::thread::scope(|scope| {
            for _ in 0..threads {
                scope.spawn(|| {
                    let mut local = Vec::new();
                    while let Some(&(idx, path, repo_fp)) =
                        todo.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let res = repo_commits_month(path, first, last, author);
                        local.push((idx, path.clone(), repo_fp, res));
                    }
                    if !local.is_empty() {
                        computed
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .extend(local);
                    }
                });
            }
        });
        let fresh = computed.into_inner().unwrap_or_else(|e| e.into_inner());
        let mut cache = GIT_REPO_MONTH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if cache.len() >= 256 {
            cache.clear();
        }
        for (idx, path, repo_fp, res) in fresh {
            match res {
                Ok(proj) => {
                    cache.insert(
                        RepoMonthKey {
                            path,
                            from: first,
                            to: last,
                            author: author_owned.clone(),
                        },
                        (repo_fp, proj.clone()),
                    );
                    found[idx] = proj;
                }
                Err(err) => {
                    // Jedno uszkodzone/zajęte repo nie blokuje pozostałych (ani FV), ale nie
                    // zapisujemy go w cache — kolejne żądanie ponowi tylko to jedno repo.
                    eprintln!("after15: {err}");
                    all_ok = false;
                }
            }
        }
    }

    // Nie deduplikujemy przed rozbiciem na dni/zakres: zachowujemy kolejność repo
    // (`tracked_path` przed `extra_git_paths`), a `sort_by` + `dedup_by` idzie per dzień/zakres.
    let projects: Vec<MonthGitProject> = found
        .into_iter()
        .flatten()
        .map(|mut project| {
            project.project = report::normalize_project_name(&project.project, tracked_path);
            project
        })
        .collect();

    let mut by_day: HashMap<NaiveDate, Vec<GitProject>> = HashMap::new();
    for proj in &projects {
        let mut day_buckets: HashMap<NaiveDate, Vec<GitCommit>> = HashMap::new();
        for c in &proj.commits {
            let time = c
                .author_datetime
                .split_once(' ')
                .map(|(_, hm)| hm)
                .unwrap_or(&c.author_datetime)
                .to_string();
            day_buckets
                .entry(c.committer_date)
                .or_default()
                .push(GitCommit {
                    time,
                    subject: c.subject.clone(),
                });
        }
        for (date, mut commits) in day_buckets {
            commits.sort_by(|a, b| a.time.cmp(&b.time));
            by_day.entry(date).or_default().push(GitProject {
                project: proj.project.clone(),
                commits,
            });
        }
    }
    for day_projects in by_day.values_mut() {
        day_projects.sort_by(|a, b| a.project.cmp(&b.project));
        day_projects.dedup_by(|a, b| a.project == b.project);
    }
    (MonthGitData { by_day, projects }, all_ok)
}

/// Jedno `git log` za cały miesiąc z cache per-repo i singleflight per zakres:
/// równoległe `/git` + `/git-summary` oraz kolejne dni miesiąca korzystają z tego samego cache.
fn get_month_git(
    year: i32,
    month: u32,
    from_override: Option<NaiveDate>,
    author: Option<&str>,
    config: &config::Config,
) -> Result<Arc<MonthGitData>, ApiError> {
    let (rkey, repos, fp) = discover_git_repos_and_fp(config)?;
    let month_first = NaiveDate::from_ymd_opt(year, month, 1)
        .ok_or_else(|| internal("Nieprawidłowy miesiąc".into()))?;
    let last = month_last_day(month_first);
    // W miesiącu cutoveru B2B (np. 2026-09) zapytanie zaczyna się od `from_override` lub `b2b_from`.
    let first = if let Some(ov) = from_override
        && ov > month_first
        && ov <= last
    {
        ov
    } else if author.is_some()
        && let Some(b2b_from) = config.billing.b2b_from
        && b2b_from > month_first
        && b2b_from <= last
    {
        b2b_from
    } else {
        month_first
    };
    let key = MonthGitKey {
        from: first,
        to: last,
        author: author.map(str::to_owned),
        repos_key: rkey,
    };
    let slot = {
        let mut map = GIT_MONTH_CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 24 && !map.contains_key(&key) {
            map.clear();
        }
        map.entry(key)
            .or_insert_with(|| Arc::new(std::sync::Mutex::new(None)))
            .clone()
    };
    let mut entry = slot.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((cached_fp, data)) = entry.as_ref()
        && *cached_fp == fp
    {
        return Ok(Arc::clone(data));
    }
    let (built, all_ok) =
        build_month_git_data(&repos, first, last, author, &config.projects.tracked_path);
    let data = Arc::new(built);
    if all_ok {
        *entry = Some((fp, Arc::clone(&data)));
    }
    Ok(data)
}

/// `git log` w jednym repo za `from..=to`. `author` (dni B2B) odsiewa commity
/// z konta pracowniczego i cudze, ściągnięte przez pulla.
fn repo_commits(
    path: &FsPath,
    from: NaiveDate,
    to: NaiveDate,
    author: Option<&str>,
    time_format: &str,
) -> Option<GitProject> {
    let mut args: Vec<String> = vec![
        "log".into(),
        "--exclude=refs/t3/*".into(),
        "--all".into(),
        "--since".into(),
        format!("{from} 00:00:00"),
        "--until".into(),
        format!("{to} 23:59:59"),
        format!("--date=format-local:{time_format}"),
        "--pretty=format:%ad\t%s".into(),
    ];
    if let Some(author) = author {
        args.push(format!("--author={author}"));
    } else {
        args.push("--no-merges".into());
    }
    let output = std::process::Command::new("git")
        .arg("-C")
        .arg(path)
        .args(&args)
        .output()
        .ok()?;
    let mut commits: Vec<GitCommit> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| {
            let (time, subject) = line.split_once('\t')?;
            Some(GitCommit {
                time: time.to_string(),
                subject: subject.chars().take(120).collect(),
            })
        })
        .collect();
    if commits.is_empty() {
        return None;
    }
    commits.sort_by(|a, b| a.time.cmp(&b.time));
    Some(GitProject {
        project: path.file_name()?.to_string_lossy().to_string(),
        commits,
    })
}

fn collect_day_git(date: NaiveDate, config: &config::Config) -> Result<Vec<GitProject>, ApiError> {
    let data = get_month_git(
        date.year(),
        date.month(),
        None,
        config.git_author_for(date),
        config,
    )?;
    Ok(data.by_day.get(&date).cloned().unwrap_or_default())
}

/// `git log` za `from..=to` we wszystkich repo z `~/<tracked_path>` i `extra_git_paths`.
fn collect_git_range(
    from: NaiveDate,
    to: NaiveDate,
    author: Option<&str>,
    time_format: &str,
    config: &config::Config,
) -> Result<Vec<GitProject>, ApiError> {
    if from.year() == to.year() && from.month() == to.month() && time_format == "%Y-%m-%d %H:%M" {
        let data = get_month_git(from.year(), from.month(), Some(from), author, config)?;
        let mut out = Vec::new();
        for proj in &data.projects {
            let mut commits: Vec<GitCommit> = proj
                .commits
                .iter()
                .filter(|c| c.committer_date >= from && c.committer_date <= to)
                .map(|c| GitCommit {
                    time: c.author_datetime.clone(),
                    subject: c.subject.clone(),
                })
                .collect();
            if commits.is_empty() {
                continue;
            }
            commits.sort_by(|a, b| a.time.cmp(&b.time));
            out.push(GitProject {
                project: proj.project.clone(),
                commits,
            });
        }
        out.sort_by(|a, b| a.project.cmp(&b.project));
        out.dedup_by(|a, b| a.project == b.project);
        return Ok(out);
    }
    let (_, repos, _) = discover_git_repos_and_fp(config)?;
    let found: Vec<Option<GitProject>> = std::thread::scope(|scope| {
        let jobs: Vec<_> = repos
            .iter()
            .map(|(path, _)| scope.spawn(move || repo_commits(path, from, to, author, time_format)))
            .collect();
        jobs.into_iter()
            .map(|job| job.join().ok().flatten())
            .collect()
    });
    let mut projects: Vec<GitProject> = found
        .into_iter()
        .flatten()
        .map(|mut project| {
            project.project =
                report::normalize_project_name(&project.project, &config.projects.tracked_path);
            project
        })
        .collect();
    projects.sort_by(|a, b| a.project.cmp(&b.project));
    projects.dedup_by(|a, b| a.project == b.project);
    Ok(projects)
}

async fn get_day_git(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<Vec<GitProject>>, ApiError> {
    let date = parse_date(&date)?;
    tokio::task::spawn_blocking(move || collect_day_git(date, &state.config()).map(Json))
        .await
        .map_err(join_error)?
}

// AI day summaries are billed per call — persist by commit-set hash so repeat
// clicks and page/service restarts don't regenerate (and don't re-bill).
fn git_summaries_path() -> Option<PathBuf> {
    dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".local/share")))
        .map(|p| p.join("claude-overtime/git_summaries.json"))
}

#[derive(Clone, PartialEq, Eq)]
struct SummariesFileStamp {
    path: PathBuf,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
    ctime: i64,
    ctime_nsec: i64,
}

type GitSummariesMap = HashMap<String, (u64, String)>;
type CachedGitSummaries = (SummariesFileStamp, Arc<GitSummariesMap>);
static GIT_SUMMARIES_CACHE: LazyLock<StdRwLock<Option<CachedGitSummaries>>> =
    LazyLock::new(Default::default);

fn load_git_summaries_cached() -> Arc<GitSummariesMap> {
    let Some(path) = git_summaries_path() else {
        return Arc::default();
    };
    load_git_summaries_cached_from(&path, &GIT_SUMMARIES_CACHE)
}

fn load_git_summaries_cached_from(
    path: &FsPath,
    cache: &StdRwLock<Option<CachedGitSummaries>>,
) -> Arc<GitSummariesMap> {
    let Ok(meta) = fs::metadata(path) else {
        return Arc::default();
    };
    let stamp = SummariesFileStamp {
        path: path.to_path_buf(),
        ino: meta.ino(),
        len: meta.len(),
        modified: meta.modified().ok(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    };
    if let Some((cached_stamp, map)) = cache
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        && *cached_stamp == stamp
    {
        return Arc::clone(map);
    }
    let Ok(content) = fs::read_to_string(path) else {
        return Arc::default();
    };
    let Ok(map) = serde_json::from_str::<GitSummariesMap>(&content) else {
        return Arc::default();
    };
    let parsed: Arc<GitSummariesMap> = Arc::new(map);
    *cache.write().unwrap_or_else(|e| e.into_inner()) = Some((stamp, Arc::clone(&parsed)));
    parsed
}

fn load_git_summaries() -> GitSummariesMap {
    git_summaries_path()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|c| serde_json::from_str(&c).ok())
        .unwrap_or_default()
}

// Jeden zamek na plik — read-modify-write z dwoch requestow nie moze sie nadpisac.
static SUMMARIES_LOCK: LazyLock<std::sync::Mutex<()>> = LazyLock::new(Default::default);

/// Dopisuje jedno podsumowanie. Zapis po kazdym udanym wywolaniu AI, zeby blad
/// kolejnego repo nie kasowal tego, za co user juz zaplacil.
fn store_git_summary(key: String, fingerprint: u64, summary: &str) {
    let _guard = SUMMARIES_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut stored = load_git_summaries();
    stored.insert(key, (fingerprint, summary.to_string()));
    save_git_summaries(&stored);
}

fn save_git_summaries(map: &GitSummariesMap) {
    if let Some(path) = git_summaries_path() {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        if fs::write(&tmp, serde_json::to_string(map).unwrap_or_default()).is_ok() {
            let _ = fs::rename(&tmp, &path);
        }
        *GIT_SUMMARIES_CACHE
            .write()
            .unwrap_or_else(|e| e.into_inner()) = None;
    }
}

#[derive(Clone, Deserialize, Serialize)]
struct InvoiceHistoryEntry {
    #[serde(default)]
    id: u64,
    month: String,
    project: String,
    hours: f64,
    summary: String,
    settled_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    hourly_net: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    updated_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    deleted_at: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_summaries: Vec<String>,
}

fn invoice_history_path() -> Result<std::path::PathBuf, ApiError> {
    dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".local/share")))
        .map(|p| p.join("claude-overtime/invoice_history.json"))
        .ok_or_else(|| internal("Brak katalogu danych dla historii faktur".into()))
}

fn load_invoice_history() -> Result<Vec<InvoiceHistoryEntry>, ApiError> {
    let path = invoice_history_path()?;
    match fs::read_to_string(&path) {
        Ok(content) => serde_json::from_str(&content)
            .map_err(|e| internal(format!("Nie można odczytać historii faktur: {e}"))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(internal(format!("Nie można odczytać historii faktur: {e}"))),
    }
}

fn save_invoice_history(entries: &[InvoiceHistoryEntry]) -> Result<(), ApiError> {
    let path = invoice_history_path()?;
    let parent = path
        .parent()
        .ok_or_else(|| internal("Nieprawidłowa ścieżka historii faktur".into()))?;
    fs::create_dir_all(parent)
        .map_err(|e| internal(format!("Nie można utworzyć katalogu historii faktur: {e}")))?;
    let temporary = path.with_extension("json.tmp");
    let content = serde_json::to_vec_pretty(entries)
        .map_err(|e| internal(format!("Nie można zapisać historii faktur: {e}")))?;
    fs::write(&temporary, content)
        .and_then(|_| fs::rename(&temporary, &path))
        .map_err(|e| internal(format!("Nie można zapisać historii faktur: {e}")))
}

fn ensure_invoice_history_ids(entries: &mut [InvoiceHistoryEntry]) -> bool {
    let mut next = entries
        .iter()
        .map(|entry| entry.id)
        .max()
        .unwrap_or_default()
        .saturating_add(1)
        .max(Utc::now().timestamp_millis().max(1) as u64);
    let mut changed = false;
    for entry in entries.iter_mut().filter(|entry| entry.id == 0) {
        entry.id = next;
        next = next.saturating_add(1);
        changed = true;
    }
    changed
}

fn invoice_attachment_path(id: u64) -> Result<std::path::PathBuf, ApiError> {
    invoice_history_path().map(|path| {
        path.parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("invoice_attachments")
            .join(format!("{id}.pdf"))
    })
}

fn write_invoice_attachment(
    entry: &InvoiceHistoryEntry,
    config: &config::Config,
) -> Result<std::path::PathBuf, ApiError> {
    let destination = invoice_attachment_path(entry.id)?;
    let parent = destination
        .parent()
        .ok_or_else(|| internal("Nieprawidłowa ścieżka załącznika FV".into()))?;
    fs::create_dir_all(parent)
        .map_err(|e| internal(format!("Nie można utworzyć katalogu załączników FV: {e}")))?;
    let temporary = destination.with_extension("pdf.tmp");
    let rate = entry
        .hourly_net
        .filter(|rate| rate.is_finite() && *rate > 0.0)
        .unwrap_or(config.billing.hourly_net);
    let mut snapshot_config = config.clone();
    snapshot_config.billing.hourly_net = rate;
    let row = pdf::InvoiceRow {
        project: entry.project.clone(),
        hours: entry.hours,
        display_hours: entry.hours,
        amount: archive::round2(entry.hours * rate),
        summary: Some(entry.summary.clone()),
    };
    pdf::generate_invoice_attachment_to(&entry.month, &[row], &snapshot_config, temporary.clone())
        .map_err(internal)?;
    fs::rename(&temporary, &destination)
        .map_err(|e| internal(format!("Nie można zapisać załącznika FV: {e}")))?;
    Ok(destination)
}

fn validate_invoice_history_fields(
    month: &str,
    project: &str,
    hours: f64,
    summary: &str,
    hourly_net: f64,
) -> Result<(String, String), ApiError> {
    parse_month(month)?;
    let project = project.trim().to_string();
    let summary = summary.trim().to_string();
    if project.is_empty() || project.len() > 200 {
        return Err(bad_request("projekt (1–200 znaków)", project.as_str()));
    }
    if summary.is_empty() || summary.len() > 4000 {
        return Err(bad_request("opis (1–4000 znaków)", project.as_str()));
    }
    if hours <= 0.0 || !valid_invoice_hours(hours) {
        return Err(bad_request(
            "godziny (H:MM od 0:01 do 9999:00)",
            project.as_str(),
        ));
    }
    if !hourly_net.is_finite() || !(0.01..=1_000_000.0).contains(&hourly_net) {
        return Err(bad_request("stawka godzinowa", &hourly_net.to_string()));
    }
    Ok((project, summary))
}

static INVOICE_HISTORY_LOCK: std::sync::LazyLock<std::sync::Mutex<()>> =
    std::sync::LazyLock::new(Default::default);

/// Zapas: claude CLI (subscription auth) z małym Haiku, gdy Codex zawiedzie.
/// --strict-mcp-config i --setting-sources '' są nośne: bez nich każde wywołanie startuje
/// wszystkie serwery MCP, hooki i pluginy z ~/.claude (~5,7 s CPU i ~324 MB zamiast ~0,9 s),
/// a lista commitów staje się osiągalna dla serwerów pamięci w rodzaju Hindsight.
/// Nie dodawać --tools '': zmierzone 140 s wobec 29 s bez tej flagi.
fn run_claude(prompt: &str) -> Result<String, ApiError> {
    use std::io::Write;
    let claude_bin = dirs::home_dir()
        .map(|h| h.join(".local/bin/claude"))
        .filter(|p| p.exists())
        .map(|p| p.to_string_lossy().to_string())
        .unwrap_or_else(|| "claude".to_string());
    let mut child = std::process::Command::new("timeout")
        .args([
            "120",
            &claude_bin,
            "-p",
            "--model",
            "claude-haiku-4-5",
            "--strict-mcp-config",
            "--setting-sources",
            "",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| internal(format!("Nie można uruchomić claude: {e}")))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .map_err(|e| internal(e.to_string()))?;
    let output = child
        .wait_with_output()
        .map_err(|e| internal(e.to_string()))?;
    let summary = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if !output.status.success() || summary.is_empty() {
        return Err(internal(git_summary_error(&String::from_utf8_lossy(
            &output.stderr,
        ))));
    }
    Ok(summary)
}

/// Model Codexa do podsumowań (wybór Jarka, 2026-09-07).
const CODEX_MODEL: &str = "gpt-5.6-luna";

/// Codex z modelem `CODEX_MODEL`. `--ephemeral` nie zostawia pliku sesji
/// w ~/.codex/sessions, więc podsumowanie nie wpada do liczenia nadgodzin.
/// `-o` daje samą odpowiedź, bez logu przebiegu.
fn run_codex(prompt: &str) -> Result<String, ApiError> {
    use std::io::Write;
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out_path =
        std::env::temp_dir().join(format!("after15-codex-{}-{seq}.txt", std::process::id()));
    let mut child = std::process::Command::new("timeout")
        .args([
            "120",
            "codex",
            "exec",
            "--ephemeral",
            "--skip-git-repo-check",
            "-s",
            "read-only",
            "-C",
            "/tmp",
            "-m",
            CODEX_MODEL,
            "-o",
            &out_path.to_string_lossy(),
            "-",
        ])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| internal(format!("Nie można uruchomić codex: {e}")))?;
    child
        .stdin
        .take()
        .unwrap()
        .write_all(prompt.as_bytes())
        .map_err(|e| internal(e.to_string()))?;
    let output = child
        .wait_with_output()
        .map_err(|e| internal(e.to_string()))?;
    let summary = fs::read_to_string(&out_path)
        .unwrap_or_default()
        .trim()
        .to_string();
    let _ = fs::remove_file(&out_path);
    if !output.status.success() || summary.is_empty() {
        eprintln!(
            "[WARN] codex exec nieudany: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Err(internal(
            "Nie udało się wygenerować podsumowania".to_string(),
        ));
    }
    Ok(summary)
}

/// Najpierw Codex (Luna), przy błędzie claude (Haiku) jako zapas.
fn run_ai(prompt: &str) -> Result<String, ApiError> {
    match run_codex(prompt) {
        Ok(summary) => Ok(summary),
        Err((_, message)) => {
            eprintln!("[WARN] codex nieudany ({message}), próbuję claude");
            run_claude(prompt)
        }
    }
}

fn git_fingerprint(projects: &[GitProject], author: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    "format-v2".hash(&mut hasher); // bump to invalidate summaries after prompt changes
    // Only hashed when set, so hashes of pre-cutover days stay identical.
    if let Some(author) = author {
        author.hash(&mut hasher);
    }
    for project in projects {
        project.project.hash(&mut hasher);
        for commit in &project.commits {
            commit.time.hash(&mut hasher);
            commit.subject.hash(&mut hasher);
        }
    }
    hasher.finish()
}

fn git_summary_error(stderr: &str) -> String {
    if stderr.contains("OAuth session expired") {
        "Sesja Claude wygasła — zaloguj się ponownie w terminalu poleceniem `claude`.".to_string()
    } else {
        "Nie udało się wygenerować podsumowania".to_string()
    }
}

async fn get_git_summary(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let date = parse_date(&date)?;
    tokio::task::spawn_blocking(move || {
        let stored = load_git_summaries_cached();
        let key = date.to_string();
        let Some((cached_fp, cached_text)) = stored.get(&key) else {
            return Ok(Json(serde_json::json!({"summary": Option::<String>::None})));
        };
        let config = state.config();
        let projects = collect_day_git(date, &config)?;
        let summary = (*cached_fp == git_fingerprint(&projects, config.git_author_for(date)))
            .then(|| cached_text.clone());
        Ok(Json(serde_json::json!({"summary": summary})))
    })
    .await
    .map_err(join_error)?
}

// Zwraca zapisane podsumowanie albo generuje nowe. Wywolanie AI jest platne,
// wiec generujemy tylko gdy odcisk zestawu commitow sie zmienil.
fn ensure_git_summary(date: NaiveDate, config: &config::Config) -> Result<String, ApiError> {
    let projects = collect_day_git(date, config)?;
    if projects.is_empty() {
        return Ok("Brak commitów tego dnia.".to_string());
    }
    let fingerprint = git_fingerprint(&projects, config.git_author_for(date));
    let stored = load_git_summaries_cached();
    if let Some((cached_fp, cached)) = stored.get(&date.to_string()) {
        if *cached_fp == fingerprint {
            return Ok(cached.clone());
        }
    }
    let mut prompt = format!(
        "Na podstawie poniższej listy commitów gita z dnia {date} napisz po polsku zwięzłe \
         podsumowanie tego, co zostało zrobione. Dla KAŻDEGO projektu osobny akapit w formacie \
         dokładnie: 'NazwaProjektu: podsumowanie 1-3 zdaniami', akapity rozdzielone pustą linią. \
         Pisz o efektach a nie o commitach. Bez wstępów, nagłówków i markdownu — zwykły tekst.\n\n"
    );
    for project in &projects {
        prompt.push_str(&format!("Projekt {}:\n", project.project));
        for commit in &project.commits {
            prompt.push_str(&format!("- {} {}\n", commit.time, commit.subject));
        }
        prompt.push('\n');
    }
    let summary = run_ai(&prompt)?;
    store_git_summary(date.to_string(), fingerprint, &summary);
    Ok(summary)
}

async fn post_git_summary(
    State(state): State<AppState>,
    Path(date): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let date = parse_date(&date)?;
    tokio::task::spawn_blocking(move || {
        ensure_git_summary(date, &state.config())
            .map(|summary| Json(serde_json::json!({ "summary": summary })))
    })
    .await
    .map_err(join_error)?
}

// Raz na godzine dopisuje brakujace podsumowanie wczorajszego dnia. Gdy jest juz
// zapisane i commity sie nie zmienily, ensure_git_summary nie wola AI.
/// Dobowa archiwizacja wczorajszych godzin z JSONL. Wcześniej robił to tylko
/// pasek Claude Code (`after15 --statusline`), więc bez Claude archiwum stało.
/// Znacznik i lock są wspólne z paskiem, więc dzień zapisuje się raz.
fn daily_archive_tick() {
    let Some(_daily_lock) = archive::lock_daily_automation() else {
        return;
    };
    if !archive::needs_daily_archive() {
        return;
    }
    let Some(_archive_lock) = archive::try_lock_archive() else {
        return;
    };
    match crate::rebuild_archive(&config::load_config(), false, Some(2)) {
        Ok(stats) => {
            eprintln!("[INFO] Dobowe archiwum: {} dni z JSONL", stats.updated);
            archive::mark_daily_archive_done();
        }
        Err(message) => eprintln!("[WARN] Dobowe archiwum nieudane: {message}"),
    }
}

async fn auto_summary_loop() {
    loop {
        let _ = tokio::task::spawn_blocking(daily_archive_tick).await;
        let _ = tokio::task::spawn_blocking(|| {
            crate::telegram::auto_daily_backup(&config::load_config())
        })
        .await;
        let date = today() - Duration::days(1);
        let task =
            tokio::task::spawn_blocking(move || ensure_git_summary(date, &config::load_config()));
        if let Ok(Err((_, message))) = task.await {
            eprintln!("[WARN] Auto-podsumowanie {date} nieudane: {message}");
        }
        let _ = tokio::task::spawn_blocking(jsonl_cache::save_if_dirty).await;
        tokio::time::sleep(std::time::Duration::from_secs(3600)).await;
    }
}

#[derive(Deserialize)]
struct NoteInput {
    note: String,
}

async fn put_note(
    State(state): State<AppState>,
    Path(date): Path<String>,
    Json(input): Json<NoteInput>,
) -> Result<Json<DayResponse>, ApiError> {
    let date = parse_date(&date)?;
    if input.note.chars().count() > 2000 {
        return Err((
            StatusCode::UNPROCESSABLE_ENTITY,
            "Notatka może mieć maksymalnie 2000 znaków".to_string(),
        ));
    }
    let note = input.note.trim().to_string();
    mutate_day(state, date, move |summary, config| {
        let key = date.to_string();
        if !summary.days.contains_key(&key) {
            if note.is_empty() {
                return Ok(());
            }
            let computed = cached_compute_day(date, config);
            summary.days.insert(
                key.clone(),
                archive::day_entry(
                    date,
                    computed.hours,
                    Some(&computed.projects),
                    false,
                    config,
                ),
            );
        }
        summary.days.get_mut(&key).unwrap().note = if note.is_empty() { None } else { Some(note) };
        Ok(())
    })
    .await
}

async fn mutate_day<F>(
    state: AppState,
    date: NaiveDate,
    operation: F,
) -> Result<Json<DayResponse>, ApiError>
where
    F: FnOnce(&mut archive::DailySummaryFile, &config::Config) -> Result<(), String>
        + Send
        + 'static,
{
    let _guard = state.mutation.lock().await;
    let config = state.config();
    tokio::task::spawn_blocking(move || {
        // Akcja ma widzieć bieżące JSONL, nie indeks sprzed kilku sekund.
        jsonl_cache::index_for(&config, std::time::Duration::ZERO);
        let _archive_lock = archive::try_lock_archive().ok_or_else(lock_unavailable)?;
        let mut summary = archive::load_summary_checked().map_err(internal)?;
        operation(&mut summary, &config).map_err(internal)?;
        archive::recalc_months(&mut summary);
        archive::save_summary(&summary).map_err(internal)?;
        Ok(Json(day_payload(&summary, date, &config)))
    })
    .await
    .map_err(join_error)?
}

#[derive(Deserialize)]
struct RebuildQuery {
    days: Option<i64>,
}

async fn rebuild(
    State(state): State<AppState>,
    Query(query): Query<RebuildQuery>,
) -> Result<Json<crate::RebuildStats>, ApiError> {
    let recent_days = query.days.filter(|d| (1..=365).contains(d));
    let mutation = state.mutation.clone();
    let _guard = mutation.lock().await;
    tokio::task::spawn_blocking(move || {
        let _archive_lock = archive::try_lock_archive().ok_or_else(lock_unavailable)?;
        if recent_days.is_none() {
            // Pełne „Przelicz z JSONL” czyści cache przed rebuildem, więc po nim cache jest już ciepły.
            clear_day_caches(true);
        }
        let stats = crate::rebuild_archive(&state.config(), false, recent_days)
            .map_err(internal)?;
        if let Some(days) = recent_days {
            if stats.saved || stats.changed > 0 {
                let cutoff = today() - Duration::days(days);
                DAY_CACHE.lock().unwrap().retain(|date, _| *date < cutoff);
            }
        } else {
            DAY_CACHE.lock().unwrap().clear();
        }
        jsonl_cache::save_if_dirty();
        Ok(Json(stats))
    })
    .await
    .map_err(join_error)?
}

#[derive(Deserialize)]
struct ProjectsQuery {
    mode: Option<String>,
}

#[derive(Serialize)]
struct ProjectResponseRow {
    name: String,
    hours: f64,
    formatted: String,
    share_pct: f64,
    pln: f64,
    // Rozbicie: etatowe nadgodziny (do cutoveru) vs B2B (od cutoveru), godziny i PLN.
    overtime_hours: f64,
    overtime_pln: f64,
    b2b_hours: f64,
    b2b_pln: f64,
}

#[derive(Serialize)]
struct ProjectsResponse {
    mode: String,
    projects: Vec<ProjectResponseRow>,
    total_hours: f64,
    total_formatted: String,
    earned_pln: f64,
    overtime_hours: f64,
    overtime_pln: f64,
    b2b_hours: f64,
    b2b_pln: f64,
}

#[derive(Serialize)]
struct MonthsRow {
    month: String,
    hours: f64,
    formatted: String,
    current: bool,
}

#[derive(Serialize)]
struct MonthsResponse {
    months: Vec<MonthsRow>,
    average_hours: f64,
    average_formatted: String,
    average_months: usize,
    total_hours: f64,
    total_formatted: String,
}

fn current_month() -> String {
    let today = today();
    format!("{}-{:02}", today.year(), today.month())
}

/// Miesiące bieżącego roku, po kluczu "RRRR-MM".
fn this_year_months(
    summary: &archive::DailySummaryFile,
) -> impl Iterator<Item = (&String, &archive::MonthEntry)> {
    let prefix = format!("{}-", crate::current_year());
    summary
        .months
        .iter()
        .filter(move |(key, _)| key.starts_with(&prefix))
}

/// Średnia z zamkniętych miesięcy — bieżący jest niepełny i zaniżałby wynik.
fn month_average(summary: &archive::DailySummaryFile) -> (f64, usize) {
    let current = current_month();
    let past: Vec<f64> = this_year_months(summary)
        .filter(|(key, _)| key.as_str() != current)
        .map(|(_, month)| month.total_hours)
        .collect();
    if past.is_empty() {
        (0.0, 0)
    } else {
        (past.iter().sum::<f64>() / past.len() as f64, past.len())
    }
}

async fn get_months() -> Result<Json<MonthsResponse>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let summary = archive::load_summary_cached().map_err(internal)?;
        let current = current_month();
        let months: Vec<MonthsRow> = this_year_months(&summary)
            .map(|(key, month)| MonthsRow {
                month: key.clone(),
                hours: month.total_hours,
                formatted: archive::format_hm(month.total_hours),
                current: key.as_str() == current,
            })
            .collect();
        let (average_hours, average_months) = month_average(&summary);
        let total_hours: f64 = months.iter().map(|month| month.hours).sum();
        Ok(Json(MonthsResponse {
            months,
            average_hours,
            average_formatted: archive::format_hm(average_hours),
            average_months,
            total_hours,
            total_formatted: archive::format_hm(total_hours),
        }))
    })
    .await
    .map_err(join_error)?
}

async fn get_projects(
    State(state): State<AppState>,
    Query(query): Query<ProjectsQuery>,
) -> Result<Json<ProjectsResponse>, ApiError> {
    let mode = query
        .mode
        .filter(|mode| mode == "overtime" || mode == "all")
        .ok_or_else(|| bad_request("tryb (użyj overtime lub all)", "mode"))?;
    tokio::task::spawn_blocking(move || {
        let summary = archive::load_summary_cached().map_err(internal)?;
        let full = mode == "all";
        let config = state.config();
        let mut projects = summary_projects(&summary);
        let wallet_start = NaiveDate::from_ymd_opt(2026, 1, 1).unwrap();
        projects.retain(|date, _| *date >= wallet_start);
        let totals = crate::calculate_project_totals(&projects, &config, full, None);
        let values: Vec<_> = totals
            .into_iter()
            .map(|project| {
                let hours = project.hours.weekday_hours
                    + project.hours.weekend_hours
                    + if full {
                        project.hours.regular_hours
                    } else {
                        0.0
                    };
                // amount_pln jest liczone per dzien stawka tego dnia (B2B vs nadgodziny),
                // mnozenie sum miesiecznych przez jedna stawke zawyzaloby/zanizalo wrzesien 2026
                let extra = project.hours.weekday_hours + project.hours.weekend_hours;
                (
                    project.name,
                    hours,
                    project.amount_pln,
                    extra - project.b2b_hours,
                    project.amount_pln - project.b2b_pln,
                    project.b2b_hours,
                    project.b2b_pln,
                )
            })
            .collect();
        let total_hours: f64 = values.iter().map(|v| v.1).sum();
        let earned_pln: f64 = values.iter().map(|v| v.2).sum();
        let overtime_hours: f64 = values.iter().map(|v| v.3).sum();
        let overtime_pln: f64 = values.iter().map(|v| v.4).sum();
        let b2b_hours: f64 = values.iter().map(|v| v.5).sum();
        let b2b_pln: f64 = values.iter().map(|v| v.6).sum();
        Ok(Json(ProjectsResponse {
            mode,
            projects: values
                .into_iter()
                .map(
                    |(name, hours, pln, overtime_hours, overtime_pln, b2b_hours, b2b_pln)| {
                        ProjectResponseRow {
                            name,
                            hours,
                            formatted: archive::format_hm(hours),
                            share_pct: if total_hours == 0.0 {
                                0.0
                            } else {
                                hours / total_hours * 100.0
                            },
                            pln,
                            overtime_hours,
                            overtime_pln,
                            b2b_hours,
                            b2b_pln,
                        }
                    },
                )
                .collect(),
            total_hours,
            total_formatted: archive::format_hm(total_hours),
            earned_pln,
            overtime_hours,
            overtime_pln,
            b2b_hours,
            b2b_pln,
        }))
    })
    .await
    .map_err(join_error)?
}

async fn get_pdf(
    State(state): State<AppState>,
    Path(file): Path<String>,
) -> Result<Response, ApiError> {
    let month = file
        .strip_suffix(".pdf")
        .ok_or_else(|| bad_request("nazwę raportu (użyj YYYY-MM.pdf)", &file))?
        .to_string();
    parse_month(&month)?;
    let mutation = state.mutation.clone();
    let _guard = mutation.lock().await;
    tokio::task::spawn_blocking(move || {
        let _archive_lock = archive::try_lock_archive().ok_or_else(lock_unavailable)?;
        let summary = archive::load_summary_cached().map_err(internal)?;
        let path = pdf::generate_pdf(&summary_projects(&summary), &state.config(), Some(&month))
            .map_err(internal)?;
        let bytes = fs::read(path).map_err(|e| internal(e.to_string()))?;
        Ok((
            [(header::CONTENT_TYPE, "application/pdf")],
            Body::from(bytes),
        )
            .into_response())
    })
    .await
    .map_err(join_error)?
}

// ==== Zalacznik do faktury (B2B) ====

/// Pierwszy i ostatni dzien B2B w miesiacu `first`. None, gdy miesiac jest caly sprzed przejscia.
fn b2b_month_range(first: NaiveDate, config: &config::Config) -> Option<(NaiveDate, NaiveDate)> {
    let last = first
        .with_day(1)
        .unwrap()
        .checked_add_months(chrono::Months::new(1))?
        - Duration::days(1);
    let from = config.billing.b2b_from?.max(first);
    (from <= last).then_some((from, last))
}

/// Godziny i kwoty per repo za dni B2B miesiaca. Czysta agregacja — bez gita i bez AI.
/// `days` to te same dni co w widoku miesiaca (z `month_day_data`), wiec godziny bez
/// przypisania do projektu trafiaja do wiersza `UNASSIGNED` i suma faktury = suma miesiaca.
pub fn invoice_rows(
    days: &[(NaiveDate, f64, HashMap<String, jsonl::ProjectHours>)],
    config: &config::Config,
) -> Vec<pdf::InvoiceRow> {
    let mut hours: HashMap<String, (f64, f64)> = HashMap::new();
    for (date, day_hours, projects) in days {
        if !config.is_b2b(*date) {
            continue;
        }
        for entry in month_project_rows(
            projects,
            *day_hours,
            config.day_rate(*date),
            schedule::is_weekend(*date),
            true,
            &config.projects.tracked_path,
        ) {
            let name = entry.name;
            if config.projects.excluded_projects.contains(&name) {
                continue;
            }
            let value = entry.weekday_hours + entry.weekend_hours;
            if value < 0.0001 {
                continue;
            }
            let total = hours.entry(name).or_default();
            total.0 += value;
            total.1 += entry.display_hours;
        }
    }
    let mut rows: Vec<_> = hours
        .into_iter()
        .map(|(project, (hours, display_hours))| pdf::InvoiceRow {
            project,
            hours,
            display_hours,
            amount: archive::round2(hours * config.billing.hourly_net),
            summary: None,
        })
        .collect();
    rows.sort_by(|a, b| {
        b.hours
            .total_cmp(&a.hours)
            .then_with(|| a.project.cmp(&b.project))
    });
    rows
}

/// `invoice4`: punkty per obszar pracy dla nietechnicznego przełożonego (2026-09-07);
/// stare klucze `invoice:`..`invoice3:` zostają w pliku jako martwe.
fn invoice_key(month: &str, project: &str) -> String {
    format!("invoice4:{month}:{project}")
}

fn summary_was_settled(history: &[InvoiceHistoryEntry], project: &str, summary: &str) -> bool {
    history
        .iter()
        .filter(|entry| entry.deleted_at.is_none() && entry.project == project)
        .any(|entry| {
            entry.summary.trim() == summary.trim()
                || entry
                    .previous_summaries
                    .iter()
                    .any(|previous| previous.trim() == summary.trim())
        })
}

fn append_settled_summaries(prompt: &mut String, history: &[InvoiceHistoryEntry], project: &str) {
    let used: Vec<_> = history
        .iter()
        .filter(|entry| entry.deleted_at.is_none() && entry.project == project)
        .collect();
    if used.is_empty() {
        return;
    }
    prompt.push_str(
        "\nPoniższe opisy zostały już użyte w poprzednich załącznikach. Nie opisuj ponownie \
         tych samych prac ani ich parafrazy. Wybierz wyłącznie inne prace z listy commitów:\n",
    );
    for entry in used {
        prompt.push_str(&format!(
            "\nRozliczone {} ({} h):\n{}\n",
            entry.month,
            archive::format_hm(entry.hours),
            entry.summary
        ));
        for previous in &entry.previous_summaries {
            prompt.push_str(&format!("Wcześniejsza wersja tego opisu:\n{previous}\n"));
        }
    }
}

/// Wiersze faktury z opisami prac. Opis z cache'u tylko przy zgodnym fingerprincie commitow;
/// `generate = true` dowoluje brakujace przez claude CLI (platne), po jednym repo na raz.
/// Zwraca tez bledy poszczegolnych repo — jedno padniete nie przerywa reszty.
fn invoice_data(
    month: &str,
    first: NaiveDate,
    config: &config::Config,
    generate: bool,
) -> Result<(Vec<pdf::InvoiceRow>, Vec<String>), ApiError> {
    let summary = archive::load_summary_cached().map_err(internal)?;
    let mut rows = invoice_rows(&month_day_data(&summary, first, config), config);
    let mut errors = Vec::new();
    let Some((from, to)) = b2b_month_range(first, config) else {
        return Ok((rows, errors));
    };
    if rows.is_empty() {
        return Ok((rows, errors));
    }
    let author = config.git_author_for(from);
    let git = collect_git_range(from, to, author, "%Y-%m-%d %H:%M", config)?;
    let stored = load_git_summaries_cached();
    let history = load_invoice_history()?;
    for row in &mut rows {
        let Some(project) = git.iter().find(|p| p.project == row.project) else {
            continue;
        };
        let key = invoice_key(month, &row.project);
        let fingerprint = git_fingerprint(std::slice::from_ref(project), author);
        if let Some((cached_fp, cached)) = stored.get(&key) {
            if *cached_fp == fingerprint && !summary_was_settled(&history, &row.project, cached) {
                row.summary = Some(cached.clone());
                continue;
            }
        }
        if !generate {
            continue;
        }
        let mut prompt = format!(
            "Poniżej lista commitów gita z projektu {} za miesiąc {month}. Napisz po polsku \
             opis prac do załącznika do faktury dla przełożonego, który NIE jest programistą \
             i ma zrozumieć, co konkretnie zostało zrobione i po co.\n\
             Zasady:\n\
             - Forma: lista 3-6 punktów, każdy w osobnej linii zaczynającej się od \"- \". \
             Jeden punkt = jeden obszar pracy (np. ekran, raport, automat, cenniki); \
             wszystkie zmiany z tego samego obszaru łącz w jeden punkt. Punkt zaczyna się \
             krótką nazwą obszaru i dwukropkiem, potem co zrobiono, maks. 25 słów. \
             Bez nagłówków, bez wstępu, bez markdownu poza myślnikiem na początku linii.\n\
             - Pisz o efektach dla użytkowników i firmy: co teraz działa, co zostało naprawione, \
             jaki problem to rozwiązuje, co użytkownik widzi inaczej.\n\
             - Zero żargonu technicznego: nie używaj słów typu commit, refactor, endpoint, API, \
             cache, migracja, hook, deploy, CI, merge, branch, cursor, MD5, fingerprint, \
             reconciliation. Jeśli musisz nazwać mechanizm, opisz go po ludzku \
             (np. zamiast „reconciliation po MD5” napisz „automatyczne wykrywanie, które pliki \
             z cennikiem naprawdę się zmieniły”).\n\
             - Nazwy ekranów i funkcji podawaj tak, jak widzi je użytkownik.\n\
             - Nie wymieniaj commitów po kolei. Pomiń drobne porządki w kodzie, chyba że mają \
             widoczny skutek.\n\n",
            row.project
        );
        append_settled_summaries(&mut prompt, &history, &row.project);
        for commit in &project.commits {
            prompt.push_str(&format!("- {} {}\n", commit.time, commit.subject));
        }
        match run_ai(&prompt) {
            Ok(summary) => {
                if summary_was_settled(&history, &row.project, &summary) {
                    errors.push(format!(
                        "{}: generator powtórzył już rozliczony opis — spróbuj ponownie",
                        row.project
                    ));
                    continue;
                }
                store_git_summary(key, fingerprint, &summary);
                row.summary = Some(summary);
            }
            Err((_, message)) => errors.push(format!("{}: {message}", row.project)),
        }
    }
    Ok((rows, errors))
}

#[derive(Serialize)]
struct InvoiceRowResponse {
    project: String,
    hours: f64,
    display_hours: f64,
    amount: f64,
    summary: Option<String>,
}

fn invoice_response(
    month: String,
    rows: Vec<pdf::InvoiceRow>,
    errors: Vec<String>,
    config: &config::Config,
) -> serde_json::Value {
    serde_json::json!({
        "month": month,
        "hourly_net": config.billing.hourly_net,
        "total_hours": rows.iter().map(|r| r.hours).sum::<f64>(),
        "display_hours": rows.iter().map(|r| r.display_hours).sum::<f64>(),
        "total_amount": archive::round2(rows.iter().map(|r| r.amount).sum()),
        "errors": errors,
        "projects": rows
            .into_iter()
            .map(|r| InvoiceRowResponse { project: r.project, hours: r.hours, display_hours: r.display_hours, amount: r.amount, summary: r.summary })
            .collect::<Vec<_>>(),
    })
}

fn select_invoice_rows(
    rows: Vec<pdf::InvoiceRow>,
    selected: &HashMap<String, f64>,
    hourly_net: f64,
) -> Result<Vec<pdf::InvoiceRow>, ApiError> {
    if let Some(project) = selected
        .keys()
        .find(|project| !rows.iter().any(|row| row.project == project.as_str()))
    {
        return Err(bad_request("projekt", project));
    }
    rows.into_iter()
        .filter_map(|mut row| {
            let hours = *selected.get(&row.project)?;
            if !valid_invoice_hours(hours) {
                return Some(Err(bad_request(
                    "godziny projektu (H:MM od 0:00 do 9999:00)",
                    &row.project,
                )));
            }
            if hours < 0.000001 {
                return None;
            }
            if (hours - row.display_hours).abs() > 0.000001 {
                row.hours = hours;
                row.display_hours = hours;
                row.amount = archive::round2(hours * hourly_net);
            }
            Some(Ok(row))
        })
        .collect()
}

fn valid_invoice_hours(hours: f64) -> bool {
    hours.is_finite()
        && (0.0..=9999.0).contains(&hours)
        && ((hours * 60.0).round() - hours * 60.0).abs() < 0.000001
}

async fn get_invoice_summaries(
    State(state): State<AppState>,
    Path(month): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let first = parse_month(&month)?;
    tokio::task::spawn_blocking(move || {
        let config = state.config();
        let (rows, errors) = invoice_data(&month, first, &config, false)?;
        Ok(Json(invoice_response(month, rows, errors, &config)))
    })
    .await
    .map_err(join_error)?
}

// Bez `state.mutation` — generowanie trwa minuty, a nie dotyka archiwum;
// plik z podsumowaniami chroni SUMMARIES_LOCK.
async fn post_invoice_summaries(
    State(state): State<AppState>,
    Path(month): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let first = parse_month(&month)?;
    tokio::task::spawn_blocking(move || {
        let config = state.config();
        let (rows, errors) = invoice_data(&month, first, &config, true)?;
        Ok(Json(invoice_response(month, rows, errors, &config)))
    })
    .await
    .map_err(join_error)?
}

#[derive(Deserialize)]
struct InvoiceSummaryInput {
    project: String,
    summary: String,
}

#[derive(Deserialize)]
struct InvoiceSettledInput {
    project: String,
    hours: f64,
    summary: String,
}

#[derive(Default, Deserialize)]
struct InvoiceHistoryQuery {
    #[serde(default)]
    include_deleted: bool,
}

#[derive(Deserialize)]
struct InvoiceHistoryUpdateInput {
    month: String,
    project: String,
    hours: f64,
    summary: String,
    hourly_net: f64,
}

async fn get_invoice_history(
    Query(query): Query<InvoiceHistoryQuery>,
) -> Result<Json<Vec<InvoiceHistoryEntry>>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        if ensure_invoice_history_ids(&mut history) {
            save_invoice_history(&history)?;
        }
        Ok(Json(
            history
                .into_iter()
                .rev()
                .filter(|entry| query.include_deleted || entry.deleted_at.is_none())
                .collect(),
        ))
    })
    .await
    .map_err(join_error)?
}

#[derive(Deserialize)]
struct InvoiceHistoryPdfQuery {
    project: String,
    settled_at: String,
}

fn invoice_history_pdf_response(
    entry: InvoiceHistoryEntry,
    config: &config::Config,
) -> Result<Response, ApiError> {
    let path = invoice_attachment_path(entry.id)?;
    if !path.exists() {
        write_invoice_attachment(&entry, config)?;
    }
    let bytes = fs::read(path).map_err(|e| internal(e.to_string()))?;
    let project: String = entry
        .project
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    Response::builder()
        .header(header::CONTENT_TYPE, "application/pdf")
        .header(
            header::CONTENT_DISPOSITION,
            format!(
                "attachment; filename=\"zalacznik_fv_{}_{}_{}.pdf\"",
                entry.month, project, entry.id
            ),
        )
        .body(Body::from(bytes))
        .map_err(|e| internal(e.to_string()))
}

async fn get_invoice_history_pdf(
    State(state): State<AppState>,
    Path(id): Path<u64>,
) -> Result<Response, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        if ensure_invoice_history_ids(&mut history) {
            save_invoice_history(&history)?;
        }
        let entry = history
            .into_iter()
            .find(|entry| entry.id == id)
            .ok_or((StatusCode::NOT_FOUND, "Nie znaleziono załącznika FV".into()))?;
        invoice_history_pdf_response(entry, &state.config())
    })
    .await
    .map_err(join_error)?
}

async fn get_invoice_history_pdf_legacy(
    State(state): State<AppState>,
    Query(query): Query<InvoiceHistoryPdfQuery>,
) -> Result<Response, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        let migrated = ensure_invoice_history_ids(&mut history);
        let entry = history
            .iter()
            .find(|entry| entry.project == query.project && entry.settled_at == query.settled_at)
            .cloned()
            .ok_or((StatusCode::NOT_FOUND, "Nie znaleziono załącznika FV".into()))?;
        if migrated {
            save_invoice_history(&history)?;
        }
        invoice_history_pdf_response(entry, &state.config())
    })
    .await
    .map_err(join_error)?
}

async fn put_invoice_history(
    State(state): State<AppState>,
    Path(id): Path<u64>,
    Json(input): Json<InvoiceHistoryUpdateInput>,
) -> Result<Json<InvoiceHistoryEntry>, ApiError> {
    let (project, summary) = validate_invoice_history_fields(
        &input.month,
        &input.project,
        input.hours,
        &input.summary,
        input.hourly_net,
    )?;
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        ensure_invoice_history_ids(&mut history);
        let entry = history.iter_mut().find(|entry| entry.id == id).ok_or((
            StatusCode::NOT_FOUND,
            "Nie znaleziono wpisu historii FV".into(),
        ))?;
        if entry.summary != summary && !entry.previous_summaries.contains(&entry.summary) {
            entry.previous_summaries.push(entry.summary.clone());
        }
        entry.month = input.month;
        entry.project = project;
        entry.hours = input.hours;
        entry.summary = summary;
        entry.hourly_net = Some(input.hourly_net);
        entry.updated_at = Some(Utc::now().to_rfc3339());
        let updated = entry.clone();
        write_invoice_attachment(&updated, &state.config())?;
        save_invoice_history(&history)?;
        Ok(Json(updated))
    })
    .await
    .map_err(join_error)?
}

async fn delete_invoice_history(
    Path(id): Path<u64>,
) -> Result<Json<InvoiceHistoryEntry>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        ensure_invoice_history_ids(&mut history);
        let entry = history.iter_mut().find(|entry| entry.id == id).ok_or((
            StatusCode::NOT_FOUND,
            "Nie znaleziono wpisu historii FV".into(),
        ))?;
        if entry.deleted_at.is_none() {
            let now = Utc::now().to_rfc3339();
            entry.deleted_at = Some(now.clone());
            entry.updated_at = Some(now);
        }
        let deleted = entry.clone();
        save_invoice_history(&history)?;
        Ok(Json(deleted))
    })
    .await
    .map_err(join_error)?
}

async fn restore_invoice_history(
    Path(id): Path<u64>,
) -> Result<Json<InvoiceHistoryEntry>, ApiError> {
    tokio::task::spawn_blocking(move || {
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        ensure_invoice_history_ids(&mut history);
        let entry = history.iter_mut().find(|entry| entry.id == id).ok_or((
            StatusCode::NOT_FOUND,
            "Nie znaleziono wpisu historii FV".into(),
        ))?;
        if entry.deleted_at.take().is_some() {
            entry.updated_at = Some(Utc::now().to_rfc3339());
        }
        let restored = entry.clone();
        save_invoice_history(&history)?;
        Ok(Json(restored))
    })
    .await
    .map_err(join_error)?
}

async fn post_invoice_settled(
    State(state): State<AppState>,
    Path(month): Path<String>,
    Json(input): Json<InvoiceSettledInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let first = parse_month(&month)?;
    tokio::task::spawn_blocking(move || {
        let config = state.config();
        let (project, summary) = validate_invoice_history_fields(
            &month,
            &input.project,
            input.hours,
            &input.summary,
            config.billing.hourly_net,
        )?;
        let archived = archive::load_summary_cached().map_err(internal)?;
        if !invoice_rows(&month_day_data(&archived, first, &config), &config)
            .iter()
            .any(|row| row.project == project)
        {
            return Err(bad_request(
                "projekt — brak godzin B2B w tym miesiącu",
                &project,
            ));
        }
        let _guard = INVOICE_HISTORY_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let mut history = load_invoice_history()?;
        ensure_invoice_history_ids(&mut history);
        let existing = history.iter().position(|entry| {
            entry.month == month
                && entry.project == project
                && (entry.hours - input.hours).abs() < 0.000001
                && entry.summary == summary
        });
        let already_saved = existing.is_some_and(|index| history[index].deleted_at.is_none());
        let mut restored = false;
        let entry = if let Some(index) = existing {
            let entry = &mut history[index];
            if entry.hourly_net.is_none() {
                entry.hourly_net = Some(config.billing.hourly_net);
            }
            if entry.deleted_at.take().is_some() {
                restored = true;
                entry.updated_at = Some(Utc::now().to_rfc3339());
            }
            entry.clone()
        } else {
            let id = history
                .iter()
                .map(|entry| entry.id)
                .max()
                .unwrap_or_default()
                .saturating_add(1)
                .max(Utc::now().timestamp_millis().max(1) as u64);
            let entry = InvoiceHistoryEntry {
                id,
                month: month.clone(),
                project: project.clone(),
                hours: input.hours,
                summary: summary.clone(),
                settled_at: Utc::now().to_rfc3339(),
                hourly_net: Some(config.billing.hourly_net),
                updated_at: None,
                deleted_at: None,
                previous_summaries: Vec::new(),
            };
            history.push(entry.clone());
            entry
        };
        let attachment = invoice_attachment_path(entry.id)?;
        if !attachment.exists() {
            write_invoice_attachment(&entry, &config)?;
        }
        save_invoice_history(&history)?;
        Ok(Json(serde_json::json!({
            "id": entry.id,
            "project": project,
            "hours": input.hours,
            "summary": summary,
            "already_saved": already_saved,
            "restored": restored,
        })))
    })
    .await
    .map_err(join_error)?
}

/// Ręczna korekta opisu do załącznika. Zapis pod fingerprintem bieżącego zestawu
/// commitów, więc PDF i GET widzą korektę tak samo jak tekst z AI; nowe commity
/// w tym repo unieważnią ją, jak każdy opis.
async fn put_invoice_summary(
    State(state): State<AppState>,
    Path(month): Path<String>,
    Json(input): Json<InvoiceSummaryInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let first = parse_month(&month)?;
    let summary = input.summary.trim().to_string();
    if summary.is_empty() || summary.len() > 4000 {
        return Err(bad_request("opis (1–4000 znaków)", &input.project));
    }
    tokio::task::spawn_blocking(move || {
        let config = state.config();
        let Some((from, to)) = b2b_month_range(first, &config) else {
            return Err(bad_request("miesiąc — brak dni B2B", &month));
        };
        let author = config.git_author_for(from);
        let git = collect_git_range(from, to, author, "%Y-%m-%d %H:%M", &config)?;
        let project = git
            .iter()
            .find(|p| p.project == input.project)
            .ok_or_else(|| bad_request("projekt — brak commitów w tym miesiącu", &input.project))?;
        let fingerprint = git_fingerprint(std::slice::from_ref(project), author);
        store_git_summary(invoice_key(&month, &input.project), fingerprint, &summary);
        Ok(Json(
            serde_json::json!({"project": input.project, "summary": summary}),
        ))
    })
    .await
    .map_err(join_error)?
}

/// PDF zalacznika. Czyta wylacznie zapisane podsumowania — generowanie idzie przez POST,
/// zeby otwarcie PDF-u nie odpalalo (platnego) claude CLI.
#[derive(Deserialize, Default)]
struct InvoiceQuery {
    hours: Option<String>,
}

async fn get_invoice(
    State(state): State<AppState>,
    Path(month): Path<String>,
    Query(query): Query<InvoiceQuery>,
) -> Result<Response, ApiError> {
    let first = parse_month(&month)?;
    tokio::task::spawn_blocking(move || {
        let config = state.config();
        let (mut rows, _) = invoice_data(&month, first, &config, false)?;
        if let Some(hours) = query.hours {
            let selected: HashMap<String, f64> = serde_json::from_str(&hours)
                .map_err(|_| bad_request("godziny projektów", &hours))?;
            rows = select_invoice_rows(rows, &selected, config.billing.hourly_net)?;
        }
        if rows.is_empty() {
            return Err(bad_request("miesiąc — brak godzin B2B", &month));
        }
        let path = pdf::generate_invoice_attachment(&month, &rows, &config).map_err(internal)?;
        let bytes = fs::read(path).map_err(|e| internal(e.to_string()))?;
        Ok((
            [(header::CONTENT_TYPE, "application/pdf")],
            Body::from(bytes),
        )
            .into_response())
    })
    .await
    .map_err(join_error)?
}

#[derive(Deserialize)]
struct ShiftInput {
    from: String,
    to: String,
    shift: Option<String>,
}

async fn put_shift(
    State(state): State<AppState>,
    Json(input): Json<ShiftInput>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let from = parse_date(&input.from)?;
    let to = parse_date(&input.to)?;
    if to < from || (to - from).num_days() > 62 {
        return Err(bad_request("zakres dat", &format!("{from} — {to}")));
    }
    if let Some(shift) = &input.shift {
        schedule::shift_from_str(shift).ok_or_else(|| bad_request("zmianę", shift))?;
    }
    let mutation = state.mutation.clone();
    let _guard = mutation.lock().await;
    tokio::task::spawn_blocking(move || {
        let path = config::config_file_path()
            .ok_or_else(|| internal("Nie znaleziono katalogu konfiguracji".into()))?;
        let mut root: serde_json::Value = if path.exists() {
            serde_json::from_str(&fs::read_to_string(&path).map_err(|e| internal(e.to_string()))?)
                .map_err(|e| internal(format!("config.json: {e}")))?
        } else {
            serde_json::json!({})
        };
        let mut list = root
            .get("shift_overrides")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        // ponytail: overlapping entries are dropped whole (UI operates day/week-wise)
        list.retain(|entry| {
            let get = |k: &str| {
                entry
                    .get(k)
                    .and_then(|v| v.as_str())
                    .and_then(|v| NaiveDate::parse_from_str(v, "%Y-%m-%d").ok())
            };
            match (get("from"), get("to")) {
                (Some(f), Some(t)) => t < from || f > to,
                _ => false,
            }
        });
        if let Some(shift) = input.shift {
            list.push(serde_json::json!({
                "from": from.to_string(),
                "to": to.to_string(),
                "shift": shift,
            }));
        }
        root["shift_overrides"] = serde_json::Value::Array(list);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| internal(e.to_string()))?;
        }
        fs::write(&path, serde_json::to_string_pretty(&root).unwrap())
            .map_err(|e| internal(e.to_string()))?;
        *state.config.write().unwrap() = config::load_config();
        // Zmiana grafiku wpływa tylko na okna pracy w DAY_CACHE, nie na sparsowane JSONL.
        DAY_CACHE.lock().unwrap().clear();
        Ok(Json(serde_json::json!({"ok": true})))
    })
    .await
    .map_err(join_error)?
}

fn internal(message: String) -> ApiError {
    (StatusCode::INTERNAL_SERVER_ERROR, message)
}

fn lock_unavailable() -> ApiError {
    (
        StatusCode::SERVICE_UNAVAILABLE,
        "Archiwum jest używane przez inny proces".to_string(),
    )
}

fn join_error(error: tokio::task::JoinError) -> ApiError {
    internal(format!("Błąd zadania serwera: {error}"))
}

#[cfg(test)]
mod tests {
    use super::git_summary_error;

    #[test]
    fn settled_invoice_descriptions_are_project_scoped() {
        use super::*;
        let history = vec![InvoiceHistoryEntry {
            id: 1,
            month: "2026-09".into(),
            project: "farmaster2".into(),
            hours: 36.0,
            summary: "- Raporty: dodano porównania.".into(),
            settled_at: "2026-09-10T12:00:00Z".into(),
            hourly_net: Some(140.0),
            updated_at: None,
            deleted_at: None,
            previous_summaries: vec!["- Raporty: wcześniejsza wersja.".into()],
        }];
        assert!(summary_was_settled(
            &history,
            "farmaster2",
            "- Raporty: dodano porównania."
        ));
        assert!(!summary_was_settled(
            &history,
            "inny-projekt",
            "- Raporty: dodano porównania."
        ));
        assert!(summary_was_settled(
            &history,
            "farmaster2",
            "- Raporty: wcześniejsza wersja."
        ));
        let mut prompt = String::new();
        append_settled_summaries(&mut prompt, &history, "farmaster2");
        assert!(prompt.contains("Nie opisuj ponownie"));
        assert!(prompt.contains("Rozliczone 2026-09 (36:00 h)"));

        let mut deleted = history;
        deleted[0].deleted_at = Some("2026-09-11T12:00:00Z".into());
        assert!(!summary_was_settled(
            &deleted,
            "farmaster2",
            "- Raporty: dodano porównania."
        ));
    }

    #[test]
    fn report_and_invoice_share_daily_minutes_without_changing_amounts() {
        use super::*;
        let config: config::Config =
            serde_json::from_str(r#"{"billing":{"b2b_from":"2026-09-02"}}"#).unwrap();
        let days: Vec<_> = [
            (1, 1.68),
            (2, 3.43),
            (6, 4.0),
            (7, 5.18),
            (8, 5.83),
            (9, 0.9675),
        ]
        .into_iter()
        .map(|(day, hours)| {
            (
                NaiveDate::from_ymd_opt(2026, 9, day).unwrap(),
                hours,
                HashMap::from([(
                    "farmaster2".into(),
                    jsonl::ProjectHours {
                        weekday_hours: hours,
                        ..Default::default()
                    },
                )]),
            )
        })
        .collect();
        let mut report_hours = 0.0;
        let mut b2b_hours = 0.0;
        for (date, hours, projects) in &days {
            let rows = month_project_rows(
                projects,
                *hours,
                config.day_rate(*date),
                schedule::is_weekend(*date),
                config.is_b2b(*date),
                &config.projects.tracked_path,
            );
            let displayed: f64 = rows.iter().map(|p| p.display_hours).sum();
            assert_eq!(archive::format_hm(displayed), archive::format_hm(*hours));
            report_hours += displayed;
            if config.is_b2b(*date) {
                b2b_hours += displayed;
            }
        }
        assert_eq!(archive::format_hm(report_hours), "21:06");
        assert_eq!(archive::format_hm(b2b_hours), "19:25");
        let rows = invoice_rows(&days, &config);
        assert_eq!(rows.len(), 1);
        assert!((rows[0].hours - 19.4075).abs() < 1e-9);
        assert_eq!(rows[0].amount, 2717.05);
        assert_eq!(archive::format_hm(rows[0].display_hours), "19:25");
        let response = invoice_response("2026-09".into(), rows, vec![], &config);
        assert_eq!(
            archive::format_hm(response["display_hours"].as_f64().unwrap()),
            "19:25"
        );

        // Two half-minute projects must display one minute in total, not two.
        let projects = HashMap::from(["alpha", "beta"].map(|name| {
            (
                name.into(),
                jsonl::ProjectHours {
                    weekday_hours: 0.5 / 60.0,
                    ..Default::default()
                },
            )
        }));
        let rows = month_project_rows(
            &projects,
            1.0 / 60.0,
            140.0,
            false,
            true,
            &config.projects.tracked_path,
        );
        assert_eq!(rows[0].name, "alpha");
        assert_eq!(archive::format_hm(rows[0].display_hours), "0:01");
        assert_eq!(archive::format_hm(rows[1].display_hours), "0:00");
    }

    #[test]
    fn month_total_matches_displayed_days() {
        let hours = [100.6, 206.0, 240.0, 311.0, 350.0, 57.6].map(|m| m / 60.0);
        assert_eq!(
            hours.map(crate::archive::format_hm),
            ["1:41", "3:26", "4:00", "5:11", "5:50", "0:58"]
        );
        assert_eq!(super::format_month_total(hours.into_iter()), "21:06");
        assert_eq!(super::format_month_total(std::iter::empty()), "0:00");
    }

    #[test]
    fn reports_expired_claude_session() {
        assert!(
            git_summary_error("Failed to authenticate: OAuth session expired")
                .starts_with("Sesja Claude wygasła")
        );
    }

    #[test]
    fn invoice_selection_uses_declared_project_hours() {
        use super::*;
        let rows = vec![
            pdf::InvoiceRow {
                project: "alpha".into(),
                hours: 5.249,
                display_hours: 5.25,
                amount: 734.86,
                summary: Some("Opis alpha".into()),
            },
            pdf::InvoiceRow {
                project: "beta".into(),
                hours: 2.0,
                display_hours: 2.0,
                amount: 280.0,
                summary: Some("Opis beta".into()),
            },
        ];
        let full = select_invoice_rows(
            rows.clone(),
            &HashMap::from([("alpha".into(), 5.25), ("beta".into(), 2.0)]),
            140.0,
        )
        .unwrap();
        assert_eq!(full[0].hours, 5.249);
        assert_eq!(full[0].amount, 734.86);
        let expanded = select_invoice_rows(
            rows.clone(),
            &HashMap::from([("alpha".into(), 32.0), ("beta".into(), 0.0)]),
            140.0,
        )
        .unwrap();
        assert_eq!(expanded[0].display_hours, 32.0);
        assert_eq!(expanded[0].amount, 4480.0);
        let selected = HashMap::from([("alpha".into(), 1.5)]);
        let result = select_invoice_rows(rows, &selected, 140.0).unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].hours, 1.5);
        assert_eq!(result[0].display_hours, 1.5);
        assert_eq!(result[0].amount, 210.0);
        assert_eq!(result[0].summary.as_deref(), Some("Opis alpha"));
    }

    #[test]
    fn hash_refs_dir_detects_deep_refs_and_skips_t3() {
        use super::*;
        let root = std::env::temp_dir().join(format!(
            "after15-refs-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let deep = root.join("heads/a/b/c/d/e/f/g/h/i/j");
        let t3 = root.join("t3/checkpoints");
        fs::create_dir_all(&deep).unwrap();
        fs::create_dir_all(&t3).unwrap();
        let ref_file = deep.join("branch");
        fs::write(&ref_file, "1111111\n").unwrap();

        let fp = || {
            let mut h = DefaultHasher::new();
            hash_refs_dir(&root, None, true, &mut h);
            h.finish()
        };
        let before = fp();
        fs::write(t3.join("cp1"), "abc\n").unwrap();
        assert_eq!(before, fp(), "refs/t3/* must not affect fingerprint");

        fs::write(&ref_file, "2222222222\n").unwrap();
        assert_ne!(before, fp(), "deep ref (>8 levels) must invalidate fingerprint");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn build_month_git_data_skips_broken_repo_and_marks_incomplete() {
        use super::*;
        let broken = std::env::temp_dir().join(format!(
            "after15-not-a-repo-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&broken);
        fs::create_dir_all(&broken).unwrap();
        let first = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let last = NaiveDate::from_ymd_opt(2026, 12, 31).unwrap();
        let (data, all_ok) = build_month_git_data(&[(broken.clone(), 42)], first, last, None, "Programowanie");
        assert!(!all_ok);
        assert!(data.projects.is_empty());
        assert!(data.by_day.is_empty());
        let _ = fs::remove_dir_all(&broken);
    }

    #[test]
    fn load_git_summaries_cached_does_not_cache_invalid_json() {
        use super::*;
        let path = std::env::temp_dir().join(format!(
            "after15-summaries-test-{}.json",
            std::process::id()
        ));
        let cache = StdRwLock::new(None);
        fs::write(&path, "{broken json").unwrap();
        let first = load_git_summaries_cached_from(&path, &cache);
        assert!(first.is_empty());
        assert!(cache.read().unwrap().is_none(), "invalid JSON must not populate cache");

        fs::write(&path, r#"{"2026-12-05":[123,"Gotowe"]}"#).unwrap();
        let second = load_git_summaries_cached_from(&path, &cache);
        assert_eq!(second.get("2026-12-05"), Some(&(123, "Gotowe".to_string())));
        assert!(cache.read().unwrap().is_some());
        let _ = fs::remove_file(&path);
    }
}
