use chrono::{Datelike, Local, NaiveDate};
use fs2::FileExt;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, RwLock};
use std::time::SystemTime;

use crate::jsonl::ProjectHours;

pub fn round2(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

#[derive(Serialize, Deserialize, Default, PartialEq)]
pub struct DailySummaryFile {
    #[serde(default)]
    pub version: u32,
    #[serde(default)]
    pub days: BTreeMap<String, DayEntry>,
    #[serde(default)]
    pub months: BTreeMap<String, MonthEntry>,
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct DayEntry {
    pub hours: f64,
    #[serde(default)]
    pub formatted: String,
    #[serde(default)]
    pub shift: String,
    #[serde(default)]
    pub processed: bool,
    #[serde(default, skip_serializing_if = "is_false")]
    pub manual_override: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub projects: Option<BTreeMap<String, ProjectHoursEntry>>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub excluded_sessions: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

fn is_false(v: &bool) -> bool {
    !*v
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct ProjectHoursEntry {
    #[serde(default)]
    pub weekday_hours: f64,
    #[serde(default)]
    pub weekend_hours: f64,
    #[serde(default, skip_serializing_if = "is_zero")]
    pub regular_hours: f64,
}

fn is_zero(v: &f64) -> bool {
    *v == 0.0
}

#[derive(Serialize, Deserialize, Clone, Default, PartialEq)]
pub struct MonthEntry {
    pub total_hours: f64,
    pub formatted: String,
}

fn get_summary_path() -> Option<PathBuf> {
    dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".local/share")))
        .map(|p| p.join("claude-overtime/daily_summary.json"))
}

pub fn lock_archive() -> Option<File> {
    let lock_path = get_summary_path()?.with_extension("json.lock");
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    file.lock_exclusive().ok()?;
    Some(file)
}

pub(crate) fn data_file(name: &str) -> Option<PathBuf> {
    dirs::data_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".local/share")))
        .map(|p| p.join("claude-overtime").join(name))
}

/// Znacznik dnia ostatniej dobowej archiwizacji. Wspólny dla paska Claude
/// (`--statusline`) i pętli serwisu web, żeby nie robić tego dwa razy dziennie.
pub fn needs_daily_archive() -> bool {
    let Some(marker) = data_file(".statusline_last_archive") else {
        return true;
    };
    let today = Local::now().format("%Y-%m-%d").to_string();
    fs::read_to_string(&marker)
        .map(|content| content.trim() != today)
        .unwrap_or(true)
}

pub fn lock_daily_automation() -> Option<File> {
    let lock_path = data_file(".daily_automation.lock")?;
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(&lock_path)
        .ok()?;
    file.try_lock_exclusive().ok()?;
    Some(file)
}

pub fn mark_daily_archive_done() {
    if let Some(marker) = data_file(".statusline_last_archive") {
        if let Some(parent) = marker.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let today = Local::now().format("%Y-%m-%d").to_string();
        let _ = fs::write(&marker, &today);
    }
}

pub fn try_lock_archive() -> Option<File> {
    let lock_path = get_summary_path()?.with_extension("json.lock");
    if let Some(parent) = lock_path.parent() {
        fs::create_dir_all(parent).ok()?;
    }
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .open(lock_path)
        .ok()?;
    file.try_lock_exclusive().ok()?;
    Some(file)
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    path: PathBuf,
    ino: u64,
    len: u64,
    modified: Option<SystemTime>,
    ctime: i64,
    ctime_nsec: i64,
}

impl FileStamp {
    fn from_path(path: PathBuf, meta: &fs::Metadata) -> Self {
        FileStamp {
            path,
            ino: meta.ino(),
            len: meta.len(),
            modified: meta.modified().ok(),
            ctime: meta.ctime(),
            ctime_nsec: meta.ctime_nsec(),
        }
    }
}

type CachedSummary = (FileStamp, Arc<DailySummaryFile>);
static SUMMARY_CACHE: LazyLock<RwLock<Option<CachedSummary>>> = LazyLock::new(Default::default);

/// Wersja z cache w pamięci (kluczowana po `stat`: inode + rozmiar + mtime + ctime).
/// Unika ponownego parsowania 150+ KB JSON przy każdym kliknięciu w panelu web.
pub fn load_summary_cached() -> Result<Arc<DailySummaryFile>, String> {
    let Some(path) = get_summary_path() else {
        return Ok(Arc::new(DailySummaryFile::default()));
    };
    let meta = match fs::metadata(&path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(Arc::new(DailySummaryFile {
                version: 2,
                days: BTreeMap::new(),
                months: BTreeMap::new(),
            }));
        }
        Err(e) => {
            return Err(format!(
                "Nie można odczytać daily_summary.json ({}): {}",
                path.display(),
                e
            ));
        }
    };
    let stamp = FileStamp::from_path(path, &meta);
    if let Some((cached_stamp, summary)) = SUMMARY_CACHE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .as_ref()
        && *cached_stamp == stamp
    {
        return Ok(Arc::clone(summary));
    }
    let parsed = Arc::new(load_summary_checked()?);
    *SUMMARY_CACHE.write().unwrap_or_else(|e| e.into_inner()) =
        Some((stamp, Arc::clone(&parsed)));
    Ok(parsed)
}

pub fn invalidate_summary_cache() {
    *SUMMARY_CACHE.write().unwrap_or_else(|e| e.into_inner()) = None;
}

pub fn load_summary() -> DailySummaryFile {
    load_summary_checked().unwrap_or_else(|e| {
        eprintln!("[BŁĄD] {}", e);
        std::process::exit(1);
    })
}

pub fn load_summary_checked() -> Result<DailySummaryFile, String> {
    let Some(path) = get_summary_path() else {
        return Ok(DailySummaryFile::default());
    };

    if !path.exists() {
        return Ok(DailySummaryFile {
            version: 2,
            days: BTreeMap::new(),
            months: BTreeMap::new(),
        });
    }

    let content = fs::read_to_string(&path).map_err(|e| {
        format!(
            "Nie można odczytać daily_summary.json ({}): {}",
            path.display(),
            e
        )
    })?;

    if content.trim().is_empty() {
        return Ok(DailySummaryFile {
            version: 2,
            days: BTreeMap::new(),
            months: BTreeMap::new(),
        });
    }

    serde_json::from_str(&content).map_err(|e| {
        format!(
            "Nie można sparsować daily_summary.json ({}): {}",
            path.display(),
            e
        )
    })
}

pub fn day_entry(
    date: NaiveDate,
    hours: f64,
    projects: Option<&HashMap<String, ProjectHours>>,
    manual_override: bool,
    config: &crate::config::Config,
) -> DayEntry {
    DayEntry {
        hours: round2(hours),
        formatted: format_hm(hours),
        shift: config.shift_label(date),
        processed: true,
        manual_override,
        projects: projects.map(|projects| {
            projects
                .iter()
                .map(|(name, hours)| {
                    (
                        name.clone(),
                        ProjectHoursEntry {
                            weekday_hours: round2(hours.weekday_hours),
                            weekend_hours: round2(hours.weekend_hours),
                            regular_hours: round2(hours.regular_hours),
                        },
                    )
                })
                .collect()
        }),
        excluded_sessions: Vec::new(),
        note: None,
    }
}

pub fn force_backup() -> Result<PathBuf, String> {
    let Some(path) = get_summary_path() else {
        return Err("Cannot find data dir".to_string());
    };
    if !path.exists() {
        return Err("Plik daily_summary.json nie istnieje".to_string());
    }
    let bak_dir = path.parent().unwrap().join("backups");
    fs::create_dir_all(&bak_dir)
        .map_err(|e| format!("Nie można utworzyć katalogu backupów: {}", e))?;

    let now = Local::now().format("%Y-%m-%d_%H%M%S").to_string();
    let bak_path = bak_dir.join(format!("daily_summary.{}.json", now));
    fs::copy(&path, &bak_path)
        .map_err(|e| format!("Nie można skopiować do {}: {}", bak_path.display(), e))?;

    backup_to_config(&path);

    Ok(bak_path)
}

const MAX_OVERTIME_PER_DAY: f64 = 24.0;

pub fn summary_file_exists() -> bool {
    get_summary_path().is_some_and(|p| p.exists())
}

pub fn validate_summary(summary: &DailySummaryFile) -> Result<(), String> {
    for (date_str, entry) in &summary.days {
        if entry.hours > MAX_OVERTIME_PER_DAY {
            return Err(format!(
                "Odmowa zapisu: {} ma {:.2}h nadgodzin (max {}h/dzień)",
                date_str, entry.hours, MAX_OVERTIME_PER_DAY
            ));
        }
    }
    Ok(())
}

pub fn save_summary(summary: &DailySummaryFile) -> Result<(), String> {
    validate_summary(summary)?;

    let Some(path) = get_summary_path() else {
        return Err("Cannot find data dir".to_string());
    };

    if path.exists() {
        let content = fs::read_to_string(&path)
            .map_err(|e| format!("Nie można odczytać {}: {}", path.display(), e))?;
        if !content.trim().is_empty() {
            let existing: DailySummaryFile = serde_json::from_str(&content)
                .map_err(|e| format!("Nie można sparsować {}: {}", path.display(), e))?;
            if summary.days.len() < existing.days.len() {
                return Err(format!(
                    "Odmowa zapisu: nowe archiwum ma mniej dni ({} < {})",
                    summary.days.len(),
                    existing.days.len()
                ));
            }
        }
    }

    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    if path.exists() {
        let now = Local::now().format("%Y-%m-%d_%H%M%S").to_string();
        let bak_dir = path.parent().unwrap().join("backups");
        fs::create_dir_all(&bak_dir).map_err(|e| {
            format!(
                "Nie można utworzyć katalogu backupów {}: {}",
                bak_dir.display(),
                e
            )
        })?;
        let bak_path = bak_dir.join(format!("daily_summary.{}.json", now));
        fs::copy(&path, &bak_path).map_err(|e| {
            format!(
                "Nie można utworzyć kopii zapasowej {}: {}",
                bak_path.display(),
                e
            )
        })?;
        cleanup_old_backups(&bak_dir, 14);

        backup_to_config(&path);
    }

    let tmp_path = path.with_extension("json.tmp");
    let content = serde_json::to_string_pretty(summary).map_err(|e| e.to_string())?;

    fs::write(&tmp_path, &content).map_err(|e| e.to_string())?;
    fs::rename(&tmp_path, &path).map_err(|e| e.to_string())?;
    invalidate_summary_cache();

    Ok(())
}

fn backup_to_config(source: &std::path::Path) {
    let config_backup = dirs::config_dir()
        .or_else(|| dirs::home_dir().map(|p| p.join(".config")))
        .map(|p| p.join("after15/daily_summary.backup.json"));

    if let Some(backup_path) = config_backup {
        if let Some(parent) = backup_path.parent() {
            if let Err(e) = fs::create_dir_all(parent) {
                eprintln!(
                    "[WARN] Nie można utworzyć katalogu config backup {}: {}",
                    parent.display(),
                    e
                );
                return;
            }
        }
        if let Err(e) = fs::copy(source, &backup_path) {
            eprintln!(
                "[WARN] Backup do {} nie powiódł się: {}",
                backup_path.display(),
                e
            );
        }
    }
}

fn cleanup_old_backups(dir: &std::path::Path, keep: usize) {
    let mut backups: Vec<_> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("daily_summary.")
                && e.file_name().to_string_lossy().ends_with(".json")
        })
        .collect();

    if backups.len() <= keep {
        return;
    }

    backups.sort_by_key(|e| e.file_name().to_string_lossy().to_string());
    let to_remove = backups.len() - keep;
    for entry in backups.into_iter().take(to_remove) {
        if let Err(e) = fs::remove_file(entry.path()) {
            eprintln!(
                "[WARN] Nie można usunąć starego backupu {}: {}",
                entry.path().display(),
                e
            );
        }
    }
}

pub fn format_hm(hours: f64) -> String {
    let total_minutes = (hours * 60.0).round() as i64;
    let h = total_minutes / 60;
    let m = total_minutes.abs() % 60;
    format!("{}:{:02}", h, m)
}

pub fn recalc_months(summary: &mut DailySummaryFile) {
    let mut monthly_totals: BTreeMap<String, f64> = BTreeMap::new();
    for (date_str, entry) in &summary.days {
        if let Ok(date) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") {
            let month_key = format!("{}-{:02}", date.year(), date.month());
            *monthly_totals.entry(month_key).or_insert(0.0) += entry.hours;
        }
    }

    summary.months.clear();
    for (month, total) in monthly_totals {
        summary.months.insert(
            month,
            MonthEntry {
                total_hours: round2(total),
                formatted: format_hm(total),
            },
        );
    }
}

pub fn session_exclusions() -> Vec<(NaiveDate, String)> {
    let summary = load_summary_cached().unwrap_or_else(|e| {
        eprintln!("[BŁĄD] {}", e);
        std::process::exit(1);
    });
    summary
        .days
        .iter()
        .flat_map(|(key, day)| {
            let date = NaiveDate::parse_from_str(key, "%Y-%m-%d").ok();
            day.excluded_sessions
                .iter()
                .filter_map(move |key| date.map(|date| (date, key.clone())))
        })
        .collect()
}

pub fn archive_overtime(
    daily_hours: &HashMap<NaiveDate, f64>,
    daily_projects: &HashMap<NaiveDate, HashMap<String, ProjectHours>>,
    config: &crate::config::Config,
    debug: bool,
) {
    let _lock = lock_archive();
    let today = Local::now().date_naive();
    let mut summary = load_summary();
    summary.version = 2;

    let mut updated_count = 0;

    for (date, hours) in daily_hours {
        if *date == today {
            continue;
        }

        let date_str = date.format("%Y-%m-%d").to_string();
        let existing = summary.days.get(&date_str);

        let should_update = match existing {
            None => true,
            Some(entry) if entry.manual_override => false,
            Some(entry) => !entry.processed || entry.hours == 0.0 || !entry.excluded_sessions.is_empty(),
        };

        if !should_update {
            continue;
        }

        let projects_entry = daily_projects.get(date).map(|projs| {
            projs
                .iter()
                .map(|(name, hours)| {
                    (
                        name.clone(),
                        ProjectHoursEntry {
                            weekday_hours: round2(hours.weekday_hours),
                            weekend_hours: round2(hours.weekend_hours),
                            regular_hours: round2(hours.regular_hours),
                        },
                    )
                })
                .collect()
        });

        let entry = DayEntry {
            hours: round2(*hours),
            formatted: format_hm(*hours),
            shift: config.shift_label(*date),
            processed: true,
            manual_override: false,
            projects: projects_entry,
            note: existing.and_then(|entry| entry.note.clone()),
            excluded_sessions: existing
                .map(|entry| entry.excluded_sessions.clone())
                .unwrap_or_default(),
            ..Default::default()
        };

        summary.days.insert(date_str.clone(), entry);
        updated_count += 1;

        if debug {
            eprintln!("[DEBUG] Archived {}: {}h", date_str, format_hm(*hours));
        }
    }

    recalc_months(&mut summary);

    if updated_count > 0 {
        if let Err(e) = save_summary(&summary) {
            eprintln!("[ERROR] Failed to save daily_summary.json: {}", e);
        } else if debug {
            eprintln!(
                "[DEBUG] Saved {} updated days to daily_summary.json",
                updated_count
            );
        }
    }
}

#[cfg(test)]
mod recalc_tests {
    use super::*;

    #[test]
    fn recalc_months_sums_days_per_month() {
        let mut s = DailySummaryFile::default();
        s.days.insert(
            "2026-05-10".to_string(),
            DayEntry {
                hours: 2.0,
                formatted: "2:00".into(),
                shift: "regular".into(),
                processed: true,
                manual_override: false,
                projects: None,
                ..Default::default()
            },
        );
        s.days.insert(
            "2026-05-11".to_string(),
            DayEntry {
                hours: 1.5,
                formatted: "1:30".into(),
                shift: "regular".into(),
                processed: true,
                manual_override: false,
                projects: None,
                ..Default::default()
            },
        );
        s.days.insert(
            "2026-04-01".to_string(),
            DayEntry {
                hours: 3.0,
                formatted: "3:00".into(),
                shift: "regular".into(),
                processed: true,
                manual_override: false,
                projects: None,
                ..Default::default()
            },
        );
        recalc_months(&mut s);
        assert!((s.months.get("2026-05").unwrap().total_hours - 3.5).abs() < 1e-9);
        assert!((s.months.get("2026-04").unwrap().total_hours - 3.0).abs() < 1e-9);
        assert_eq!(s.months.get("2026-05").unwrap().formatted, "3:30");
    }
}
