//! 每个文件使用独立的分片队列和断点账本。单文件内所有写入都使用绝对偏移。

use crate::{
    planner::{Segment, split},
    probe::{parse_worker_range, probe},
    qmeta::{self, QMeta},
};
use anyhow::{Context, Result, anyhow, bail, ensure};
use reqwest::{Client, StatusCode, header};
use std::{
    fs::{self, File, OpenOptions},
    io::{Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{sync::mpsc, task::JoinSet, time::sleep};

const MAX_RETRIES: u32 = 7;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl std::fmt::Display for Cancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("下载已取消")
    }
}

impl std::error::Error for Cancelled {}

#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub url: String,
    pub output: PathBuf,
    pub threads: usize,
    pub cookie: Option<String>,
    pub pause: Option<Arc<AtomicBool>>,
    pub cancel: Option<Arc<AtomicBool>>,
}

#[derive(Debug, Clone)]
pub enum DownloadEvent {
    Planned {
        total: u64,
        connections: usize,
        segments: usize,
        resumed: u64,
        ranged: bool,
    },
    Retry {
        segment: usize,
        retry: u32,
        max_retries: u32,
        wait: Duration,
        reason: String,
    },
    Progress {
        written: u64,
        total: u64,
        state: String,
    },
    Finished(DownloadResult),
}

#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub output: PathBuf,
    pub total: u64,
    pub segments: usize,
}

#[derive(Clone)]
pub struct Downloader {
    client: Client,
}

// 一个文件只保存一份分片表。已写总量随写入递增，避免每个数据块都遍历所有分片。
struct Transfer {
    config: DownloadConfig,
    segments: Vec<Segment>,
    meta_path: PathBuf,
    events: mpsc::UnboundedSender<DownloadEvent>,
    writer: Mutex<Writer>,
    next: AtomicUsize,
}

struct Writer {
    file: File,
    meta: QMeta,
    written: u64,
    last_save: Instant,
    last_event: Instant,
}

impl Transfer {
    fn progress(&self, writer: &Writer) {
        let _ = self.events.send(DownloadEvent::Progress {
            written: writer.written,
            total: writer.meta.total,
            state: "running".into(),
        });
    }

    fn write_chunk(&self, part: Segment, offset: u64, chunk: &[u8]) -> Result<()> {
        let len = chunk.len() as u64;
        ensure!(
            len <= part.len() - offset,
            "分片 {} 数据超出范围",
            part.index + 1
        );
        let mut writer = self.writer.lock().unwrap();
        writer.file.seek(SeekFrom::Start(part.start + offset))?;
        writer
            .file
            .write_all(chunk)
            .context("写入文件失败，请检查磁盘空间和文件夹权限")?;
        writer.meta.written[part.index] = offset + len;
        writer.written += len;
        if writer.last_event.elapsed() >= Duration::from_millis(150)
            || writer.written == writer.meta.total
        {
            self.progress(&writer);
            writer.last_event = Instant::now();
        }
        if writer.last_save.elapsed() >= Duration::from_secs(1) {
            qmeta::save(&self.meta_path, &writer.meta, &self.segments)?;
            writer.last_save = Instant::now();
        }
        Ok(())
    }

    fn is_cancelled(&self) -> bool {
        is_cancelled(&self.config.cancel)
    }

    async fn wait_if_paused(&self) -> Result<()> {
        if self.is_cancelled() {
            return Err(Cancelled.into());
        }
        if let Some(pause) = &self.config.pause {
            while pause.load(Ordering::Relaxed) {
                if self.is_cancelled() {
                    return Err(Cancelled.into());
                }
                sleep(Duration::from_millis(120)).await;
            }
        }
        if self.is_cancelled() {
            return Err(Cancelled.into());
        }
        Ok(())
    }
}

impl Downloader {
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .pool_max_idle_per_host(2048)
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .user_agent("feiwu-rust/0.2")
            .build()
            .context("创建 HTTP 客户端失败")?;
        Ok(Self { client })
    }

    pub async fn run(
        &self,
        config: DownloadConfig,
        events: mpsc::UnboundedSender<DownloadEvent>,
    ) -> Result<DownloadResult> {
        ensure!(
            config.threads > 0 && !config.url.is_empty(),
            "URL 和线程数必须有效"
        );
        if is_cancelled(&config.cancel) {
            return Err(Cancelled.into());
        }
        let info = tokio::select! {
            biased;
            _ = wait_cancelled(config.cancel.as_deref()) => return Err(Cancelled.into()),
            result = probe(&self.client, &config.url, config.cookie.as_deref()) => result?,
        };
        if is_cancelled(&config.cancel) {
            return Err(Cancelled.into());
        }
        let total = info.total;
        let ranged = info.accepts_ranges;
        let segments = if ranged || total == 0 {
            split(total, config.threads)
        } else {
            vec![Segment {
                index: 0,
                start: 0,
                end: total - 1,
            }]
        };
        if let Some(parent) = config.output.parent() {
            fs::create_dir_all(parent).context("无法创建下载文件夹")?;
        }
        let meta_path = qmeta_path(&config.output);
        let written = load_or_reset(&config.output, &meta_path, total, &segments, ranged)
            .context("无法准备下载文件，请检查磁盘空间和文件夹权限")?;
        let resumed = written.iter().sum::<u64>();
        let remaining = segments
            .iter()
            .zip(&written)
            .filter(|(s, n)| s.len() > **n)
            .count();
        let connections = config.threads.min(remaining).min(2048);
        let _ = events.send(DownloadEvent::Planned {
            total,
            connections,
            segments: segments.len(),
            resumed,
            ranged,
        });
        let result = DownloadResult {
            output: config.output.clone(),
            total,
            segments: segments.len(),
        };
        if connections == 0 {
            fs::remove_file(&meta_path).ok();
            let _ = events.send(DownloadEvent::Finished(result.clone()));
            return Ok(result);
        }
        let file = OpenOptions::new().write(true).open(&config.output)?;
        let transfer = Arc::new(Transfer {
            config,
            segments,
            events,
            meta_path,
            writer: Mutex::new(Writer {
                file,
                meta: QMeta { total, written },
                written: resumed,
                last_save: Instant::now(),
                last_event: Instant::now(),
            }),
            next: AtomicUsize::new(0),
        });
        transfer.progress(&transfer.writer.lock().unwrap());

        let mut workers = JoinSet::new();
        for _ in 0..connections {
            let downloader = self.clone();
            let transfer = Arc::clone(&transfer);
            let if_range = info.if_range.clone();
            workers.spawn(async move {
                loop {
                    let index = transfer.next.fetch_add(1, Ordering::Relaxed);
                    let Some(&segment) = transfer.segments.get(index) else {
                        break;
                    };
                    let offset = transfer.writer.lock().unwrap().meta.written[index];
                    if offset < segment.len() {
                        downloader
                            .fetch_segment(&transfer, segment, offset, ranged, if_range.as_deref())
                            .await?;
                    }
                }
                Result::<()>::Ok(())
            });
        }
        let mut failure = None;
        loop {
            tokio::select! {
                biased;
                _ = wait_cancelled(transfer.config.cancel.as_deref()) => {
                    failure = Some(Cancelled.into());
                    workers.shutdown().await;
                    break;
                }
                worker = workers.join_next() => {
                    let Some(worker) = worker else { break };
                    match worker {
                        Ok(Ok(())) => continue,
                        Ok(Err(error)) => failure = Some(error),
                        Err(error) => failure = Some(anyhow!("分片任务中断：{error}")),
                    }
                    // 先等所有分片停止写入，再保存最终断点并让下一个文件使用任务名额。
                    workers.shutdown().await;
                    break;
                }
            }
        }
        let writer = transfer.writer.lock().unwrap();
        transfer.progress(&writer);
        if failure.is_some() || writer.written != total {
            if total > 0 && writer.written > 0 {
                let _ = qmeta::save(&transfer.meta_path, &writer.meta, &transfer.segments);
            }
            return Err(failure.unwrap_or_else(|| anyhow!("下载结束但仍有未完成分片")));
        }
        fs::remove_file(&transfer.meta_path).ok();
        let _ = transfer
            .events
            .send(DownloadEvent::Finished(result.clone()));
        Ok(result)
    }

    async fn fetch_segment(
        &self,
        transfer: &Transfer,
        segment: Segment,
        mut offset: u64,
        ranged: bool,
        if_range: Option<&str>,
    ) -> Result<()> {
        let config = &transfer.config;
        for attempt in 0..=MAX_RETRIES {
            transfer.wait_if_paused().await?;
            let mut request = self.client.get(&config.url);
            if ranged {
                request = request.header(
                    header::RANGE,
                    format!("bytes={}-{}", segment.start + offset, segment.end),
                );
            }
            let request = apply_headers(request, config.cookie.as_deref(), if_range);
            let reason = match request.send().await {
                Err(error) => network_reason(&error).into(),
                Ok(response) if ranged && response.status() != StatusCode::PARTIAL_CONTENT => {
                    format!(
                        "HTTP {}，服务器未返回请求的分片",
                        response.status().as_u16()
                    )
                }
                Ok(response) if !ranged && response.status() != StatusCode::OK => {
                    format!("HTTP {}", response.status().as_u16())
                }
                Ok(mut response) => {
                    if ranged {
                        let value = response
                            .headers()
                            .get(header::CONTENT_RANGE)
                            .and_then(|v| v.to_str().ok())
                            .context("分片缺少 Content-Range")?;
                        let (start, end) = parse_worker_range(value)?;
                        ensure!(
                            start == segment.start + offset && start <= end && end <= segment.end,
                            "分片 {} 响应范围错误",
                            segment.index + 1
                        );
                    }
                    loop {
                        transfer.wait_if_paused().await?;
                        match response.chunk().await {
                            Ok(Some(chunk)) => {
                                if chunk.is_empty() {
                                    continue;
                                }
                                transfer.wait_if_paused().await?;
                                transfer.write_chunk(segment, offset, &chunk)?;
                                offset += chunk.len() as u64;
                                if offset == segment.len() {
                                    return Ok(());
                                }
                            }
                            Ok(None) => break "响应数据不完整".into(),
                            Err(error) => break network_reason(&error).into(),
                        }
                    }
                }
            };
            if attempt == MAX_RETRIES {
                bail!(
                    "分片 {} 在重试 {MAX_RETRIES} 次后仍失败：{reason}",
                    segment.index + 1
                );
            }
            // 服务器不支持 Range 时只能从头获取，不能把新的完整响应接在旧数据后。
            if !ranged && offset > 0 {
                let mut writer = transfer.writer.lock().unwrap();
                writer.meta.written[0] = 0;
                writer.written = 0;
                transfer.progress(&writer);
                offset = 0;
            }
            let wait = backoff(attempt);
            let _ = transfer.events.send(DownloadEvent::Retry {
                segment: segment.index + 1,
                retry: attempt + 1,
                max_retries: MAX_RETRIES,
                wait,
                reason,
            });
            sleep(wait).await;
        }
        unreachable!("重试次数耗尽时已经返回错误")
    }
}

// reqwest 的完整错误可能包含签名链接，下载日志只使用分类后的原因。
fn network_reason(error: &reqwest::Error) -> &'static str {
    if error.is_timeout() {
        "连接或读取超时"
    } else if error.is_connect() {
        "无法连接下载服务器"
    } else {
        "网络传输中断"
    }
}

fn apply_headers(
    mut request: reqwest::RequestBuilder,
    cookie: Option<&str>,
    if_range: Option<&str>,
) -> reqwest::RequestBuilder {
    request = request
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ORIGIN, "https://pan.quark.cn");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    if let Some(if_range) = if_range {
        request = request.header(header::IF_RANGE, if_range);
    }
    request
}

fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((150u64.saturating_mul(1u64 << attempt.min(6))).min(5_000))
}

pub fn qmeta_path(output: &Path) -> PathBuf {
    PathBuf::from(format!("{}.qmeta", output.display()))
}

pub fn qmeta_tmp_path(output: &Path) -> PathBuf {
    PathBuf::from(format!("{}.qmeta.tmp", output.display()))
}

fn is_cancelled(flag: &Option<Arc<AtomicBool>>) -> bool {
    flag.as_ref()
        .is_some_and(|cancel| cancel.load(Ordering::Relaxed))
}

async fn wait_cancelled(flag: Option<&AtomicBool>) {
    let Some(cancel) = flag else {
        std::future::pending::<()>().await;
        return;
    };
    while !cancel.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(120)).await;
    }
}

fn load_or_reset(
    output: &Path,
    meta_path: &Path,
    total: u64,
    segments: &[Segment],
    ranged: bool,
) -> Result<Vec<u64>> {
    if ranged
        && fs::metadata(output).is_ok_and(|file| file.len() == total)
        && let Ok(meta) = qmeta::load(meta_path, segments)
        && meta.total == total
    {
        return Ok(meta.written);
    }
    let file = File::create(output)?;
    file.set_len(total)?;
    Ok(vec![0; segments.len()])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_is_bounded() {
        assert_eq!(backoff(0), Duration::from_millis(150));
        assert_eq!(backoff(20), Duration::from_secs(5));
    }
}
