//! Unified random-access byte reader for local files and remote HTTP Range URLs,
//! plus full ZIP / ZIP64 locator for finding `payload.bin` inside multi-GB Android OTA archives.

use crate::{PayloadError, Result};
use reqwest::header::{ACCEPT_RANGES, CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, HeaderName, HeaderValue, RANGE};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use url::Url;

pub const CRAU_MAGIC: &[u8; 4] = b"CrAU";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadContainerKind {
    RawPayloadBin,
    ZipArchive,
    RomZipEntries,
}

impl PayloadContainerKind {
    pub fn label(self, is_remote: bool) -> &'static str {
        match (self, is_remote) {
            (Self::ZipArchive, true) => "远程 OTA ZIP · Range 按需拉取",
            (Self::ZipArchive, false) => "本地 OTA ZIP",
            (Self::RomZipEntries, true) => "远程 ROM ZIP · Range 按需单提",
            (Self::RomZipEntries, false) => "本地 ROM ZIP",
            (Self::RawPayloadBin, true) => "远程 payload.bin · Range 按需拉取",
            (Self::RawPayloadBin, false) => "本地 payload.bin",
        }
    }
}

#[derive(Debug, Clone)]
pub enum PayloadOrigin {
    LocalFile(PathBuf),
    RemoteUrl {
        url: String,
        proxy_url: Option<String>,
        user_agent: String,
        headers: BTreeMap<String, String>,
    },
}

impl PayloadOrigin {
    pub fn parse(raw: &str, proxy_url: Option<String>, user_agent: String) -> Result<Self> {
        Self::parse_with_headers(raw, proxy_url, user_agent, BTreeMap::new())
    }

    pub fn parse_with_headers(
        raw: &str,
        proxy_url: Option<String>,
        user_agent: String,
        headers: BTreeMap<String, String>,
    ) -> Result<Self> {
        let trimmed = raw.trim().trim_matches('"');
        if trimmed.is_empty() {
            return Err(PayloadError::InvalidSource(
                "请输入 ROM / OTA 链接或本地文件路径".into(),
            ));
        }
        let low = trimmed.to_ascii_lowercase();
        if low.starts_with("http://") || low.starts_with("https://") {
            let _ = Url::parse(trimmed)
                .map_err(|e| PayloadError::InvalidSource(format!("无效的 HTTP 链接：{e}")))?;
            return Ok(Self::RemoteUrl {
                url: trimmed.to_string(),
                proxy_url,
                user_agent,
                headers,
            });
        }
        if low.starts_with("file://")
            && let Ok(u) = Url::parse(trimmed)
            && let Ok(path) = u.to_file_path()
        {
            return Ok(Self::LocalFile(path));
        }
        Ok(Self::LocalFile(PathBuf::from(trimmed)))
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::RemoteUrl { .. })
    }

    pub fn display_label(&self) -> String {
        match self {
            Self::LocalFile(p) => p.to_string_lossy().to_string(),
            Self::RemoteUrl { url, .. } => url.clone(),
        }
    }
}

#[derive(Debug, Clone)]
pub enum PayloadSource {
    Local {
        file: Arc<std::fs::File>,
        total_size: u64,
    },
    Remote {
        client: reqwest::Client,
        url: String,
        total_size: u64,
    },
}

impl PayloadSource {
    pub async fn open(origin: &PayloadOrigin) -> Result<Self> {
        match origin {
            PayloadOrigin::LocalFile(path) => {
                let p = path.clone();
                let (file, total_size) = tokio::task::spawn_blocking(move || -> Result<_> {
                    if !p.is_file() {
                        return Err(PayloadError::InvalidSource(format!(
                            "本地文件不存在：{}",
                            p.display()
                        )));
                    }
                    let f = std::fs::File::open(&p)?;
                    let len = f.metadata()?.len();
                    if len < 24 {
                        return Err(PayloadError::InvalidSource("文件体积过小，不是有效的 OTA 或 payload.bin".into()));
                    }
                    Ok((f, len))
                })
                .await
                .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))??;
                Ok(Self::Local {
                    file: Arc::new(file),
                    total_size,
                })
            }
            PayloadOrigin::RemoteUrl {
                url,
                proxy_url,
                user_agent,
                headers,
            } => {
                let mut builder = reqwest::Client::builder()
                    .connect_timeout(Duration::from_secs(15))
                    .timeout(Duration::from_secs(90))
                    .redirect(reqwest::redirect::Policy::limited(10))
                    .pool_max_idle_per_host(12)
                    .user_agent(if user_agent.trim().is_empty() {
                        format!("Siphon/{}", env!("CARGO_PKG_VERSION"))
                    } else {
                        user_agent.to_string()
                    });
                if !headers.is_empty() {
                    let mut hmap = HeaderMap::new();
                    for (k, v) in headers {
                        if k.eq_ignore_ascii_case("range") || k.eq_ignore_ascii_case("host") {
                            continue;
                        }
                        if let (Ok(name), Ok(val)) = (
                            HeaderName::from_bytes(k.as_bytes()),
                            HeaderValue::from_str(v),
                        ) {
                            hmap.insert(name, val);
                        }
                    }
                    if !hmap.is_empty() {
                        builder = builder.default_headers(hmap);
                    }
                }
                if let Some(proxy) = proxy_url
                    && !proxy.trim().is_empty()
                    && let Ok(p) = reqwest::Proxy::all(proxy.trim())
                {
                    builder = builder.proxy(p);
                }
                let client = builder
                    .build()
                    .map_err(|e| PayloadError::Http(format!("初始化 HTTP 客户端失败：{e}")))?;

                // Probe remote total size + Range support (try HEAD first, fallback to Range: bytes=0-0)
                let (final_url, total_size) = probe_remote_range_size(&client, url).await?;
                Ok(Self::Remote {
                    client,
                    url: final_url,
                    total_size,
                })
            }
        }
    }

    pub fn total_size(&self) -> u64 {
        match self {
            Self::Local { total_size, .. } | Self::Remote { total_size, .. } => *total_size,
        }
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }

    /// Read an exact byte range `[offset, offset + len)` from either local disk or remote HTTP Range server.
    pub async fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        if len == 0 {
            return Ok(Vec::new());
        }
        let total = self.total_size();
        if offset.saturating_add(len) > total {
            return Err(PayloadError::OutOfBounds {
                offset,
                len,
                total,
            });
        }

        match self {
            Self::Local { file, .. } => {
                let f = Arc::clone(file);
                tokio::task::spawn_blocking(move || read_file_exact_at(&f, offset, len as usize))
                    .await
                    .map_err(|e| PayloadError::Io(std::io::Error::other(e.to_string())))?
            }
            Self::Remote { client, url, .. } => {
                let end = offset + len - 1;
                let range_hdr = format!("bytes={offset}-{end}");
                let mut last_err = None;
                for attempt in 0..3u32 {
                    match client.get(url).header(RANGE, &range_hdr).send().await {
                        Ok(resp) => {
                            let status = resp.status();
                            if status == reqwest::StatusCode::PARTIAL_CONTENT {
                                match resp.bytes().await {
                                    Ok(bytes) => {
                                        if bytes.len() as u64 == len {
                                            return Ok(bytes.to_vec());
                                        }
                                        last_err = Some(format!(
                                            "Range 返回长度不符（期望 {len}，实际 {}）",
                                            bytes.len()
                                        ));
                                    }
                                    Err(e) => {
                                        last_err = Some(format!("读取 Range 响应失败：{e}"));
                                    }
                                }
                            } else if status == reqwest::StatusCode::OK
                                && offset == 0
                                && len <= 16 * 1024 * 1024
                            {
                                // Some small test/mock servers return 200 for the whole small file
                                if let Ok(bytes) = resp.bytes().await
                                    && bytes.len() as u64 >= len
                                {
                                    return Ok(bytes[..len as usize].to_vec());
                                }
                                last_err = Some("服务器不支持 HTTP Range 断点分段请求".into());
                            } else {
                                last_err = Some(format!("HTTP Range 请求失败：状态码 {status}"));
                            }
                        }
                        Err(e) => {
                            last_err = Some(format!("HTTP 请求失败：{e}"));
                        }
                    }
                    if attempt < 2 {
                        tokio::time::sleep(Duration::from_millis(350 * (attempt as u64 + 1))).await;
                    }
                }
                Err(PayloadError::Http(
                    last_err.unwrap_or_else(|| "HTTP Range 请求失败".into()),
                ))
            }
        }
    }
}

async fn probe_remote_range_size(client: &reqwest::Client, url: &str) -> Result<(String, u64)> {
    // Prefer `GET Range: bytes=0-0` directly because many CDNs (Google/Xiaomi/OnePlus/S3)
    // either block HEAD or omit Accept-Ranges on HEAD while cleanly serving 206 Partial Content!
    let resp = client
        .get(url)
        .header(RANGE, "bytes=0-0")
        .send()
        .await
        .map_err(|e| PayloadError::Http(format!("连接远程 OTA 链接失败：{e}")))?;

    let final_url = resp.url().to_string();
    let status = resp.status();

    if status == reqwest::StatusCode::PARTIAL_CONTENT {
        if let Some(cr) = resp
            .headers()
            .get(CONTENT_RANGE)
            .and_then(|v| v.to_str().ok())
            && let Some(total) = parse_content_range_total(cr)
            && total >= 24
        {
            return Ok((final_url, total));
        }
    }

    if status.is_success() {
        let accepts_bytes = resp
            .headers()
            .get(ACCEPT_RANGES)
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| v.to_ascii_lowercase().contains("bytes"));
        if !accepts_bytes {
            return Err(PayloadError::Http(
                "远程服务器不支持 HTTP Range 按需分片拉取（无法在不下载整包的前提下解析远程 OTA）"
                    .into(),
            ));
        }
        if let Some(len) = resp
            .headers()
            .get(CONTENT_LENGTH)
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            && len >= 24
        {
            return Ok((final_url, len));
        }
    }

    Err(PayloadError::Http(format!(
        "远程 OTA 链接探测失败（HTTP {}），请确认直链有效且支持 Range 分段请求",
        status.as_u16()
    )))
}

fn parse_content_range_total(header: &str) -> Option<u64> {
    let (_, total_part) = header.rsplit_once('/')?;
    let trimmed = total_part.trim();
    if trimmed == "*" {
        return None;
    }
    trimmed.parse::<u64>().ok()
}

#[cfg(windows)]
fn read_file_exact_at(file: &std::fs::File, mut offset: u64, len: usize) -> Result<Vec<u8>> {
    use std::os::windows::fs::FileExt;
    let mut buf = vec![0u8; len];
    let mut filled = 0usize;
    while filled < len {
        let n = file.seek_read(&mut buf[filled..], offset)?;
        if n == 0 {
            return Err(PayloadError::Io(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                "读取本地文件提前到达末尾",
            )));
        }
        filled += n;
        offset += n as u64;
    }
    Ok(buf)
}

#[cfg(not(windows))]
fn read_file_exact_at(file: &std::fs::File, offset: u64, len: usize) -> Result<Vec<u8>> {
    use std::io::{Read, Seek, SeekFrom};
    let mut cloned = file.try_clone()?;
    cloned.seek(SeekFrom::Start(offset))?;
    let mut buf = vec![0u8; len];
    cloned.read_exact(&mut buf)?;
    Ok(buf)
}

#[derive(Debug, Clone, Copy)]
pub struct LocatedPayload {
    pub container_kind: PayloadContainerKind,
    pub payload_offset: u64,
    pub payload_size: u64,
}

#[derive(Debug, Clone)]
pub struct ZipRomEntry {
    pub path: String,
    pub filename: String,
    pub compression_method: u16,
    pub crc32: u32,
    pub compressed_size: u64,
    pub uncompressed_size: u64,
    pub local_header_offset: u64,
}

#[derive(Debug, Clone)]
pub enum LocatedContainer {
    Payload(LocatedPayload),
    RomZipFiles(Vec<ZipRomEntry>),
}

/// Resolve the exact byte offset where an entry's stored/compressed payload begins
/// by reading its 30-byte ZIP Local File Header.
pub async fn resolve_zip_entry_data_offset(
    source: &PayloadSource,
    local_header_offset: u64,
) -> Result<u64> {
    let lfh = source.read_range(local_header_offset, 30).await?;
    if read_u32_le(&lfh, 0) != 0x0403_4B50 {
        return Err(PayloadError::InvalidZip("ZIP 本地文件头签名无效".into()));
    }
    let name_len = u64::from(read_u16_le(&lfh, 26));
    let extra_len = u64::from(read_u16_le(&lfh, 28));
    Ok(local_header_offset + 30 + name_len + extra_len)
}

/// Detect whether the source is:
/// 1. Raw `CrAU` `payload.bin`,
/// 2. Android A/B OTA ZIP / ZIP64 containing a `STORE` `payload.bin`, or
/// 3. General Fastboot / Recovery / Factory ROM ZIP containing direct `.img` / firmware files.
pub async fn inspect_container(source: &PayloadSource) -> Result<LocatedContainer> {
    let head = source.read_range(0, 4).await?;
    if head.as_slice() == CRAU_MAGIC {
        return Ok(LocatedContainer::Payload(LocatedPayload {
            container_kind: PayloadContainerKind::RawPayloadBin,
            payload_offset: 0,
            payload_size: source.total_size(),
        }));
    }

    // Check ZIP EOCD / ZIP64 EOCD at archive tail
    let total = source.total_size();
    let tail_len = total.min(65_557);
    let tail_start = total - tail_len;
    let tail = source.read_range(tail_start, tail_len).await?;

    let eocd_rel = find_eocd(&tail).ok_or_else(|| {
        PayloadError::NotPayload(
            "文件既不是 CrAU 格式的 payload.bin，也未找到有效的 ZIP 目录结构".into(),
        )
    })?;
    let eocd_abs = tail_start + eocd_rel as u64;
    let eocd = &tail[eocd_rel..];

    let mut cd_size = u64::from(read_u32_le(eocd, 12));
    let mut cd_offset = u64::from(read_u32_le(eocd, 16));
    let total_entries_16 = read_u16_le(eocd, 10);

    // Handle ZIP64 archives (> 4 GiB — standard for modern 5–12 GB Android ROM/OTA .zip packages!)
    if cd_size == 0xFFFF_FFFF || cd_offset == 0xFFFF_FFFF || total_entries_16 == 0xFFFF {
        if eocd_abs < 20 {
            return Err(PayloadError::InvalidZip("ZIP64 EOCD Locator 偏移越界".into()));
        }
        let loc_bytes = if eocd_rel >= 20 {
            tail[eocd_rel - 20..eocd_rel].to_vec()
        } else {
            source.read_range(eocd_abs - 20, 20).await?
        };
        if read_u32_le(&loc_bytes, 0) != 0x0706_4B50 {
            return Err(PayloadError::InvalidZip(
                "未找到 ZIP64 EOCD Locator 签名 (0x07064b50)".into(),
            ));
        }
        let z64_eocd_offset = read_u64_le(&loc_bytes, 8);
        let z64_eocd = source.read_range(z64_eocd_offset, 56).await?;
        if read_u32_le(&z64_eocd, 0) != 0x0606_4B50 {
            return Err(PayloadError::InvalidZip(
                "未找到 ZIP64 EOCD 签名 (0x06064b50)".into(),
            ));
        }
        cd_size = read_u64_le(&z64_eocd, 40);
        cd_offset = read_u64_le(&z64_eocd, 48);
    }

    if cd_size == 0 || cd_size > 64 * 1024 * 1024 {
        return Err(PayloadError::InvalidZip(format!(
            "ZIP 中央目录大小异常：{cd_size} 字节"
        )));
    }

    let cd = source.read_range(cd_offset, cd_size).await?;
    let all_entries = parse_all_cd_entries(&cd);
    if all_entries.is_empty() {
        return Err(PayloadError::NotPayload("ZIP 压缩包内没有可读取的文件条目".into()));
    }

    // Prefer Android A/B OTA `payload.bin` (STORE) when present
    if let Some(payload_entry) = all_entries.iter().find(|e| {
        let low = e.path.to_ascii_lowercase();
        low == "payload.bin" || low.ends_with("/payload.bin")
    }) && payload_entry.compression_method == 0
    {
        let payload_offset =
            resolve_zip_entry_data_offset(source, payload_entry.local_header_offset).await?;
        let magic = source.read_range(payload_offset, 4).await?;
        if magic.as_slice() == CRAU_MAGIC {
            return Ok(LocatedContainer::Payload(LocatedPayload {
                container_kind: PayloadContainerKind::ZipArchive,
                payload_offset,
                payload_size: payload_entry.uncompressed_size,
            }));
        }
    }

    Ok(LocatedContainer::RomZipFiles(all_entries))
}

fn find_eocd(tail: &[u8]) -> Option<usize> {
    if tail.len() < 22 {
        return None;
    }
    for i in (0..=tail.len() - 22).rev() {
        if read_u32_le(tail, i) == 0x0605_4B50 {
            let comment_len = read_u16_le(tail, i + 20) as usize;
            if i + 22 + comment_len == tail.len() {
                return Some(i);
            }
        }
    }
    None
}

fn parse_all_cd_entries(cd: &[u8]) -> Vec<ZipRomEntry> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    while pos + 46 <= cd.len() {
        if read_u32_le(cd, pos) != 0x0201_4B50 {
            break;
        }
        let method = read_u16_le(cd, pos + 10);
        let crc32 = read_u32_le(cd, pos + 16);
        let mut comp_size = u64::from(read_u32_le(cd, pos + 20));
        let mut uncomp_size = u64::from(read_u32_le(cd, pos + 24));
        let name_len = read_u16_le(cd, pos + 28) as usize;
        let extra_len = read_u16_le(cd, pos + 30) as usize;
        let comment_len = read_u16_le(cd, pos + 32) as usize;
        let mut local_offset = u64::from(read_u32_le(cd, pos + 42));

        let name_start = pos + 46;
        let extra_start = name_start + name_len;
        let next_pos = extra_start + extra_len + comment_len;
        if next_pos > cd.len() {
            break;
        }

        let raw_name = String::from_utf8_lossy(&cd[name_start..extra_start]);
        let norm_path = raw_name.replace('\\', "/").trim_start_matches('/').to_string();

        if !norm_path.is_empty() && !norm_path.ends_with('/') {
            if uncomp_size == 0xFFFF_FFFF
                || comp_size == 0xFFFF_FFFF
                || local_offset == 0xFFFF_FFFF
            {
                parse_zip64_extra(
                    &cd[extra_start..extra_start + extra_len],
                    &mut uncomp_size,
                    &mut comp_size,
                    &mut local_offset,
                );
            }
            let filename = norm_path
                .rsplit('/')
                .next()
                .unwrap_or(&norm_path)
                .to_string();
            entries.push(ZipRomEntry {
                path: norm_path,
                filename,
                compression_method: method,
                crc32,
                compressed_size: comp_size,
                uncompressed_size: uncomp_size,
                local_header_offset: local_offset,
            });
        }

        pos = next_pos;
    }
    entries
}

fn parse_zip64_extra(
    extra: &[u8],
    uncomp_size: &mut u64,
    comp_size: &mut u64,
    local_offset: &mut u64,
) {
    let mut pos = 0usize;
    while pos + 4 <= extra.len() {
        let header_id = read_u16_le(extra, pos);
        let data_size = read_u16_le(extra, pos + 2) as usize;
        let data_start = pos + 4;
        if data_start + data_size > extra.len() {
            break;
        }
        if header_id == 0x0001 {
            let mut cur = data_start;
            let end = data_start + data_size;
            if *uncomp_size == 0xFFFF_FFFF && cur + 8 <= end {
                *uncomp_size = read_u64_le(extra, cur);
                cur += 8;
            }
            if *comp_size == 0xFFFF_FFFF && cur + 8 <= end {
                *comp_size = read_u64_le(extra, cur);
                cur += 8;
            }
            if *local_offset == 0xFFFF_FFFF && cur + 8 <= end {
                *local_offset = read_u64_le(extra, cur);
            }
            return;
        }
        pos = data_start + data_size;
    }
}

fn read_u16_le(buf: &[u8], off: usize) -> u16 {
    u16::from_le_bytes([buf[off], buf[off + 1]])
}

fn read_u32_le(buf: &[u8], off: usize) -> u32 {
    u32::from_le_bytes([buf[off], buf[off + 1], buf[off + 2], buf[off + 3]])
}

fn read_u64_le(buf: &[u8], off: usize) -> u64 {
    u64::from_le_bytes([
        buf[off],
        buf[off + 1],
        buf[off + 2],
        buf[off + 3],
        buf[off + 4],
        buf[off + 5],
        buf[off + 6],
        buf[off + 7],
    ])
}
