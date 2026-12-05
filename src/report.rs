use chrono::{Datelike, Local, NaiveDate};
use colored::*;
use std::collections::HashMap;
use tabled::{
    Table, Tabled,
    settings::{Alignment, Modify, Style, object::Columns},
};

use crate::config::Config;
use crate::jsonl::ProjectHours;
use crate::schedule::ShiftType;

#[derive(Clone)]
pub struct DayReport {
    pub date: NaiveDate,
    pub hours: f64,
    pub shift_type: ShiftType,
    /// Gotowy opis zmiany z oknem pracy, np. "Normalny (<6 >15)" albo "B2B (<7 >15)".
    pub shift_desc: String,
    pub from_daily_summary: bool,
    pub projects: Vec<(String, f64)>,
}

pub fn print_full_report(
    daily: &HashMap<NaiveDate, f64>,
    projects: &HashMap<NaiveDate, HashMap<String, ProjectHours>>,
    config: &Config,
    month_filter: Option<&str>,
) {
    let today = Local::now().date_naive();

    let filtered_daily: HashMap<NaiveDate, f64> = if let Some(filter) = month_filter {
        daily
            .iter()
            .filter(|(date, _)| {
                let month_str = format!("{}-{:02}", date.year(), date.month());
                month_str == filter
            })
            .map(|(d, h)| (*d, *h))
            .collect()
    } else {
        // bez --month liczymy tylko bieżący rok
        daily
            .iter()
            .filter(|(date, _)| date.year() == today.year())
            .map(|(d, h)| (*d, *h))
            .collect()
    };

    let filtered_projects: HashMap<NaiveDate, HashMap<String, ProjectHours>> =
        if let Some(filter) = month_filter {
            projects
                .iter()
                .filter(|(date, _)| {
                    let month_str = format!("{}-{:02}", date.year(), date.month());
                    month_str == filter
                })
                .map(|(d, p)| (*d, p.clone()))
                .collect()
        } else {
            projects
                .iter()
                .filter(|(date, _)| date.year() == today.year())
                .map(|(d, p)| (*d, p.clone()))
                .collect()
        };

    let mut days: Vec<DayReport> = filtered_daily
        .iter()
        .filter(|(date, hours)| **hours > 0.0 || **date == today)
        .map(|(date, hours)| {
            let day_projects = filtered_projects
                .get(date)
                .map(|projs| {
                    let mut sorted: Vec<_> = projs
                        .iter()
                        .map(|(name, ph)| {
                            let normalized =
                                normalize_project_name(name, &config.projects.tracked_path);
                            let total = ph.weekday_hours + ph.weekend_hours;
                            (normalized, total)
                        })
                        .filter(|(name, _)| !config.projects.excluded_projects.contains(name))
                        .filter(|(_, total)| *total > 0.001)
                        .collect();
                    sorted.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap());
                    sorted
                })
                .unwrap_or_default();

            DayReport {
                date: *date,
                hours: *hours,
                shift_type: config.effective_shift(*date),
                shift_desc: shift_desc(*date, config),
                from_daily_summary: *date != today,
                projects: day_projects,
            }
        })
        .collect();

    days.sort_by_key(|d| d.date);

    let total_hours: f64 = filtered_daily.values().sum();

    if let Some(filter) = month_filter {
        println!(
            "{}",
            format!("💰 NADGODZINY ZA {}: {}", filter, format_hm(total_hours))
                .cyan()
                .bold()
        );
    } else {
        println!(
            "{}",
            format!(
                "💰 SUMA_NADGODZIN OD {}-01-01: {}",
                today.year(),
                format_hm(total_hours)
            )
            .cyan()
            .bold()
        );
    }
    println!();

    if !days.is_empty() {
        println!("{}", "📋 SZCZEGÓŁY DZIENNE:".cyan().bold());
        println!();
        print_daily_table(&days);
        println!();
    }

    if month_filter.is_none() {
        let current_month = format!("{}-{:02}", today.year(), today.month());
        let current_month_hours: f64 = filtered_daily
            .iter()
            .filter(|(d, _)| format!("{}-{:02}", d.year(), d.month()) == current_month)
            .map(|(_, h)| h)
            .sum();

        println!(
            "{}",
            format!(
                "💰 SUMA_NADGODZIN_BIEŻĄCY_MIESIĄC ({}): {}",
                current_month,
                format_hm(current_month_hours)
            )
            .cyan()
            .bold()
        );
        println!();

        print_monthly_stats(&filtered_daily);
        println!();

        print_summary_stats(&filtered_daily);
        println!();

        println!("{}", "🔍 ŹRÓDŁA DANYCH:".cyan().bold());
        println!("  💾 Dane z daily_summary (przetworzone)");
        println!("  📄 Dane z plików JSONL (bieżące)");
        println!();
    }

    print_project_tables(&filtered_daily, &filtered_projects, config, month_filter);
}

fn print_daily_table(days: &[DayReport]) {
    #[derive(Tabled)]
    struct DayRow {
        #[tabled(rename = "Data")]
        date: String,
        #[tabled(rename = "Godz.")]
        hours: String,
        #[tabled(rename = "Zmiana")]
        shift_type: String,
        #[tabled(rename = "Projekty")]
        projects: String,
    }

    let rows: Vec<DayRow> = days
        .iter()
        .map(|d| {
            let emoji = get_day_emoji(&d.shift_type);
            let source = if d.from_daily_summary { "💾" } else { "📄" };
            let date_str = format!("{} {} {}", emoji, d.date, source);

            let hours_str = format_hm(d.hours);
            let shift_str = d.shift_desc.clone();

            let projects_str = if d.projects.is_empty() {
                "—".to_string()
            } else {
                d.projects
                    .iter()
                    .map(|(name, hours)| format!("{} ({})", name, format_hm(*hours)))
                    .collect::<Vec<_>>()
                    .join(", ")
            };

            DayRow {
                date: date_str,
                hours: hours_str,
                shift_type: shift_str,
                projects: projects_str,
            }
        })
        .collect();

    let table = Table::new(rows)
        .with(Style::modern())
        .with(Modify::new(Columns::single(1)).with(Alignment::center()))
        .with(Modify::new(Columns::single(2)).with(Alignment::center()))
        .to_string();

    println!("{}", table);
}

fn print_monthly_stats(daily: &HashMap<NaiveDate, f64>) {
    println!("{}", "📊 STATYSTYKI MIESIĘCZNE:".cyan().bold());
    println!();

    let mut monthly: HashMap<String, f64> = HashMap::new();
    for (date, hours) in daily {
        let month_key = format!("{}-{:02}", date.year(), date.month());
        *monthly.entry(month_key).or_insert(0.0) += hours;
    }

    let mut months: Vec<_> = monthly.iter().collect();
    months.sort_by(|(a, _), (b, _)| a.cmp(b));

    for (month, hours) in months {
        let hours_str = format!(
            "{:.0}:{:02}h",
            hours.floor(),
            ((hours.fract() * 60.0).round() as i64)
        );
        let colored = if *hours > 0.0 {
            hours_str.red()
        } else {
            hours_str.green()
        };
        println!("  {}: {}", month, colored);
    }
}

fn print_summary_stats(daily: &HashMap<NaiveDate, f64>) {
    println!("{}", "📈 PODSUMOWANIE:".cyan().bold());

    let days_with_overtime = daily.values().filter(|h| **h > 0.0).count();
    let total_hours: f64 = daily.values().sum();
    let avg_hours = if days_with_overtime > 0 {
        total_hours / days_with_overtime as f64
    } else {
        0.0
    };

    let max_day = daily
        .iter()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
        .map(|(d, h)| (d, h));

    println!("  📅 Dni z nadgodzinami: {}", days_with_overtime);
    println!("  📈 Średnia dzienna: {}", format_hm(avg_hours));

    if let Some((date, hours)) = max_day {
        println!("  🔥 Największy dzień: {} ({})", date, format_hm(*hours));
    }
}

fn print_project_tables(
    _daily: &HashMap<NaiveDate, f64>,
    projects: &HashMap<NaiveDate, HashMap<String, ProjectHours>>,
    config: &Config,
    month_filter: Option<&str>,
) {
    // Wartosc: godziny plus kwota netto, liczona dniami stawka z `config.day_rate`.
    let mut monthly_projects: HashMap<String, HashMap<String, (ProjectHours, f64)>> =
        HashMap::new();
    let mut monthly_totals: HashMap<String, f64> = HashMap::new();
    let mut monthly_b2b: HashMap<String, bool> = HashMap::new();

    for (date, day_projects) in projects {
        let month_key = format!("{}-{:02}", date.year(), date.month());
        let month_entry = monthly_projects.entry(month_key.clone()).or_default();

        for (project, hours) in day_projects {
            let normalized = normalize_project_name(project, &config.projects.tracked_path);

            if config.projects.excluded_projects.contains(&normalized) {
                continue;
            }

            let proj_entry = month_entry.entry(normalized).or_default();
            proj_entry.0.weekday_hours += hours.weekday_hours;
            proj_entry.0.weekend_hours += hours.weekend_hours;

            let total_hours = hours.weekday_hours + hours.weekend_hours;
            proj_entry.1 += total_hours * config.day_rate(*date);
            *monthly_totals.entry(month_key.clone()).or_insert(0.0) += total_hours;
            if config.is_b2b(*date) {
                monthly_b2b.insert(month_key.clone(), true);
            }
        }
    }

    let mut months: Vec<_> = monthly_projects.keys().cloned().collect();
    months.sort();
    months.reverse();

    let months_to_show = if month_filter.is_some() { 1 } else { 3 };
    for month in months.iter().take(months_to_show) {
        let total = monthly_totals.get(month).copied().unwrap_or(0.0);
        if total <= 0.0 {
            continue;
        }

        println!(
            "{}",
            format!("📁 PROJEKTY - {} (nadgodzin: {}):", month, format_hm(total))
                .cyan()
                .bold()
        );
        println!();

        if let Some(month_projects) = monthly_projects.get(month) {
            #[derive(Tabled)]
            struct ProjectRow {
                #[tabled(rename = "Projekt")]
                project: String,
                #[tabled(rename = "Dzień")]
                weekday: String,
                #[tabled(rename = "Wknd")]
                weekend: String,
                #[tabled(rename = "Suma")]
                total: String,
                #[tabled(rename = "PLN")]
                pln: String,
            }

            let mut rows: Vec<ProjectRow> = month_projects
                .iter()
                .filter(|(_, (hours, _))| hours.weekday_hours + hours.weekend_hours > 0.001)
                .map(|(name, (hours, pln))| {
                    let total_h = hours.weekday_hours + hours.weekend_hours;
                    let pln = *pln;

                    ProjectRow {
                        project: name.clone(),
                        weekday: format_hm(hours.weekday_hours),
                        weekend: format_hm(hours.weekend_hours),
                        total: format_hm(total_h),
                        pln: format!("{:.0} PLN", pln),
                    }
                })
                .collect();

            rows.sort_by(|a, b| a.project.cmp(&b.project));

            let table = Table::new(rows)
                .with(Style::rounded())
                .with(Modify::new(Columns::new(1..=4)).with(Alignment::right()))
                .to_string();

            println!("{}", table);

            let total_pln: f64 = month_projects.values().map(|(_, pln)| pln).sum();

            if monthly_b2b.get(month).copied().unwrap_or(false) {
                // Miesiac zawiera dni B2B, wiec jedna stawka w stopce bylaby mylaca.
                println!("  💰 Wynagrodzenie: {:.0} PLN netto", total_pln);
            } else {
                println!(
                    "  💰 Wynagrodzenie: {:.0} PLN netto ({:.0} PLN/h dzień, {:.0} PLN/h weekend)",
                    total_pln,
                    config.overtime_rate_weekday(),
                    config.overtime_rate_weekend()
                );
            }
            println!();
        }
    }
}

pub fn normalize_project_name(raw_name: &str, tracked_path: &str) -> String {
    if raw_name.is_empty() {
        return "Inne".to_string();
    }

    let short = if raw_name.contains(tracked_path) {
        // Support both -home-jarx- (old) and -home-jarek- (new) path formats
        let mut name = raw_name.to_string();
        for prefix in &[
            format!("-home-jarx-{}-", tracked_path),
            format!("-home-jarek-{}-", tracked_path),
        ] {
            name = name.replace(prefix, "");
        }
        name.trim_matches('-').to_string()
    } else if !raw_name.starts_with("-home-") && raw_name != "unknown" && raw_name != "transcripts"
    {
        // Already a short project name (e.g. archived by an older version) — keep it.
        raw_name.to_string()
    } else {
        return "Inne".to_string();
    };

    // Sesje z worktree Claude'a (…-<projekt>--claude-worktrees-<id>) zbijamy do projektu głównego
    let name = short
        .split_once("--claude-worktrees-")
        .map(|(project, _)| project)
        .unwrap_or(&short)
        .replace('_', "-");
    if name.is_empty() {
        return "Inne".to_string();
    }
    let base = dirs::home_dir().map(|h| h.join(tracked_path));
    base.map(|b| resolve_worktree_root(&b, &name))
        .unwrap_or(name)
}

/// Katalog projektu, uwzględniając nazwę z Claude (`_` zamienione na `-`).
fn project_dir(base: &std::path::Path, name: &str) -> Option<std::path::PathBuf> {
    [name.to_string(), name.replace('-', "_")]
        .into_iter()
        .map(|n| base.join(n))
        .find(|p| p.is_dir())
}

/// Zbija worktree leżące obok repo (`Programowanie/farmaster2-int-ux`) do projektu
/// głównego. Rozpoznanie po pliku `.git` z linią `gitdir: …/<repo>/.git/worktrees/…`.
/// Skasowany worktree nie ma już `.git`, więc wtedy szukamy najdłuższego prefiksu
/// będącego istniejącym repo (`farmaster2-towary-refactor` → `farmaster2`).
pub fn resolve_worktree_root(base: &std::path::Path, name: &str) -> String {
    use std::os::unix::fs::MetadataExt;
    use std::sync::{LazyLock, RwLock};
    use std::time::SystemTime;

    #[derive(Clone, PartialEq, Eq)]
    enum MarkerStamp {
        Missing,
        Dir(u64, u64),
        File(u64, u64, u64, Option<SystemTime>, i64, i64),
    }

    fn stat_marker(base: &std::path::Path, name: &str) -> MarkerStamp {
        let Some(dir) = project_dir(base, name) else {
            return MarkerStamp::Missing;
        };
        let Ok(meta) = std::fs::metadata(dir.join(".git")) else {
            return MarkerStamp::Missing;
        };
        if meta.is_dir() {
            MarkerStamp::Dir(meta.dev(), meta.ino())
        } else {
            MarkerStamp::File(
                meta.dev(),
                meta.ino(),
                meta.len(),
                meta.modified().ok(),
                meta.ctime(),
                meta.ctime_nsec(),
            )
        }
    }

    type CacheMap = HashMap<(std::path::PathBuf, String), (MarkerStamp, String)>;
    static CACHE: LazyLock<RwLock<CacheMap>> = LazyLock::new(Default::default);

    let stamp = stat_marker(base, name);
    // Brakujący katalog (skasowany worktree) zależy od listy istniejących repo w `base`,
    // więc dla `Missing` liczymy bez cache; dla istniejących repo/worktree walidujemy po `stat(.git)`.
    if stamp == MarkerStamp::Missing {
        return resolve_worktree_root_uncached(base, name);
    }

    let key = (base.to_path_buf(), name.to_string());
    if let Some((cached_stamp, resolved)) = CACHE
        .read()
        .unwrap_or_else(|e| e.into_inner())
        .get(&key)
        .filter(|(s, _)| *s == stamp)
    {
        let _ = cached_stamp;
        return resolved.clone();
    }

    let resolved = resolve_worktree_root_uncached(base, name);
    let mut guard = CACHE.write().unwrap_or_else(|e| e.into_inner());
    if guard.len() >= 512 {
        guard.clear();
    }
    guard.insert(key, (stamp, resolved.clone()));
    resolved
}

fn resolve_worktree_root_uncached(base: &std::path::Path, name: &str) -> String {
    if let Some(dir) = project_dir(base, name) {
        let git_marker = dir.join(".git");
        if git_marker.is_dir() {
            return name.to_string();
        }
        if let Ok(content) = std::fs::read_to_string(&git_marker) {
            let root = content
                .trim()
                .strip_prefix("gitdir:")
                .map(str::trim)
                .and_then(|gitdir| gitdir.split_once("/.git/worktrees/"))
                .and_then(|(repo, _)| std::path::Path::new(repo).file_name())
                .map(|n| n.to_string_lossy().replace('_', "-"));
            if let Some(root) = root {
                return root;
            }
        }
        return name.to_string();
    }

    // ponytail: prefiks zamiast historii git; wystarcza, bo nazwy worktree to zawsze <repo>-<opis>
    let mut candidate = name;
    while let Some((prefix, _)) = candidate.rsplit_once('-') {
        if project_dir(base, prefix).map(|d| d.join(".git").is_dir()) == Some(true) {
            return prefix.to_string();
        }
        candidate = prefix;
    }
    name.to_string()
}

fn get_day_emoji(shift_type: &ShiftType) -> &'static str {
    match shift_type {
        ShiftType::Weekend => "🏠",
        ShiftType::SaturdayAfternoon => "📅",
        ShiftType::Afternoon => "🌆",
        ShiftType::Regular => "🏢",
    }
}

fn shift_type_name(shift_type: &ShiftType) -> String {
    match shift_type {
        ShiftType::Weekend => "Weekend".to_string(),
        ShiftType::SaturdayAfternoon => "Sobota".to_string(),
        ShiftType::Afternoon => "Popołudnie".to_string(),
        ShiftType::Regular => "Normalny".to_string(),
    }
}

/// Nazwa zmiany plus okno pracy wzięte z configu (uwzględnia B2B i nadpisania).
fn shift_desc(date: NaiveDate, config: &Config) -> String {
    let name = if config.is_b2b(date) {
        "B2B".to_string()
    } else {
        shift_type_name(&config.effective_shift(date))
    };
    let window = match config.effective_work_window(date) {
        Some(w) => format!(
            "<{} >{}",
            w.start.format("%-H").to_string(),
            w.end.format("%-H").to_string()
        ),
        None => "cały dzień".to_string(),
    };
    format!("{} ({})", name, window)
}

pub fn format_hm(hours: f64) -> String {
    let total_minutes = (hours * 60.0).round() as i64;
    let h = total_minutes / 60;
    let m = total_minutes.abs() % 60;
    format!("{}:{:02}", h, m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shift_desc_matches_old_labels_and_b2b() {
        let cfg = Config::default();
        assert_eq!(
            shift_desc(NaiveDate::from_ymd_opt(2025, 8, 4).unwrap(), &cfg),
            "Normalny (<6 >15)"
        );
        let b2b = Config {
            billing: crate::config::BillingConfig {
                b2b_from: Some(NaiveDate::from_ymd_opt(2026, 9, 2).unwrap()),
                ..Default::default()
            },
            ..Config::default()
        };
        assert_eq!(
            shift_desc(NaiveDate::from_ymd_opt(2026, 9, 3).unwrap(), &b2b),
            "B2B (<7 >15)"
        );
        assert_eq!(
            shift_desc(NaiveDate::from_ymd_opt(2026, 9, 5).unwrap(), &b2b),
            "B2B (cały dzień)"
        );
    }

    #[test]
    fn worktree_next_to_repo_resolves_to_main_project() {
        let base = std::env::temp_dir().join(format!("after15-wt-{}", std::process::id()));
        std::fs::create_dir_all(base.join("farmaster2/.git")).unwrap();
        std::fs::create_dir_all(base.join("farmaster2-int-ux")).unwrap();
        std::fs::write(
            base.join("farmaster2-int-ux/.git"),
            format!(
                "gitdir: {}/farmaster2/.git/worktrees/farmaster2-int-ux\n",
                base.display()
            ),
        )
        .unwrap();
        std::fs::create_dir_all(base.join("Natubay-sklep/.git")).unwrap();

        // żywy worktree → po pliku .git
        assert_eq!(
            resolve_worktree_root(&base, "farmaster2-int-ux"),
            "farmaster2"
        );
        // skasowany worktree → po prefiksie
        assert_eq!(
            resolve_worktree_root(&base, "farmaster2-towary-refactor"),
            "farmaster2"
        );
        // zwykłe repo zostaje sobą
        assert_eq!(resolve_worktree_root(&base, "farmaster2"), "farmaster2");
        assert_eq!(
            resolve_worktree_root(&base, "Natubay-sklep"),
            "Natubay-sklep"
        );
        // brak repo → bez zmian
        assert_eq!(
            resolve_worktree_root(&base, "Nieznany-projekt"),
            "Nieznany-projekt"
        );

        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn claude_worktree_sessions_collapse_into_main_project() {
        assert_eq!(
            normalize_project_name(
                "-home-jarek-Programowanie-farmaster2--claude-worktrees-awesome-leakey-d15f52",
                "Programowanie"
            ),
            "farmaster2"
        );
        assert_eq!(
            normalize_project_name(
                "-home-jarek-Programowanie-Eksozycja-apteki--claude-worktrees-busy-nightingale-5d15f8",
                "Programowanie"
            ),
            "Eksozycja-apteki"
        );
        assert_eq!(
            normalize_project_name("-home-jarek-Programowanie-farmaster2", "Programowanie"),
            "farmaster2"
        );
        assert_eq!(
            normalize_project_name("Eksozycja_apteki", "Programowanie"),
            "Eksozycja-apteki"
        );
    }
}
