use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use walkdir::WalkDir;

use super::types::UsageRecord;

pub const MTIME_SLACK_MS: i64 = 36 * 60 * 60 * 1000;
const GUARD_BYTES: usize = 4096;
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;

fn fnv1a_64_update(mut hash: u64, bytes: &[u8]) -> u64 {
    for &b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    hash
}

pub fn fnv1a_64(bytes: &[u8]) -> u64 {
    fnv1a_64_update(0xcbf29ce484222325, bytes)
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
        Ok(wm) if wm.len() > 0 => format!("{}:{}", wm.len(), file_mtime_ms(&wm)),
        _ => "-".to_string(),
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

fn compute_guard_hash_from_file(file: &mut File, offset: u64) -> Option<u64> {
    if offset == 0 {
        return None;
    }
    if offset <= GUARD_BYTES as u64 {
        let len = offset as usize;
        file.seek(SeekFrom::Start(0)).ok()?;
        let mut buf = vec![0u8; len];
        file.read_exact(&mut buf).ok()?;
        return Some(fnv1a_64(&buf));
    }
    let half = GUARD_BYTES / 2;
    let mut buf = [0u8; GUARD_BYTES / 2];
    file.seek(SeekFrom::Start(0)).ok()?;
    file.read_exact(&mut buf).ok()?;
    let h = fnv1a_64(&buf);
    file.seek(SeekFrom::Start(offset - half as u64)).ok()?;
    file.read_exact(&mut buf).ok()?;
    Some(fnv1a_64_update(h, &buf))
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> io::Result<(usize, bool, bool)> {
    buf.clear();
    let mut total = 0usize;
    let mut truncated = false;
    loop {
        let available = match reader.fill_buf() {
            Ok(slice) => slice,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if available.is_empty() {
            return Ok((total, false, truncated));
        }
        let (consume, ended_nl) = match available.iter().position(|&b| b == b'\n') {
            Some(pos) => (pos + 1, true),
            None => (available.len(), false),
        };
        if !truncated {
            if buf.len() + consume <= max_bytes {
                buf.extend_from_slice(&available[..consume]);
            } else {
                buf.clear();
                truncated = true;
            }
        }
        reader.consume(consume);
        total += consume;
        if ended_nl {
            return Ok((total, true, truncated));
        }
    }
}

#[derive(Debug, Clone)]
pub struct TranscriptReadResult {
    pub records: Vec<UsageRecord>,
    pub file_size: u64,
    pub mtime_ms: i64,
    pub next_offset: u64,
    pub guard_hash: Option<u64>,
    pub reset_occurred: bool,
    pub oversized_lines: u64,
}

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
    let mut unit = ();
    read_transcript_file_stateful(
        path,
        markers,
        resume_offset,
        resume_guard,
        &mut unit,
        |_| {},
        |line, _| parse_line(line),
    )
}

pub fn read_transcript_file_stateful<S, R, F>(
    path: &Path,
    markers: &[&str],
    resume_offset: u64,
    resume_guard: Option<u64>,
    state: &mut S,
    mut on_reset: R,
    mut parse_line: F,
) -> io::Result<TranscriptReadResult>
where
    R: FnMut(&mut S),
    F: FnMut(&str, &mut S) -> Vec<UsageRecord>,
{
    let zst = is_zst_path(path);
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    let file_len = meta.len();
    let mtime_ms = file_mtime_ms(&meta);

    let mut can_resume = false;
    if !zst
        && resume_offset > 0
        && resume_offset <= file_len
        && let Some(expected_hash) = resume_guard
        && compute_guard_hash_from_file(&mut file, resume_offset) == Some(expected_hash)
    {
        can_resume = true;
    }

    let reset_occurred = zst || (resume_offset > 0 && !can_resume);
    if reset_occurred {
        on_reset(state);
    }
    let start_offset = if can_resume { resume_offset } else { 0 };
    file.seek(SeekFrom::Start(start_offset))?;

    let mut records = Vec::new();
    let mut line_buf = Vec::with_capacity(8192);
    let mut next_offset = start_offset;
    let mut oversized_lines = 0u64;

    if zst {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        let mut reader = BufReader::with_capacity(64 * 1024, decoder);
        loop {
            let (n, _, truncated) = read_line_bounded(&mut reader, &mut line_buf, MAX_LINE_BYTES)?;
            if n == 0 {
                break;
            }
            if truncated {
                oversized_lines += 1;
                continue;
            }
            if let Ok(line) = std::str::from_utf8(&line_buf) {
                let trimmed = line.trim();
                if !trimmed.is_empty() && has_any_marker(trimmed, markers) {
                    records.extend(parse_line(trimmed, state));
                }
            }
        }
        next_offset = file_len;
        return Ok(TranscriptReadResult {
            records,
            file_size: file_len,
            mtime_ms,
            next_offset,
            guard_hash: None,
            reset_occurred: true,
            oversized_lines,
        });
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    loop {
        let (n, ended_with_nl, truncated) =
            read_line_bounded(&mut reader, &mut line_buf, MAX_LINE_BYTES)?;
        if n == 0 {
            break;
        }
        if truncated {
            if !ended_with_nl {
                break;
            }
            oversized_lines += 1;
            next_offset += n as u64;
            continue;
        }
        let parsed = std::str::from_utf8(&line_buf).ok().map(str::trim);
        let Some(trimmed) = parsed else {
            if !ended_with_nl {
                break;
            }
            next_offset += n as u64;
            continue;
        };
        if trimmed.is_empty() {
            next_offset += n as u64;
            continue;
        }
        if !ended_with_nl && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_err() {
            break;
        }
        if has_any_marker(trimmed, markers) {
            records.extend(parse_line(trimmed, state));
        }
        next_offset += n as u64;
    }

    let mut file = reader.into_inner();
    let guard_hash = compute_guard_hash_from_file(&mut file, next_offset);
    let final_size = file
        .metadata()
        .map(|m| m.len())
        .unwrap_or(file_len)
        .max(next_offset);
    Ok(TranscriptReadResult {
        records,
        file_size: final_size,
        mtime_ms,
        next_offset,
        guard_hash,
        reset_occurred,
        oversized_lines,
    })
}

fn has_any_marker(line: &str, markers: &[&str]) -> bool {
    if markers.is_empty() {
        return true;
    }
    markers.iter().any(|m| line.contains(m))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usage::types::{UsageProviderKind, UsageSpeed, UsageTokenTotals};
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TestTempDir(PathBuf);

    impl TestTempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let n = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "ai_usage_transcript_test_{tag}_{}_{}",
                std::process::id(),
                n
            ));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir_all(&dir).expect("create tempdir");
            Self(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TestTempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn parse_simple_marker_line(line: &str) -> Vec<UsageRecord> {
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            return Vec::new();
        };
        let Some(tok) = v.get("tok").and_then(serde_json::Value::as_u64) else {
            return Vec::new();
        };
        vec![UsageRecord {
            provider: UsageProviderKind::Claude,
            timestamp_ms: 1_795_000_000_000,
            model: "claude-opus-5-5".into(),
            rate_model: None,
            session_id: "s1".into(),
            project: None,
            totals: UsageTokenTotals {
                uncached_input_tokens: tok,
                cached_input_tokens: 0,
                cache_creation_tokens: 0,
                output_tokens: 0,
                reasoning_tokens: 0,
            },
            cache_creation_1h_tokens: 0,
            reported_cost_usd: None,
            speed: UsageSpeed::Standard,
            dedupe_key: None,
        }]
    }

    #[test]
    fn incremental_resume_handles_append_reset_and_partial_utf8_or_json() {
        let dir = TestTempDir::new("resume");
        let path = dir.path().join("session.jsonl");

        let mut initial = b"{\"tok\":100}\n{\"tok\":200,\"note\":\"".to_vec();
        initial.extend_from_slice(&[0xF0, 0x9F]);
        fs::write(&path, &initial).unwrap();

        let first = read_transcript_file(&path, &["\"tok\""], 0, None, parse_simple_marker_line)
            .expect("first read");
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].totals.uncached_input_tokens, 100);
        assert_eq!(first.next_offset, b"{\"tok\":100}\n".len() as u64);
        assert!(first.guard_hash.is_some());

        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(&[0x98, 0x80]).unwrap();
        f.write_all(b"\"}\n").unwrap();
        drop(f);

        let mut resets = 0usize;
        let second = read_transcript_file_stateful(
            &path,
            &["\"tok\""],
            first.next_offset,
            first.guard_hash,
            &mut resets,
            |r| *r += 1,
            |line, _| parse_simple_marker_line(line),
        )
        .expect("second read");
        assert_eq!(resets, 0);
        assert!(!second.reset_occurred);
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].totals.uncached_input_tokens, 200);

        fs::write(&path, "{\"tok\":300}\n{\"tok\":400}\n").unwrap();
        let mut counts = (resets, 0usize);
        let third = read_transcript_file_stateful(
            &path,
            &["\"tok\""],
            second.next_offset,
            second.guard_hash,
            &mut counts,
            |c| c.0 += 1,
            |line, c| {
                c.1 += 1;
                parse_simple_marker_line(line)
            },
        )
        .expect("third read after rewrite");
        assert_eq!(counts.0, 1);
        assert!(third.reset_occurred);
        assert_eq!(counts.1, 2);
        assert_eq!(third.records.len(), 2);
        assert_eq!(third.records[1].totals.uncached_input_tokens, 400);
    }

    #[test]
    fn reads_zst_transcript_and_collects_matching_files() {
        let dir = TestTempDir::new("zst");
        let zst_path = dir.path().join("archived.jsonl.zst");
        let payload = "{\"tok\":500}\n{\"ignored\":1}\n{\"tok\":700}\n";
        let compressed = zstd::stream::encode_all(payload.as_bytes(), 3).expect("zstd encode");
        fs::write(&zst_path, &compressed).unwrap();
        fs::write(dir.path().join("other.txt"), "skip").unwrap();

        let (files, had_err) = collect_transcript_files(dir.path(), None, 0).expect("collect");
        assert!(!had_err);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].0, zst_path);

        let res = read_transcript_file(&zst_path, &["\"tok\""], 0, None, parse_simple_marker_line)
            .expect("read zst");
        assert!(res.reset_occurred);
        assert_eq!(res.guard_hash, None);
        assert_eq!(res.records.len(), 2);
        assert_eq!(res.records[0].totals.uncached_input_tokens, 500);
        assert_eq!(res.records[1].totals.uncached_input_tokens, 700);
    }

    #[test]
    fn db_wal_fingerprint_ignores_empty_wal_sidecar_created_by_readonly_open() {
        let dir = TestTempDir::new("wal_fp");
        let db = dir.path().join("sample.db");
        let wal = dir.path().join("sample.db-wal");
        fs::write(&db, b"sqlite-main-bytes").unwrap();

        let fp_no_wal = db_wal_fingerprint(&db).expect("fp without wal");
        fs::write(&wal, b"").unwrap();
        let fp_empty_wal = db_wal_fingerprint(&db).expect("fp with 0-byte wal");
        assert_eq!(fp_no_wal, fp_empty_wal);

        fs::write(&wal, vec![1u8; 64]).unwrap();
        let fp_nonempty_wal = db_wal_fingerprint(&db).expect("fp with nonempty wal");
        assert_ne!(fp_no_wal, fp_nonempty_wal);
    }

    #[test]
    fn guard_hash_detects_early_prefix_rewrite_on_large_transcript() {
        let dir = TestTempDir::new("prefix_guard");
        let path = dir.path().join("long.jsonl");

        let mut content = String::from("{\"tok\":100}\n");
        for i in 0..200 {
            content.push_str(&format!(
                "{{\"pad\":\"line-{i:04}-xxxxxxxxxxxxxxxxxxxx\"}}\n"
            ));
        }
        assert!(content.len() > GUARD_BYTES * 2);
        fs::write(&path, &content).unwrap();

        let first = read_transcript_file(&path, &["\"tok\""], 0, None, parse_simple_marker_line)
            .expect("first read");
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.records[0].totals.uncached_input_tokens, 100);

        let rewritten = content.replacen("100", "999", 1) + "{\"tok\":200}\n";
        fs::write(&path, &rewritten).unwrap();

        let second = read_transcript_file(
            &path,
            &["\"tok\""],
            first.next_offset,
            first.guard_hash,
            parse_simple_marker_line,
        )
        .expect("second read");
        assert!(second.reset_occurred);
        assert_eq!(second.records.len(), 2);
        assert_eq!(second.records[0].totals.uncached_input_tokens, 999);
        assert_eq!(second.records[1].totals.uncached_input_tokens, 200);
    }

    #[test]
    fn unterminated_oversized_line_is_counted_once_when_completed() {
        let dir = TestTempDir::new("oversized_once");
        let path = dir.path().join("huge.jsonl");
        let prefix = "{\"tok\":100}\n";
        let mut f = fs::File::create(&path).unwrap();
        use std::io::Write;
        f.write_all(prefix.as_bytes()).unwrap();
        let chunk = vec![b'a'; 1024 * 1024];
        for _ in 0..17 {
            f.write_all(&chunk).unwrap();
        }
        f.flush().unwrap();
        drop(f);

        let first = read_transcript_file(&path, &["\"tok\""], 0, None, parse_simple_marker_line)
            .expect("read unterminated oversized");
        assert_eq!(first.records.len(), 1);
        assert_eq!(first.oversized_lines, 0);
        assert_eq!(first.next_offset, prefix.len() as u64);

        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.write_all(b"\n{\"tok\":200}\n").unwrap();
        f.flush().unwrap();
        drop(f);

        let second = read_transcript_file(
            &path,
            &["\"tok\""],
            first.next_offset,
            first.guard_hash,
            parse_simple_marker_line,
        )
        .expect("read completed oversized");
        assert!(!second.reset_occurred);
        assert_eq!(second.oversized_lines, 1);
        assert_eq!(second.records.len(), 1);
        assert_eq!(second.records[0].totals.uncached_input_tokens, 200);

        let third = read_transcript_file(
            &path,
            &["\"tok\""],
            second.next_offset,
            second.guard_hash,
            parse_simple_marker_line,
        )
        .expect("read after completed oversized");
        assert_eq!(third.oversized_lines, 0);
    }
}
