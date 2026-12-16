//! Content-hash cache backing `md5:`/`sha1:`/`sha256:`/`crc32:` and `dupe:`. Kept per path and
//! mtime in %LOCALAPPDATA%\Mosaic\hashcache.bin (same shape as `metadata.rs`); a sync only reads
//! new or changed files, hashing all four algorithms together in one read pass.
//! ponytail: files over HASH_MAX_BYTES are skipped by the background sync — not worth hashing a
//! multi-GB file on every drive just to enable dupe/hash search on it. Raise the cap if needed.

use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use md5::Md5;
use parking_lot::{Mutex, RwLock};
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Digest, Sha256};

use crate::application::index::Hit;
use crate::application::SearchOptions;
use crate::backend::SearchHandle;

const SKIP: &str = r"!path:\appdata\ !path:c:\windows\ !path:$recycle.bin";
const HASH_MAX_BYTES: i64 = 200 << 20;
const BATCH: usize = 64;
/// Mid-run checkpoint (an append, see `kvlog`): a closed app redoes at most this much hashing.
pub const SAVE_EVERY: Duration = Duration::from_secs(300);
/// A sync lists only what was modified since yesterday; the whole candidate set (millions of paths over the pipe,
/// ~45 MB a minute while such a query was up) only this often, to see deletions and copies (which keep their mtime).
pub const FULL_EVERY: Duration = Duration::from_secs(1800);
static LISTED: Mutex<Option<Instant>> = Mutex::new(None);
fn workers() -> usize {
    std::thread::available_parallelism().map_or(4, |n| (n.get() / 2).max(2))
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub struct Hashes {
    pub md5: [u8; 16],
    pub sha1: [u8; 20],
    pub sha256: [u8; 32],
    pub crc32: u32,
}

/// path (lowercased) → (mtime ms, size, hashes)
type Files = HashMap<String, (i64, i64, Hashes)>;

static FILES: RwLock<Option<Files>> = RwLock::new(None);
static GEN: AtomicUsize = AtomicUsize::new(0);
static PROGRESS: Mutex<Option<(usize, usize)>> = Mutex::new(None);
static SYNCED: Mutex<Option<Instant>> = Mutex::new(None);
static ERROR: Mutex<Option<String>> = Mutex::new(None);

fn store() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("Mosaic").join("hashcache.bin")
}

pub fn generation() -> usize {
    GEN.load(Ordering::Relaxed)
}
/// Bring the cache up to date in the background: at most once a minute, never twice at a time.
/// Only called when a query actually uses a hash/dupe function.
pub fn sync(h: SearchHandle) {
    {
        let mut s = SYNCED.lock();
        if PROGRESS.lock().is_some() || s.is_some_and(|t| t.elapsed() < Duration::from_secs(60)) {
            return;
        }
        *s = Some(Instant::now());
        *PROGRESS.lock() = Some((0, 0));
    }
    std::thread::spawn(move || {
        let r = run(&h);
        *ERROR.lock() = r.err();
        *PROGRESS.lock() = None;
        GEN.fetch_add(1, Ordering::Relaxed);
    });
}

fn run(h: &SearchHandle) -> Result<(), String> {
    if FILES.read().is_none() {
        *FILES.write() = Some(crate::kvlog::load(&store()));
        GEN.fetch_add(1, Ordering::Relaxed);
    }
    let full = LISTED.lock().is_none_or(|t| t.elapsed() > FULL_EVERY);
    let since = if full { "" } else { " dm:yesterday.." };
    let mut now: HashMap<String, (i64, i64)> = HashMap::new();
    for offset in (0..).step_by(100_000) {
        let opts = SearchOptions { query: format!("size:<{HASH_MAX_BYTES} {SKIP}{since}"), limit: 100_000, offset, ..SearchOptions::default() };
        let r = h.search(&opts);
        if let Some(e) = r.error {
            return Err(e);
        }
        let n = r.hits.len();
        now.extend(r.hits.into_iter().filter(|x| !x.is_dir).map(|x| (x.path.to_lowercase(), (x.modified, x.size))));
        if n < opts.limit {
            break;
        }
    }
    // what changed since the last save, for `kvlog`: the files gone (now), then each batch hashed
    let unsaved: Mutex<Vec<String>>;
    let todo: Vec<String> = {
        let mut g = FILES.write();
        let files = g.as_mut().unwrap();
        let gone: Vec<String> = if full { files.keys().filter(|p| !now.contains_key(*p)).cloned().collect() } else { Vec::new() };
        for p in &gone {
            files.remove(p);
        }
        unsaved = Mutex::new(gone);
        if full {
            *LISTED.lock() = Some(Instant::now());
        }
        now.iter().filter(|(p, (m, _))| files.get(*p).is_none_or(|e| e.0 != *m)).map(|(p, _)| p.clone()).collect()
    };
    *PROGRESS.lock() = Some((0, todo.len()));
    let queue = Mutex::new(todo.chunks(BATCH).collect::<Vec<_>>());
    let saved = Mutex::new(Instant::now());
    std::thread::scope(|s| {
        for _ in 0..workers() {
            let (queue, now, saved, unsaved) = (&queue, &now, &saved, &unsaved);
            s.spawn(move || loop {
                let next = queue.lock().pop();
                let Some(chunk) = next else { break };
                // hashed before taking the lock: reading 64 files held every hash/dupe search (and the other
                // workers) behind it
                let done: Vec<(&String, Hashes)> = chunk.iter().filter_map(|p| Some((p, hash_file(p)?))).collect();
                let mut g = FILES.write();
                let files = g.as_mut().unwrap();
                for (p, hashes) in done {
                    let (m, size) = now[p];
                    files.insert(p.clone(), (m, size, hashes));
                }
                drop(g);
                unsaved.lock().extend(chunk.iter().cloned());
                if let Some(pr) = PROGRESS.lock().as_mut() {
                    pr.0 += chunk.len();
                }
                GEN.fetch_add(1, Ordering::Relaxed);
                let mut s = saved.lock();
                if s.elapsed() > SAVE_EVERY {
                    *s = Instant::now();
                    let _ = save(unsaved);
                }
            });
        }
    });
    save(&unsaved)
}

fn save(unsaved: &Mutex<Vec<String>>) -> Result<(), String> {
    let changed = std::mem::take(&mut *unsaved.lock());
    let r = crate::kvlog::save(&store(), FILES.read().as_ref().unwrap(), &changed);
    if r.is_err() {
        unsaved.lock().extend(changed); // tried again next time
    }
    r
}

/// Read `path` once, feeding all four hashers at the same time.
fn hash_file(path: &str) -> Option<Hashes> {
    let mut f = std::fs::File::open(path).ok()?;
    let (mut md5, mut sha1, mut sha256, mut crc) = (Md5::new(), Sha1::new(), Sha256::new(), crc32fast::Hasher::new());
    let mut buf = [0u8; 64 << 10];
    loop {
        let n = f.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        md5.update(&buf[..n]);
        sha1.update(&buf[..n]);
        sha256.update(&buf[..n]);
        crc.update(&buf[..n]);
    }
    Some(Hashes { md5: md5.finalize().into(), sha1: sha1.finalize().into(), sha256: sha256.finalize().into(), crc32: crc.finalize() })
}

pub fn get(path: &str) -> Option<Hashes> {
    FILES.read().as_ref()?.get(&path.to_lowercase()).map(|(_, _, h)| h.clone())
}

/// `path`'s SHA-256, SHA-1, MD5 or CRC32 (`alg` 0 to 3), in hex: read now, as the file is.
pub fn hash_hex(path: &str, alg: usize) -> Option<String> {
    let h = hash_file(path)?;
    Some(match alg {
        0 => to_hex(&h.sha256),
        1 => to_hex(&h.sha1),
        2 => to_hex(&h.md5),
        _ => format!("{:08x}", h.crc32),
    })
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Which of the four algorithms a `md5:`/`sha1:`/`sha256:`/`crc32:` token asked for, and the
/// lowercased hex value to match.
#[derive(Clone, PartialEq, Debug)]
pub enum HashQuery {
    Md5(String),
    Sha1(String),
    Sha256(String),
    Crc32(String),
    /// `dupe:` — no value, just "only files with an identical twin".
    Dupe,
}

/// Pull a `md5:`/`sha1:`/`sha256:`/`crc32:`/`dupe:` token out of `query`, returning the remaining
/// query and the parsed function (the last one wins if more than one appears — combining two hash
/// functions or hash+dupe in one query isn't supported, matching `distinct:`'s single-field rule).
pub fn extract_hash(query: &str) -> (String, Option<HashQuery>) {
    let mut found = None;
    let mut rest = Vec::new();
    for word in query.split_whitespace() {
        let hq = [("md5:", HashQuery::Md5 as fn(String) -> HashQuery), ("sha1:", HashQuery::Sha1), ("sha256:", HashQuery::Sha256), ("crc32:", HashQuery::Crc32)]
            .into_iter()
            .find_map(|(prefix, wrap)| word.get(..prefix.len()).filter(|p| p.eq_ignore_ascii_case(prefix)).map(|_| wrap(word[prefix.len()..].to_lowercase())));
        if let Some(hq) = hq {
            if !matches!(&hq, HashQuery::Md5(v) | HashQuery::Sha1(v) | HashQuery::Sha256(v) | HashQuery::Crc32(v) if v.is_empty()) {
                found = Some(hq);
            }
            continue;
        }
        if word.eq_ignore_ascii_case("dupe:") {
            found = Some(HashQuery::Dupe);
            continue;
        }
        rest.push(word);
    }
    (rest.join(" "), found)
}

/// Whether `path`'s cached hash matches a `md5:`/`sha1:`/`sha256:`/`crc32:` query. A path not yet
/// hashed by the background sync never matches (same "empty until synced" behavior as `metadata.rs`).
pub fn matches(path: &str, hq: &HashQuery) -> bool {
    let Some(h) = get(path) else { return false };
    match hq {
        HashQuery::Md5(v) => &to_hex(&h.md5) == v,
        HashQuery::Sha1(v) => &to_hex(&h.sha1) == v,
        HashQuery::Sha256(v) => &to_hex(&h.sha256) == v,
        HashQuery::Crc32(v) => format!("{:08x}", h.crc32) == *v,
        HashQuery::Dupe => false, // handled separately by `dupes_among`, not a per-path hash compare
    }
}

/// The files among `hits` with an identical twin there (same size, same SHA-256), each set of twins together, the
/// biggest first. Only files whose size another one shares are read, so it needs no full sync: a hash cached for the
/// same mtime is reused, a new one cached for the next search. Empty files are left out (all alike, none a copy).
/// ponytail: hashes made here live until the app closes (the sync saves its own); save them too if reruns get slow.
pub fn dupes_among(hits: Vec<Hit>) -> Vec<Hit> {
    use rayon::prelude::*;
    {
        let mut g = FILES.write();
        if g.is_none() {
            *g = Some(crate::kvlog::load(&store()));
        }
    }
    let mut by_size: HashMap<i64, Vec<Hit>> = HashMap::new();
    for h in hits.into_iter().filter(|h| !h.is_dir && h.size > 0) {
        by_size.entry(h.size).or_default().push(h);
    }
    let todo: Vec<Hit> = by_size.into_values().filter(|g| g.len() > 1).flatten().collect();
    let hashed: Vec<(Hit, [u8; 32])> = todo
        .into_par_iter()
        .filter_map(|h| {
            let key = h.path.to_lowercase();
            let cached = FILES.read().as_ref().and_then(|f| f.get(&key).filter(|e| e.0 == h.modified && e.1 == h.size).map(|e| e.2.sha256));
            let sha = match cached {
                Some(sha) => sha,
                None => {
                    let hashes = hash_file(&h.path)?;
                    let sha = hashes.sha256;
                    if let Some(f) = FILES.write().as_mut() {
                        f.insert(key, (h.modified, h.size, hashes));
                    }
                    sha
                }
            };
            Some((h, sha))
        })
        .collect();
    let mut groups: HashMap<(i64, [u8; 32]), Vec<Hit>> = HashMap::new();
    for (h, sha) in hashed {
        groups.entry((h.size, sha)).or_default().push(h);
    }
    let mut groups: Vec<_> = groups.into_iter().filter(|g| g.1.len() > 1).collect();
    groups.sort_by(|a, b| b.0 .0.cmp(&a.0 .0).then(a.0 .1.cmp(&b.0 .1)));
    groups
        .into_iter()
        .flat_map(|(_, mut g)| {
            g.sort_by_cached_key(|h| h.path.to_lowercase());
            g
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hash_hex_gives_each_algorithm_in_menu_order() {
        let p = std::env::temp_dir().join("mosaic_hash_hex_test.txt");
        std::fs::write(&p, "abc").unwrap();
        let p = p.to_str().unwrap();
        assert_eq!(hash_hex(p, 0).unwrap(), "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
        assert_eq!(hash_hex(p, 1).unwrap(), "a9993e364706816aba3e25717850c26c9cd0d89d");
        assert_eq!(hash_hex(p, 2).unwrap(), "900150983cd24fb0d6963f7d28e17f72");
        assert_eq!(hash_hex(p, 3).unwrap(), "352441c2");
        let _ = std::fs::remove_file(p);
    }

    #[test]
    fn extract_hash_pulls_the_function_and_cleans_the_query() {
        let (rest, hq) = extract_hash("report crc32:deadbeef memo");
        assert_eq!(rest, "report memo");
        assert_eq!(hq, Some(HashQuery::Crc32("deadbeef".into())));

        let (rest, hq) = extract_hash("dupe: ext:jpg");
        assert_eq!(rest, "ext:jpg");
        assert_eq!(hq, Some(HashQuery::Dupe));

        let (rest, hq) = extract_hash("just a name search");
        assert_eq!(rest, "just a name search");
        assert_eq!(hq, None);

        // A bare `md5:` (no value) is dropped, like an empty `content:`.
        let (rest, hq) = extract_hash("md5: report");
        assert_eq!(rest, "report");
        assert_eq!(hq, None);
    }

    #[test]
    fn hash_file_matches_hand_verified_crc32_of_known_bytes() {
        let dir = std::env::temp_dir().join(format!("rn-hashcache-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("known.txt");
        std::fs::write(&path, b"hello world").unwrap();
        let h = hash_file(path.to_str().unwrap()).unwrap();
        // crc32("hello world") is a well-known test vector.
        assert_eq!(h.crc32, 0x0d4a1185);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dupes_among_groups_twins_by_content_biggest_first() {
        let dir = std::env::temp_dir().join(format!("rn-dupes-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mk = |name: &str, data: &[u8]| {
            let p = dir.join(name);
            std::fs::write(&p, data).unwrap();
            Hit { name: name.into(), path: p.to_string_lossy().into_owned(), size: data.len() as i64, modified: 1, created: 0, accessed: 0, attributes: 0, is_dir: false }
        };
        let hits = vec![
            mk("small_b.txt", b"abc"),
            mk("big_a.txt", b"0123456789"),
            mk("decoy.txt", b"0123456780"), // same size as big_*, other bytes
            mk("small_a.txt", b"abc"),
            mk("big_b.txt", b"0123456789"),
            mk("alone.txt", b"xyzw"),
            mk("empty_a.txt", b""),
            mk("empty_b.txt", b""), // alike, but empty: not a copy worth listing
        ];
        let names: Vec<String> = dupes_among(hits).into_iter().map(|h| h.name).collect();
        assert_eq!(names, ["big_a.txt", "big_b.txt", "small_a.txt", "small_b.txt"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
