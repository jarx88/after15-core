# AFTER15 - PROJECT KNOWLEDGE BASE

**Generated:** 2026-02-02
**Commit:** f039639
**Branch:** main

## OVERVIEW

Rust CLI tool calculating overtime hours from Claude Code session logs. Parses JSONL session data, applies shift-based overtime rules (21-day rotating schedule), generates terminal/PDF reports with Polish UI.

## STRUCTURE

```
after15-core/
├── src/
│   ├── main.rs        # CLI entry (clap), orchestrates all modules
│   ├── config.rs      # Loads ~/.config/after15/config.json
│   ├── schedule.rs    # Shift types: Regular/Afternoon/Weekend/SaturdayAfternoon
│   ├── overtime.rs    # Core calculation: which hours = overtime
│   ├── jsonl.rs       # Parses Claude Code JSONL, builds sessions
│   ├── report.rs      # Terminal tables (tabled crate), colored output
│   ├── archive.rs     # Persists to ~/.local/share/claude-overtime/
│   └── pdf.rs         # PDF generation (printpdf, Liberation fonts)
├── Cargo.toml         # Dependencies, release profile (opt-level=3, thin LTO, strip)
└── Cargo.lock         # Pinned versions
```

## WHERE TO LOOK

| Task | Location | Notes |
|------|----------|-------|
| Add CLI flag | `main.rs:15-33` | clap derive macro, `Cli` struct |
| Change shift hours | `schedule.rs:68-84` | `get_regular_work_window()` |
| Modify overtime logic | `overtime.rs:50-77` | `calculate_overtime_for_day()` |
| Parse new JSONL fields | `jsonl.rs:24-39` | `JsonlEntry`, `ToolInput` structs |
| Change report format | `report.rs:130-170` | `print_daily_table()` |
| Modify PDF layout | `pdf.rs:33-369` | `generate_pdf()`, constants at top |
| Add config option | `config.rs:4-45` | Add to `SalaryConfig` or `ProjectsConfig` |

## CODE MAP

| Symbol | Type | Location | Role |
|--------|------|----------|------|
| `Cli` | struct | main.rs:18 | CLI argument definition |
| `ShiftType` | enum | schedule.rs:41 | Regular/Afternoon/Weekend/SaturdayAfternoon |
| `Session` | struct | jsonl.rs:12 | Parsed work session with project counts |
| `ProjectHours` | struct | jsonl.rs:61 | weekday_hours + weekend_hours |
| `Config` | struct | config.rs:39 | salary + projects configuration |
| `DayReport` | struct | report.rs:13 | Single day's overtime data |

## CONVENTIONS

### Shift Schedule (Hardcoded)
- **21-day cycle** starting 2025-07-28
- Regular: 6:00-15:00 (Mon-Fri)
- Afternoon: 15:00-21:00 (during afternoon week)
- Saturday (afternoon week): 8:00-14:00
- Weekend: all hours = overtime

### B2B regime (from 2026-09-02)
- `config.json` → `billing`: `b2b_from`, `hourly_net` (140), `git_author_email` (git@jarx.pl), `work_start`/`work_end` (07:00–15:00)
- From `b2b_from` the shift cycle is ignored: Mon–Fri window is `work_start..work_end` (day job, unpaid), everything else + whole weekends = B2B at flat `hourly_net`
- `work_window_overrides` for a specific date still win over the B2B window (sick day, leave); `shift_overrides` are ignored on B2B days
- Since the B2B change, a rebuild writes pre-cutover labels via `shift_label`, which honours `shift_overrides` (earlier code wrote the raw cycle label); only the label moves, hours stay the same
- Archive `shift` label for those days is `"b2b"`; days before keep the old cycle and old salary-derived rates (settled as employee overtime) — never change how their hours or money are computed
- Always go through `Config::effective_shift/effective_work_window/shift_label/day_rate/git_author_for`, never `schedule::get_shift_type` directly
- Git collection filters `--author=<git_author_email>` only on B2B days; before cutover no filter
- `GET /api/invoice/{YYYY-MM}` → PDF „Załącznik do faktury": B2B hours × rate per repo + monthly AI summary per repo (cache key `invoice:{month}:{project}` in `git_summaries.json`)

### Session Detection
- **30-min gap** = new session (`SESSION_GAP_SECONDS = 1800`)
- **5-min minimum** session duration (`MIN_SESSION_SECONDS = 300`)

### Project Extraction
- Extracts from file paths containing `/Programowanie/` OR `/.t3/worktrees/<projekt>/<worktree>/`
- t3 worktree sessions (`~/.claude/projects/-home-jarek--t3-worktrees-<projekt>-t3code-<hash>/`) are mapped to the same project pool as `~/Programowanie/<projekt>/` — godziny się sumują
- Worktree case is gated on `~/Programowanie/<projekt>/` existing (strict — side-projekty spoza `Programowanie` nie są liczone)
- Underscore fallback: session dir encodes `_` → `-`, więc `Eksozycja-apteki` w session dir matchuje `~/Programowanie/Eksozycja_apteki/`
- Format: `-home-jarx-Programowanie-{project_name}`

### Data Paths
- Config: `~/.config/after15/config.json`
- Archive: `~/.local/share/claude-overtime/daily_summary.json`
- Source: `~/.claude/projects/` and `~/.claude/transcripts/`

## ANTI-PATTERNS

- **NO** mocking file system in tests - pure function tests only
- **NO** changing shift cycle without updating `schedule.rs` constants
- **NO** non-Liberation fonts in PDF (must be installed: `fonts-liberation`)

## UNIQUE STYLES

- **Polish UI**: All user-facing text in Polish (CLI output, PDF, errors)
- **English code**: Variable names, comments, module names in English
- **Warsaw timezone**: All time calculations use `chrono_tz::Europe::Warsaw`
- **Inline tests**: `#[cfg(test)] mod tests` in schedule.rs, overtime.rs, jsonl.rs

## COMMANDS

```bash
# Build
cargo build --release

# Run
./target/release/after15                    # Full report
./target/release/after15 --statusline       # Compact: "icon today/month"
./target/release/after15 --month 2026-01    # Filter by month
./target/release/after15 --explain 2026-01-15  # Debug specific date
./target/release/after15 --pdf              # Generate PDF report
./target/release/after15 --edit             # Interactive TUI: edit daily hours (sets manual_override)
./target/release/after15 --debug            # Verbose output

# Test
cargo test

# Lint (if clippy installed)
cargo clippy -- -D warnings
```

## NOTES

- **Edition 2024 in Cargo.toml** - may need update to "2021" for older rustc
- **No CI/CD** - manual build/test workflow
- **Unit & integration tests** covering schedule, overtime, jsonl, jsonl_cache, presence, pdf, report, tui, and web modules
- **Release profile**: optimized for speed (opt-level=3, thin LTO, strip)
