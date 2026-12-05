use chrono::{Local, NaiveDate, NaiveDateTime, TimeZone};
use chrono_tz::Europe::Warsaw;
use serde::Deserialize;
use std::any::Any;
use std::borrow::{Borrow, Cow};
use std::cell::Cell;
use std::collections::hash_map::DefaultHasher;
use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{Hash, Hasher};
use std::io::{BufRead, BufReader};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, LazyLock, Mutex};
use std::time::SystemTime;
use walkdir::WalkDir;

use crate::config::Config;
use crate::overtime::{calculate_session_overtime, calculate_session_regular};
use crate::report::normalize_project_name;
use crate::schedule::is_weekend;

#[derive(Debug, Clone)]
pub struct Session {
    #[allow(dead_code)]
    pub id: String,
    #[allow(dead_code)]
    pub project: String,
    pub project_counts: HashMap<String, usize>,
    pub start_time: NaiveDateTime,
    pub end_time: NaiveDateTime,
    pub duration_seconds: i64,
    pub has_claude: bool,
    pub has_codex: bool,
}

/// Cienki wrapper wymuszający faktyczne pożyczenie `Cow::Borrowed` wewnątrz `Option<...>`.
#[derive(Deserialize)]
#[serde(transparent)]
struct BorrowedStr<'a>(#[serde(borrow)] Cow<'a, str>);

impl std::ops::Deref for BorrowedStr<'_> {
    type Target = str;
    #[inline]
    fn deref(&self) -> &str {
        self.0.as_ref()
    }
}

impl BorrowedStr<'_> {
    #[inline]
    fn as_str(&self) -> &str {
        self.0.as_ref()
    }
}

#[derive(Deserialize)]
struct JsonlEntry<'a> {
    #[serde(borrow)]
    timestamp: Option<BorrowedStr<'a>>,
    #[serde(rename = "type", borrow)]
    entry_type: Option<BorrowedStr<'a>>,
    #[serde(rename = "sessionId", borrow)]
    _session_id: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    tool_input: Option<ToolInput<'a>>,
    #[serde(borrow)]
    cwd: Option<BorrowedStr<'a>>,
    // Lekki typ zamiast serde_json::Value: serde przeskakuje resztę payloadu
    // bez budowania drzewa. Przy 5 GB JSONL to różnica rzędu wielkości.
    #[serde(borrow)]
    payload: Option<CodexPayload<'a>>,
}

#[derive(Deserialize)]
struct CodexPayload<'a> {
    #[serde(borrow)]
    cwd: Option<BorrowedStr<'a>>,
}

#[derive(Deserialize)]
struct ToolInput<'a> {
    #[serde(rename = "filePath", borrow)]
    file_path: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    path: Option<BorrowedStr<'a>>,
    #[serde(borrow)]
    workdir: Option<BorrowedStr<'a>>,
}

/// Treść wiadomości — parsowana osobno, raz na plik (patrz `is_t3_metadata_prompt`),
/// bo `content` bywa wielomegabajtową tablicą bloków.
#[derive(Deserialize)]
struct JsonlMessageEntry {
    message: Option<JsonlMessage>,
}

#[derive(Deserialize)]
struct JsonlMessage {
    content: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct DailySummary {
    days: HashMap<String, DayData>,
}

#[derive(Deserialize)]
struct DayData {
    hours: f64,
    #[serde(default)]
    manual_override: bool,
    #[serde(default)]
    projects: Option<HashMap<String, ProjectHoursJson>>,
}

#[derive(Deserialize)]
struct ProjectHoursJson {
    #[serde(default)]
    weekday_hours: f64,
    #[serde(default)]
    weekend_hours: f64,
    #[serde(default)]
    regular_hours: f64,
}

#[derive(Clone, Default)]
pub struct ProjectHours {
    pub weekday_hours: f64,
    pub weekend_hours: f64,
    pub regular_hours: f64,
}

pub struct DailySummaryData {
    pub hours: HashMap<NaiveDate, f64>,
    pub projects: HashMap<NaiveDate, HashMap<String, ProjectHours>>,
}

/// Wybiera autorytatywną liczbę godzin dnia: przy manual_override bierze stored
/// `hours` (ręczna korekta z TUI), inaczej sumę przeliczoną z projektów.
fn resolve_day_hours(manual_override: bool, stored_hours: f64, recalculated_hours: f64) -> f64 {
    if manual_override {
        stored_hours
    } else {
        recalculated_hours
    }
}

pub fn daily_summary_data_from_file(
    summary: &crate::archive::DailySummaryFile,
    config: &Config,
    debug: bool,
) -> DailySummaryData {
    let mut result = DailySummaryData {
        hours: HashMap::new(),
        projects: HashMap::new(),
    };

    for (date_str, day_data) in &summary.days {
        if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            if let Some(projects) = &day_data.projects {
                let mut day_projects: HashMap<String, ProjectHours> = HashMap::new();
                let mut recalculated_hours = 0.0;
                let all_hours: f64 = projects
                    .values()
                    .map(|h| h.weekday_hours + h.weekend_hours)
                    .sum();
                for (proj_name, proj_hours) in projects {
                    if config.is_source_excluded(proj_name) {
                        continue;
                    }
                    let normalized =
                        normalize_project_name(proj_name, &config.projects.tracked_path);
                    if config.projects.excluded_projects.contains(&normalized) {
                        continue;
                    }
                    recalculated_hours += proj_hours.weekday_hours + proj_hours.weekend_hours;
                    let canonical = canonical_project_key(proj_name);
                    let entry = day_projects.entry(canonical).or_default();
                    entry.weekday_hours += proj_hours.weekday_hours;
                    entry.weekend_hours += proj_hours.weekend_hours;
                    entry.regular_hours += proj_hours.regular_hours;
                }
                let day_hours =
                    resolve_day_hours(day_data.manual_override, day_data.hours, recalculated_hours);
                let scale = if day_data.manual_override && all_hours > 0.0 {
                    day_hours / all_hours
                } else {
                    1.0
                };
                if scale != 1.0 {
                    for entry in day_projects.values_mut() {
                        entry.weekday_hours *= scale;
                        entry.weekend_hours *= scale;
                    }
                }
                if day_hours > 0.0 {
                    result.hours.insert(date, day_hours);
                }
                if !day_projects.is_empty() {
                    result.projects.insert(date, day_projects);
                }
            } else if day_data.hours > 0.0 {
                result.hours.insert(date, day_data.hours);
            }
        }
    }

    if debug {
        eprintln!(
            "[DEBUG] Loaded {} days from daily_summary ({} with projects)",
            result.hours.len(),
            result.projects.len()
        );
    }

    result
}

pub fn load_daily_summary_full(config: &Config, debug: bool) -> DailySummaryData {
    let mut result = DailySummaryData {
        hours: HashMap::new(),
        projects: HashMap::new(),
    };

    let summary_path = dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".local/share")))
        .map(|p| p.join("claude-overtime/daily_summary.json"));

    let Some(path) = summary_path else {
        if debug {
            eprintln!("[DEBUG] Cannot find data dir");
        }
        return result;
    };

    if !path.exists() {
        if debug {
            eprintln!("[DEBUG] daily_summary.json not found: {:?}", path);
        }
        return result;
    }

    let content = fs::read_to_string(&path).unwrap_or_else(|e| {
        eprintln!(
            "[BŁĄD] Nie można odczytać daily_summary.json ({}): {}",
            path.display(),
            e
        );
        std::process::exit(1);
    });

    if content.trim().is_empty() {
        if debug {
            eprintln!("[DEBUG] daily_summary.json is empty");
        }
        return result;
    }

    let summary: DailySummary = serde_json::from_str(&content).unwrap_or_else(|e| {
        eprintln!(
            "[BŁĄD] Nie można sparsować daily_summary.json ({}): {}",
            path.display(),
            e
        );
        std::process::exit(1);
    });

    for (date_str, day_data) in summary.days {
        if let Ok(date) = NaiveDate::parse_from_str(&date_str, "%Y-%m-%d") {
            if let Some(projects) = day_data.projects {
                let mut day_projects: HashMap<String, ProjectHours> = HashMap::new();
                let mut recalculated_hours = 0.0;
                // Suma wszystkich projektów dnia, przed filtrami — mianownik
                // skalowania musi być identyczny jak w summary_projects() w web.rs.
                let all_hours: f64 = projects
                    .values()
                    .map(|h| h.weekday_hours + h.weekend_hours)
                    .sum();
                for (proj_name, proj_hours) in projects {
                    if config.is_source_excluded(&proj_name) {
                        continue;
                    }
                    let normalized =
                        normalize_project_name(&proj_name, &config.projects.tracked_path);
                    if config.projects.excluded_projects.contains(&normalized) {
                        continue;
                    }
                    recalculated_hours += proj_hours.weekday_hours + proj_hours.weekend_hours;
                    let canonical = canonical_project_key(&proj_name);
                    let entry = day_projects.entry(canonical).or_default();
                    entry.weekday_hours += proj_hours.weekday_hours;
                    entry.weekend_hours += proj_hours.weekend_hours;
                    entry.regular_hours += proj_hours.regular_hours;
                }
                let day_hours =
                    resolve_day_hours(day_data.manual_override, day_data.hours, recalculated_hours);
                // Manual day total overrides the computed one — scale project hours
                // proportionally so per-project sums match the correction (same
                // scaling as summary_projects() in web.rs).
                let scale = if day_data.manual_override && all_hours > 0.0 {
                    day_hours / all_hours
                } else {
                    1.0
                };
                if scale != 1.0 {
                    for entry in day_projects.values_mut() {
                        entry.weekday_hours *= scale;
                        entry.weekend_hours *= scale;
                    }
                }
                if day_hours > 0.0 {
                    result.hours.insert(date, day_hours);
                }
                if !day_projects.is_empty() {
                    result.projects.insert(date, day_projects);
                }
            } else if day_data.hours > 0.0 {
                result.hours.insert(date, day_data.hours);
            }
        }
    }

    if debug {
        eprintln!(
            "[DEBUG] Loaded {} days from daily_summary ({} with projects)",
            result.hours.len(),
            result.projects.len()
        );
    }

    result
}

pub fn find_recent_jsonl_files(days: i64, debug: bool) -> Vec<PathBuf> {
    let cutoff = Local::now().date_naive() - chrono::Duration::days(days);
    find_jsonl_files(Some(cutoff), None, None, debug)
}

pub fn find_all_jsonl_files(debug: bool) -> Vec<PathBuf> {
    find_jsonl_files(None, None, None, debug)
}

/// Pliki, które mogą zawierać rekordy z `date`: zmodyfikowane najwcześniej dzień
/// wcześniej i utworzone najpóźniej 2 dni później — plik powstały po tej dacie
/// nie mógł zapisać jej rekordów. Bez tego filtru dzień sprzed miesiąca ciągnie
/// wszystkie sesje z ostatniego miesiąca (~1 GB) zamiast kilkudziesięciu MB.
fn files_touching_date(date: NaiveDate, config: Option<&Config>, debug: bool) -> Vec<PathBuf> {
    find_jsonl_files(
        Some(date - chrono::Duration::days(1)),
        Some(date + chrono::Duration::days(2)),
        config,
        debug,
    )
}

/// Granice filtra `files_touching_date`: (najwcześniejsza modyfikacja, granica utworzenia).
pub(crate) fn touching_date_bounds(date: NaiveDate) -> (SystemTime, SystemTime) {
    (
        local_midnight(date - chrono::Duration::days(1)),
        local_midnight(date + chrono::Duration::days(3)),
    )
}

/// Filtr dat na metadanych pliku. Brak czasu (nieobsługiwany przez FS) = brak filtra.
pub(crate) fn passes_date_filter(
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    min_modified: Option<SystemTime>,
    max_created: Option<SystemTime>,
) -> bool {
    if let (Some(cutoff), Some(modified)) = (min_modified, modified)
        && modified < cutoff
    {
        return false;
    }
    // created() nieobsługiwane na starszych FS → brak filtru (jak dotąd)
    if let (Some(limit), Some(created)) = (max_created, created)
        && created >= limit
    {
        return false;
    }
    true
}

/// Północ warszawska danego dnia jako `SystemTime` — spójna z `Europe/Warsaw`
/// w całym projekcie (także przy `TZ=UTC`).
pub(crate) fn local_midnight_for(date: NaiveDate) -> std::time::SystemTime {
    local_midnight(date)
}

fn local_midnight(date: NaiveDate) -> std::time::SystemTime {
    let seconds = date
        .and_hms_opt(0, 0, 0)
        .and_then(|dt| Warsaw.from_local_datetime(&dt).earliest())
        .map(|dt| dt.timestamp())
        .unwrap_or(0);
    let offset = std::time::Duration::from_secs(seconds.unsigned_abs());
    if seconds >= 0 {
        std::time::UNIX_EPOCH + offset
    } else {
        std::time::UNIX_EPOCH - offset
    }
}

const SEARCH_DIRS: [&str; 4] = [
    ".claude/projects",
    ".claude/transcripts",
    ".codex/sessions",
    ".codex/archived_sessions",
];

/// Wspólna pula wątków roboczych — zapobiega mnożeniu aren alokatora glibc
/// przy częstych skanach/parsowaniach i eliminuje koszt tworzenia wątków OS.
struct WorkerPool {
    shared: Arc<PoolShared>,
    size: usize,
}

thread_local! {
    static IN_WORKER: Cell<bool> = const { Cell::new(false) };
}

static WORKER_POOL: LazyLock<WorkerPool> = LazyLock::new(|| {
    let size = std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8))
        .unwrap_or(4);
    WorkerPool::new(size)
});

struct PoolShared {
    queue: Mutex<VecDeque<Box<dyn FnOnce() + Send + 'static>>>,
    wake: Condvar,
}

impl WorkerPool {
    fn new(size: usize) -> Self {
        let shared = Arc::new(PoolShared {
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
        });
        for _ in 0..size {
            let shared = Arc::clone(&shared);
            let _ = std::thread::Builder::new()
                .name("after15-worker".into())
                .spawn(move || {
                    IN_WORKER.with(|flag| flag.set(true));
                    loop {
                        let task = {
                            let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                            loop {
                                if let Some(task) = queue.pop_front() {
                                    break task;
                                }
                                queue = shared.wake.wait(queue).unwrap_or_else(|e| e.into_inner());
                            }
                        };
                        let _ = panic::catch_unwind(AssertUnwindSafe(task));
                    }
                });
        }
        WorkerPool { shared, size }
    }
}

pub(crate) fn pool_size() -> usize {
    WORKER_POOL.size
}

/// Uruchamia do `concurrency` kopii `work` równolegle na stałej puli wątków i czeka na zakończenie.
/// Wątek wywołujący również wykonuje `work()`, a po wyczerpaniu pracy anuluje zadania czekające
/// jeszcze w kolejce — dzięki temu aktywny request HTTP nigdy nie głoduje za wolnym dogrzewaniem w tle.
/// Przy wywołaniu zagnieżdżonym (już wewnątrz puli) wykonuje pracę synchronicznie bez zakleszczenia.
/// Panika w którymkolwiek zadaniu jest propagowana do wywołującego, a wątki puli pozostają sprawne.
pub(crate) fn run_parallel<F>(concurrency: usize, work: F)
where
    F: Fn() + Send + Sync + 'static,
{
    struct BatchState {
        started: usize,
        finished: usize,
        cancelled: bool,
        panic_payload: Option<Box<dyn Any + Send>>,
    }
    struct Batch {
        state: Mutex<BatchState>,
        done: Condvar,
    }
    struct FinishGuard<'a>(&'a Batch);
    impl Drop for FinishGuard<'_> {
        fn drop(&mut self) {
            let mut st = self.0.state.lock().unwrap_or_else(|e| e.into_inner());
            st.finished += 1;
            if st.cancelled && st.finished == st.started {
                self.0.done.notify_all();
            }
        }
    }

    let workers = concurrency.min(pool_size());
    if workers <= 1 || IN_WORKER.with(Cell::get) {
        work();
        return;
    }
    let shared = &WORKER_POOL.shared;
    let work = Arc::new(work);
    let batch = Arc::new(Batch {
        state: Mutex::new(BatchState {
            started: 0,
            finished: 0,
            cancelled: false,
            panic_payload: None,
        }),
        done: Condvar::new(),
    });
    {
        let mut queue = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
        for _ in 0..(workers - 1) {
            let work = Arc::clone(&work);
            let batch = Arc::clone(&batch);
            queue.push_back(Box::new(move || {
                {
                    let mut st = batch.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.cancelled {
                        return;
                    }
                    st.started += 1;
                }
                let _guard = FinishGuard(&batch);
                if let Err(payload) = panic::catch_unwind(AssertUnwindSafe(|| work())) {
                    let mut st = batch.state.lock().unwrap_or_else(|e| e.into_inner());
                    if st.panic_payload.is_none() {
                        st.panic_payload = Some(payload);
                    }
                }
            }));
        }
    }
    shared.wake.notify_all();
    let caller_res = panic::catch_unwind(AssertUnwindSafe(|| work()));
    let mut st = batch.state.lock().unwrap_or_else(|e| e.into_inner());
    st.cancelled = true;
    while st.finished < st.started {
        st = batch.done.wait(st).unwrap_or_else(|e| e.into_inner());
    }
    let worker_panic = st.panic_payload.take();
    drop(st);
    if let Err(payload) = caller_res {
        panic::resume_unwind(payload);
    }
    if let Some(payload) = worker_panic {
        panic::resume_unwind(payload);
    }
}

/// Czy pojedynczy plik `.jsonl` może dać choć jeden liczony rekord dla `config`.
/// Filtrowanie na poziomie pliku (zamiast odcinania katalogów) gwarantuje zachowanie
/// zagnieżdżonych katalogów śledzonych oraz `transcripts`, a jednocześnie omija parsowanie
/// tysięcy nieśledzonych plików (np. `FeedRss`, katalog domowy, scratch).
fn file_may_be_counted(path: &Path, config: Option<&Config>, prog_dirs: &HashSet<OsString>) -> bool {
    let Some(config) = config else {
        return true;
    };
    let path_str = path.to_string_lossy();
    if path_str.contains("/.codex/") || path_str.contains("transcripts") {
        return true;
    }
    let project = extract_project_name_with_dirs(path, prog_dirs);
    if project.contains(WORKTREE_DIR_PREFIX) {
        return true;
    }
    is_counted_source(config, &project)
}

/// Przechodzi drzewa sesji i woła `visit` dla każdego liczonego pliku JSONL.
fn walk_jsonl_files(config: Option<&Config>, mut visit: impl FnMut(walkdir::DirEntry)) {
    let Some(home) = dirs::home_dir() else {
        return;
    };
    let prog_dirs = programowanie_dirs_snapshot();

    for search_dir in SEARCH_DIRS.iter().map(|dir| home.join(dir)) {
        if !search_dir.exists() {
            continue;
        }

        for entry in WalkDir::new(&search_dir)
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| !e.file_type().is_dir() || e.file_name() != "subagents")
            .filter_map(|e| e.ok())
        {
            // file_type() pochodzi z readdir — bez dodatkowego stat na wpis
            if !entry.file_type().is_file()
                || !is_counted_jsonl(entry.path())
                || !file_may_be_counted(entry.path(), config, &prog_dirs)
            {
                continue;
            }

            visit(entry);
        }
    }
}

fn is_counted_jsonl(path: &Path) -> bool {
    path.extension().is_some_and(|e| e == "jsonl")
        && !path.to_string_lossy().contains("/subagents/")
}

/// Równoległy `walk_jsonl_files` z metadanymi (lstat, jak `DirEntry::metadata`
/// z walkdir). Zwraca te same pliki w tej samej kolejności: każdy wpis dostaje
/// klucz z pozycji w readdir kolejnych katalogów, a sortowanie po kluczu
/// odtwarza preorder WalkDir. Pliki bez metadanych pomija.
pub(crate) fn scan_jsonl_files_for_with_dirs(
    config: Option<&Config>,
    prog_dirs: Arc<HashSet<OsString>>,
) -> Vec<(PathBuf, fs::Metadata)> {
    struct Queue {
        dirs: Vec<(PathBuf, Vec<u32>)>,
        active: usize,
    }
    struct ActiveGuard<'a>(&'a (Mutex<Queue>, Condvar));
    impl Drop for ActiveGuard<'_> {
        fn drop(&mut self) {
            let mut q = self.0.0.lock().unwrap_or_else(|e| e.into_inner());
            q.active -= 1;
            drop(q);
            self.0.1.notify_all();
        }
    }

    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let initial_dirs: Vec<(PathBuf, Vec<u32>)> = (0u32..)
        .zip(SEARCH_DIRS)
        .filter_map(|(i, dir)| {
            let p = home.join(dir);
            p.exists().then_some((p, vec![i]))
        })
        .collect();
    if initial_dirs.is_empty() {
        return Vec::new();
    }
    let queue = Arc::new((
        Mutex::new(Queue {
            dirs: initial_dirs,
            active: 0,
        }),
        Condvar::new(),
    ));
    type FoundEntry = (Vec<u32>, PathBuf, fs::Metadata);
    let found: Arc<Mutex<Vec<FoundEntry>>> = Arc::new(Mutex::new(Vec::new()));
    let config_owned: Option<Arc<Config>> = config.cloned().map(Arc::new);
    let workers = pool_size();

    {
        let queue = Arc::clone(&queue);
        let found = Arc::clone(&found);
        let config_owned = config_owned.clone();
        let prog_dirs = Arc::clone(&prog_dirs);
        run_parallel(workers, move || {
            loop {
                let (dir, key) = {
                    let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    loop {
                        if let Some(task) = q.dirs.pop() {
                            q.active += 1;
                            break task;
                        }
                        if q.active == 0 {
                            queue.1.notify_all();
                            return;
                        }
                        q = queue.1.wait(q).unwrap_or_else(|e| e.into_inner());
                    }
                };
                let _active_guard = ActiveGuard(&queue);

                let mut subdirs = Vec::new();
                let mut files = Vec::new();
                if let Ok(entries) = fs::read_dir(&dir) {
                    for (i, entry) in (0u32..).zip(entries) {
                        let Ok(entry) = entry else { continue };
                        let Ok(file_type) = entry.file_type() else {
                            continue;
                        };
                        let mut entry_key = key.clone();
                        entry_key.push(i);
                        if file_type.is_dir() {
                            if entry.file_name() != "subagents" {
                                subdirs.push((entry.path(), entry_key));
                            }
                        } else if file_type.is_file() {
                            let path = entry.path();
                            if is_counted_jsonl(&path)
                                && file_may_be_counted(&path, config_owned.as_deref(), &prog_dirs)
                                && let Ok(metadata) = entry.metadata()
                            {
                                files.push((entry_key, path, metadata));
                            }
                        }
                    }
                }

                if !files.is_empty() {
                    found.lock().unwrap_or_else(|e| e.into_inner()).extend(files);
                }
                if !subdirs.is_empty() {
                    let mut q = queue.0.lock().unwrap_or_else(|e| e.into_inner());
                    q.dirs.extend(subdirs);
                }
            }
        });
    }

    let mut found = match Arc::try_unwrap(found) {
        Ok(mutex) => mutex.into_inner().unwrap_or_else(|e| e.into_inner()),
        Err(arc) => std::mem::take(&mut *arc.lock().unwrap_or_else(|e| e.into_inner())),
    };
    found.sort_unstable_by(|a, b| a.0.cmp(&b.0));
    found
        .into_iter()
        .map(|(_, path, metadata)| (path, metadata))
        .collect()
}

fn find_jsonl_files(
    min_date: Option<NaiveDate>,
    max_birth: Option<NaiveDate>,
    config: Option<&Config>,
    debug: bool,
) -> Vec<PathBuf> {
    let mut files = Vec::new();

    let min_modified = min_date.map(local_midnight);
    let max_created = max_birth.map(|date| local_midnight(date + chrono::Duration::days(1)));

    walk_jsonl_files(config, |entry| {
        if min_modified.is_some() || max_created.is_some() {
            let Ok(metadata) = entry.metadata() else {
                return;
            };
            if !passes_date_filter(
                metadata.modified().ok(),
                metadata.created().ok(),
                min_modified,
                max_created,
            ) {
                return;
            }
        }

        if debug {
            eprintln!("[DEBUG] Found JSONL: {:?}", entry.path());
        }
        files.push(entry.into_path());
    });

    files
}

pub struct TodayData {
    pub hours: HashMap<NaiveDate, f64>,
    pub projects: HashMap<NaiveDate, HashMap<String, ProjectHours>>,
}

pub fn load_recent_overtime(days: i64, config: &Config, debug: bool) -> TodayData {
    let cutoff = Local::now().date_naive() - chrono::Duration::days(days);
    load_overtime_from_files(
        find_jsonl_files(Some(cutoff), None, Some(config), debug),
        None,
        config,
        debug,
    )
}

pub fn load_today_overtime(config: &Config, debug: bool) -> TodayData {
    let today = Local::now().date_naive();
    let files = find_jsonl_files(Some(today), None, Some(config), debug);
    load_overtime_from_files(files, Some(today), config, debug)
}

pub fn load_all_overtime(config: &Config, debug: bool) -> TodayData {
    load_overtime_from_files(
        find_jsonl_files(None, None, Some(config), debug),
        None,
        config,
        debug,
    )
}

pub fn load_sessions_for_date(date: NaiveDate, config: &Config, debug: bool) -> Vec<Session> {
    let files = files_touching_date(date, Some(config), debug);

    let mut all_records = collect_timestamps_parallel(&files);
    all_records.retain(|r| is_counted_source(config, &r.project));
    crate::presence::retain_present(&mut all_records, config);
    sessions_touching_date(date, all_records)
}

/// Rekord z projektu, który wchodzi do nadgodzin (śledzona ścieżka, nie wykluczony).
pub(crate) fn is_counted_source(config: &Config, project: &str) -> bool {
    config.is_tracked_source(project) && !config.is_source_excluded(project)
}

/// Sesje dotykające `date` z już odfiltrowanych rekordów plików `files_touching_date(date)`.
pub(crate) fn sessions_touching_date<R: Borrow<TimestampRecord>>(
    date: NaiveDate,
    mut records: Vec<R>,
) -> Vec<Session> {
    use chrono_tz::Europe::Warsaw;

    if records.is_empty() {
        return Vec::new();
    }

    records.sort_unstable_by_key(|r| r.borrow().timestamp);

    let sessions = build_sessions_from_records(&records, false);

    sessions
        .into_iter()
        .filter(|s| {
            let start_local = s.start_time.and_utc().with_timezone(&Warsaw).naive_local();
            let end_local = s.end_time.and_utc().with_timezone(&Warsaw).naive_local();
            let start_date = start_local.date();
            let end_date = end_local.date();
            date >= start_date && date <= end_date
        })
        .collect()
}

const SESSION_GAP_SECONDS: i64 = 30 * 60;
const MIN_SESSION_SECONDS: i64 = 5 * 60;

#[derive(Debug, Clone)]
pub(crate) struct TimestampRecord {
    pub(crate) timestamp: NaiveDateTime,
    // Arc: rekordy jednego pliku dzielą nazwę projektu, a cache panelu web
    // trzyma je w pamięci między żądaniami.
    pub(crate) project: Arc<str>,
    pub(crate) is_codex: bool,
    /// Liczba rekordów złączonych dla tej samej sekundy i projektu (zwykle 1, w cache zredukowana).
    pub(crate) count: u32,
}

fn load_overtime_from_files(
    files: Vec<PathBuf>,
    date_filter: Option<NaiveDate>,
    config: &Config,
    debug: bool,
) -> TodayData {
    if debug {
        eprintln!(
            "[DEBUG] Processing {} JSONL files with GLOBAL gap detection",
            files.len()
        );
    }

    let mut all_records = collect_timestamps_parallel(&files);
    if all_records.is_empty() {
        return TodayData {
            hours: HashMap::new(),
            projects: HashMap::new(),
        };
    }

    all_records.retain(|r| is_counted_source(config, &r.project));
    crate::presence::retain_present(&mut all_records, config);
    overtime_from_records(all_records, date_filter, config, debug)
}

/// Wspólny pipeline od odfiltrowanych rekordów (`is_counted_source` + `presence`)
/// do `TodayData` — używany przez ścieżkę bezpośrednią oraz `jsonl_cache`.
pub(crate) fn overtime_from_records<R: Borrow<TimestampRecord>>(
    mut all_records: Vec<R>,
    date_filter: Option<NaiveDate>,
    config: &Config,
    debug: bool,
) -> TodayData {
    let mut result = TodayData {
        hours: HashMap::new(),
        projects: HashMap::new(),
    };

    if all_records.is_empty() {
        return result;
    }

    all_records.sort_unstable_by_key(|r| r.borrow().timestamp);

    if debug {
        let total_records: usize = all_records.iter().map(|r| r.borrow().count as usize).sum();
        eprintln!(
            "[DEBUG] Collected {} total records from all files (after source filtering)",
            total_records
        );
    }

    let sessions = build_sessions_from_records(&all_records, debug);

    if debug {
        eprintln!(
            "[DEBUG] Created {} sessions from global gap detection",
            sessions.len()
        );
    }

    let exclusions = crate::archive::session_exclusions();
    for session in &sessions {
        // Keep source days present even when all their sessions were excluded.
        let mut date = session
            .start_time
            .and_utc()
            .with_timezone(&chrono_tz::Europe::Warsaw)
            .date_naive();
        let end_date = session
            .end_time
            .and_utc()
            .with_timezone(&chrono_tz::Europe::Warsaw)
            .date_naive();
        while date <= end_date {
            if date_filter.is_none_or(|filter| filter == date)
                && exclusions
                    .iter()
                    .any(|(excluded_date, _)| *excluded_date == date)
            {
                result.hours.entry(date).or_insert(0.0);
                result.projects.entry(date).or_default();
            }
            date += chrono::Duration::days(1);
        }
    }
    for session in sessions
        .iter()
        .flat_map(|session| crate::overtime::exclude_session_ranges(session, &exclusions))
    {
        let filter = date_filter.unwrap_or(session.start_time.date());
        let overtime = calculate_session_overtime(&session, filter, config, debug);
        let regular = calculate_session_regular(&session, config);

        let real_projects: HashMap<String, usize> = session
            .project_counts
            .iter()
            .filter(|(name, _)| *name != "transcripts")
            .map(|(k, v)| (k.clone(), *v))
            .collect();

        let total_records: usize = real_projects.values().sum();

        for (date, hours) in overtime {
            let dominated = date_filter.map(|f| date != f).unwrap_or(false);
            if dominated || hours <= 0.0 {
                continue;
            }

            *result.hours.entry(date).or_insert(0.0) += hours;

            let day_projects = result.projects.entry(date).or_default();

            if total_records == 0 {
                let proj_entry = day_projects.entry("unknown".to_string()).or_default();
                if is_weekend(date) {
                    proj_entry.weekend_hours += hours;
                } else {
                    proj_entry.weekday_hours += hours;
                }
            } else {
                for (proj_name, &count) in &real_projects {
                    let fraction = count as f64 / total_records as f64;
                    let proj_hours = hours * fraction;

                    let proj_entry = day_projects.entry(proj_name.clone()).or_default();

                    if is_weekend(date) {
                        proj_entry.weekend_hours += proj_hours;
                    } else {
                        proj_entry.weekday_hours += proj_hours;
                    }
                }
            }
        }

        for (date, reg_hours) in regular {
            let dominated = date_filter.map(|f| date != f).unwrap_or(false);
            if dominated || reg_hours <= 0.0 {
                continue;
            }

            let day_projects = result.projects.entry(date).or_default();

            if total_records == 0 {
                let proj_entry = day_projects.entry("unknown".to_string()).or_default();
                proj_entry.regular_hours += reg_hours;
            } else {
                for (proj_name, &count) in &real_projects {
                    let fraction = count as f64 / total_records as f64;
                    let proj_hours = reg_hours * fraction;
                    let proj_entry = day_projects.entry(proj_name.clone()).or_default();
                    proj_entry.regular_hours += proj_hours;
                }
            }
        }
    }

    result
}

/// Parsuje pliki równolegle; wynik w kolejności `files`. Wątki z puli biorą kolejne
/// pliki z kolejki, więc jeden wielki plik nie blokuje reszty porcji.
fn collect_timestamps_parallel(files: &[PathBuf]) -> Vec<TimestampRecord> {
    use std::sync::atomic::{AtomicUsize, Ordering};

    if files.is_empty() {
        return Vec::new();
    }
    let files_arc: Arc<Vec<PathBuf>> = Arc::new(files.to_vec());
    let threads = pool_size().min(files.len());
    let next = Arc::new(AtomicUsize::new(0));
    type ParsedChunk = (usize, Vec<TimestampRecord>);
    let results: Arc<Mutex<Vec<ParsedChunk>>> =
        Arc::new(Mutex::new(Vec::with_capacity(files.len())));

    {
        let files_arc = Arc::clone(&files_arc);
        let next = Arc::clone(&next);
        let results = Arc::clone(&results);
        let prog_dirs = programowanie_dirs_snapshot();
        run_parallel(threads, move || {
            let mut local = Vec::new();
            let mut line_buf = Vec::with_capacity(64 * 1024);
            loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = files_arc.get(index) else {
                    break;
                };
                local.push((
                    index,
                    collect_timestamps_from_file_with_buf(path, &mut line_buf, &prog_dirs),
                ));
            }
            if !local.is_empty() {
                results.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
            }
        });
    }

    let mut parsed = match Arc::try_unwrap(results) {
        Ok(m) => m.into_inner().unwrap_or_else(|e| e.into_inner()),
        Err(arc) => std::mem::take(&mut *arc.lock().unwrap_or_else(|e| e.into_inner())),
    };
    parsed.sort_unstable_by_key(|(index, _)| *index);
    parsed.into_iter().flat_map(|(_, records)| records).collect()
}

pub(crate) fn collect_timestamps_from_file_with_dirs(
    path: &Path,
    prog_dirs: &Arc<HashSet<OsString>>,
) -> Vec<TimestampRecord> {
    let mut line_buf = Vec::with_capacity(64 * 1024);
    collect_timestamps_from_file_with_buf(path, &mut line_buf, prog_dirs)
}

fn collect_timestamps_from_file_with_buf(
    path: &Path,
    line: &mut Vec<u8>,
    prog_dirs: &Arc<HashSet<OsString>>,
) -> Vec<TimestampRecord> {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return Vec::new(),
    };
    let mut parser = FileParser::new_with_dirs(path, Arc::clone(prog_dirs));
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let mut records: Vec<TimestampRecord> = Vec::new();

    loop {
        line.clear();
        match reader.read_until(b'\n', line) {
            Ok(0) => break,
            Ok(_) => {}
            Err(_) => break,
        }
        if line.last() == Some(&b'\n') {
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        if let Ok(text) = std::str::from_utf8(line)
            && let Some(rec) = parser.parse_line(text)
        {
            if let Some(last) = records.last_mut()
                && last.timestamp == rec.timestamp
                && last.is_codex == rec.is_codex
                && Arc::ptr_eq(&last.project, &rec.project)
            {
                last.count = last.count.saturating_add(rec.count);
            } else {
                records.push(rec);
            }
        }
        if parser.is_t3_metadata_session {
            return Vec::new();
        }
    }

    records
}

/// Stan parsowania jednego pliku JSONL między liniami. Pliki sesji są tylko
/// dopisywane, więc cache panelu web może doczytać nowe linie od zapamiętanego
/// stanu zamiast parsować cały plik od nowa.
#[derive(Clone)]
pub(crate) struct FileParser {
    pub(crate) default_project: Arc<str>,
    pub(crate) is_transcript: bool,
    pub(crate) is_codex: bool,
    pub(crate) is_named_worktree: bool,
    /// Projekt z ostatniego `cwd` (Codex i nazwane worktree t3).
    pub(crate) cwd_project: Option<Arc<str>>,
    /// Ostatni widziany string `cwd` — związany ze spójną migawką `prog_dirs`.
    last_cwd: Option<String>,
    /// Migawka katalogów w `~/Programowanie` wspólna z `projects_key`.
    prog_dirs: Arc<HashSet<OsString>>,
    pub(crate) first_user_seen: bool,
    /// Pierwszy prompt to generator tytułu/gałęzi t3 — cały plik się nie liczy.
    pub(crate) is_t3_metadata_session: bool,
}

impl FileParser {
    #[cfg(test)]
    pub(crate) fn new(path: &Path) -> Self {
        Self::new_with_dirs(path, programowanie_dirs_snapshot())
    }

    pub(crate) fn new_with_dirs(path: &Path, prog_dirs: Arc<HashSet<OsString>>) -> Self {
        let default_project: Arc<str> = extract_project_name_with_dirs(path, &prog_dirs).into();
        let is_named_worktree = default_project.contains(WORKTREE_DIR_PREFIX);
        FileParser {
            is_transcript: &*default_project == "transcripts",
            is_codex: path.to_string_lossy().contains("/.codex/"),
            is_named_worktree,
            default_project,
            cwd_project: None,
            last_cwd: None,
            prog_dirs,
            first_user_seen: false,
            is_t3_metadata_session: false,
        }
    }

    pub(crate) fn from_persisted(
        default_project: Arc<str>,
        is_transcript: bool,
        is_codex: bool,
        cwd_project: Option<Arc<str>>,
        first_user_seen: bool,
        is_t3_metadata_session: bool,
        prog_dirs: Arc<HashSet<OsString>>,
    ) -> Self {
        let is_named_worktree = default_project.contains(WORKTREE_DIR_PREFIX);
        FileParser {
            default_project,
            is_transcript,
            is_codex,
            is_named_worktree,
            cwd_project,
            last_cwd: None,
            prog_dirs,
            first_user_seen,
            is_t3_metadata_session,
        }
    }

    fn update_cwd(&mut self, cwd: &str) {
        if self.last_cwd.as_deref() == Some(cwd) {
            return;
        }
        self.last_cwd = Some(cwd.to_owned());
        let next = extract_project_from_path_with_dirs(cwd, &self.prog_dirs);
        match (&self.cwd_project, next) {
            (Some(existing), Some(ref name)) if existing.as_ref() == name.as_str() => {}
            (_, new_opt) => self.cwd_project = new_opt.map(Arc::from),
        }
    }

    pub(crate) fn parse_line(&mut self, line: &str) -> Option<TimestampRecord> {
        if self.is_t3_metadata_session {
            return None;
        }
        let entry = serde_json::from_str::<JsonlEntry>(line).ok()?;
        let cwd = if self.is_codex {
            entry
                .payload
                .as_ref()
                .and_then(|payload| payload.cwd.as_ref().map(BorrowedStr::as_str))
        } else if self.is_named_worktree {
            entry.cwd.as_ref().map(BorrowedStr::as_str)
        } else {
            None
        };
        if let Some(cwd) = cwd {
            self.update_cwd(cwd);
        }
        let entry_type = entry.entry_type.as_ref().map_or("", BorrowedStr::as_str);
        if !self.is_codex && entry_type == "user" && !self.first_user_seen {
            self.first_user_seen = true;
            self.is_t3_metadata_session = is_t3_metadata_prompt(line);
        }
        if is_ignored_entry_type(entry_type) {
            return None;
        }

        let timestamp = parse_timestamp(entry.timestamp.as_ref()?.as_str())?;
        let project = if self.is_codex {
            self.cwd_project.clone()?
        } else if self.is_named_worktree {
            self.cwd_project
                .clone()
                .unwrap_or_else(|| self.default_project.clone())
        } else if self.is_transcript {
            extract_project_from_tool_input(&entry, &self.prog_dirs)
                .map(Arc::from)
                .unwrap_or_else(|| self.default_project.clone())
        } else {
            self.default_project.clone()
        };

        Some(TimestampRecord {
            timestamp,
            project,
            is_codex: self.is_codex,
            count: 1,
        })
    }
}

#[inline]
fn is_ignored_entry_type(entry_type: &str) -> bool {
    matches!(
        entry_type,
        "system"
            | "file-history-snapshot"
            | "queue-operation"
            | "custom-title"
            | "agent-name"
            | "last-prompt"
            | "pr-link"
    )
}

fn is_t3_metadata_prompt(line: &str) -> bool {
    matches!(
        serde_json::from_str::<JsonlMessageEntry>(line)
            .ok()
            .and_then(|entry| entry.message)
            .and_then(|message| message.content)
            .as_ref()
            .and_then(|content| content.as_str())
            .and_then(|content| content.lines().next()),
        Some("You write concise thread titles for coding conversations.")
            | Some("You generate concise git branch names.")
    )
}

pub(crate) const PROGRAMOWANIE_DIR: &str = "Programowanie";
const WORKTREE_PATH_MARKER: &str = "/.t3/worktrees/";
const WORKTREE_DIR_PREFIX: &str = "--t3-worktrees-";
const WORKTREE_DIR_SUFFIX: &str = "-t3code-";

/// Canonical raw key for a project source so hours from variant names merge:
/// - Claude Code worktree dirs (`…-<projekt>--claude-worktrees-<id>`) → main project
/// - legacy `-home-jarx-` prefix → `-home-jarek-`
fn canonical_project_key(name: &str) -> String {
    let name = name
        .split_once("--claude-worktrees-")
        .map(|(project, _)| project)
        .unwrap_or(name);
    name.replace("-home-jarx-", "-home-jarek-")
}

fn extract_worktree_project_name(encoded: &str) -> Option<&str> {
    let after = encoded.split_once(WORKTREE_DIR_PREFIX)?.1;
    after
        .split_once(WORKTREE_DIR_SUFFIX)
        .map(|(name, _)| name)
        .filter(|s| !s.is_empty())
}

fn extract_worktree_project_from_filepath(file_path: &str) -> Option<&str> {
    let after = file_path.split_once(WORKTREE_PATH_MARKER)?.1;
    after.split('/').next().filter(|s| !s.is_empty())
}

/// Zwraca migawkę podkatalogów `~/Programowanie` oraz ich odcisk (`projects_key`) z jednego `read_dir`.
/// Dzięki temu `projects_key` i przypisanie projektów w parserze zawsze korzystają z tej samej migawki.
pub(crate) fn programowanie_snapshot_and_key(
    cache_path: Option<&Path>,
) -> (Arc<HashSet<OsString>>, u64) {
    let home = dirs::home_dir();
    let mut entries: Vec<(OsString, bool)> = home
        .as_ref()
        .and_then(|home| fs::read_dir(home.join(PROGRAMOWANIE_DIR)).ok())
        .map(|rd| {
            rd.flatten()
                .map(|entry| (entry.file_name(), entry.path().is_dir()))
                .collect()
        })
        .unwrap_or_default();
    entries.sort();
    let mut hasher = DefaultHasher::new();
    home.hash(&mut hasher);
    cache_path.hash(&mut hasher);
    entries.hash(&mut hasher);
    let key = hasher.finish();
    let dirs: HashSet<OsString> = entries
        .into_iter()
        .filter_map(|(name, is_dir)| is_dir.then_some(name))
        .collect();
    (Arc::new(dirs), key)
}

pub(crate) fn programowanie_dirs_snapshot() -> Arc<HashSet<OsString>> {
    programowanie_snapshot_and_key(None).0
}

fn worktree_project_in_dirs(project: &str, dirs: &HashSet<OsString>) -> bool {
    if dirs.contains(std::ffi::OsStr::new(project)) {
        return true;
    }
    if project.contains('-') {
        let with_underscore = project.replace('-', "_");
        return dirs.contains(std::ffi::OsStr::new(&with_underscore));
    }
    false
}

fn extract_project_from_tool_input(
    entry: &JsonlEntry<'_>,
    prog_dirs: &HashSet<OsString>,
) -> Option<String> {
    let tool_input = entry.tool_input.as_ref()?;

    let file_path = tool_input
        .file_path
        .as_ref()
        .or(tool_input.path.as_ref())
        .or(tool_input.workdir.as_ref())?
        .as_str();

    extract_project_from_path_with_dirs(file_path, prog_dirs)
}

#[cfg(test)]
fn extract_project_from_path(file_path: &str) -> Option<String> {
    extract_project_from_path_with_dirs(file_path, &programowanie_dirs_snapshot())
}

fn extract_project_from_path_with_dirs(
    file_path: &str,
    prog_dirs: &HashSet<OsString>,
) -> Option<String> {
    let project_name = if let Some((_, after)) = file_path.split_once("/Programowanie/") {
        after.split('/').next().filter(|s| !s.is_empty())?
    } else if let Some(name) = extract_worktree_project_from_filepath(file_path) {
        if !worktree_project_in_dirs(name, prog_dirs) {
            return None;
        }
        name
    } else {
        return None;
    };

    let normalized = project_name.replace('_', "-");
    Some(format!("-home-jarek-Programowanie-{}", normalized))
}

fn build_sessions_from_records<R: Borrow<TimestampRecord>>(
    records: &[R],
    debug: bool,
) -> Vec<Session> {
    let mut sessions = Vec::new();

    if records.is_empty() {
        return sessions;
    }

    let first = records[0].borrow();
    let mut session_start = first.timestamp;
    let mut session_end = first.timestamp;
    // Klucze pożyczone z rekordów: String powstaje raz na sesję, nie na rekord.
    let mut session_projects: HashMap<&str, usize> = HashMap::new();
    session_projects.insert(&*first.project, first.count as usize);
    let mut session_has_claude = !first.is_codex;
    let mut session_has_codex = first.is_codex;
    let mut session_count = 0;

    for record in &records[1..] {
        let record = record.borrow();
        let gap = (record.timestamp - session_end).num_seconds();

        if gap > SESSION_GAP_SECONDS {
            let duration = (session_end - session_start).num_seconds();
            if duration >= MIN_SESSION_SECONDS {
                let dominant_project = session_projects
                    .iter()
                    .max_by_key(|(_, count)| *count)
                    .map(|(proj, _)| proj.to_string())
                    .unwrap_or_else(|| "unknown".to_string());

                sessions.push(Session {
                    id: format!("global-{}", session_count),
                    project: dominant_project,
                    project_counts: owned_counts(&session_projects),
                    start_time: session_start,
                    end_time: session_end,
                    duration_seconds: duration,
                    has_claude: session_has_claude,
                    has_codex: session_has_codex,
                });
                session_count += 1;
            }
            session_start = record.timestamp;
            session_projects.clear();
            session_has_claude = false;
            session_has_codex = false;
        }
        session_end = record.timestamp;
        session_has_claude |= !record.is_codex;
        session_has_codex |= record.is_codex;
        *session_projects.entry(&*record.project).or_insert(0) += record.count as usize;
    }

    let duration = (session_end - session_start).num_seconds();
    if duration >= MIN_SESSION_SECONDS {
        let dominant_project = session_projects
            .iter()
            .max_by_key(|(_, count)| *count)
            .map(|(proj, _)| proj.to_string())
            .unwrap_or_else(|| "unknown".to_string());

        sessions.push(Session {
            id: format!("global-{}", session_count),
            project: dominant_project,
            project_counts: owned_counts(&session_projects),
            start_time: session_start,
            end_time: session_end,
            duration_seconds: duration,
            has_claude: session_has_claude,
            has_codex: session_has_codex,
        });
    }

    if debug && !sessions.is_empty() {
        let total_duration: i64 = sessions.iter().map(|s| s.duration_seconds).sum();
        eprintln!(
            "[DEBUG] Total session time: {}s ({:.2}h)",
            total_duration,
            total_duration as f64 / 3600.0
        );
    }

    sessions
}

fn owned_counts(counts: &HashMap<&str, usize>) -> HashMap<String, usize> {
    counts
        .iter()
        .map(|(name, count)| (name.to_string(), *count))
        .collect()
}

#[inline]
fn parse_u32_2(b: &[u8]) -> Option<u32> {
    let d0 = b[0].wrapping_sub(b'0');
    let d1 = b[1].wrapping_sub(b'0');
    if d0 < 10 && d1 < 10 {
        Some((d0 as u32) * 10 + (d1 as u32))
    } else {
        None
    }
}

#[inline]
fn parse_i32_4(b: &[u8]) -> Option<i32> {
    let hi = parse_u32_2(&b[0..2])?;
    let lo = parse_u32_2(&b[2..4])?;
    Some((hi * 100 + lo) as i32)
}

#[inline]
fn parse_timestamp_fast(b: &[u8]) -> Option<NaiveDateTime> {
    if b.len() != 19
        || b[4] != b'-'
        || b[7] != b'-'
        || (b[10] != b'T' && b[10] != b' ')
        || b[13] != b':'
        || b[16] != b':'
    {
        return None;
    }
    let year = parse_i32_4(&b[0..4])?;
    let month = parse_u32_2(&b[5..7])?;
    let day = parse_u32_2(&b[8..10])?;
    let hour = parse_u32_2(&b[11..13])?;
    let min = parse_u32_2(&b[14..16])?;
    let sec = parse_u32_2(&b[17..19])?;
    NaiveDate::from_ymd_opt(year, month, day)?.and_hms_opt(hour, min, sec)
}

pub(crate) fn parse_timestamp(ts: &str) -> Option<NaiveDateTime> {
    let trimmed = ts.trim_end_matches('Z');
    let without_ms = trimmed.split('.').next()?;
    // Szybka bezalokacyjna ścieżka dla standardowego ISO-8601; nietypowe warianty
    // (np. sekunda przestępna `:60`, spacja przed cyfrą) wpadają w fallback Chrono.
    if let Some(dt) = parse_timestamp_fast(without_ms.as_bytes()) {
        return Some(dt);
    }
    let cleaned = without_ms.replace('T', " ");
    NaiveDateTime::parse_from_str(&cleaned, "%Y-%m-%d %H:%M:%S").ok()
}

#[cfg(test)]
fn extract_project_name(path: &Path) -> String {
    extract_project_name_with_dirs(path, &programowanie_dirs_snapshot())
}

fn extract_project_name_with_dirs(path: &Path, prog_dirs: &HashSet<OsString>) -> String {
    let path_str = path.to_string_lossy();

    if path_str.contains("transcripts") {
        return "transcripts".to_string();
    }

    if let Some(parent) = path.parent() {
        let parent_name = parent
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default();

        if !parent_name.is_empty() && parent_name != "projects" {
            if let Some(project) = extract_worktree_project_name(&parent_name) {
                if worktree_project_in_dirs(project, prog_dirs) {
                    let normalized = project.replace('_', "-");
                    return format!("-home-jarek-Programowanie-{}", normalized);
                }
            }
            return canonical_project_key(&parent_name);
        }
    }

    "unknown".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(timestamp: &str, project: &str) -> TimestampRecord {
        TimestampRecord {
            timestamp: NaiveDateTime::parse_from_str(timestamp, "%Y-%m-%d %H:%M:%S").unwrap(),
            project: project.into(),
            is_codex: false,
            count: 1,
        }
    }

    fn codex_record(timestamp: &str, project: &str) -> TimestampRecord {
        TimestampRecord {
            is_codex: true,
            ..record(timestamp, project)
        }
    }

    #[test]
    fn test_parse_timestamp() {
        let ts = "2026-01-28T06:58:16.234Z";
        let parsed = parse_timestamp(ts).unwrap();
        assert_eq!(parsed.to_string(), "2026-01-28 06:58:16");
    }

    #[test]
    fn t3_metadata_helpers_are_not_work_sessions() {
        for prompt in [
            "You write concise thread titles for coding conversations.",
            "You generate concise git branch names.",
        ] {
            let line = serde_json::json!({
                "type": "user",
                "message": {"content": prompt}
            })
            .to_string();
            assert!(is_t3_metadata_prompt(&line));
        }
    }

    #[test]
    fn claude_only_session_values_stay_unchanged() {
        let project = "-home-jarek-Programowanie-farmaster2";
        let records = vec![
            record("2026-07-12 04:52:00", project),
            record("2026-07-12 05:21:00", project),
            record("2026-07-12 07:11:00", project),
            record("2026-07-12 07:35:00", project),
            record("2026-07-12 08:00:00", project),
            record("2026-07-12 08:20:00", project),
            record("2026-07-12 08:43:00", project),
        ];

        let sessions = build_sessions_from_records(&records, false);

        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].duration_seconds, 29 * 60);
        assert_eq!(sessions[1].duration_seconds, 92 * 60);
        assert!(
            sessions
                .iter()
                .all(|session| session.has_claude && !session.has_codex)
        );
    }

    #[test]
    fn overlapping_claude_and_codex_activity_is_counted_once() {
        let claude = "-home-jarek-Programowanie-claude";
        let codex = "-home-jarek-Programowanie-codex";
        let mut records = vec![
            record("2026-07-12 10:00:00", claude),
            record("2026-07-12 10:20:00", claude),
            record("2026-07-12 10:40:00", claude),
            record("2026-07-12 11:00:00", claude),
            codex_record("2026-07-12 10:05:00", codex),
            codex_record("2026-07-12 10:25:00", codex),
            codex_record("2026-07-12 10:45:00", codex),
            codex_record("2026-07-12 10:55:00", codex),
        ];
        records.sort_by_key(|record| record.timestamp);

        let sessions = build_sessions_from_records(&records, false);

        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].duration_seconds, 60 * 60);
        assert!(sessions[0].has_claude);
        assert!(sessions[0].has_codex);

        let codex_only = build_sessions_from_records(
            &[
                codex_record("2026-07-12 12:00:00", codex),
                codex_record("2026-07-12 12:10:00", codex),
            ],
            false,
        );
        assert!(!codex_only[0].has_claude);
        assert!(codex_only[0].has_codex);
    }

    #[test]
    fn named_t3_worktree_dir_takes_project_from_cwd() {
        let mut parser = FileParser::new(Path::new(
            "/home/jarek/.claude/projects/-home-jarek--t3-worktrees-farmaster2-t3-sentry-autopilot/s.jsonl",
        ));
        let record = parser
            .parse_line(r#"{"timestamp":"2026-11-03T09:00:00.000Z","type":"user","cwd":"/home/jarek/Programowanie/farmaster2/frontend"}"#)
            .unwrap();
        assert_eq!(&*record.project, "-home-jarek-Programowanie-farmaster2");
        // Kolejne wpisy bez cwd dziedziczą projekt.
        let record = parser
            .parse_line(r#"{"timestamp":"2026-11-03T09:01:00.000Z","type":"assistant"}"#)
            .unwrap();
        assert_eq!(&*record.project, "-home-jarek-Programowanie-farmaster2");
    }

    #[test]
    fn codex_session_meta_maps_cwd_to_project() {
        let entry: JsonlEntry = serde_json::from_str(
            r#"{"timestamp":"2026-07-13T09:59:16.433Z","type":"session_meta","payload":{"cwd":"/home/jarek/Programowanie/farmaster2"}}"#,
        )
        .unwrap();
        let cwd = entry
            .payload
            .as_ref()
            .and_then(|p| p.cwd.as_deref())
            .unwrap();

        assert_eq!(
            extract_project_from_path(cwd).as_deref(),
            Some("-home-jarek-Programowanie-farmaster2")
        );
    }

    #[test]
    fn manual_override_uses_stored_hours_not_projects() {
        // Dzień z ręczną korektą: stored 9.0, projekty sumują się do 2.5 → liczy się 9.0.
        assert_eq!(resolve_day_hours(true, 9.0, 2.5), 9.0);
    }

    #[test]
    fn without_manual_override_uses_recalculated_projects() {
        // Bez flagi: ignoruje stored, bierze sumę z projektów.
        assert_eq!(resolve_day_hours(false, 9.0, 2.5), 2.5);
    }

    #[test]
    fn test_extract_project_name() {
        let path = Path::new(
            "/home/jarx/.claude/projects/-home-jarx-Programowanie-farmaster2/session.jsonl",
        );
        let name = extract_project_name(path);
        // Legacy jarx prefix is canonicalized to jarek
        assert_eq!(name, "-home-jarek-Programowanie-farmaster2");
    }

    #[test]
    fn claude_worktree_dirs_map_to_main_project() {
        let path = Path::new(
            "/home/jarek/.claude/projects/-home-jarek-Programowanie-farmaster2--claude-worktrees-awesome-leakey-d15f52/session.jsonl",
        );
        assert_eq!(
            extract_project_name(path),
            "-home-jarek-Programowanie-farmaster2"
        );
    }

    #[test]
    fn test_extract_worktree_project_name_helper() {
        assert_eq!(
            extract_worktree_project_name("-home-jarek--t3-worktrees-farmaster2-t3code-0b257d0d"),
            Some("farmaster2")
        );
        assert_eq!(
            extract_worktree_project_name(
                "-home-jarek--t3-worktrees-Eksozycja-apteki-t3code-09aba15b"
            ),
            Some("Eksozycja-apteki")
        );
        assert_eq!(
            extract_worktree_project_name("-home-jarek-Programowanie-farmaster2"),
            None
        );
        assert_eq!(extract_worktree_project_name("random-string"), None);
        assert_eq!(
            extract_worktree_project_name("-home-jarek--t3-worktrees--t3code-XXXX"),
            None
        );
    }

    #[test]
    fn test_extract_worktree_project_from_filepath_helper() {
        assert_eq!(
            extract_worktree_project_from_filepath(
                "/home/jarek/.t3/worktrees/farmaster2/t3code-0b257d0d/backend/file.rs"
            ),
            Some("farmaster2")
        );
        assert_eq!(
            extract_worktree_project_from_filepath(
                "/home/jarek/.t3/worktrees/Eksozycja-apteki/t3code-09aba15b/src/main.rs"
            ),
            Some("Eksozycja-apteki")
        );
        assert_eq!(
            extract_worktree_project_from_filepath("/home/jarek/Programowanie/farmaster2/file.rs"),
            None
        );
        assert_eq!(
            extract_worktree_project_from_filepath("/home/jarek/.t3/worktrees//file.rs"),
            None
        );
    }

    #[test]
    fn parser_rejects_malformed_lines_and_handles_escaped_codex_cwd() {
        let path = Path::new("/home/jarek/.claude/projects/-home-jarek-Programowanie-farmaster2/s.jsonl");
        for invalid in [
            r#"{"type":"assistant","timestamp":"2026-12-05T10:15:30Z","x":01}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:15:30Z","sessionId":123}"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:18:00Z","message":{"content":"unfinished"#,
            r#"{"type":"assistant","timestamp":"2026-12-05T10:19:00Z"} garbage"#,
            r#"{"type":"system","type":"assistant","timestamp":"2026-12-05T10:20:00Z"}"#,
        ] {
            let mut p = FileParser::new(path);
            assert!(p.parse_line(invalid).is_none(), "expected None for {invalid}");
        }

        // BorrowedStr borrows unescaped strings without allocating and unescapes into Owned
        let plain: JsonlEntry<'_> = serde_json::from_str(
            r#"{"timestamp":"2026-12-05T09:00:00Z","type":"assistant","cwd":"/home/jarek/Programowanie/demo"}"#,
        )
        .unwrap();
        assert!(matches!(plain.timestamp.unwrap().0, Cow::Borrowed(_)));
        assert!(matches!(plain.entry_type.unwrap().0, Cow::Borrowed(_)));
        assert!(matches!(plain.cwd.unwrap().0, Cow::Borrowed(_)));

        // Codex payload.cwd with unicode-escaped key name (`\u0063wd`)
        let codex_path = Path::new("/home/jarek/.codex/sessions/2026/12/05/rollout.jsonl");
        let mut p = FileParser::new(codex_path);
        let rec = p
            .parse_line(r#"{"timestamp":"2026-12-05T09:00:00.100Z","type":"session_meta","payload":{"\u0063wd":"/home/jarek/Programowanie/farmaster2"}}"#)
            .expect("escaped cwd key should parse");
        assert_eq!(rec.project.as_ref(), "-home-jarek-Programowanie-farmaster2");

        // File-level filter keeps nested tracked directories & transcripts while skipping untracked files
        let cfg = Config::default();
        let empty_dirs = HashSet::new();
        assert!(file_may_be_counted(
            Path::new("/home/jarek/.claude/projects/import/-home-jarek-Programowanie-demo/s.jsonl"),
            Some(&cfg),
            &empty_dirs
        ));
        assert!(file_may_be_counted(
            Path::new("/home/jarek/.claude/projects/other/transcripts/s.jsonl"),
            Some(&cfg),
            &empty_dirs
        ));
        assert!(!file_may_be_counted(
            Path::new("/home/jarek/.claude/projects/-home-jarek-FeedRss/s.jsonl"),
            Some(&cfg),
            &empty_dirs
        ));
    }

    #[test]
    fn weighted_records_produce_identical_sessions_and_project_counts() {
        let a = "-home-jarek-Programowanie-alpha";
        let b = "-home-jarek-Programowanie-beta";
        let expanded = vec![
            record("2026-12-05 10:00:00", a),
            record("2026-12-05 10:00:00", a),
            record("2026-12-05 10:00:00", a),
            record("2026-12-05 10:10:00", b),
            record("2026-12-05 10:10:00", b),
            record("2026-12-05 10:20:00", a),
        ];
        let collapsed = vec![
            TimestampRecord { count: 3, ..record("2026-12-05 10:00:00", a) },
            TimestampRecord { count: 2, ..record("2026-12-05 10:10:00", b) },
            TimestampRecord { count: 1, ..record("2026-12-05 10:20:00", a) },
        ];
        let s1 = build_sessions_from_records(&expanded, false);
        let s2 = build_sessions_from_records(&collapsed, false);
        assert_eq!(s1.len(), s2.len());
        assert_eq!(s1[0].start_time, s2[0].start_time);
        assert_eq!(s1[0].end_time, s2[0].end_time);
        assert_eq!(s1[0].duration_seconds, s2[0].duration_seconds);
        assert_eq!(s1[0].project_counts, s2[0].project_counts);
        assert_eq!(s1[0].project, s2[0].project);
    }

    #[test]
    fn parse_timestamp_handles_iso_and_edge_variants() {
        assert_eq!(
            parse_timestamp("2026-12-05T06:58:16.999Z").unwrap().to_string(),
            "2026-12-05 06:58:16"
        );
        assert_eq!(
            parse_timestamp("2026-12-05 06:58:16").unwrap().to_string(),
            "2026-12-05 06:58:16"
        );
        // Leap second & space-padded digit fall through to Chrono
        assert!(parse_timestamp("2016-12-31T23:59:60Z").is_some());
        assert_eq!(
            parse_timestamp("2026-12-05T06:58: 5").unwrap().to_string(),
            "2026-12-05 06:58:05"
        );
        assert!(parse_timestamp("2026-12-05T06:58:16+01:00").is_none());
        assert!(parse_timestamp("not-a-date").is_none());
    }
}
