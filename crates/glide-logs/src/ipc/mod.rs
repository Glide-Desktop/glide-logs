mod disk_bundles;
mod disk_logs;
mod disk_retention;
mod stream;

use std::time::Duration;

use glide_log_ipc::{
    CrashBundleDetail, CrashBundleSummary, LogEntry, LogLevel, LogQuery, LogRequest, LogResponse, RetentionConfig,
    SessionInfo, StorageStats, crash_bundle_dirs, exchange_at, is_valid_bundle_id, socket_path, state_dir,
};

use disk_bundles::{read_bundle_detail_from_dirs, scan_bundles_in_dirs};
use disk_logs::read_logs_from_dir;
use disk_retention::{compute_stats_fallback, read_retention_fallback, write_retention_fallback};
pub use stream::{StreamEvent, TailFilter, stream_logs};

const RPC_TIMEOUT: Duration = Duration::from_secs(4);
const FALLBACK_MAX_BUNDLE_FILE_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone)]
pub struct LogsSnapshot {
    pub entries: Vec<LogEntry>,
    pub from_daemon: bool,
}

#[derive(Debug, Clone)]
pub struct RetentionSnapshot {
    pub config: RetentionConfig,
    pub stats: StorageStats,
    pub from_daemon: bool,
}

#[derive(Debug, Clone)]
pub struct PruneOutcome {
    pub removed_entries: u64,
    pub removed_archives: u64,
    pub freed_bytes: u64,
    pub stats: StorageStats,
}

fn rpc(request: &LogRequest) -> Result<LogResponse, String> {
    let path = socket_path().ok_or_else(|| String::from("XDG_RUNTIME_DIR is not set"))?;
    if !path.exists() {
        return Err(format!("daemon socket not found at {}", path.display()));
    }
    let (_, response) = exchange_at(&path, request, RPC_TIMEOUT).map_err(|err| err.to_string())?;
    if let LogResponse::Error { message } = response {
        return Err(message);
    }
    Ok(response)
}

#[must_use]
pub fn fetch_logs(query: &LogQuery) -> LogsSnapshot {
    let newest = LogQuery { newest_first: true, ..query.clone() };
    if let Ok(LogResponse::Logs { mut entries, .. }) = rpc(&LogRequest::QueryLogs { query: newest }) {
        entries.reverse();
        return LogsSnapshot { entries, from_daemon: true };
    }
    let Some(dir) = state_dir() else {
        return LogsSnapshot { entries: Vec::new(), from_daemon: false };
    };
    read_logs_from_dir(&dir, query)
}

#[must_use]
pub fn fetch_sessions() -> (Vec<SessionInfo>, bool) {
    if let Ok(LogResponse::Sessions { sessions }) = rpc(&LogRequest::ListSessions { limit: Some(100) }) {
        return (sessions, true);
    }
    let Some(dir) = state_dir() else {
        return (Vec::new(), false);
    };
    let snapshot = read_logs_from_dir(&dir, &LogQuery::default());
    let mut sessions = Vec::new();
    if !snapshot.entries.is_empty() {
        let first = snapshot.entries.first();
        let last = snapshot.entries.last();
        let errors = snapshot.entries.iter().filter(|e| e.level == LogLevel::Error).count() as u64;
        let warns = snapshot.entries.iter().filter(|e| e.level == LogLevel::Warn).count() as u64;
        sessions.push(SessionInfo {
            session_id: String::from("on-disk"),
            started_at_ms: first.map_or(0, |e| e.ts_ms),
            started_at_iso: first.map_or_else(String::new, |e| e.ts_iso.clone()),
            last_seen_ms: last.map_or(0, |e| e.ts_ms),
            last_seen_iso: last.map_or_else(String::new, |e| e.ts_iso.clone()),
            mode: String::from("session"),
            version: None,
            kernel: None,
            pid: last.and_then(|e| e.pid),
            entry_count: snapshot.entries.len() as u64,
            error_count: errors,
            warn_count: warns,
        });
    }
    (sessions, false)
}

#[must_use]
pub fn fetch_bundles() -> (Vec<CrashBundleSummary>, bool) {
    if let Ok(LogResponse::CrashBundles { bundles }) = rpc(&LogRequest::ListCrashBundles) {
        return (bundles, true);
    }
    (scan_bundles_in_dirs(&crash_bundle_dirs()), false)
}

pub fn fetch_bundle_detail(id: &str) -> Result<CrashBundleDetail, String> {
    if !is_valid_bundle_id(id) {
        return Err(format!("invalid bundle id: {id}"));
    }
    if let Ok(LogResponse::CrashBundle { detail }) =
        rpc(&LogRequest::GetCrashBundle { id: id.to_string(), max_file_bytes: Some(FALLBACK_MAX_BUNDLE_FILE_BYTES) })
    {
        return Ok(detail);
    }
    read_bundle_detail_from_dirs(&crash_bundle_dirs(), id, FALLBACK_MAX_BUNDLE_FILE_BYTES)
        .ok_or_else(|| format!("crash bundle not found on disk: {id}"))
}

pub fn create_bundle(reason: String) -> Result<CrashBundleSummary, String> {
    match rpc(&LogRequest::CreateCrashBundle { reason })? {
        LogResponse::CrashBundleCreated { summary } => Ok(summary),
        other => Err(format!("unexpected response from glide-logd: {other:?}")),
    }
}

#[must_use]
pub fn fetch_retention() -> RetentionSnapshot {
    if let Ok(LogResponse::Retention { config, stats }) = rpc(&LogRequest::GetRetention) {
        return RetentionSnapshot { config, stats, from_daemon: true };
    }
    let config = read_retention_fallback();
    let stats = compute_stats_fallback();
    RetentionSnapshot { config, stats, from_daemon: false }
}

pub fn save_retention(config: RetentionConfig) -> Result<RetentionSnapshot, String> {
    if let Ok(LogResponse::Retention { config, stats }) = rpc(&LogRequest::SetRetention { config: config.clone() }) {
        return Ok(RetentionSnapshot { config, stats, from_daemon: true });
    }
    write_retention_fallback(&config)?;
    let stats = compute_stats_fallback();
    Ok(RetentionSnapshot { config, stats, from_daemon: false })
}

pub fn prune_now(max_days: u32, max_size_mb: u64) -> Result<PruneOutcome, String> {
    match rpc(&LogRequest::PruneNow { max_days: Some(max_days), max_size_mb: Some(max_size_mb) })? {
        LogResponse::Pruned { removed_entries, removed_archives, freed_bytes, stats } => {
            Ok(PruneOutcome { removed_entries, removed_archives, freed_bytes, stats })
        }
        other => Err(format!("unexpected response from glide-logd: {other:?}")),
    }
}
