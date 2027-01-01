//! 每个文件使用独立的分片队列和断点账本。单文件内所有写入都使用绝对偏移。

mod connections;

use crate::{
    planner::{Segment, split},
    probe::{ProbeResult, parse_worker_range, probe},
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
const MAX_RECOVERIES: u32 = 12;

#[derive(Debug)]
pub(crate) struct Recoverable(pub String);

impl std::fmt::Display for Recoverable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
impl std::error::Error for Recoverable {}

fn can_recover(error: &anyhow::Error) -> bool {
    error.is::<Recoverable>()
        || error
            .downcast_ref::<reqwest::Error>()
            .is_some_and(|e| e.is_connect() || e.is_timeout() || e.is_body() || e.is_request())
}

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
    CheckpointWarning(String),
    CheckpointRestored,
    Reconnecting {
        attempt: u32,
        wait: Duration,
        reason: String,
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
    connections: &'static connections::Connections,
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
    checkpoint_failed: bool,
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
            .map_err(|e| anyhow!("写入下载文件失败：{e}"))?;
        writer.meta.written[part.index] = offset + len;
        writer.written += len;
        if writer.last_event.elapsed() >= Duration::from_millis(150)
            || writer.written == writer.meta.total
        {
            self.progress(&writer);
            writer.last_event = Instant::now();
        }
        if writer.last_save.elapsed() >= Duration::from_secs(1)
            && writer.written < writer.meta.total
        {
            // 数据已成功写入。临时保存失败不应导致所有分片中止，也不能重复累计这些字节。
            match qmeta::save(&self.meta_path, &writer.meta, &self.segments) {
                Ok(()) if writer.checkpoint_failed => {
                    writer.checkpoint_failed = false;
                    let _ = self.events.send(DownloadEvent::CheckpointRestored);
                }
                Err(error) if !writer.checkpoint_failed => {
                    writer.checkpoint_failed = true;
                    let _ = self.events.send(DownloadEvent::CheckpointWarning(
                        error.root_cause().to_string(),
                    ));
                }
                _ => {}
            }
            writer.last_save = Instant::now();
        }
        Ok(())
    }

    fn is_paused(&self) -> bool {
        self.config
            .pause
            .as_ref()
            .is_some_and(|flag| flag.load(Ordering::Relaxed))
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
        let connections = connections::shared();
        let client = Client::builder()
            .pool_max_idle_per_host(8)
            .pool_idle_timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(15))
            .read_timeout(Duration::from_secs(30))
            .user_agent("feiwu-rust/0.2")
            .build()
            .context("创建 HTTP 客户端失败")?;
        Ok(Self {
            client,
            connections,
        })
    }

    pub fn connection_limit(&self) -> usize {
        self.connections.limit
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
        let mut saved = 0;
        self.run_once(config, events, info, &mut saved, false).await
    }

    /// 每次只由文件任务取一次新地址，分片全部停写、保存断点后才进入下一轮。
    pub async fn run_resolving(
        &self,
        job: crate::queue::Job,
        resolve: impl AsyncFn(&crate::cloud::File) -> Result<(String, Option<String>)>,
    ) -> Result<DownloadResult> {
        let mut original: Option<ProbeResult> = None;
        let mut written = 0;
        let mut failures = 0;
        let mut high_water = 0;
        let cancel = Some(job.cancel.clone());
        loop {
            let attempt = async {
                while job.pause.load(Ordering::Relaxed) {
                    sleep(Duration::from_millis(120)).await;
                }
                let (url, cookie) = resolve(&job.item.file).await?;
                let info = probe(&self.client, &url, cookie.as_deref()).await?;
                Ok::<_, anyhow::Error>((url, cookie, info))
            };
            let endpoint = tokio::select! {
                biased;
                _ = wait_cancelled(cancel.as_deref()) => return Err(Cancelled.into()),
                endpoint = attempt => endpoint,
            };
            let error = match endpoint {
                Ok((url, cookie, info)) => {
                    ensure!(
                        job.item.file.size.is_none_or(|size| size == info.total),
                        "下载内容与文件列表中的大小不一致，已停止写入。"
                    );
                    if let Some(previous) = &original {
                        ensure!(
                            previous == &info,
                            "下载地址对应的文件版本或分片能力已变化，已保留断点。"
                        );
                    }
                    let resume = written > 0 && info.accepts_ranges;
                    original = Some(info.clone());
                    let config = DownloadConfig {
                        url,
                        cookie,
                        output: job.item.output.clone(),
                        threads: job.connections,
                        pause: Some(job.pause.clone()),
                        cancel: cancel.clone(),
                    };
                    match self
                        .run_once(config, job.events.clone(), info, &mut written, resume)
                        .await
                    {
                        Ok(result) => return Ok(result),
                        Err(error) => error,
                    }
                }
                Err(error) => error,
            };
            if is_cancelled(&cancel) {
                return Err(Cancelled.into());
            }
            if !can_recover(&error) {
                return Err(error);
            }
            // 只有有效续传进度才重置连续失败计数。长文件可以多次换链，死链不会无限循环。
            if written > high_water && original.as_ref().is_some_and(|info| info.accepts_ranges) {
                failures = 0;
                high_water = written;
            }
            if failures >= MAX_RECOVERIES {
                bail!("多次重连后下载仍无法继续：{error}");
            }
            let wait = Duration::from_secs(1 << failures.min(5));
            failures += 1;
            let _ = job.events.send(DownloadEvent::Reconnecting {
                attempt: failures,
                wait,
                reason: error.to_string(),
            });
            tokio::select! {
                _ = wait_cancelled(cancel.as_deref()) => return Err(Cancelled.into()),
                _ = sleep(wait) => {}
            }
        }
    }

    async fn run_once(
        &self,
        config: DownloadConfig,
        events: mpsc::UnboundedSender<DownloadEvent>,
        info: ProbeResult,
        saved: &mut u64,
        resume: bool,
    ) -> Result<DownloadResult> {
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
        let written = if resume {
            ensure!(
                fs::metadata(&config.output)?.len() == total,
                "本地文件大小已变化，无法续传。"
            );
            let meta = qmeta::load(&meta_path, &segments).context("断点已变化，无法安全续传。")?;
            ensure!(
                meta.total == total && meta.written.iter().sum::<u64>() == *saved,
                "断点与下载进度不一致。"
            );
            meta.written
        } else {
            load_or_reset(&config.output, &meta_path, total, &segments, ranged)
                .map_err(|e| anyhow!("无法准备下载文件：{e}"))?
        };
        let resumed = written.iter().sum::<u64>();
        let remaining = segments
            .iter()
            .zip(&written)
            .filter(|(s, n)| s.len() > **n)
            .count();
        let connections = config.threads.min(remaining).min(self.connection_limit());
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
                checkpoint_failed: false,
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
                if let Err(error) =
                    qmeta::save(&transfer.meta_path, &writer.meta, &transfer.segments)
                {
                    let reason = failure
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "仍有未完成分片".into());
                    bail!("{reason}。未能保存最新断点：{}", error.root_cause());
                }
                *saved = writer.written;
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
        let mut attempt = 0;
        'request: loop {
            transfer.wait_if_paused().await?;
            let slot = self.connections.slots.acquire().await?;
            if transfer.is_paused() {
                continue;
            }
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
                Ok(response)
                    if matches!(response.status().as_u16(), 401 | 403 | 404 | 410 | 412) =>
                {
                    return Err(Recoverable(format!(
                        "下载地址返回 HTTP {}",
                        response.status().as_u16()
                    ))
                    .into());
                }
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
                        let total = value
                            .split_once('/')
                            .and_then(|(_, v)| v.parse::<u64>().ok());
                        ensure!(
                            total == transfer.segments.last().map(|s| s.end + 1),
                            "分片返回的文件大小不一致"
                        );
                        ensure!(
                            start == segment.start + offset && start <= end && end <= segment.end,
                            "分片 {} 响应范围错误",
                            segment.index + 1
                        );
                    }
                    loop {
                        // 可续传的任务暂停时归还连接，不消耗失败重试次数。
                        if ranged && transfer.is_paused() {
                            continue 'request;
                        }
                        if !ranged {
                            transfer.wait_if_paused().await?;
                        }
                        match response.chunk().await {
                            Ok(Some(chunk)) => {
                                if chunk.is_empty() {
                                    continue;
                                }
                                if ranged && transfer.is_paused() {
                                    continue 'request;
                                }
                                if !ranged {
                                    transfer.wait_if_paused().await?;
                                }
                                if transfer.is_cancelled() {
                                    return Err(Cancelled.into());
                                }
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
            drop(slot);
            if attempt == MAX_RETRIES {
                return Err(Recoverable(format!(
                    "分片 {} 在重试 {MAX_RETRIES} 次后仍失败：{reason}",
                    segment.index + 1
                ))
                .into());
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
            attempt += 1;
            sleep(wait).await;
        }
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
    fn checkpoint_outage_does_not_interrupt_or_double_count_data() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("测试.mp4");
        let file = File::create(&output).unwrap();
        file.set_len(8).unwrap();
        let part = Segment {
            index: 0,
            start: 0,
            end: 7,
        };
        let (events, mut rx) = mpsc::unbounded_channel();
        let transfer = Transfer {
            config: DownloadConfig {
                url: String::new(),
                output: output.clone(),
                threads: 1,
                cookie: None,
                pause: None,
                cancel: None,
            },
            segments: vec![part],
            meta_path: qmeta_path(&output),
            events,
            writer: Mutex::new(Writer {
                file,
                meta: QMeta {
                    total: 8,
                    written: vec![0],
                },
                written: 0,
                last_save: Instant::now(),
                checkpoint_failed: false,
                last_event: Instant::now(),
            }),
            next: AtomicUsize::new(0),
        };
        let write = |offset, bytes: &[u8]| {
            transfer.writer.lock().unwrap().last_save = Instant::now() - Duration::from_secs(2);
            transfer.write_chunk(part, offset, bytes).unwrap();
        };
        // 用同名目录阻止创建临时文件，不依赖运行账户的权限。
        let tmp = qmeta_tmp_path(&output);
        fs::create_dir(&tmp).unwrap();
        write(0, b"ab");
        write(2, b"cd");
        assert_eq!(transfer.writer.lock().unwrap().written, 4);
        fs::remove_dir(tmp).unwrap();
        write(4, b"ef");
        assert_eq!(
            qmeta::load(&transfer.meta_path, &[part]).unwrap().written,
            vec![6]
        );
        write(6, b"gh");
        assert_eq!(transfer.writer.lock().unwrap().written, 8);
        assert_eq!(fs::read(output).unwrap(), b"abcdefgh");
        let mut states = vec![];
        while let Ok(event) = rx.try_recv() {
            match event {
                DownloadEvent::CheckpointWarning(reason) => {
                    assert!(!reason.is_empty());
                    states.push("warning");
                }
                DownloadEvent::CheckpointRestored => states.push("restored"),
                _ => {}
            }
        }
        assert_eq!(states, ["warning", "restored"]);
    }

    #[test]
    fn backoff_is_bounded() {
        assert_eq!(backoff(0), Duration::from_millis(150));
        assert_eq!(backoff(20), Duration::from_secs(5));
    }
}
