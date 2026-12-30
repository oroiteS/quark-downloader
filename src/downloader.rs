//! Range 下载执行器。worker 只负责网络读取，所有写入都以绝对偏移落到同一个文件。

use crate::{
    planner::{Segment, split},
    probe::{parse_worker_range, probe},
    qmeta::{self, QMeta},
};
use anyhow::{Context, Result, anyhow};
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

/// 下载任务配置。
#[derive(Debug, Clone)]
pub struct DownloadConfig {
    pub url: String,
    pub output: PathBuf,
    pub threads: usize,
    pub cookie: Option<String>,
    pub pause: Option<Arc<AtomicBool>>,
}

/// 发送给 UI 或命令行的下载事件。
#[derive(Debug, Clone)]
pub enum DownloadEvent {
    /// 已完成字节数、总字节数、瞬时状态文本。
    Progress {
        written: u64,
        total: u64,
        state: String,
    },
    /// 任务进入终态。
    Finished(DownloadResult),
}

/// 下载结果摘要。
#[derive(Debug, Clone)]
pub struct DownloadResult {
    pub output: PathBuf,
    pub total: u64,
    pub segments: usize,
}

/// 可复用的 HTTP 下载器。
#[derive(Clone)]
pub struct Downloader {
    client: Client,
}

impl Downloader {
    /// 构造复用连接池的客户端，并统一设置下载请求头。
    pub fn new() -> Result<Self> {
        let client = Client::builder()
            .pool_max_idle_per_host(2048)
            .user_agent("feiwu-rust/0.2")
            .build()
            .context("创建 HTTP 客户端失败")?;
        Ok(Self { client })
    }

    /// 执行一次可恢复的分片下载，并在通道中报告进度。
    pub async fn run(
        &self,
        config: DownloadConfig,
        events: mpsc::UnboundedSender<DownloadEvent>,
    ) -> Result<DownloadResult> {
        if config.threads == 0 || config.url.is_empty() {
            return Err(anyhow!("URL 和线程数必须有效"));
        }
        let probe_result = probe(&self.client, &config.url, config.cookie.as_deref()).await?;
        let mut segments = split(probe_result.total, config.threads);
        let ranged = probe_result.accepts_ranges;
        if !ranged {
            segments = vec![Segment {
                index: 0,
                start: 0,
                end: probe_result.total - 1,
            }];
        }
        prepare_parent(&config.output)?;
        let meta_path = qmeta_path(&config.output);
        let written = load_or_reset(&config.output, &meta_path, probe_result.total, &segments)?;
        let file = Arc::new(Mutex::new(
            OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .open(&config.output)?,
        ));
        let ledger = Arc::new(Mutex::new(written));
        let last_save = Arc::new(Mutex::new(Instant::now()));
        let if_range = probe_result.if_range.clone();
        let next_segment = Arc::new(AtomicUsize::new(0));
        let completed = ledger.lock().unwrap().iter().sum::<u64>();
        let _ = events.send(DownloadEvent::Progress {
            written: completed,
            total: probe_result.total,
            state: "running".into(),
        });

        let worker_count = config.threads.min(segments.len()).min(2048).max(1);
        let mut workers = JoinSet::new();
        for _ in 0..worker_count {
            let downloader = self.clone();
            let config = config.clone();
            let segments = segments.clone();
            let file = Arc::clone(&file);
            let ledger = Arc::clone(&ledger);
            let last_save = Arc::clone(&last_save);
            let meta_path = meta_path.clone();
            let if_range = if_range.clone();
            let next_segment = Arc::clone(&next_segment);
            let pause = config.pause.clone();
            let events = events.clone();
            workers.spawn(async move {
                loop {
                    wait_if_paused(pause.as_ref(), &events, &ledger, &segments).await;
                    let index = next_segment.fetch_add(1, Ordering::Relaxed);
                    if index >= segments.len() {
                        break;
                    }
                    let segment = segments[index];
                    let already = ledger.lock().unwrap()[index];
                    if already < segment.len() {
                        downloader
                            .fetch_segment(
                                &config,
                                segment,
                                already,
                                ranged,
                                if_range.as_deref(),
                                &file,
                                &ledger,
                                &last_save,
                                &meta_path,
                                &segments,
                                &events,
                                pause.as_ref(),
                            )
                            .await?;
                    }
                }
                Result::<()>::Ok(())
            });
        }
        let mut failure = None;
        while let Some(result) = workers.join_next().await {
            match result {
                Ok(Ok(())) => {}
                Ok(Err(error)) => {
                    failure = Some(error);
                    workers.abort_all();
                    break;
                }
                Err(error) => {
                    failure = Some(anyhow!("下载 worker 崩溃: {error}"));
                    workers.abort_all();
                    break;
                }
            }
        }
        let final_meta = QMeta {
            total: probe_result.total,
            written: ledger.lock().unwrap().clone(),
        };
        qmeta::save(&meta_path, &final_meta, &segments)?;
        if let Some(error) = failure {
            return Err(error);
        }
        if final_meta
            .written
            .iter()
            .zip(&segments)
            .any(|(value, segment)| *value != segment.len())
        {
            return Err(anyhow!("下载结束但仍有未完成分片"));
        }
        fs::remove_file(&meta_path).ok();
        let result = DownloadResult {
            output: config.output,
            total: probe_result.total,
            segments: segments.len(),
        };
        let _ = events.send(DownloadEvent::Finished(result.clone()));
        Ok(result)
    }

    /// 下载一个分片，遇到短体或瞬时错误时指数退避并从当前断点重试。
    async fn fetch_segment(
        &self,
        config: &DownloadConfig,
        segment: Segment,
        mut offset: u64,
        ranged: bool,
        if_range: Option<&str>,
        file: &Arc<Mutex<File>>,
        ledger: &Arc<Mutex<Vec<u64>>>,
        last_save: &Arc<Mutex<Instant>>,
        meta_path: &Path,
        segments: &[Segment],
        events: &mpsc::UnboundedSender<DownloadEvent>,
        pause: Option<&Arc<AtomicBool>>,
    ) -> Result<()> {
        for attempt in 0..8u32 {
            let mut request = self.client.get(&config.url);
            if ranged {
                request = request.header(
                    header::RANGE,
                    format!("bytes={}-{}", segment.start + offset, segment.end),
                );
            }
            request = apply_headers(request, config.cookie.as_deref(), if_range);
            let response = request.send().await;
            let response = match response {
                Ok(response) => response,
                Err(_error) if attempt < 7 => {
                    sleep(backoff(attempt)).await;
                    continue;
                }
                Err(error) => return Err(error).context("分片请求失败"),
            };
            if ranged {
                if response.status() != StatusCode::PARTIAL_CONTENT {
                    if attempt < 7 {
                        sleep(backoff(attempt)).await;
                        continue;
                    }
                    return Err(anyhow!(
                        "分片 {} 返回 {}，未返回 206",
                        segment.index,
                        response.status()
                    ));
                }
                let value = response
                    .headers()
                    .get(header::CONTENT_RANGE)
                    .and_then(|v| v.to_str().ok())
                    .ok_or_else(|| anyhow!("分片缺少 Content-Range"))?;
                let (start, _) = parse_worker_range(value)?;
                if start != segment.start + offset {
                    return Err(anyhow!("分片 {} 的响应起点错误", segment.index));
                }
            } else if response.status() != StatusCode::OK {
                return Err(anyhow!("单线程下载返回 {}", response.status()));
            }
            let mut response = response;
            while let Some(chunk) = response.chunk().await? {
                if chunk.is_empty() {
                    continue;
                }
                let position = segment.start + offset;
                {
                    let mut output = file.lock().unwrap();
                    output.seek(SeekFrom::Start(position))?;
                    output.write_all(&chunk)?;
                }
                offset += chunk.len() as u64;
                {
                    ledger.lock().unwrap()[segment.index] = offset;
                }
                let total_written = ledger.lock().unwrap().iter().sum::<u64>();
                let _ = events.send(DownloadEvent::Progress {
                    written: total_written,
                    total: segments.last().map(|s| s.end + 1).unwrap_or(0),
                    state: "running".into(),
                });
                {
                    let mut save_clock = last_save.lock().unwrap();
                    if save_clock.elapsed() >= Duration::from_secs(1) {
                        let snapshot = QMeta {
                            total: segments.last().map(|s| s.end + 1).unwrap_or(0),
                            written: ledger.lock().unwrap().clone(),
                        };
                        qmeta::save(meta_path, &snapshot, segments)?;
                        *save_clock = Instant::now();
                    }
                }
                wait_if_paused(pause, events, ledger, segments).await;
            }
            if offset == segment.len() {
                return Ok(());
            }
            if attempt < 7 {
                sleep(backoff(attempt)).await;
            } else {
                return Err(anyhow!("分片 {} 响应体过短", segment.index));
            }
        }
        unreachable!("retry loop returns on every branch")
    }
}

async fn wait_if_paused(
    pause: Option<&Arc<AtomicBool>>,
    events: &mpsc::UnboundedSender<DownloadEvent>,
    ledger: &Arc<Mutex<Vec<u64>>>,
    segments: &[Segment],
) {
    let Some(pause) = pause else { return };
    if !pause.load(Ordering::Relaxed) {
        return;
    }
    let written = ledger.lock().unwrap().iter().sum::<u64>();
    let total = segments.last().map(|segment| segment.end + 1).unwrap_or(0);
    let _ = events.send(DownloadEvent::Progress {
        written,
        total,
        state: "paused".into(),
    });
    while pause.load(Ordering::Relaxed) {
        sleep(Duration::from_millis(250)).await;
    }
}

/// 为请求补充夸克 CDN 需要的来源和 Cookie 头。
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

/// 计算带上限的指数退避时长。
fn backoff(attempt: u32) -> Duration {
    Duration::from_millis((150u64.saturating_mul(1u64 << attempt.min(6))).min(5_000))
}

/// 确保目标文件的父目录已经存在。
fn prepare_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    Ok(())
}

/// 计算与目标文件同名的断点元数据路径。
fn qmeta_path(output: &Path) -> PathBuf {
    PathBuf::from(format!("{}.qmeta", output.display()))
}

/// 读取可复用的断点，否则清空旧目标并从零开始。
fn load_or_reset(
    output: &Path,
    meta_path: &Path,
    total: u64,
    segments: &[Segment],
) -> Result<Vec<u64>> {
    if let Ok(meta) = qmeta::load(meta_path, segments) {
        if meta.total == total {
            return Ok(meta.written);
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(output)?;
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
