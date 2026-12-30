//! 夸克扫码登录与终端二维码渲染。
//!
//! 该模块只负责登录会话和 Cookie 获取。下载器通过 `DownloadConfig.cookie`
//! 消费登录结果，GUI 与命令行都可以复用同一套协议。

use anyhow::{Context, Result, anyhow};
use qrcode::{QrCode, render::unicode};
use reqwest::{Client, StatusCode, header};
use serde::Deserialize;
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::Path,
    sync::atomic::{AtomicU64, Ordering},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::time::sleep;

const UOP_BASE: &str = "https://uop.quark.cn";
const CLIENT_ID: &str = "532";
pub(crate) const USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) quark-cloud-drive/3.14.2 Chrome/112.0.5615.165 Electron/24.1.3.8 Safari/537.36 Channel/pckk_other_ch";
const QR_TIMEOUT: Duration = Duration::from_secs(300);
const POLL_INTERVAL: Duration = Duration::from_millis(1200);
static REQUEST_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 扫码登录状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QrState {
    Waiting,
    Scanned,
    GotTicket,
    Invalid,
    Expired,
    Timeout,
}

/// 一轮轮询结果。
#[derive(Debug, Clone)]
pub struct QrPoll {
    pub state: QrState,
    pub ticket: Option<String>,
}

/// 夸克账号的轻量展示信息。
#[derive(Debug, Clone, Default)]
pub struct AccountInfo {
    pub nickname: String,
    pub avatar_url: String,
}

/// 扫码登录会话。
pub struct QrLogin {
    client: Client,
    cookies: BTreeMap<String, String>,
    token: String,
    scan_url: String,
    started: Instant,
}

#[derive(Debug, Deserialize)]
struct UopEnvelope {
    status: i64,
    #[serde(default)]
    message: String,
    #[serde(default)]
    data: Option<Value>,
}

/// 启动扫码登录并获取二维码地址。
pub async fn start_qr_login() -> Result<QrLogin> {
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(15))
        .pool_max_idle_per_host(8)
        .build()
        .context("创建扫码登录 HTTP 客户端失败")?;
    let mut login = QrLogin {
        client,
        cookies: BTreeMap::new(),
        token: String::new(),
        scan_url: String::new(),
        started: Instant::now(),
    };
    let url = format!(
        "{UOP_BASE}/cas/ajax/getTokenForQrcodeLogin?client_id={CLIENT_ID}&v=1.2&request_id={}",
        request_id()
    );
    let body = login.get(&url, false).await?;
    let envelope: UopEnvelope = serde_json::from_slice(&body).context("解析扫码 token 响应失败")?;
    if envelope.status != 2_000_000 {
        return Err(anyhow!(
            "获取扫码 token 失败(status={}): {}",
            envelope.status,
            envelope.message
        ));
    }
    let token = member_string(envelope.data.as_ref(), "token")
        .ok_or_else(|| anyhow!("取 token 响应缺少 data.members.token"))?;
    let scan_url = format!(
        "https://su.quark.cn/4_eMHBJ?token={}&client_id={CLIENT_ID}&ssb=weblogin&uc_param_str=&uc_biz_str=S:custom|OPT:SAREA@0|OPT:IMMERSIVE@1|OPT:BACK_BTN_STYLE@0",
        percent_encode(&token)
    );
    login.token = token;
    login.scan_url = scan_url;
    login.started = Instant::now();
    Ok(login)
}

impl QrLogin {
    /// 启动新的扫码登录会话。
    pub async fn start() -> Result<Self> {
        start_qr_login().await
    }

    /// 返回手机扫码地址。
    pub fn scan_url(&self) -> &str {
        &self.scan_url
    }

    /// 将扫码地址渲染为终端 Unicode 二维码。
    pub fn render_terminal(&self) -> Result<String> {
        let code = QrCode::new(self.scan_url.as_bytes()).context("生成登录二维码失败")?;
        Ok(code.render::<unicode::Dense1x2>().quiet_zone(true).build())
    }

    /// 等待下一轮轮询节奏。
    pub async fn wait_poll_interval() {
        sleep(POLL_INTERVAL).await;
    }

    /// 轮询一次扫码状态。
    pub async fn poll(&mut self) -> Result<QrPoll> {
        if self.started.elapsed() >= QR_TIMEOUT {
            return Ok(QrPoll {
                state: QrState::Timeout,
                ticket: None,
            });
        }
        let url = format!(
            "{UOP_BASE}/cas/ajax/getServiceTicketByQrcodeToken?client_id={CLIENT_ID}&v=1.2&token={}&request_id={}",
            percent_encode(&self.token),
            request_id()
        );
        let body = match self.get(&url, false).await {
            Ok(body) => body,
            Err(_) => {
                return Ok(QrPoll {
                    state: QrState::Waiting,
                    ticket: None,
                });
            }
        };
        let envelope: UopEnvelope = match serde_json::from_slice(&body) {
            Ok(value) => value,
            Err(_) => {
                return Ok(QrPoll {
                    state: QrState::Waiting,
                    ticket: None,
                });
            }
        };
        if let Some(ticket) = member_string(envelope.data.as_ref(), "service_ticket") {
            return Ok(QrPoll {
                state: QrState::GotTicket,
                ticket: Some(ticket),
            });
        }
        let state = match envelope.status {
            50_004_001 => QrState::Waiting,
            50_004_002 => QrState::Invalid,
            50_004_003 => QrState::Expired,
            _ if data_non_empty(envelope.data.as_ref()) => QrState::Scanned,
            _ => QrState::Waiting,
        };
        Ok(QrPoll {
            state,
            ticket: None,
        })
    }

    /// 使用 service_ticket 换取完整 Cookie，并返回账号展示信息。
    pub async fn exchange_cookie_with_info(
        &mut self,
        ticket: &str,
    ) -> Result<(String, AccountInfo)> {
        let ticket = percent_encode(ticket);
        let account_url = format!("https://pan.quark.cn/account/info?st={ticket}&lw=scan");
        let account_body = self
            .get_with_accept(&account_url, "text/html,application/xhtml+xml,*/*;q=0.8")
            .await?;
        let envelope: Value = serde_json::from_slice(&account_body).context("解析账号响应失败")?;
        if envelope.get("success").and_then(Value::as_bool) != Some(true) {
            return Err(anyhow!("换 Cookie 失败：账号响应未确认成功"));
        }
        let account = parse_account(&envelope);
        let followups = [
            "https://pan.quark.cn/list".to_string(),
            "https://drive-pc.quark.cn/1/clouddrive/file/sort?pr=ucpro&fr=pc&uc_param_str=&pdir_fid=0&_page=1&_size=50&_fetch_total=1&_sort=file_type:asc,updated_at:desc".to_string(),
            "https://drive.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&uc_param_str=&fetch_subscribe=true".to_string(),
        ];
        let mut failures = Vec::new();
        for url in followups {
            if let Err(error) = self.get(&url, true).await {
                failures.push(error.to_string());
            }
        }
        let cookie = self.cookie_string();
        if !self
            .cookies
            .get("__pus")
            .is_some_and(|value| !value.is_empty())
            && !self
                .cookies
                .get("__puus")
                .is_some_and(|value| !value.is_empty())
        {
            let suffix = if failures.is_empty() {
                String::new()
            } else {
                format!("，后续请求失败：{}", failures.join("；"))
            };
            return Err(anyhow!("换 Cookie 失败：响应未下发登录 Cookie{suffix}"));
        }
        Ok((cookie, account))
    }

    /// 使用 service_ticket 换取完整 Cookie，并完成网盘侧 Cookie 补全。
    pub async fn exchange_cookie(&mut self, ticket: &str) -> Result<String> {
        self.exchange_cookie_with_info(ticket)
            .await
            .map(|(cookie, _)| cookie)
    }

    async fn get(&mut self, url: &str, quiet_status: bool) -> Result<Vec<u8>> {
        self.get_with_accept_inner(url, None, quiet_status).await
    }

    async fn get_with_accept(&mut self, url: &str, accept: &str) -> Result<Vec<u8>> {
        self.get_with_accept_inner(url, Some(accept), false).await
    }

    async fn get_with_accept_inner(
        &mut self,
        url: &str,
        accept: Option<&str>,
        quiet_status: bool,
    ) -> Result<Vec<u8>> {
        let mut request = self.client.get(url);
        request = apply_headers(request, &self.cookie_string(), accept);
        let response = request.send().await.context("扫码登录请求失败")?;
        self.merge_set_cookie(&response);
        let status = response.status();
        let body = response
            .bytes()
            .await
            .context("读取扫码登录响应失败")?
            .to_vec();
        if status != StatusCode::OK && !quiet_status {
            return Err(anyhow!("扫码登录服务返回 HTTP {status}"));
        }
        if status != StatusCode::OK {
            return Err(anyhow!("后续 Cookie 请求返回 HTTP {status}"));
        }
        Ok(body)
    }

    fn merge_set_cookie(&mut self, response: &reqwest::Response) {
        for value in response.headers().get_all(header::SET_COOKIE).iter() {
            let Ok(value) = value.to_str() else { continue };
            let Some(first) = value.split(';').next() else {
                continue;
            };
            let Some((name, value)) = first.split_once('=') else {
                continue;
            };
            if !name.trim().is_empty() {
                self.cookies
                    .insert(name.trim().to_owned(), value.trim().to_owned());
            }
        }
    }

    fn cookie_string(&self) -> String {
        self.cookies
            .iter()
            .map(|(name, value)| format!("{name}={value}"))
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// 使用已保存的 Cookie 查询网盘容量，返回总容量和已用容量。
pub async fn fetch_capacity(cookie: &str) -> Result<(u64, u64)> {
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(12))
        .build()
        .context("创建容量查询 HTTP 客户端失败")?;
    let response = client
        .get("https://drive-pc.quark.cn/1/clouddrive/member?pr=ucpro&fr=pc&uc_param_str=&fetch_subscribe=true")
        .header(header::COOKIE, cookie)
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")
        .send()
        .await
        .context("查询网盘容量失败")?;
    if !response.status().is_success() {
        return Err(anyhow!("查询网盘容量返回 HTTP {}", response.status()));
    }
    let body = response.bytes().await.context("读取网盘容量响应失败")?;
    let envelope: Value = serde_json::from_slice(&body).context("解析网盘容量响应失败")?;
    parse_capacity(&envelope)
}

fn parse_capacity(envelope: &Value) -> Result<(u64, u64)> {
    // 普通空间和保密空间是不同的口径。优先展示网盘本身的用量，不能相加。
    let data = envelope.get("data").unwrap_or(envelope);
    for (total_key, used_keys) in [
        (
            "total_capacity",
            &["use_capacity", "used_capacity", "used"][..],
        ),
        ("total", &["used", "used_capacity", "use_capacity"][..]),
        ("secret_total_capacity", &["secret_use_capacity"][..]),
    ] {
        if let Some(total) = value_u64(data, total_key).filter(|v| *v > 0) {
            let used = used_keys
                .iter()
                .find_map(|key| value_u64(data, key))
                .context("未返回已用空间")?;
            return Ok((total, used));
        }
    }
    Err(anyhow!("未返回网盘容量"))
}

fn parse_account(value: &Value) -> AccountInfo {
    let pick = |keys: &[&str]| {
        keys.iter()
            .find_map(|key| value_string(value, key))
            .unwrap_or_default()
    };
    AccountInfo {
        nickname: pick(&["nickname", "nickName", "nick_name"]),
        avatar_url: pick(&[
            "avatarUri",
            "avatar_uri",
            "avatarUrl",
            "avatar_url",
            "avatar",
            "headimgurl",
            "head_url",
            "portrait",
        ]),
    }
}

/// 使用现有 Cookie 读取当前账号的昵称和头像。
pub async fn fetch_account_info(cookie: &str) -> Result<AccountInfo> {
    let client = Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(12))
        .build()
        .context("创建账号信息 HTTP 客户端失败")?;
    let response = client
        .get("https://pan.quark.cn/account/info?fr=pc&platform=pc")
        .header(header::COOKIE, cookie)
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9")
        .send()
        .await
        .context("查询账号信息失败")?;
    if !response.status().is_success() {
        return Err(anyhow!("查询账号信息返回 HTTP {}", response.status()));
    }
    let envelope: Value = response
        .bytes()
        .await
        .context("读取账号信息响应失败")
        .and_then(|body| serde_json::from_slice(&body).context("解析账号信息响应失败"))?;
    let info = parse_account(&envelope);
    if envelope.get("success").and_then(Value::as_bool) == Some(false)
        || (info.nickname.is_empty() && info.avatar_url.is_empty())
    {
        return Err(anyhow!("未获取到账号资料"));
    }
    Ok(info)
}

/// 将 Cookie 写入指定文件，供 GUI 或下载命令复用。
pub fn save_cookie(path: &Path, cookie: &str) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("创建 Cookie 目录 {} 失败", parent.display()))?;
    }
    std::fs::write(path, cookie)
        .with_context(|| format!("保存 Cookie 到 {} 失败", path.display()))?;
    Ok(())
}

/// 读取 Cookie 文件。空文件视为未登录。
pub fn load_cookie(path: &Path) -> Result<Option<String>> {
    if !path.exists() {
        return Ok(None);
    }
    let cookie = std::fs::read_to_string(path)
        .with_context(|| format!("读取 Cookie 文件 {} 失败", path.display()))?;
    let cookie = cookie.trim().to_owned();
    Ok((!cookie.is_empty()).then_some(cookie))
}

/// 默认 Cookie 文件路径，允许 `FEIWU_COOKIE_FILE` 覆盖。
pub fn default_cookie_path() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("FEIWU_COOKIE_FILE") {
        return path.into();
    }
    if let Some(home) = std::env::var_os("HOME") {
        return std::path::PathBuf::from(home).join(".config/feiwu/cookie");
    }
    std::path::PathBuf::from("feiwu.cookie")
}

fn apply_headers(
    mut request: reqwest::RequestBuilder,
    cookie: &str,
    accept: Option<&str>,
) -> reqwest::RequestBuilder {
    request = request
        .header(header::USER_AGENT, USER_AGENT)
        .header(
            header::ACCEPT,
            accept.unwrap_or("application/json, text/plain, */*"),
        )
        .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9,en;q=0.8")
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ORIGIN, "https://pan.quark.cn")
        .header(header::CACHE_CONTROL, "no-cache")
        .header(header::PRAGMA, "no-cache")
        .header(header::DNT, "1")
        .header(header::CONNECTION, "keep-alive")
        .header(header::COOKIE, cookie);
    request
}

fn member_string(data: Option<&Value>, key: &str) -> Option<String> {
    data?
        .get("members")?
        .get(key)?
        .as_str()
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned)
}

fn value_string(value: &Value, key: &str) -> Option<String> {
    let data = value.get("data").unwrap_or(value);
    [
        Some(data),
        data.get("members"),
        data.get("user"),
        Some(value),
    ]
    .into_iter()
    .flatten()
    .filter_map(|node| node.get(key)?.as_str())
    .map(str::trim)
    .find(|s| !s.is_empty())
    .map(str::to_owned)
}

fn value_u64(value: &Value, key: &str) -> Option<u64> {
    value.get(key).and_then(|value| {
        value
            .as_u64()
            .or_else(|| value.as_i64().and_then(|value| u64::try_from(value).ok()))
            .or_else(|| value.as_str().and_then(|value| value.parse().ok()))
    })
}

fn data_non_empty(data: Option<&Value>) -> bool {
    data.is_some_and(|value| {
        !value.is_null() && value.as_object().is_none_or(|object| !object.is_empty())
    })
}

fn request_id() -> String {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |value| value.as_nanos() as u64);
    let counter = REQUEST_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{:032x}", ((nanos as u128) << 64) | counter as u128)
}

fn percent_encode(value: &str) -> String {
    url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookie_file_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/cookie");
        save_cookie(&path, "__puus=test").unwrap();
        assert_eq!(load_cookie(&path).unwrap().as_deref(), Some("__puus=test"));
    }

    #[test]
    fn encodes_scan_token() {
        assert_eq!(percent_encode("a+b"), "a%2Bb");
    }

    #[test]
    fn profile_fields_can_be_nested() {
        let info = parse_account(&serde_json::json!({
            "data": {"nickname": " ", "members":{"nickName":" 小鱼 "}, "avatarUri":"//image.quark.cn/a"}
        }));
        assert_eq!(info.nickname, "小鱼");
        assert_eq!(info.avatar_url, "//image.quark.cn/a");
    }

    #[test]
    fn capacity_does_not_double_count_private_storage() {
        let response = serde_json::json!({"data":{
            "total_capacity":"100", "use_capacity":0,
            "secret_total_capacity":100, "secret_use_capacity":50
        }});
        assert_eq!(parse_capacity(&response).unwrap(), (100, 0));
        assert!(parse_capacity(&serde_json::json!({"data":{}})).is_err());
        assert_eq!(
            parse_capacity(&serde_json::json!({"total":32,"used":"4"})).unwrap(),
            (32, 4)
        );
    }
}
