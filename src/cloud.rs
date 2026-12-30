//! 桌面端文件浏览。分享、个人网盘和单文件直链共用同一套列表与下载入口。

use crate::qrlogin::USER_AGENT;
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, header};
use serde_json::{Value, json};
use std::{collections::HashSet, time::Duration};
use url::Url;

const API: &str = "https://drive-pc.quark.cn/1/clouddrive";
pub const PAGE_SIZE: usize = 50;

#[derive(Clone)]
pub enum Source {
    Drive,
    Share { id: String, token: String },
    Direct(String),
}

#[derive(Clone)]
pub struct File {
    pub id: String,
    pub name: String,
    pub size: Option<u64>,
    pub dir: bool,
    token: String,
}

impl File {
    pub fn direct(name: String) -> Self {
        Self {
            name,
            id: String::new(),
            size: None,
            dir: false,
            token: String::new(),
        }
    }

    fn parse(value: &Value) -> Option<Self> {
        let name = value
            .get("file_name")
            .or_else(|| value.get("name"))?
            .as_str()?;
        let id = value.get("fid")?.as_str()?;
        if name.is_empty() || id.is_empty() {
            return None;
        }
        Some(Self {
            id: id.into(),
            name: name.into(),
            size: value
                .get("size")
                .and_then(|n| n.as_u64().or_else(|| n.as_str()?.parse().ok())),
            dir: value
                .get("dir")
                .and_then(Value::as_bool)
                .unwrap_or_else(|| value["file_type"].as_i64() == Some(0)),
            token: value["share_fid_token"].as_str().unwrap_or_default().into(),
        })
    }
}

pub fn is_quark(url: &Url) -> bool {
    url.scheme() == "https"
        && url
            .host_str()
            .is_some_and(|h| h == "quark.cn" || h.ends_with(".quark.cn"))
}

fn parse_link(text: &str, code: &str) -> Result<(Url, String)> {
    let mut urls = text
        .match_indices("https://")
        .chain(text.match_indices("http://"))
        .filter_map(|(start, _)| {
            let link = text[start..]
                .split(|c: char| c.is_whitespace() || "，。；）】」<>".contains(c))
                .next()?;
            Url::parse(link)
                .ok()
                .filter(|u| u.has_host() && u.username().is_empty() && u.password().is_none())
        });
    let url = urls
        .next()
        .context("请粘贴完整的分享链接或文件下载地址。")?;
    ensure!(urls.all(|u| u == url), "一次只能打开一个链接，请分开粘贴。");
    let passcode = if !code.trim().is_empty() {
        code.trim().to_string()
    } else if let Some((_, value)) = url
        .query_pairs()
        .find(|(k, _)| k == "pwd" || k == "passcode")
    {
        value.into_owned()
    } else {
        text.split_once("提取码")
            .map(|(_, s)| {
                s.trim_start_matches([' ', ':', '：', '\t'])
                    .chars()
                    .take_while(char::is_ascii_alphanumeric)
                    .collect()
            })
            .unwrap_or_default()
    };
    Ok((url, passcode))
}

pub struct Cloud<'a> {
    client: Client,
    cookie: Option<&'a str>,
}

// 列表和批量下载共用分页逻辑。按文件 ID 跨页去重，显示顺序由客户端决定。
async fn read_pages(
    mut fetch: impl AsyncFnMut(usize) -> Result<Vec<File>>,
    mut append: impl FnMut(Vec<File>) -> Result<()>,
) -> Result<()> {
    let mut seen = HashSet::new();
    for page in 1.. {
        let mut files = fetch(page).await?;
        let last = files.len() < PAGE_SIZE;
        files.retain(|file| seen.insert(file.id.clone()));
        ensure!(
            last || !files.is_empty(),
            "文件列表未能完整加载，请刷新后重试。"
        );
        if !files.is_empty() {
            append(files)?;
        }
        if last {
            break;
        }
    }
    Ok(())
}

impl<'a> Cloud<'a> {
    pub fn new(cookie: Option<&'a str>) -> Result<Self> {
        let client = Client::builder()
            .user_agent(USER_AGENT)
            .timeout(Duration::from_secs(20))
            .build()
            .context("无法连接夸克，请稍后重试。")?;
        Ok(Self { client, cookie })
    }

    async fn request(&self, req: RequestBuilder, failure: &'static str) -> Result<Value> {
        let mut req = req
            .query(&[("pr", "ucpro"), ("fr", "pc"), ("uc_param_str", "")])
            .header(header::REFERER, "https://pan.quark.cn/")
            .header(header::ORIGIN, "https://pan.quark.cn");
        if let Some(cookie) = self.cookie {
            req = req.header(header::COOKIE, cookie);
        }
        let response = req
            .send()
            .await
            .context("连接夸克失败，请检查网络后重试。")?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            bail!("请到「登录」页重新登录。");
        }
        let bytes = response
            .error_for_status()
            .context(failure)?
            .bytes()
            .await
            .context(failure)?;
        let mut body: Value = serde_json::from_slice(&bytes).context(failure)?;
        if body["status"].as_i64() == Some(401) {
            bail!("请到「登录」页重新登录。");
        }
        ensure!(
            body["code"].as_i64().is_none_or(|code| code == 0)
                && body["status"].as_i64().is_none_or(|status| status == 200)
                && !body["data"].is_null(),
            failure
        );
        Ok(body["data"].take())
    }

    fn post(&self, path: &str, data: Value) -> RequestBuilder {
        self.client
            .post(format!("{API}/{path}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body(data.to_string())
    }

    pub async fn open(&self, text: &str, code: &str) -> Result<Source> {
        let (url, passcode) = parse_link(text, code)?;
        if url.host_str() != Some("pan.quark.cn") {
            return Ok(Source::Direct(url.to_string()));
        }
        let id = url
            .path()
            .strip_prefix("/s/")
            .and_then(|s| s.split('/').next())
            .filter(|s| !s.is_empty())
            .context("请复制夸克分享链接，或切换到「我的网盘」。")?;
        let failure = "无法打开分享，请检查链接和提取码是否有效。";
        let data = self
            .request(
                self.post(
                    "share/sharepage/token",
                    json!({"pwd_id":id, "passcode":passcode}),
                ),
                failure,
            )
            .await?;
        let token = data["stoken"]
            .as_str()
            .filter(|s| !s.is_empty())
            .context(failure)?;
        Ok(Source::Share {
            id: id.into(),
            token: token.into(),
        })
    }

    pub async fn read_directory(
        &self,
        source: &Source,
        directory: &str,
        append: impl FnMut(Vec<File>) -> Result<()>,
    ) -> Result<()> {
        read_pages(
            async |page| self.list(source, directory, page).await,
            append,
        )
        .await
    }

    pub async fn list_all(&self, source: &Source, directory: &str) -> Result<Vec<File>> {
        let mut entries = Vec::new();
        self.read_directory(source, directory, |page| {
            entries.extend(page);
            Ok(())
        })
        .await?;
        Ok(entries)
    }

    pub async fn list(&self, source: &Source, directory: &str, page: usize) -> Result<Vec<File>> {
        let req = match source {
            Source::Direct(link) => {
                let url = Url::parse(link)?;
                let name = url
                    .path_segments()
                    .and_then(|mut s| s.next_back())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("夸克下载文件");
                return Ok(vec![File::direct(name.into())]);
            }
            Source::Drive => {
                ensure!(self.cookie.is_some(), "请先登录夸克网盘。");
                self.client.get(format!("{API}/file/sort"))
            }
            Source::Share { id, token } => self
                .client
                .get(format!("{API}/share/sharepage/detail"))
                .query(&[
                    ("pwd_id", id.as_str()),
                    ("stoken", token.as_str()),
                    ("force", "0"),
                    ("ver", "2"),
                ]),
        };
        let req = req
            .query(&[
                ("pdir_fid", directory),
                ("_sort", "file_type:asc,updated_at:desc"),
                ("_fetch_total", "1"),
            ])
            .query(&[("_page", page), ("_size", PAGE_SIZE)]);
        let failure = "文件列表读取失败，请刷新或重新打开链接。";
        let data = self.request(req, failure).await?;
        data["list"]
            .as_array()
            .context(failure)?
            .iter()
            .map(|v| File::parse(v).context(failure))
            .collect()
    }

    pub async fn download_url(&self, source: &Source, file: &File) -> Result<String> {
        let request = match source {
            Source::Direct(url) => return Ok(url.clone()),
            Source::Drive => self.post("file/download", json!({"fids":[file.id]})),
            Source::Share { id, token } => self
                .post(
                    "file/download",
                    json!({
                        "fids":[file.id], "fids_token":[file.token], "pwd_id":id, "stoken":token
                    }),
                )
                .query(&[("entry", "ft")]),
        };
        let failure = "无法获取下载地址，请检查登录状态后重新打开文件。";
        let data = self.request(request, failure).await?;
        let first = data
            .as_array()
            .or_else(|| data["list"].as_array())
            .or_else(|| data["files"].as_array())
            .and_then(|a| a.first())
            .unwrap_or(&data);
        let link = first["download_url"].as_str().context(failure)?;
        ensure!(
            Url::parse(link)
                .is_ok_and(|url| matches!(url.scheme(), "http" | "https") && url.has_host()),
            failure
        );
        Ok(link.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page_files(from: usize, count: usize) -> Vec<File> {
        (from..from + count)
            .map(|index| {
                let mut entry = File::direct(index.to_string());
                entry.id = index.to_string();
                entry
            })
            .collect()
    }

    #[tokio::test]
    async fn directory_includes_later_pages_and_drops_overlaps() {
        let mut ids = Vec::new();
        read_pages(
            async |page| match page {
                1 => Ok(page_files(0, PAGE_SIZE)),
                2 => Ok(page_files(PAGE_SIZE - 1, 3)),
                _ => panic!("unexpected page"),
            },
            |items| {
                ids.extend(items.into_iter().map(|file| file.id));
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(
            ids,
            (0..PAGE_SIZE + 2)
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn repeated_full_page_is_not_a_complete_directory() {
        let result = read_pages(async |_| Ok(page_files(0, PAGE_SIZE)), |_| Ok(())).await;
        assert!(result.is_err());
    }

    #[test]
    fn handles_copied_messages_and_duplicate_links() {
        let url = "https://pan.quark.cn/s/abc";
        let text = format!("分享：{url} {url} 提取码：a12b");
        let (link, code) = parse_link(&text, "").unwrap();
        assert_eq!(link.as_str(), url);
        assert_eq!(code, "a12b");
        assert_eq!(
            parse_link(&format!("{url}?pwd=1111"), "2222").unwrap().1,
            "2222"
        );
        assert!(parse_link(&format!("{url} {url}2"), "").is_err());
        assert!(parse_link("不是链接", "").is_err());
    }

    #[test]
    fn only_attach_session_to_https_quark_hosts() {
        assert!(is_quark(&Url::parse("https://drive-pc.quark.cn/").unwrap()));
        for link in [
            "https://fakequark.cn/",
            "https://quark.cn.example.org/",
            "http://pan.quark.cn/",
        ] {
            assert!(!is_quark(&Url::parse(link).unwrap()));
        }
    }

    #[test]
    fn reads_share_entry() {
        let file = File::parse(
            &json!({"fid":"1", "file_name":"照片.jpg", "size":"123", "share_fid_token":"abc"}),
        )
        .unwrap();
        assert_eq!(file.size, Some(123));
        assert_eq!(file.token, "abc");
        assert!(!file.dir);
    }
}
