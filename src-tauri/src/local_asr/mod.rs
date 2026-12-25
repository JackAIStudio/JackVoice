//! Native Apple Silicon ASR. Microphone capture and WAV durability never wait
//! for a model, a network request or a decoder.
mod assets;
mod pipeline;
mod routing;
mod terms;

pub use assets::ModelStatus;
pub use pipeline::LocalTake;
pub use routing::{AutoPreference, AutoReason, Plan, Route, Router};
pub use terms::Vocabulary;

use base64::{engine::general_purpose::STANDARD, Engine as _};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdin, ChildStdout, Command},
    sync::Mutex,
    time::Instant,
};

const IDLE: Duration = Duration::from_secs(180);
const REQUEST_LIMIT: Duration = Duration::from_secs(35);

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Mode {
    #[default]
    Auto,
    Local,
    Cloud,
}
impl Mode {
    pub fn cloud(self, has_key: bool) -> bool {
        self != Self::Local && has_key
    }
    pub fn local(self, available: bool) -> bool {
        self != Self::Cloud && available
    }
}

/// Fast path only. A route does not prove the speech service is reachable.
/// Check the OS default routes without DNS or a connectivity probe.
#[cfg(target_os = "macos")]
pub fn offline() -> bool {
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
    use system_configuration::network_reachability::{ReachabilityFlags, SCNetworkReachability};
    let routes = [
        SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)),
        SocketAddr::from((Ipv6Addr::UNSPECIFIED, 0)),
    ];
    !routes.into_iter().any(|addr| {
        SCNetworkReachability::from(addr)
            .reachability()
            .is_ok_and(|flags| flags.contains(ReachabilityFlags::REACHABLE))
    })
}

#[cfg(not(target_os = "macos"))]
pub fn offline() -> bool {
    false
}

#[derive(Clone)]
pub struct Engine(Arc<Inner>);
struct Inner {
    directory: PathBuf,
    executable: Option<PathBuf>,
    transfer: assets::Transfer,
    worker: Mutex<Option<Worker>>,
}
struct Worker {
    process: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    used: Instant,
}

#[derive(Deserialize)]
struct Answer {
    text: String,
    error: Option<String>,
}

fn executable() -> Option<PathBuf> {
    if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let mut base = exe.parent()?.parent()?.join("Resources/local-asr");
    if cfg!(debug_assertions) && !base.is_dir() {
        base = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("local-asr-bundle");
    }
    let helper = base.join("JackVoiceASR");
    if !helper.is_file() || !base.join("mlx.metallib").is_file() {
        return None;
    }
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSOperatingSystemVersion, NSProcessInfo};
        if !NSProcessInfo::processInfo().isOperatingSystemAtLeastVersion(NSOperatingSystemVersion {
            majorVersion: 15,
            minorVersion: 0,
            patchVersion: 0,
        }) {
            return None;
        }
    }
    Some(helper)
}

impl Engine {
    pub fn new(data: &Path) -> Self {
        Self(Arc::new(Inner {
            directory: data.join("models").join(assets::MODEL),
            executable: executable(),
            transfer: assets::Transfer::default(),
            worker: Mutex::new(None),
        }))
    }
    pub fn ready(&self) -> bool {
        self.0.executable.is_some() && assets::installed(&self.0.directory)
    }
    pub fn status(&self) -> ModelStatus {
        self.0
            .transfer
            .status(self.0.executable.is_some(), self.ready())
    }
    pub async fn install(&self) -> Result<(), String> {
        if self.0.executable.is_none() {
            return Err("需 Apple 芯片和 macOS 15 或更高版本".into());
        }
        if self.ready() {
            return Ok(());
        }
        self.0.transfer.download(&self.0.directory).await
    }
    pub fn pause(&self) {
        self.0.transfer.cancel();
    }
    /// 让出显存时不排队等待，正在进行的推理不能被新一轮打断。
    pub fn release_idle(&self) {
        if let Ok(mut worker) = self.0.worker.try_lock() {
            worker.take();
        }
    }
    pub async fn shutdown(&self) {
        self.0.worker.lock().await.take();
    }
    fn launch(&self) -> Result<Worker, String> {
        let exe = self.0.executable.as_ref().ok_or("本机不支持离线识别")?;
        let mut cmd = Command::new(exe);
        cmd.arg(&self.0.directory).env_clear();
        for name in ["HOME", "TMPDIR", "LANG"] {
            if let Some(value) = std::env::var_os(name) {
                cmd.env(name, value);
            }
        }
        let mut process = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|_| "本地识别进程启动失败")?;
        let stdin = process.stdin.take().ok_or("本地输入通道未就绪")?;
        let stdout = BufReader::new(process.stdout.take().ok_or("本地输出通道未就绪")?);
        let weak = Arc::downgrade(&self.0);
        let pid = process.id();
        tokio::spawn(async move {
            let mut delay = IDLE;
            loop {
                tokio::time::sleep(delay).await;
                let Some(engine) = weak.upgrade() else { break };
                let mut slot = engine.worker.lock().await;
                let Some(worker) = slot.as_ref() else { break };
                if worker.process.id() != pid {
                    break;
                }
                delay = IDLE.saturating_sub(worker.used.elapsed());
                if delay.is_zero() {
                    slot.take();
                    break;
                }
            }
        });
        Ok(Worker {
            process,
            stdin,
            stdout,
            used: Instant::now(),
        })
    }

    // Taking the worker out until a whole request/response completes prevents
    // a cancelled or timed-out call from donating its reply to the next take.
    async fn request(
        &self,
        op: &str,
        id: &str,
        words: &[String],
        pcm: &[u8],
    ) -> Result<String, String> {
        let mut slot = self.0.worker.lock().await;
        let mut request = serde_json::to_vec(&serde_json::json!({
            "id":id, "op":op,"words":words,"pcm":STANDARD.encode(pcm)
        }))
        .map_err(|_| "无法构造本地识别请求")?;
        request.push(b'\n');
        for attempt in 0..2 {
            let mut worker = match slot.take() {
                Some(mut w) if w.process.id().is_some() => {
                    if matches!(w.process.try_wait(), Ok(None)) {
                        w
                    } else {
                        self.launch()?
                    }
                }
                _ => self.launch()?,
            };
            let answer = tokio::time::timeout(REQUEST_LIMIT, async {
                worker.stdin.write_all(&request).await.ok()?;
                let mut line = String::new();
                worker.stdout.read_line(&mut line).await.ok()?;
                serde_json::from_str::<Answer>(&line).ok()
            })
            .await
            .map_err(|_| "本地识别超时")?;
            if let Some(reply) = answer {
                worker.used = Instant::now();
                *slot = Some(worker);
                return match reply.error {
                    Some(error) => Err(error),
                    None => Ok(reply.text),
                };
            }
            if attempt == 0 && op != "preview" {
                continue;
            }
            break;
        }
        Err("本地识别进程已退出，录音已保留".into())
    }
    pub async fn verify(&self) -> Result<(), String> {
        if !self.ready() {
            return Err("请先下载离线模型".into());
        }
        assets::verify_installed(self.0.directory.clone()).await?;
        self.request("warm", "", &[], &[]).await.map(|_| ())
    }
    pub fn prewarm(&self) {
        let engine = self.clone();
        tauri::async_runtime::spawn(async move {
            if engine.ready() {
                let _ = engine.request("warm", "", &[], &[]).await;
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selection_never_silently_leaves_a_forced_channel() {
        for available in [true, false] {
            assert!(!Mode::Local.cloud(available));
            assert!(!Mode::Cloud.local(available));
            assert_eq!(Mode::Auto.local(available), available);
            assert_eq!(Mode::Auto.cloud(available), available);
        }
        assert_eq!(Mode::default(), Mode::Auto);
    }

    #[test]
    fn only_local_survives_a_restart() {
        let dir = std::env::temp_dir().join(uuid::Uuid::new_v4().to_string());
        let config = crate::settings::AppSettings {
            recognition_mode: Mode::Local,
            ..Default::default()
        };
        crate::settings::save_settings(&dir, &dir, &config).unwrap();
        let saved = crate::settings::load_settings(&dir, &dir, &dir).unwrap();
        assert_eq!(saved.recognition_mode, Mode::Local);
        assert!(!saved.recognition_mode.cloud(true));
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    #[ignore = "manual installer check, writes only under JACKVOICE_QA_ROOT"]
    async fn installer_smoke() {
        let root = PathBuf::from(std::env::var_os("JACKVOICE_QA_ROOT").unwrap());
        assert!(root.join(".qa").is_file());
        let engine = Engine::new(&root);
        engine.install().await.unwrap();
        assert!(engine.ready());
        engine.verify().await.unwrap();
        engine.shutdown().await;
    }

    #[tokio::test]
    #[ignore = "requires packaged native engine, pinned models, and synthetic PCM16 fixture"]
    async fn packaged_offline_smoke() {
        use crate::history::AudioRecorder;
        let root = PathBuf::from(std::env::var_os("JACKVOICE_QA_ROOT").unwrap());
        assert!(root.join(".qa").is_file());
        let exe = PathBuf::from(std::env::var_os("JACKVOICE_QA_HELPER").unwrap());
        let mut engine = Engine::new(&root);
        Arc::get_mut(&mut engine.0).unwrap().executable = Some(exe);
        assert!(engine.ready());
        let pcm = std::fs::read(root.join("test.raw")).unwrap();
        let mut recorder = AudioRecorder::create(&root, &uuid::Uuid::new_v4().to_string()).unwrap();
        let data = root.clone();
        let vocabulary = move || {
            Vocabulary::new(
                &data,
                &[
                    "JackVoice".into(),
                    "Codex".into(),
                    "GitHub".into(),
                    "API Key".into(),
                ],
                &[],
                true,
            )
        };
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let take = LocalTake::new(
            engine.clone(),
            recorder.open_reader().unwrap(),
            vocabulary.clone(),
            move |text| {
                let _ = tx.send(text);
            },
        );
        let first = (pcm.len() / 2) & !1;
        recorder.write_pcm(&pcm[..first]).unwrap();
        assert!(engine.0.worker.lock().await.is_none());
        take.listen();
        let preview = tokio::time::timeout(Duration::from_secs(30), rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert!(!preview.is_empty());
        recorder.write_pcm(&pcm[first..]).unwrap();
        recorder.finish().unwrap();
        let result = take.finish().await.unwrap();
        assert!(
            result.contains("离线模式") && result.contains("GitHub"),
            "{result}"
        );
        assert_eq!(result.matches("离线模式").count(), 1);
        let pid = engine.0.worker.lock().await.as_ref().unwrap().process.id();
        assert_eq!(
            result,
            engine.retry(vocabulary(), &pcm, false).await.unwrap()
        );
        assert!(engine
            .retry(vocabulary(), &vec![0; 64000], false)
            .await
            .unwrap()
            .is_empty());
        assert_eq!(
            pid,
            engine.0.worker.lock().await.as_ref().unwrap().process.id()
        );
        // A pressure eviction or crash while idle must not cost the next utterance.
        engine
            .0
            .worker
            .lock()
            .await
            .as_mut()
            .unwrap()
            .process
            .kill()
            .await
            .unwrap();
        let after_exit = engine.retry(vocabulary(), &pcm, false).await.unwrap();
        assert_eq!(after_exit, result);
        assert_ne!(
            pid,
            engine.0.worker.lock().await.as_ref().unwrap().process.id()
        );
        let mut long = pcm.clone();
        long.resize(32 * 32000, 0);
        long.extend_from_slice(&pcm);
        let long_text = engine.retry(vocabulary(), &long, false).await.unwrap();
        assert_eq!(long_text.matches("离线模式").count(), 2, "{long_text}");
        engine.shutdown().await;
        assert!(engine.0.worker.lock().await.is_none());
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[tokio::test]
    #[ignore = "wall-clock test with a local model and native executable"]
    async fn idle_worker_releases_after_three_minutes() {
        let root = PathBuf::from(std::env::var_os("JACKVOICE_QA_ROOT").unwrap());
        assert!(root.join(".qa").is_file());
        let mut engine = Engine::new(&root);
        let exe = PathBuf::from(std::env::var_os("JACKVOICE_QA_HELPER").unwrap());
        Arc::get_mut(&mut engine.0).unwrap().executable = Some(exe);
        engine.request("warm", "", &[], &[]).await.unwrap();
        let pid = engine.0.worker.lock().await.as_ref().unwrap().process.id();
        let start = Instant::now();
        tokio::time::sleep(IDLE - Duration::from_secs(3)).await;
        assert_eq!(
            pid,
            engine.0.worker.lock().await.as_ref().unwrap().process.id()
        );
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(engine.0.worker.lock().await.is_none());
        engine.request("warm", "", &[], &[]).await.unwrap();
        assert_ne!(
            pid,
            engine.0.worker.lock().await.as_ref().unwrap().process.id()
        );
        eprintln!("released idle model and recovered in {:?}", start.elapsed());
        engine.shutdown().await;
    }
}
