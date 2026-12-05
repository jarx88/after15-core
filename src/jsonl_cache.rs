//! Cache plików JSONL dla panelu web i CLI.
//!
//! Zamiast przechodzić całe drzewo sesji i parsować pliki dnia przy każdym
//! żądaniu trzymamy indeks plików (ścieżka, rozmiar, czasy) i sparsowane
//! rekordy per plik w zwartej reprezentacji (sekundy + zliczenia + serie projektów).
//! Pliki sesji są tylko dopisywane, więc zmiana pliku to zwykle doczytanie
//! nowych linii od zapamiętanego stanu parsera. Rekordy zapisujemy też na dysk
//! (kodowanie delta-varint), żeby start serwera i CLI nie parsowały gigabajtów od nowa.
//!
//! Dzień liczony stąd jest identyczny z `jsonl::load_sessions_for_date`: ten
//! sam zbiór plików (`JsonlIndex::touching`) i te same rekordy (`FileParser`).

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::fs::{self, File};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, NaiveDate, Timelike};
use fs2::FileExt;

use crate::config::Config;
use crate::jsonl::{self, FileParser, Session, TimestampRecord};
use crate::presence::Presence;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileIdentity {
    fn from_metadata(m: &fs::Metadata) -> Self {
        FileIdentity {
            dev: m.dev(),
            ino: m.ino(),
            len: m.len(),
            modified: m.modified().ok(),
            ctime: m.ctime(),
            ctime_nsec: m.ctime_nsec(),
        }
    }

    fn same_file(&self, other: &Self) -> bool {
        self.dev == other.dev && self.ino == other.ino
    }
}

pub(crate) struct JsonlFile {
    path: PathBuf,
    id: FileIdentity,
    created: Option<SystemTime>,
}

pub struct JsonlIndex {
    files: Vec<JsonlFile>,
    scanned_at: Instant,
    prog_dirs: Arc<HashSet<OsString>>,
    projects_key: u64,
    filter_key: u64,
}

impl JsonlIndex {
    fn scan(config: &Config) -> Self {
        let (prog_dirs, projects_key) =
            jsonl::programowanie_snapshot_and_key(cache_path().as_deref());
        let files = jsonl::scan_jsonl_files_for_with_dirs(Some(config), Arc::clone(&prog_dirs))
            .into_iter()
            .map(|(path, metadata)| JsonlFile {
                id: FileIdentity::from_metadata(&metadata),
                created: metadata.created().ok(),
                path,
            })
            .collect();
        JsonlIndex {
            files,
            scanned_at: Instant::now(),
            prog_dirs,
            projects_key,
            filter_key: filter_key(config),
        }
    }

    /// Te same pliki co `jsonl::files_touching_date(date)`.
    fn touching(&self, date: NaiveDate) -> impl Iterator<Item = &JsonlFile> {
        let (min_modified, max_created) = jsonl::touching_date_bounds(date);
        self.files.iter().filter(move |file| {
            jsonl::passes_date_filter(
                file.id.modified,
                file.created,
                Some(min_modified),
                Some(max_created),
            )
        })
    }

    /// Pliki zmodyfikowane od `min_date` (albo wszystkie dla `None`).
    fn since(&self, min_date: Option<NaiveDate>) -> impl Iterator<Item = &JsonlFile> {
        let min_modified = min_date.map(jsonl::local_midnight_for);
        self.files.iter().filter(move |file| {
            jsonl::passes_date_filter(file.id.modified, file.created, min_modified, None)
        })
    }

    /// Odcisk plików dnia: ten sam odcisk = te same sesje.
    pub fn fingerprint(&self, date: NaiveDate) -> u64 {
        let mut hasher = DefaultHasher::new();
        self.projects_key.hash(&mut hasher);
        for file in self.touching(date) {
            file.path.hash(&mut hasher);
            file.id.dev.hash(&mut hasher);
            file.id.ino.hash(&mut hasher);
            file.id.len.hash(&mut hasher);
            file.id.modified.hash(&mut hasher);
            file.id.ctime.hash(&mut hasher);
            file.id.ctime_nsec.hash(&mut hasher);
        }
        hasher.finish()
    }

    pub fn file_count(&self) -> usize {
        self.files.len()
    }
}

static INDEX: Mutex<Option<Arc<JsonlIndex>>> = Mutex::new(None);

/// Indeks nie starszy niż `max_age`; starszy skanujemy od nowa.
/// `Duration::ZERO` wymusza skan — tak robią akcje, które mają widzieć stan bieżący.
pub fn index_for(config: &Config, max_age: Duration) -> Arc<JsonlIndex> {
    let fkey = filter_key(config);
    let mut current = lock(&INDEX);
    if let Some(index) = current
        .as_ref()
        .filter(|index| index.filter_key == fkey && index.scanned_at.elapsed() <= max_age)
    {
        return index.clone();
    }
    let index = Arc::new(JsonlIndex::scan(config));
    *current = Some(index.clone());
    index
}

fn filter_key(config: &Config) -> u64 {
    let mut hasher = DefaultHasher::new();
    dirs::home_dir().hash(&mut hasher);
    config.projects.tracked_path.hash(&mut hasher);
    config.projects.excluded_sources.hash(&mut hasher);
    hasher.finish()
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Zwarta reprezentacja rekordów jednego pliku:
/// - `timestamps` + `counts`: sekundy epoki UTC (sąsiadujące duplikaty tej samej
///   sekundy i projektu złączone w jedno `count` — ~60% mniej wpisów w RAM i na dysku),
/// - `runs`: serie `(liczba_wpisów, projekt)` (zwykle 1 wpis na plik),
/// - `leap_indices`: indeksy rekordów z sekundą przestępną (`nsec >= 1_000_000_000`, zwykle puste),
/// - `max_ts`: maksymalny timestamp rekordu w pliku (dla dokładnego zakresu obecności).
#[derive(Clone, Default)]
struct CompactRecords {
    timestamps: Vec<i64>,
    counts: Vec<u32>,
    runs: Vec<(u32, Arc<str>)>,
    leap_indices: Vec<u32>,
    max_ts: Option<i64>,
}

impl CompactRecords {
    fn push(&mut self, record: TimestampRecord) {
        let sec = record.timestamp.and_utc().timestamp();
        let is_leap = record.timestamp.nanosecond() >= 1_000_000_000;
        self.max_ts = Some(self.max_ts.map_or(sec, |cur| cur.max(sec)));
        let last_is_leap = !self.timestamps.is_empty()
            && self
                .leap_indices
                .last()
                .is_some_and(|&idx| idx as usize == self.timestamps.len() - 1);
        let same_proj = self.runs.last().is_some_and(|(_, last_proj)| {
            Arc::ptr_eq(last_proj, &record.project)
                || last_proj.as_ref() == record.project.as_ref()
        });
        if same_proj && self.timestamps.last() == Some(&sec) && last_is_leap == is_leap {
            if let Some(last_count) = self.counts.last_mut() {
                *last_count = last_count.saturating_add(record.count);
            }
            return;
        }
        let next_idx = self.timestamps.len();
        self.timestamps.push(sec);
        self.counts.push(record.count);
        if is_leap && let Ok(idx_u32) = u32::try_from(next_idx) {
            self.leap_indices.push(idx_u32);
        }
        if same_proj {
            self.runs.last_mut().unwrap().0 += 1;
        } else {
            self.runs.push((1, record.project));
        }
    }

    fn from_records(records: Vec<TimestampRecord>) -> Self {
        let mut out = CompactRecords::default();
        for record in records {
            out.push(record);
        }
        out
    }
}

/// Rekordy jednego pliku w chwili parsowania.
#[derive(Clone, Default)]
struct Snapshot {
    committed: Arc<CompactRecords>,
    pending: Option<TimestampRecord>,
    is_codex: bool,
    hidden: bool,
    /// `true` gdy odczyt pliku się nie powiódł i wynik może być niepełny (nie wolno go utrwalać w DAY_CACHE).
    incomplete: bool,
}

impl Snapshot {
    fn max_record_ts(&self) -> Option<i64> {
        if self.hidden {
            return None;
        }
        let mut max_ts = self.committed.max_ts;
        if let Some(pending) = &self.pending {
            let sec = pending.timestamp.and_utc().timestamp();
            max_ts = Some(max_ts.map_or(sec, |cur| cur.max(sec)));
        }
        max_ts
    }

    fn push_counted_into(
        &self,
        config: &Config,
        presence: Option<(i64, &Presence)>,
        out: &mut Vec<TimestampRecord>,
    ) {
        if self.hidden {
            return;
        }
        if !self.committed.timestamps.is_empty() {
            let mut idx = 0usize;
            let mut leap_pos = 0usize;
            let leaps = &self.committed.leap_indices;
            for (run_len, project) in &self.committed.runs {
                let run_len = *run_len as usize;
                let end = idx + run_len;
                if jsonl::is_counted_source(config, project) {
                    while leap_pos < leaps.len() && (leaps[leap_pos] as usize) < idx {
                        leap_pos += 1;
                    }
                    for (offset, (&sec, &count)) in self.committed.timestamps[idx..end]
                        .iter()
                        .zip(&self.committed.counts[idx..end])
                        .enumerate()
                    {
                        let rec_idx = idx + offset;
                        let is_leap = leap_pos < leaps.len() && leaps[leap_pos] as usize == rec_idx;
                        if is_leap {
                            leap_pos += 1;
                        }
                        if let Some((from_sec, pres)) = presence
                            && sec >= from_sec
                            && !pres.covers_secs(sec)
                        {
                            continue;
                        }
                        let nsec = if is_leap { 1_000_000_000 } else { 0 };
                        if let Some(dt) = DateTime::from_timestamp(sec, nsec) {
                            out.push(TimestampRecord {
                                timestamp: dt.naive_utc(),
                                project: project.clone(),
                                is_codex: self.is_codex,
                                count,
                            });
                        }
                    }
                }
                idx = end;
            }
        }
        if let Some(pending) = &self.pending
            && jsonl::is_counted_source(config, &pending.project)
        {
            let sec = pending.timestamp.and_utc().timestamp();
            let ok = match presence {
                Some((from_sec, pres)) if sec >= from_sec => pres.covers_secs(sec),
                _ => true,
            };
            if ok {
                out.push(pending.clone());
            }
        }
    }
}

/// Liczba bajtów sprzed `offset`, którymi sprawdzamy, że plik tylko urósł.
const TAIL_CHECK: usize = 64;

#[derive(Clone)]
struct Parsed {
    /// Tożsamość i metadane z chwili parsowania — zgodne z indeksem = nic nowego.
    id: FileIdentity,
    /// Bajty przetworzone do końca ostatniej pełnej linii.
    offset: u64,
    tail_check: Vec<u8>,
    /// Stan po ostatniej pełnej linii.
    parser: FileParser,
    committed: Arc<CompactRecords>,
    /// Niedokończona ostatnia linia (agent właśnie pisze) — liczona jak w
    /// `lines()`, ale na kopii stanu, żeby jej dokończenie trafiło do parsera.
    pending: Option<TimestampRecord>,
    hidden: bool,
    /// `true` tylko dla wpisów zmienionych lokalnie w tym procesie (przy scalaniu na dysku
    /// nietknięte wpisy wczytane wcześniej nie nadpisują nowszych wpisów innego procesu).
    dirty: bool,
}

impl Parsed {
    fn new(path: &Path, prog_dirs: Arc<HashSet<OsString>>) -> Self {
        Parsed {
            id: FileIdentity {
                dev: 0,
                ino: 0,
                len: 0,
                modified: None,
                ctime: 0,
                ctime_nsec: 0,
            },
            offset: 0,
            tail_check: Vec::new(),
            parser: FileParser::new_with_dirs(path, prog_dirs),
            committed: Arc::default(),
            pending: None,
            hidden: false,
            dirty: true,
        }
    }

    fn matches(&self, file: &JsonlFile) -> bool {
        self.id == file.id
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            committed: self.committed.clone(),
            pending: self.pending.clone(),
            is_codex: self.parser.is_codex,
            hidden: self.hidden,
            incomplete: false,
        }
    }
}

/// Bajty tuż przed `offset` są te same co przy poprzednim parsowaniu.
fn same_prefix(file: &mut File, previous: &Parsed) -> bool {
    if previous.tail_check.is_empty() {
        return previous.offset == 0;
    }
    if previous.tail_check.len() > TAIL_CHECK || (previous.tail_check.len() as u64) > previous.offset
    {
        return false;
    }
    let start = previous.offset - previous.tail_check.len() as u64;
    let mut bytes = [0u8; TAIL_CHECK];
    let slice = &mut bytes[..previous.tail_check.len()];
    file.seek(SeekFrom::Start(start)).is_ok()
        && file.read_exact(slice).is_ok()
        && slice == previous.tail_check.as_slice()
}

fn remember_tail(tail: &mut Vec<u8>, line: &[u8]) {
    tail.extend_from_slice(&line[line.len().saturating_sub(TAIL_CHECK)..]);
    let excess = tail.len().saturating_sub(TAIL_CHECK);
    if excess > 0 {
        tail.drain(..excess);
    }
}

fn capture_file_tail(file: &mut File, len: u64, tail: &mut Vec<u8>) {
    let take = (len as usize).min(TAIL_CHECK);
    tail.resize(take, 0);
    if take > 0
        && file.seek(SeekFrom::Start(len - take as u64)).is_ok()
        && file.read_exact(tail).is_ok()
    {
        return;
    }
    tail.clear();
}

/// Parsuje plik: od zapamiętanego stanu, gdy ten sam plik tylko urósł, inaczej od zera.
/// Linie dzielimy jak `BufRead::lines()` + `flatten()` w `collect_timestamps_from_file`.
/// Zwraca też liczbę przeczytanych bajtów (0 = plik bez zmian).
fn parse(
    path: &Path,
    previous: Option<Parsed>,
    prog_dirs: &Arc<HashSet<OsString>>,
    line: &mut Vec<u8>,
) -> std::io::Result<(Parsed, u64)> {
    let mut file = File::open(path)?;
    let metadata = file.metadata()?;
    let id = FileIdentity::from_metadata(&metadata);
    let len = id.len;
    let mut state = match previous {
        Some(previous) if previous.id == id => {
            return Ok((previous, 0));
        }
        // Ten sam plik (dev+ino), który urósł od `offset` i zachował prefiks.
        // Ten sam rozmiar przy zmienionym mtime/ctime = możliwy zapis w miejscu -> od zera.
        Some(previous)
            if previous.id.same_file(&id)
                && len >= previous.offset
                && !(len == previous.id.len && previous.id.modified.is_some())
                && same_prefix(&mut file, &previous) =>
        {
            previous
        }
        _ => Parsed::new(path, Arc::clone(prog_dirs)),
    };
    let start = state.offset;
    // Sesja pomocnicza T3 (generator tytułu/gałęzi) jest ukryta w całości — nie musimy czytać reszty.
    if state.parser.is_t3_metadata_session {
        capture_file_tail(&mut file, len, &mut state.tail_check);
        state.offset = len;
        state.id = id;
        state.pending = None;
        state.hidden = true;
        state.dirty = true;
        return Ok((state, (len.saturating_sub(start)).max(1)));
    }

    file.seek(SeekFrom::Start(state.offset))?;
    let mut reader = BufReader::with_capacity(128 * 1024, file);
    let committed = Arc::make_mut(&mut state.committed);
    let mut read = 0;
    state.pending = None;
    state.hidden = state.parser.is_t3_metadata_session;
    loop {
        line.clear();
        if reader.read_until(b'\n', line)? == 0 {
            break;
        }
        if line.last() != Some(&b'\n') {
            read = line.len() as u64;
            let mut parser = state.parser.clone();
            state.pending = std::str::from_utf8(line)
                .ok()
                .and_then(|text| parser.parse_line(text));
            state.hidden = parser.is_t3_metadata_session;
            break;
        }
        state.offset += line.len() as u64;
        remember_tail(&mut state.tail_check, line);
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if let Ok(text) = std::str::from_utf8(line)
            && let Some(record) = state.parser.parse_line(text)
        {
            committed.push(record);
        }
        if state.parser.is_t3_metadata_session {
            state.hidden = true;
            state.pending = None;
            *committed = CompactRecords::default();
            let mut inner = reader.into_inner();
            capture_file_tail(&mut inner, len, &mut state.tail_check);
            state.offset = len;
            break;
        }
        state.hidden = false;
    }
    state.id = id;
    state.dirty = true;
    // Co najmniej 1: zmieniony plik bez nowych linii też trzeba zapisać.
    let read = (state.offset.saturating_sub(start) + read).max(1);
    Ok((state, read))
}

type Slot = Arc<Mutex<Option<Parsed>>>;

struct Store {
    projects_key: u64,
    prog_dirs: Arc<HashSet<OsString>>,
    slots: Mutex<HashMap<PathBuf, Slot>>,
    /// Bajty sparsowane od ostatniego zapisu na dysk (0 = nic do zapisania).
    unsaved: AtomicU64,
}

static STORE: RwLock<Option<Arc<Store>>> = RwLock::new(None);

fn store_for(index: &JsonlIndex) -> Arc<Store> {
    let projects_key = index.projects_key;
    let current = |store: &Option<Arc<Store>>| {
        store
            .as_ref()
            .filter(|store| store.projects_key == projects_key)
            .cloned()
    };
    if let Some(store) = current(&STORE.read().unwrap_or_else(|e| e.into_inner())) {
        return store;
    }
    let mut guard = STORE.write().unwrap_or_else(|e| e.into_inner());
    if let Some(store) = current(&guard) {
        return store;
    }
    let store = Arc::new(Store {
        projects_key,
        prog_dirs: Arc::clone(&index.prog_dirs),
        slots: Mutex::new(load_persisted(projects_key, &index.prog_dirs).unwrap_or_default()),
        unsaved: AtomicU64::new(0),
    });
    *guard = Some(store.clone());
    store
}

/// Tworzy pusty `Store` bez wczytywania zapisu z dysku (dla pełnego `--rebuild` / `POST /api/rebuild`).
fn fresh_store_for(index: &JsonlIndex) -> Arc<Store> {
    let store = Arc::new(Store {
        projects_key: index.projects_key,
        prog_dirs: Arc::clone(&index.prog_dirs),
        slots: Mutex::new(HashMap::new()),
        unsaved: AtomicU64::new(0),
    });
    *STORE.write().unwrap_or_else(|e| e.into_inner()) = Some(store.clone());
    store
}

/// Aktualne rekordy plików; zmienione pliki doczytuje równolegle na wspólnej puli, największe pierwsze.
fn snapshots_with_threads(
    store: &Arc<Store>,
    files: &[&JsonlFile],
    max_threads: usize,
) -> Vec<Snapshot> {
    if files.is_empty() {
        return Vec::new();
    }
    let slots: Vec<Slot> = {
        let mut map = lock(&store.slots);
        files
            .iter()
            .map(|file| match map.get(&file.path) {
                Some(slot) => slot.clone(),
                None => map.entry(file.path.clone()).or_default().clone(),
            })
            .collect()
    };
    let mut out: Vec<Option<Snapshot>> = slots
        .iter()
        .zip(files)
        .map(|(slot, file)| {
            lock(slot)
                .as_ref()
                .filter(|parsed| parsed.matches(file))
                .map(Parsed::snapshot)
        })
        .collect();
    let mut todo: Vec<usize> = (0..files.len()).filter(|&i| out[i].is_none()).collect();
    if todo.is_empty() {
        return out.into_iter().flatten().collect();
    }
    todo.sort_by_key(|&i| std::cmp::Reverse(files[i].id.len));

    type ParseJob = (usize, Slot, PathBuf, FileIdentity);
    let jobs: Arc<Vec<ParseJob>> = Arc::new(
        todo.into_iter()
            .map(|i| (i, slots[i].clone(), files[i].path.clone(), files[i].id))
            .collect(),
    );
    let next = Arc::new(AtomicUsize::new(0));
    let done: Arc<Mutex<Vec<(usize, Snapshot, u64)>>> =
        Arc::new(Mutex::new(Vec::with_capacity(jobs.len())));
    let threads = max_threads.min(jsonl::pool_size()).min(jobs.len());
    let prog_dirs = Arc::clone(&store.prog_dirs);

    {
        let jobs = Arc::clone(&jobs);
        let next = Arc::clone(&next);
        let done = Arc::clone(&done);
        let prog_dirs = Arc::clone(&prog_dirs);
        jsonl::run_parallel(threads, move || {
            let mut local = Vec::new();
            let mut line_buf = Vec::with_capacity(64 * 1024);
            while let Some((i, slot, path, id)) = jobs.get(next.fetch_add(1, Ordering::Relaxed)) {
                let (snapshot, read) = refresh(slot, path, *id, &prog_dirs, &mut line_buf);
                local.push((*i, snapshot, read));
            }
            if !local.is_empty() {
                done.lock().unwrap_or_else(|e| e.into_inner()).extend(local);
            }
        });
    }

    let finished = match Arc::try_unwrap(done) {
        Ok(m) => m.into_inner().unwrap_or_else(|e| e.into_inner()),
        Err(arc) => std::mem::take(&mut *arc.lock().unwrap_or_else(|e| e.into_inner())),
    };
    let mut total_read = 0u64;
    for (i, snapshot, read) in finished {
        total_read += read;
        out[i] = Some(snapshot);
    }
    if total_read > 0 {
        store.unsaved.fetch_add(total_read, Ordering::Relaxed);
    }
    out.into_iter().map(Option::unwrap_or_default).collect()
}

fn snapshots(store: &Arc<Store>, files: &[&JsonlFile]) -> Vec<Snapshot> {
    snapshots_with_threads(store, files, jsonl::pool_size())
}

fn refresh(
    slot: &Slot,
    path: &Path,
    id: FileIdentity,
    prog_dirs: &Arc<HashSet<OsString>>,
    line_buf: &mut Vec<u8>,
) -> (Snapshot, u64) {
    let mut parsed = lock(slot);
    if let Some(current) = parsed.as_ref().filter(|parsed| parsed.id == id) {
        return (current.snapshot(), 0);
    }
    match parse(path, parsed.take(), prog_dirs, line_buf) {
        Ok((state, read)) => {
            let snapshot = state.snapshot();
            *parsed = Some(state);
            (snapshot, read)
        }
        // Błąd odczytu: wynik awaryjny z tym samym `prog_dirs`, oznaczony jako `incomplete`
        // (web nie zapisuje takiego wyniku do `DAY_CACHE`, więc kolejne żądanie ponowi odczyt).
        Err(_) => {
            let records = jsonl::collect_timestamps_from_file_with_dirs(path, prog_dirs);
            let is_codex = path.to_string_lossy().contains("/.codex/");
            (
                Snapshot {
                    committed: Arc::new(CompactRecords::from_records(records)),
                    pending: None,
                    is_codex,
                    hidden: false,
                    incomplete: true,
                },
                0,
            )
        }
    }
}

/// Wynik odczytu sesji dnia z cache: sesje, maksymalny faktyczny timestamp rekordu
/// w dotykających plikach (do dokładnego odcisku obecności) oraz flaga kompletności odczytu.
pub(crate) struct DaySessionsResult {
    pub(crate) sessions: Vec<Session>,
    pub(crate) max_record_ts: Option<i64>,
    pub(crate) complete: bool,
}

/// Sesje dnia jak w `jsonl::load_sessions_for_date`, z rekordów z cache i wskazanym snapshotem obecności.
pub(crate) fn sessions_for_date_with_presence(
    index: &JsonlIndex,
    date: NaiveDate,
    config: &Config,
    presence: Option<(i64, &Presence)>,
) -> DaySessionsResult {
    let store = store_for(index);
    let files: Vec<&JsonlFile> = index.touching(date).collect();
    let snapshots = snapshots(&store, &files);
    let mut records = Vec::new();
    let mut max_record_ts: Option<i64> = None;
    let mut complete = true;
    for snapshot in &snapshots {
        if snapshot.incomplete {
            complete = false;
        }
        if let Some(ts) = snapshot.max_record_ts() {
            max_record_ts = Some(max_record_ts.map_or(ts, |cur| cur.max(ts)));
        }
        snapshot.push_counted_into(config, presence, &mut records);
    }
    maybe_save(&store);
    DaySessionsResult {
        sessions: jsonl::sessions_touching_date(date, records),
        max_record_ts,
        complete,
    }
}

/// Sesje dnia jak w `jsonl::load_sessions_for_date`, z rekordów z cache.
pub fn sessions_for_date(index: &JsonlIndex, date: NaiveDate, config: &Config) -> Vec<Session> {
    let active_presence = crate::presence::active_filter(config);
    let presence_ref = active_presence
        .as_ref()
        .map(|(from_sec, pres)| (*from_sec, pres.as_ref()));
    sessions_for_date_with_presence(index, date, config, presence_ref).sessions
}

fn load_overtime_with_store(
    store: &Arc<Store>,
    index: &JsonlIndex,
    min_date: Option<NaiveDate>,
    date_filter: Option<NaiveDate>,
    config: &Config,
    debug: bool,
) -> jsonl::TodayData {
    let files: Vec<&JsonlFile> = index.since(min_date).collect();
    if debug {
        eprintln!(
            "[DEBUG] Processing {} JSONL files via incremental cache",
            files.len()
        );
    }
    let snapshots = snapshots(store, &files);
    let active_presence = crate::presence::active_filter(config);
    let presence_ref = active_presence
        .as_ref()
        .map(|(from_sec, pres)| (*from_sec, pres.as_ref()));
    let mut records = Vec::new();
    for snapshot in &snapshots {
        snapshot.push_counted_into(config, presence_ref, &mut records);
    }
    jsonl::overtime_from_records(records, date_filter, config, debug)
}

/// Liczy `TodayData` (dla rebuilda, `--statusline` i raportu CLI) korzystając z
/// przyrostowego cache rekordów zamiast parsować gigabajty od zera.
/// Nie uruchamia zapisu w tle — wywołujący (CLI/web) sam decyduje o zapisie synchronicznym.
pub fn load_overtime_cached(
    index: &JsonlIndex,
    min_date: Option<NaiveDate>,
    date_filter: Option<NaiveDate>,
    config: &Config,
    debug: bool,
) -> jsonl::TodayData {
    let store = store_for(index);
    load_overtime_with_store(&store, index, min_date, date_filter, config, debug)
}

/// Liczy `TodayData` z zupełnie pustego `Store` bez odczytu starego pliku z dysku (pełny rebuild).
pub fn load_overtime_fresh(
    index: &JsonlIndex,
    min_date: Option<NaiveDate>,
    date_filter: Option<NaiveDate>,
    config: &Config,
    debug: bool,
) -> jsonl::TodayData {
    let store = fresh_store_for(index);
    load_overtime_with_store(&store, index, min_date, date_filter, config, debug)
}

/// Parsuje z góry pliki wszystkich `dates` naraz — plik wspólny dla wielu dni idzie raz.
pub fn prefetch(index: &JsonlIndex, dates: &[NaiveDate]) {
    if dates.is_empty() {
        return;
    }
    let mut seen = HashSet::new();
    let files: Vec<&JsonlFile> = dates
        .iter()
        .flat_map(|date| index.touching(*date))
        .filter(|file| seen.insert(std::ptr::from_ref(*file)))
        .collect();
    let store = store_for(index);
    snapshots(&store, &files);
    maybe_save(&store);
}

/// Dogrzewa w tle wszystkie niesparsowane jeszcze pliki w indeksie (najnowsze najpierw).
pub fn warm_all_files(index: &JsonlIndex, max_threads: usize) {
    let mut files: Vec<&JsonlFile> = index.files.iter().collect();
    if files.is_empty() {
        return;
    }
    files.sort_by_key(|f| std::cmp::Reverse(f.id.modified));
    let store = store_for(index);
    // Porcjami po 256 plików: ostatnie miesiące (październik/wrzesień) trafiają na dysk szybciej.
    for chunk in files.chunks(256) {
        snapshots_with_threads(&store, chunk, max_threads.max(1));
    }
}

/// Czyści cache w pamięci (indeks i rekordy); `forget_disk` usuwa też zapis na dysku pod wspólną blokadą.
pub fn clear(forget_disk: bool) {
    let _disk = lock(&DISK_LOCK);
    *lock(&INDEX) = None;
    *STORE.write().unwrap_or_else(|e| e.into_inner()) = None;
    if forget_disk && let Some(path) = cache_path() {
        match lock_cache_file() {
            Ok(_flock) => {
                let _ = fs::remove_file(path);
            }
            Err(error) => {
                eprintln!("[WARN] Nie udało się zablokować cache JSONL do usunięcia: {error}");
            }
        }
    }
}

// --- zapis na dysk ---

const MAGIC: &[u8; 8] = b"A15JSONL";
const FORMAT: u32 = 4;
/// Zapis na dysk: częstszy niż 5 min dzięki niewielkiemu rozmiarowi (~1.7 MB delta-varint).
const SAVE_INTERVAL: Duration = Duration::from_secs(60);
const BIG_PARSE_BYTES: u64 = 16 << 20;
const BIG_PARSE_INTERVAL: Duration = Duration::from_secs(5);

static DISK_LOCK: Mutex<()> = Mutex::new(());
static SAVER: AtomicBool = AtomicBool::new(false);
static LAST_SAVE: Mutex<Option<Instant>> = Mutex::new(None);

fn cache_path() -> Option<PathBuf> {
    dirs::cache_dir().map(|dir| dir.join("after15/jsonl-records.bin"))
}

fn lock_cache_file() -> std::io::Result<File> {
    let path = cache_path()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "brak cache_dir"))?
        .with_extension("lock");
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)?;
    file.lock_exclusive()?;
    Ok(file)
}

/// Zmiana kodu parsera unieważnia zapis — rekordy mogłyby wyjść inne.
fn parser_key() -> u64 {
    static KEY: LazyLock<u64> = LazyLock::new(|| {
        let mut hasher = DefaultHasher::new();
        include_str!("jsonl.rs").hash(&mut hasher);
        include_str!("jsonl_cache.rs").hash(&mut hasher);
        hasher.finish()
    });
    *KEY
}

fn maybe_save(store: &Arc<Store>) {
    if store.unsaved.load(Ordering::Relaxed) == 0 || SAVER.swap(true, Ordering::Acquire) {
        return;
    }
    let store = store.clone();
    std::thread::spawn(move || {
        loop {
            let unsaved = store.unsaved.load(Ordering::Relaxed);
            let current = STORE
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, &store));
            if unsaved == 0 || !current {
                break;
            }
            // Po dużym parsowaniu zapisujemy szybko, żeby restart go nie powtarzał.
            let interval = if unsaved >= BIG_PARSE_BYTES {
                BIG_PARSE_INTERVAL
            } else {
                SAVE_INTERVAL
            };
            let since = lock(&LAST_SAVE).map_or(Duration::MAX, |at| at.elapsed());
            if since >= interval {
                save(&store);
                break;
            }
            std::thread::sleep((interval - since).min(Duration::from_secs(1)));
        }
        SAVER.store(false, Ordering::Release);
    });
}

/// Zapis bieżącego stanu, jeśli coś się zmieniło (pętla tła, zamykanie serwera, CLI).
pub fn save_if_dirty() {
    save_if_dirty_above(1);
}

/// Zapis bieżącego stanu tylko gdy przybyło co najmniej `min_bytes` sparsowanych bajtów
/// (np. `--statusline` nie przepisuje pliku co 2 s dla kilkuset dopisanych bajtów).
pub fn save_if_dirty_above(min_bytes: u64) {
    let store = STORE.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(store) = store.filter(|store| store.unsaved.load(Ordering::Relaxed) >= min_bytes) {
        save(&store);
    }
}

fn save(store: &Arc<Store>) {
    let _disk = lock(&DISK_LOCK);
    let unsaved = store.unsaved.swap(0, Ordering::Relaxed);
    if unsaved == 0 {
        return;
    }
    *lock(&LAST_SAVE) = Some(Instant::now());
    if let Err(error) = write_persisted_locked(store) {
        eprintln!("[WARN] Nie zapisano cache JSONL: {error}");
        store.unsaved.fetch_add(unsaved, Ordering::Relaxed);
    }
}

#[inline]
fn zigzag_encode(v: i64) -> u64 {
    ((v << 1) ^ (v >> 63)) as u64
}

#[inline]
fn zigzag_decode(v: u64) -> i64 {
    ((v >> 1) as i64) ^ -((v & 1) as i64)
}

struct Writer {
    bytes: Vec<u8>,
    strings: HashMap<Arc<str>, u32>,
}

impl Writer {
    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }
    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    fn i64(&mut self, value: i64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }
    #[inline]
    fn varint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.bytes.push((value as u8) | 0x80);
            value >>= 7;
        }
        self.bytes.push(value as u8);
    }
    #[inline]
    fn svarint(&mut self, value: i64) {
        self.varint(zigzag_encode(value));
    }
    fn blob(&mut self, value: &[u8]) {
        self.varint(value.len() as u64);
        self.bytes.extend_from_slice(value);
    }
    fn string(&mut self, value: &Arc<str>) -> Option<u32> {
        if let Some(&id) = self.strings.get(value) {
            return Some(id);
        }
        let next = u32::try_from(self.strings.len()).ok()?;
        if next == u32::MAX {
            return None;
        }
        self.strings.insert(value.clone(), next);
        Some(next)
    }
    fn time(&mut self, value: Option<SystemTime>) {
        match value.and_then(|time| time.duration_since(UNIX_EPOCH).ok()) {
            Some(since) => {
                self.u8(1);
                self.u64(since.as_secs());
                self.u32(since.subsec_nanos());
            }
            None => self.u8(0),
        }
    }
}

fn write_file(out: &mut Writer, path: &Path, parsed: &Parsed) -> Option<()> {
    if parsed.tail_check.len() > TAIL_CHECK {
        return None;
    }
    let parser = &parsed.parser;
    let default_project = out.string(&parser.default_project)?;
    let cwd_project = match parser.cwd_project.as_ref() {
        Some(project) => out.string(project)?,
        None => u32::MAX,
    };
    let mut run_ids = Vec::with_capacity(parsed.committed.runs.len());
    for (run_len, project) in &parsed.committed.runs {
        run_ids.push((*run_len, out.string(project)?));
    }

    out.blob(path.as_os_str().as_bytes());
    // Niedokończonej linii nie zapisujemy: rozmiar = offset i brak mtime
    // wymuszą doczytanie jej po starcie.
    let exact = parsed.pending.is_none() && parsed.offset == parsed.id.len;
    out.u64(parsed.id.dev);
    out.u64(parsed.id.ino);
    out.u64(if exact { parsed.id.len } else { parsed.offset });
    out.time(if exact { parsed.id.modified } else { None });
    out.i64(parsed.id.ctime);
    out.i64(parsed.id.ctime_nsec);
    out.u64(parsed.offset);
    out.blob(&parsed.tail_check);
    out.varint(default_project as u64);
    out.varint(cwd_project as u64);
    out.u8(u8::from(parser.is_transcript)
        | u8::from(parser.is_codex) << 1
        | u8::from(parser.first_user_seen) << 2
        | u8::from(parser.is_t3_metadata_session) << 3);

    let committed = &parsed.committed;
    out.varint(committed.timestamps.len() as u64);
    let mut prev_ts = 0i64;
    for (&ts, &count) in committed.timestamps.iter().zip(&committed.counts) {
        out.svarint(ts.checked_sub(prev_ts)?);
        prev_ts = ts;
        out.varint(count as u64);
    }
    out.varint(run_ids.len() as u64);
    for (run_len, proj_id) in run_ids {
        out.varint(run_len as u64);
        out.varint(proj_id as u64);
    }
    out.varint(committed.leap_indices.len() as u64);
    for &leap_idx in &committed.leap_indices {
        out.varint(leap_idx as u64);
    }
    Some(())
}

/// Wymaga trzymania `DISK_LOCK`. Pod blokadą plikową scala wpisy z dysku (żeby krótkotrwałe CLI
/// nie nadpisało rozgrzanej historii serwera ani nietknięte lokalne wpisy nie cofnęły nowszych)
/// i atomowo podmienia `jsonl-records.bin`.
fn write_persisted_locked(store: &Arc<Store>) -> std::io::Result<()> {
    let Some(path) = cache_path() else {
        return Ok(());
    };
    let _flock = lock_cache_file()?;

    // Po `clear()` ten store jest już nieaktualny — nie nadpisujemy świeższego stanu.
    let current = STORE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        .is_some_and(|current| Arc::ptr_eq(current, store));
    if !current {
        return Ok(());
    }

    let live_index = lock(&INDEX)
        .clone()
        .filter(|idx| idx.projects_key == store.projects_key);
    let live_paths: Option<HashSet<&Path>> = live_index
        .as_ref()
        .map(|idx| idx.files.iter().map(|f| f.path.as_path()).collect());

    let mut merged: HashMap<PathBuf, Parsed> =
        load_persisted(store.projects_key, &store.prog_dirs)
            .map(|disk_slots| {
                disk_slots
                    .into_iter()
                    .filter_map(|(p, slot)| Some((p, lock(&slot).clone()?)))
                    .collect()
            })
            .unwrap_or_default();

    let local_slots: Vec<(PathBuf, Slot)> = lock(&store.slots)
        .iter()
        .map(|(p, slot)| (p.clone(), slot.clone()))
        .collect();
    let mut dirty_slots: Vec<(Slot, FileIdentity, u64)> = Vec::new();
    for (p, slot) in local_slots {
        let parsed = lock(&slot).clone();
        if let Some(parsed) = parsed
            && (parsed.dirty || !merged.contains_key(&p))
        {
            if parsed.dirty {
                dirty_slots.push((slot, parsed.id, parsed.offset));
            }
            merged.insert(p, parsed);
        }
    }

    let mut body = Writer {
        bytes: Vec::with_capacity(merged.len() * 128),
        strings: HashMap::new(),
    };
    let mut written = 0u32;
    for (file_path, parsed) in &merged {
        // Wpisy spoza obecnego filtra zachowujemy, o ile plik istnieje na dysku.
        let exists = match &live_paths {
            Some(set) if set.contains(file_path.as_path()) => true,
            _ => file_path.exists(),
        };
        if exists && write_file(&mut body, file_path, parsed).is_some() {
            written = match written.checked_add(1) {
                Some(n) => n,
                None => return Ok(()),
            };
        }
    }
    let Ok(table_len) = u32::try_from(body.strings.len()) else {
        return Ok(());
    };
    let mut table: Vec<(&Arc<str>, u32)> = body.strings.iter().map(|(s, i)| (s, *i)).collect();
    table.sort_by_key(|(_, index)| *index);
    let mut out = Writer {
        bytes: Vec::with_capacity(body.bytes.len() + 2048),
        strings: HashMap::new(),
    };
    out.bytes.extend_from_slice(MAGIC);
    out.u32(FORMAT);
    out.u64(parser_key());
    out.u64(store.projects_key);
    out.u32(table_len);
    for (string, _) in table {
        out.blob(string.as_bytes());
    }
    out.u32(written);
    out.bytes.extend_from_slice(&body.bytes);

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("bin.{}.tmp", std::process::id()));
    fs::write(&tmp, &out.bytes)?;
    fs::rename(&tmp, &path)?;
    for (slot, saved_id, saved_offset) in dirty_slots {
        if let Some(parsed) = lock(&slot).as_mut()
            && parsed.id == saved_id
            && parsed.offset == saved_offset
        {
            parsed.dirty = false;
        }
    }
    Ok(())
}

struct Reader<'a> {
    bytes: &'a [u8],
}

impl<'a> Reader<'a> {
    fn take(&mut self, len: usize) -> Option<&'a [u8]> {
        if len > self.bytes.len() {
            return None;
        }
        let (head, rest) = self.bytes.split_at(len);
        self.bytes = rest;
        Some(head)
    }
    fn u8(&mut self) -> Option<u8> {
        Some(self.take(1)?[0])
    }
    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }
    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    fn i64(&mut self) -> Option<i64> {
        Some(i64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }
    #[inline]
    fn varint(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        loop {
            let b = self.u8()?;
            if shift == 63 && b > 1 {
                return None;
            }
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
            if shift >= 64 {
                return None;
            }
        }
    }
    #[inline]
    fn svarint(&mut self) -> Option<i64> {
        Some(zigzag_decode(self.varint()?))
    }
    fn blob(&mut self) -> Option<&'a [u8]> {
        let len = usize::try_from(self.varint()?).ok()?;
        self.take(len)
    }
    fn time(&mut self) -> Option<Option<SystemTime>> {
        Some(match self.u8()? {
            0 => None,
            1 => {
                let secs = self.u64()?;
                let nanos = self.u32()?;
                if nanos >= 1_000_000_000 {
                    return None;
                }
                Some(UNIX_EPOCH.checked_add(Duration::new(secs, nanos))?)
            }
            _ => return None,
        })
    }
}

fn load_persisted(
    projects_key: u64,
    prog_dirs: &Arc<HashSet<OsString>>,
) -> Option<HashMap<PathBuf, Slot>> {
    let bytes = fs::read(cache_path()?).ok()?;
    let mut input = Reader { bytes: &bytes };
    if input.take(MAGIC.len())? != MAGIC
        || input.u32()? != FORMAT
        || input.u64()? != parser_key()
        || input.u64()? != projects_key
    {
        return None;
    }
    let strings_count = input.u32()? as usize;
    if strings_count > input.bytes.len() {
        return None;
    }
    let mut strings = Vec::with_capacity(strings_count);
    for _ in 0..strings_count {
        strings.push(Arc::<str>::from(std::str::from_utf8(input.blob()?).ok()?));
    }
    let string = |index: u32| strings.get(index as usize).cloned();
    let file_count = input.u32()? as usize;
    // Minimalny wpis pliku ma co najmniej 53 bajty (pola stałe + varinty).
    if file_count > input.bytes.len() / 53 {
        return None;
    }
    let mut slots = HashMap::with_capacity(file_count);
    for _ in 0..file_count {
        let path = PathBuf::from(std::ffi::OsString::from_vec(input.blob()?.to_vec()));
        let dev = input.u64()?;
        let ino = input.u64()?;
        let len = input.u64()?;
        let modified = input.time()?;
        let ctime = input.i64()?;
        let ctime_nsec = input.i64()?;
        let offset = input.u64()?;
        let tail_check = input.blob()?.to_vec();
        if tail_check.len() > TAIL_CHECK || (tail_check.len() as u64) > offset {
            return None;
        }
        let default_project = string(u32::try_from(input.varint()?).ok()?)?;
        let cwd_project = match u32::try_from(input.varint()?).ok()? {
            u32::MAX => None,
            index => Some(string(index)?),
        };
        let flags = input.u8()?;
        let parser = FileParser::from_persisted(
            default_project,
            flags & 1 != 0,
            flags & 2 != 0,
            cwd_project,
            flags & 4 != 0,
            flags & 8 != 0,
            Arc::clone(prog_dirs),
        );
        let count = usize::try_from(input.varint()?).ok()?;
        if count > input.bytes.len() / 2 {
            return None;
        }
        let mut timestamps = Vec::with_capacity(count);
        let mut counts = Vec::with_capacity(count);
        let mut prev_ts = 0i64;
        let mut max_ts: Option<i64> = None;
        for _ in 0..count {
            let delta = input.svarint()?;
            prev_ts = prev_ts.checked_add(delta)?;
            DateTime::from_timestamp(prev_ts, 0)?;
            max_ts = Some(max_ts.map_or(prev_ts, |cur| cur.max(prev_ts)));
            let c = u32::try_from(input.varint()?).ok()?;
            timestamps.push(prev_ts);
            counts.push(c);
        }
        let runs_count = usize::try_from(input.varint()?).ok()?;
        if runs_count > input.bytes.len() / 2 {
            return None;
        }
        let mut runs = Vec::with_capacity(runs_count);
        let mut sum_runs = 0usize;
        for _ in 0..runs_count {
            let run_len = u32::try_from(input.varint()?).ok()?;
            let project = string(u32::try_from(input.varint()?).ok()?)?;
            sum_runs = sum_runs.checked_add(run_len as usize)?;
            runs.push((run_len, project));
        }
        if sum_runs != count {
            return None;
        }
        let leap_count = usize::try_from(input.varint()?).ok()?;
        if leap_count > count || leap_count > input.bytes.len() {
            return None;
        }
        let mut leap_indices = Vec::with_capacity(leap_count);
        let mut prev_leap: Option<u32> = None;
        for _ in 0..leap_count {
            let leap_idx = u32::try_from(input.varint()?).ok()?;
            if (leap_idx as usize) >= count || prev_leap.is_some_and(|p| leap_idx <= p) {
                return None;
            }
            DateTime::from_timestamp(timestamps[leap_idx as usize], 1_000_000_000)?;
            prev_leap = Some(leap_idx);
            leap_indices.push(leap_idx);
        }
        let parsed = Parsed {
            id: FileIdentity {
                dev,
                ino,
                len,
                modified,
                ctime,
                ctime_nsec,
            },
            offset,
            tail_check,
            hidden: parser.is_t3_metadata_session,
            dirty: false,
            parser,
            committed: Arc::new(CompactRecords {
                timestamps,
                counts,
                runs,
                leap_indices,
                max_ts,
            }),
            pending: None,
        };
        slots.insert(path, Arc::new(Mutex::new(Some(parsed))));
    }
    if !input.bytes.is_empty() {
        return None;
    }
    Some(slots)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_records_collapse_same_second_and_zigzag_roundtrips() {
        for v in [0i64, 1, -1, 63, -64, 64, -65, 1_765_000_000, -1_765_000_000, i64::MAX / 2, i64::MIN / 2] {
            let mut w = Writer {
                bytes: Vec::new(),
                strings: HashMap::new(),
            };
            w.svarint(v);
            let mut r = Reader { bytes: &w.bytes };
            assert_eq!(r.svarint(), Some(v));
        }

        let proj: Arc<str> = Arc::from("-home-jarek-Programowanie-demo");
        let ts = DateTime::from_timestamp(1_765_000_000, 0).unwrap().naive_utc();
        let mut c = CompactRecords::default();
        for _ in 0..4 {
            c.push(TimestampRecord {
                timestamp: ts,
                project: proj.clone(),
                is_codex: false,
                count: 1,
            });
        }
        assert_eq!(c.timestamps.len(), 1);
        assert_eq!(c.counts, vec![4]);
        assert_eq!(c.runs.len(), 1);
        assert_eq!(c.runs[0].0, 1);

        // Sekunda przestępna zachowuje nsec=1_000_000_000 (czas trwania 23:55:00 -> 23:59:60 = 300s)
        let start = jsonl::parse_timestamp("2016-12-31T23:55:00Z").unwrap();
        let leap = jsonl::parse_timestamp("2016-12-31T23:59:60Z").unwrap();
        let mut lc = CompactRecords::default();
        lc.push(TimestampRecord {
            timestamp: start,
            project: proj.clone(),
            is_codex: false,
            count: 1,
        });
        lc.push(TimestampRecord {
            timestamp: leap,
            project: proj.clone(),
            is_codex: false,
            count: 1,
        });
        let snap = Snapshot {
            committed: Arc::new(lc),
            pending: None,
            is_codex: false,
            hidden: false,
            incomplete: false,
        };
        let mut out = Vec::new();
        snap.push_counted_into(&Config::default(), None, &mut out);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1].timestamp, leap);
        assert_eq!((out[1].timestamp - out[0].timestamp).num_seconds(), 300);
    }
}
