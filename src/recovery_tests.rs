//! 用回环地址模拟服务端轮换凭据、直链失效，测试不接触真实账号和网盘。
use crate::{
    Cancelled, DownloadEvent, Downloader, batch::PlannedFile, cloud::File, downloader::qmeta_path,
    queue::Job,
};
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    net::TcpListener,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    thread,
    time::Duration,
};
use tokio::sync::mpsc;

pub(crate) fn server(responses: Vec<&'static str>) -> (String, thread::JoinHandle<Vec<String>>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let worker = thread::spawn(move || {
        responses
            .into_iter()
            .map(|reply| {
                let (mut stream, _) = listener.accept().unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                let headers = BufReader::new(&stream)
                    .lines()
                    .map(|line| line.unwrap())
                    .take_while(|line| !line.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                write!(stream, "HTTP/1.1 {reply}").unwrap();
                headers.to_ascii_lowercase()
            })
            .collect()
    });
    (url, worker)
}

fn job(path: &Path) -> (Job, mpsc::UnboundedReceiver<DownloadEvent>) {
    let (events, receiver) = mpsc::unbounded_channel();
    let mut file = File::direct("test.bin".into());
    file.size = Some(6);
    (
        Job {
            item: PlannedFile {
                file,
                output: path.into(),
            },
            connections: 1,
            pause: Arc::new(AtomicBool::new(false)),
            cancel: Arc::new(AtomicBool::new(false)),
            events,
        },
        receiver,
    )
}

const PROBE: &str = "206 Partial Content\r\nConnection: close\r\nContent-Range: bytes 0-0/6\r\nContent-Length: 1\r\nETag: \"v1\"\r\n\r\na";
const FIRST: &str = "206 Partial Content\r\nConnection: close\r\nContent-Range: bytes 0-2/6\r\nContent-Length: 3\r\n\r\nabc";
const EXPIRED: &str = "403 Forbidden\r\nConnection: close\r\nContent-Length: 0\r\n\r\n";
const LAST: &str = "206 Partial Content\r\nConnection: close\r\nContent-Range: bytes 3-5/6\r\nContent-Length: 3\r\n\r\ndef";

#[tokio::test]
async fn expired_link_replaces_url_and_resumes_at_exact_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let (job, mut events) = job(&path);
    let (base, server) = server(vec![PROBE, FIRST, EXPIRED, PROBE, LAST]);
    let calls = AtomicUsize::new(0);
    let loader = Downloader::new().unwrap();
    let run = loader.run_resolving(job, async |_: &File| {
        let id = calls.fetch_add(1, Ordering::Relaxed);
        Ok((format!("{base}/file{id}"), None))
    });
    tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap();
    let requests = server.join().unwrap();
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert!(requests[4].contains("get /file1 "));
    assert!(requests[4].contains("range: bytes=3-5"));
    assert_eq!(fs::read(&path).unwrap(), b"abcdef");
    assert!(!qmeta_path(&path).exists());
    let mut resumed = false;
    while let Ok(event) = events.try_recv() {
        resumed |= matches!(event, DownloadEvent::Planned { resumed: 3, .. });
    }
    assert!(resumed);
}

#[tokio::test]
async fn changed_version_does_not_overwrite_existing_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("file");
    let (job, _) = job(&path);
    let changed = "206 Partial Content\r\nConnection: close\r\nContent-Range: bytes 0-0/6\r\nContent-Length: 1\r\nETag: \"v2\"\r\n\r\nx";
    let (base, server) = server(vec![PROBE, FIRST, EXPIRED, changed]);
    let loader = Downloader::new().unwrap();
    let run = loader.run_resolving(job, async |_: &File| Ok((base.clone(), None)));
    let err = tokio::time::timeout(Duration::from_secs(10), run)
        .await
        .unwrap()
        .unwrap_err();
    assert!(err.to_string().contains("版本"));
    assert_eq!(&fs::read(&path).unwrap()[..3], b"abc");
    assert!(qmeta_path(&path).exists());
    server.join().unwrap();
}

#[tokio::test]
async fn cancel_interrupts_link_recovery() {
    let dir = tempfile::tempdir().unwrap();
    let (job, mut events) = job(&dir.path().join("file"));
    let cancel = job.cancel.clone();
    let (base, server) = server(vec![EXPIRED]);
    let loader = Downloader::new().unwrap();
    let run = loader.run_resolving(job, async |_: &File| Ok((base.clone(), None)));
    let test = async {
        let (result, ()) = tokio::join!(run, async {
            assert!(matches!(
                events.recv().await,
                Some(DownloadEvent::Reconnecting { .. })
            ));
            cancel.store(true, Ordering::Relaxed);
        });
        assert!(result.unwrap_err().is::<Cancelled>());
    };
    tokio::time::timeout(Duration::from_secs(5), test)
        .await
        .unwrap();
    server.join().unwrap();
}
