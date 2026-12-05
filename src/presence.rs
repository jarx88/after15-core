//! Obecność przy komputerze: od `presence_from` liczą się tylko te minuty pracy
//! agentów, które leżą w oknie wokół promptu wpisanego przez człowieka w T3 Code.
//! Zadania z harmonogramu, delegacje i powiadomienia T3 zapisuje w bazie
//! z `createdBy: "agent"`, więc nie otwierają okna. W JSONL tej różnicy nie ma.

use chrono::{Duration, NaiveDateTime, TimeZone};
use chrono_tz::Europe::Warsaw;
use serde::{Deserialize, Serialize};
use std::borrow::Borrow;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use crate::config::Config;
use crate::jsonl::TimestampRecord;

/// Dyktowanie przed wysłaniem promptu.
const BEFORE_SECONDS: i64 = 5 * 60;
/// Czytanie wyniku po prompcie — tyle samo, co przerwa dzieląca sesje.
const AFTER_SECONDS: i64 = 30 * 60;
/// Jak często pytamy bazę T3 o nowe prompty (panel liczy dzień po dniu).
const MAX_AGE: std::time::Duration = std::time::Duration::from_secs(10);

/// Chwile (UTC) promptów wpisanych przez człowieka, posortowane.
#[derive(Debug, Default)]
pub struct Presence {
    prompts: Vec<NaiveDateTime>,
}

impl Presence {
    fn covers(&self, t: NaiveDateTime) -> bool {
        let first = self
            .prompts
            .partition_point(|p| *p < t - Duration::seconds(AFTER_SECONDS));
        self.prompts
            .get(first)
            .is_some_and(|p| *p <= t + Duration::seconds(BEFORE_SECONDS))
    }

    pub fn prompt_count(&self) -> usize {
        self.prompts.len()
    }
}

/// Odrzuca rekordy od `presence_from`, przy których nikt nie siedział.
/// Bez bazy T3 nic nie odrzuca — liczenie wraca do dawnych zasad.
pub(crate) fn retain_present<R: Borrow<TimestampRecord>>(records: &mut Vec<R>, config: &Config) {
    let Some(from) = config.presence_from else {
        return;
    };
    let Some(presence) = current() else {
        return;
    };
    let Some(from) = Warsaw
        .from_local_datetime(&from.and_hms_opt(0, 0, 0).unwrap())
        .earliest()
    else {
        return;
    };
    let from = from.naive_utc();
    filter(records, from, &presence);
}

fn filter<R: Borrow<TimestampRecord>>(records: &mut Vec<R>, from: NaiveDateTime, presence: &Presence) {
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

#[derive(Default)]
struct State {
    stored: Option<Stored>,
    checked: Option<Instant>,
    result: Option<Arc<Presence>>,
}

static STATE: Mutex<State> = Mutex::new(State {
    stored: None,
    checked: None,
    result: None,
});

fn t3_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|home| home.join(".t3/userdata/statev2.sqlite"))
}

/// Aktualne prompty; `None`, gdy bazy T3 nie da się odczytać.
pub fn current() -> Option<Arc<Presence>> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if state.checked.is_some_and(|checked| checked.elapsed() < MAX_AGE) {
        return state.result.clone();
    }
    state.checked = Some(Instant::now());
    let path = crate::archive::data_file("presence.json");
    let stored = state.stored.get_or_insert_with(|| {
        path.as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    });
    state.result = match fetch_new(stored) {
        Ok(changed) => {
            if let (true, Some(path)) = (changed, &path) {
                save(path, stored);
            }
            Some(Arc::new(Presence {
                prompts: stored
                    .prompts
                    .iter()
                    .filter_map(|s| chrono::DateTime::from_timestamp(*s, 0))
                    .map(|t| t.naive_utc())
                    .collect(),
            }))
        }
        Err(error) => {
            eprintln!("after15: brak bazy T3 ({error}) — liczę bez filtra obecności");
            None
        }
    };
    state.result.clone()
}

/// Dociąga prompty z wierszy nowszych niż `last_rowid`; `true` = stan do zapisu.
fn fetch_new(stored: &mut Stored) -> Result<bool, String> {
    let path = t3_db_path().ok_or("brak katalogu domowego")?;
    let db = rusqlite::Connection::open_with_flags(
        &path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let max_rowid: i64 = db
        .query_row(
            "SELECT coalesce(max(rowid), 0) FROM orchestration_v2_projection_messages",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())?;
    // Baza odtworzona od zera: przechodzimy ją całą, zapisane prompty zostają.
    if max_rowid < stored.last_rowid {
        stored.last_rowid = 0;
    }
    if max_rowid == stored.last_rowid {
        return Ok(false);
    }
    let mut query = db
        .prepare(
            "SELECT created_at FROM orchestration_v2_projection_messages
             WHERE rowid > ?1 AND rowid <= ?2 AND role = 'user'
               AND json_extract(payload_json, '$.createdBy') = 'user'",
        )
        .map_err(|e| e.to_string())?;
    let rows = query
        .query_map([stored.last_rowid, max_rowid], |row| row.get::<_, String>(0))
        .map_err(|e| e.to_string())?;
    for created_at in rows {
        let created_at = created_at.map_err(|e| e.to_string())?;
        if let Some(t) = crate::jsonl::parse_timestamp(&created_at) {
            stored.prompts.push(t.and_utc().timestamp());
        }
    }
    stored.prompts.sort_unstable();
    stored.prompts.dedup();
    stored.last_rowid = max_rowid;
    Ok(true)
}

fn save(path: &std::path::Path, stored: &Stored) {
    let temporary = path.with_extension("json.tmp");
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
        }
    }

    #[test]
    fn keeps_only_records_around_human_prompts() {
        let presence = Presence {
            prompts: vec![at(6, 20), at(8, 0)],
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
}
