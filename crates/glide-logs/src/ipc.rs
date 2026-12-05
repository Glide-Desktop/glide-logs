use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use glide_log_ipc::{
    CompositorEventLine, CrashBundleDetail, CrashBundleSummary, LogEntry, LogLevel, LogQuery, LogRequest, LogResponse,
    RetentionConfig, SessionInfo, StorageStats, crash_bundle_dirs, exchange_at, format_iso_utc, is_valid_bundle_id,
    logs_dir, now_ms, parse_timestamp_ms, read_line_capped, socket_path, state_dir,
};
use iced::futures::{SinkExt, Stream};

const RPC_TIMEOUT: Duration = Duration::from_secs(4);
const STREAM_POLL_TIMEOUT: Duration = Duration::from_secs(1);
const RECONNECT_DELAY: Duration = Duration::from_secs(3);
const FALLBACK_MAX_BUNDLE_FILE_BYTES: usize = 256 * 1024;
const RETENTION_FILE: &str = "retention.json";

#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connected,
    Disconnected,
    Entry(LogEntry),
}

#[derive(Debug, Clone)]
pub struct LogsSnapshot {
    pub entries: Vec<LogEntry>,
    pub total_matched: u64,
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

pub fn stream_logs() -> impl Stream<Item = StreamEvent> {
    iced::stream::channel(128, async |mut output| {
        let mut sender = output.clone();
        let _ = std::thread::Builder::new().name("glide-logs-tail".into()).spawn(move || {
            loop {
                let was_connected = pump_tail(&mut sender);
                if sender.is_closed() {
                    return;
                }
                if was_connected {
                    let _ = sender.try_send(StreamEvent::Disconnected);
                }
                std::thread::sleep(RECONNECT_DELAY);
            }
        });
        let _ = output.flush().await;
        std::future::pending::<()>().await;
    })
}

fn pump_tail(sender: &mut iced::futures::channel::mpsc::Sender<StreamEvent>) -> bool {
    let Some(path) = socket_path().filter(|p| p.exists()) else {
        return false;
    };
    let Ok(mut stream) = UnixStream::connect(&path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(Duration::from_secs(2)));
    let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));

    let request = LogRequest::TailLogs { query: LogQuery::default() };
    let Ok(mut payload) = serde_json::to_string(&request) else {
        return false;
    };
    payload.push('\n');
    if stream.write_all(payload.as_bytes()).is_err() || stream.flush().is_err() {
        return false;
    }

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    match read_line_capped(&mut reader, &mut line) {
        Ok(n) if n > 0 => {
            if !matches!(serde_json::from_str::<LogResponse>(line.trim()), Ok(LogResponse::Subscribed)) {
                return false;
            }
        }
        _ => return false,
    }

    if sender.try_send(StreamEvent::Connected).is_err() && sender.is_closed() {
        return true;
    }
    if reader.get_ref().set_read_timeout(Some(STREAM_POLL_TIMEOUT)).is_err() {
        return true;
    }

    loop {
        line.clear();
        match read_line_capped(&mut reader, &mut line) {
            Ok(0) => return true,
            Ok(_) => {}
            Err(err) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {
                if sender.is_closed() {
                    return true;
                }
                continue;
            }
            Err(_) => return true,
        }
        if let Ok(LogResponse::Entry { entry }) = serde_json::from_str::<LogResponse>(line.trim())
            && sender.try_send(StreamEvent::Entry(entry)).is_err()
            && sender.is_closed()
        {
            return true;
        }
    }
}

#[must_use]
pub fn fetch_logs(query: &LogQuery) -> LogsSnapshot {
    if let Ok(LogResponse::Logs { entries, total_matched }) = rpc(&LogRequest::QueryLogs { query: query.clone() }) {
        return LogsSnapshot { entries, total_matched, from_daemon: true };
    }
    let Some(dir) = state_dir() else {
        return LogsSnapshot { entries: Vec::new(), total_matched: 0, from_daemon: false };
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

fn retention_fallback_path() -> Option<PathBuf> {
    logs_dir().map(|dir| dir.join(RETENTION_FILE))
}

fn read_retention_fallback() -> RetentionConfig {
    let Some(path) = retention_fallback_path() else {
        return RetentionConfig::default();
    };
    fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

fn write_retention_fallback(config: &RetentionConfig) -> Result<(), String> {
    let path = retention_fallback_path().ok_or_else(|| String::from("cannot determine XDG_STATE_HOME"))?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|err| format!("failed to create logs state dir: {err}"))?;
    }
    let json = serde_json::to_string_pretty(config).map_err(|err| err.to_string())?;
    fs::write(&path, json).map_err(|err| format!("failed to save retention config: {err}"))
}

fn compute_stats_fallback() -> StorageStats {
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

pub fn read_logs_from_dir(dir: &Path, query: &LogQuery) -> LogsSnapshot {
    let mut entries = Vec::new();
    let mut next_id = 1_i64;

    // Prefer structured NDJSON events if present.
    let jsonl_files = [
        "glide.events.jsonl.2",
        "glide.events.jsonl.1",
        "glide.events.jsonl",
        "glide-greeter.events.jsonl",
    ];
    for name in jsonl_files {
        let path = dir.join(name);
        if path.is_file() {
            parse_jsonl_file(&path, &mut entries, &mut next_id);
        }
    }

    // Fall back to plain tracing log files if no NDJSON events were found.
    if entries.is_empty() {
        let plain_files = ["glide.log.1", "glide.log", "glide-greeter.log"];
        for name in plain_files {
            let path = dir.join(name);
            if path.is_file() {
                parse_plain_log_file(&path, name, &mut entries, &mut next_id);
            }
        }
    }

    entries.retain(|entry| query.matches(entry));
    let total_matched = entries.len() as u64;
    if query.newest_first {
        entries.reverse();
    }
    let offset = query.offset.unwrap_or(0);
    if offset > 0 {
        if offset >= entries.len() {
            entries.clear();
        } else {
            entries.drain(..offset);
        }
    }
    if let Some(limit) = query.limit {
        if query.newest_first {
            entries.truncate(limit);
        } else if entries.len() > limit {
            let drop = entries.len() - limit;
            entries.drain(..drop);
        }
    }

    LogsSnapshot { entries, total_matched, from_daemon: false }
}

fn parse_jsonl_file(path: &Path, out: &mut Vec<LogEntry>, next_id: &mut i64) {
    let Ok(file) = File::open(path) else { return };
    let source = if path.file_name().is_some_and(|n| n.to_string_lossy().contains("greeter")) {
        "greeter"
    } else {
        "compositor"
    };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(ev) = serde_json::from_str::<CompositorEventLine>(trimmed) {
            out.push(LogEntry {
                id: *next_id,
                ts_ms: ev.ts_ms,
                ts_iso: ev.ts_iso,
                session_id: String::from("on-disk"),
                source: source.to_string(),
                level: ev.level,
                target: ev.target,
                thread: ev.thread,
                pid: Some(ev.pid),
                message: ev.message,
                fields: ev.fields,
            });
            *next_id += 1;
        }
    }
}

fn parse_plain_log_file(path: &Path, name: &str, out: &mut Vec<LogEntry>, next_id: &mut i64) {
    let Ok(file) = File::open(path) else { return };
    let source = if name.contains("greeter") { "greeter" } else { "compositor" };
    for line in BufReader::new(file).lines().map_while(Result::ok) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let (ts_ms, ts_iso, level, target, message) = parse_tracing_line(trimmed);
        out.push(LogEntry {
            id: *next_id,
            ts_ms,
            ts_iso,
            session_id: String::from("on-disk"),
            source: source.to_string(),
            level,
            target,
            thread: None,
            pid: None,
            message,
            fields: serde_json::Map::new(),
        });
        *next_id += 1;
    }
}

fn parse_tracing_line(line: &str) -> (i64, String, LogLevel, String, String) {
    // Typical tracing-subscriber format:
    // `2026-11-22T09:58:18.123456Z  INFO main glide::gpu: message`
    let mut parts = line.split_whitespace();
    let Some(first) = parts.next() else {
        let ts = now_ms();
        return (ts, format_iso_utc(ts), LogLevel::Info, String::from("glide"), line.to_string());
    };
    let Some(ts_ms) = parse_timestamp_ms(first) else {
        let ts = now_ms();
        return (ts, format_iso_utc(ts), LogLevel::Info, String::from("glide"), line.to_string());
    };
    let rest = line[first.len()..].trim_start();
    let mut rest_parts = rest.splitn(2, char::is_whitespace);
    let level_tok = rest_parts.next().unwrap_or("");
    let level = LogLevel::parse_lossy(level_tok).unwrap_or(LogLevel::Info);
    let after_level = rest_parts.next().unwrap_or("").trim_start();

    let (target, message) = if let Some((before_colon, after_colon)) = after_level.split_once(": ") {
        let target_tok = before_colon.split_whitespace().last().unwrap_or("glide");
        (target_tok.to_string(), after_colon.to_string())
    } else {
        (String::from("glide"), after_level.to_string())
    };
    (ts_ms, format_iso_utc(ts_ms), level, target, message)
}

#[derive(Debug, serde::Deserialize)]
struct DiskManifest {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    created_at_ms: Option<i64>,
    #[serde(default)]
    created_at_iso: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    kernel: Option<String>,
    #[serde(default)]
    gpu_summary: Option<String>,
}

pub fn scan_bundles_in_dirs(dirs: &[PathBuf]) -> Vec<CrashBundleSummary> {
    let mut seen = HashSet::new();
    let mut bundles = Vec::new();
    for dir in dirs {
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let id = entry.file_name().to_string_lossy().into_owned();
                if !is_valid_bundle_id(&id) || !seen.insert(id.clone()) {
                    continue;
                }
                bundles.push(summary_from_dir(&path, &id));
            }
        }
        // Also discover standalone .tar.gz archives with no matching directory.
        let Ok(entries) = fs::read_dir(dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file() {
                let name = entry.file_name().to_string_lossy().into_owned();
                if let Some(id) = name.strip_suffix(".tar.gz")
                    && is_valid_bundle_id(id)
                    && seen.insert(id.to_string())
                {
                    let size = fs::metadata(&path).map_or(0, |m| m.len());
                    let mtime_ms = file_mtime_ms(&path);
                    bundles.push(CrashBundleSummary {
                        id: id.to_string(),
                        created_at_ms: mtime_ms,
                        created_at_iso: format_iso_utc(mtime_ms),
                        reason: String::from("archived crash bundle"),
                        session_id: None,
                        version: None,
                        kernel: None,
                        gpu_summary: None,
                        dir_path: path.display().to_string(),
                        archive_path: Some(path.display().to_string()),
                        total_bytes: size,
                        files: vec![name],
                    });
                }
            }
        }
    }
    bundles.sort_by(|a, b| b.created_at_ms.cmp(&a.created_at_ms).then_with(|| b.id.cmp(&a.id)));
    bundles
}

fn summary_from_dir(dir: &Path, id: &str) -> CrashBundleSummary {
    let manifest: Option<DiskManifest> =
        fs::read_to_string(dir.join("manifest.json")).ok().and_then(|s| serde_json::from_str(&s).ok());
    let mut total_bytes = 0_u64;
    let mut files = Vec::new();
    if let Ok(read_dir) = fs::read_dir(dir) {
        for entry in read_dir.flatten() {
            let p = entry.path();
            if let Ok(meta) = fs::metadata(&p)
                && meta.is_file()
            {
                total_bytes += meta.len();
                files.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    files.sort();
    let archive_candidate = dir.with_file_name(format!("{id}.tar.gz"));
    let archive_path = archive_candidate.is_file().then(|| archive_candidate.display().to_string());
    let fallback_ms = file_mtime_ms(dir);
    let created_at_ms = manifest.as_ref().and_then(|m| m.created_at_ms).unwrap_or(fallback_ms);
    let created_at_iso =
        manifest.as_ref().and_then(|m| m.created_at_iso.clone()).unwrap_or_else(|| format_iso_utc(created_at_ms));
    CrashBundleSummary {
        id: manifest.as_ref().and_then(|m| m.id.clone()).unwrap_or_else(|| id.to_string()),
        created_at_ms,
        created_at_iso,
        reason: manifest.as_ref().and_then(|m| m.reason.clone()).unwrap_or_else(|| String::from("crash bundle")),
        session_id: manifest.as_ref().and_then(|m| m.session_id.clone()),
        version: manifest.as_ref().and_then(|m| m.version.clone()),
        kernel: manifest.as_ref().and_then(|m| m.kernel.clone()),
        gpu_summary: manifest.as_ref().and_then(|m| m.gpu_summary.clone()),
        dir_path: dir.display().to_string(),
        archive_path,
        total_bytes,
        files,
    }
}

fn read_bundle_detail_from_dirs(dirs: &[PathBuf], id: &str, max_bytes: usize) -> Option<CrashBundleDetail> {
    for dir in dirs {
        let bundle_dir = dir.join(id);
        if bundle_dir.is_dir() {
            let summary = summary_from_dir(&bundle_dir, id);
            return Some(CrashBundleDetail {
                summary,
                manifest_json: read_tail(&bundle_dir.join("manifest.json"), max_bytes),
                compositor_events_tail: read_tail(&bundle_dir.join("compositor.events.jsonl"), max_bytes),
                compositor_log_tail: read_tail(&bundle_dir.join("compositor.log"), max_bytes),
                journal_user_tail: read_tail(&bundle_dir.join("journal-user.json"), max_bytes),
                journal_kernel_tail: read_tail(&bundle_dir.join("journal-kernel.txt"), max_bytes),
            });
        }
    }
    None
}

fn read_tail(path: &Path, max_bytes: usize) -> String {
    let Ok(mut file) = File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map_or(0, |m| m.len());
    let max_u64 = max_bytes as u64;
    if len > max_u64 {
        let _ = file.seek(SeekFrom::Start(len - max_u64));
    }
    let mut buf = Vec::new();
    if file.read_to_end(&mut buf).is_err() {
        return String::new();
    }
    String::from_utf8_lossy(&buf).into_owned()
}

fn file_mtime_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_parses_jsonl_and_applies_query_filters() {
        let dir = std::env::temp_dir().join(format!("glide-logs-ipc-jsonl-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        let ev1 = CompositorEventLine {
            ts_ms: 1_700_000_001_000,
            ts_iso: format_iso_utc(1_700_000_001_000),
            level: LogLevel::Info,
            target: String::from("glide::state"),
            thread: Some(String::from("main")),
            pid: 1234,
            message: String::from("overview opened"),
            fields: serde_json::Map::new(),
        };
        let ev2 = CompositorEventLine {
            ts_ms: 1_700_000_002_000,
            ts_iso: format_iso_utc(1_700_000_002_000),
            level: LogLevel::Error,
            target: String::from("glide::gpu"),
            thread: Some(String::from("main")),
            pid: 1234,
            message: String::from("pageflip timeout on DP-1"),
            fields: serde_json::Map::new(),
        };
        let content = format!(
            "{}\n{}\n",
            serde_json::to_string(&ev1).expect("ser1"),
            serde_json::to_string(&ev2).expect("ser2")
        );
        fs::write(dir.join("glide.events.jsonl"), content).expect("write");

        let query = LogQuery { levels: vec![LogLevel::Error], grep: Some(String::from("DP-1")), ..LogQuery::default() };
        let snap = read_logs_from_dir(&dir, &query);
        assert!(!snap.from_daemon);
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].target, "glide::gpu");
        assert_eq!(snap.entries[0].level, LogLevel::Error);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_parses_plain_tracing_log_when_jsonl_absent() {
        let dir = std::env::temp_dir().join(format!("glide-logs-ipc-plain-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("dir");
        fs::write(
            dir.join("glide.log"),
            "2026-11-22T09:58:18.123456Z  WARN main smithay::backend::drm: commit stalled\n",
        )
        .expect("write");

        let snap = read_logs_from_dir(&dir, &LogQuery::default());
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(snap.entries[0].level, LogLevel::Warn);
        assert_eq!(snap.entries[0].target, "smithay::backend::drm");
        assert_eq!(snap.entries[0].message, "commit stalled");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_scans_and_reads_crash_bundle_dirs() {
        let dir = std::env::temp_dir().join(format!("glide-logs-ipc-bundles-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let bdir = dir.join("crash-20261122T100000Z");
        fs::create_dir_all(&bdir).expect("bdir");
        fs::write(
            bdir.join("manifest.json"),
            r#"{"id":"crash-20261122T100000Z","created_at_ms":1795255200000,"reason":"GPU AER reset","version":"0.1.4"}"#,
        )
        .expect("manifest");
        fs::write(bdir.join("compositor.log"), "ERROR drm timeout\n").expect("log");

        let bundles = scan_bundles_in_dirs(std::slice::from_ref(&dir));
        assert_eq!(bundles.len(), 1);
        assert_eq!(bundles[0].id, "crash-20261122T100000Z");
        assert_eq!(bundles[0].reason, "GPU AER reset");
        assert_eq!(bundles[0].version.as_deref(), Some("0.1.4"));

        let detail =
            read_bundle_detail_from_dirs(std::slice::from_ref(&dir), "crash-20261122T100000Z", 4096).expect("detail");
        assert!(detail.manifest_json.contains("GPU AER reset"));
        assert!(detail.compositor_log_tail.contains("drm timeout"));

        let _ = fs::remove_dir_all(&dir);
    }
}
