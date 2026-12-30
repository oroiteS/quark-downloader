//! 桌面下载队列。文件按列表顺序执行，每个文件仍由下载器并发获取分片。

use super::*;
use feiwu::{
    DownloadResult,
    batch::{self, PlannedFile},
};

pub(super) struct DownloadBatch {
    pub source: Source,
    pub entries: Vec<File>,
    pub name_order: NameOrder,
    pub output_dir: PathBuf,
    pub threads: usize,
    pub cookie: Option<Arc<str>>,
}

impl DownloadBatch {
    pub fn start(
        self,
        snapshot: Arc<Mutex<Snapshot>>,
        history: Arc<Mutex<Vec<HistoryItem>>>,
        pause: Arc<AtomicBool>,
    ) {
        pause.store(false, Ordering::Relaxed);
        *snapshot.lock().unwrap() = Snapshot {
            output_dir: self.output_dir.display().to_string(),
            threads: self.threads,
            state: "正在整理文件…".into(),
            ..Default::default()
        };
        thread::spawn(move || {
            let result = tokio::runtime::Runtime::new()
                .context("无法启动下载任务")
                .and_then(|runtime| runtime.block_on(self.run(&snapshot, &history, &pause)));
            if let Err(error) = result {
                let mut state = snapshot.lock().unwrap();
                state.state = format!("错误：{error}");
                state.logs.push(format!("下载失败：{error}"));
            }
        });
    }

    async fn run(
        mut self,
        snapshot: &Mutex<Snapshot>,
        history: &Mutex<Vec<HistoryItem>>,
        pause: &Arc<AtomicBool>,
    ) -> AnyResult<()> {
        let cloud = Cloud::new(self.cookie.as_deref())?;
        let downloader = Downloader::new()?;
        let entries = std::mem::take(&mut self.entries);
        let plan = batch::plan(&self.output_dir, entries, async |id: String| {
            let mut children = cloud.list_all(&self.source, &id).await?;
            self.name_order.sort(&mut children);
            Ok(children)
        })
        .await;
        {
            let mut state = snapshot.lock().unwrap();
            state.batch_size = plan.files.len() + plan.errors.len();
            state.failed = plan.errors.len();
            state.logs.extend(plan.errors);
            if plan.files.is_empty() {
                state.state = if state.failed > 0 {
                    "错误：无法读取所选内容，请查看下方记录。"
                } else {
                    "所选文件夹中没有可下载的文件"
                }
                .into();
                return Ok(());
            }
            state.state = "下载中".into();
        }

        for item in plan.files {
            while pause.load(Ordering::Relaxed) {
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            {
                let mut state = snapshot.lock().unwrap();
                state.output_file = item.output.display().to_string();
                state.total = item.file.size.unwrap_or(0);
                state.written = 0;
            }
            let result = self
                .download_one(&cloud, &downloader, &item, snapshot, pause)
                .await;
            match result {
                Ok(result) => {
                    let path = result.output.display().to_string();
                    {
                        let mut state = snapshot.lock().unwrap();
                        state.written = result.total;
                        state.total = result.total;
                        state.completed += 1;
                        state.logs.push(format!("已下载：{path}"));
                    }
                    let mut history = history.lock().unwrap();
                    history.insert(
                        0,
                        HistoryItem {
                            path,
                            status: "已完成".into(),
                        },
                    );
                    save_history(&history);
                }
                Err(error) => {
                    let mut state = snapshot.lock().unwrap();
                    state.failed += 1;
                    state
                        .logs
                        .push(format!("「{}」下载失败：{error}", item.file.name));
                }
            }
        }
        let mut state = snapshot.lock().unwrap();
        state.state = if state.failed == 0 {
            "已完成"
        } else if state.completed > 0 {
            "部分完成"
        } else {
            "错误：下载失败，请查看下方记录。"
        }
        .into();
        Ok(())
    }

    async fn download_one(
        &self,
        cloud: &Cloud<'_>,
        downloader: &Downloader,
        item: &PlannedFile,
        snapshot: &Mutex<Snapshot>,
        pause: &Arc<AtomicBool>,
    ) -> AnyResult<DownloadResult> {
        // 临到该文件时才获取临时下载地址，长队列中的后续链接不会提前失效。
        let url = cloud.download_url(&self.source, &item.file).await?;
        let cookie = self
            .cookie
            .as_deref()
            .filter(|_| url::Url::parse(&url).is_ok_and(|url| cloud::is_quark(&url)))
            .map(str::to_owned);
        let config = DownloadConfig {
            url,
            output: item.output.clone(),
            threads: self.threads,
            cookie,
            pause: Some(Arc::clone(pause)),
        };
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
        let progress = async {
            while let Some(event) = receiver.recv().await {
                if let DownloadEvent::Progress { written, total, .. } = event {
                    let mut state = snapshot.lock().unwrap();
                    state.written = written;
                    state.total = total;
                }
            }
        };
        let (result, _) = tokio::join!(downloader.run(config, sender), progress);
        result
    }
}
