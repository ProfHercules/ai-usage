use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use walkdir::WalkDir;

use super::types::UsageRecord;

pub const MTIME_SLACK_MS: i64 = 36 * 60 * 60 * 1000;
const MAX_LINE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ZST_DECOMPRESSED_BYTES: u64 = 512 * 1024 * 1024;

#[derive(Clone, Copy)]
struct PrefixHasher {
    s0: u64,
    s1: u64,
    tail: [u8; 8],
    tail_len: usize,
    total_len: u64,
}

impl PrefixHasher {
    const fn new() -> Self {
        Self {
            s0: 0x9e37_79b9_7f4a_7c15,
            s1: 0xbf58_476d_1ce4_e5b9,
            tail: [0; 8],
            tail_len: 0,
            total_len: 0,
        }
    }

    #[inline]
    fn mix_word(&mut self, word: u64) {
        self.s0 = (self.s0 ^ word)
            .wrapping_mul(0x94d0_49bb_1331_11eb)
            .rotate_left(27);
        self.s1 = (self.s1 ^ word.rotate_left(31))
            .wrapping_mul(0xbf58_476d_1ce4_e5b9)
            .rotate_left(33);
        self.s0 = self.s0.wrapping_add(self.s1);
    }

    fn update(&mut self, mut bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.total_len = self.total_len.wrapping_add(bytes.len() as u64);
        if self.tail_len > 0 {
            let need = 8 - self.tail_len;
            if bytes.len() < need {
                self.tail[self.tail_len..self.tail_len + bytes.len()].copy_from_slice(bytes);
                self.tail_len += bytes.len();
                return;
            }
            self.tail[self.tail_len..8].copy_from_slice(&bytes[..need]);
            let word = u64::from_le_bytes(self.tail);
            self.mix_word(word);
            self.tail_len = 0;
            bytes = &bytes[need..];
        }
        let (chunks, rem) = bytes.as_chunks::<8>();
        for &chunk in chunks {
            self.mix_word(u64::from_le_bytes(chunk));
        }
        if !rem.is_empty() {
            self.tail[..rem.len()].copy_from_slice(rem);
            self.tail_len = rem.len();
        }
    }

    fn finish(mut self) -> u64 {
        if self.tail_len > 0 {
            for b in &mut self.tail[self.tail_len..] {
                *b = 0;
            }
            let word = u64::from_le_bytes(self.tail);
            self.mix_word(word);
        }
        let mut h =
            self.s0 ^ self.s1.rotate_left(17) ^ self.total_len.wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^= h >> 30;
        h = h.wrapping_mul(0xbf58_476d_1ce4_e5b9);
        h ^= h >> 27;
        h = h.wrapping_mul(0x94d0_49bb_1331_11eb);
        h ^ (h >> 31)
    }
}

fn hash_full_prefix(file: &mut File, offset: u64) -> Option<PrefixHasher> {
    if offset == 0 {
        return Some(PrefixHasher::new());
    }
    file.seek(SeekFrom::Start(0)).ok()?;
    let mut hasher = PrefixHasher::new();
    let mut remaining = offset;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let want = (remaining as usize).min(buf.len());
        file.read_exact(&mut buf[..want]).ok()?;
        hasher.update(&buf[..want]);
        remaining -= want as u64;
    }
    Some(hasher)
}

pub fn verify_prefix_guard(path: &Path, offset: u64, guard_hash: Option<u64>) -> bool {
    let Some(expected) = guard_hash else {
        return false;
    };
    if offset == 0 {
        return false;
    }
    let Ok(mut file) = File::open(path) else {
        return false;
    };
    let Ok(meta) = file.metadata() else {
        return false;
    };
    if offset > meta.len() {
        return false;
    }
    hash_full_prefix(&mut file, offset).is_some_and(|h| h.finish() == expected)
}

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

#[cfg(unix)]
pub fn file_identity_fingerprint(meta: &fs::Metadata) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    Some(format!(
        "{}:{}:{}:{}",
        meta.dev(),
        meta.ino(),
        meta.mtime(),
        meta.mtime_nsec()
    ))
}

#[cfg(not(unix))]
pub fn file_identity_fingerprint(_meta: &fs::Metadata) -> Option<String> {
    None
}

fn db_file_part(meta: &fs::Metadata) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        format!(
            "{}:{}:{}:{}:{}",
            meta.len(),
            file_mtime_ms(meta),
            meta.dev(),
            meta.ino(),
            meta.mtime_nsec()
        )
    }
    #[cfg(not(unix))]
    {
        format!("{}:{}", meta.len(), file_mtime_ms(meta))
    }
}

pub fn db_wal_fingerprint(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    let main_part = db_file_part(&meta);
    let mut wal_os = path.as_os_str().to_os_string();
    wal_os.push("-wal");
    let wal_path = PathBuf::from(wal_os);
    let wal_part = match fs::metadata(&wal_path) {
        Ok(wm) if wm.len() > 0 => db_file_part(&wm),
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

pub type DiscoveredFile = (PathBuf, u64, i64, Option<String>);

pub fn collect_transcript_files(
    dir: &Path,
    exact_file_name: Option<&str>,
    since_ms: i64,
) -> io::Result<(Vec<DiscoveredFile>, bool)> {
    match dir.try_exists() {
        Ok(false) => {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "directory not found",
            ));
        }
        Err(e) => return Err(e),
        Ok(true) => {}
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
        out.push((
            entry.into_path(),
            meta.len(),
            mtime,
            file_identity_fingerprint(&meta),
        ));
    }
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok((out, had_error))
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    mut hasher: Option<&mut PrefixHasher>,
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
        if let Some(ref mut h) = hasher {
            h.update(&available[..consume]);
        }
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
    pub fingerprint: Option<String>,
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
    let fingerprint = file_identity_fingerprint(&meta);

    let mut can_resume = false;
    let mut streaming_hasher = PrefixHasher::new();
    if !zst
        && resume_offset > 0
        && resume_offset <= file_len
        && let Some(expected_hash) = resume_guard
        && let Some(prefix_hasher) = hash_full_prefix(&mut file, resume_offset)
        && prefix_hasher.finish() == expected_hash
    {
        can_resume = true;
        streaming_hasher = prefix_hasher;
    }

    let reset_occurred = zst || (resume_offset > 0 && !can_resume);
    if reset_occurred {
        on_reset(state);
    }
    let start_offset = if can_resume { resume_offset } else { 0 };
    if !can_resume {
        streaming_hasher = PrefixHasher::new();
    }
    file.seek(SeekFrom::Start(start_offset))?;

    let mut records = Vec::new();
    let mut line_buf = Vec::with_capacity(8192);
    let mut next_offset = start_offset;
    let mut oversized_lines = 0u64;

    if zst {
        let decoder = zstd::stream::read::Decoder::new(file)?;
        let limited = decoder.take(MAX_ZST_DECOMPRESSED_BYTES + 1);
        let mut reader = BufReader::with_capacity(64 * 1024, limited);
        let mut decompressed_bytes = 0u64;
        loop {
            let (n, _, truncated) =
                read_line_bounded(&mut reader, &mut line_buf, MAX_LINE_BYTES, None)?;
            if n == 0 {
                break;
            }
            decompressed_bytes = decompressed_bytes.saturating_add(n as u64);
            if decompressed_bytes > MAX_ZST_DECOMPRESSED_BYTES {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "compressed transcript exceeds decompressed size limit",
                ));
            }
            if truncated {
                oversized_lines += 1;
                if line_buf.capacity() > 256 * 1024 {
                    line_buf = Vec::with_capacity(8192);
                }
                continue;
            }
            if let Ok(line) = std::str::from_utf8(&line_buf) {
                let trimmed = line.trim();
                if !trimmed.is_empty() && has_any_marker(trimmed, markers) {
                    records.extend(parse_line(trimmed, state));
                }
            } else {
                let lossy = String::from_utf8_lossy(&line_buf);
                let trimmed = lossy.trim();
                if !trimmed.is_empty() && has_any_marker(trimmed, markers) {
                    let parsed = parse_line(trimmed, state);
                    if parsed.is_empty() {
                        if serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_err() {
                            oversized_lines += 1;
                        }
                    } else {
                        records.extend(parsed);
                    }
                }
            }
            if line_buf.capacity() > 256 * 1024 {
                line_buf = Vec::with_capacity(8192);
            }
        }
        next_offset = file_len;
        return Ok(TranscriptReadResult {
            records,
            file_size: file_len,
            mtime_ms,
            next_offset,
            guard_hash: None,
            fingerprint,
            reset_occurred: true,
            oversized_lines,
        });
    }

    let mut reader = BufReader::with_capacity(64 * 1024, file);
    loop {
        let mut line_hasher = streaming_hasher;
        let (n, ended_with_nl, truncated) = read_line_bounded(
            &mut reader,
            &mut line_buf,
            MAX_LINE_BYTES,
            Some(&mut line_hasher),
        )?;
        if n == 0 {
            break;
        }
        if truncated {
            if !ended_with_nl {
                break;
            }
            oversized_lines += 1;
            next_offset += n as u64;
            streaming_hasher = line_hasher;
            if line_buf.capacity() > 256 * 1024 {
                line_buf = Vec::with_capacity(8192);
            }
            continue;
        }
        let parsed = std::str::from_utf8(&line_buf).ok().map(str::trim);
        let Some(trimmed) = parsed else {
            if !ended_with_nl {
                break;
            }
            let lossy = String::from_utf8_lossy(&line_buf);
            let lossy_trimmed = lossy.trim();
            if !lossy_trimmed.is_empty() && has_any_marker(lossy_trimmed, markers) {
                let recs = parse_line(lossy_trimmed, state);
                if recs.is_empty() {
                    if serde_json::from_str::<serde::de::IgnoredAny>(lossy_trimmed).is_err() {
                        oversized_lines += 1;
                    }
                } else {
                    records.extend(recs);
                }
            }
            next_offset += n as u64;
            streaming_hasher = line_hasher;
            if line_buf.capacity() > 256 * 1024 {
                line_buf = Vec::with_capacity(8192);
            }
            continue;
        };
        if trimmed.is_empty() {
            next_offset += n as u64;
            streaming_hasher = line_hasher;
            continue;
        }
        if !ended_with_nl && serde_json::from_str::<serde::de::IgnoredAny>(trimmed).is_err() {
            break;
        }
        if has_any_marker(trimmed, markers) {
            records.extend(parse_line(trimmed, state));
        }
        next_offset += n as u64;
        streaming_hasher = line_hasher;
        if line_buf.capacity() > 256 * 1024 {
            line_buf = Vec::with_capacity(8192);
        }
    }

    let guard_hash = (next_offset > 0).then(|| streaming_hasher.finish());
    Ok(TranscriptReadResult {
        records,
        file_size: file_len.max(next_offset),
        mtime_ms,
        next_offset,
        guard_hash,
        fingerprint,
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
        assert!(content.len() > 8192);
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

        let mid_path = dir.path().join("middle_rewrite.jsonl");
        let mut mid_content = String::new();
        for i in 0..160 {
            mid_content.push_str(&format!(
                "{{\"pad\":\"head-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxx\"}}\n"
            ));
        }
        mid_content.push_str("{\"tok\":123}\n");
        for i in 0..160 {
            mid_content.push_str(&format!(
                "{{\"pad\":\"tail-{i:04}-xxxxxxxxxxxxxxxxxxxxxxxx\"}}\n"
            ));
        }
        assert!(mid_content.len() > 14_000);
        fs::write(&mid_path, &mid_content).unwrap();
        let mid_first =
            read_transcript_file(&mid_path, &["\"tok\""], 0, None, parse_simple_marker_line)
                .expect("mid first read");
        assert_eq!(mid_first.records.len(), 1);
        assert_eq!(mid_first.records[0].totals.uncached_input_tokens, 123);

        let mid_rewritten =
            mid_content.replacen("\"tok\":123", "\"tok\":789", 1) + "{\"tok\":456}\n";
        assert_eq!(
            mid_rewritten.len(),
            mid_content.len() + "{\"tok\":456}\n".len()
        );
        fs::write(&mid_path, &mid_rewritten).unwrap();
        let mid_second = read_transcript_file(
            &mid_path,
            &["\"tok\""],
            mid_first.next_offset,
            mid_first.guard_hash,
            parse_simple_marker_line,
        )
        .expect("mid second read");
        assert!(mid_second.reset_occurred);
        assert_eq!(mid_second.records.len(), 2);
        assert_eq!(mid_second.records[0].totals.uncached_input_tokens, 789);
        assert_eq!(mid_second.records[1].totals.uncached_input_tokens, 456);

        let mut h_whole = PrefixHasher::new();
        h_whole.update(mid_content.as_bytes());
        let mut h_chunked = PrefixHasher::new();
        for chunk in mid_content.as_bytes().chunks(13) {
            h_chunked.update(chunk);
        }
        assert_eq!(h_whole.finish(), h_chunked.finish());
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

    #[test]
    fn hybrid_guard_detects_middle_head_tail_rewrites_and_db_inode_replace() {
        let dir = TestTempDir::new("hybrid_guard");
        let path = dir.path().join("big.jsonl");
        let mut body = String::from("{\"tok\":101}\n");
        let filler =
            "{\"pad\":\"0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\"}\n";
        while body.len() < 100 * 1024 {
            body.push_str(filler);
        }
        let mid_marker_pos = body.len();
        body.push_str("{\"tok\":150}\n");
        while body.len() < 220 * 1024 {
            body.push_str(filler);
        }
        body.push_str("{\"tok\":202}\n");
        fs::write(&path, &body).unwrap();

        let mut f = File::open(&path).unwrap();
        let from_file = hash_full_prefix(&mut f, body.len() as u64).unwrap();
        let mut streamed = PrefixHasher::new();
        for chunk in body.as_bytes().chunks(137) {
            streamed.update(chunk);
        }
        assert_eq!(from_file.finish(), streamed.finish());

        let r1 = read_transcript_file(&path, &["\"tok\""], 0, None, parse_simple_marker_line)
            .expect("big first");
        assert_eq!(r1.records.len(), 3);

        let mut af = fs::OpenOptions::new().append(true).open(&path).unwrap();
        af.write_all(b"{\"tok\":303}\n").unwrap();
        drop(af);
        let r2 = read_transcript_file(
            &path,
            &["\"tok\""],
            r1.next_offset,
            r1.guard_hash,
            parse_simple_marker_line,
        )
        .expect("big resume");
        assert!(!r2.reset_occurred);
        assert_eq!(r2.records.len(), 1);
        assert_eq!(r2.records[0].totals.uncached_input_tokens, 303);

        let mut mid_bytes = fs::read(&path).unwrap();
        assert_eq!(
            &mid_bytes[mid_marker_pos..mid_marker_pos + 12],
            b"{\"tok\":150}\n"
        );
        mid_bytes[mid_marker_pos + 7] = b'9';
        mid_bytes.extend_from_slice(b"{\"tok\":350}\n");
        fs::write(&path, &mid_bytes).unwrap();
        let r_mid = read_transcript_file(
            &path,
            &["\"tok\""],
            r2.next_offset,
            r2.guard_hash,
            parse_simple_marker_line,
        )
        .expect("middle rewrite");
        assert!(r_mid.reset_occurred);
        assert!(
            r_mid
                .records
                .iter()
                .any(|r| r.totals.uncached_input_tokens == 950)
        );

        let head_mut = body.replacen("101", "901", 1) + "{\"tok\":303}\n{\"tok\":404}\n";
        fs::write(&path, &head_mut).unwrap();
        let r3 = read_transcript_file(
            &path,
            &["\"tok\""],
            r_mid.next_offset,
            r_mid.guard_hash,
            parse_simple_marker_line,
        )
        .expect("head rewrite");
        assert!(r3.reset_occurred);
        assert_eq!(r3.records[0].totals.uncached_input_tokens, 901);

        let tail_mut = head_mut.replacen("404", "804", 1) + "{\"tok\":505}\n";
        fs::write(&path, &tail_mut).unwrap();
        let r4 = read_transcript_file(
            &path,
            &["\"tok\""],
            r3.next_offset,
            r3.guard_hash,
            parse_simple_marker_line,
        )
        .expect("tail rewrite");
        assert!(r4.reset_occurred);
        assert!(
            r4.records
                .iter()
                .any(|r| r.totals.uncached_input_tokens == 804)
        );

        let large_path = dir.path().join("over_4mb.jsonl");
        let mut large_body = String::with_capacity(4_800_000);
        large_body.push_str("{\"tok\":111}\n");
        while large_body.len() < 2 * 1024 * 1024 {
            large_body.push_str(filler);
        }
        let deep_mid_pos = large_body.len();
        large_body.push_str("{\"tok\":222}\n");
        while large_body.len() < 4_600_000 {
            large_body.push_str(filler);
        }
        large_body.push_str("{\"tok\":333}\n");
        fs::write(&large_path, &large_body).unwrap();

        let lg1 =
            read_transcript_file(&large_path, &["\"tok\""], 0, None, parse_simple_marker_line)
                .expect("large first");
        assert_eq!(lg1.records.len(), 3);
        let mut lf = fs::OpenOptions::new()
            .append(true)
            .open(&large_path)
            .unwrap();
        lf.write_all(b"{\"tok\":444}\n").unwrap();
        drop(lf);
        let lg2 = read_transcript_file(
            &large_path,
            &["\"tok\""],
            lg1.next_offset,
            lg1.guard_hash,
            parse_simple_marker_line,
        )
        .expect("large resume");
        assert!(!lg2.reset_occurred);
        assert_eq!(lg2.records.len(), 1);
        assert_eq!(lg2.records[0].totals.uncached_input_tokens, 444);

        let mut lg_bytes = fs::read(&large_path).unwrap();
        assert_eq!(
            &lg_bytes[deep_mid_pos..deep_mid_pos + 12],
            b"{\"tok\":222}\n"
        );
        lg_bytes[deep_mid_pos + 7] = b'8';
        lg_bytes.extend_from_slice(b"{\"tok\":555}\n");
        fs::write(&large_path, &lg_bytes).unwrap();
        let lg3 = read_transcript_file(
            &large_path,
            &["\"tok\""],
            lg2.next_offset,
            lg2.guard_hash,
            parse_simple_marker_line,
        )
        .expect("large middle rewrite");
        assert!(lg3.reset_occurred);
        assert!(
            lg3.records
                .iter()
                .any(|r| r.totals.uncached_input_tokens == 822)
        );

        #[cfg(unix)]
        {
            let db_path = dir.path().join("same-size.db");
            let tmp_db = dir.path().join("same-size.tmp");
            let exact_t = UNIX_EPOCH + std::time::Duration::from_millis(1_795_000_000_000);
            fs::write(&db_path, vec![1u8; 4096]).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&db_path)
                .unwrap()
                .set_modified(exact_t)
                .unwrap();
            let fp1 = db_wal_fingerprint(&db_path).unwrap();
            fs::write(&tmp_db, vec![2u8; 4096]).unwrap();
            fs::OpenOptions::new()
                .write(true)
                .open(&tmp_db)
                .unwrap()
                .set_modified(exact_t)
                .unwrap();
            fs::rename(&tmp_db, &db_path).unwrap();
            let fp2 = db_wal_fingerprint(&db_path).unwrap();
            assert_ne!(fp1, fp2);
        }

        let bad_utf8_path = dir.path().join("bad_utf8.jsonl");
        let mut raw = Vec::new();
        raw.extend_from_slice(b"{\"tok\":777,\"note\":\"");
        raw.push(0xff);
        raw.extend_from_slice(b"\"}\n");
        raw.extend_from_slice(b"{\"tok\":");
        raw.push(0xfe);
        raw.extend_from_slice(b"}\n");
        fs::write(&bad_utf8_path, &raw).unwrap();
        let bad_res = read_transcript_file(
            &bad_utf8_path,
            &["\"tok\""],
            0,
            None,
            parse_simple_marker_line,
        )
        .expect("read bad utf8");
        assert_eq!(bad_res.records.len(), 1);
        assert_eq!(bad_res.records[0].totals.uncached_input_tokens, 777);
        assert_eq!(bad_res.oversized_lines, 1);
    }
}
