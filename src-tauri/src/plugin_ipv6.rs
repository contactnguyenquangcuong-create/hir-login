//! Built-in plugin: "Công cụ tạo IPv6"
//!
//! - Detects network adapters and their global IPv6 prefix (e.g. `/64`).
//! - Generates thousands of unique random IPv6 addresses inside a prefix.
//! - Binds/removes those addresses on the OS network interface in one single
//!   elevated batch (on Windows using `-SkipAsSource $true` so host traffic
//!   stays on the primary IP while explicit proxy sockets can bind any of them).
//! - Runs a built-in local HTTP proxy server (1-port-per-IPv6 or 1 rotating
//!   port across all generated IPv6s) and can import those proxies directly
//!   into Hir-Login's Proxy store.

use anyhow::{Context, Result};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::net::{Ipv6Addr, SocketAddr, SocketAddrV6};
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinHandle;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ipv6Interface {
    pub name: String,
    pub index: u32,
    pub prefix: String,
    pub prefix_len: u8,
    pub primary_ip: String,
    pub current_count: usize,
    pub status: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ipv6EnvInfo {
    pub interfaces: Vec<Ipv6Interface>,
    pub public_ipv6: Option<String>,
    pub managed_count: usize,
    pub managed_interface: Option<String>,
    pub managed_ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct ManagedStore {
    interface: String,
    prefix_len: u8,
    ips: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ipv6ProxyItem {
    pub host: String,
    pub port: u16,
    pub username: String,
    pub password: String,
    pub ipv6: String,
    pub formatted: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Ipv6ProxyStatus {
    pub running: bool,
    pub mode: String, // "dedicated" | "rotating"
    pub bind_host: String,
    pub start_port: u16,
    pub port_count: usize,
    pub ip_count: usize,
    pub username: String,
    pub password: String,
    pub items: Vec<Ipv6ProxyItem>,
}

struct RunningProxyPool {
    status: Ipv6ProxyStatus,
    tasks: Vec<JoinHandle<()>>,
}

fn proxy_pool() -> &'static Mutex<Option<RunningProxyPool>> {
    static M: OnceLock<Mutex<Option<RunningProxyPool>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(None))
}

fn managed_path() -> Result<PathBuf> {
    Ok(crate::store::config_root()?.join("ipv6-managed.json"))
}

fn load_managed() -> ManagedStore {
    managed_path()
        .ok()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_managed(st: &ManagedStore) {
    if let (Ok(p), Ok(body)) = (managed_path(), serde_json::to_string_pretty(st)) {
        let _ = std::fs::write(p, body);
    }
}

/// Parse `"2402:800:61c5:a1b2::/64"` (or `"2402:800:61c5:a1b2::1"` with explicit `prefix_len`)
/// into `(masked_network_u128, prefix_len)`.
pub fn parse_ipv6_prefix(raw: &str, fallback_len: u8) -> Result<(u128, u8)> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        anyhow::bail!("chưa nhập tiền tố IPv6 (ví dụ: 2402:800:61c5:a1b2::/64)");
    }
    let (addr_part, plen) = if let Some((a, l)) = trimmed.split_once('/') {
        let parsed: u8 = l.trim().parse().context("prefix length không hợp lệ (48..120)")?;
        (a.trim(), parsed)
    } else {
        (trimmed, fallback_len)
    };
    if !(32..=120).contains(&plen) {
        anyhow::bail!("độ dài prefix phải nằm trong khoảng /32 đến /120 (phổ biến là /64)");
    }
    let ip: Ipv6Addr = addr_part
        .parse()
        .with_context(|| format!("địa chỉ IPv6 không hợp lệ: {addr_part}"))?;
    let bits = u128::from(ip);
    let mask = if plen == 0 { 0u128 } else { !0u128 << (128 - plen) };
    Ok((bits & mask, plen))
}

fn format_prefix(ip: Ipv6Addr, plen: u8) -> String {
    let bits = u128::from(ip);
    let mask = if plen == 0 { 0u128 } else { !0u128 << (128 - plen) };
    format!("{}/{}", Ipv6Addr::from(bits & mask), plen)
}

/// Generates `count` unique random global IPv6 addresses inside `prefix`.
pub fn generate_addresses(prefix: &str, prefix_len: u8, count: usize) -> Result<(String, u8, Vec<String>)> {
    if count == 0 || count > 10_000 {
        anyhow::bail!("số lượng IPv6 phải từ 1 đến 10.000");
    }
    let (net_bits, plen) = parse_ipv6_prefix(prefix, prefix_len)?;
    let host_bits = 128 - plen;
    let host_mask = if host_bits >= 128 { !0u128 } else { (1u128 << host_bits) - 1 };
    let max_possible = if host_bits >= 64 { usize::MAX } else { (host_mask as usize).saturating_sub(2) };
    if count > max_possible {
        anyhow::bail!("subnet /{plen} chỉ chứa tối đa {max_possible} địa chỉ");
    }

    let mut seen: HashSet<u128> = HashSet::with_capacity(count);
    let mut out = Vec::with_capacity(count);
    let mut attempts = 0usize;
    while out.len() < count && attempts < count.saturating_mul(10).max(1000) {
        attempts += 1;
        let rnd = u128::from_be_bytes(*uuid::Uuid::new_v4().as_bytes());
        let host = rnd & host_mask;
        // Skip network-all-zeros and router-anycast / all-ones.
        if host < 2 || host == host_mask {
            continue;
        }
        let full = net_bits | host;
        if seen.insert(full) {
            out.push(Ipv6Addr::from(full).to_string());
        }
    }
    let canonical_prefix = format!("{}/{}", Ipv6Addr::from(net_bits), plen);
    Ok((canonical_prefix, plen, out))
}

fn is_global_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    !ip.is_loopback()
        && !ip.is_unspecified()
        && !ip.is_multicast()
        // Exclude link-local fe80::/10 and ULA fc00::/7 only if needed — keep global 2000::/3 (and allow ULA if user has one)
        && (seg0 & 0xffc0) != 0xfe80
}

#[cfg(windows)]
fn detect_interfaces_os() -> Vec<Ipv6Interface> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let script = r#"
$ErrorActionPreference='SilentlyContinue'
$adapters = @{}
foreach ($a in @(Get-NetAdapter)) {
  $adapters[$a.ifIndex] = @{ name=$a.Name; status="$($a.Status)" }
}
$rows = @()
foreach ($ip in @(Get-NetIPAddress -AddressFamily IPv6)) {
  if ($ip.IPAddress -like 'fe80*' -or $ip.IPAddress -eq '::1') { continue }
  $ad = $adapters[$ip.InterfaceIndex]
  $rows += [PSCustomObject]@{
    name = if ($ad) { $ad.name } else { $ip.InterfaceAlias }
    index = [int]$ip.InterfaceIndex
    ip = $ip.IPAddress
    plen = [int]$ip.PrefixLength
    status = if ($ad) { $ad.status } else { 'Up' }
    skip = [bool]$ip.SkipAsSource
  }
}
$rows | ConvertTo-Json -Compress
"#;
    let out = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output();
    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if text.is_empty() || text == "null" {
        return Vec::new();
    }
    let val: serde_json::Value = match serde_json::from_str(&text) {
        Ok(v) => v,
        Err(_) => return Vec::new(),
    };
    let arr: Vec<serde_json::Value> = match val {
        serde_json::Value::Array(a) => a,
        obj @ serde_json::Value::Object(_) => vec![obj],
        _ => Vec::new(),
    };
    let mut by_idx: std::collections::BTreeMap<u32, Ipv6Interface> = std::collections::BTreeMap::new();
    for item in arr {
        let idx = item.get("index").and_then(|v| v.as_u64()).unwrap_or(0) as u32;
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let ip_str = item.get("ip").and_then(|v| v.as_str()).unwrap_or("");
        let Ok(ip) = ip_str.parse::<Ipv6Addr>() else { continue };
        if !is_global_v6(ip) {
            continue;
        }
        let plen = item.get("plen").and_then(|v| v.as_u64()).unwrap_or(64).clamp(32, 128) as u8;
        let eff_plen = if plen == 128 { 64 } else { plen };
        let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("Up").to_string();
        let skip = item.get("skip").and_then(|v| v.as_bool()).unwrap_or(false);
        let entry = by_idx.entry(idx).or_insert_with(|| Ipv6Interface {
            name: name.clone(),
            index: idx,
            prefix: format_prefix(ip, eff_plen),
            prefix_len: eff_plen,
            primary_ip: ip.to_string(),
            current_count: 0,
            status: status.clone(),
        });
        entry.current_count += 1;
        // Prefer the non-SkipAsSource address (and shortest prefix <= 64) as the primary ISP IP.
        if !skip && plen <= 64 {
            entry.primary_ip = ip.to_string();
            entry.prefix = format_prefix(ip, eff_plen);
            entry.prefix_len = eff_plen;
        }
    }
    by_idx.into_values().collect()
}

#[cfg(not(windows))]
fn detect_interfaces_os() -> Vec<Ipv6Interface> {
    let mut by_name: std::collections::BTreeMap<String, Ipv6Interface> = std::collections::BTreeMap::new();
    #[cfg(target_os = "linux")]
    let out = std::process::Command::new("ip").args(["-6", "-o", "addr", "show", "scope", "global"]).output();
    #[cfg(target_os = "macos")]
    let out = std::process::Command::new("ifconfig").output();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let out: std::io::Result<std::process::Output> = Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "unsupported"));

    let Ok(out) = out else { return Vec::new() };
    let text = String::from_utf8_lossy(&out.stdout);
    #[cfg(target_os = "linux")]
    {
        for line in text.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() < 4 { continue; }
            let name = parts[1].to_string();
            let Some((ip_s, plen_s)) = parts[3].split_once('/') else { continue };
            let Ok(ip) = ip_s.parse::<Ipv6Addr>() else { continue };
            if !is_global_v6(ip) { continue; }
            let plen = plen_s.parse::<u8>().unwrap_or(64).clamp(32, 128);
            let eff_plen = if plen == 128 { 64 } else { plen };
            let e = by_name.entry(name.clone()).or_insert_with(|| Ipv6Interface {
                name,
                index: parts[0].trim_end_matches(':').parse().unwrap_or(0),
                prefix: format_prefix(ip, eff_plen),
                prefix_len: eff_plen,
                primary_ip: ip.to_string(),
                current_count: 0,
                status: "Up".into(),
            });
            e.current_count += 1;
        }
    }
    #[cfg(target_os = "macos")]
    {
        let mut cur_iface = String::new();
        for line in text.lines() {
            if !line.starts_with('\t') && !line.starts_with(' ') {
                if let Some((n, _)) = line.split_once(':') {
                    cur_iface = n.trim().to_string();
                }
                continue;
            }
            let t = line.trim();
            if let Some(rest) = t.strip_prefix("inet6 ") {
                let parts: Vec<&str> = rest.split_whitespace().collect();
                let ip_s = parts.first().copied().unwrap_or("").split('%').next().unwrap_or("");
                let Ok(ip) = ip_s.parse::<Ipv6Addr>() else { continue };
                if !is_global_v6(ip) || cur_iface.is_empty() { continue; }
                let mut plen = 64u8;
                for i in 0..parts.len().saturating_sub(1) {
                    if parts[i] == "prefixlen" {
                        plen = parts[i + 1].parse::<u8>().unwrap_or(64).clamp(32, 128);
                    }
                }
                let eff_plen = if plen == 128 { 64 } else { plen };
                let e = by_name.entry(cur_iface.clone()).or_insert_with(|| Ipv6Interface {
                    name: cur_iface.clone(),
                    index: 0,
                    prefix: format_prefix(ip, eff_plen),
                    prefix_len: eff_plen,
                    primary_ip: ip.to_string(),
                    current_count: 0,
                    status: "Up".into(),
                });
                e.current_count += 1;
            }
        }
    }
    by_name.into_values().collect()
}

pub async fn detect_env() -> Result<Ipv6EnvInfo> {
    let interfaces = tokio::task::spawn_blocking(detect_interfaces_os)
        .await
        .unwrap_or_default();
    let public_ipv6 = reqwest::Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(4))
        .build()
        .ok()
        .and_then(|_| Some(()))
        .map(|_| async {
            let c = reqwest::Client::builder()
                .no_proxy()
                .timeout(Duration::from_secs(4))
                .build()
                .ok()?;
            let text = c.get("https://api64.ipify.org").send().await.ok()?.text().await.ok()?;
            let trimmed = text.trim();
            trimmed.parse::<Ipv6Addr>().ok().map(|ip| ip.to_string())
        });
    let public_ipv6 = match public_ipv6 {
        Some(fut) => fut.await,
        None => None,
    };
    let managed = load_managed();
    Ok(Ipv6EnvInfo {
        interfaces,
        public_ipv6,
        managed_count: managed.ips.len(),
        managed_interface: if managed.interface.is_empty() { None } else { Some(managed.interface) },
        managed_ips: managed.ips,
    })
}

/// Bind `ips` onto the specified OS network adapter in one elevated batch.
pub async fn apply_to_interface(interface: String, prefix_len: u8, ips: Vec<String>) -> Result<usize> {
    let iface = interface.trim().to_string();
    if iface.is_empty() {
        anyhow::bail!("chưa chọn card mạng để gắn IPv6");
    }
    if ips.is_empty() {
        anyhow::bail!("danh sách IPv6 trống — hãy bấm Tạo IPv6 trước");
    }
    // Validate every IP strictly before passing to any OS command (prevents injection).
    let mut clean_ips = Vec::with_capacity(ips.len());
    for raw in &ips {
        let ip: Ipv6Addr = raw
            .trim()
            .parse()
            .with_context(|| format!("IPv6 không hợp lệ: {raw}"))?;
        clean_ips.push(ip.to_string());
    }
    let plen = prefix_len.clamp(32, 128);
    let iface_cl = iface.clone();
    let ips_cl = clean_ips.clone();
    let added = tokio::task::spawn_blocking(move || apply_os_batch(&iface_cl, plen, &ips_cl, true))
        .await
        .map_err(|e| anyhow::anyhow!("tác vụ gắn IPv6 bị huỷ: {e}"))??;

    // Record managed IPs so "Xoá IPv6 đã tạo" only touches addresses created by this plugin.
    let mut managed = load_managed();
    if managed.interface != iface {
        managed.interface = iface;
        managed.prefix_len = plen;
        managed.ips.clear();
    } else {
        managed.prefix_len = plen;
    }
    let mut seen: HashSet<String> = managed.ips.iter().cloned().collect();
    for ip in clean_ips {
        if seen.insert(ip.clone()) {
            managed.ips.push(ip);
        }
    }
    save_managed(&managed);
    Ok(added)
}

/// Remove previously generated/managed IPv6 addresses (or explicit `ips`) from the network adapter.
pub async fn remove_from_interface(interface: Option<String>, ips: Vec<String>) -> Result<usize> {
    let mut managed = load_managed();
    let iface = interface
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| managed.interface.clone());
    if iface.is_empty() {
        anyhow::bail!("không xác định được card mạng cần xoá IPv6");
    }
    let target_ips: Vec<String> = if ips.is_empty() {
        managed.ips.clone()
    } else {
        let mut v = Vec::with_capacity(ips.len());
        for raw in &ips {
            let ip: Ipv6Addr = raw.trim().parse().with_context(|| format!("IPv6 không hợp lệ: {raw}"))?;
            v.push(ip.to_string());
        }
        v
    };
    if target_ips.is_empty() {
        return Ok(0);
    }
    let plen = if managed.prefix_len >= 32 { managed.prefix_len } else { 64 };
    let iface_cl = iface.clone();
    let ips_cl = target_ips.clone();
    let removed = tokio::task::spawn_blocking(move || apply_os_batch(&iface_cl, plen, &ips_cl, false))
        .await
        .map_err(|e| anyhow::anyhow!("tác vụ xoá IPv6 bị huỷ: {e}"))??;

    let drop_set: HashSet<String> = target_ips.into_iter().collect();
    managed.ips.retain(|x| !drop_set.contains(x));
    save_managed(&managed);
    Ok(removed)
}

#[cfg(windows)]
fn apply_os_batch(iface: &str, plen: u8, ips: &[String], add: bool) -> Result<usize> {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;

    let tmp_dir = std::env::temp_dir();
    let id = uuid::Uuid::new_v4().simple().to_string();
    let list_path = tmp_dir.join(format!("hir-ipv6-list-{id}.txt"));
    let ps_path = tmp_dir.join(format!("hir-ipv6-run-{id}.ps1"));
    let res_path = tmp_dir.join(format!("hir-ipv6-res-{id}.txt"));

    std::fs::write(&list_path, ips.join("\n")).context("ghi danh sách IPv6 tạm")?;
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let body = if add {
        format!(
            "$ErrorActionPreference='SilentlyContinue'\n\
             $iface={iface}\n\
             $plen={plen}\n\
             $ips = Get-Content -Path {list}\n\
             $ok = 0\n\
             foreach ($ip in $ips) {{\n\
               $t = $ip.Trim()\n\
               if (-not $t) {{ continue }}\n\
               try {{\n\
                 New-NetIPAddress -InterfaceAlias $iface -IPAddress $t -PrefixLength $plen -SkipAsSource $true -PolicyStore ActiveStore -ErrorAction Stop | Out-Null\n\
                 $ok++\n\
               }} catch {{\n\
                 # Already exists counts as ok\n\
                 if ($_.Exception.Message -match 'already exists|Instance MSFT_NetIPAddress') {{ $ok++ }}\n\
               }}\n\
             }}\n\
             Set-Content -Path {res} -Value $ok -Encoding UTF8\n",
            iface = q(iface),
            plen = plen,
            list = q(&list_path.display().to_string()),
            res = q(&res_path.display().to_string()),
        )
    } else {
        format!(
            "$ErrorActionPreference='SilentlyContinue'\n\
             $iface={iface}\n\
             $ips = Get-Content -Path {list}\n\
             $ok = 0\n\
             foreach ($ip in $ips) {{\n\
               $t = $ip.Trim()\n\
               if (-not $t) {{ continue }}\n\
               try {{\n\
                 Remove-NetIPAddress -InterfaceAlias $iface -IPAddress $t -Confirm:$false -ErrorAction Stop | Out-Null\n\
                 $ok++\n\
               }} catch {{}}\n\
             }}\n\
             Set-Content -Path {res} -Value $ok -Encoding UTF8\n",
            iface = q(iface),
            list = q(&list_path.display().to_string()),
            res = q(&res_path.display().to_string()),
        )
    };
    std::fs::write(&ps_path, body).context("ghi script PowerShell IPv6")?;

    // Run directly if already elevated, otherwise request a single UAC elevation prompt.
    let runner = format!(
        "$isAdmin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)\n\
         if ($isAdmin) {{\n\
           & {ps}\n\
         }} else {{\n\
           $p = Start-Process powershell -Verb RunAs -WindowStyle Hidden -PassThru -Wait -ArgumentList @('-NoProfile','-ExecutionPolicy','Bypass','-File',{ps})\n\
           exit $p.ExitCode\n\
         }}\n",
        ps = q(&ps_path.display().to_string()),
    );
    let status = std::process::Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", &runner])
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .context("chạy PowerShell cấu hình IPv6")?;

    let count = std::fs::read_to_string(&res_path)
        .ok()
        .and_then(|s| s.trim().parse::<usize>().ok());
    let _ = std::fs::remove_file(&list_path);
    let _ = std::fs::remove_file(&ps_path);
    let _ = std::fs::remove_file(&res_path);

    match count {
        Some(n) => Ok(n),
        None if !status.success() => {
            anyhow::bail!("không được cấp quyền Quản trị (UAC bị huỷ) hoặc card mạng \"{iface}\" không tồn tại")
        }
        None => anyhow::bail!("không áp dụng được IPv6 lên card mạng \"{iface}\""),
    }
}

#[cfg(not(windows))]
fn apply_os_batch(iface: &str, plen: u8, ips: &[String], add: bool) -> Result<usize> {
    let mut cmds = Vec::with_capacity(ips.len());
    for ip in ips {
        #[cfg(target_os = "macos")]
        let line = if add {
            format!("ifconfig '{}' inet6 '{}' prefixlen {} add", iface.replace('\'', ""), ip, plen)
        } else {
            format!("ifconfig '{}' inet6 '{}' delete", iface.replace('\'', ""), ip)
        };
        #[cfg(not(target_os = "macos"))]
        let line = if add {
            format!("ip -6 addr add '{}/{}' dev '{}'", ip, plen, iface.replace('\'', ""))
        } else {
            format!("ip -6 addr del '{}/{}' dev '{}'", ip, plen, iface.replace('\'', ""))
        };
        cmds.push(line);
    }
    let script = cmds.join("; ");
    #[cfg(target_os = "macos")]
    let status = std::process::Command::new("osascript")
        .args([
            "-e",
            &format!("do shell script \"{}\" with administrator privileges", script.replace('\\', "\\\\").replace('"', "\\\"")),
        ])
        .status()
        .context("chạy osascript cấu hình IPv6")?;
    #[cfg(not(target_os = "macos"))]
    let status = std::process::Command::new("pkexec")
        .args(["sh", "-c", &script])
        .status()
        .context("chạy pkexec cấu hình IPv6")?;
    if !status.success() {
        anyhow::bail!("không được cấp quyền quản trị để cấu hình IPv6 trên {iface}");
    }
    Ok(ips.len())
}

// ---- Built-in local HTTP proxy server over bound IPv6 addresses ----

pub fn proxy_status() -> Ipv6ProxyStatus {
    let g = proxy_pool().lock().unwrap_or_else(|e| e.into_inner());
    match g.as_ref() {
        Some(p) => p.status.clone(),
        None => Ipv6ProxyStatus {
            running: false,
            mode: "dedicated".into(),
            bind_host: "127.0.0.1".into(),
            start_port: 30000,
            port_count: 0,
            ip_count: 0,
            username: String::new(),
            password: String::new(),
            items: Vec::new(),
        },
    }
}

pub fn stop_proxy_pool() {
    let mut g = proxy_pool().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(pool) = g.take() {
        for t in pool.tasks {
            t.abort();
        }
    }
}

pub async fn start_proxy_pool(
    ips: Vec<String>,
    bind_host: String,
    start_port: u16,
    mode: String,
    username: String,
    password: String,
) -> Result<Ipv6ProxyStatus> {
    if ips.is_empty() {
        anyhow::bail!("chưa có danh sách IPv6 để mở proxy");
    }
    let parsed_ips: Vec<Ipv6Addr> = ips
        .iter()
        .filter_map(|s| s.trim().parse::<Ipv6Addr>().ok())
        .collect();
    if parsed_ips.is_empty() {
        anyhow::bail!("không có địa chỉ IPv6 hợp lệ nào");
    }
    let bind_host = {
        let h = bind_host.trim();
        if h.is_empty() { "127.0.0.1".to_string() } else { h.to_string() }
    };
    let rotating = mode.eq_ignore_ascii_case("rotating");
    let max_dedicated = 500usize;
    let effective_ips = if !rotating && parsed_ips.len() > max_dedicated {
        parsed_ips[..max_dedicated].to_vec()
    } else {
        parsed_ips
    };
    let start_port = if start_port < 1024 { 30000 } else { start_port };
    let auth_expected: Option<Arc<String>> = if username.is_empty() && password.is_empty() {
        None
    } else {
        let b64 = base64::engine::general_purpose::STANDARD.encode(format!("{username}:{password}"));
        Some(Arc::new(format!("Basic {b64}")))
    };

    stop_proxy_pool();

    let mut tasks = Vec::new();
    let mut items = Vec::new();
    let display_host = if bind_host == "0.0.0.0" {
        crate::tailscale::tailscale_ip().unwrap_or_else(|| "127.0.0.1".into())
    } else {
        bind_host.clone()
    };
    let fmt_line = |port: u16| -> String {
        if username.is_empty() && password.is_empty() {
            format!("{display_host}:{port}")
        } else {
            format!("{display_host}:{port}:{username}:{password}")
        }
    };

    if rotating {
        let listener = TcpListener::bind((bind_host.as_str(), start_port))
            .await
            .with_context(|| format!("không mở được cổng {bind_host}:{start_port}"))?;
        crate::api::no_inherit(&listener);
        let actual_port = listener.local_addr()?.port();
        let pool_ips = Arc::new(effective_ips.clone());
        let cursor = Arc::new(AtomicUsize::new(0));
        let auth = auth_expected.clone();
        tasks.push(tokio::spawn(async move {
            loop {
                let Ok((conn, _)) = listener.accept().await else { break };
                let idx = cursor.fetch_add(1, Ordering::Relaxed) % pool_ips.len();
                let src_ip = pool_ips[idx];
                let auth = auth.clone();
                tokio::spawn(async move {
                    let _ = handle_http_proxy(conn, src_ip, auth.as_deref().map(|s| s.as_str())).await;
                });
            }
        }));
        items.push(Ipv6ProxyItem {
            host: display_host.clone(),
            port: actual_port,
            username: username.clone(),
            password: password.clone(),
            ipv6: format!("Xoay vòng {} IPv6", effective_ips.len()),
            formatted: fmt_line(actual_port),
        });
    } else {
        for (i, &src_ip) in effective_ips.iter().enumerate() {
            let Some(port) = start_port.checked_add(i as u16) else { break };
            let listener = match TcpListener::bind((bind_host.as_str(), port)).await {
                Ok(l) => l,
                Err(_) => continue,
            };
            crate::api::no_inherit(&listener);
            let actual_port = listener.local_addr()?.port();
            let auth = auth_expected.clone();
            tasks.push(tokio::spawn(async move {
                loop {
                    let Ok((conn, _)) = listener.accept().await else { break };
                    let auth = auth.clone();
                    tokio::spawn(async move {
                        let _ = handle_http_proxy(conn, src_ip, auth.as_deref().map(|s| s.as_str())).await;
                    });
                }
            }));
            items.push(Ipv6ProxyItem {
                host: display_host.clone(),
                port: actual_port,
                username: username.clone(),
                password: password.clone(),
                ipv6: src_ip.to_string(),
                formatted: fmt_line(actual_port),
            });
        }
    }

    if tasks.is_empty() {
        anyhow::bail!("không mở được cổng nào từ {start_port} — hãy thử đổi cổng bắt đầu khác");
    }

    let status = Ipv6ProxyStatus {
        running: true,
        mode: if rotating { "rotating".into() } else { "dedicated".into() },
        bind_host,
        start_port,
        port_count: items.len(),
        ip_count: effective_ips.len(),
        username,
        password,
        items,
    };
    let mut g = proxy_pool().lock().unwrap_or_else(|e| e.into_inner());
    *g = Some(RunningProxyPool {
        status: status.clone(),
        tasks,
    });
    Ok(status)
}

async fn connect_via_ipv6(host: &str, port: u16, src_ip: Ipv6Addr) -> Result<TcpStream> {
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
        .await
        .with_context(|| format!("DNS lookup {host}:{port}"))?
        .collect();
    // Prefer IPv6 targets bound to our generated `src_ip`!
    for addr in addrs.iter().copied().filter(|a| a.is_ipv6()) {
        if let Ok(sock) = TcpSocket::new_v6() {
            let local = SocketAddr::V6(SocketAddrV6::new(src_ip, 0, 0, 0));
            if sock.bind(local).is_ok() {
                if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(12), sock.connect(addr)).await {
                    return Ok(stream);
                }
            }
        }
    }
    // Fallback to IPv4 if destination domain has no AAAA record (so IPv4-only sites still load).
    for addr in addrs.iter().copied().filter(|a| a.is_ipv4()) {
        if let Ok(Ok(stream)) = tokio::time::timeout(Duration::from_secs(12), TcpStream::connect(addr)).await {
            return Ok(stream);
        }
    }
    anyhow::bail!("không kết nối được tới {host}:{port} qua IPv6 {src_ip}")
}

async fn handle_http_proxy(mut client: TcpStream, src_ip: Ipv6Addr, auth_expected: Option<&str>) -> Result<()> {
    let mut buf = Vec::with_capacity(4096);
    let mut tmp = [0u8; 2048];
    let header_end = loop {
        let n = tokio::time::timeout(Duration::from_secs(15), client.read(&mut tmp))
            .await
            .context("read timeout")??;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        if buf.len() > 32 * 1024 {
            return Ok(());
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]);
    let mut lines = head.split("\r\n");
    let first_line = lines.next().unwrap_or("");
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let target = parts.next().unwrap_or("");
    let version = parts.next().unwrap_or("HTTP/1.1");

    if let Some(expected) = auth_expected {
        let supplied = lines
            .clone()
            .find_map(|l| {
                let (k, v) = l.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("proxy-authorization") {
                    Some(v.trim())
                } else {
                    None
                }
            });
        if supplied != Some(expected) {
            let _ = client
                .write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\nProxy-Authenticate: Basic realm=\"Hir-Login IPv6\"\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }
    }

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        match connect_via_ipv6(&host, port, src_ip).await {
            Ok(mut upstream) => {
                client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;
                if buf.len() > header_end {
                    upstream.write_all(&buf[header_end..]).await?;
                }
                let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
            }
            Err(_) => {
                let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
            }
        }
        return Ok(());
    }

    // Plain HTTP proxy request (GET http://host/path HTTP/1.1)
    let parsed = url::Url::parse(target).context("parse proxy target url")?;
    let host = parsed.host_str().context("missing host")?.to_string();
    let port = parsed.port_or_known_default().unwrap_or(80);
    let path_and_q = match parsed.query() {
        Some(q) => format!("{}?{q}", parsed.path()),
        None => parsed.path().to_string(),
    };
    let mut rebuilt = format!("{method} {path_and_q} {version}\r\n");
    for line in lines {
        if line.is_empty() {
            continue;
        }
        if let Some((k, _)) = line.split_once(':') {
            if k.trim().eq_ignore_ascii_case("proxy-authorization")
                || k.trim().eq_ignore_ascii_case("proxy-connection")
            {
                continue;
            }
        }
        rebuilt.push_str(line);
        rebuilt.push_str("\r\n");
    }
    rebuilt.push_str("\r\n");

    match connect_via_ipv6(&host, port, src_ip).await {
        Ok(mut upstream) => {
            upstream.write_all(rebuilt.as_bytes()).await?;
            if buf.len() > header_end {
                upstream.write_all(&buf[header_end..]).await?;
            }
            let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
        }
        Err(_) => {
            let _ = client.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n").await;
        }
    }
    Ok(())
}

fn split_host_port(s: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(rest) = s.strip_prefix('[') {
        let (host, after) = rest.split_once(']').context("bad ipv6 host")?;
        let port = after
            .strip_prefix(':')
            .and_then(|p| p.parse::<u16>().ok())
            .unwrap_or(default_port);
        return Ok((host.to_string(), port));
    }
    if let Some((h, p)) = s.rsplit_once(':') {
        if let Ok(port) = p.parse::<u16>() {
            return Ok((h.to_string(), port));
        }
    }
    Ok((s.to_string(), default_port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_unique_ipv6_inside_prefix() {
        let (pref, plen, ips) = generate_addresses("2402:800:61c5:a1b2::/64", 64, 50).unwrap();
        assert_eq!(pref, "2402:800:61c5:a1b2::/64");
        assert_eq!(plen, 64);
        assert_eq!(ips.len(), 50);
        let uniq: HashSet<&String> = ips.iter().collect();
        assert_eq!(uniq.len(), 50);
        for s in &ips {
            let ip: Ipv6Addr = s.parse().unwrap();
            assert_eq!(ip.segments()[0..4], [0x2402, 0x0800, 0x61c5, 0xa1b2]);
        }
    }
}
