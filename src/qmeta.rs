//! `.qmeta` 断点账本。写临时文件、刷盘再 rename，保证中断时保留旧快照。

use crate::planner::Segment;
use anyhow::{Context, Result, anyhow};
use std::{fs, fs::OpenOptions, io::Write, path::Path};

/// 任务的总长度和每个分片已写字节数。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QMeta {
    pub total: u64,
    pub written: Vec<u64>,
}

/// 按固定文本格式原子保存断点。
pub fn save(path: &Path, meta: &QMeta, segments: &[Segment]) -> Result<()> {
    if meta.total == 0 || meta.written.len() != segments.len() {
        return Err(anyhow!("qmeta 与分片布局不匹配"));
    }
    let mut text = format!("{}\n{}\n", meta.total, segments.len());
    for (segment, written) in segments.iter().zip(&meta.written) {
        if *written > segment.len() {
            return Err(anyhow!("分片 {} 的断点超出长度", segment.index));
        }
        text.push_str(&format!("{},{},{}\n", segment.start, segment.end, written));
    }
    let tmp = path.with_extension("qmeta.tmp");
    let mut file = OpenOptions::new().create(true).truncate(true).write(true).open(&tmp)
        .with_context(|| format!("写入 {}", tmp.display()))?;
    file.write_all(text.as_bytes())?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path).with_context(|| format!("替换 {}", path.display()))?;
    Ok(())
}

/// 读取并校验断点布局，布局变化时拒绝复用旧账本。
pub fn load(path: &Path, segments: &[Segment]) -> Result<QMeta> {
    let text = fs::read_to_string(path).with_context(|| format!("读取 {}", path.display()))?;
    let mut lines = text.lines();
    let total: u64 = lines.next().ok_or_else(|| anyhow!("qmeta 缺少 total"))?.parse()?;
    let count: usize = lines.next().ok_or_else(|| anyhow!("qmeta 缺少片数"))?.parse()?;
    if count != segments.len() {
        return Err(anyhow!("qmeta 片数变化"));
    }
    let mut written = Vec::with_capacity(count);
    for segment in segments {
        let line = lines.next().ok_or_else(|| anyhow!("qmeta 行数不足"))?;
        let fields: Vec<_> = line.split(',').collect();
        if fields.len() != 3 || fields[0].parse::<u64>()? != segment.start || fields[1].parse::<u64>()? != segment.end {
            return Err(anyhow!("qmeta 分片布局变化"));
        }
        let value: u64 = fields[2].parse()?;
        if value > segment.len() {
            return Err(anyhow!("qmeta 断点越界"));
        }
        written.push(value);
    }
    if lines.next().is_some() {
        return Err(anyhow!("qmeta 行数过多"));
    }
    if total != segments.last().map(|s| s.end + 1).unwrap_or(0) {
        return Err(anyhow!("qmeta 总长度变化"));
    }
    Ok(QMeta { total, written })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn round_trips_atomically() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("file.qmeta");
        let segments = vec![Segment { index: 0, start: 0, end: 9 }];
        let meta = QMeta { total: 10, written: vec![4] };
        save(&path, &meta, &segments).unwrap();
        assert_eq!(load(&path, &segments).unwrap(), meta);
    }
}
