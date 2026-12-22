use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::Path;

use glide_log_ipc::{CompositorEventLine, LogEntry, LogLevel, LogQuery, format_iso_utc, now_ms, parse_timestamp_ms};

use super::LogsSnapshot;

pub fn read_logs_from_dir(dir: &Path, query: &LogQuery) -> LogsSnapshot {
    let mut entries = Vec::new();
    let mut next_id = 1_i64;

    // Prefer structured NDJSON events if present.
    let jsonl_files =
        ["glide.events.jsonl.2", "glide.events.jsonl.1", "glide.events.jsonl", "glide-greeter.events.jsonl"];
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

    LogsSnapshot { entries, from_daemon: false }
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

#[cfg(test)]
mod tests {
    use std::fs;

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
        let content =
            format!("{}\n{}\n", serde_json::to_string(&ev1).expect("ser1"), serde_json::to_string(&ev2).expect("ser2"));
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
}
