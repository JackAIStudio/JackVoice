use super::{Engine, Vocabulary};
use std::{fs::File, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncSeekExt, SeekFrom},
    sync::watch,
    task::JoinHandle,
};

const SECOND: usize = 32_000;
const PREVIEW: usize = 15_360;
const MAX_BLOCK: usize = 30 * SECOND;
const HEADER: u64 = 44;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Standby,
    Preview,
    Finish,
}

/// A second file descriptor follows the durable WAV through its atomic rename.
/// No producer backpressure and no unbounded in-memory audio backlog.
pub struct LocalTake {
    phase: watch::Sender<Phase>,
    task: JoinHandle<Result<String, String>>,
}

impl LocalTake {
    pub fn new(
        engine: Engine,
        file: File,
        vocab: impl FnOnce() -> Vocabulary + Send + 'static,
        callback: impl Fn(String) + Send + 'static,
    ) -> Self {
        let (phase, rx) = watch::channel(Phase::Standby);
        let task = tokio::spawn(play(engine, file, vocab, rx, callback));
        Self { phase, task }
    }
    pub fn listen(&self) {
        self.phase.send_if_modified(|p| {
            if *p == Phase::Standby {
                *p = Phase::Preview;
                true
            } else {
                false
            }
        });
    }
    pub async fn finish(self) -> Result<String, String> {
        let _ = self.phase.send(Phase::Finish);
        self.task
            .await
            .map_err(|_| "本地识别任务已结束".to_string())?
    }
}

fn cut_at(pcm: &[u8]) -> usize {
    // Find the quietest 100 ms between seconds 18 and 26. Never lose or duplicate a sample.
    let from = 18 * SECOND;
    let step = SECOND / 10;
    let pos = pcm[from..26 * SECOND]
        .chunks_exact(step)
        .enumerate()
        .min_by_key(|(_, c)| {
            c.chunks_exact(2)
                .map(|s| i16::from_le_bytes([s[0], s[1]]).unsigned_abs() as u64)
                .sum::<u64>()
        })
        .map(|(i, _)| i)
        .unwrap_or(0);
    from + pos * step + step / 2
}

async fn play(
    engine: Engine,
    file: File,
    make_vocab: impl FnOnce() -> Vocabulary + Send + 'static,
    mut rx: watch::Receiver<Phase>,
    notify: impl Fn(String) + Send,
) -> Result<String, String> {
    while *rx.borrow_and_update() == Phase::Standby {
        if rx.changed().await.is_err() {
            return Ok(String::new());
        }
    }
    let vocab = tokio::task::spawn_blocking(make_vocab)
        .await
        .map_err(|_| "无法读取本地词库")?;
    let mut file = tokio::fs::File::from_std(file);
    let mut preview_prefix = String::new();
    let mut offset = HEADER;
    let mut seen = 0;
    let mut final_text = String::new();
    let mut stream_id = uuid::Uuid::new_v4().to_string();
    let mut refresh = tokio::time::interval(Duration::from_millis(240));
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if rx.has_changed().is_err() {
            return Err("听写已结束".into());
        }
        let mode = *rx.borrow_and_update();
        if mode == Phase::Standby {
            if rx.changed().await.is_err() {
                return Err("听写已结束".into());
            }
            continue;
        }
        let length = file.metadata().await.map_err(|_| "无法读取录音长度")?.len();
        let remaining = length.saturating_sub(offset) as usize & !1;
        let complete = mode == Phase::Finish;
        if complete && remaining == 0 {
            break;
        }
        let commit = remaining >= MAX_BLOCK || complete;
        // After a late failover, avoid replaying a long prefix in tiny streaming steps.
        // Its final pass will still read every byte, including the buffered prefix.
        let preview_len = remaining.saturating_sub(seen);
        let catch_up = preview_len > 3 * SECOND;
        if commit || preview_len >= PREVIEW {
            let start = if commit || catch_up { 0 } else { seen };
            let end = remaining.min(MAX_BLOCK);
            let mut block = vec![0; end - start];
            file.seek(SeekFrom::Start(offset + start as u64))
                .await
                .map_err(|_| "无法定位录音")?;
            file.read_exact(&mut block)
                .await
                .map_err(|_| "无法读取录音")?;
            if commit {
                if remaining >= MAX_BLOCK {
                    block.truncate(cut_at(&block));
                }
                let s = engine
                    .request("final", &stream_id, &vocab.words, &block)
                    .await?;
                append(&mut final_text, &s);
                offset += block.len() as u64;
                seen = 0;
                preview_prefix.clear();
                stream_id = uuid::Uuid::new_v4().to_string();
                if !complete {
                    notify(vocab.format(&final_text));
                }
                continue;
            }
            // Reading an accumulated backlog in tiny steps would keep the user
            // waiting. Decode that prefix once and stream just the newer audio.
            let op = if catch_up { "final" } else { "preview" };
            if let Ok(part) = engine.request(op, &stream_id, &vocab.words, &block).await {
                if !part.is_empty() {
                    let mut text = final_text.clone();
                    if catch_up {
                        preview_prefix = part.clone();
                    } else {
                        append(&mut text, &preview_prefix);
                    }
                    append(&mut text, &part);
                    notify(vocab.format(&text));
                }
            }
            seen = end;
        }
        tokio::select! {
            _=refresh.tick()=>{},
            change=rx.changed()=>if change.is_err(){return Err("听写已结束".into())},
        }
    }
    Ok(vocab.format(&final_text))
}

fn append(s: &mut String, text: &str) {
    if s.ends_with(|c: char| c.is_ascii_alphanumeric())
        && text.starts_with(|c: char| c.is_ascii_alphanumeric())
    {
        s.push(' ');
    }
    s.push_str(text);
}

impl Engine {
    pub async fn retry(
        &self,
        vocab: Vocabulary,
        mut pcm: &[u8],
        manual: bool,
    ) -> Result<String, String> {
        if !self.ready() {
            return Err("请先下载离线模型".into());
        }
        let mut result = String::new();
        while !pcm.is_empty() {
            let n = if pcm.len() >= MAX_BLOCK {
                cut_at(pcm)
            } else {
                pcm.len()
            };
            let part = self
                .request(
                    if manual { "manual" } else { "final" },
                    "history",
                    &vocab.words,
                    &pcm[..n],
                )
                .await?;
            append(&mut result, &part);
            pcm = &pcm[n..];
        }
        Ok(vocab.format(&result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cut_in_silence_without_moving_pcm_boundaries() {
        let mut pcm = vec![7; MAX_BLOCK];
        pcm[21 * SECOND..22 * SECOND].fill(0);
        let cut = cut_at(&pcm);
        assert!((21 * SECOND..22 * SECOND).contains(&cut));
        assert_eq!(cut % 2, 0);
    }
}
