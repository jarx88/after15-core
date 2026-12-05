pub mod archive;
pub mod config;
pub mod jsonl;
pub mod jsonl_cache;
pub mod overtime;
pub mod pdf;
pub mod presence;
pub mod report;
pub mod schedule;
pub mod telegram;
pub mod tui;
pub mod web;

use chrono::{Datelike, NaiveDate};
use serde::Serialize;
use std::collections::HashMap;

#[derive(Debug, Serialize)]
pub struct RebuildStats {
    pub updated: usize,
    pub changed: usize,
    pub saved: bool,
    pub total_days: usize,
}

/// `recent_days = Some(n)` przelicza tylko ostatnie n dni (przez przyrostowy cache
/// JSONL — czyta jedynie dopisane bajty); `None` = pełne przeliczenie bez wczytywania
/// starego zapisu cache z dysku.
pub fn rebuild_archive(
    config: &config::Config,
    debug: bool,
    recent_days: Option<i64>,
) -> Result<RebuildStats, String> {
    let today = chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Warsaw)
        .date_naive();
    let cutoff = recent_days.map(|d| today - chrono::Duration::days(d));
    let _ = presence::current_with_max_age(std::time::Duration::ZERO);
    let index = jsonl_cache::index_for(config, std::time::Duration::ZERO);
    let fresh = if recent_days.is_some() {
        jsonl_cache::load_overtime_cached(&index, cutoff, None, config, debug)
    } else {
        jsonl_cache::load_overtime_fresh(&index, None, None, config, debug)
    };
    let archive_existed = archive::summary_file_exists();
    let mut summary = archive::load_summary_checked()?;
    let had_existing_days = !summary.days.is_empty();
    let version_changed = summary.version != 2;
    let months_before = summary.months.clone();

    let mut updated = 0;
    let mut changed = 0;
    for (date, hours) in &fresh.hours {
        // Dni sprzed cutoffu mają w oknie tylko część plików — nie nadpisujemy
        // ich niepełną wartością.
        if cutoff.is_some_and(|c| *date < c) {
            continue;
        }
        let key = date.format("%Y-%m-%d").to_string();
        if summary
            .days
            .get(&key)
            .is_some_and(|day| day.manual_override)
        {
            continue;
        }
        // Notes survive a rebuild even though the entry is rewritten.
        let note = summary.days.get(&key).and_then(|day| day.note.clone());
        let mut entry = archive::day_entry(*date, *hours, fresh.projects.get(date), false, config);
        entry.note = note;
        entry.excluded_sessions = summary
            .days
            .get(&key)
            .map(|day| day.excluded_sessions.clone())
            .unwrap_or_default();
        if summary.days.get(&key) != Some(&entry) {
            changed += 1;
        }
        summary.days.insert(key, entry);
        updated += 1;
    }

    summary.version = 2;
    archive::recalc_months(&mut summary);
    archive::validate_summary(&summary)?;

    let should_save =
        !archive_existed || changed > 0 || version_changed || summary.months != months_before;
    if should_save {
        if had_existing_days && archive_existed {
            archive::force_backup()?;
        }
        archive::save_summary(&summary)?;
    }
    Ok(RebuildStats {
        updated,
        changed,
        saved: should_save,
        total_days: summary.days.len(),
    })
}

/// Podsumowania zbiorcze liczymy tylko za bieżący rok — starsze miesiące
/// zostają w archiwum i w widoku miesięcznym, ale nie wchodzą do sum i średnich.
pub fn current_year() -> i32 {
    chrono::Utc::now()
        .with_timezone(&chrono_tz::Europe::Warsaw)
        .date_naive()
        .year()
}

#[derive(Clone)]
pub struct ProjectTotal {
    pub name: String,
    pub hours: jsonl::ProjectHours,
    pub first_seen: NaiveDate,
    pub last_seen: NaiveDate,
    /// Kwota netto liczona dniami: stawka z `day_rate(date)` razy godziny dodatkowe tego dnia.
    pub amount_pln: f64,
    /// Godziny dodatkowe z dni po przejsciu na B2B.
    pub b2b_hours: f64,
    pub b2b_pln: f64,
}

pub fn calculate_project_totals(
    daily_projects: &HashMap<NaiveDate, HashMap<String, jsonl::ProjectHours>>,
    config: &config::Config,
    full: bool,
    year: Option<i32>,
) -> Vec<ProjectTotal> {
    let mut totals: HashMap<String, ProjectTotal> = HashMap::new();
    for (date, projects) in daily_projects {
        if year.is_some_and(|year| date.year() != year) {
            continue;
        }
        for (raw_name, hours) in projects {
            let name = report::normalize_project_name(raw_name, &config.projects.tracked_path);
            if config.projects.excluded_projects.contains(&name) {
                continue;
            }
            let value = hours.weekday_hours
                + hours.weekend_hours
                + if full { hours.regular_hours } else { 0.0 };
            if value < 0.0001 {
                continue;
            }
            let total = totals.entry(name.clone()).or_insert_with(|| ProjectTotal {
                name,
                hours: jsonl::ProjectHours::default(),
                first_seen: *date,
                last_seen: *date,
                amount_pln: 0.0,
                b2b_hours: 0.0,
                b2b_pln: 0.0,
            });
            total.hours.weekday_hours += hours.weekday_hours;
            total.hours.weekend_hours += hours.weekend_hours;
            total.hours.regular_hours += hours.regular_hours;
            let extra = hours.weekday_hours + hours.weekend_hours;
            let pln = extra * config.day_rate(*date);
            total.amount_pln += pln;
            if config.is_b2b(*date) {
                total.b2b_hours += extra;
                total.b2b_pln += pln;
            }
            total.first_seen = total.first_seen.min(*date);
            total.last_seen = total.last_seen.max(*date);
        }
    }
    let mut totals: Vec<_> = totals.into_values().collect();
    totals.sort_by(|a, b| {
        let value = |p: &ProjectTotal| {
            p.hours.weekday_hours
                + p.hours.weekend_hours
                + if full { p.hours.regular_hours } else { 0.0 }
        };
        value(b).total_cmp(&value(a))
    });
    totals
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn day_projects(
        entries: &[(NaiveDate, f64, f64)],
    ) -> HashMap<NaiveDate, HashMap<String, jsonl::ProjectHours>> {
        let mut out: HashMap<NaiveDate, HashMap<String, jsonl::ProjectHours>> = HashMap::new();
        for (date, weekday, weekend) in entries {
            out.entry(*date).or_default().insert(
                "proj".to_string(),
                jsonl::ProjectHours {
                    weekday_hours: *weekday,
                    weekend_hours: *weekend,
                    ..Default::default()
                },
            );
        }
        out
    }

    #[test]
    fn lifetime_totals_include_prior_year_and_do_not_bill_regular_hours() {
        let year = current_year();
        let previous = NaiveDate::from_ymd_opt(year - 1, 12, 15).unwrap();
        let current = NaiveDate::from_ymd_opt(year, 9, 3).unwrap();
        let cfg = config::Config {
            billing: config::BillingConfig {
                b2b_from: Some(NaiveDate::from_ymd_opt(year, 9, 2).unwrap()),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut data = day_projects(&[(previous, 2.0, 0.0), (current, 3.0, 0.0)]);
        data.get_mut(&previous)
            .unwrap()
            .get_mut("proj")
            .unwrap()
            .regular_hours = 8.0;
        let lifetime = calculate_project_totals(&data, &cfg, false, None);
        let full = calculate_project_totals(&data, &cfg, true, None);
        let annual = calculate_project_totals(&data, &cfg, false, Some(year));
        assert_eq!(lifetime.len(), 1);
        assert_eq!(lifetime[0].first_seen, previous);
        assert_eq!(lifetime[0].hours.weekday_hours, 5.0);
        assert_eq!(full[0].hours.regular_hours, 8.0);
        assert_eq!(
            lifetime[0].amount_pln,
            2.0 * cfg.day_rate(previous) + 3.0 * cfg.day_rate(current)
        );
        assert_eq!(lifetime[0].amount_pln, full[0].amount_pln);
        assert_eq!(lifetime[0].b2b_pln, 420.0);
        assert_eq!(annual[0].hours.weekday_hours, 3.0);
        assert_eq!(annual[0].amount_pln, 420.0);
    }

    #[test]
    fn amount_pln_uses_per_day_rate_across_cutover() {
        let cfg = config::Config {
            billing: config::BillingConfig {
                b2b_from: Some(NaiveDate::from_ymd_opt(2026, 9, 2).unwrap()),
                ..Default::default()
            },
            ..config::Config::default()
        };
        let before = NaiveDate::from_ymd_opt(2026, 9, 1).unwrap();
        let after = NaiveDate::from_ymd_opt(2026, 9, 2).unwrap();
        let data = day_projects(&[(before, 2.0, 0.0), (after, 3.0, 0.0)]);

        let totals = calculate_project_totals(&data, &cfg, false, Some(current_year()));
        assert_eq!(totals.len(), 1);
        let expected = 2.0 * cfg.overtime_rate_weekday() + 3.0 * 140.0;
        assert!((totals[0].amount_pln - expected).abs() < 1e-6);
        assert!((totals[0].b2b_hours - 3.0).abs() < 1e-9);
    }

    #[test]
    fn amount_pln_before_cutover_matches_old_month_level_math() {
        let cfg = config::Config::default();
        let weekday = NaiveDate::from_ymd_opt(2026, 8, 27).unwrap();
        let weekend = NaiveDate::from_ymd_opt(2026, 8, 29).unwrap();
        let data = day_projects(&[(weekday, 2.0, 0.0), (weekend, 0.0, 4.0)]);

        let totals = calculate_project_totals(&data, &cfg, false, Some(current_year()));
        let expected = 2.0 * cfg.overtime_rate_weekday() + 4.0 * cfg.overtime_rate_weekend();
        assert!((totals[0].amount_pln - expected).abs() < 1e-6);
        assert_eq!(totals[0].b2b_hours, 0.0);
    }
}
