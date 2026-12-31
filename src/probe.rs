//! CDN Range 能力探测。只有 206 + 合法 Content-Range 才启用并发分片。

use anyhow::{Context, Result, anyhow};
use reqwest::{Client, StatusCode, header};

/// 探测结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeResult {
    pub accepts_ranges: bool,
    pub total: u64,
    pub if_range: Option<String>,
}

/// 发起 bytes=0-0 请求并解析文件大小。
pub async fn probe(client: &Client, url: &str, cookie: Option<&str>) -> Result<ProbeResult> {
    let mut request = client
        .get(url)
        .header(header::RANGE, "bytes=0-0")
        .header(header::REFERER, "https://pan.quark.cn/")
        .header(header::ORIGIN, "https://pan.quark.cn");
    if let Some(cookie) = cookie {
        request = request.header(header::COOKIE, cookie);
    }
    let response = request.send().await.context("探测直链失败")?;
    match response.status() {
        StatusCode::PARTIAL_CONTENT => {
            let value = response
                .headers()
                .get(header::CONTENT_RANGE)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| anyhow!("206 响应缺少 Content-Range"))?;
            let total = parse_content_range(value)?;
            Ok(ProbeResult {
                accepts_ranges: true,
                total,
                if_range: validator(&response),
            })
        }
        StatusCode::OK => {
            let total = response
                .content_length()
                .ok_or_else(|| anyhow!("200 响应没有 Content-Length"))?;
            Ok(ProbeResult {
                accepts_ranges: false,
                total,
                if_range: None,
            })
        }
        status
            if matches!(
                status.as_u16(),
                401 | 403 | 404 | 408 | 410 | 412 | 429 | 500..=599
            ) =>
        {
            Err(crate::downloader::Recoverable(format!(
                "探测下载地址返回 HTTP {}",
                status.as_u16()
            ))
            .into())
        }
        status => Err(anyhow!("探测响应状态码为 {status}, 期望 206 或 200")),
    }
}

/// 选择强 ETag 作为 If-Range，弱 ETag 不具备足够的字节级一致性保证。
fn validator(response: &reqwest::Response) -> Option<String> {
    if let Some(value) = response
        .headers()
        .get(header::ETAG)
        .and_then(|value| value.to_str().ok())
    {
        if !value.trim_start().starts_with("W/") {
            return Some(value.to_owned());
        }
    }
    response
        .headers()
        .get(header::LAST_MODIFIED)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
}

/// 解析形如 bytes 0-0/123 的 Content-Range。
pub fn parse_content_range(value: &str) -> Result<u64> {
    let (range, total) = value
        .strip_prefix("bytes ")
        .and_then(|v| v.split_once('/'))
        .ok_or_else(|| anyhow!("Content-Range 格式错误: {value}"))?;
    if range != "0-0" {
        return Err(anyhow!("探测范围不是 0-0: {value}"));
    }
    total.parse::<u64>().context("Content-Range 总长度不是整数")
}

/// 解析 worker 返回的 Content-Range 起点和终点。
pub fn parse_worker_range(value: &str) -> Result<(u64, u64)> {
    let range = value
        .strip_prefix("bytes ")
        .and_then(|v| v.split('/').next())
        .ok_or_else(|| anyhow!("Content-Range 格式错误: {value}"))?;
    let (start, end) = range
        .split_once('-')
        .ok_or_else(|| anyhow!("Content-Range 区间错误: {value}"))?;
    Ok((start.parse()?, end.parse()?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ranges() {
        assert_eq!(parse_content_range("bytes 0-0/123").unwrap(), 123);
        assert_eq!(parse_worker_range("bytes 10-20/100").unwrap(), (10, 20));
        assert!(parse_content_range("bytes 1-1/123").is_err());
    }
}
