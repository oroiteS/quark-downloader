//! 飞舞下载核心。网络、分片规划和断点账本与 GPUI 界面解耦，方便测试和复用。

pub mod batch;
pub mod cloud;
pub mod downloader;
pub mod file_order;
pub mod planner;
pub mod probe;
pub mod qmeta;
pub mod qrlogin;
pub mod queue;
pub mod run_log;
pub mod session;

pub use downloader::{Cancelled, DownloadConfig, DownloadEvent, DownloadResult, Downloader};
pub use planner::{Segment, split};

#[cfg(test)]
mod recovery_tests;
