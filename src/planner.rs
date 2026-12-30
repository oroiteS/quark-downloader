//! 上游 GeZi 的分片规划规则。规划保持纯函数，便于验证边界和重算续传布局。

/// 一个闭区间分片。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Segment {
    pub index: usize,
    pub start: u64,
    pub end: u64,
}

impl Segment {
    /// 返回分片的字节数。
    pub fn len(self) -> u64 {
        self.end - self.start + 1
    }
}

/// 按上游的自适应规则切分文件，并在大文件头部提供小片加速。
pub fn split(total: u64, threads: usize) -> Vec<Segment> {
    if total == 0 {
        return Vec::new();
    }
    let eff = threads.clamp(1, 2048) as u64;
    let min_seg = if total < 8 * 1024 * 1024 {
        512 * 1024
    } else if total < 64 * 1024 * 1024 {
        256 * 1024
    } else {
        128 * 1024
    };
    let max_seg = if total < 32 * 1024 * 1024 {
        1024 * 1024
    } else if total < 256 * 1024 * 1024 {
        2 * 1024 * 1024
    } else if total < 2 * 1024 * 1024 * 1024 {
        8 * 1024 * 1024
    } else {
        16 * 1024 * 1024
    };
    let base = (total / (eff * 8)).clamp(min_seg, max_seg).max(1);
    let count = total.div_ceil(base).clamp(1, 65_536);
    let final_seg = total.div_ceil(count);
    let mut parts = regular_layout(total, final_seg);

    if total >= 8 * 1024 * 1024 {
        let head_zone = (64 * 1024 * 1024).min(total / 4);
        let head_seg = 1024 * 1024;
        let head_count = head_zone / head_seg;
        if head_count >= 2 && total.saturating_sub(head_count * head_seg) >= min_seg {
            parts.clear();
            for i in 0..head_count {
                parts.push(Segment {
                    index: parts.len(),
                    start: i * head_seg,
                    end: (i + 1) * head_seg - 1,
                });
            }
            let mut start = head_count * head_seg;
            while start < total {
                let end = (start + final_seg - 1).min(total - 1);
                parts.push(Segment { index: parts.len(), start, end });
                start = end + 1;
            }
        }
    }
    parts
}

/// 以固定片长生成覆盖 [0,total-1] 的连续布局。
fn regular_layout(total: u64, width: u64) -> Vec<Segment> {
    let mut result = Vec::with_capacity(total.div_ceil(width) as usize);
    let mut start = 0;
    while start < total {
        let end = (start + width - 1).min(total - 1);
        result.push(Segment { index: result.len(), start, end });
        start = end + 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn covers_file_without_gaps() {
        let parts = split(80 * 1024 * 1024, 64);
        assert!(!parts.is_empty());
        assert_eq!(parts.first().unwrap().start, 0);
        assert_eq!(parts.last().unwrap().end, 80 * 1024 * 1024 - 1);
        for pair in parts.windows(2) {
            assert_eq!(pair[0].end + 1, pair[1].start);
        }
    }

    #[test]
    fn clamps_threads_and_small_files() {
        let one = split(1, 0);
        assert_eq!(one, vec![Segment { index: 0, start: 0, end: 0 }]);
        assert!(split(8 * 1024 * 1024, 100_000).len() <= 65_536);
    }
}
