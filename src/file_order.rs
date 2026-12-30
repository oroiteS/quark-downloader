//! 文件列表和下载队列共用的名称排序。

use crate::cloud::File;
use std::cmp::Ordering;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum NameOrder {
    #[default]
    Ascending,
    Descending,
}

impl NameOrder {
    pub fn reversed(self) -> Self {
        match self {
            Self::Ascending => Self::Descending,
            Self::Descending => Self::Ascending,
        }
    }

    pub fn sort(self, files: &mut [File]) {
        files.sort_by(|a, b| self.compare(a, b));
    }

    pub(crate) fn compare(self, a: &File, b: &File) -> Ordering {
        // 两个方向都让文件夹在前。同名文件以网盘 ID 区分，避免刷新后次序变化。
        b.dir.cmp(&a.dir).then_with(|| {
            let order = compare_names(&a.name, &b.name).then_with(|| a.id.cmp(&b.id));
            match self {
                Self::Ascending => order,
                Self::Descending => order.reverse(),
            }
        })
    }
}

// 比较连续数字的有效位数和内容，日期、集数和超长编号都无需转换成整数。
fn take_number(text: &str) -> (&str, &str) {
    let end = text.bytes().take_while(u8::is_ascii_digit).count();
    let (number, rest) = text.split_at(end);
    (number.trim_start_matches('0'), rest)
}

fn compare_names(left: &str, right: &str) -> Ordering {
    let (mut a, mut b) = (left, right);
    while let (Some(x), Some(y)) = (a.chars().next(), b.chars().next()) {
        let order = if x.is_ascii_digit() && y.is_ascii_digit() {
            let (n, tail_a) = take_number(a);
            let (m, tail_b) = take_number(b);
            (a, b) = (tail_a, tail_b);
            n.len().cmp(&m.len()).then_with(|| n.cmp(m))
        } else {
            a = &a[x.len_utf8()..];
            b = &b[y.len_utf8()..];
            x.to_ascii_lowercase().cmp(&y.to_ascii_lowercase())
        };
        if order != Ordering::Equal {
            return order;
        }
    }
    // 大小写和前导零仅在名称其余部分相同时参与比较。
    a.len().cmp(&b.len()).then_with(|| left.cmp(right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_and_episode_numbers_sort_naturally_with_folders_first() {
        let mut files = [
            "20261121.第7期上.mp4",
            "20261206.第9期下.mp4",
            "20261122.第7期下.mp4",
            "20261121.第7期上纯享.mp4",
            "回顾10",
            "回顾2",
        ]
        .map(|name| File::direct(name.into()));
        files[4].dir = true;
        files[5].dir = true;
        NameOrder::default().sort(&mut files);
        assert_eq!(
            files.each_ref().map(|f| f.name.as_str()),
            [
                "回顾2",
                "回顾10",
                "20261121.第7期上.mp4",
                "20261121.第7期上纯享.mp4",
                "20261122.第7期下.mp4",
                "20261206.第9期下.mp4",
            ]
        );
        NameOrder::default().reversed().sort(&mut files);
        assert_eq!(
            files.each_ref().map(|f| f.name.as_str()),
            [
                "回顾10",
                "回顾2",
                "20261206.第9期下.mp4",
                "20261122.第7期下.mp4",
                "20261121.第7期上纯享.mp4",
                "20261121.第7期上.mp4",
            ]
        );
    }

    #[test]
    fn numbers_can_be_padded_repeated_or_larger_than_an_integer() {
        for (before, after) in [
            ("第2期", "第10期"),
            ("A02-9", "a2-10"),
            ("0.mp4", "01.mp4"),
            ("9999999999999999999999999", "10000000000000000000000000"),
            ("相册", "相册2"),
        ] {
            assert_eq!(compare_names(before, after), Ordering::Less);
            assert_eq!(compare_names(after, before), Ordering::Greater);
        }
    }
}
