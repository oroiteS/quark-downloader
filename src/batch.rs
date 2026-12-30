//! 列表选择与批量下载规划。选择按显示顺序保存，文件夹展开后再逐个获取下载地址。

use crate::{cloud::File, file_order::NameOrder};
use anyhow::Result;
use std::{
    collections::{BTreeSet, HashSet},
    fs,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub struct Selection {
    rows: BTreeSet<usize>,
    anchor: Option<usize>,
}

impl Selection {
    pub fn contains(&self, row: usize) -> bool {
        self.rows.contains(&row)
    }

    pub fn len(&self) -> usize {
        self.rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.rows.is_empty()
    }

    pub fn clear(&mut self) {
        self.rows.clear();
        self.anchor = None;
    }

    pub fn select_all(&mut self, count: usize) {
        self.rows = (0..count).collect();
        self.anchor = (count > 0).then_some(0);
    }

    /// 普通点击替换选择，Ctrl 或 Command 切换一项，Shift 以最后一次非范围点击为起点。
    pub fn click(&mut self, row: usize, toggle: bool, shift: bool) {
        if shift && let Some(start) = self.anchor {
            if !toggle {
                self.rows.clear();
            }
            self.rows.extend(start.min(row)..=start.max(row));
            return;
        }
        if !toggle {
            self.rows.clear();
        }
        if !self.rows.insert(row) {
            self.rows.remove(&row);
        }
        self.anchor = (!self.rows.is_empty()).then_some(row);
    }

    pub fn selected<'a>(&'a self, items: &'a [File]) -> impl Iterator<Item = &'a File> {
        self.rows.iter().filter_map(|&index| items.get(index))
    }

    /// 新页并入列表或切换顺序时，选择和 Shift 起点都跟着原文件移动。
    pub fn sort_by_name(&mut self, files: &mut Vec<File>, order: NameOrder) {
        if self.is_empty() {
            order.sort(files);
            return;
        }
        let old = std::mem::take(self);
        let mut indexed: Vec<_> = files.drain(..).enumerate().collect();
        indexed.sort_by(|(_, a), (_, b)| order.compare(a, b));
        for (old_index, file) in indexed {
            let row = files.len();
            if old.contains(old_index) {
                self.rows.insert(row);
            }
            if old.anchor == Some(old_index) {
                self.anchor = Some(row);
            }
            files.push(file);
        }
    }
}

pub struct PlannedFile {
    pub file: File,
    pub output: PathBuf,
}

#[derive(Default)]
pub struct Plan {
    pub files: Vec<PlannedFile>,
    pub errors: Vec<String>,
}

/// 深度优先展开选中的目录。远端目录可能重复出现，不能无限递归。
pub async fn plan(
    folder: &Path,
    entries: Vec<File>,
    mut list: impl AsyncFnMut(String) -> Result<Vec<File>>,
) -> Plan {
    let mut plan = Plan::default();
    let mut visited = HashSet::new();
    let mut reserved = HashSet::new();
    let mut pending: Vec<_> = entries
        .into_iter()
        .rev()
        .map(|file| (folder.to_owned(), file))
        .collect();
    while let Some((parent, file)) = pending.pop() {
        if file.dir && !visited.insert(file.id.clone()) {
            continue;
        }
        let output = match available_path(&parent, &file.name, file.dir, &mut reserved) {
            Ok(path) => path,
            Err(error) => {
                plan.errors
                    .push(format!("无法保存「{}」：{error}", file.name));
                continue;
            }
        };
        if file.dir {
            match list(file.id).await {
                Ok(children) => pending.extend(
                    children
                        .into_iter()
                        .rev()
                        .map(|child| (output.clone(), child)),
                ),
                Err(error) => plan
                    .errors
                    .push(format!("无法读取「{}」：{error}", file.name)),
            }
        } else {
            plan.files.push(PlannedFile { file, output });
        }
    }
    plan
}

fn local_name(raw: &str) -> String {
    // 远端名称始终只对应一个路径分量，包括 "."、".." 和 Windows 保留名。
    let clean = raw.replace(|c: char| c.is_control() || "/\\:*?\"<>|".contains(c), "_");
    let name = clean.trim_end_matches([' ', '.']);
    if name.is_empty() {
        return "未命名".into();
    }
    let stem = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end()
        .to_ascii_uppercase();
    if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit())
    {
        return format!("_{name}");
    }
    name.to_owned()
}

fn metadata(path: &Path) -> std::io::Result<Option<fs::Metadata>> {
    match fs::symlink_metadata(path) {
        Ok(meta) => Ok(Some(meta)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

// 同一批文件规划时还没有落盘，常用的 macOS 和 Windows 卷不区分大小写。
fn reservation(path: &Path) -> PathBuf {
    if cfg!(any(target_os = "macos", target_os = "windows")) {
        PathBuf::from(path.to_string_lossy().to_lowercase())
    } else {
        path.to_path_buf()
    }
}

fn available_path(
    parent: &Path,
    raw: &str,
    dir: bool,
    reserved: &mut HashSet<PathBuf>,
) -> Result<PathBuf> {
    let name = local_name(raw);
    let (stem, ext) = if !dir
        && let Some((stem, ext)) = name.rsplit_once('.')
        && !stem.is_empty()
    {
        (stem, format!(".{ext}"))
    } else {
        (name.as_str(), String::new())
    };
    for n in 0usize.. {
        let leaf = if n == 0 {
            name.clone()
        } else {
            format!("{stem} ({n}){ext}")
        };
        let path = parent.join(&leaf);
        let key = reservation(&path);
        if reserved.contains(&key) {
            continue;
        }
        let existing = metadata(&path)?;
        if dir {
            if existing.is_some_and(|m| !m.is_dir()) {
                continue;
            }
        } else {
            let ledger = parent.join(format!("{leaf}.qmeta"));
            let tmp = parent.join(format!("{leaf}.qmeta.tmp"));
            let sidecars = [reservation(&ledger), reservation(&tmp)];
            if sidecars.iter().any(|key| reserved.contains(key)) || metadata(&tmp)?.is_some() {
                continue;
            }
            // 仅恢复既有的普通文件与断点账本。不得穿过软链接写到下载目录以外。
            match (existing, metadata(&ledger)?) {
                (None, None) => {}
                (Some(file), Some(meta)) if file.is_file() && meta.is_file() => {}
                _ => continue,
            }
            reserved.extend(sidecars);
        }
        reserved.insert(key);
        return Ok(path);
    }
    unreachable!()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(selection: &Selection) -> Vec<usize> {
        selection.rows.iter().copied().collect()
    }

    #[test]
    fn click_replaces_modifier_toggles_and_shift_keeps_a_stable_anchor() {
        let mut s = Selection::default();
        s.click(9, false, false);
        s.click(3, true, false);
        assert_eq!(rows(&s), [3, 9]);
        s.click(9, true, false);
        assert_eq!(rows(&s), [3]);
        s.click(8, false, false);
        s.click(5, false, true);
        assert_eq!(rows(&s), [5, 6, 7, 8]);
        s.click(7, false, true);
        assert_eq!(rows(&s), [7, 8]);
        s.click(11, true, true);
        assert_eq!(rows(&s), [7, 8, 9, 10, 11]);
        s.click(2, false, false);
        assert_eq!(rows(&s), [2]);
        s.clear();
        s.click(4, false, true);
        assert_eq!(rows(&s), [4]);
    }

    #[test]
    fn selections_cross_pages_in_display_order() {
        let files: Vec<_> = (0..120).map(|i| File::direct(i.to_string())).collect();
        let mut s = Selection::default();
        s.click(52, false, false);
        s.click(48, false, true);
        s.click(3, true, false);
        let picked: Vec<_> = s.selected(&files).map(|f| f.name.as_str()).collect();
        assert_eq!(picked, ["3", "48", "49", "50", "51", "52"]);
        s.select_all(files.len());
        assert_eq!(s.selected(&files).count(), 120);
        s.clear();
        assert!(s.is_empty());
    }

    #[test]
    fn sorting_the_whole_directory_keeps_selection_and_shift_anchor() {
        // 模拟分四页到达的 195 项，后续页的文件穿插在第一页中。
        let mut files = Vec::new();
        let mut s = Selection::default();
        for page in 0..4 {
            files.extend(
                (page..195)
                    .step_by(4)
                    .map(|n| File::direct(format!("{n}.mp4"))),
            );
            s.sort_by_name(&mut files, NameOrder::Ascending);
            if page == 0 {
                s.click(1, false, false);
                s.click(3, true, false);
            }
        }
        assert_eq!(rows(&s), [4, 12]);
        assert!(
            files
                .iter()
                .enumerate()
                .all(|(n, f)| f.name == format!("{n}.mp4"))
        );
        s.sort_by_name(&mut files, NameOrder::Descending);
        let picked: Vec<_> = s.selected(&files).map(|f| f.name.as_str()).collect();
        assert_eq!(picked, ["12.mp4", "4.mp4"]);
        s.click(180, false, true);
        let picked: Vec<_> = s.selected(&files).map(|f| f.name.as_str()).collect();
        assert_eq!(picked, ["14.mp4", "13.mp4", "12.mp4"]);
    }

    fn folder(id: &str) -> File {
        let mut entry = File::direct(id.into());
        entry.id = id.into();
        entry.dir = true;
        entry
    }

    #[tokio::test]
    async fn nested_folders_keep_order_and_one_bad_folder_does_not_drop_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let entries = vec![
            folder("照片"),
            folder("失败"),
            File::direct("最后.txt".into()),
        ];
        let result = plan(dir.path(), entries, async |id: String| match id.as_str() {
            "照片" => Ok(vec![File::direct("1.jpg".into()), folder("家庭")]),
            "家庭" => Ok(vec![folder("照片"), File::direct("2.jpg".into())]),
            _ => anyhow::bail!("未找到文件夹"),
        })
        .await;
        let outputs: Vec<_> = result
            .files
            .iter()
            .map(|f| f.output.strip_prefix(dir.path()).unwrap())
            .collect();
        assert_eq!(
            outputs,
            [
                Path::new("照片/1.jpg"),
                Path::new("照片/家庭/2.jpg"),
                Path::new("最后.txt")
            ]
        );
        assert_eq!(result.errors.len(), 1);
    }

    #[test]
    fn avoids_name_collisions_and_path_traversal() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut used = HashSet::new();
        fs::write(root.join("a_b.txt"), b"keep").unwrap();
        let mut path = |name: &str, dir| available_path(root, name, dir, &mut used).unwrap();
        assert_eq!(path("a/b.txt", false), root.join("a_b (1).txt"));
        assert_eq!(path("a:b.txt", false), root.join("a_b (2).txt"));
        assert_eq!(path("..", true), root.join("未命名"));
        assert_eq!(path("NUL.txt", false), root.join("_NUL.txt"));
        assert_eq!(path("test", false), root.join("test"));
        assert_eq!(path("test.qmeta", false), root.join("test (1).qmeta"));
        // test (1) 的断点文件名也已被占用，两个候选名称都要避开。
        assert_eq!(path("test", false), root.join("test (2)"));
        #[cfg(any(target_os = "macos", target_os = "windows"))]
        {
            assert_eq!(path("cover.jpg", false), root.join("cover.jpg"));
            assert_eq!(path("COVER.jpg", false), root.join("COVER (1).jpg"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn avoids_existing_symlinks_for_directories_and_sidecars() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut used = HashSet::new();
        symlink(root, root.join("folder")).unwrap();
        symlink(root.join("missing"), root.join("note.qmeta")).unwrap();
        assert_eq!(
            available_path(root, "folder", true, &mut used).unwrap(),
            root.join("folder (1)")
        );
        assert_eq!(
            available_path(root, "note", false, &mut used).unwrap(),
            root.join("note (1)")
        );
    }
}
