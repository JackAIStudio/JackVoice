use crate::storage;
use serde::{Deserialize, Serialize};
use std::fs::{self, File, OpenOptions};
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

pub const AUDIO_SAMPLE_RATE_HZ: u32 = 16_000;
pub const AUDIO_CHANNELS: u16 = 1;
pub const AUDIO_BITS_PER_SAMPLE: u16 = 16;

const WAV_HEADER_BYTES: u64 = 44;
const AUDIO_DIR_NAME: &str = "audio";
const MAX_RECORDS: usize = 500;

/// history.json 是读-改-写。后台收尾、自动补转写、用户删记录可能同时发生，
/// 交错一次就会丢掉刚写进去的那条。这里把所有写入串起来。
static HISTORY_LOCK: Mutex<()> = Mutex::new(());

fn with_history_lock<T>(action: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    let _guard = HISTORY_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    action()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AudioArtifact {
    /// 文件名始终由应用生成且不包含目录。
    pub file_name: String,
    pub mime_type: String,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub bits_per_sample: u16,
    /// 实际写入本地文件的语音时长。
    pub duration_ms: u64,
    /// 完整 WAV 文件大小（包含 44 字节头）。
    pub size_bytes: u64,
}

/// 保存一次识别所使用的参数快照，便于将来回放同一音频时复现实验基线。
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RecognitionContext {
    /// Retain the capture-time privacy choice even if the user later enables cloud ASR.
    #[serde(default)]
    pub local_only: bool,
    #[serde(default)]
    pub local_result: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_reason: Option<crate::local_asr::AutoReason>,
    #[serde(default)]
    pub hotwords: Vec<String>,
    pub semantic_punctuation_enabled: bool,
    #[serde(default)]
    pub semantic_smoothing_enabled: bool,
    pub max_sentence_silence_ms: u32,
    pub input_gain_db: f32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub input_device_id: String,
}

impl RecognitionContext {
    pub fn take_over_locally(&mut self, reason: crate::local_asr::AutoReason) {
        self.local_result = true;
        self.auto_reason = Some(reason);
    }
}

/// Record the delivery outcome separately from ASR. No target, clipboard,
/// input field or cursor data belongs in history.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum DeliveryStatus {
    Inserted,
    /// The paste command was sent and read, but the editor did not expose an exact edit.
    PasteSent,
    Unconfirmed,
    Interrupted,
    Manual,
    Preview,
    Memo,
    Copied,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryRecord {
    pub id: String,
    pub finished_at_ms: i64,
    pub text: String,
    pub duration_ms: u64,
    pub char_count: u32,
    /// 旧版本历史记录没有音频，反序列化时保持兼容。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub audio: Option<AudioArtifact>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recognition: Option<RecognitionContext>,
    /// completed / noSpeech / failed / localFailed / retrying。旧记录默认视为已完成。
    #[serde(default = "default_recognition_status")]
    pub recognition_status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_status: Option<DeliveryStatus>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recognition_error: String,
    /// 本地录音链路异常时记录原因；此时关联 WAV 可能只包含异常前的音频。
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub recording_error: String,
    /// 用户可能在 Finder 中自行删除 WAV；文字和其他元数据仍然保留。
    #[serde(default)]
    pub audio_missing: bool,
}

fn default_recognition_status() -> String {
    "completed".into()
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HistoryStats {
    pub sessions: u64,
    pub total_duration_ms: u64,
    pub total_chars: u64,
}

#[derive(Debug, Clone, Serialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct HistoryData {
    pub records: Vec<HistoryRecord>,
    pub stats: HistoryStats,
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct HistoryFile {
    #[serde(default)]
    records: Vec<HistoryRecord>,
}

fn history_path(dir: &Path) -> PathBuf {
    dir.join("history.json")
}

fn audio_dir(dir: &Path) -> PathBuf {
    dir.join(AUDIO_DIR_NAME)
}

fn load_records(dir: &Path) -> Vec<HistoryRecord> {
    let mut records = fs::read_to_string(history_path(dir))
        .ok()
        .and_then(|raw| serde_json::from_str::<HistoryFile>(&raw).ok())
        .map(|f| f.records)
        .unwrap_or_default();
    for record in &mut records {
        record.audio_missing = record
            .audio
            .as_ref()
            .and_then(|audio| audio_file_path(dir, &audio.file_name).ok())
            .is_some_and(|path| !path.is_file());
    }
    records
}

fn compute_stats(records: &[HistoryRecord]) -> HistoryStats {
    let mut stats = HistoryStats::default();
    for record in records {
        stats.sessions += 1;
        stats.total_duration_ms += record.duration_ms;
        stats.total_chars += record.char_count as u64;
    }
    stats
}

pub fn load(dir: &Path) -> HistoryData {
    let mut records = load_records(dir);
    records.sort_by(|a, b| b.finished_at_ms.cmp(&a.finished_at_ms));
    let stats = compute_stats(&records);
    HistoryData { records, stats }
}

/// 追加一条听写记录。即使没有识别文字，只要有本地录音也必须保留记录。
/// 首页索引仍裁剪到上限，但 WAV 永远不由应用自动删除。
pub struct HistoryAppend<'a> {
    pub id: String,
    pub text: &'a str,
    pub duration_ms: u64,
    pub audio: Option<AudioArtifact>,
    pub recognition: Option<RecognitionContext>,
    pub recording_error: Option<String>,
    pub recognition_error: Option<String>,
}

pub fn append(dir: &Path, entry: HistoryAppend<'_>) -> Result<(), String> {
    let trimmed = entry.text.trim();
    if trimmed.is_empty() && entry.audio.is_none() {
        return Ok(());
    }
    let recognition_error = entry.recognition_error.unwrap_or_default();
    let recognition_status = if !recognition_error.is_empty() {
        if entry
            .recognition
            .as_ref()
            .is_some_and(|c| c.local_only || c.local_result)
        {
            "localFailed"
        } else {
            "failed"
        }
    } else if trimmed.is_empty() {
        "noSpeech"
    } else {
        "completed"
    };

    with_history_lock(|| {
        let mut records = load_records(dir);
        records.push(HistoryRecord {
            id: entry.id,
            finished_at_ms: chrono::Utc::now().timestamp_millis(),
            text: trimmed.to_string(),
            duration_ms: entry.duration_ms,
            char_count: trimmed.chars().filter(|c| !c.is_whitespace()).count() as u32,
            audio: entry.audio,
            recognition: entry.recognition,
            recognition_status: recognition_status.into(),
            delivery_status: None,
            recognition_error,
            recording_error: entry.recording_error.unwrap_or_default(),
            audio_missing: false,
        });

        if records.len() > MAX_RECORDS {
            let excess = records.len() - MAX_RECORDS;
            records.drain(0..excess);
        }

        persist_records(dir, &records)
    })
}

pub fn set_delivery_status(dir: &Path, id: &str, status: DeliveryStatus) -> Result<(), String> {
    with_history_lock(|| {
        let mut records = load_records(dir);
        let Some(record) = records.iter_mut().find(|record| record.id == id) else {
            return Ok(());
        };
        record.delivery_status = Some(status);
        persist_records(dir, &records)
    })
}

fn persist_records(dir: &Path, records: &[HistoryRecord]) -> Result<(), String> {
    let raw = serde_json::to_vec_pretty(&HistoryFile {
        records: records.to_vec(),
    })
    .map_err(|e| format!("序列化历史记录失败：{e}"))?;
    storage::write_atomic(&history_path(dir), &raw, false)
}

fn remove_history_backup(dir: &Path) -> Result<(), String> {
    let backup = history_path(dir).with_extension("json.bak");
    match fs::remove_file(backup) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!("清理历史记录备份失败：{error}")),
    }
}

pub fn delete_record(dir: &Path, record_id: &str) -> Result<(), String> {
    with_history_lock(|| {
        let mut records = load_records(dir);
        let index = records
            .iter()
            .position(|record| record.id == record_id)
            .ok_or_else(|| "找不到这条历史记录。".to_string())?;
        records.remove(index);
        persist_records(dir, &records)?;
        remove_history_backup(dir)?;
        Ok(())
    })
}

/// 更新一条已有记录的识别结果。录音文件、完成时间和记录 id 保持不变。
pub struct RecognitionPatch {
    pub text: Option<String>,
    pub recognition: Option<RecognitionContext>,
    pub recognition_status: String,
    pub recognition_error: String,
}

pub fn update_recognition(
    dir: &Path,
    record_id: &str,
    patch: RecognitionPatch,
) -> Result<HistoryRecord, String> {
    with_history_lock(|| {
        let mut records = load_records(dir);
        let record = records
            .iter_mut()
            .find(|record| record.id == record_id)
            .ok_or_else(|| "找不到这条历史记录。".to_string())?;
        if let Some(text) = patch.text {
            let trimmed = text.trim().to_string();
            record.char_count = trimmed.chars().filter(|c| !c.is_whitespace()).count() as u32;
            record.text = trimmed;
        }
        if let Some(recognition) = patch.recognition {
            record.recognition = Some(recognition);
        }
        // Older versions don't know the local flags and only upload failed/retrying
        // records with a nonempty error. Keep both legacy paths closed too.
        let protected = local_record(record);
        record.recognition_status = if protected && patch.recognition_status == "failed" {
            "localFailed".into()
        } else {
            patch.recognition_status
        };
        record.recognition_error = if protected && record.recognition_status == "retrying" {
            String::new()
        } else {
            patch.recognition_error
        };
        let updated = record.clone();
        persist_records(dir, &records)?;
        Ok(updated)
    })
}

pub fn record_by_id(dir: &Path, record_id: &str) -> Result<HistoryRecord, String> {
    load_records(dir)
        .into_iter()
        .find(|record| record.id == record_id)
        .ok_or_else(|| "找不到这条历史记录。".to_string())
}

/// 取出可自动重试的失败记录，最近的优先。
pub fn pending_auto_retry_records(dir: &Path) -> Vec<HistoryRecord> {
    let mut records: Vec<HistoryRecord> = load_records(dir)
        .into_iter()
        .filter(record_is_pending_auto_retry)
        .collect();
    records.sort_by(|a, b| b.finished_at_ms.cmp(&a.finished_at_ms));
    records
}

pub fn local_record(record: &HistoryRecord) -> bool {
    record
        .recognition
        .as_ref()
        .is_some_and(|c| c.local_only || c.local_result)
}

pub fn record_is_pending_auto_retry(record: &HistoryRecord) -> bool {
    !local_record(record)
        && record_has_playable_audio(record)
        && matches!(record.recognition_status.as_str(), "failed" | "retrying")
        && is_auto_retryable_recognition_error(&record.recognition_error)
}

pub fn record_has_playable_audio(record: &HistoryRecord) -> bool {
    record.audio.is_some() && !record.audio_missing
}

/// 网络/连接类失败可以自动重试；用户取消和鉴权问题需要人工处理。
pub fn is_auto_retryable_recognition_error(error: &str) -> bool {
    let error = error.trim();
    if error.is_empty() {
        return false;
    }
    if error.contains("用户已取消")
        || error.contains("尚未配置豆包语音 API Key")
        || error.contains("API Key 未通过认证")
        || error.contains("鉴权失败")
        || error.contains("豆包语音服务拒绝访问")
    {
        return false;
    }
    true
}

pub fn read_pcm(dir: &Path, record_id: &str) -> Result<Vec<u8>, String> {
    let wav = read_audio(dir, record_id)?;
    pcm_from_wav(&wav)
}

fn pcm_from_wav(wav: &[u8]) -> Result<Vec<u8>, String> {
    if wav.len() <= WAV_HEADER_BYTES as usize
        || wav.get(0..4) != Some(b"RIFF")
        || wav.get(8..12) != Some(b"WAVE")
    {
        return Err("录音文件损坏，无法重新转写。".into());
    }
    let pcm = wav[WAV_HEADER_BYTES as usize..].to_vec();
    if pcm.len() < 2 || pcm.len() & 1 != 0 {
        return Err("录音文件没有可识别的音频数据。".into());
    }
    Ok(pcm)
}

pub fn ensure_audio_dir(dir: &Path) -> Result<PathBuf, String> {
    let path = audio_dir(dir);
    fs::create_dir_all(&path).map_err(|e| format!("创建录音文件夹失败：{e}"))?;
    Ok(path)
}

/// 将异常退出遗留、已经包含 PCM 的临时 WAV 修复为可播放文件。
/// 没有任何音频的 `.part` 会保留供诊断，不做静默删除。
pub fn recover_partial_audio_files(dir: &Path) -> Result<usize, String> {
    let directory = ensure_audio_dir(dir)?;
    let mut recovered = 0;
    for entry in fs::read_dir(&directory).map_err(|e| format!("读取录音文件夹失败：{e}"))?
    {
        let entry = entry.map_err(|e| format!("读取临时录音失败：{e}"))?;
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with('.') || !name.ends_with(".wav.part") {
            continue;
        }
        let metadata = entry
            .metadata()
            .map_err(|e| format!("读取临时录音大小失败：{e}"))?;
        if metadata.len() <= WAV_HEADER_BYTES {
            continue;
        }
        let pcm_bytes = metadata.len() - WAV_HEADER_BYTES;
        if pcm_bytes > (u32::MAX - 36) as u64 || pcm_bytes & 1 != 0 {
            continue;
        }
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(entry.path())
            .map_err(|e| format!("打开临时录音失败：{e}"))?;
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("定位临时录音失败：{e}"))?;
        file.write_all(&wav_header(pcm_bytes as u32))
            .map_err(|e| format!("修复临时录音文件头失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步修复录音失败：{e}"))?;
        drop(file);

        let final_name = name
            .strip_prefix('.')
            .and_then(|value| value.strip_suffix(".part"))
            .ok_or_else(|| "临时录音文件名无效。".to_string())?;
        let final_path = directory.join(final_name);
        if !final_path.exists() {
            fs::rename(entry.path(), final_path).map_err(|e| format!("提交修复录音失败：{e}"))?;
            recovered += 1;
        }
    }
    Ok(recovered)
}

/// 根据历史记录 id 解析音频路径。调用方不能提供任意文件名。
pub fn audio_path_for_record(dir: &Path, record_id: &str) -> Result<PathBuf, String> {
    let record = load_records(dir)
        .into_iter()
        .find(|record| record.id == record_id)
        .ok_or_else(|| "找不到这条历史记录。".to_string())?;
    let audio = record
        .audio
        .ok_or_else(|| "这条旧记录没有保存音频。".to_string())?;
    let path = audio_file_path(dir, &audio.file_name)?;
    if !path.is_file() {
        return Err("这条记录的音频文件不存在。".into());
    }
    Ok(path)
}

pub fn read_audio(dir: &Path, record_id: &str) -> Result<Vec<u8>, String> {
    let path = audio_path_for_record(dir, record_id)?;
    fs::read(path).map_err(|e| format!("读取音频失败：{e}"))
}

fn audio_file_path(dir: &Path, file_name: &str) -> Result<PathBuf, String> {
    let path = Path::new(file_name);
    let mut components = path.components();
    let is_plain_file_name =
        matches!(components.next(), Some(Component::Normal(_))) && components.next().is_none();
    if !is_plain_file_name || !file_name.ends_with(".wav") {
        return Err("音频文件名无效。".into());
    }
    Ok(audio_dir(dir).join(path))
}

/// 将实际用于识别的 PCM16 数据流式写入临时 WAV，避免长录音常驻内存。
/// 正常听写无论识别是否成功都会调用 `finish`；只有用户明确取消或本地
/// 录音本身失败时，Drop 才清理当前进程里的临时文件。
pub struct AudioRecorder {
    writer: Option<BufWriter<File>>,
    temp_path: PathBuf,
    final_path: PathBuf,
    file_name: String,
    pcm_bytes: u64,
    bytes_since_flush: u64,
    committed: bool,
    preserve_partial_on_drop: bool,
}

impl AudioRecorder {
    pub fn create(dir: &Path, record_id: &str) -> Result<Self, String> {
        let directory = ensure_audio_dir(dir)?;
        let short_id = record_id.chars().take(8).collect::<String>();
        let timestamp = chrono::Local::now().format("%Y-%m-%d_%H-%M-%S");
        let file_name = format!("{timestamp}_{short_id}.wav");
        let final_path = audio_file_path(dir, &file_name)?;
        let temp_path = directory.join(format!(".{file_name}.part"));
        let file = File::create(&temp_path).map_err(|e| format!("创建音频文件失败：{e}"))?;
        let mut writer = BufWriter::new(file);
        writer
            .write_all(&[0_u8; WAV_HEADER_BYTES as usize])
            .map_err(|e| format!("初始化 WAV 文件失败：{e}"))?;
        Ok(Self {
            writer: Some(writer),
            temp_path,
            final_path,
            file_name,
            pcm_bytes: 0,
            bytes_since_flush: 0,
            committed: false,
            preserve_partial_on_drop: false,
        })
    }

    /// Independent offset, retained by the reader until the background job completes.
    pub fn open_reader(&self) -> Result<File, String> {
        File::open(&self.temp_path).map_err(|e| format!("无法打开本地识别录音：{e}"))
    }

    pub fn write_pcm(&mut self, pcm: &[u8]) -> Result<(), String> {
        if pcm.len() & 1 != 0 {
            return Err("PCM16 音频长度不是偶数。".into());
        }
        let next_len = self
            .pcm_bytes
            .checked_add(pcm.len() as u64)
            .ok_or_else(|| "音频文件过大。".to_string())?;
        if next_len > (u32::MAX - 36) as u64 {
            return Err("单次录音超过 WAV 格式的 4 GiB 上限。".into());
        }
        let writer = self
            .writer
            .as_mut()
            .ok_or_else(|| "录音文件已经关闭。".to_string())?;
        writer
            .write_all(pcm)
            .map_err(|e| format!("写入录音失败：{e}"))?;
        self.pcm_bytes = next_len;
        // 捕获到任何有效 PCM 后，异常退出也必须保留临时文件供下次恢复。
        self.preserve_partial_on_drop = true;
        self.bytes_since_flush += pcm.len() as u64;
        // 最多约 100 ms 音频留在用户态缓冲区，异常退出后也能尽量恢复完整。
        if self.bytes_since_flush >= 3_200 {
            writer
                .flush()
                .map_err(|e| format!("刷新录音缓冲失败：{e}"))?;
            self.bytes_since_flush = 0;
        }
        Ok(())
    }

    pub fn finish(mut self) -> Result<AudioArtifact, String> {
        if self.pcm_bytes == 0 {
            return Err("本次录音没有有效音频。".into());
        }
        // 从这里开始任何失败都不应销毁已经捕获的 PCM。下次启动时会
        // 修复并提交这个 `.part`，供用户自行检查或删除。
        self.preserve_partial_on_drop = true;

        let mut writer = self
            .writer
            .take()
            .ok_or_else(|| "录音文件已经关闭。".to_string())?;
        writer
            .flush()
            .map_err(|e| format!("刷新音频文件失败：{e}"))?;
        let header = wav_header(self.pcm_bytes as u32);
        let file = writer.get_mut();
        file.seek(SeekFrom::Start(0))
            .map_err(|e| format!("定位 WAV 文件头失败：{e}"))?;
        file.write_all(&header)
            .map_err(|e| format!("写入 WAV 文件头失败：{e}"))?;
        file.sync_all()
            .map_err(|e| format!("同步 WAV 文件失败：{e}"))?;
        drop(writer);
        fs::rename(&self.temp_path, &self.final_path)
            .map_err(|e| format!("提交录音文件失败：{e}"))?;
        self.committed = true;

        let bytes_per_second = AUDIO_SAMPLE_RATE_HZ as u64
            * AUDIO_CHANNELS as u64
            * (AUDIO_BITS_PER_SAMPLE as u64 / 8);
        Ok(AudioArtifact {
            file_name: self.file_name.clone(),
            mime_type: "audio/wav".into(),
            sample_rate_hz: AUDIO_SAMPLE_RATE_HZ,
            channels: AUDIO_CHANNELS,
            bits_per_sample: AUDIO_BITS_PER_SAMPLE,
            duration_ms: self.pcm_bytes.saturating_mul(1000) / bytes_per_second,
            size_bytes: self.pcm_bytes + WAV_HEADER_BYTES,
        })
    }
}

impl Drop for AudioRecorder {
    fn drop(&mut self) {
        if !self.committed && !self.preserve_partial_on_drop {
            // Windows 不能删除仍被打开的文件，先关闭 BufWriter。
            self.writer.take();
            let _ = fs::remove_file(&self.temp_path);
        }
    }
}

fn wav_header(pcm_bytes: u32) -> [u8; WAV_HEADER_BYTES as usize] {
    let byte_rate = AUDIO_SAMPLE_RATE_HZ * AUDIO_CHANNELS as u32 * AUDIO_BITS_PER_SAMPLE as u32 / 8;
    let block_align = AUDIO_CHANNELS * AUDIO_BITS_PER_SAMPLE / 8;
    let mut header = [0_u8; WAV_HEADER_BYTES as usize];
    header[0..4].copy_from_slice(b"RIFF");
    header[4..8].copy_from_slice(&(36_u32 + pcm_bytes).to_le_bytes());
    header[8..12].copy_from_slice(b"WAVE");
    header[12..16].copy_from_slice(b"fmt ");
    header[16..20].copy_from_slice(&16_u32.to_le_bytes());
    header[20..22].copy_from_slice(&1_u16.to_le_bytes());
    header[22..24].copy_from_slice(&AUDIO_CHANNELS.to_le_bytes());
    header[24..28].copy_from_slice(&AUDIO_SAMPLE_RATE_HZ.to_le_bytes());
    header[28..32].copy_from_slice(&byte_rate.to_le_bytes());
    header[32..34].copy_from_slice(&block_align.to_le_bytes());
    header[34..36].copy_from_slice(&AUDIO_BITS_PER_SAMPLE.to_le_bytes());
    header[36..40].copy_from_slice(b"data");
    header[40..44].copy_from_slice(&pcm_bytes.to_le_bytes());
    header
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> PathBuf {
        std::env::temp_dir().join(format!("jackvoice-history-test-{}", uuid::Uuid::new_v4()))
    }

    #[test]
    fn writes_playable_pcm16_wav_and_reads_it_by_record_id() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let pcm = [0x34_u8, 0x12_u8].repeat(160);
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&pcm).unwrap();
        let artifact = recorder.finish().unwrap();

        append(
            &dir,
            HistoryAppend {
                id: id.clone(),
                text: "测试",
                duration_ms: 10,
                audio: Some(artifact.clone()),
                recognition: None,
                recording_error: None,
                recognition_error: None,
            },
        )
        .unwrap();
        let wav = read_audio(&dir, &id).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(
            u32::from_le_bytes(wav[40..44].try_into().unwrap()),
            pcm.len() as u32
        );
        assert_eq!(&wav[44..], pcm.as_slice());
        assert_eq!(artifact.duration_ms, 10);
        assert_eq!(artifact.size_bytes, (pcm.len() + 44) as u64);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_text_only_history_remains_compatible() {
        let dir = temp_dir();
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            history_path(&dir),
            r#"{"records":[{"id":"old","finishedAtMs":1,"text":"旧记录","durationMs":50,"charCount":3}]}"#,
        )
        .unwrap();

        let data = load(&dir);
        assert_eq!(data.records.len(), 1);
        assert!(data.records[0].audio.is_none());
        assert!(data.records[0].recognition.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn legacy_recognition_engine_is_ignored_and_not_reserialized() {
        let raw = r#"{
            "id":"old-context",
            "finishedAtMs":1,
            "text":"旧识别记录",
            "durationMs":50,
            "charCount":5,
            "recognition":{
                "engine":"volc-seedasr-streaming",
                "hotwords":[],
                "semanticPunctuationEnabled":true,
                "maxSentenceSilenceMs":800,
                "inputGainDb":0,
                "inputDeviceId":""
            }
        }"#;

        let record: HistoryRecord = serde_json::from_str(raw).unwrap();
        assert!(record.recognition.is_some());
        let serialized = serde_json::to_value(record).unwrap();
        assert!(serialized["recognition"].get("engine").is_none());
    }

    #[test]
    fn delivery_metadata_is_separate_from_recognition_and_never_recreates_deleted_records() {
        let dir = temp_dir();
        append(
            &dir,
            HistoryAppend {
                id: "test".into(),
                text: "听写文字",
                duration_ms: 1200,
                audio: None,
                recognition: None,
                recording_error: None,
                recognition_error: None,
            },
        )
        .unwrap();
        let initial = record_by_id(&dir, "test").unwrap();
        assert_eq!(initial.delivery_status, None);
        set_delivery_status(&dir, "test", DeliveryStatus::Unconfirmed).unwrap();
        let record = record_by_id(&dir, "test").unwrap();
        assert_eq!(record.text, initial.text);
        assert_eq!(record.recognition_status, "completed");
        assert_eq!(record.finished_at_ms, initial.finished_at_ms);
        assert_eq!(
            serde_json::to_value(record).unwrap()["deliveryStatus"],
            "unconfirmed"
        );
        set_delivery_status(&dir, "test", DeliveryStatus::PasteSent).unwrap();
        let sent = record_by_id(&dir, "test").unwrap();
        assert_eq!(
            serde_json::to_value(sent).unwrap()["deliveryStatus"],
            "pasteSent"
        );
        set_delivery_status(&dir, "missing", DeliveryStatus::Copied).unwrap();
        assert_eq!(load(&dir).records.len(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_recording_with_pcm_preserves_recoverable_partial_file() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let partial;
        {
            let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
            recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
            partial = recorder.temp_path.clone();
            assert!(partial.exists());
        }
        assert!(partial.exists());
        assert_eq!(recover_partial_audio_files(&dir).unwrap(), 1);
        assert!(dir
            .join(AUDIO_DIR_NAME)
            .join(
                partial
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .trim_start_matches('.')
                    .trim_end_matches(".part")
            )
            .exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn deleting_record_keeps_audio_but_removes_text_and_backup() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        let audio_path = audio_file_path(&dir, &artifact.file_name).unwrap();
        append(
            &dir,
            HistoryAppend {
                id: id.clone(),
                text: "可删除",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: None,
            },
        )
        .unwrap();
        fs::write(history_path(&dir).with_extension("json.bak"), "private").unwrap();

        delete_record(&dir, &id).unwrap();

        assert!(load(&dir).records.is_empty());
        assert!(audio_path.exists());
        assert!(!history_path(&dir).with_extension("json.bak").exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn audio_only_failed_recognition_is_kept() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        append(
            &dir,
            HistoryAppend {
                id,
                text: "",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: Some("没有网络".into()),
            },
        )
        .unwrap();

        let records = load(&dir).records;
        assert_eq!(records.len(), 1);
        assert!(records[0].text.is_empty());
        assert_eq!(records[0].recognition_status, "failed");
        assert_eq!(records[0].recognition_error, "没有网络");
        assert!(records[0].audio.is_some());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn local_recording_failure_is_preserved_in_history() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        append(
            &dir,
            HistoryAppend {
                id,
                text: "",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: Some("录音缓冲区已满".into()),
                recognition_error: None,
            },
        )
        .unwrap();

        let records = load(&dir).records;
        assert_eq!(records.len(), 1);
        assert_eq!(records[0].recording_error, "录音缓冲区已满");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn network_errors_are_auto_retryable_but_cancellations_are_not() {
        assert!(is_auto_retryable_recognition_error(
            "连接火山引擎实时识别失败：TLS error: connection closed via error",
        ));
        assert!(is_auto_retryable_recognition_error(
            "录音结束前实时识别尚未连接完成"
        ));
        assert!(!is_auto_retryable_recognition_error("用户已取消文字识别"));
        assert!(!is_auto_retryable_recognition_error(
            "尚未配置豆包语音 API Key"
        ));
        assert!(!is_auto_retryable_recognition_error(
            "API Key 未通过认证。请确认填写的是豆包语音控制台"
        ));
        assert!(!is_auto_retryable_recognition_error(""));
    }

    #[test]
    fn update_recognition_fills_failed_transcript() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        append(
            &dir,
            HistoryAppend {
                id: id.clone(),
                text: "",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: Some("没有网络".into()),
            },
        )
        .unwrap();

        let updated = update_recognition(
            &dir,
            &id,
            RecognitionPatch {
                text: Some("补上的转写".into()),
                recognition: None,
                recognition_status: "completed".into(),
                recognition_error: String::new(),
            },
        )
        .unwrap();
        assert_eq!(updated.text, "补上的转写");
        assert_eq!(updated.char_count, 5);
        assert_eq!(updated.recognition_status, "completed");
        assert!(updated.recognition_error.is_empty());
        assert_eq!(pending_auto_retry_records(&dir).len(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_reason_is_optional_and_only_the_reason_is_persisted() {
        use crate::local_asr::AutoReason;
        let old = serde_json::json!({
            "semanticPunctuationEnabled":true,"maxSentenceSilenceMs":0,"inputGainDb":0
        });
        let mut context: RecognitionContext = serde_json::from_value(old).unwrap();
        assert!(context.auto_reason.is_none());
        assert!(serde_json::to_value(&context)
            .unwrap()
            .get("autoReason")
            .is_none());
        context.auto_reason = Some(AutoReason::GpuBusy);
        assert_eq!(
            serde_json::to_value(&context).unwrap()["autoReason"],
            "gpuBusy"
        );
        context.auto_reason = Some(AutoReason::CloudPreferred);
        assert_eq!(
            serde_json::to_value(&context).unwrap()["autoReason"],
            "cloudPreferred"
        );
        context.take_over_locally(AutoReason::CloudInterrupted);
        let mut saved = serde_json::to_value(context).unwrap();
        assert_eq!(saved["autoReason"], "cloudInterrupted");
        assert_eq!(saved["localResult"], true);
        assert_eq!(saved["localOnly"], false);
        saved["autoReason"] = serde_json::json!("newerVersion");
        let recovered: RecognitionContext = serde_json::from_value(saved).unwrap();
        assert_eq!(recovered.auto_reason, Some(AutoReason::Unknown));
    }

    #[test]
    fn local_failure_and_interrupted_local_retry_never_join_the_cloud_queue() {
        for (local_only, local_result) in [(true, false), (false, true), (true, true)] {
            let dir = temp_dir();
            let id = uuid::Uuid::new_v4().to_string();
            let mut rec = AudioRecorder::create(&dir, &id).unwrap();
            rec.write_pcm(&[1, 0, 2, 0]).unwrap();
            append(
                &dir,
                HistoryAppend {
                    id: id.clone(),
                    text: "",
                    duration_ms: 1,
                    audio: Some(rec.finish().unwrap()),
                    recognition: Some(RecognitionContext {
                        local_only,
                        local_result,
                        auto_reason: None,
                        hotwords: vec![],
                        semantic_punctuation_enabled: true,
                        semantic_smoothing_enabled: false,
                        max_sentence_silence_ms: 0,
                        input_gain_db: 0.,
                        input_device_id: String::new(),
                    }),
                    recording_error: None,
                    recognition_error: Some("网络中断".into()),
                },
            )
            .unwrap();
            assert!(pending_auto_retry_records(&dir).is_empty());
            update_recognition(
                &dir,
                &id,
                RecognitionPatch {
                    text: None,
                    recognition: None,
                    recognition_status: "retrying".into(),
                    recognition_error: "网络中断".into(),
                },
            )
            .unwrap();
            assert!(pending_auto_retry_records(&dir).is_empty());
            let retrying = record_by_id(&dir, &id).unwrap();
            assert!(local_record(&retrying));
            assert!(retrying.recognition_error.is_empty());
            fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn cancelled_failed_records_are_not_auto_retried() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        append(
            &dir,
            HistoryAppend {
                id,
                text: "",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: Some("用户已取消文字识别".into()),
            },
        )
        .unwrap();
        assert!(pending_auto_retry_records(&dir).is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_pcm_strips_wav_header() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let pcm = [0_u8, 0, 1, 0];
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&pcm).unwrap();
        let artifact = recorder.finish().unwrap();
        append(
            &dir,
            HistoryAppend {
                id: id.clone(),
                text: "",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: Some("没有网络".into()),
            },
        )
        .unwrap();
        assert_eq!(read_pcm(&dir, &id).unwrap(), pcm);
        let pending = pending_auto_retry_records(&dir);
        assert_eq!(pending.len(), 1);
        assert!(record_is_pending_auto_retry(&pending[0]));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_audio_is_reported_without_removing_history() {
        let dir = temp_dir();
        let id = uuid::Uuid::new_v4().to_string();
        let mut recorder = AudioRecorder::create(&dir, &id).unwrap();
        recorder.write_pcm(&[0, 0, 1, 0]).unwrap();
        let artifact = recorder.finish().unwrap();
        let audio_path = audio_file_path(&dir, &artifact.file_name).unwrap();
        append(
            &dir,
            HistoryAppend {
                id,
                text: "用户自行删除录音",
                duration_ms: 1,
                audio: Some(artifact),
                recognition: None,
                recording_error: None,
                recognition_error: None,
            },
        )
        .unwrap();
        fs::remove_file(audio_path).unwrap();

        let records = load(&dir).records;
        assert_eq!(records.len(), 1);
        assert!(records[0].audio_missing);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn recovers_pcm_from_an_interrupted_partial_wav() {
        let dir = temp_dir();
        let directory = ensure_audio_dir(&dir).unwrap();
        let partial = directory.join(".2026-08-10_12-00-00_deadbeef.wav.part");
        let pcm = [0_u8, 0, 1, 0];
        let mut bytes = vec![0_u8; WAV_HEADER_BYTES as usize];
        bytes.extend_from_slice(&pcm);
        fs::write(&partial, bytes).unwrap();

        assert_eq!(recover_partial_audio_files(&dir).unwrap(), 1);

        let recovered = directory.join("2026-08-10_12-00-00_deadbeef.wav");
        let wav = fs::read(recovered).unwrap();
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[44..], pcm.as_slice());
        let _ = fs::remove_dir_all(&dir);
    }

    /// 并发写历史不能互相覆盖。
    ///
    /// 收尾、自动补转写、用户删记录都是读-改-写：各自读到同一份旧列表，
    /// 加完自己那条再整体写回，后来的会盖掉先写的。这里用多条线程同时追加
    /// 验证锁生效——去掉 HISTORY_LOCK 这条测试会丢记录。
    #[test]
    fn concurrent_appends_do_not_drop_records() {
        let dir = temp_dir();
        let total = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(total));
        let mut handles = Vec::new();

        for index in 0..total {
            let dir = dir.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                append(
                    &dir,
                    HistoryAppend {
                        id: format!("record-{index}"),
                        text: "并发写入",
                        duration_ms: 10,
                        audio: None,
                        recognition: None,
                        recording_error: None,
                        recognition_error: None,
                    },
                )
                .unwrap();
            }));
        }

        for handle in handles {
            handle.join().unwrap();
        }

        let mut ids: Vec<String> = load(&dir).records.into_iter().map(|r| r.id).collect();
        ids.sort();
        assert_eq!(ids.len(), total, "并发追加丢了记录：{ids:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
