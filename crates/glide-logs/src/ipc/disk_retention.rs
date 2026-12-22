use std::fs;
use std::path::PathBuf;

use glide_log_ipc::{RetentionConfig, StorageStats, crash_bundle_dirs, logs_dir};

use super::disk_bundles::scan_bundles_in_dirs;

const RETENTION_FILE: &str = "retention.json";

fn retention_fallback_path() -> Option<PathBuf> {
    logs_dir().map(|dir| dir.join(RETENTION_FILE))
}

pub(super) fn read_retention_fallback() -> RetentionConfig {
    let Some(path) = retention_fallback_path() else {
        return RetentionConfig::default();
    };
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub(super) fn write_retention_fallback(config: &RetentionConfig) -> Result<(), String> {
    let path = retention_fallback_path().ok_or_else(|| String::from("cannot determine XDG_STATE_HOME"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("failed to create logs state dir: {err}"))?;
    }
    let json = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    fs::write(&path, json).map_err(|err| format!("failed to save retention config: {err}"))
}

pub(super) fn compute_stats_fallback() -> StorageStats {
    let mut stats = StorageStats::default();
    if let Some(dir) = logs_dir()
        && let Ok(entries) = fs::read_dir(&dir)
    {
        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(meta) = fs::metadata(&path)
                && meta.is_file()
            {
                let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
                if ext.eq_ignore_ascii_case("db")
                    || ext.eq_ignore_ascii_case("db-wal")
                    || ext.eq_ignore_ascii_case("db-shm")
                {
                    stats.db_bytes += meta.len();
                } else if ext.eq_ignore_ascii_case("gz")
                    || ext.eq_ignore_ascii_case("jsonl")
                    || ext.eq_ignore_ascii_case("log")
                {
                    stats.archive_bytes += meta.len();
                    stats.archive_count += 1;
                }
            }
        }
    }
    let bundles = scan_bundles_in_dirs(&crash_bundle_dirs());
    stats.crash_bundle_count = bundles.len() as u64;
    stats.crash_bundle_bytes = bundles.iter().map(|b| b.total_bytes).sum();
    stats.total_bytes = stats.db_bytes + stats.archive_bytes + stats.crash_bundle_bytes;
    stats
}
