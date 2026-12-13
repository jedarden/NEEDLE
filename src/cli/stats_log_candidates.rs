//! Candidate discovery for `needle stats`.
//!
//! The file sink writes dated filenames directly under the log root. Older
//! stores may also group logs by `YYYY-MM-DD/` or `YYYY/MM/DD/`. Only a valid
//! date in one of those positions proves that an entire directory is outside
//! the requested window. Other directory names are traversed, and files with
//! undated or malformed names retain the telemetry reader's per-event filter.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use chrono::{DateTime, NaiveDate, Utc};

use crate::telemetry;

/// Return log candidates that could contain events in the requested window.
/// Date pruning happens before a directory's contents or a file are opened.
pub(super) fn in_window(
    log_dir: &Path,
    since: Option<DateTime<Utc>>,
    until: Option<DateTime<Utc>>,
) -> Result<Vec<PathBuf>> {
    if !log_dir.is_dir() {
        return Ok(Vec::new());
    }

    let mut pending = vec![(log_dir.to_path_buf(), PathBuf::new())];
    let mut files = Vec::new();
    while let Some((dir, relative)) = pending.pop() {
        // The shared telemetry reader handles filename dates, compression
        // twins, and undated filenames within each directory.
        files.extend(telemetry::log_files_in_window(&dir, since, until)?);

        for entry in std::fs::read_dir(&dir)
            .with_context(|| format!("cannot read log directory: {}", dir.display()))?
        {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let child_relative = relative.join(entry.file_name());
            if let Some(date) = directory_date(&child_relative) {
                if since.is_some_and(|cutoff| date < cutoff.date_naive())
                    || until.is_some_and(|ceiling| date > ceiling.date_naive())
                {
                    continue;
                }
            }
            pending.push((entry.path(), child_relative));
        }
    }
    files.sort();
    Ok(files)
}

/// Recognize the two supported UTC day directory layouts relative to the
/// configured log root. A malformed component is never evidence for pruning.
fn directory_date(relative: &Path) -> Option<NaiveDate> {
    let components: Vec<_> = relative
        .iter()
        .map(|part| part.to_str())
        .collect::<Option<_>>()?;
    match components.as_slice() {
        [day] if day.len() == 10 => {
            let bytes = day.as_bytes();
            if bytes[4] != b'-' || bytes[7] != b'-' {
                return None;
            }
            NaiveDate::parse_from_str(day, "%Y-%m-%d").ok()
        }
        [year, month, day]
            if year.len() == 4
                && month.len() == 2
                && day.len() == 2
                && [*year, *month, *day]
                    .iter()
                    .all(|part| part.bytes().all(|byte| byte.is_ascii_digit())) =>
        {
            NaiveDate::parse_from_str(&format!("{year}-{month}-{day}"), "%Y-%m-%d").ok()
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stats_directory_date_recognizes_only_supported_calendar_paths() {
        let parse = |path| directory_date(Path::new(path));
        let day = NaiveDate::from_ymd_opt(2026, 12, 12);
        assert_eq!(parse("2026-12-12"), day);
        assert_eq!(parse("2026/12/12"), day);
        for path in [
            "undated",
            "2026-13-12",
            "2026-12-32",
            "2026-1-2",
            "2026/12/32",
            "2026/1/2",
            "archive/2026-12-12",
        ] {
            assert_eq!(parse(path), None, "{path}");
        }
    }

    #[test]
    fn stats_window_prunes_old_directory_and_filename_before_open() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let old_day = root.join("2020-01-01");
        let old_split_day = root.join("2020/01/02");
        let current_day = root.join("2026-12-12");
        let undated = root.join("undated");
        for dir in [&old_day, &old_split_day, &current_day, &undated] {
            std::fs::create_dir_all(dir).unwrap();
        }

        // Opening either out-of-window directory as a log fails on read.
        std::fs::create_dir(old_day.join("old.jsonl")).unwrap();
        std::fs::create_dir(old_split_day.join("old.jsonl")).unwrap();
        // This is a regular file: a mistaken File::open fails with EACCES.
        let old_file = root.join("worker-session-2020-01-03.jsonl");
        std::fs::write(&old_file, "old\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&old_file, std::fs::Permissions::from_mode(0o000)).unwrap();

        let kept = current_day.join("current.jsonl");
        std::fs::write(&kept, "\n").unwrap();
        let undated_file = undated.join("malformed-2026-99-99.jsonl");
        std::fs::write(&undated_file, "\n").unwrap();

        let since: DateTime<Utc> = "2026-12-01T10:00:00Z".parse().unwrap();
        let files = in_window(root, Some(since), None).unwrap();
        assert_eq!(files, [kept, undated_file]);
        for file in files {
            telemetry::stream_log_file(&file, Some(since), None, |_| {}).unwrap();
        }
        std::fs::set_permissions(&old_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}
