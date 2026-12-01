//! Built-in plugin: "Đọc mail Outlook OAuth2"
//!
//! Reads Outlook / Hotmail mailboxes using an OAuth2 `refresh_token` + `client_id`
//! (supports the common `email|password|refresh_token|client_id` format, including
//! Thunderbird's public client `9e5f94bc-e8a4-4e73-b8be-63364c29d753`).
//!
//! Protocol auto-selection:
//! - Exchanges `refresh_token` against Microsoft's OAuth2 token endpoint
//!   (`consumers` → `common` fallback).
//! - If the granted scope includes Microsoft Graph `Mail.Read`, fetches via
//!   `https://graph.microsoft.com/v1.0/me/...`.
//! - Otherwise connects over TLS to `outlook.office365.com:993` and authenticates
//!   with `AUTHENTICATE XOAUTH2`, fetching messages with `BODY.PEEK[]` (so unread
//!   mail stays unread), decoding RFC 2047 headers + MIME multipart/base64/QP,
//!   and extracting OTP / verification codes automatically.

use anyhow::{anyhow, Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;

const IMAP_HOST: &str = "outlook.office365.com";
const IMAP_PORT: u16 = 993;

#[derive(Debug, Clone, Deserialize)]
pub struct OutlookFetchRequest {
    pub email: String,
    #[serde(default)]
    pub password: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    /// Optional proxy: `IP:Port`, `IP:Port:User:Pass`, `http://...`, `socks5://...`
    #[serde(default)]
    pub proxy: String,
    /// "inbox" | "junk" | "all"
    #[serde(default = "default_folder")]
    pub folder: String,
    #[serde(default = "default_limit")]
    pub limit: usize,
    #[serde(default)]
    pub subject_filter: String,
    #[serde(default)]
    pub sender_filter: String,
}

#[derive(Debug, Clone)]
struct ParsedProxy {
    scheme: ProxyScheme,
    host: String,
    port: u16,
    username: String,
    password: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ProxyScheme {
    Http,
    Socks5,
}

impl ParsedProxy {
    fn parse(raw: &str) -> Result<Option<Self>> {
        let s = raw.trim();
        if s.is_empty() {
            return Ok(None);
        }
        // URL format: http://[user:pass@]host:port or socks5://[user:pass@]host:port
        if let Some(idx) = s.find("://") {
            let sch = s[..idx].to_ascii_lowercase();
            let scheme = match sch.as_str() {
                "http" | "https" => ProxyScheme::Http,
                "socks5" | "socks5h" | "socks" => ProxyScheme::Socks5,
                _ => return Err(anyhow!("Loại proxy không hỗ trợ: {sch}")),
            };
            let parsed = url::Url::parse(s).context("Địa chỉ proxy không hợp lệ")?;
            let host = parsed
                .host_str()
                .ok_or_else(|| anyhow!("Proxy thiếu host"))?
                .trim_matches(|c| c == '[' || c == ']')
                .to_string();
            let port = parsed.port().ok_or_else(|| anyhow!("Proxy thiếu port"))?;
            let username = url::form_urlencoded::parse(parsed.username().as_bytes())
                .next()
                .map(|(k, _)| k.into_owned())
                .unwrap_or_else(|| parsed.username().to_string());
            let password = parsed.password().unwrap_or("").to_string();
            return Ok(Some(Self {
                scheme,
                host,
                port,
                username,
                password,
            }));
        }

        // `user:pass@host:port` shorthand
        if let Some((auth, hp)) = s.rsplit_once('@') {
            let (host, port) = split_host_port(hp)?;
            let (username, password) = auth.split_once(':').unwrap_or((auth, ""));
            return Ok(Some(Self {
                scheme: ProxyScheme::Http,
                host,
                port,
                username: username.to_string(),
                password: password.to_string(),
            }));
        }

        // `host:port` or `host:port:user:pass` (supports IPv6 in `[...]` too)
        if let Some(rest) = s.strip_prefix('[') {
            if let Some((host, after)) = rest.split_once(']') {
                let tail = after.strip_prefix(':').unwrap_or(after);
                let parts: Vec<&str> = tail.splitn(3, ':').collect();
                let port: u16 = parts
                    .first()
                    .and_then(|p| p.parse().ok())
                    .ok_or_else(|| anyhow!("Port proxy không hợp lệ"))?;
                let username = parts.get(1).copied().unwrap_or("").to_string();
                let password = parts.get(2).copied().unwrap_or("").to_string();
                return Ok(Some(Self {
                    scheme: ProxyScheme::Http,
                    host: host.to_string(),
                    port,
                    username,
                    password,
                }));
            }
        }

        let parts: Vec<&str> = s.splitn(4, ':').collect();
        if parts.len() < 2 {
            return Err(anyhow!(
                "Định dạng proxy không hợp lệ (dùng IP:Port hoặc IP:Port:User:Pass)"
            ));
        }
        let host = parts[0].trim().to_string();
        let port: u16 = parts[1]
            .trim()
            .parse()
            .map_err(|_| anyhow!("Port proxy không hợp lệ: {}", parts[1]))?;
        let username = parts.get(2).copied().unwrap_or("").to_string();
        let password = parts.get(3).copied().unwrap_or("").to_string();
        Ok(Some(Self {
            scheme: ProxyScheme::Http,
            host,
            port,
            username,
            password,
        }))
    }

    fn to_reqwest_proxy(&self) -> Result<reqwest::Proxy> {
        let host_fmt = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let scheme = match self.scheme {
            ProxyScheme::Http => "http",
            ProxyScheme::Socks5 => "socks5h",
        };
        let mut p = reqwest::Proxy::all(format!("{scheme}://{host_fmt}:{}", self.port))
            .context("Cấu hình proxy HTTP thất bại")?;
        if !self.username.is_empty() || !self.password.is_empty() {
            p = p.basic_auth(&self.username, &self.password);
        }
        Ok(p)
    }

    fn connect_addr(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }
}

fn split_host_port(hp: &str) -> Result<(String, u16)> {
    let trimmed = hp.trim();
    if let Some(rest) = trimmed.strip_prefix('[') {
        if let Some((h, tail)) = rest.split_once("]:") {
            let p: u16 = tail.parse().map_err(|_| anyhow!("Port proxy không hợp lệ"))?;
            return Ok((h.to_string(), p));
        }
    }
    let (h, p_str) = trimmed
        .rsplit_once(':')
        .ok_or_else(|| anyhow!("Proxy thiếu port"))?;
    let p: u16 = p_str.parse().map_err(|_| anyhow!("Port proxy không hợp lệ"))?;
    Ok((h.to_string(), p))
}

fn default_folder() -> String {
    "inbox".into()
}

fn default_limit() -> usize {
    20
}

#[derive(Debug, Clone, Serialize)]
pub struct OutlookMessage {
    pub id: String,
    pub folder: String,
    pub subject: String,
    pub from_name: String,
    pub from_email: String,
    pub date: String,
    pub is_read: bool,
    pub snippet: String,
    pub body_text: String,
    pub body_html: String,
    pub otp_codes: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct OutlookFetchResult {
    pub email: String,
    /// "imap" | "graph"
    pub protocol: String,
    pub total_in_folder: usize,
    pub messages: Vec<OutlookMessage>,
    pub refreshed_token: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenOk {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    scope: String,
}

#[derive(Debug, Deserialize)]
struct TokenErr {
    #[serde(default)]
    error: String,
    #[serde(default)]
    error_description: String,
}

struct AccessGrant {
    access_token: String,
    refresh_token: Option<String>,
    scope: String,
}

/// Main entrypoint invoked from the Tauri command.
pub async fn fetch_messages(req: OutlookFetchRequest) -> Result<OutlookFetchResult> {
    let email = req.email.trim().to_string();
    let password = req.password.trim().to_string();
    let refresh_token = req.refresh_token.trim().to_string();
    let client_id = req.client_id.trim().to_string();
    let client_secret = req.client_secret.trim().to_string();
    let proxy = ParsedProxy::parse(&req.proxy)?;

    if email.is_empty() {
        return Err(anyhow!("Thiếu địa chỉ email"));
    }

    let limit = req.limit.clamp(1, 50);
    let folder = match req.folder.trim().to_lowercase().as_str() {
        "junk" | "spam" => "junk".to_string(),
        "all" => "all".to_string(),
        _ => "inbox".to_string(),
    };
    let subject_filter = req.subject_filter.trim().to_lowercase();
    let sender_filter = req.sender_filter.trim().to_lowercase();

    // Direct `email|password` mode (IMAP LOGIN / App Password) when refresh_token is omitted.
    if refresh_token.is_empty() {
        if password.is_empty() {
            return Err(anyhow!(
                "Thiếu refresh_token hoặc mật khẩu (dùng email|refreshToken|clientId, email|password|refreshToken|clientId hoặc email|password)"
            ));
        }
        let (total, msgs) = fetch_via_imap_login(
            &email,
            &password,
            proxy.as_ref(),
            &folder,
            limit,
            &subject_filter,
            &sender_filter,
        )
        .await?;
        return Ok(OutlookFetchResult {
            email,
            protocol: "imap-login".to_string(),
            total_in_folder: total,
            messages: msgs,
            refreshed_token: None,
        });
    }

    if client_id.is_empty() {
        return Err(anyhow!("Thiếu client_id"));
    }

    let mut client_builder = reqwest::Client::builder().timeout(Duration::from_secs(20));
    if let Some(ref p) = proxy {
        client_builder = client_builder.proxy(p.to_reqwest_proxy()?);
    }
    let client = client_builder
        .build()
        .context("Khởi tạo HTTP client thất bại")?;

    // 1. Exchange refresh_token with smart endpoint + scope fallback.
    let grant = acquire_token(&client, &email, &refresh_token, &client_id, &client_secret).await?;
    let scope_lc = grant.scope.to_lowercase();
    let prefer_graph = scope_lc.contains("mail.read") || scope_lc.contains("graph.microsoft.com");
    let has_imap_scope =
        scope_lc.contains("imap.accessasuser.all") || scope_lc.contains("outlook.office.com");

    // 2. Fetch using the granted protocol, with graceful cross-protocol fallback.
    let (protocol, total_in_folder, raw_messages, final_refresh) = if prefer_graph && !has_imap_scope
    {
        match fetch_via_graph(
            &client,
            &grant.access_token,
            &folder,
            limit,
            &subject_filter,
            &sender_filter,
        )
        .await
        {
            Ok((total, msgs)) => ("graph".to_string(), total, msgs, grant.refresh_token),
            Err(graph_err) => {
                // Retry with explicit IMAP scope before failing.
                if let Ok(imap_grant) = request_token_with_scope(
                    &client,
                    &email,
                    &refresh_token,
                    &client_id,
                    &client_secret,
                    Some("https://outlook.office.com/IMAP.AccessAsUser.All offline_access"),
                )
                .await
                {
                    let (total, msgs) = fetch_via_imap(
                        &email,
                        &imap_grant.access_token,
                        proxy.as_ref(),
                        &folder,
                        limit,
                        &subject_filter,
                        &sender_filter,
                    )
                    .await
                    .map_err(|imap_err| {
                        anyhow!("Graph lỗi ({graph_err}); IMAP lỗi ({imap_err})")
                    })?;
                    (
                        "imap".to_string(),
                        total,
                        msgs,
                        imap_grant.refresh_token.or(grant.refresh_token),
                    )
                } else {
                    return Err(graph_err);
                }
            }
        }
    } else {
        match fetch_via_imap(
            &email,
            &grant.access_token,
            proxy.as_ref(),
            &folder,
            limit,
            &subject_filter,
            &sender_filter,
        )
        .await
        {
            Ok((total, msgs)) => ("imap".to_string(), total, msgs, grant.refresh_token),
            Err(imap_err) => {
                // If initial token wasn't explicitly IMAP-scoped, retry with explicit IMAP scope first.
                let mut last_err = imap_err;
                if !has_imap_scope {
                    if let Ok(imap_grant) = request_token_with_scope(
                        &client,
                        &email,
                        &refresh_token,
                        &client_id,
                        &client_secret,
                        Some("https://outlook.office.com/IMAP.AccessAsUser.All offline_access"),
                    )
                    .await
                    {
                        match fetch_via_imap(
                            &email,
                            &imap_grant.access_token,
                            proxy.as_ref(),
                            &folder,
                            limit,
                            &subject_filter,
                            &sender_filter,
                        )
                        .await
                        {
                            Ok((total, msgs)) => {
                                return Ok(OutlookFetchResult {
                                    email,
                                    protocol: "imap".to_string(),
                                    total_in_folder: total,
                                    messages: msgs,
                                    refreshed_token: imap_grant
                                        .refresh_token
                                        .or(grant.refresh_token),
                                });
                            }
                            Err(e) => last_err = e,
                        }
                    }
                }
                // Try Graph as fallback (for tokens minted with Graph Mail.Read).
                if let Ok(graph_grant) = request_token_with_scope(
                    &client,
                    &email,
                    &refresh_token,
                    &client_id,
                    &client_secret,
                    Some("https://graph.microsoft.com/Mail.Read offline_access"),
                )
                .await
                {
                    if let Ok((total, msgs)) = fetch_via_graph(
                        &client,
                        &graph_grant.access_token,
                        &folder,
                        limit,
                        &subject_filter,
                        &sender_filter,
                    )
                    .await
                    {
                        return Ok(OutlookFetchResult {
                            email,
                            protocol: "graph".to_string(),
                            total_in_folder: total,
                            messages: msgs,
                            refreshed_token: graph_grant.refresh_token.or(grant.refresh_token),
                        });
                    }
                }
                return Err(last_err);
            }
        }
    };

    Ok(OutlookFetchResult {
        email,
        protocol,
        total_in_folder,
        messages: raw_messages,
        refreshed_token: final_refresh,
    })
}

async fn acquire_token(
    client: &reqwest::Client,
    email: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: &str,
) -> Result<AccessGrant> {
    // Attempt 1: omit scope so Microsoft returns the originally granted scopes
    // (works for both Thunderbird IMAP tokens and Graph Mail.Read tokens).
    if let Ok(g) =
        request_token_with_scope(client, email, refresh_token, client_id, client_secret, None)
            .await
    {
        return Ok(g);
    }
    // Attempt 2: explicit IMAP scope.
    match request_token_with_scope(
        client,
        email,
        refresh_token,
        client_id,
        client_secret,
        Some("https://outlook.office.com/IMAP.AccessAsUser.All offline_access"),
    )
    .await
    {
        Ok(g) => Ok(g),
        Err(imap_err) => {
            // Attempt 3: explicit Graph Mail.Read scope.
            match request_token_with_scope(
                client,
                email,
                refresh_token,
                client_id,
                client_secret,
                Some("https://graph.microsoft.com/Mail.Read offline_access"),
            )
            .await
            {
                Ok(g) => Ok(g),
                Err(_) => Err(imap_err),
            }
        }
    }
}

async fn request_token_with_scope(
    client: &reqwest::Client,
    email: &str,
    refresh_token: &str,
    client_id: &str,
    client_secret: &str,
    scope: Option<&str>,
) -> Result<AccessGrant> {
    let lc = email.to_lowercase();
    let is_consumer = lc.ends_with("@hotmail.com")
        || lc.ends_with("@outlook.com")
        || lc.ends_with("@live.com")
        || lc.ends_with("@msn.com")
        || lc.contains("@hotmail.")
        || lc.contains("@outlook.")
        || lc.contains("@live.")
        || refresh_token.starts_with("M.");

    let endpoints: [&str; 3] = if is_consumer {
        [
            "https://login.microsoftonline.com/consumers/oauth2/v2.0/token",
            "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            "https://login.live.com/oauth20_token.srf",
        ]
    } else {
        [
            "https://login.microsoftonline.com/common/oauth2/v2.0/token",
            "https://login.microsoftonline.com/consumers/oauth2/v2.0/token",
            "https://login.live.com/oauth20_token.srf",
        ]
    };

    let mut last_err = String::new();
    for url in endpoints {
        let mut form: Vec<(&str, &str)> = vec![
            ("client_id", client_id),
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];
        if !client_secret.is_empty() {
            form.push(("client_secret", client_secret));
        }
        if let Some(sc) = scope {
            // login.live.com doesn't accept v2 resource URIs as scope cleanly when omitted.
            if !url.contains("login.live.com") {
                form.push(("scope", sc));
            }
        }

        let resp = match client.post(url).form(&form).send().await {
            Ok(r) => r,
            Err(e) => {
                last_err = format!("Không kết nối được Microsoft OAuth2: {e}");
                continue;
            }
        };
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();
        if status.is_success() {
            let ok: TokenOk = serde_json::from_str(&text)
                .with_context(|| format!("Phản hồi token không hợp lệ: {text}"))?;
            return Ok(AccessGrant {
                access_token: ok.access_token,
                refresh_token: ok.refresh_token,
                scope: ok.scope,
            });
        }
        if let Ok(err) = serde_json::from_str::<TokenErr>(&text) {
            let desc = err
                .error_description
                .lines()
                .next()
                .unwrap_or(&err.error_description)
                .trim();
            last_err = format!("OAuth2 {} ({}): {}", status.as_u16(), err.error, desc);
        } else {
            last_err = format!("OAuth2 HTTP {}: {}", status.as_u16(), text.trim());
        }
    }

    Err(anyhow!("Lấy access_token thất bại — {last_err}"))
}

// ---------------------------------------------------------------------------
// Microsoft Graph API reader
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct GraphListResponse {
    #[serde(default)]
    value: Vec<GraphMsg>,
}

#[derive(Debug, Deserialize)]
struct GraphMsg {
    #[serde(default)]
    id: String,
    #[serde(default)]
    subject: Option<String>,
    #[serde(default)]
    from: Option<GraphRecipient>,
    #[serde(rename = "receivedDateTime", default)]
    received_date_time: Option<String>,
    #[serde(rename = "isRead", default)]
    is_read: bool,
    #[serde(rename = "bodyPreview", default)]
    body_preview: Option<String>,
    #[serde(default)]
    body: Option<GraphBody>,
}

#[derive(Debug, Deserialize)]
struct GraphRecipient {
    #[serde(rename = "emailAddress", default)]
    email_address: Option<GraphEmailAddr>,
}

#[derive(Debug, Deserialize)]
struct GraphEmailAddr {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    address: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GraphBody {
    #[serde(rename = "contentType", default)]
    content_type: String,
    #[serde(default)]
    content: String,
}

async fn fetch_via_graph(
    client: &reqwest::Client,
    access_token: &str,
    folder: &str,
    limit: usize,
    subject_filter: &str,
    sender_filter: &str,
) -> Result<(usize, Vec<OutlookMessage>)> {
    let has_filter = !subject_filter.is_empty() || !sender_filter.is_empty();
    let top = if has_filter {
        (limit * 3).clamp(30, 80)
    } else {
        limit
    };
    let path = match folder {
        "junk" => "https://graph.microsoft.com/v1.0/me/mailFolders/junkemail/messages",
        "all" => "https://graph.microsoft.com/v1.0/me/messages",
        _ => "https://graph.microsoft.com/v1.0/me/mailFolders/inbox/messages",
    };

    let url = format!(
        "{path}?$top={top}&$orderby=receivedDateTime%20desc&$select=id,subject,from,receivedDateTime,isRead,bodyPreview,body"
    );

    let resp = client
        .get(&url)
        .bearer_auth(access_token)
        .send()
        .await
        .context("Gọi Microsoft Graph thất bại")?;

    let status = resp.status();
    let body_raw = resp.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(anyhow!(
            "Microsoft Graph HTTP {}: {}",
            status.as_u16(),
            body_raw.chars().take(240).collect::<String>()
        ));
    }

    let list: GraphListResponse =
        serde_json::from_str(&body_raw).context("Không parse được dữ liệu Graph")?;
    let total = list.value.len();
    let mut out = Vec::new();
    for m in list.value {
        let subject = m.subject.unwrap_or_default();
        let (from_name, from_email) = m
            .from
            .and_then(|f| f.email_address)
            .map(|e| (e.name.unwrap_or_default(), e.address.unwrap_or_default()))
            .unwrap_or_default();

        if !matches_filters(&subject, &from_name, &from_email, subject_filter, sender_filter) {
            continue;
        }

        let (body_html, body_text) = match m.body {
            Some(b) if b.content_type.eq_ignore_ascii_case("html") => {
                let txt = html_to_text(&b.content);
                (b.content, txt)
            }
            Some(b) => (String::new(), b.content),
            None => (String::new(), String::new()),
        };

        let snippet = m
            .body_preview
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| make_snippet(&body_text));
        let otp_codes = extract_otp_codes(&subject, &body_text);

        out.push(OutlookMessage {
            id: m.id,
            folder: folder.to_string(),
            subject,
            from_name,
            from_email,
            date: m.received_date_time.unwrap_or_default(),
            is_read: m.is_read,
            snippet,
            body_text,
            body_html,
            otp_codes,
        });
        if out.len() >= limit {
            break;
        }
    }

    Ok((total, out))
}

// ---------------------------------------------------------------------------
// IMAP over TLS + XOAUTH2 reader (`outlook.office365.com:993`)
// ---------------------------------------------------------------------------

struct ImapItem {
    /// Concatenation of all non-literal lines of this IMAP response.
    text: String,
    /// Exact bytes for every `{N}\r\n<N bytes>` literal carried by this response.
    literals: Vec<Vec<u8>>,
}

struct ImapClient {
    reader: BufReader<TlsStream<TcpStream>>,
    tag_seq: u32,
}

async fn connect_tcp_maybe_proxy(proxy: Option<&ParsedProxy>) -> Result<TcpStream> {
    let Some(p) = proxy else {
        return tokio::time::timeout(
            Duration::from_secs(15),
            TcpStream::connect((IMAP_HOST, IMAP_PORT)),
        )
        .await
        .context("Timeout kết nối outlook.office365.com:993")?
        .context("Không thể kết nối TCP tới outlook.office365.com:993");
    };

    let mut stream = tokio::time::timeout(
        Duration::from_secs(15),
        TcpStream::connect(p.connect_addr()),
    )
    .await
    .context("Timeout kết nối tới proxy")?
    .with_context(|| format!("Không kết nối được proxy {}", p.connect_addr()))?;

    match p.scheme {
        ProxyScheme::Http => {
            let mut req = format!(
                "CONNECT {IMAP_HOST}:{IMAP_PORT} HTTP/1.1\r\nHost: {IMAP_HOST}:{IMAP_PORT}\r\n"
            );
            if !p.username.is_empty() || !p.password.is_empty() {
                let cred = base64::engine::general_purpose::STANDARD
                    .encode(format!("{}:{}", p.username, p.password));
                req.push_str(&format!("Proxy-Authorization: Basic {cred}\r\n"));
            }
            req.push_str("\r\n");
            tokio::time::timeout(Duration::from_secs(12), stream.write_all(req.as_bytes()))
                .await
                .context("Timeout gửi HTTP CONNECT tới proxy")?
                .context("Lỗi ghi HTTP CONNECT tới proxy")?;

            let mut head = Vec::with_capacity(512);
            let mut byte = [0u8; 1];
            loop {
                let n = tokio::time::timeout(Duration::from_secs(12), stream.read(&mut byte))
                    .await
                    .context("Timeout đọc phản hồi proxy HTTP")?
                    .context("Lỗi đọc phản hồi proxy HTTP")?;
                if n == 0 {
                    return Err(anyhow!("Proxy HTTP đóng kết nối trước khi CONNECT hoàn tất"));
                }
                head.push(byte[0]);
                if head.ends_with(b"\r\n\r\n") || head.len() > 8192 {
                    break;
                }
            }
            let status_line = String::from_utf8_lossy(&head)
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if !status_line.contains(" 200") {
                return Err(anyhow!("Proxy HTTP từ chối tunnel IMAP: {status_line}"));
            }
        }
        ProxyScheme::Socks5 => {
            let has_auth = !p.username.is_empty() || !p.password.is_empty();
            let greeting: Vec<u8> = if has_auth {
                vec![0x05, 0x02, 0x00, 0x02]
            } else {
                vec![0x05, 0x01, 0x00]
            };
            tokio::time::timeout(Duration::from_secs(12), stream.write_all(&greeting))
                .await
                .context("Timeout SOCKS5 handshake")?
                .context("Lỗi ghi SOCKS5 greeting")?;
            let mut rep = [0u8; 2];
            tokio::time::timeout(Duration::from_secs(12), stream.read_exact(&mut rep))
                .await
                .context("Timeout SOCKS5 method reply")?
                .context("Lỗi đọc SOCKS5 method reply")?;
            if rep[0] != 0x05 {
                return Err(anyhow!("Phản hồi SOCKS5 không hợp lệ"));
            }
            if rep[1] == 0x02 {
                let ub = p.username.as_bytes();
                let pb = p.password.as_bytes();
                if ub.len() > 255 || pb.len() > 255 {
                    return Err(anyhow!("Tài khoản proxy SOCKS5 quá dài"));
                }
                let mut auth = Vec::with_capacity(3 + ub.len() + pb.len());
                auth.push(0x01);
                auth.push(ub.len() as u8);
                auth.extend_from_slice(ub);
                auth.push(pb.len() as u8);
                auth.extend_from_slice(pb);
                tokio::time::timeout(Duration::from_secs(12), stream.write_all(&auth))
                    .await
                    .context("Timeout SOCKS5 auth")?
                    .context("Lỗi ghi SOCKS5 auth")?;
                let mut arep = [0u8; 2];
                tokio::time::timeout(Duration::from_secs(12), stream.read_exact(&mut arep))
                    .await
                    .context("Timeout SOCKS5 auth reply")?
                    .context("Lỗi đọc SOCKS5 auth reply")?;
                if arep[1] != 0x00 {
                    return Err(anyhow!("Proxy SOCKS5 từ chối username/password"));
                }
            } else if rep[1] != 0x00 {
                return Err(anyhow!("Proxy SOCKS5 không hỗ trợ phương thức xác thực"));
            }

            let host_b = IMAP_HOST.as_bytes();
            let mut req = Vec::with_capacity(7 + host_b.len());
            req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_b.len() as u8]);
            req.extend_from_slice(host_b);
            req.extend_from_slice(&IMAP_PORT.to_be_bytes());
            tokio::time::timeout(Duration::from_secs(12), stream.write_all(&req))
                .await
                .context("Timeout SOCKS5 CONNECT")?
                .context("Lỗi gửi SOCKS5 CONNECT")?;

            let mut hdr = [0u8; 4];
            tokio::time::timeout(Duration::from_secs(12), stream.read_exact(&mut hdr))
                .await
                .context("Timeout SOCKS5 CONNECT reply")?
                .context("Lỗi đọc SOCKS5 CONNECT reply")?;
            if hdr[1] != 0x00 {
                return Err(anyhow!("Proxy SOCKS5 kết nối IMAP thất bại (mã {})", hdr[1]));
            }
            let skip = match hdr[3] {
                0x01 => 4 + 2,
                0x04 => 16 + 2,
                0x03 => {
                    let mut len = [0u8; 1];
                    stream.read_exact(&mut len).await?;
                    len[0] as usize + 2
                }
                _ => 0,
            };
            if skip > 0 {
                let mut drain = vec![0u8; skip];
                stream.read_exact(&mut drain).await?;
            }
        }
    }

    Ok(stream)
}

impl ImapClient {
    async fn connect(proxy: Option<&ParsedProxy>) -> Result<Self> {
        let mut roots = rustls::RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = rustls::ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .context("Cấu hình TLS thất bại")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));

        let tcp = connect_tcp_maybe_proxy(proxy).await?;

        let server_name = rustls::pki_types::ServerName::try_from(IMAP_HOST.to_string())
            .map_err(|_| anyhow!("Hostname IMAP không hợp lệ"))?;
        let tls = tokio::time::timeout(Duration::from_secs(15), connector.connect(server_name, tcp))
            .await
            .context("Timeout TLS handshake IMAP")?
            .context("TLS handshake với Outlook IMAP thất bại")?;

        let mut client = Self {
            reader: BufReader::with_capacity(64 * 1024, tls),
            tag_seq: 0,
        };
        // Consume server greeting (`* OK ...`).
        let greeting = client.read_item().await?;
        if !greeting.text.starts_with("* OK") {
            return Err(anyhow!("IMAP greeting bất thường: {}", greeting.text.trim()));
        }
        Ok(client)
    }

    fn next_tag(&mut self) -> String {
        self.tag_seq += 1;
        format!("A{:04}", self.tag_seq)
    }

    async fn read_line_raw(&mut self) -> Result<String> {
        let mut buf = Vec::with_capacity(256);
        let n = tokio::time::timeout(Duration::from_secs(25), self.reader.read_until(b'\n', &mut buf))
            .await
            .context("Timeout đọc phản hồi từ Outlook IMAP")?
            .context("Lỗi đọc stream IMAP")?;
        if n == 0 {
            return Err(anyhow!("Kết nối IMAP bị đóng đột ngột"));
        }
        Ok(String::from_utf8_lossy(&buf).into_owned())
    }

    /// Reads one complete IMAP response, consuming any `{N}\r\n<N bytes>` literals.
    async fn read_item(&mut self) -> Result<ImapItem> {
        let mut text = String::new();
        let mut literals = Vec::new();
        loop {
            let line = self.read_line_raw().await?;
            let trimmed = line.trim_end_matches(&['\r', '\n'][..]);
            text.push_str(trimmed);
            if let Some(lit_len) = parse_trailing_literal_len(trimmed) {
                if lit_len > 32 * 1024 * 1024 {
                    return Err(anyhow!("IMAP literal quá lớn ({lit_len} bytes)"));
                }
                let mut data = vec![0u8; lit_len];
                tokio::time::timeout(Duration::from_secs(30), self.reader.read_exact(&mut data))
                    .await
                    .context("Timeout đọc nội dung mail từ IMAP")?
                    .context("Lỗi đọc literal IMAP")?;
                literals.push(data);
                text.push(' ');
            } else {
                break;
            }
        }
        Ok(ImapItem { text, literals })
    }

    async fn command(&mut self, cmd: &str) -> Result<(bool, String, Vec<ImapItem>)> {
        let tag = self.next_tag();
        let wire = format!("{tag} {cmd}\r\n");
        tokio::time::timeout(Duration::from_secs(15), self.reader.get_mut().write_all(wire.as_bytes()))
            .await
            .context("Timeout gửi lệnh IMAP")?
            .context("Lỗi gửi lệnh IMAP")?;
        self.reader.get_mut().flush().await.ok();

        let tag_prefix = format!("{tag} ");
        let mut untagged = Vec::new();
        loop {
            let item = self.read_item().await?;
            if item.text.starts_with("+ ") || item.text == "+" {
                // Microsoft sends a continuation challenge on XOAUTH2 failure and waits for CRLF.
                let _ = self.reader.get_mut().write_all(b"\r\n").await;
                let _ = self.reader.get_mut().flush().await;
                continue;
            }
            if let Some(rest) = item.text.strip_prefix(&tag_prefix) {
                let ok = rest.starts_with("OK");
                return Ok((ok, rest.trim().to_string(), untagged));
            }
            untagged.push(item);
        }
    }

    async fn authenticate_xoauth2(&mut self, email: &str, access_token: &str) -> Result<()> {
        let raw = format!("user={email}\x01auth=Bearer {access_token}\x01\x01");
        let b64 = base64::engine::general_purpose::STANDARD.encode(raw.as_bytes());
        let (ok, status, _) = self.command(&format!("AUTHENTICATE XOAUTH2 {b64}")).await?;
        if !ok {
            return Err(anyhow!("IMAP XOAUTH2 bị từ chối: {status}"));
        }
        Ok(())
    }

    async fn authenticate_login(&mut self, email: &str, password: &str) -> Result<()> {
        let u = email.replace('\\', "\\\\").replace('"', "\\\"");
        let p = password.replace('\\', "\\\\").replace('"', "\\\"");
        let (ok, status, _) = self.command(&format!("LOGIN \"{u}\" \"{p}\"")).await?;
        if !ok {
            return Err(anyhow!(
                "Đăng nhập IMAP mật khẩu bị từ chối ({status}) — Microsoft yêu cầu OAuth2 (email|password|refreshToken|clientId) hoặc App Password"
            ));
        }
        Ok(())
    }

    async fn select_mailbox(&mut self, names: &[&str]) -> Result<Option<(String, usize)>> {
        for &name in names {
            let escaped = name.replace('\\', "\\\\").replace('"', "\\\"");
            let (ok, _status, lines) = self.command(&format!("EXAMINE \"{escaped}\"")).await?;
            if ok {
                let mut exists = 0usize;
                for it in &lines {
                    if let Some(n) = parse_exists_line(&it.text) {
                        exists = n;
                    }
                }
                return Ok(Some((name.to_string(), exists)));
            }
        }
        Ok(None)
    }

    async fn fetch_latest_in_selected(
        &mut self,
        folder_label: &str,
        exists: usize,
        fetch_count: usize,
    ) -> Result<Vec<OutlookMessage>> {
        if exists == 0 || fetch_count == 0 {
            return Ok(Vec::new());
        }
        let start = exists.saturating_sub(fetch_count) + 1;
        let cmd = format!("FETCH {start}:{exists} (UID FLAGS INTERNALDATE BODY.PEEK[])");
        let (ok, status, items) = self.command(&cmd).await?;
        if !ok {
            return Err(anyhow!("IMAP FETCH lỗi ({folder_label}): {status}"));
        }

        let mut out = Vec::new();
        for item in items {
            if !item.text.starts_with("* ") || !item.text.to_ascii_uppercase().contains(" FETCH ") {
                continue;
            }
            let raw_mime = match item.literals.last() {
                Some(bytes) => bytes.as_slice(),
                None => continue,
            };
            let uid = extract_imap_uid(&item.text)
                .unwrap_or_else(|| format!("{folder_label}-{}", out.len() + 1));
            let is_read = item.text.contains("\\Seen");
            let internal_date = extract_imap_internaldate(&item.text).unwrap_or_default();

            let parsed = parse_rfc822_message(
                raw_mime,
                format!("{folder_label}:{uid}"),
                folder_label.to_string(),
                is_read,
                internal_date,
            );
            out.push(parsed);
        }
        // Reverse so newest (highest sequence number) comes first.
        out.reverse();
        Ok(out)
    }

    async fn logout(mut self) {
        let _ = self.command("LOGOUT").await;
    }
}

async fn fetch_via_imap(
    email: &str,
    access_token: &str,
    proxy: Option<&ParsedProxy>,
    folder: &str,
    limit: usize,
    subject_filter: &str,
    sender_filter: &str,
) -> Result<(usize, Vec<OutlookMessage>)> {
    let mut imap = ImapClient::connect(proxy).await?;
    imap.authenticate_xoauth2(email, access_token).await?;
    fetch_selected_imap_folders(imap, folder, limit, subject_filter, sender_filter).await
}

async fn fetch_via_imap_login(
    email: &str,
    password: &str,
    proxy: Option<&ParsedProxy>,
    folder: &str,
    limit: usize,
    subject_filter: &str,
    sender_filter: &str,
) -> Result<(usize, Vec<OutlookMessage>)> {
    let mut imap = ImapClient::connect(proxy).await?;
    imap.authenticate_login(email, password).await?;
    fetch_selected_imap_folders(imap, folder, limit, subject_filter, sender_filter).await
}

async fn fetch_selected_imap_folders(
    mut imap: ImapClient,
    folder: &str,
    limit: usize,
    subject_filter: &str,
    sender_filter: &str,
) -> Result<(usize, Vec<OutlookMessage>)> {

    let has_filter = !subject_filter.is_empty() || !sender_filter.is_empty();
    let per_folder_fetch = if has_filter {
        (limit * 3).clamp(30, 80)
    } else {
        limit
    };

    let mut total_in_folder = 0usize;
    let mut all_msgs = Vec::new();

    match folder {
        "junk" => {
            if let Some((_real, exists)) = imap
                .select_mailbox(&["Junk", "Junk Email", "Bulk Mail", "Spam"])
                .await?
            {
                total_in_folder = exists;
                all_msgs.extend(
                    imap.fetch_latest_in_selected("junk", exists, per_folder_fetch)
                        .await?,
                );
            }
        }
        "all" => {
            if let Some((_real, exists)) = imap.select_mailbox(&["INBOX"]).await? {
                total_in_folder += exists;
                all_msgs.extend(
                    imap.fetch_latest_in_selected("inbox", exists, per_folder_fetch)
                        .await?,
                );
            }
            if let Some((_real, exists)) = imap
                .select_mailbox(&["Junk", "Junk Email", "Bulk Mail"])
                .await?
            {
                total_in_folder += exists;
                all_msgs.extend(
                    imap.fetch_latest_in_selected("junk", exists, (per_folder_fetch / 2).max(10))
                        .await?,
                );
            }
            // Sort newest-first across both folders using parsed timestamp fallback.
            all_msgs.sort_by(|a, b| parse_date_sort_key(&b.date).cmp(&parse_date_sort_key(&a.date)));
        }
        _ => {
            if let Some((_real, exists)) = imap.select_mailbox(&["INBOX"]).await? {
                total_in_folder = exists;
                all_msgs.extend(
                    imap.fetch_latest_in_selected("inbox", exists, per_folder_fetch)
                        .await?,
                );
            }
        }
    }

    imap.logout().await;

    let filtered: Vec<OutlookMessage> = all_msgs
        .into_iter()
        .filter(|m| {
            matches_filters(
                &m.subject,
                &m.from_name,
                &m.from_email,
                subject_filter,
                sender_filter,
            )
        })
        .take(limit)
        .collect();

    Ok((total_in_folder, filtered))
}

fn parse_trailing_literal_len(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    if bytes.last().copied() != Some(b'}') {
        return None;
    }
    let open = line.rfind('{')?;
    let inside = &line[open + 1..line.len() - 1];
    if inside.is_empty() || !inside.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    inside.parse::<usize>().ok()
}

fn parse_exists_line(line: &str) -> Option<usize> {
    let parts: Vec<&str> = line.split_whitespace().collect();
    if parts.len() >= 3 && parts[0] == "*" && parts[2].eq_ignore_ascii_case("EXISTS") {
        parts[1].parse::<usize>().ok()
    } else {
        None
    }
}

fn extract_imap_uid(line: &str) -> Option<String> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("UID ")?;
    let rest = &line[idx + 4..];
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        Some(digits)
    }
}

fn extract_imap_internaldate(line: &str) -> Option<String> {
    let upper = line.to_ascii_uppercase();
    let idx = upper.find("INTERNALDATE \"")?;
    let rest = &line[idx + 14..];
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn parse_date_sort_key(date: &str) -> i64 {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc2822(date.trim()) {
        return dt.timestamp();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(date.trim()) {
        return dt.timestamp();
    }
    if let Ok(dt) = chrono::DateTime::parse_from_str(date.trim(), "%d-%b-%Y %H:%M:%S %z") {
        return dt.timestamp();
    }
    0
}

fn matches_filters(
    subject: &str,
    from_name: &str,
    from_email: &str,
    subject_filter: &str,
    sender_filter: &str,
) -> bool {
    if !subject_filter.is_empty() && !subject.to_lowercase().contains(subject_filter) {
        return false;
    }
    if !sender_filter.is_empty() {
        let name_hit = from_name.to_lowercase().contains(sender_filter);
        let addr_hit = from_email.to_lowercase().contains(sender_filter);
        if !name_hit && !addr_hit {
            return false;
        }
    }
    true
}

// ---------------------------------------------------------------------------
// RFC 822 / MIME / RFC 2047 / Quoted-Printable / Base64 parser
// ---------------------------------------------------------------------------

fn parse_rfc822_message(
    raw: &[u8],
    id: String,
    folder: String,
    is_read: bool,
    fallback_date: String,
) -> OutlookMessage {
    let (headers, body) = split_headers_body(raw);
    let subject = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("subject"))
        .map(|(_, v)| decode_rfc2047(v))
        .unwrap_or_default();

    let from_raw = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("from"))
        .map(|(_, v)| decode_rfc2047(v))
        .unwrap_or_default();
    let (from_name, from_email) = parse_from_header(&from_raw);

    let date = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("date"))
        .map(|(_, v)| v.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or(fallback_date);

    let mut plain_parts: Vec<String> = Vec::new();
    let mut html_parts: Vec<String> = Vec::new();
    extract_mime_bodies(&headers, body, &mut plain_parts, &mut html_parts, 0);

    let body_html = html_parts.join("\n");
    let body_text = if !plain_parts.is_empty() {
        plain_parts.join("\n")
    } else if !body_html.is_empty() {
        html_to_text(&body_html)
    } else {
        String::new()
    };

    let snippet = make_snippet(&body_text);
    let otp_codes = extract_otp_codes(&subject, &body_text);

    OutlookMessage {
        id,
        folder,
        subject,
        from_name,
        from_email,
        date,
        is_read,
        snippet,
        body_text,
        body_html,
        otp_codes,
    }
}

fn split_headers_body(raw: &[u8]) -> (Vec<(String, String)>, &[u8]) {
    let (hdr_bytes, body) = if let Some(pos) = find_subslice(raw, b"\r\n\r\n") {
        (&raw[..pos], &raw[pos + 4..])
    } else if let Some(pos) = find_subslice(raw, b"\n\n") {
        (&raw[..pos], &raw[pos + 2..])
    } else {
        (raw, &[][..])
    };

    let hdr_str = String::from_utf8_lossy(hdr_bytes);
    let mut headers: Vec<(String, String)> = Vec::new();
    for line in hdr_str.lines() {
        let line = line.trim_end_matches('\r');
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(last) = headers.last_mut() {
                last.1.push(' ');
                last.1.push_str(line.trim());
            }
        } else if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    (headers, body)
}

fn extract_mime_bodies(
    headers: &[(String, String)],
    body: &[u8],
    plain_out: &mut Vec<String>,
    html_out: &mut Vec<String>,
    depth: usize,
) {
    if depth > 8 {
        return;
    }

    let ct_raw = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-type"))
        .map(|(_, v)| v.as_str())
        .unwrap_or("text/plain; charset=utf-8");

    let disp_raw = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-disposition"))
        .map(|(_, v)| v.to_ascii_lowercase())
        .unwrap_or_default();
    if disp_raw.starts_with("attachment") {
        return;
    }

    let mime_type = ct_raw
        .split(';')
        .next()
        .unwrap_or("text/plain")
        .trim()
        .to_ascii_lowercase();

    if mime_type.starts_with("multipart/") {
        if let Some(boundary) = extract_header_param(ct_raw, "boundary") {
            let delim = format!("--{boundary}");
            let delim_bytes = delim.as_bytes();
            let mut cursor = 0usize;
            while let Some(rel) = find_subslice(&body[cursor..], delim_bytes) {
                let part_start = cursor + rel + delim_bytes.len();
                if body[part_start..].starts_with(b"--") {
                    break;
                }
                let content_start = if body[part_start..].starts_with(b"\r\n") {
                    part_start + 2
                } else if body[part_start..].starts_with(b"\n") {
                    part_start + 1
                } else {
                    part_start
                };
                let next_rel = find_subslice(&body[content_start..], delim_bytes);
                let part_end = match next_rel {
                    Some(n) => content_start + n,
                    None => body.len(),
                };
                let mut part_slice = &body[content_start..part_end];
                if let Some(stripped) = part_slice.strip_suffix(b"\r\n") {
                    part_slice = stripped;
                } else if let Some(stripped) = part_slice.strip_suffix(b"\n") {
                    part_slice = stripped;
                }

                let (sub_hdrs, sub_body) = split_headers_body(part_slice);
                extract_mime_bodies(&sub_hdrs, sub_body, plain_out, html_out, depth + 1);
                cursor = part_end;
                if next_rel.is_none() {
                    break;
                }
            }
        }
        return;
    }

    let cte = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-transfer-encoding"))
        .map(|(_, v)| v.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let decoded_bytes = match cte.as_str() {
        "base64" => decode_base64_lenient(body),
        "quoted-printable" => decode_quoted_printable(body),
        _ => body.to_vec(),
    };

    let charset = extract_header_param(ct_raw, "charset")
        .unwrap_or_else(|| "utf-8".to_string())
        .to_ascii_lowercase();
    let text = decode_charset_bytes(&decoded_bytes, &charset);

    if mime_type == "text/html" {
        if !text.trim().is_empty() {
            html_out.push(text);
        }
    } else if mime_type == "text/plain" || mime_type.is_empty() {
        if !text.trim().is_empty() {
            plain_out.push(text);
        }
    }
}

fn extract_header_param(header_val: &str, name: &str) -> Option<String> {
    let target = name.to_ascii_lowercase();
    for seg in header_val.split(';').skip(1) {
        let seg = seg.trim();
        if let Some((k, v)) = seg.split_once('=') {
            if k.trim().eq_ignore_ascii_case(&target) {
                let mut val = v.trim();
                if val.starts_with('"') && val.ends_with('"') && val.len() >= 2 {
                    val = &val[1..val.len() - 1];
                }
                return Some(val.to_string());
            }
        }
    }
    None
}

fn decode_base64_lenient(input: &[u8]) -> Vec<u8> {
    let mut clean: Vec<u8> = input
        .iter()
        .copied()
        .filter(|b| !b.is_ascii_whitespace())
        .collect();
    while clean.len() % 4 != 0 {
        clean.push(b'=');
    }
    base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .or_else(|_| {
            let mut no_pad = clean.clone();
            while no_pad.last() == Some(&b'=') {
                no_pad.pop();
            }
            base64::engine::general_purpose::STANDARD_NO_PAD.decode(&no_pad)
        })
        .unwrap_or_else(|_| input.to_vec())
}

fn decode_quoted_printable(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i] == b'=' {
            if i + 2 < input.len() && input[i + 1] == b'\r' && input[i + 2] == b'\n' {
                i += 3;
                continue;
            }
            if i + 1 < input.len() && input[i + 1] == b'\n' {
                i += 2;
                continue;
            }
            if i + 2 < input.len() {
                if let (Some(hi), Some(lo)) = (hex_val(input[i + 1]), hex_val(input[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(input[i]);
        i += 1;
    }
    out
}

fn decode_charset_bytes(bytes: &[u8], charset: &str) -> String {
    if charset.contains("iso-8859-1") || charset.contains("latin1") || charset.contains("windows-1252") {
        if let Ok(s) = std::str::from_utf8(bytes) {
            return s.to_string();
        }
        return bytes.iter().map(|&b| b as char).collect();
    }
    String::from_utf8_lossy(bytes).into_owned()
}

fn decode_rfc2047(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    let mut prev_was_encoded = false;

    while let Some(start) = rest.find("=?") {
        let before = &rest[..start];
        // RFC 2047 §6.2: whitespace between adjacent encoded-words is ignored.
        if !(prev_was_encoded && before.chars().all(|c| c.is_whitespace())) {
            out.push_str(before);
        }

        let after_start = &rest[start + 2..];
        let Some(q1) = after_start.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let charset = &after_start[..q1];
        let after_q1 = &after_start[q1 + 1..];
        let Some(q2) = after_q1.find('?') else {
            out.push_str(&rest[start..]);
            return out;
        };
        let encoding = &after_q1[..q2];
        let after_q2 = &after_q1[q2 + 1..];
        let Some(end) = after_q2.find("?=") else {
            out.push_str(&rest[start..]);
            return out;
        };
        let payload = &after_q2[..end];

        let decoded_bytes = if encoding.eq_ignore_ascii_case("B") {
            decode_base64_lenient(payload.as_bytes())
        } else if encoding.eq_ignore_ascii_case("Q") {
            let replaced: Vec<u8> = payload
                .bytes()
                .map(|b| if b == b'_' { b' ' } else { b })
                .collect();
            decode_quoted_printable(&replaced)
        } else {
            payload.as_bytes().to_vec()
        };

        out.push_str(&decode_charset_bytes(&decoded_bytes, &charset.to_ascii_lowercase()));
        rest = &after_q2[end + 2..];
        prev_was_encoded = true;
    }

    out.push_str(rest);
    out
}

fn parse_from_header(raw: &str) -> (String, String) {
    let trimmed = raw.trim();
    if let (Some(lt), Some(gt)) = (trimmed.rfind('<'), trimmed.rfind('>')) {
        if lt < gt {
            let email = trimmed[lt + 1..gt].trim().to_string();
            let name = trimmed[..lt]
                .trim()
                .trim_matches('"')
                .trim()
                .to_string();
            return (name, email);
        }
    }
    (String::new(), trimmed.trim_matches('"').to_string())
}

fn html_to_text(html: &str) -> String {
    let mut cleaned = strip_tag_block(html, "style");
    cleaned = strip_tag_block(&cleaned, "script");
    cleaned = strip_tag_block(&cleaned, "head");
    cleaned = strip_html_comments(&cleaned);

    let mut out = String::with_capacity(cleaned.len() / 2);
    let mut in_tag = false;
    let mut tag_buf = String::new();
    for ch in cleaned.chars() {
        if in_tag {
            if ch == '>' {
                in_tag = false;
                let tag_lc = tag_buf.trim().to_ascii_lowercase();
                if tag_lc.starts_with("br")
                    || tag_lc.starts_with("/p")
                    || tag_lc.starts_with("/div")
                    || tag_lc.starts_with("/tr")
                    || tag_lc.starts_with("/li")
                    || tag_lc.starts_with("/h")
                {
                    out.push('\n');
                }
                tag_buf.clear();
            } else if tag_buf.len() < 32 {
                tag_buf.push(ch);
            }
        } else if ch == '<' {
            in_tag = true;
            tag_buf.clear();
        } else {
            out.push(ch);
        }
    }

    let decoded = decode_html_entities(&out);
    let mut lines = Vec::new();
    let mut prev_empty = false;
    for raw_line in decoded.lines() {
        let collapsed: String = raw_line.split_whitespace().collect::<Vec<_>>().join(" ");
        if collapsed.is_empty() {
            if !prev_empty && !lines.is_empty() {
                lines.push(String::new());
                prev_empty = true;
            }
        } else {
            lines.push(collapsed);
            prev_empty = false;
        }
    }
    lines.join("\n").trim().to_string()
}

fn strip_tag_block(input: &str, tag: &str) -> String {
    let open = format!("<{tag}");
    let close = format!("</{tag}>");
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    let lc = input.to_ascii_lowercase();
    while let Some(rel) = lc[cursor..].find(&open) {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        if let Some(end_rel) = lc[start..].find(&close) {
            cursor = start + end_rel + close.len();
        } else {
            cursor = input.len();
            break;
        }
    }
    if cursor < input.len() {
        out.push_str(&input[cursor..]);
    }
    out
}

fn strip_html_comments(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut cursor = 0usize;
    while let Some(rel) = input[cursor..].find("<!--") {
        let start = cursor + rel;
        out.push_str(&input[cursor..start]);
        if let Some(end_rel) = input[start + 4..].find("-->") {
            cursor = start + 4 + end_rel + 3;
        } else {
            cursor = input.len();
            break;
        }
    }
    if cursor < input.len() {
        out.push_str(&input[cursor..]);
    }
    out
}

fn decode_html_entities(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'&' {
            if let Some(semi_rel) = s[i..].find(';') {
                if semi_rel <= 12 {
                    let ent = &s[i + 1..i + semi_rel];
                    let replacement = match ent {
                        "nbsp" => Some(" ".to_string()),
                        "amp" => Some("&".to_string()),
                        "lt" => Some("<".to_string()),
                        "gt" => Some(">".to_string()),
                        "quot" => Some("\"".to_string()),
                        "apos" | "#39" => Some("'".to_string()),
                        _ if ent.starts_with("#x") || ent.starts_with("#X") => {
                            u32::from_str_radix(&ent[2..], 16)
                                .ok()
                                .and_then(char::from_u32)
                                .map(|c| c.to_string())
                        }
                        _ if ent.starts_with('#') => ent[1..]
                            .parse::<u32>()
                            .ok()
                            .and_then(char::from_u32)
                            .map(|c| c.to_string()),
                        _ => None,
                    };
                    if let Some(r) = replacement {
                        out.push_str(&r);
                        i += semi_rel + 1;
                        continue;
                    }
                }
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn make_snippet(body_text: &str) -> String {
    let single: String = body_text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut s: String = single.chars().take(180).collect();
    if single.chars().count() > 180 {
        s.push('…');
    }
    s
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}

// ---------------------------------------------------------------------------
// OTP / verification code extraction
// ---------------------------------------------------------------------------

const OTP_KEYWORDS: &[&str] = &[
    "otp",
    "code",
    "verify",
    "verification",
    "security",
    "passcode",
    "one-time",
    "confirm",
    "confirmation",
    "login",
    "sign in",
    "signin",
    "auth",
    "mã",
    "xác minh",
    "xác thực",
    "xác nhận",
    "đăng nhập",
    "bảo mật",
    "pin",
];

fn extract_otp_codes(subject: &str, body_text: &str) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    let combined = format!("{subject}\n{body_text}");

    // Pass 1: Prefixed platform codes like FB-123456, G-123456, IG-123456.
    for token in combined.split(|c: char| c.is_whitespace() || ",.;:()[]<>\"'".contains(c)) {
        if let Some((prefix, digits)) = token.split_once('-') {
            if matches!(prefix, "FB" | "G" | "IG" | "WA" | "TT" | "MS")
                && (4..=8).contains(&digits.len())
                && digits.bytes().all(|b| b.is_ascii_digit())
            {
                if seen.insert(digits.to_string()) {
                    found.push(digits.to_string());
                }
            }
        }
    }

    // Pass 2: 4–8 digit codes in subject or within lines containing OTP keywords.
    let mut keyword_lines: Vec<&str> = Vec::new();
    if !subject.trim().is_empty() {
        keyword_lines.push(subject);
    }
    let body_lines: Vec<&str> = body_text.lines().collect();
    for (idx, line) in body_lines.iter().enumerate() {
        let lc = line.to_lowercase();
        if OTP_KEYWORDS.iter().any(|kw| lc.contains(kw)) {
            keyword_lines.push(line);
            // Often the OTP sits alone on the very next line after "Your verification code is:".
            if let Some(next) = body_lines.get(idx + 1) {
                keyword_lines.push(next);
            }
            if let Some(next2) = body_lines.get(idx + 2) {
                keyword_lines.push(next2);
            }
        }
    }

    for line in keyword_lines {
        for cand in extract_digit_tokens(line, 4, 8) {
            if is_plausible_otp(&cand) && seen.insert(cand.clone()) {
                found.push(cand);
                if found.len() >= 4 {
                    return found;
                }
            }
        }
    }

    // Pass 3: Fallback — standalone 6-digit number anywhere in body (if nothing found yet).
    if found.is_empty() {
        for cand in extract_digit_tokens(body_text, 6, 6) {
            if is_plausible_otp(&cand) && seen.insert(cand.clone()) {
                found.push(cand);
                if found.len() >= 2 {
                    break;
                }
            }
        }
    }

    found
}

fn extract_digit_tokens(text: &str, min_len: usize, max_len: usize) -> Vec<String> {
    let mut out = Vec::new();
    let chars: Vec<char> = text.chars().collect();
    let mut i = 0usize;
    while i < chars.len() {
        if chars[i].is_ascii_digit() {
            let start = i;
            while i < chars.len() && chars[i].is_ascii_digit() {
                i += 1;
            }
            let len = i - start;
            if len >= min_len && len <= max_len {
                // Skip if immediately glued to letters, `#` (CSS hex), `:` (timestamp), or `/` (date).
                let prev = if start > 0 { Some(chars[start - 1]) } else { None };
                let next = chars.get(i).copied();
                let glued_bad = matches!(prev, Some(c) if c.is_ascii_alphabetic() || matches!(c, '#' | ':' | '/' | '_'))
                    || matches!(next, Some(c) if c.is_ascii_alphabetic() || matches!(c, ':' | '/' | '_'));
                if !glued_bad {
                    let s: String = chars[start..i].iter().collect();
                    out.push(s);
                }
            }
        } else {
            i += 1;
        }
    }
    out
}

fn is_plausible_otp(s: &str) -> bool {
    if s.len() == 4 {
        if let Ok(n) = s.parse::<u32>() {
            // Exclude common calendar years.
            if (1990..=2035).contains(&n) {
                return false;
            }
        }
    }
    // Exclude all-identical digits like 000000 or 999999.
    if s.bytes().all(|b| b == s.as_bytes()[0]) {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_rfc2047_base64_and_q_subjects() {
        let b64 = "=?UTF-8?B?TcOjIHjDoWMgbWluaCBj4bunYSBi4bqhbiBsw6AgMTIzNDU2?=";
        assert_eq!(decode_rfc2047(b64), "Mã xác minh của bạn là 123456");

        let q = "=?UTF-8?Q?Your_code_is_=31=32=33=34=35=36?=";
        assert_eq!(decode_rfc2047(q), "Your code is 123456");
    }

    #[test]
    fn parses_multipart_mime_and_extracts_otp() {
        let raw = concat!(
            "From: \"Meta Security\" <security@facebookmail.com>\r\n",
            "Subject: =?UTF-8?B?RkItODQ5MjAxIGzDoCBtw6MgeMOhYyBtaW5o?=\r\n",
            "Date: Tue, 01 Dec 2026 09:00:00 +0000\r\n",
            "Content-Type: multipart/alternative; boundary=\"b1\"\r\n",
            "\r\n",
            "--b1\r\n",
            "Content-Type: text/plain; charset=utf-8\r\n",
            "Content-Transfer-Encoding: quoted-printable\r\n",
            "\r\n",
            "Your confirmation code is:\r\n849201\r\n",
            "--b1\r\n",
            "Content-Type: text/html; charset=utf-8\r\n",
            "\r\n",
            "<html><body><p>Code: <b>849201</b></p></body></html>\r\n",
            "--b1--\r\n",
        );

        let msg = parse_rfc822_message(
            raw.as_bytes(),
            "inbox:1".into(),
            "inbox".into(),
            false,
            String::new(),
        );
        assert_eq!(msg.from_name, "Meta Security");
        assert_eq!(msg.from_email, "security@facebookmail.com");
        assert!(msg.subject.contains("FB-849201"));
        assert_eq!(msg.otp_codes, vec!["849201"]);
        assert!(msg.body_html.contains("<b>849201</b>"));
    }

    #[test]
    fn ignores_years_and_css_hex_in_otp_extractor() {
        let codes = extract_otp_codes(
            "Security notice 2026",
            "Color #123456 at 12:34:56. Your verification code is 739104.",
        );
        assert_eq!(codes, vec!["739104"]);
    }
}
