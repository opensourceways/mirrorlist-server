use sha2::{Digest, Sha256, Sha512};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

static HTTP_CLIENT: std::sync::OnceLock<reqwest::blocking::Client> = std::sync::OnceLock::new();
static VERIFY_CACHE: std::sync::OnceLock<Mutex<HashMap<String, CachedVerification>>> =
    std::sync::OnceLock::new();

const VERIFY_TTL: Duration = Duration::from_secs(5);
const MIRROR_BASE: &str = "https://repo.openeuler.org";

struct CachedVerification {
    etag: String,
    verified_at: Instant,
}

pub struct RealtimeHash {
    pub sha512: String,
    pub sha256: String,
    pub size: u64,
}

fn client() -> &'static reqwest::blocking::Client {
    HTTP_CLIENT.get_or_init(|| {
        reqwest::blocking::Client::builder()
            .timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::limited(3))
            .build()
            .expect("Failed to build HTTP client")
    })
}

fn cache() -> &'static Mutex<HashMap<String, CachedVerification>> {
    VERIFY_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

// reqwest::blocking panics when called from a tokio async context.
// metalink-server runs on tokio, so HTTP calls must be dispatched to a
// plain thread. Thread spawn overhead (~50μs) is negligible vs the ~54ms
// network round-trip.
fn spawn_http<F, T>(f: F) -> Option<T>
where
    F: FnOnce() -> Option<T> + Send + 'static,
    T: Send + 'static,
{
    std::thread::spawn(f).join().ok().flatten()
}

fn head_request(url: &str, if_none_match: Option<&str>) -> Option<reqwest::blocking::Response> {
    let url = url.to_string();
    let etag = if_none_match.map(|s| s.to_string());
    spawn_http(move || {
        let mut req = client().head(&url);
        if let Some(e) = &etag {
            req = req.header("If-None-Match", e);
        }
        req.send().ok()
    })
}

fn get_request(url: &str) -> Option<reqwest::blocking::Response> {
    let url = url.to_string();
    spawn_http(move || client().get(&url).send().ok())
}

/// Conditionally verify a repo's repomd.xml hash against the mirror.
///
/// Returns Some(RealtimeHash) when the mirror's repomd.xml differs from
/// what the protobuf cache last recorded — the caller should embed these
/// real-time hashes in the metalink XML instead of the stale cached ones.
/// Returns None when the mirror confirms the content is unchanged (HTTP
/// 304 via ETag), meaning the protobuf cache's hash is still accurate.
///
/// A 5-second TTL verification cache prevents redundant mirror requests
/// when multiple dnf clients query the same repo within seconds.
pub fn verify_repomd(repo_path: &str) -> Option<RealtimeHash> {
    let url = format!("{}/{}/repomd.xml", MIRROR_BASE, repo_path);

    let mut cache_guard = cache().lock().ok()?;

    if let Some(cached) = cache_guard.get(repo_path) {
        if cached.verified_at.elapsed() < VERIFY_TTL {
            return None;
        }
    }

    let cached_etag = cache_guard
        .get(repo_path)
        .map(|c| c.etag.clone())
        .unwrap_or_default();

    let head_resp = head_request(&url, if cached_etag.is_empty() {
        None
    } else {
        Some(&cached_etag)
    })?;

    if head_resp.status() == reqwest::StatusCode::NOT_MODIFIED {
        if let Some(cached) = cache_guard.get_mut(repo_path) {
            cached.verified_at = Instant::now();
        }
        return None;
    }

    if !head_resp.status().is_success() {
        return None;
    }

    let get_resp = get_request(&url)?;
    if !get_resp.status().is_success() {
        return None;
    }

    let new_etag = get_resp
        .headers()
        .get("etag")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let contents = get_resp.bytes().ok()?;
    let sha512 = format!("{:x}", Sha512::digest(&contents));
    let sha256 = format!("{:x}", Sha256::digest(&contents));
    let size = contents.len() as u64;

    cache_guard.insert(
        repo_path.to_string(),
        CachedVerification {
            etag: new_etag,
            verified_at: Instant::now(),
        },
    );

    Some(RealtimeHash {
        sha512,
        sha256,
        size,
    })
}
