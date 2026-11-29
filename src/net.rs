// Загрузчик на tokio + reqwest. Только HTTP/HTTPS.
// Для akgur используется отдельный клиент: редиректы разрешены только на github.com
// и *.githubusercontent.com.

use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::StreamExt;
use reqwest::header::{ETAG, IF_NONE_MATCH};
use sha2::{Digest, Sha256};

use crate::util::*;

pub struct Job {
    pub url: String,
    pub dest: PathBuf,
    pub size: u64,
    pub sha256: Option<String>,
    /// true: файл из akgur, редиректы только на GitHub
    pub strict: bool,
}

static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
static STRICT_CLIENT: OnceLock<reqwest::Client> = OnceLock::new();

fn client() -> &'static reqwest::Client {
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(180))
            .pool_max_idle_per_host(64)
            .build()
            .expect("failed to build reqwest client")
    })
}

fn github_host(host: &str) -> bool {
    host == "github.com" || host == "githubusercontent.com" || host.ends_with(".githubusercontent.com")
}

fn strict_client() -> &'static reqwest::Client {
    STRICT_CLIENT.get_or_init(|| {
        let policy = reqwest::redirect::Policy::custom(|attempt| {
            let ok = attempt.url().scheme() == "https"
                && attempt.url().host_str().map_or(false, |h| github_host(h));
            if attempt.previous().len() >= 6 {
                attempt.error("too many redirects")
            } else if ok {
                attempt.follow()
            } else {
                attempt.error("redirect to a host that is not GitHub")
            }
        });
        reqwest::Client::builder()
            .user_agent(UA)
            .connect_timeout(Duration::from_secs(8))
            .timeout(Duration::from_secs(300))
            .pool_max_idle_per_host(16)
            .redirect(policy)
            .build()
            .expect("failed to build reqwest client")
    })
}

async fn fetch_http(job: &Job, bytes: &AtomicU64) -> Result<(), String> {
    let c = if job.strict { strict_client() } else { client() };
    let resp = c
        .get(&job.url)
        .send()
        .await
        .map_err(|e| format!("{}: {e}", job.url))?;

    if !resp.status().is_success() {
        return Err(format!("{}: HTTP {}", job.url, resp.status()));
    }

    if let Some(p) = job.dest.parent() {
        let _ = fs::create_dir_all(p);
    }
    let part = with_suffix(&job.dest, ".akg-part");
    let mut f = File::create(&part).map_err(|e| format!("{}: {e}", part.display()))?;
    let mut h = Sha256::new();
    let mut got = 0u64;

    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        f.write_all(&chunk).map_err(|e| e.to_string())?;
        h.update(&chunk);
        got += chunk.len() as u64;
        bytes.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }

    if job.size > 0 && got != job.size {
        let _ = fs::remove_file(&part);
        bytes.fetch_sub(got, Ordering::Relaxed);
        return Err(format!("size mismatch ({got} != {})", job.size));
    }
    if let Some(exp) = &job.sha256 {
        let d = h.finalize();
        if &hex(d.as_slice()) != exp {
            let _ = fs::remove_file(&part);
            bytes.fetch_sub(got, Ordering::Relaxed);
            return Err("sha256 mismatch".into());
        }
    }
    drop(f);
    fs::rename(&part, &job.dest).map_err(|e| e.to_string())
}

pub async fn download_one(job: &Job, bytes: Arc<AtomicU64>) -> Result<(), String> {
    fetch_http(job, &bytes).await
}

/// Скачать один файл по ссылке (для прямых ссылок на .deb), без проверки хеша.
pub fn download_file(url: &str, dest: &Path) -> R<()> {
    let job = Job {
        url: url.to_string(),
        dest: dest.to_path_buf(),
        size: 0,
        sha256: None,
        strict: false,
    };
    let bytes = AtomicU64::new(0);
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(fetch_http(&job, &bytes))
}

pub fn fetch_bytes(url: &str) -> R<Vec<u8>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let resp = client()
            .get(url)
            .send()
            .await
            .map_err(|e| format!("{url}: {e}"))?;
        if !resp.status().is_success() {
            return Err(format!("{url}: HTTP {}", resp.status()));
        }
        let b = resp.bytes().await.map_err(|e| format!("{url}: {e}"))?;
        Ok(b.to_vec())
    })
}

/// Условная загрузка небольшого файла (индекс akgur). Ok(None): не изменился (304).
/// Возвращает данные и новый ETag.
pub fn fetch_conditional(
    url: &str,
    etag: Option<&str>,
    max: u64,
) -> R<Option<(Vec<u8>, Option<String>)>> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| e.to_string())?;
    rt.block_on(async {
        let mut req = strict_client().get(url);
        if let Some(t) = etag {
            req = req.header(IF_NONE_MATCH, t);
        }
        let resp = req.send().await.map_err(|e| format!("{url}: {e}"))?;
        if resp.status() == reqwest::StatusCode::NOT_MODIFIED {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(format!("{url}: HTTP {}", resp.status()));
        }
        if resp.content_length().map_or(false, |n| n > max) {
            return Err(format!("{url}: file is too large"));
        }
        let new_etag = resp
            .headers()
            .get(ETAG)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_string());
        let b = resp.bytes().await.map_err(|e| format!("{url}: {e}"))?;
        if b.len() as u64 > max {
            return Err(format!("{url}: file is too large"));
        }
        Ok(Some((b.to_vec(), new_etag)))
    })
}
