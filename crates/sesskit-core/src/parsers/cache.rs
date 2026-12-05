//! Persistent SQLite metadata cache for immutable historical session files.
//!
//! Historical agent session rollouts/transcripts are append-only while active
//! and immutable once finished. Caching the parsed `SessionInfo` keyed by
//! `(runtime, cache_key, count_loops)` and validated against deterministic
//! freshness stamps `(stamp_a, stamp_b)` avoids re-reading and re-parsing
//! gigabytes of unchanged history on every `sesskit list` invocation.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};

use crate::models::{display_cwd, SessionInfo};
use crate::parsers::{cwd_exists, env_dir, ScanOptions};
use crate::timeutil::format_message_time;

pub(crate) struct CacheWrite {
    pub key: String,
    pub stamp_a: i64,
    pub stamp_b: i64,
    pub is_empty: bool,
    pub payload: Option<String>,
}

pub(crate) struct SessionMetaCache {
    conn: Connection,
}

impl SessionMetaCache {
    fn disabled() -> bool {
        std::env::var("SESSKIT_CACHE")
            .ok()
            .map(|v| {
                matches!(
                    v.trim().to_ascii_lowercase().as_str(),
                    "0" | "false" | "off" | "no"
                )
            })
            .unwrap_or(false)
    }

    pub(crate) fn cache_path(home: &Path) -> PathBuf {
        let dir = if sesskit_stats::home_dir().as_deref() == Some(home) {
            env_dir("SESSKIT_CACHE_DIR")
                .or_else(|| env_dir("XDG_CACHE_HOME").map(|p| p.join("sesskit")))
                .unwrap_or_else(|| home.join(".cache").join("sesskit"))
        } else {
            home.join(".cache").join("sesskit")
        };
        dir.join("session-list-v1.sqlite")
    }

    pub(crate) fn open(home: &Path) -> Option<Self> {
        if Self::disabled() {
            return None;
        }
        let path = Self::cache_path(home);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok()?;
        }
        let conn = Connection::open(&path).ok()?;
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             PRAGMA busy_timeout=250;
             CREATE TABLE IF NOT EXISTS session_cache (
                 runtime TEXT NOT NULL,
                 cache_key TEXT NOT NULL,
                 count_loops INTEGER NOT NULL,
                 stamp_a INTEGER NOT NULL,
                 stamp_b INTEGER NOT NULL,
                 is_empty INTEGER NOT NULL,
                 payload TEXT,
                 PRIMARY KEY (runtime, cache_key, count_loops)
             );",
        )
        .ok()?;
        Some(Self { conn })
    }

    pub(crate) fn get(
        &self,
        runtime: &str,
        key: &str,
        stamp_a: i64,
        stamp_b: i64,
        count_loops: bool,
    ) -> Option<Option<SessionInfo>> {
        let loops_flag = i64::from(count_loops);
        let mut stmt = self
            .conn
            .prepare_cached(
                "SELECT stamp_a, stamp_b, is_empty, payload
                 FROM session_cache
                 WHERE runtime = ?1 AND cache_key = ?2 AND count_loops = ?3",
            )
            .ok()?;
        let row: Option<(i64, i64, i64, Option<String>)> = stmt
            .query_row(params![runtime, key, loops_flag], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })
            .optional()
            .ok()?;
        let (cached_a, cached_b, is_empty, payload) = row?;
        if cached_a != stamp_a || cached_b != stamp_b {
            return None;
        }
        if is_empty != 0 {
            return Some(None);
        }
        let json = payload?;
        let info: SessionInfo = serde_json::from_str(&json).ok()?;
        Some(Some(info))
    }

    pub(crate) fn put_batch(&mut self, runtime: &str, count_loops: bool, rows: &[CacheWrite]) {
        if rows.is_empty() {
            return;
        }
        let loops_flag = i64::from(count_loops);
        let Ok(tx) = self.conn.transaction() else {
            return;
        };
        {
            let Ok(mut stmt) = tx.prepare_cached(
                "INSERT OR REPLACE INTO session_cache
                 (runtime, cache_key, count_loops, stamp_a, stamp_b, is_empty, payload)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            ) else {
                return;
            };
            for row in rows {
                let _ = stmt.execute(params![
                    runtime,
                    &row.key,
                    loops_flag,
                    row.stamp_a,
                    row.stamp_b,
                    i64::from(row.is_empty),
                    row.payload.as_deref(),
                ]);
            }
        }
        let _ = tx.commit();
    }
}

/// Deterministic 64-bit FNV-1a hash for combining file timestamps/sizes/strings.
pub(crate) fn fnv1a_bytes(parts: &[&[u8]]) -> i64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for part in parts {
        for &byte in *part {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x100000001b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash as i64
}

/// Apply live-only filters and overlays on a cached or freshly parsed `SessionInfo`.
pub(crate) fn finalize_session(
    mut info: SessionInfo,
    opts: &ScanOptions,
    native_title_override: Option<Option<String>>,
) -> Option<SessionInfo> {
    if !opts.include_missing_cwd && !cwd_exists(&info.cwd) {
        return None;
    }
    if let Some(title) = native_title_override {
        info.native_title = title;
        info.fallback_title = info
            .native_title
            .as_deref()
            .unwrap_or(&info.first_user_msg)
            .lines()
            .next()
            .unwrap_or("")
            .chars()
            .take(60)
            .collect();
    }
    info.display_time = format_message_time(info.mtime);
    info.cwd_display = display_cwd(&info.cwd, &opts.home);
    Some(info)
}
