//! Obecność przy komputerze: od `presence_from` liczą się tylko te minuty pracy
//! agentów, które leżą w oknie wokół promptu wpisanego przez człowieka w T3 Code.
//! Zadania z harmonogramu, delegacje i powiadomienia T3 zapisuje w bazie
//! z `createdBy: "agent"`, więc nie otwierają okna. W JSONL tej różnicy nie ma.

use chrono::TimeZone;
#[cfg(test)]
use chrono::NaiveDateTime;
use chrono_tz::Europe::Warsaw;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::Config;
use crate::jsonl::TimestampRecord;

/// Dyktowanie przed wysłaniem promptu.
pub(crate) const BEFORE_SECONDS: i64 = 5 * 60;
/// Czytanie wyniku po prompcie — tyle samo, co przerwa dzieląca sesje.
pub(crate) const AFTER_SECONDS: i64 = 30 * 60;
/// Jak często pytamy bazę T3 o nowe prompty (pętla tła odświeża co 15s, więc kliknięcia zawsze trafiają w cache).
const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(20);

/// Chwile (sekundy epoki UTC) promptów wpisanych przez człowieka, posortowane.
#[derive(Debug, Default)]
pub struct Presence {
    prompts_secs: Vec<i64>,
}

impl Presence {
    #[inline]
    pub(crate) fn covers_secs(&self, ts_sec: i64) -> bool {
        let min_p = ts_sec - AFTER_SECONDS;
        let first = self.prompts_secs.partition_point(|&p| p < min_p);
        self.prompts_secs
            .get(first)
            .is_some_and(|&p| p <= ts_sec + BEFORE_SECONDS)
    }

    #[cfg(test)]
    #[inline]
    fn covers(&self, t: NaiveDateTime) -> bool {
        self.covers_secs(t.and_utc().timestamp())
    }

    pub fn prompt_count(&self) -> usize {
        self.prompts_secs.len()
    }

    /// Odcisk promptów mogących wpłynąć na rekordy z zakresu `[lo_sec, hi_sec]` (sekundy UTC).
    pub(crate) fn fingerprint_for_range(&self, lo_sec: i64, hi_sec: i64) -> u64 {
        if hi_sec < lo_sec {
            return 0;
        }
        let start_idx = self.prompts_secs.partition_point(|&p| p < lo_sec);
        let end_idx = self.prompts_secs.partition_point(|&p| p <= hi_sec);
        let slice = &self.prompts_secs[start_idx..end_idx];
        let mut hasher = DefaultHasher::new();
        slice.hash(&mut hasher);
        hasher.finish()
    }
}

/// Zwraca `(od_kiedy_utc_secs, Presence)` gdy filtr obecności jest aktywny dla `config`.
pub(crate) fn active_filter(config: &Config) -> Option<(i64, Arc<Presence>)> {
    let from = config.presence_from?;
    let presence = current()?;
    let from_dt = Warsaw
        .from_local_datetime(&from.and_hms_opt(0, 0, 0).unwrap())
        .earliest()?;
    Some((from_dt.timestamp(), presence))
}

/// Odrzuca rekordy od `presence_from`, przy których nikt nie siedział.
/// Bez bazy T3 nic nie odrzuca — liczenie wraca do dawnych zasad.
pub(crate) fn retain_present<R: Borrow<TimestampRecord>>(records: &mut Vec<R>, config: &Config) {
    let Some((from_sec, presence)) = active_filter(config) else {
        return;
    };
    records.retain(|record| {
        let sec = record.borrow().timestamp.and_utc().timestamp();
        sec < from_sec || presence.covers_secs(sec)
    });
}

#[cfg(test)]
fn filter<R: Borrow<TimestampRecord>>(
    records: &mut Vec<R>,
    from: NaiveDateTime,
    presence: &Presence,
) {
    records.retain(|record| {
        let t = record.borrow().timestamp;
        t < from || presence.covers(t)
    });
}

/// Prompty zapisane lokalnie, żeby usunięcie wątku w T3 nie zerowało starych dni.
#[derive(Default, Serialize, Deserialize)]
struct Stored {
    last_rowid: i64,
    /// Sekundy epoki UTC.
    prompts: Vec<i64>,
}

struct CachedConn {
    path: PathBuf,
    ino: u64,
    conn: rusqlite::Connection,
}

#[derive(Default)]
struct State {
    home: Option<PathBuf>,
    stored: Option<Stored>,
    stored_loaded: bool,
    checked: Option<Instant>,
    result: Option<Arc<Presence>>,
    db: Option<CachedConn>,
}

static STATE: Mutex<State> = Mutex::new(State {
    home: None,
    stored: None,
    stored_loaded: false,
    checked: None,
    result: None,
    db: None,
});

fn t3_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".t3/userdata/statev2.sqlite"))
}

/// Aktualne prompty; `None`, gdy bazy T3 nie da się odczytać.
pub fn current() -> Option<Arc<Presence>> {
    current_with_max_age(MAX_AGE)
}

/// Wymusza lub ogranicza wiek sprawdzenia bazy T3.
pub fn current_with_max_age(max_age: std::time::Duration) -> Option<Arc<Presence>> {
    let home = dirs::home_dir();
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    // Izolacja dla testów zmieniających `HOME`.
    if state.home != home {
        state.home = home;
        state.stored = None;
        state.stored_loaded = false;
        state.checked = None;
        state.result = None;
        state.db = None;
    }
    if state
        .checked
        .is_some_and(|checked| checked.elapsed() < max_age)
    {
        return state.result.clone();
    }
    state.checked = Some(Instant::now());
    let path = crate::archive::data_file("presence.json");
    if state.stored.is_none() {
        let loaded: Option<Stored> = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok());
        state.stored_loaded = loaded.is_some();
        state.stored = Some(loaded.unwrap_or_default());
    }
    let State {
        stored,
        stored_loaded,
        result,
        db,
        ..
    } = &mut *state;
    let stored = stored.as_mut().unwrap();
    match fetch_new(db, stored) {
        Ok(changed) => {
            *stored_loaded = true;
            if changed || result.is_none() {
                if let (true, Some(path)) = (changed, &path) {
                    save(path, stored);
                }
                *result = Some(Arc::new(Presence {
                    prompts_secs: stored.prompts.clone(),
                }));
            }
        }
        Err(error) => {
            // Po błędzie upuszczamy połączenie, żeby kolejna próba otworzyła świeże.
            *db = None;
            let db_exists = t3_db_path().is_some_and(|p| p.exists());
            if db_exists && (result.is_some() || *stored_loaded) {
                // Baza istnieje, ale chwilowo zwróciła błąd (np. zajęty WAL) — zachowujemy ostatni
                // znany snapshot (także poprawnie wczytany pusty `presence.json`) zamiast wyłączać filtr.
                if result.is_none() {
                    *result = Some(Arc::new(Presence {
                        prompts_secs: stored.prompts.clone(),
                    }));
                }
                eprintln!(
                    "after15: chwilowy błąd bazy T3 ({error}) — używam zapisanego snapshotu obecności"
                );
            } else {
                eprintln!("after15: brak bazy T3 ({error}) — liczę bez filtra obecności");
                *result = None;
            }
        }
    }
    state.result.clone()
}

fn open_t3_db(cache: &mut Option<CachedConn>) -> Result<&rusqlite::Connection, String> {
    let path = t3_db_path().ok_or("brak katalogu domowego")?;
    let ino = std::fs::metadata(&path)
        .map_err(|e| e.to_string())?
        .ino();
    let reuse = cache
        .as_ref()
        .is_some_and(|c| c.path == path && c.ino == ino);
    if !reuse {
        let conn = rusqlite::Connection::open_with_flags(
            &path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| e.to_string())?;
        *cache = Some(CachedConn { path, ino, conn });
    }
    Ok(&cache.as_ref().unwrap().conn)
}

/// Dociąga prompty z wierszy nowszych niż `last_rowid`; `true` = stan do zapisu.
fn fetch_new(db_cache: &mut Option<CachedConn>, stored: &mut Stored) -> Result<bool, String> {
    let db = open_t3_db(db_cache)?;
    fetch_new_from_conn(db, stored)
}

fn fetch_new_from_conn(db: &rusqlite::Connection, stored: &mut Stored) -> Result<bool, String> {
    let max_rowid: i64 = db
        .query_row(
            "SELECT coalesce(max(rowid), 0) FROM orchestration_v2_projection_messages",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    // Baza odtworzona od zera: przechodzimy ją całą, zapisane prompty zostają.
    let start_rowid = if max_rowid < stored.last_rowid {
        0
    } else {
        stored.last_rowid
    };
    if max_rowid == start_rowid {
        if start_rowid != stored.last_rowid {
            stored.last_rowid = start_rowid;
            return Ok(true);
        }
        return Ok(false);
    }
    let mut query = db
        .prepare_cached(
            "SELECT created_at FROM orchestration_v2_projection_messages
             WHERE rowid > ?1 AND rowid <= ?2 AND role = 'user'
               AND json_extract(payload_json, '$.createdBy') = 'user'",
        )
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([start_rowid, max_rowid], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    let mut added = Vec::new();
    for created_at in rows {
        let created_at = created_at.map_err(|e| e.to_string())?;
        if let Some(t) = crate::jsonl::parse_timestamp(&created_at) {
            added.push(t.and_utc().timestamp());
        }
    }
    stored.prompts.extend(added);
    stored.prompts.sort_unstable();
    stored.prompts.dedup();
    stored.last_rowid = max_rowid;
    Ok(true)
}

fn save(path: &std::path::Path, stored: &Stored) {
    let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let Ok(content) = serde_json::to_string(stored) else {
        return;
    };
    if std::fs::write(&temporary, content).is_ok() {
        let _ = std::fs::rename(&temporary, path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn at(h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    fn record(t: NaiveDateTime) -> TimestampRecord {
        TimestampRecord {
            timestamp: t,
            project: Arc::from("p"),
            is_codex: false,
            count: 1,
        }
    }

    #[test]
    fn keeps_only_records_around_human_prompts() {
        let presence = Presence {
            prompts_secs: vec![
                at(6, 20).and_utc().timestamp(),
                at(8, 0).and_utc().timestamp(),
            ],
        };
        let times = [
            at(0, 10),  // nocny przebieg z harmonogramu
            at(6, 16),  // dyktowanie przed promptem
            at(6, 50),  // 30 min po prompcie
            at(6, 51),  // agent pracuje dalej bez nadzoru
            at(7, 56),  // przed kolejnym promptem
            at(8, 30),
            at(9, 0),
        ];
        let mut records: Vec<_> = times.iter().map(|t| record(*t)).collect();
        filter(&mut records, at(0, 0), &presence);
        let kept: Vec<_> = records.iter().map(|r| r.timestamp).collect();
        assert_eq!(kept, vec![at(6, 16), at(6, 50), at(7, 56), at(8, 30)]);
    }

    #[test]
    fn days_before_presence_from_stay_unfiltered() {
        let presence = Presence::default();
        let mut records = vec![record(at(0, 10)), record(at(12, 0))];
        filter(&mut records, at(6, 0), &presence);
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].timestamp, at(0, 10));
    }

    #[test]
    fn fingerprint_for_range_isolates_history_and_catches_midnight_prompts() {
        let old_day = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        let next_day = NaiveDate::from_ymd_opt(2026, 11, 11).unwrap();
        let today = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let lo = NaiveDate::from_ymd_opt(2026, 10, 1)
            .unwrap()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            - AFTER_SECONDS;
        let hi_old = next_day
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .timestamp()
            + 2 * 86_400;

        let p_old = old_day.and_hms_opt(10, 0, 0).unwrap().and_utc().timestamp();
        let p_after_midnight = next_day.and_hms_opt(0, 14, 0).unwrap().and_utc().timestamp();
        let p_today = today.and_hms_opt(15, 0, 0).unwrap().and_utc().timestamp();

        let base = Presence {
            prompts_secs: vec![p_old],
        };
        let with_today = Presence {
            prompts_secs: vec![p_old, p_today],
        };
        let with_midnight = Presence {
            prompts_secs: vec![p_old, p_after_midnight],
        };
        // Dzisiejszy prompt nie zmienia odcisku starego dnia
        assert_eq!(
            base.fingerprint_for_range(lo, hi_old),
            with_today.fingerprint_for_range(lo, hi_old)
        );
        // Prompt po północy (00:14 następnego dnia) ZMIENIA odcisk poprzedniego dnia
        assert_ne!(
            base.fingerprint_for_range(lo, hi_old),
            with_midnight.fingerprint_for_range(lo, hi_old)
        );
        // Zakres pusty (hi < lo) daje zawsze 0
        assert_eq!(with_today.fingerprint_for_range(lo, lo - 1), 0);
    }

    #[test]
    fn fetch_new_keeps_stored_untouched_on_mid_batch_error() {
        let db = rusqlite::Connection::open_in_memory().unwrap();
        db.execute_batch(
            "CREATE TABLE orchestration_v2_projection_messages (
                created_at BLOB,
                role TEXT,
                payload_json TEXT
            );
            INSERT INTO orchestration_v2_projection_messages VALUES
                ('2026-12-04T09:00:00Z', 'user', '{\"createdBy\":\"user\"}'),
                (X'deadbeef', 'user', '{\"createdBy\":\"user\"}');",
        )
        .unwrap();
        let initial_ts = at(10, 0).and_utc().timestamp();
        let mut stored = Stored {
            last_rowid: 5,
            prompts: vec![initial_ts],
        };
        assert!(fetch_new_from_conn(&db, &mut stored).is_err());
        assert_eq!(stored.prompts, vec![initial_ts]);
        assert_eq!(stored.last_rowid, 5);
    }
}
