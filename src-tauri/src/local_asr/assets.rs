//! Only immutable, pinned data files come from the network. The executable is bundled.
use futures_util::{stream, StreamExt, TryStreamExt};
use openssl::sha::Sha256;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
    time::Duration,
};

const MANIFEST: &str = include_str!("models.json");
pub const MODEL: &str = "r2t2-8bit-2d6d997c";
const BLOCK: u64 = 16 * 1024 * 1024;

#[derive(Clone, Deserialize)]
struct Asset {
    file: String,
    size: u64,
    sha256: String,
    url: String,
}

#[derive(Default)]
pub struct Transfer {
    busy: AtomicBool,
    cancel: AtomicBool,
    received: AtomicU64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelStatus {
    pub supported: bool,
    pub installed: bool,
    pub downloading: bool,
    pub bytes: u64,
    pub total: u64,
}

fn manifest() -> Vec<Asset> {
    serde_json::from_str(MANIFEST).expect("bundled model manifest")
}

fn valid_file(path: &Path, size: u64) -> bool {
    path.symlink_metadata()
        .is_ok_and(|m| m.is_file() && m.len() == size)
}

pub fn installed(dir: &Path) -> bool {
    dir.join(".verified").is_file()
        && manifest()
            .iter()
            .all(|a| valid_file(&dir.join(&a.file), a.size))
}

fn verify(file: &Path, asset: &Asset) -> Result<(), String> {
    if !valid_file(file, asset.size) {
        return Err(format!("模型文件不完整：{}", asset.file));
    }
    let mut hash = Sha256::new();
    let mut f = File::open(file).map_err(io_error)?;
    let mut buf = vec![0; 1024 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(io_error)?;
        if n == 0 {
            break;
        }
        hash.update(&buf[..n]);
    }
    let actual = hash
        .finish()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    if actual != asset.sha256 {
        return Err(format!("模型校验失败：{}", asset.file));
    }
    Ok(())
}

pub async fn verify_installed(dir: PathBuf) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        for asset in manifest() {
            let file = dir.join(&asset.file);
            if let Err(error) = verify(&file, &asset) {
                let _ = fs::remove_file(dir.join(".verified"));
                return Err(error);
            }
        }
        Ok(())
    })
    .await
    .map_err(|_| "模型校验未完成".to_string())?
}

fn io_error(err: std::io::Error) -> String {
    format!("无法保存本地模型：{err}")
}

struct Reset<'a>(&'a AtomicBool);
impl Drop for Reset<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

impl Transfer {
    pub fn status(&self, supported: bool, ready: bool) -> ModelStatus {
        ModelStatus {
            supported,
            installed: ready,
            downloading: self.busy.load(Ordering::Acquire),
            bytes: self.received.load(Ordering::Relaxed),
            total: manifest().iter().map(|a| a.size).sum(),
        }
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
    fn check(&self) -> Result<(), String> {
        if self.cancel.load(Ordering::Relaxed) {
            Err("已暂停下载".to_string())
        } else {
            Ok(())
        }
    }

    pub async fn download(&self, dir: &Path) -> Result<(), String> {
        if self.busy.swap(true, Ordering::AcqRel) {
            return Err("本地模型正在下载".into());
        }
        let _reset = Reset(&self.busy);
        self.cancel.store(false, Ordering::Relaxed);
        self.received.store(0, Ordering::Relaxed);
        let client = reqwest::Client::builder()
            .https_only(true)
            .connect_timeout(Duration::from_secs(12))
            .timeout(Duration::from_secs(120))
            .build()
            .map_err(|_| "无法初始化模型下载")?;
        let assets = manifest();
        let mut parts = Vec::new();
        tokio::fs::create_dir_all(dir).await.map_err(io_error)?;
        for (i, a) in assets.iter().enumerate() {
            let file = dir.join(&a.file);
            tokio::fs::create_dir_all(file.parent().unwrap())
                .await
                .map_err(io_error)?;
            if valid_file(&file, a.size) {
                let hash_asset = a.clone();
                let existing = file.clone();
                if tokio::task::spawn_blocking(move || verify(&existing, &hash_asset).is_ok())
                    .await
                    .unwrap_or(false)
                {
                    self.received.fetch_add(a.size, Ordering::Relaxed);
                    continue;
                }
                tokio::fs::remove_file(&file).await.map_err(io_error)?;
            }
            for start in (0..a.size).step_by(BLOCK as usize) {
                parts.push((i, start));
            }
        }
        stream::iter(parts)
            .map(|(i, s)| self.block(&client, dir, &assets[i], s))
            .buffer_unordered(4)
            .try_collect::<Vec<_>>()
            .await?;
        self.check()?;
        let dir = dir.to_owned();
        tokio::task::spawn_blocking(move || commit(&dir, &assets))
            .await
            .map_err(|_| "模型校验未完成".to_string())?
    }

    async fn block(
        &self,
        client: &reqwest::Client,
        dir: &Path,
        a: &Asset,
        start: u64,
    ) -> Result<(), String> {
        let path = block_path(dir, a, start);
        let end = (start + BLOCK).min(a.size);
        let size = end - start;
        self.check()?;
        if !valid_file(&path, size) {
            let mut bytes = Vec::with_capacity(size as usize);
            for attempt in 0..4 {
                if attempt > 0 {
                    tokio::time::sleep(Duration::from_secs(attempt)).await;
                }
                self.check()?;
                let offset = start + bytes.len() as u64;
                let mut request = client.get(&a.url);
                if size != a.size || offset != 0 {
                    request = request.header("Range", format!("bytes={offset}-{}", end - 1));
                }
                let response = tokio::select! {
                    r=request.send()=>r,
                    _=self.cancelled()=>return Err("已暂停下载".into())
                };
                let Ok(mut res) = response else { continue };
                if res.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                    let range = format!("bytes {offset}-{}/{}", end - 1, a.size);
                    if res
                        .headers()
                        .get("content-range")
                        .and_then(|v| v.to_str().ok())
                        != Some(&range)
                    {
                        continue;
                    }
                } else if !(res.status() == reqwest::StatusCode::OK
                    && size == a.size
                    && offset == 0)
                {
                    continue;
                }
                loop {
                    let chunk = tokio::select! {
                        r=res.chunk()=>r,
                        _=self.cancelled()=>return Err("已暂停下载".into())
                    };
                    let Ok(Some(data)) = chunk else { break };
                    if bytes.len() + data.len() > size as usize {
                        return Err("模型文件大小不符".into());
                    }
                    bytes.extend_from_slice(&data);
                }
                if bytes.len() == size as usize {
                    break;
                }
            }
            if bytes.len() != size as usize {
                return Err("模型下载中断，可继续下载".into());
            }
            tokio::fs::write(&path, bytes).await.map_err(io_error)?;
        }
        self.received.fetch_add(size, Ordering::Relaxed);
        Ok(())
    }

    async fn cancelled(&self) {
        while self.check().is_ok() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

fn block_path(dir: &Path, a: &Asset, offset: u64) -> PathBuf {
    dir.join(format!("{}.{offset}.part", a.file))
}

// A missing marker means the whole installation is unavailable, even across restarts.
fn commit(dir: &Path, assets: &[Asset]) -> Result<(), String> {
    let marker = dir.join(".verified");
    if marker.exists() {
        fs::remove_file(&marker).map_err(io_error)?;
    }
    for a in assets {
        let dst = dir.join(&a.file);
        let parts = (0..a.size)
            .step_by(BLOCK as usize)
            .map(|s| block_path(dir, a, s));
        if !valid_file(&dst, a.size) {
            let tmp = dst.with_extension("assembling");
            let mut out = File::create(&tmp).map_err(io_error)?;
            for p in parts.clone() {
                std::io::copy(&mut File::open(p).map_err(io_error)?, &mut out).map_err(io_error)?;
            }
            out.flush().map_err(io_error)?;
            out.sync_all().map_err(io_error)?;
            drop(out);
            fs::rename(tmp, &dst).map_err(io_error)?;
        }
        let res = verify(&dst, a);
        for p in parts {
            let _ = fs::remove_file(p);
        }
        if let Err(e) = res {
            let _ = fs::remove_file(&dst);
            return Err(e);
        }
    }
    fs::write(marker, MODEL).map_err(io_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn release_has_only_pinned_https_data_files() {
        let files = manifest();
        let mut names = std::collections::HashSet::new();
        for a in &files {
            assert!(a.url.starts_with("https://huggingface.co/"));
            assert!(a.url.ends_with(&a.file));
            assert!(!a.url.contains("/main/") && !a.file.contains(".."));
            assert!(names.insert(a.file.as_str()));
            assert_eq!(a.sha256.len(), 64);
        }
        assert!(names.contains("model.safetensors") && names.contains("MODEL_LICENSE_zh"));
    }
    #[test]
    fn corrupt_download_cannot_be_activated_and_is_repairable() {
        let tmp = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&tmp).unwrap();
        let a = Asset {
            file: "fixture".into(),
            size: 3,
            url: String::new(),
            sha256: "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".into(),
        };
        fs::write(block_path(&tmp, &a, 0), b"bad").unwrap();
        assert!(commit(&tmp, std::slice::from_ref(&a)).is_err());
        assert!(!tmp.join(".verified").exists());
        fs::write(block_path(&tmp, &a, 0), b"abc").unwrap();
        commit(&tmp, &[a]).unwrap();
        assert!(tmp.join(".verified").is_file());
        assert!(!installed(&tmp));
        fs::remove_dir_all(&tmp).unwrap();
    }
}
