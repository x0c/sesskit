//! Read the user-facing error from native Antigravity step payloads.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};

#[derive(Clone, Copy)]
enum Wire<'a> {
    Integer(u64),
    Bytes(&'a [u8]),
}

fn varint(bytes: &mut &[u8]) -> Option<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (&byte, rest) = bytes.split_first()?;
        *bytes = rest;
        if shift == 63 && byte > 1 {
            return None;
        }
        value |= u64::from(byte & 127) << shift;
        if byte & 128 == 0 {
            return Some(value);
        }
    }
    None
}

fn fields(mut bytes: &[u8]) -> Option<HashMap<u64, Wire<'_>>> {
    let mut result = HashMap::new();
    while !bytes.is_empty() {
        let tag = varint(&mut bytes)?;
        let number = tag >> 3;
        if number == 0 {
            return None;
        }
        match tag & 7 {
            0 => {
                result.insert(number, Wire::Integer(varint(&mut bytes)?));
            }
            2 => {
                let length = usize::try_from(varint(&mut bytes)?).ok()?;
                let (field, rest) = bytes.split_at_checked(length)?;
                result.insert(number, Wire::Bytes(field));
                bytes = rest;
            }
            1 => bytes = bytes.get(8..)?,
            5 => bytes = bytes.get(4..)?,
            _ => return None,
        }
    }
    Some(result)
}

fn nested<'a>(row: &HashMap<u64, Wire<'a>>, number: u64) -> Option<HashMap<u64, Wire<'a>>> {
    match row.get(&number)? {
        Wire::Bytes(bytes) => fields(bytes),
        _ => None,
    }
}

fn decode(idx: i64, bytes: &[u8]) -> Option<Value> {
    let step = fields(bytes)?;
    if !matches!(step.get(&1), Some(Wire::Integer(17))) {
        return None;
    }
    let error = nested(&nested(&step, 24)?, 3)?;
    let Wire::Bytes(text) = error.get(&1)? else {
        return None;
    };
    let text = std::str::from_utf8(text).ok()?.trim();
    if text.is_empty() {
        return None;
    }
    let time = nested(&step, 5)
        .and_then(|meta| nested(&meta, 1))
        .and_then(|stamp| {
            let Wire::Integer(sec) = stamp.get(&1)? else {
                return None;
            };
            let nanos = match stamp.get(&2) {
                Some(Wire::Integer(n)) if *n < 1_000_000_000 => *n,
                None => 0,
                _ => return None,
            };
            Some(*sec as f64 + nanos as f64 / 1e9)
        });
    Some(
        json!({"step_index":idx,"type":"ERROR_MESSAGE","status":"ERROR","timestamp":time,"error":text}),
    )
}

pub(crate) fn companion_path(path: &Path) -> Option<PathBuf> {
    let item = path.parent()?.parent()?.parent()?;
    let brain = item.parent()?;
    if brain.file_name()? != "brain" {
        return None;
    }
    let mut name = item.file_name()?.to_os_string();
    name.push(".db");
    Some(brain.parent()?.join("conversations").join(name))
}

fn read(path: &Path) -> Option<VecDeque<Value>> {
    let db = companion_path(path)?;
    if !db.is_file() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(std::time::Duration::from_millis(200))
        .ok()?;
    let mut stmt = conn.prepare("SELECT idx,step_payload FROM steps WHERE step_type=17 AND length(step_payload) BETWEEN 1 AND 1048576 ORDER BY idx").ok()?;
    let mut rows = stmt.query([]).ok()?;
    let mut out = VecDeque::new();
    while let Some(row) = rows.next().ok()? {
        if let (Ok(idx), Ok(raw)) = (row.get(0), row.get::<_, Vec<u8>>(1)) {
            if let Some(decoded) = decode(idx, &raw) {
                out.push_back(decoded);
            }
        }
    }
    Some(out)
}

pub(crate) fn rows<'a>(path: &Path, bytes: &'a [u8]) -> impl Iterator<Item = Value> + 'a {
    let mut errors = read(path).unwrap_or_default();
    let indices: HashSet<_> = errors
        .iter()
        .filter_map(|v| v["step_index"].as_i64())
        .collect();
    let mut native = sesskit_stats::jsonl::lines(bytes, 0)
        .filter_map(sesskit_stats::jsonl::parse)
        .peekable();
    std::iter::from_fn(move || loop {
        let Some(item) = native.peek() else {
            return errors.pop_front();
        };
        let step = item["step_index"].as_i64();
        if let Some(i) = step {
            if errors
                .front()
                .and_then(|e| e["step_index"].as_i64())
                .is_some_and(|error_index| error_index <= i)
            {
                return errors.pop_front();
            }
            if indices.contains(&i) && item["type"].as_str() == Some("ERROR_MESSAGE") {
                native.next();
                continue;
            }
        }
        return native.next();
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn decode_only_user_facing_error_field() {
        assert_eq!(
            decode(3, &[8, 17, 194, 1, 5, 26, 3, 10, 1, b'x']).unwrap()["error"],
            "x"
        );
        assert!(decode(3, &[8, 17, 194, 1, 6, 26, 3, 10, 1, b'x']).is_none());
    }
}
