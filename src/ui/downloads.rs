//! 桌面端负责解析文件和记录历史。任务调度、进度与运行日志由核心队列维护。

use super::*;
use feiwu::{
    DownloadConfig, Downloader, batch,
    queue::{Job, run_queue},
};

pub(super) struct DownloadBatch {
    pub source: Source,
    pub entries: Vec<File>,
    pub name_order: NameOrder,
    pub output_dir: PathBuf,
    pub limits: Limits,
    pub cookie: Option<Arc<str>>,
}

impl DownloadBatch {
    pub fn start(self, snapshot: Arc<Mutex<Snapshot>>, history: Arc<Mutex<Vec<HistoryItem>>>) {
        snapshot
            .lock()
            .unwrap()
            .prepare(self.output_dir.clone(), self.limits, self.entries.len());
        thread::spawn(move || {
            let result = tokio::runtime::Runtime::new()
                .context("无法启动下载任务")
                .and_then(|runtime| runtime.block_on(self.run(&snapshot, &history)));
            if let Err(error) = result {
                snapshot.lock().unwrap().fail(&error);
            }
        });
    }

    async fn run(
        self,
        snapshot: &Mutex<Snapshot>,
        history: &Mutex<Vec<HistoryItem>>,
    ) -> AnyResult<()> {
        let Self {
            source,
            entries,
            name_order,
            output_dir,
            cookie,
            ..
        } = self;
        let cloud = Cloud::new(cookie.as_deref())?;
        let downloader = Downloader::new()?;
        let plan = batch::plan(&output_dir, entries, async |id: String| {
            let mut children = cloud.list_all(&source, &id).await?;
            name_order.sort(&mut children);
            Ok(children)
        })
        .await;

        run_queue(
            plan,
            snapshot,
            async |job: Job| {
                // 取得任务名额后再解析临时地址，避免排队时过期。
                if job.cancel.load(std::sync::atomic::Ordering::Relaxed) {
                    return Err(feiwu::Cancelled.into());
                }
                let url = cloud.download_url(&source, &job.item.file).await?;
                let cookie = cookie
                    .as_deref()
                    .filter(|_| url::Url::parse(&url).is_ok_and(|url| cloud::is_quark(&url)))
                    .map(str::to_owned);
                downloader
                    .run(
                        DownloadConfig {
                            url,
                            output: job.item.output,
                            threads: job.connections,
                            cookie,
                            pause: Some(job.pause),
                            cancel: Some(job.cancel),
                        },
                        job.events,
                    )
                    .await
            },
            |result| {
                let mut history = history.lock().unwrap();
                history.insert(
                    0,
                    HistoryItem {
                        path: result.output.display().to_string(),
                        status: "已完成".into(),
                    },
                );
                save_history(&history);
            },
        )
        .await;
        Ok(())
    }
}
