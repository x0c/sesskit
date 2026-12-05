//! Safe output paths for export/share — never clobber live history files.

use std::fs::{self, OpenOptions};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;

use crate::parsers::{antigravity, claude, codex, cursor, kimi, opencode, pi};

/// User home directory (`HOME`, else `USERPROFILE` on Windows).
pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .or_else(|| std::env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
        .map(PathBuf::from)
}

/// Resolve symlinks when possible; fall back to an absolute path if the target does not exist yet.
pub fn realpath_or_abs(path: &Path) -> PathBuf {
    if let Ok(canon) = fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// Refuse writes that would overwrite a session history file (or its symlink).
pub fn assert_not_history_path<P: AsRef<Path>>(
    output_path: &Path,
    protected: &[P],
) -> Result<(), String> {
    let out = realpath_or_abs(output_path);
    for raw in protected {
        let p = raw.as_ref();
        if p.as_os_str().is_empty() {
            continue;
        }
        let protected_path = realpath_or_abs(p);
        if out == protected_path {
            return Err(format!(
                "refusing to overwrite session history path: {}",
                protected_path.display()
            ));
        }
    }
    Ok(())
}

/// Refuse output inside native history roots, including histories omitted by a scan.
pub(crate) fn assert_safe_output<P: AsRef<Path>>(
    output_path: &Path,
    home: &Path,
    selected: &[P],
) -> Result<(), String> {
    assert_not_history_path(output_path, selected)?;
    let codex = codex::codex_home(home);
    let mut roots = vec![
        claude::projects_root(home),
        codex.join("sessions"),
        codex.join("archived_sessions"),
        pi::sessions_root(home),
        cursor::chats_root(home),
    ];
    roots.extend(
        kimi::kimi_homes(home)
            .into_iter()
            .map(|p| p.join("sessions")),
    );
    roots.extend(antigravity::ROOT_NAMES.iter().map(|p| home.join(p)));
    let parent = output_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    let parent = realpath_or_abs(parent);
    let out = realpath_or_abs(output_path);
    if roots
        .iter()
        .map(|p| realpath_or_abs(p))
        .any(|root| out.starts_with(&root) || parent.starts_with(&root))
    {
        return Err(format!(
            "refusing to write inside a native session history directory: {}",
            output_path.display()
        ));
    }
    let databases = opencode::db_paths(home);
    let mut protected = Vec::new();
    for path in databases {
        for db in [realpath_or_abs(&path), path] {
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut sidecar = db.as_os_str().to_os_string();
                sidecar.push(suffix);
                protected.push(PathBuf::from(sidecar));
            }
            protected.push(db);
        }
    }
    assert_not_history_path(output_path, &protected)
}

/// Write JSON via a same-directory temporary file, fsync, and atomic rename.
pub fn atomic_write_json<T: Serialize>(
    path: &Path,
    payload: &T,
    compact: bool,
) -> std::io::Result<PathBuf> {
    let output_path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let parent = output_path.parent().unwrap_or_else(|| Path::new("."));
    if !parent.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("output directory does not exist: {}", parent.display()),
        ));
    }
    if output_path.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::IsADirectory,
            format!("output path is a directory: {}", output_path.display()),
        ));
    }

    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let tmp_path = parent.join(format!(".sesskit-{pid}-{nonce}.tmp"));

    let write_res = (|| -> std::io::Result<()> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        let mut writer = BufWriter::with_capacity(64 * 1024, file);
        crate::envelope::write_json(&mut writer, payload, compact)?;
        writer.flush()?;
        writer.get_ref().sync_all()?;
        Ok(())
    })();

    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    if let Err(err) = fs::rename(&tmp_path, &output_path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }

    Ok(output_path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_history_overwrite() {
        let target = Path::new("/tmp/fake-history.jsonl");
        let err = assert_not_history_path(target, &[target]).unwrap_err();
        assert!(err.contains("refusing to overwrite"));
    }
}
