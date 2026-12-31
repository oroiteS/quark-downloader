//! 同一账号的资料、目录、下载队列共享凭据。网络等待期间不持有同步锁。
use crate::qrlogin::{USER_AGENT, load_cookie, save_cookie};
use anyhow::{Context, Result, bail, ensure};
use reqwest::{Client, RequestBuilder, header};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

fn check_temporary(status: u16) -> Result<()> {
    if matches!(status, 408 | 429 | 500..=599) {
        return Err(
            crate::downloader::Recoverable(format!("夸克暂时不可用（HTTP {status}）")).into(),
        );
    }
    Ok(())
}

const CONFIG: &str = "https://drive-pc.quark.cn/1/clouddrive/config?pr=ucpro&fr=pc";
const RENEW_INTERVAL: Duration = Duration::from_secs(90 * 60);

pub struct Session {
    state: Mutex<State>,
    refresh: tokio::sync::Mutex<()>,
}

struct State {
    cookie: Option<String>,
    // 只有来自文件的账号才回写。环境变量里的凭据不落盘。
    saved: Option<(PathBuf, String)>,
}

fn pairs(cookie: &str) -> BTreeMap<&str, &str> {
    cookie
        .split(';')
        .filter_map(|pair| {
            let (name, value) = pair.trim().split_once('=')?;
            Some((name.trim(), value.trim()))
        })
        .collect()
}

fn join(cookies: BTreeMap<&str, &str>) -> String {
    cookies
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("; ")
}

fn long_lived(cookie: &str) -> Option<String> {
    let mut jar = pairs(cookie);
    jar.remove("__puus");
    jar.get("__pus")
        .is_some_and(|value| !value.is_empty())
        .then(|| join(jar))
}

impl Session {
    pub fn new(cookie: String, path: Option<PathBuf>) -> Self {
        Self {
            state: Mutex::new(State {
                saved: path.map(|p| (p, cookie.clone())),
                cookie: Some(cookie),
            }),
            refresh: tokio::sync::Mutex::new(()),
        }
    }

    pub fn cookie(&self) -> Result<String> {
        self.state
            .lock()
            .unwrap()
            .cookie
            .clone()
            .context("账号已退出或切换，请重新打开文件。")
    }

    // 切换或退出与凭据写入互斥，旧请求完成时不能恢复旧账号。
    pub fn close_with(&self, change: impl FnOnce() -> Result<()>) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        change()?;
        state.cookie = None;
        state.saved = None;
        Ok(())
    }

    fn merge(&self, sent: &str, headers: &header::HeaderMap) -> Result<()> {
        let mut state = self.state.lock().unwrap();
        let current = state.cookie.as_deref().context("账号已退出或切换。")?;
        let original = pairs(sent);
        let mut jar = pairs(current);
        let mut changed = false;
        for raw in headers.get_all(header::SET_COOKIE).iter() {
            let Ok(raw) = raw.to_str() else { continue };
            let mut fields = raw.split(';');
            let Some((name, value)) = fields.next().and_then(|v| v.trim().split_once('=')) else {
                continue;
            };
            let (name, value) = (name.trim(), value.trim());
            // 只接收账号接口签发的凭据。迟到响应不得覆盖另一请求刚刚轮换的值。
            if !matches!(name, "__pus" | "__puus")
                || value.is_empty()
                || fields.any(|field| field.trim().eq_ignore_ascii_case("max-age=0"))
                || jar.get(name) != original.get(name)
                || jar.get(name).copied() == Some(value)
            {
                continue;
            }
            jar.insert(name, value);
            changed = true;
        }
        if changed {
            let cookie = join(jar);
            if let Some((path, saved)) = &mut state.saved {
                // 其它窗口可能已经退出或换号，不能覆盖其文件。
                if load_cookie(path).ok().flatten().as_ref() == Some(saved) {
                    if save_cookie(path, &cookie).is_ok() {
                        *saved = cookie.clone();
                    } else {
                        eprintln!("登录信息已更新，但未能保存到本机。");
                    }
                }
            }
            state.cookie = Some(cookie);
        }
        Ok(())
    }

    async fn renew(&self, client: &Client, sent: &str, config: &str) -> Result<()> {
        let _guard = self.refresh.lock().await;
        let current = self.cookie()?;
        if current != sent {
            return Ok(());
        }
        let Some(stripped) = long_lived(&current) else {
            return Ok(());
        };
        let response = client
            .get(config)
            .header(header::REFERER, "https://pan.quark.cn/")
            .header(header::ORIGIN, "https://pan.quark.cn")
            .header(header::ACCEPT, "application/json, text/plain, */*")
            .header(header::COOKIE, stripped)
            .send()
            .await
            .context("暂时无法更新登录信息，请检查网络后重试。")?;
        let status = response.status().as_u16();
        check_temporary(status)?;
        if matches!(status, 401 | 412) {
            return Ok(());
        }
        ensure!(
            response.status().is_success(),
            "暂时无法更新登录信息，请稍后重试。"
        );
        self.merge(&current, response.headers())
    }

    pub fn keep_alive(self: &Arc<Self>) {
        let weak = Arc::downgrade(self);
        std::thread::spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            while weak.strong_count() > 0 {
                std::thread::sleep(RENEW_INTERVAL);
                let Some(session) = weak.upgrade() else { break };
                let Ok(cookie) = session.cookie() else { break };
                rt.block_on(async {
                    if let Ok(client) = client() {
                        let _ = session.renew(&client, &cookie, CONFIG).await;
                    }
                });
            }
        });
    }
}

pub(crate) fn client() -> Result<Client> {
    Client::builder()
        .user_agent(USER_AGENT)
        .timeout(Duration::from_secs(20))
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .context("无法连接夸克，请稍后重试。")
}

/// 只传递业务码，不把响应正文、临时凭证或带签名的地址带到界面。
#[derive(Debug)]
pub(crate) struct ApiError {
    pub code: i64,
    pub failure: &'static str,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}（错误码 {}）", self.failure, self.code)
    }
}

impl std::error::Error for ApiError {}

pub(crate) async fn request(
    client: &Client,
    session: Option<&Session>,
    req: RequestBuilder,
    failure: &'static str,
) -> Result<Value> {
    request_with_config(client, session, req, failure, CONFIG).await
}

async fn request_with_config(
    client: &Client,
    session: Option<&Session>,
    req: RequestBuilder,
    failure: &'static str,
    config: &str,
) -> Result<Value> {
    let req = req
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ORIGIN, "https://pan.quark.cn")
        .header(header::ACCEPT, "application/json, text/plain, */*")
        .header(header::ACCEPT_LANGUAGE, "zh-CN,zh;q=0.9");
    let mut retried = false;
    loop {
        let mut attempt = req.try_clone().context(failure)?;
        let sent = session.map(Session::cookie).transpose()?;
        if let Some(value) = &sent {
            attempt = attempt.header(header::COOKIE, value.as_str());
        }
        let response = attempt
            .send()
            .await
            .context("连接夸克失败，请检查网络后重试。")?;
        let status = response.status().as_u16();
        check_temporary(status)?;
        let rejected = matches!(status, 401 | 412);
        let success = response.status().is_success();
        ensure!(success || response.status().is_client_error(), failure);
        if (success || rejected)
            && let (Some(session), Some(sent)) = (session, &sent)
        {
            session.merge(sent, response.headers())?;
        }
        let body: Value = if rejected {
            Value::Null
        } else {
            serde_json::from_slice(&response.bytes().await.context(failure)?).context(failure)?
        };
        if let Some(status) = number(&body["status"]).and_then(|value| u16::try_from(value).ok()) {
            check_temporary(status)?;
        }
        let code = ["status", "code"]
            .into_iter()
            .filter_map(|key| number(&body[key]))
            .find(|&v| matches!(v, 401 | 412))
            .unwrap_or(status as i64);
        if !matches!(code, 401 | 412) {
            // 分享接口把文件不存在和缺少提取码都放在 HTTP 404 的 JSON 响应里。
            if !success {
                let code = number(&body["code"])
                    .filter(|&n| n != 0)
                    .unwrap_or(status as i64);
                return Err(ApiError { code, failure }.into());
            }
            return Ok(body);
        }
        let (Some(session), Some(sent)) = (session, sent) else {
            bail!("请先登录夸克网盘。")
        };
        if retried {
            if code == 412 {
                bail!("夸克暂时未通过本次请求，请稍后重试。");
            }
            bail!("登录信息已失效，请到「登录」页重新扫码。");
        }
        session.renew(client, &sent, config).await?;
        retried = true;
    }
}

pub(crate) fn number(value: &Value) -> Option<i64> {
    value.as_i64().or_else(|| value.as_str()?.parse().ok())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recovery_tests::server;
    const OLD: &str = "__pus=long==; __puus=old; user=1";
    const FRESH: &str = "200 OK\r\nConnection: close\r\nSet-Cookie: __puus=fresh; Path=/\r\nSet-Cookie: __pus=new; Path=/\r\nContent-Length: 0\r\n\r\n";
    const OK: &str = "200 OK\r\nConnection: close\r\n\r\n{\"status\":200}";
    const DENIED: &str = "401 Unauthorized\r\nConnection: close\r\nSet-Cookie: __pus=; Max-Age=0\r\nContent-Length: 0\r\n\r\n";

    #[tokio::test]
    async fn renew_and_replay_http_and_business_errors_once() {
        for rejected in [
            DENIED,
            "200 OK\r\nConnection: close\r\n\r\n{\"status\":\"401\"}",
            "412 Precondition Failed\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("cookie");
            save_cookie(&path, OLD).unwrap();
            let session = Session::new(OLD.into(), Some(path.clone()));
            let (base, worker) = server(vec![rejected, FRESH, OK]);
            let http = client().unwrap();
            let result = request_with_config(
                &http,
                Some(&session),
                http.get(format!("{base}/share")),
                "读取失败",
                &format!("{base}/config"),
            )
            .await
            .unwrap();
            assert_eq!(result["status"], 200);
            let req = worker.join().unwrap();
            assert!(req[1].contains("get /config "));
            assert!(req[1].contains("__pus=long=="));
            assert!(!req[1].contains("__puus="));
            assert!(req[2].contains("get /share "));
            assert!(req[2].contains("__puus=fresh"));
            assert_eq!(
                load_cookie(&path).unwrap().unwrap(),
                "__pus=new; __puus=fresh; user=1"
            );
        }
    }

    #[tokio::test]
    async fn concurrent_renewals_share_one_response() {
        let session = Session::new(OLD.into(), None);
        let (url, worker) = server(vec![FRESH]);
        let http = client().unwrap();
        let (a, b) = tokio::join!(
            session.renew(&http, OLD, &url),
            session.renew(&http, OLD, &url)
        );
        a.unwrap();
        b.unwrap();
        worker.join().unwrap();
        assert!(session.cookie().unwrap().contains("__puus=fresh"));
    }

    #[tokio::test]
    async fn repeated_401_stops_without_erasing_credentials() {
        let session = Session::new(OLD.into(), None);
        let (url, worker) = server(vec![DENIED, DENIED, DENIED]);
        let http = client().unwrap();
        let err = request_with_config(&http, Some(&session), http.get(&url), "读取失败", &url)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("扫码"));
        assert_eq!(session.cookie().unwrap(), OLD);
        worker.join().unwrap();
    }

    #[test]
    fn late_responses_cannot_undo_rotation_or_logout() {
        let session = Session::new(OLD.into(), None);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::SET_COOKIE, "__puus=new".parse().unwrap());
        session.merge(OLD, &headers).unwrap();
        headers.insert(header::SET_COOKIE, "__puus=stale".parse().unwrap());
        session.merge(OLD, &headers).unwrap();
        assert!(session.cookie().unwrap().contains("__puus=new"));
        session.close_with(|| Ok(())).unwrap();
        assert!(session.merge(OLD, &headers).is_err());
        assert!(session.cookie().is_err());
    }
}
