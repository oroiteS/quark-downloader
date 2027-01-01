//! 桌面端负责解析文件和记录历史。任务调度、进度与运行日志由核心队列维护。

use super::*;
use feiwu::{
    Downloader, batch,
    queue::{Job, run_queue},
};

pub(super) struct DownloadBatch {
    pub source: Source,
    pub entries: Vec<File>,
    pub name_order: NameOrder,
    pub output_dir: PathBuf,
    pub limits: Limits,
    pub session: Option<Arc<Session>>,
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
            session,
            limits,
        } = self;
        let cloud = Cloud::new(session)?;
        let downloader = Downloader::new()?;
        let limit = downloader.connection_limit();
        if limits.connections * limits.concurrent_tasks > limit {
            snapshot.lock().unwrap().logs.push(
                Level::Info,
                format!("为保证文件和断点正常写入，所有任务合计最多使用 {limit} 路分片连接。"),
            );
        }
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
                downloader
                    .run_resolving(job, async |file: &File| cloud.resolve(&source, file).await)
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
