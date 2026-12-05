use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};

#[must_use]
pub fn default_export_folder() -> Option<PathBuf> {
    let user = std::env::var("USER").ok().filter(|u| !u.is_empty());
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(ref user) = user {
        candidates.push(PathBuf::from("/run/media").join(user));
        candidates.push(PathBuf::from("/media").join(user));
    }
    candidates.push(PathBuf::from("/run/media"));
    candidates.push(PathBuf::from("/media"));
    candidates.push(PathBuf::from("/mnt"));

    for base in candidates {
        if let Some(mount) = first_nonempty_subdir(&base) {
            return Some(mount);
        }
    }

    std::env::var_os("HOME").map(PathBuf::from)
}

fn first_nonempty_subdir(base: &Path) -> Option<PathBuf> {
    let entries = fs::read_dir(base).ok()?;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() && fs::read_dir(&path).is_ok() {
            return Some(path);
        }
    }
    None
}

#[must_use]
pub fn sanitize_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') { c } else { '_' })
        .collect();
    let trimmed = clean.trim_matches(['.', '_']);
    if trimmed.is_empty() { String::from("crash-bundle") } else { trimmed.to_string() }
}

fn unique_dest(parent: &Path, base_name: &str) -> PathBuf {
    let first = parent.join(base_name);
    if !first.exists() {
        return first;
    }
    for n in 2..=999_u32 {
        let candidate = parent.join(format!("{base_name}-{n}"));
        if !candidate.exists() {
            return candidate;
        }
    }
    parent.join(format!("{base_name}-{}", std::process::id()))
}

fn copy_file_synced(src: &Path, dst: &Path) -> io::Result<u64> {
    let mut reader = File::open(src)?;
    let mut writer = File::create(dst)?;
    let bytes = io::copy(&mut reader, &mut writer)?;
    writer.sync_all()?;
    Ok(bytes)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> io::Result<(usize, u64)> {
    fs::create_dir_all(dst)?;
    let mut files = 0_usize;
    let mut bytes = 0_u64;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let meta = fs::symlink_metadata(entry.path())?;
        if meta.file_type().is_symlink() {
            continue;
        }
        let target = dst.join(entry.file_name());
        if meta.is_dir() {
            let (sub_files, sub_bytes) = copy_dir_recursive(&entry.path(), &target)?;
            files += sub_files;
            bytes += sub_bytes;
        } else if meta.is_file() {
            bytes += copy_file_synced(&entry.path(), &target)?;
            files += 1;
        }
    }
    Ok((files, bytes))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportSummary {
    pub destination: PathBuf,
    pub files_copied: usize,
    pub bytes_copied: u64,
}

pub fn export_bundle(
    source_path: &Path, archive_path: Option<&Path>, dest_parent: &Path, bundle_id: &str,
) -> Result<ExportSummary, String> {
    if !dest_parent.is_dir() {
        return Err(format!("destination is not a directory: {}", dest_parent.display()));
    }
    let safe_id = sanitize_name(bundle_id);
    let mut files_copied = 0_usize;
    let mut bytes_copied = 0_u64;

    let destination = if source_path.is_dir() {
        let target_dir = unique_dest(dest_parent, &safe_id);
        let (f, b) = copy_dir_recursive(source_path, &target_dir)
            .map_err(|err| format!("failed to copy bundle directory: {err}"))?;
        files_copied += f;
        bytes_copied += b;

        if let Some(archive) = archive_path.filter(|p| p.is_file())
            && let Some(name) = archive.file_name()
        {
            let archive_dst = dest_parent.join(name);
            if !archive_dst.exists()
                && let Ok(b) = copy_file_synced(archive, &archive_dst)
            {
                files_copied += 1;
                bytes_copied += b;
            }
        }
        target_dir
    } else if source_path.is_file() {
        let file_name = source_path
            .file_name()
            .map_or_else(|| format!("{safe_id}.tar.gz"), |n| n.to_string_lossy().into_owned());
        let dst = unique_dest(dest_parent, &file_name);
        bytes_copied +=
            copy_file_synced(source_path, &dst).map_err(|err| format!("failed to copy bundle archive: {err}"))?;
        files_copied += 1;
        dst
    } else if let Some(archive) = archive_path.filter(|p| p.is_file()) {
        let file_name =
            archive.file_name().map_or_else(|| format!("{safe_id}.tar.gz"), |n| n.to_string_lossy().into_owned());
        let dst = unique_dest(dest_parent, &file_name);
        bytes_copied +=
            copy_file_synced(archive, &dst).map_err(|err| format!("failed to copy bundle archive: {err}"))?;
        files_copied += 1;
        dst
    } else {
        return Err(format!("bundle source not found: {}", source_path.display()));
    };

    Ok(ExportSummary { destination, files_copied, bytes_copied })
}

#[must_use]
pub fn format_bytes(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.2} GiB", value / GIB)
    } else if value >= MIB {
        format!("{:.1} MiB", value / MIB)
    } else if value >= KIB {
        format!("{:.1} KiB", value / KIB)
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_name_replaces_unsafe_characters() {
        assert_eq!(sanitize_name("../crash:2026/01"), "crash_2026_01");
        assert_eq!(sanitize_name("..."), "crash-bundle");
        assert_eq!(sanitize_name("crash-2026-11-22_abc"), "crash-2026-11-22_abc");
    }

    #[test]
    fn format_bytes_scales_cleanly() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
        assert_eq!(format_bytes(2 * 1024 * 1024 * 1024), "2.00 GiB");
    }

    #[test]
    fn export_bundle_copies_directory_and_skips_symlinks() {
        let base = std::env::temp_dir().join(format!("glide-logs-export-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src-bundle");
        let dst_parent = base.join("usb");
        fs::create_dir_all(&src).expect("create src");
        fs::create_dir_all(&dst_parent).expect("create usb");
        fs::write(src.join("manifest.json"), br#"{"id":"b1"}"#).expect("write manifest");
        fs::write(src.join("compositor.log"), b"line 1\nline 2\n").expect("write log");
        let _ = std::os::unix::fs::symlink("/etc/passwd", src.join("escape"));

        let summary = export_bundle(&src, None, &dst_parent, "bundle-1").expect("export succeeds");
        assert_eq!(summary.files_copied, 2);
        assert!(summary.destination.join("manifest.json").is_file());
        assert!(summary.destination.join("compositor.log").is_file());
        assert!(!summary.destination.join("escape").exists());

        // Second export gets a deduplicated name
        let summary2 = export_bundle(&src, None, &dst_parent, "bundle-1").expect("second export succeeds");
        assert_ne!(summary.destination, summary2.destination);
        assert!(summary2.destination.join("manifest.json").is_file());

        let _ = fs::remove_dir_all(&base);
    }
}
