use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use walkdir::WalkDir;

use super::types::UsageRecord;

pub const MTIME_SLACK_MS: i64 = 36 * 60 * 60 * 1000;
const GUARD_BYTES: usize = 4096;

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf29ce484222325;
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn file_mtime_ms(meta: &fs::Metadata) -> i64 {
    meta.modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

pub fn db_wal_fingerprint(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let main_part = format!("{}:{}", meta.len(), file_mtime_ms(&meta));
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let wal_part = match fs::metadata(&wal_path) {
        Ok(wm) => format!("{}:{}", wm.len(), file_mtime_ms(&wm)),
        Err(_) => "-".to_string(),
    };
    Some(format!("{main_part}/{wal_part}"))
}

pub fn expand_home_path(raw: &str, home: &Path) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed == "~" {
        home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else {
        PathBuf::from(trimmed)
    }
}

pub fn is_jsonl_file(name: &str) -> bool {
    name.ends_with(".jsonl") || name.ends_with(".jsonl.zst")
}

pub fn is_zst_path(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.ends_with(".zst"))
}

pub type DiscoveredFile = (PathBuf, u64, i64);

pub fn collect_transcript_files(
    dir: &Path,
    exact_file_name: Option<&str>,
    since_ms: i64,
) -> io::Result<(Vec<DiscoveredFile>, bool)> {
    if !dir.exists() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "directory not found",
        ));
    }
    let cutoff = if since_ms <= 0 {
        i64::MIN
    } else {
        since_ms.saturating_sub(MTIME_SLACK_MS)
    };
    let mut out = Vec::new();
    let mut had_error = false;
    for item in WalkDir::new(dir).follow_links(false) {
        let entry = match item {
            Ok(e) => e,
            Err(_) => {
                had_error = true;
                continue;
            }
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(name) = entry.file_name().to_str() else {
            continue;
        };
        let matches = match exact_file_name {
            Some(target) => name == target,
            None => is_jsonl_file(name),
        };
        if !matches {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            had_error = true;
            continue;
        };
        let mtime = file_mtime_ms(&meta);
        if mtime < cutoff {
            continue;
        }
        out.push((entry.into_path(), meta.len(), mtime));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((out, had_error))
}

pub fn compute_guard_hash(path: &Path, offset: u64) -> Option<u64> {
    if offset == 0 || is_zst_path(path) {
        return None;
    }
    let mut file = File::open(path).ok()?;
    let start = offset.saturating_sub(GUARD_BYTES as u64);
    let len = (offset - start) as usize;
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut buf = vec![0u8; len];
    file.read_exact(&mut buf).ok()?;
    Some(fnv1a_64(&buf))
}

#[derive(Debug, Clone)]
pub struct TranscriptReadResult {
    pub records: Vec<UsageRecord>,
    pub next_offset: u64,
    pub guard_hash: Option<u64>,
    pub reset_occurred: bool,
}

/// Streams a `.jsonl` or `.jsonl.zst` file line by line, skipping lines that lack any of `markers`.
/// Supports resuming plain `.jsonl` files from `resume_offset` when `resume_guard` still matches.
pub fn read_transcript_file<F>(
    path: &Path,
    markers: &[&str],
    resume_offset: u64,
    resume_guard: Option<u64>,
    mut parse_line: F,
) -> io::Result<TranscriptReadResult>
where
    F: FnMut(&str) -> Vec<UsageRecord>,
{
    let zst = is_zst_path(path);
    let mut file = File::open(path)?;
    let file_len = file.metadata()?.len();

    let mut can_resume = false;
    if !zst
        && resume_offset > 0
        && resume_offset <= file_len
        && let Some(expected_hash) = resume_guard
    {
        let start = resume_offset.saturating_sub(GUARD_BYTES as u64);
        let len = (resume_offset - start) as usize;
        file.seek(SeekFrom::Start(start))?;
        let mut buf = vec![0u8; len];
        if file.read_exact(&mut buf).is_ok() && fnv1a_64(&buf) == expected_hash {
            can_resume = true;
        }
    }

    let reset_occurred = resume_offset > 0 && !can_resume;
    let start_offset = if can_resume { resume_offset } else { 0 };
    file.seek(SeekFrom::Start(start_offset))?;

    let mut records = Vec::new();
    let mut line_buf = Vec::with_capacity(8192);
    let mut next_offset = start_offset;

    if zst {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        let mut reader = BufReader::with_capacity(64 * 1024, decoder);
        loop {
            line_buf.clear();
            let n = reader.read_until(b'\n', &mut line_buf)?;
            if n == 0 {
                break;
            }
            if let Ok(line) = std::str::from_utf8(&line_buf) {
                let trimmed = line.trim();
                if !trimmed.is_empty() && has_any_marker(trimmed, markers) {
                    records.extend(parse_line(trimmed));
                }
            }
        }
        next_offset = file_len;
        return Ok(TranscriptReadResult {
            records,
            next_offset,
            guard_hash: None,
            reset_occurred: true,
        });
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    loop {
        line_buf.clear();
        let n = reader.read_until(b'\n', &mut line_buf)?;
        if n == 0 {
            break;
        }
        let ended_with_nl = line_buf.ends_with(b"\n");
        let parsed = std::str::from_utf8(&line_buf).ok().map(|s| s.trim());
        let Some(trimmed) = parsed else {
            next_offset += n as u64;
            continue;
        };
        if trimmed.is_empty() {
            next_offset += n as u64;
            continue;
        }
        // If the final line is missing a newline and isn't valid JSON yet (active writer), leave
        // next_offset before it so the next scan reads the completed line cleanly.
        if !ended_with_nl && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_err() {
            break;
        }
        if has_any_marker(trimmed, markers) {
            records.extend(parse_line(trimmed));
        }
        next_offset += n as u64;
    }

    let guard_hash = compute_guard_hash(path, next_offset);
    Ok(TranscriptReadResult {
        records,
        next_offset,
        guard_hash,
        reset_occurred,
    })
}

fn has_any_marker(line: &str, markers: &[&str]) -> bool {
    if markers.is_empty() {
        return true;
    }
    markers.iter().any(|m| line.contains(m))
}
