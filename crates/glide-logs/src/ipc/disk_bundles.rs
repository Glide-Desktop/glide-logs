use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use glide_log_ipc::{CrashBundleDetail, CrashBundleSummary, format_iso_utc, is_valid_bundle_id};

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

pub(super) fn read_bundle_detail_from_dirs(dirs: &[PathBuf], id: &str, max_bytes: usize) -> Option<CrashBundleDetail> {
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
