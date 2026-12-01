//! Optional team profile sync against a self-hosted server (see
//! `sync-server/` at the repo root). Off unless Settings has a server_url +
//! token configured; every public function is then a no-op that returns Ok
//! immediately, so a profile launches exactly as before this module existed.
//!
//! Model: a profile is a lock plus a zip bundle of the same account-carrying
//! files `trash.rs` keeps (cookies, logins, storage — not cache). Starting a
//! profile locks it on the server and pulls the latest bundle down over the
//! local copy; closing it pushes the local copy up and releases the lock. The
//! server refuses a lock already held by another device, so two machines can
//! never run the same profile at once.

use crate::{cookies, settings, store, trash};
use anyhow::{Context, Result};
use settings::SyncConfig;
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::time::Duration;

// ---- the sync log ----
//
// What the sync did, in a file a person can read. A packaged app has no console, so a sync that
// quietly restored nothing (a login that did not come across, say) left no trace anywhere.

/// `sync.log` beside the settings. Kept short: past 400 KB the older half goes.
fn sync_log_path() -> Option<std::path::PathBuf> {
    store::user_files_root().ok().map(|r| r.join("sync.log"))
}

fn sync_log(line: &str) {
    eprintln!("[sync] {line}");
    let Some(path) = sync_log_path() else { return };
    static LOCK: Mutex<()> = Mutex::new(());
    let _g = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if fs::metadata(&path).map(|m| m.len() > 400_000).unwrap_or(false) {
        if let Ok(text) = fs::read_to_string(&path) {
            let keep: String = text.chars().skip(text.chars().count() / 2).collect();
            let keep = keep.split_once('\n').map(|(_, rest)| rest.to_string()).unwrap_or(keep);
            let _ = fs::write(&path, keep);
        }
    }
    if let Ok(mut f) = fs::OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "{} {line}", crate::localtime::now_local());
    }
}

/// One line into the sync log from outside this module (the launch timings).
pub(crate) fn log_line(line: &str) {
    sync_log(line);
}

macro_rules! slog {
    ($($arg:tt)*) => { sync_log(&format!($($arg)*)) };
}

/// The last `lines` lines of the sync log, newest last. Empty when nothing was logged yet.
pub fn log_tail(lines: usize) -> String {
    let Some(path) = sync_log_path() else { return String::new() };
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

// ---- activity + state ----

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

fn busy_map() -> &'static Mutex<HashMap<String, &'static str>> {
    static M: OnceLock<Mutex<HashMap<String, &'static str>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Bumped whenever a background pull changed a local profile, so the UI knows
/// to reload its list without being told which one.
static GENERATION: AtomicU64 = AtomicU64::new(0);

/// Marks a profile as mid-sync for as long as it lives; the UI shows "syncing".
struct BusyGuard(String);
impl Drop for BusyGuard {
    fn drop(&mut self) {
        if let Ok(mut m) = busy_map().lock() {
            m.remove(&self.0);
        }
        notify_working();
    }
}

/// How many profiles are being synced or saved right now: what must not be cut short by quitting
/// the app or shutting the computer down.
pub fn working() -> usize {
    working_ids().len()
}

/// The profiles being synced or saved: one profile counted once, however many ways it is busy (a
/// profile whose browser has just closed is "closing" and, while its upload runs, "pushing" too —
/// counting both made one profile look like two).
fn working_ids() -> std::collections::HashSet<String> {
    // Only what is being SENT to the team counts: that is what an app quit or a computer switched
    // off would cut short. A profile being brought down from the team (a colleague changed it, a
    // round after the computer was switched on) is not — it showed "syncing" boxes at random and
    // asked people to wait for something that costs nothing to interrupt.
    let mut ids: std::collections::HashSet<String> = busy_map()
        .lock()
        .map(|m| m.iter().filter(|(_, phase)| **phase == "push").map(|(id, _)| id.clone()).collect())
        .unwrap_or_default();
    ids.extend(crate::process::closing_ids());
    ids
}

/// Tells the window (a banner that says to wait) and the system (a computer that is being shut
/// down is asked to wait) how much is still being saved.
pub fn notify_working() {
    let n = working();
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("sync:working", n);
    }
    crate::shutdown_guard::update(n);
}

fn try_begin(id: &str, phase: &'static str) -> Option<BusyGuard> {
    let mut m = busy_map().lock().ok()?;
    if m.contains_key(id) {
        return None;
    }
    m.insert(id.to_string(), phase);
    drop(m);
    notify_working();
    Some(BusyGuard(id.to_string()))
}

/// For the launch/close paths: waits (bounded) for a background pass that is
/// already working on this profile instead of failing the user's click.
async fn begin_wait(id: &str, phase: &'static str) -> BusyGuard {
    for _ in 0..120 {
        if let Some(g) = try_begin(id, phase) {
            return g;
        }
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    if let Ok(mut m) = busy_map().lock() {
        m.insert(id.to_string(), phase);
    }
    notify_working();
    BusyGuard(id.to_string())
}

/// A profile another machine has open, or is saving, as the team reported it a moment ago.
#[derive(Clone, serde::Serialize)]
pub struct ElsewhereLock {
    pub id: String,
    /// The member — the machine's name tells a team nothing.
    pub by: String,
    /// True once their browser has closed and the result is on its way up.
    pub saving: bool,
}

fn elsewhere() -> &'static Mutex<Vec<ElsewhereLock>> {
    static M: OnceLock<Mutex<Vec<ElsewhereLock>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(Vec::new()))
}

#[derive(serde::Serialize)]
pub struct SyncActivity {
    /// Profiles being synced or saved on this machine (a profile whose browser has just closed is
    /// among them until its close has reached the team).
    pub busy: Vec<String>,
    pub generation: u64,
    /// Profiles open — or being saved — on another machine.
    pub elsewhere: Vec<ElsewhereLock>,
}

pub fn activity() -> SyncActivity {
    let mut busy: Vec<String> = busy_map()
        .lock()
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    for id in crate::process::closing_ids() {
        if !busy.contains(&id) {
            busy.push(id);
        }
    }
    let elsewhere = elsewhere().lock().map(|v| v.clone()).unwrap_or_default();
    SyncActivity { busy, generation: GENERATION.load(Ordering::Relaxed), elsewhere }
}

/// What a background pass is doing with this profile right now: "push" (sending it up — its close,
/// or an edit), "pull" (bringing the team's newer copy down), or none.
pub fn busy_phase(profile_id: &str) -> Option<&'static str> {
    busy_map().lock().ok().and_then(|m| m.get(profile_id).copied())
}

/// How this machine's last close of a profile went with the team, for the local API:
/// "none" (no team sync here), "pending" (its close is still being saved), "failed" (the last
/// close never reached the server — the next close sends it again) or "ok".
pub fn close_sync_state(profile_id: &str) -> &'static str {
    CloseSync::now().of(profile_id)
}

/// The facts `close_sync_state` needs, read once — a profile list asks for every profile.
pub struct CloseSync {
    team: bool,
    busy: std::collections::HashSet<String>,
    failed: std::collections::HashSet<String>,
}

impl CloseSync {
    pub fn now() -> Self {
        let team = matches!(active_config(), Ok(Some(_)));
        let mut busy: std::collections::HashSet<String> =
            busy_map().lock().map(|m| m.keys().cloned().collect()).unwrap_or_default();
        busy.extend(crate::process::closing_ids());
        let failed = if team { load_state().pending } else { Default::default() };
        CloseSync { team, busy, failed }
    }

    pub fn of(&self, profile_id: &str) -> &'static str {
        if !self.team {
            "none"
        } else if self.busy.contains(profile_id) {
            "pending"
        } else if self.failed.contains(profile_id) {
            "failed"
        } else {
            "ok"
        }
    }
}

/// Asks the team who has which profile open, every few seconds, so a profile another machine has
/// open (or is still saving) shows as such here and its start button is not offered. A light
/// request: only the held profiles come back.
pub async fn watch_locks() {
    loop {
        tokio::time::sleep(Duration::from_secs(4)).await;
        let Ok(Some((cfg, base, token))) = active_config() else {
            if let Ok(mut v) = elsewhere().lock() { v.clear(); }
            continue;
        };
        let me = device_name(&cfg);
        let Ok(resp) = client().get(format!("{base}/locks")).bearer_auth(&token).timeout(Duration::from_secs(10)).send().await else { continue };
        if resp.status().as_u16() == 401 { kicked_out(); continue; }
        if !resp.status().is_success() { continue; } // an older server has no such list: nothing is shown, nothing breaks
        #[derive(serde::Deserialize)]
        struct Row { id: String, holder: Option<String>, by: Option<String>, phase: Option<String> }
        #[derive(serde::Deserialize)]
        struct Resp { locks: Vec<Row> }
        let Ok(body) = resp.json::<Resp>().await else { continue };
        let rows: Vec<ElsewhereLock> = body.locks.into_iter()
            .filter(|r| r.holder.as_deref() != Some(me.as_str()))
            .map(|r| ElsewhereLock {
                id: r.id,
                by: r.by.filter(|s| !s.is_empty()).or(r.holder).unwrap_or_else(|| "?".into()),
                saving: r.phase.as_deref() == Some("saving"),
            })
            .collect();
        if let Ok(mut v) = elsewhere().lock() { *v = rows; }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct StateItem {
    /// The server's `updatedAt` for this profile when we last matched it.
    remote: String,
    /// Unix seconds of that moment; a local edit newer than this is unsynced.
    at: u64,
    /// The same moment in milliseconds (0 in state written by an older build). Whole seconds
    /// cannot tell "changed just after the sync" from "unchanged since it".
    #[serde(default)]
    at_ms: u64,
    /// Signature of the bound proxy then; a different one now is an unsynced change.
    #[serde(default)]
    proxy: String,
    /// What the login was restored by when this was recorded (`SYNC_FMT`; 0 from an older build).
    /// Only a copy restored the current way may skip the download on the next open: one restored
    /// by an earlier build may have the login in the wrong place or sealed with the wrong key, and
    /// "nothing new on the server" would keep it that way.
    #[serde(default)]
    fmt: u32,
}

/// Bumped whenever the way a login is restored changes in a way old copies need to be redone.
const SYNC_FMT: u32 = 2;

#[derive(Default, serde::Serialize, serde::Deserialize)]
struct SyncState {
    #[serde(default)]
    items: HashMap<String, StateItem>,
    /// Profiles whose last close did not reach the server. This machine holds
    /// the newest copy (a fresh login, for one) that the server does not have,
    /// so the next open must not pull the server's older copy over it.
    #[serde(default)]
    pending: std::collections::HashSet<String>,
    /// Profiles whose configuration/OS was edited locally on this machine and
    /// has not yet been uploaded to the team server. `checkout` pushes these
    /// edits instead of letting the server's stale bundle overwrite them.
    #[serde(default)]
    edited: std::collections::HashSet<String>,
    /// Proxies that arrived with a team profile (their logins travel inside the bundle). Removed
    /// with the profiles when this machine leaves the team or is removed from it.
    #[serde(default)]
    team_proxies: std::collections::HashSet<String>,
    /// Profiles that CAME FROM the team — arrived by a download onto a machine that did not have
    /// them. Only these are the team's to take back when this machine leaves or is removed; a
    /// profile that was on the machine before it joined (or that its person made) stays, with
    /// its folder, even though it was uploaded too.
    #[serde(default)]
    pulled: std::collections::HashSet<String>,
    /// Whether `pulled` is complete: true for a machine that joined with this recorded from the
    /// start. A machine that joined before it was recorded cannot tell its own profiles from the
    /// team's, and leaves with the old rule (everything that synced goes) unless its person
    /// chooses to keep them all.
    #[serde(default)]
    tracked: bool,
}

fn state_lock() -> &'static Mutex<()> {
    static M: OnceLock<Mutex<()>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(()))
}

fn state_path() -> Result<std::path::PathBuf> {
    Ok(store::user_files_root()?.join("sync-state.json"))
}

fn load_state() -> SyncState {
    state_path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|b| serde_json::from_str(&b).ok())
        .unwrap_or_default()
}

fn update_state(f: impl FnOnce(&mut SyncState)) {
    let _g = state_lock().lock().unwrap_or_else(|e| e.into_inner());
    let mut st = load_state();
    f(&mut st);
    if let (Ok(p), Ok(body)) = (state_path(), serde_json::to_string_pretty(&st)) {
        let tmp = p.with_extension("json.tmp");
        if fs::write(&tmp, body).is_ok() {
            let _ = fs::rename(&tmp, &p);
        }
    }
}

fn unix_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Marks `id` as having a local configuration/OS edit that must be pushed to
/// the team server (and never clobbered by a stale server bundle on open).
pub fn note_local_edit(id: &str) {
    update_state(|st| {
        st.edited.insert(id.to_string());
    });
    kick();
}

fn is_permission_denied(e: &anyhow::Error) -> bool {
    let s = format!("{e:#}");
    s.contains("permission denied:") || s.contains("403")
}

/// Immediately uploads a locally edited profile to the team server (used right
/// after OS switch / editor save so opening it a second later never races the
/// background sync loop). Returns:
/// - `Ok(true)` if uploaded to the server
/// - `Ok(false)` if Team Sync is off, personal profile, locked elsewhere, or server offline
/// - `Err(...)` if the server explicitly rejected the edit for lack of permission (403),
///   after restoring the server's authoritative copy locally so the UI stays honest.
pub async fn push_edited_now(id: &str) -> Result<bool> {
    let Some((cfg, base, token)) = active_config()? else {
        update_state(|st| { st.edited.remove(id); });
        return Ok(false);
    };
    if stays_personal(&base, &token, id).await {
        update_state(|st| { st.edited.remove(id); });
        return Ok(false);
    }
    if crate::process::Tracker::shared().is_running(id) {
        return Ok(false);
    }
    let _busy = begin_wait(id, "push").await;
    let holder = device_name(&cfg);
    match push_profile(&base, &token, &holder, id).await {
        Ok(true) => {
            update_state(|st| {
                st.edited.remove(id);
                st.pending.remove(id);
            });
            mark_synced(id).await;
            GENERATION.fetch_add(1, Ordering::Relaxed);
            Ok(true)
        }
        Ok(false) => Ok(false),
        Err(e) if is_permission_denied(&e) => {
            slog!("push_edited_now {id}: rejected by server ({e:#}) — reverting to team copy");
            update_state(|st| { st.edited.remove(id); });
            let _ = pull_profile(&base, &token, id).await;
            GENERATION.fetch_add(1, Ordering::Relaxed);
            anyhow::bail!("Tài khoản của bạn không có quyền sửa cấu hình / đổi hệ điều hành profile của nhóm (chỉ Quản trị hoặc Quản lý nhóm mới đổi được).");
        }
        Err(e) if server_unreachable(&e) => {
            note_server_down();
            slog!("push_edited_now {id}: server unreachable ({e:#}) — kept locally, will sync when back");
            Ok(false)
        }
        Err(e) => {
            slog!("push_edited_now {id}: deferred ({e:#})");
            Ok(false)
        }
    }
}

/// Records that this machine now matches what the server holds for `id`.
async fn mark_synced(id: &str) {
    mark_synced_many(&[id.to_string()]).await;
}

/// The same for several profiles with ONE look at the server's list — it was one full list per
/// profile, a request each for a hundred profiles in a round.
async fn mark_synced_many(ids: &[String]) {
    if ids.is_empty() {
        return;
    }
    let Ok(remote) = list_remote().await else { return };
    for id in ids {
        let Some(row) = remote.iter().find(|r| &r.id == id) else { continue };
        if let Some(updated) = row.updated_at.clone() {
            update_state(|st| {
                st.items.insert(id.clone(), StateItem { remote: updated, at: unix_now(), at_ms: unix_now_ms(), proxy: proxy_signature(id), fmt: SYNC_FMT });
            });
        }
    }
}

fn build_client() -> reqwest::Client {
    reqwest::Client::builder()
        // The team server sits on Tailscale (100.x.x.x) or LAN; routing through a system proxy
        // (Clash, VPN, Windows Proxy Settings) breaks every request to it.
        .no_proxy()
        // A server that is switched off or unreachable must fail in seconds, not hold a
        // profile launch for the system's own TCP timeout (more than a minute).
        .connect_timeout(Duration::from_secs(8))
        .timeout(Duration::from_secs(180))
        .pool_idle_timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(8)
        .tcp_keepalive(Duration::from_secs(30))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// The one HTTP client for talking to the team server. It used to be built afresh for every call,
/// so every request opened a socket of its own and closed it, and Windows keeps a closed socket
/// (TIME_WAIT) for minutes: a busy stretch — a round over many profiles, the Folders page, a
/// profile closing — used up the machine's ~16,000 ports, and from then on every call failed with
/// "Only one usage of each socket address is normally permitted" (os error 10048), also for every
/// other program on the PC. One shared client reuses its connections.
fn client() -> reqwest::Client {
    // Under test each case runs on a runtime of its own, which a shared pool's connections
    // would outlive.
    #[cfg(test)]
    {
        build_client()
    }
    #[cfg(not(test))]
    {
        static C: OnceLock<reqwest::Client> = OnceLock::new();
        C.get_or_init(build_client).clone()
    }
}

/// None when sync isn't configured — every caller treats that as "do nothing".
fn active_config() -> Result<Option<(SyncConfig, String, String)>> {
    let cfg = settings::load()?.sync;
    if !cfg.enabled {
        return Ok(None);
    }
    let (Some(base), Some(token)) = (cfg.server_url.clone(), cfg.token.clone()) else {
        return Ok(None);
    };
    let base = base.trim_end_matches('/').to_string();
    if base.is_empty() || token.is_empty() {
        return Ok(None);
    }
    Ok(Some((cfg, base, token)))
}

/// Who has a profile open, as the server's refusal names them: the member (a person the team
/// knows), not the machine they sit at. Older servers only send the machine's name.
fn who_has_it(body: &serde_json::Value) -> String {
    let text = |k: &str| body.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
    text("by").or_else(|| text("holder")).unwrap_or_else(|| "another member".into())
}

/// The refusal to open a profile somebody else has open. The UI turns it into a sentence in the
/// chosen language (see `errorText.ts`); it names the member, and says so when it is the same
/// member on another machine.
fn in_use_message(body: &serde_json::Value) -> String {
    let saving = body.get("phase").and_then(|v| v.as_str()) == Some("saving");
    if body.get("self").and_then(|v| v.as_bool()) == Some(true) {
        return if saving {
            "this profile is being saved by you on another machine — try again in a moment".into()
        } else {
            "this profile is in use by you on another machine — try again once you close it".into()
        };
    }
    if saving {
        return format!("this profile is being saved by {} — try again in a moment", who_has_it(body));
    }
    format!("this profile is in use by {} — try again once they close it", who_has_it(body))
}

/// What the team server said no to, as a message the UI can translate.
async fn denied(resp: reqwest::Response, what: &str) -> anyhow::Error {
    let code = resp.status().as_u16();
    // Whatever the request was, a 401 means this machine's token is no longer valid. Opening a
    // profile (the lock request) used to take that for an ordinary failure, so a removed member
    // only found out at the next background round.
    if code == 401 {
        kicked_out();
    }
    let body = resp.json::<serde_json::Value>().await.ok();
    let text = |k: &str| body.as_ref()
        .and_then(|v| v.get(k).and_then(|r| r.as_str().map(String::from)))
        .unwrap_or_default();
    let (reason, error) = (text("reason"), text("error"));
    match (code, reason.as_str()) {
        (404, _) => anyhow::anyhow!("permission denied: no access to this profile"),
        (403, _) if error.contains("hold the lock") => anyhow::anyhow!("you do not hold the lock for this profile"),
        (403, "edit") => anyhow::anyhow!("permission denied: you may use this profile but not change its settings"),
        (403, "add") => anyhow::anyhow!("permission denied: only an admin or manager can add"),
        (403, "move") => anyhow::anyhow!("permission denied: you may not move this profile to another folder"),
        (403, "delete") => anyhow::anyhow!("permission denied: you may not delete this profile"),
        (403, _) => anyhow::anyhow!("permission denied: not allowed"),
        _ => anyhow::anyhow!("sync server rejected the {what}: {code}"),
    }
}

/// The server said 401: this machine's token may no longer be valid — disabled or deleted from
/// above. It is believed only once it holds: the server is asked again, `KICK_REFUSALS` times
/// `KICK_GAP` apart, and only refusals come back. A team server that could not read its members for
/// a moment (while it was being updated) once answered 401 to every machine at the same instant,
/// and each of them deleted all of the team's profiles on the spot. Safe to call repeatedly: one
/// check runs at a time.
fn kicked_out() {
    static CHECKING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    use std::sync::atomic::Ordering::SeqCst;
    let Ok(Some((_cfg, base, token))) = active_config() else { return };
    if CHECKING.swap(true, SeqCst) {
        return;
    }
    slog!("the team server refused this machine's token (401) — asking again before treating it as removed from the team");
    tauri::async_runtime::spawn(async move {
        if still_refused(&base, &token).await {
            removed_from_team(&token);
        } else {
            slog!("the team server did not confirm the refusal — nothing was removed");
        }
        CHECKING.store(false, SeqCst);
    });
}

/// Time between the checks of a refusal: a minute (50 ms under test; a debug build may set
/// `HIR_LOGIN_KICK_GAP_MS` for its end-to-end tests).
fn kick_gap() -> Duration {
    #[cfg(test)]
    return Duration::from_millis(50);
    #[cfg(all(not(test), debug_assertions))]
    if let Some(ms) = std::env::var("HIR_LOGIN_KICK_GAP_MS").ok().and_then(|v| v.parse().ok()) {
        return Duration::from_millis(ms);
    }
    #[allow(unreachable_code)]
    Duration::from_secs(60)
}
/// Refusals in a row that mean it (about five minutes apart from the first).
const KICK_REFUSALS: usize = 5;
/// Tries in all: a server that cannot be reached or answers anything else is not a refusal, and
/// after this long without a verdict nothing is removed.
const KICK_TRIES: usize = 30;

/// Whether the server keeps refusing `token`: `KICK_REFUSALS` 401s, and nothing accepted it meanwhile.
async fn still_refused(base: &str, token: &str) -> bool {
    let mut refusals = 0;
    for _ in 0..KICK_TRIES {
        tokio::time::sleep(kick_gap()).await;
        let Ok(resp) = client().get(format!("{base}/me")).bearer_auth(token).timeout(Duration::from_secs(15)).send().await else { continue };
        match resp.status().as_u16() {
            401 => {
                refusals += 1;
                if refusals >= KICK_REFUSALS {
                    return true;
                }
            }
            200..=299 => return false,
            _ => {} // 503 (the server cannot read its members), a proxy error…: no verdict
        }
    }
    false
}

/// This machine was removed from the team: sync off, the token forgotten, and the team's profiles
/// deleted (switching sync off alone left every profile that had been downloaded fully usable on
/// the machine of someone who no longer has any right to it). Not when the token was replaced
/// meanwhile (the person joined again with a new one).
fn removed_from_team(token: &str) {
    let Ok(mut s) = settings::load() else { return };
    if !s.sync.enabled || s.sync.token.as_deref() != Some(token) {
        return;
    }
    s.sync.enabled = false;
    s.sync.server_url = None;
    s.sync.token = None;
    if settings::save(&s).is_err() {
        return;
    }
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("team:kicked-out", ());
    }
    tauri::async_runtime::spawn(async {
        // Kicked out by admin: always remove everything belonging to the team (profiles + proxies).
        let n = wipe_team_data_opts(false, false, true).await;
        slog!("this machine was removed from the team — {n} team profiles were deleted from it");
    });
}

/// Whether this machine may open `id`. A profile that came from a team is opened only while this
/// machine is in that team (or runs the team's server): once it has left, been removed, or had
/// sync switched off in the settings, it is not. Without this check, "no longer a member" changed
/// nothing about the profiles already on the disk.
///
/// This stops the app from opening them; it cannot stop someone who copies files out of a profile
/// folder while they are still a member. Machines that never joined a team are unaffected.
pub fn ensure_access(id: &str) -> Result<()> {
    let Ok(s) = settings::load() else { return Ok(()) };
    let hosts_a_team = s.server_host.token.as_deref().is_some_and(|t| !t.trim().is_empty());
    if s.sync.enabled || hosts_a_team {
        return Ok(());
    }
    let st = load_state();
    if st.items.contains_key(id) || st.pending.contains(id) {
        anyhow::bail!("profile này thuộc nhóm, mà máy này không còn kết nối với nhóm nên không mở được — tham gia lại nhóm bằng mã mới để dùng tiếp");
    }
    Ok(())
}

/// Called when sync is switched on for a machine that was not in a team: from now on it records
/// which profiles the team gives it (see `SyncState::pulled`), so that leaving takes those and
/// leaves the machine's own. A machine that already holds team state keeps the old rule.
pub fn note_joined() {
    update_state(|s| {
        if s.items.is_empty() && s.pending.is_empty() {
            s.tracked = true;
            s.pulled.clear();
        }
    });
}

/// Leaves the team and keeps every profile on this machine: they become ordinary local profiles
/// (and the proxies that came with them ordinary proxies). For a person who chooses to keep them,
/// not for a machine that was removed — that one is wiped (`wipe_team_data`).
pub fn forget_team() {
    update_state(|s| {
        s.items.clear();
        s.pending.clear();
        s.team_proxies.clear();
        s.pulled.clear();
        s.tracked = false;
    });
}

/// Deletes from this machine every profile that came from (or went to) the team, with its browser
/// data, its copy in the trash, and the proxies that arrived with them; stops any of them that is
/// running first; forgets the sync state. Local-only profiles are left alone. Returns how many
/// profiles were deleted. Nothing is reported to the server — it already has them.
pub async fn wipe_team_data() -> usize {
    wipe_team_data_opts(false, false, false).await
}

/// Voluntary leave can keep profiles and/or proxies (`keep_profiles`, `keep_proxies`); being kicked
/// out (`kicked = true`) always wipes every synced profile and every proxy brought in or used by
/// those profiles.
pub async fn wipe_team_data_opts(keep_profiles: bool, keep_proxies: bool, kicked: bool) -> usize {
    let st = load_state();
    // What came from the team goes; what was here before it joined, or was made here, stays. A
    // machine that joined before that was recorded — or a machine kicked out of the team — wipes
    // everything that synced with the team.
    let mut ids: Vec<String> = if st.tracked && !kicked {
        st.pulled.iter().cloned().collect()
    } else {
        let mut all: Vec<String> = st.items.keys().cloned().collect();
        all.extend(st.pulled.iter().cloned());
        all.extend(st.pending.iter().cloned());
        all
    };
    ids.sort();
    ids.dedup();
    let mut proxies_to_wipe: std::collections::HashSet<String> = st.team_proxies.clone();
    let mut gone = 0;
    if !keep_profiles {
        for id in &ids {
            if crate::process::Tracker::shared().is_running(id) {
                let _ = crate::process::Tracker::shared().kill(id).await;
                #[cfg(feature = "automation")]
                crate::cdp::detach(id);
            }
            if let Ok(raw) = crate::profile::load_raw(id) {
                if kicked {
                    if let Some(pid) = raw.meta.proxy_id {
                        proxies_to_wipe.insert(pid);
                    }
                }
                let _ = crate::profile::delete(id);
                let _ = trash::purge(id);
                gone += 1;
            } else {
                let _ = crate::profile::delete(id);
                let _ = trash::purge(id);
            }
        }
    }
    if !keep_proxies {
        // When kicked, never delete a proxy that is still bound to a surviving local-only profile.
        let still_used: std::collections::HashSet<String> = crate::profile::list_all()
            .unwrap_or_default()
            .into_iter()
            .filter_map(|p| p.proxy_id)
            .collect();
        for pid in &proxies_to_wipe {
            if !still_used.contains(pid) {
                let _ = crate::proxy::delete(pid);
            }
        }
    }
    update_state(|s| {
        s.items.clear();
        s.pending.clear();
        s.team_proxies.clear();
        s.pulled.clear();
        s.tracked = false;
    });
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("team:wiped", gone);
    }
    crate::notify_store_changed("profiles");
    crate::notify_store_changed("proxies");
    gone
}

/// A call to the team server's member/permission API with this machine's token.
pub async fn admin_call(method: &str, path: &str, body: Option<serde_json::Value>) -> Result<serde_json::Value> {
    let Some((_cfg, base, token)) = active_config()? else { anyhow::bail!("sync is not enabled") };
    let c = client();
    let url = format!("{base}{path}");
    // A machine that hosts the team's server and syncs to itself calls its own server, which is
    // started a moment after the app opens: a call in that moment is refused ("os error 10061")
    // for no reason that waiting does not cure.
    let hosts_itself = crate::settings::load()
        .map(|s| s.server_host.enabled && s.sync.token.as_deref().is_some_and(|t| !t.is_empty()) && s.sync.token == s.server_host.token)
        .unwrap_or(false);
    let mut waited = 0u32;
    let resp = loop {
        let mut req = match method { "PUT" => c.put(&url), "POST" => c.post(&url), _ => c.get(&url) }.bearer_auth(&token);
        if let Some(b) = &body { req = req.json(b); }
        match req.send().await {
            Ok(r) => break r,
            Err(e) if hosts_itself && e.is_connect() && waited < 15 => {
                waited += 1;
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
            }
            Err(e) => return Err(anyhow::Error::new(e).context("contact sync server")),
        }
    };
    if resp.status().as_u16() == 401 { kicked_out(); anyhow::bail!("sync server rejected the request: 401"); }
    if resp.status().as_u16() == 403 {
        let reason = resp.json::<serde_json::Value>().await.ok()
            .and_then(|v| v.get("reason").and_then(|r| r.as_str().map(String::from))).unwrap_or_default();
        if reason == "folder-owner" { anyhow::bail!("permission denied: folder made by someone above"); }
        // An admin trying to rank a peer admin IS "the admin" — the generic
        // "only the admin can manage members" text below would tell them the
        // opposite of what's actually true and send them looking in the wrong
        // place. Only the server's own token may do this.
        if reason == "admin-rank" { anyhow::bail!("permission denied: only the server token can change another admin's rank"); }
        if reason == "self-rotate" { anyhow::bail!("cannot rotate your own token"); }
        anyhow::bail!("permission denied: only the admin can manage members");
    }
    if !resp.status().is_success() {
        let status = resp.status();
        // Validation errors (duplicate name, missing field, …) carry a specific
        // reason in the body — without it every one of them collapsed into the
        // same generic "server rejected the request, try again later", which
        // is actively wrong advice for something that will never succeed by
        // retrying (e.g. two members can't share a name).
        let msg = resp.json::<serde_json::Value>().await.ok()
            .and_then(|v| v.get("error").and_then(|e| e.as_str().map(String::from)))
            .filter(|m| !m.is_empty());
        match msg {
            Some(m) => anyhow::bail!("sync server rejected the request: {status} — {m}"),
            None => anyhow::bail!("sync server rejected the request: {status}"),
        }
    }
    Ok(resp.json().await.unwrap_or(serde_json::Value::Null))
}

/// Profiles whose last close has not reached the team server yet.
pub(crate) fn pending_count() -> usize {
    load_state().pending.len()
}

pub(crate) fn device_name(cfg: &SyncConfig) -> String {
    if let Some(n) = cfg.device_name.as_deref().filter(|s| !s.trim().is_empty()) {
        return n.to_string();
    }
    let mut cmd = std::process::Command::new("hostname");
    // This runs on every checkout/checkin — i.e. every profile open/close, for
    // anyone on the team, not just an admin doing something occasional. Missing
    // this flag here specifically is what a member kept seeing as a console
    // flashing "thỉnh thoảng" (on ordinary use, not admin actions).
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
    }
    cmd.output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "unknown-device".into())
}

/// What travels between machines besides `trash::KEEP` (the account data a
/// restored-from-trash profile needs): the open tabs and the history-adjacent
/// state, so a profile picks up where it was left. Caches, icon DBs, and
/// browser telemetry stay out so bundles stay small and sync fast on HDDs.
const SYNC_EXTRA: &[&str] = &[
    "Default/Sessions",
    "Default/Session Storage",
    "Default/Top Sites",
    "Default/Shortcuts",
    "Default/Account Web Data",
    "Default/Extension Rules",
    "Default/Extension Scripts",
    "Default/WebStorage",
    "Default/Storage",
    // Extensions installed inside the profile and the data they keep.
    "Default/Extensions",
    "Default/Managed Extension Settings",
    "Default/Sync Extension Settings",
    "Default/Local App Settings",
];

/// Entries in `trash::KEEP` that are pure rebuildable icon caches rather than
/// account state — never needed on the sync server.
fn is_sync_excluded_root(rel: &str) -> bool {
    matches!(rel, "Default/Favicons")
}

pub(crate) fn synced_paths() -> impl Iterator<Item = &'static str> {
    trash::KEEP.iter().copied().chain(SYNC_EXTRA.iter().copied())
}

/// Files that are sealed with (or hold) this machine's key: cookies, saved passwords and
/// Local State, where the key itself lives. Sent raw they are noise on another machine —
/// and `Local State` would replace the receiving machine's own key. They travel as
/// re-sealable copies under `portable/` instead (see `cookies::portable_copy`).
const SEALED: &[(&str, &str, cookies::Sealed)] = &[
    ("Default/Network/Cookies", "portable/Cookies", cookies::Sealed::Cookies),
    ("Default/Login Data", "portable/Login Data", cookies::Sealed::Logins),
    ("Default/Login Data For Account", "portable/Login Data For Account", cookies::Sealed::Logins),
];

/// Never sent raw, and never taken raw from a bundle (an older build sent them).
fn is_unportable(rel: &str) -> bool {
    rel == "Local State"
        || rel == "Default/Cookies"
        || SEALED.iter().any(|(path, _, _)| *path == rel)
}

/// What travels as plain files: everything in `synced_paths` that is not sealed
/// and not a pure rebuildable cache.
pub(crate) fn raw_paths() -> impl Iterator<Item = &'static str> {
    synced_paths().filter(|p| !is_unportable(p) && !is_sync_excluded_root(p))
}

/// True for any file or directory path inside `user-data/` (or a bundle zip) that is
/// pure Chromium cache, lock, log, journal, or temp junk — never synced and stripped
/// server-side if sent by an older client.
pub(crate) fn is_sync_junk(rel_path: &str) -> bool {
    let norm = rel_path.replace('\\', "/");
    let sub = norm.strip_prefix("user-data/").unwrap_or(&norm);
    // Excluded top-level junk DBs
    if matches!(
        sub,
        "Default/Favicons"
            | "Default/Favicons-journal"
            | "Default/Network Action Predictor"
            | "Default/Network Action Predictor-journal"
            | "Default/DIPS"
            | "Default/DIPS-wal"
            | "Default/DIPS-shm"
            | "Default/History-journal"
            | "Default/History Provider Cache"
            | "Default/DownloadMetadata"
    ) {
        return true;
    }
    let parts: Vec<&str> = sub.split('/').filter(|s| !s.is_empty()).collect();
    let Some(leaf) = parts.last().copied() else { return false };
    let leaf_lower = leaf.to_ascii_lowercase();
    // Lock/log/temp/SQLite journal files
    if matches!(leaf, "LOCK" | "LOG" | "LOG.old" | "CURRENT.bak")
        || leaf_lower.ends_with(".tmp")
        || leaf_lower.ends_with(".temp")
        || leaf_lower.ends_with("-journal")
        || leaf_lower.ends_with("-wal")
        || leaf_lower.ends_with("-shm")
        || leaf_lower.ends_with(".bak")
        || leaf_lower.ends_with(".old")
        || leaf_lower.ends_with(".dmp")
    {
        return true;
    }
    // Any ancestor segment that is a Chromium cache/temp directory (e.g. inside Default/Storage)
    for seg in &parts[..parts.len().saturating_sub(1)] {
        if matches!(
            *seg,
            "Cache"
                | "Code Cache"
                | "GPUCache"
                | "DawnCache"
                | "DawnGraphiteCache"
                | "DawnWebGPUCache"
                | "CacheStorage"
                | "ScriptCache"
                | "ShaderCache"
                | "GrShaderCache"
                | "GraphiteDawnCache"
                | "Media Cache"
                | "Shared Dictionary"
                | "blob_storage"
                | "VideoDecodeStats"
                | "File System"
                | "Crashpad"
                | "BrowserMetrics"
                | "Safe Browsing"
                | "component_crx_cache"
                | "extensions_crx_cache"
                | "Temp"
                | "hir-proxy-ext"
        ) {
            return true;
        }
    }
    false
}

/// The proxy a profile is bound to, if any. It travels inside the bundle so a
/// profile arriving on another machine finds its proxy there too, instead of
/// pointing at an id that machine has never heard of.
fn bound_proxy(id: &str) -> Option<crate::proxy::ProxyEntry> {
    let stored = crate::profile::load_raw(id).ok()?;
    let pid = stored.meta.proxy_id.as_deref()?;
    crate::proxy::get(pid).ok().flatten()
}

/// What "the proxy changed" means for sync: everything but the country tag,
/// which each machine refreshes on its own.
fn proxy_signature(id: &str) -> String {
    match bound_proxy(id) {
        Some(mut p) => {
            p.country.clear();
            serde_json::to_string(&p).unwrap_or_default()
        }
        None => String::new(),
    }
}

/// Zips the same files `trash.rs` archives — profile.json plus the
/// account-carrying subset of user-data, never the cache.
fn build_bundle(id: &str) -> Result<Vec<u8>> {
    let stored = crate::profile::load_raw(id)?;
    let mut buf = std::io::Cursor::new(Vec::new());
    {
        let mut zip = zip::ZipWriter::new(&mut buf);
        // Fast deflate level 1: ~3-5x faster packing than default level 6 with near-identical size,
        // keeping close/upload snappy especially on HDDs.
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Deflated)
            .compression_level(Some(1));
        zip.start_file("profile.json", opts)?;
        zip.write_all(crate::profile::team_json(&stored)?.as_bytes())?;
        // `null` when the profile connects directly, so unbinding syncs too.
        zip.start_file("proxy.json", opts)?;
        zip.write_all(serde_json::to_string(&bound_proxy(id))?.as_bytes())?;

        let udd = store::user_data_root()?.join(id);
        if udd.exists() {
            // A site's own store of what it made (media/video caches in IndexedDB) is a cache,
            // not the login, and made every open and close of that profile a long wait.
            let left_out = oversized_indexeddb(&udd.join(INDEXEDDB));
            if !left_out.is_empty() {
                slog!("{id}: left out of the bundle as a site cache: {}", left_out.iter().map(|(o, n)| format!("{o} ({} MB)", n / 1_000_000)).collect::<Vec<_>>().join(", "));
            }
            let skip: std::collections::HashSet<String> = left_out.iter().map(|(o, _)| o.clone()).collect();
            zip.start_file(LEFT_OUT_FILE, opts)?;
            zip.write_all(serde_json::to_string(&skip.iter().collect::<Vec<_>>())?.as_bytes())?;
            for rel in raw_paths() {
                let src = udd.join(rel);
                if rel == "Default/History" && src.is_file() {
                    // History grows to tens of MB of browsing logs; skip oversized history DBs.
                    if fs::metadata(&src).map(|m| m.len() > MAX_HISTORY_SYNC_BYTES).unwrap_or(false) {
                        continue;
                    }
                }
                if rel == "Default/Sessions" && src.is_dir() {
                    add_recent_sessions(&mut zip, &src, &format!("user-data/{rel}"), opts)?;
                } else if rel == INDEXEDDB && src.is_dir() {
                    if let Ok(rd) = fs::read_dir(&src) {
                        for e in rd.flatten() {
                            let name = e.file_name().to_string_lossy().to_string();
                            if skip.contains(indexeddb_origin(&name)) {
                                continue;
                            }
                            let child = format!("user-data/{rel}/{name}");
                            if e.path().is_dir() {
                                add_dir(&mut zip, &e.path(), &child, opts)?;
                            } else {
                                add_file(&mut zip, &e.path(), &child, opts)?;
                            }
                        }
                    }
                } else if src.is_dir() {
                    add_dir(&mut zip, &src, &format!("user-data/{rel}"), opts)?;
                } else if src.is_file() {
                    add_file(&mut zip, &src, &format!("user-data/{rel}"), opts)?;
                }
            }
            // The login: cookies and saved passwords, as copies another machine can re-seal.
            //
            // What goes up is this machine's login *united with* the one the server gave us at the
            // last pull, the more recent row of each winning. A machine that could not restore the
            // login (or never had it) used to send up a bundle without it, and the server's copy —
            // the one every new machine starts from — lost it for everybody. Now a machine can only
            // add to what the server holds, never take from it.
            for (rel, name, kind) in SEALED {
                let src = if *kind == cookies::Sealed::Cookies { cookies::cookie_db(&udd) } else { udd.join(rel) };
                let local = if src.is_file() {
                    match cookies::portable_copy(&udd, &src, *kind) {
                        Ok((bytes, st)) => {
                            let note = if st.dropped > 0 && st.portable == 0 {
                                " — NONE could be opened with this machine's key, so no login travels"
                            } else {
                                ""
                            };
                            slog!("{id}: {name}: {} rows, {} made portable, {} dropped{note}", st.rows, st.portable, st.dropped);
                            Some(bytes)
                        }
                        Err(e) => {
                            slog!("{id}: could not prepare {rel} for another machine: {e:#}");
                            None
                        }
                    }
                } else {
                    None
                };
                let held = cache_load(id, name);
                let outgoing = match (local, held) {
                    // Cookies go up as this machine left them: one browser's state, whole. United
                    // with the server's copy they were two machines' cookies at once — a device id
                    // (Shopee's SPC_F) from one beside the Local Storage of the other, cookies a
                    // site had deleted come back — which a site that checks them against each
                    // other answers with a logout. Only a machine that has plainly lost the login
                    // (under half the server's long-lived cookies) sends the server's copy back.
                    (Some(mine), Some(theirs)) if *kind == cookies::Sealed::Cookies => {
                        let (m, t) = (long_lived_in(&mine), long_lived_in(&theirs));
                        if m * 2 < t {
                            slog!("{id}: {name}: this machine has {m} long-lived cookies against the server's {t} — it looks logged out, so the server's copy is sent back unchanged");
                            theirs
                        } else {
                            mine
                        }
                    }
                    (Some(mine), Some(theirs)) => match union_portable(&mine, &theirs, *kind) {
                        Ok((united, added)) => {
                            if added > 0 {
                                slog!("{id}: {name}: {added} values the server already had were missing here and were kept in what is sent");
                            }
                            united
                        }
                        Err(e) => {
                            slog!("{id}: {name}: could not unite with the server's copy ({e:#}) — sending this machine's own");
                            mine
                        }
                    },
                    (Some(mine), None) => mine,
                    (None, Some(theirs)) => {
                        slog!("{id}: {name}: this machine has none — the server's copy is sent back unchanged");
                        theirs
                    }
                    (None, None) => continue,
                };
                cache_save(id, name, &outgoing);
                zip.start_file(*name, opts)?;
                zip.write_all(&outgoing)?;
            }
        }
        // The extensions this profile uses travel with it, so it never depends on
        // a shared library on the server: each one is a folder named by its id.
        if let Ok(ext_root) = store::extensions_dir() {
            for ext_id in &stored.meta.extensions {
                let dir = ext_root.join(ext_id);
                if dir.is_dir() {
                    add_dir(&mut zip, &dir, &format!("extensions/{ext_id}"), opts)?;
                }
            }
        }
        zip.finish()?;
    }
    Ok(buf.into_inner())
}

/// Where a profile's IndexedDB lives, as a synced path.
const INDEXEDDB: &str = "Default/IndexedDB";
/// In a bundle: the IndexedDB origins left out of it (a JSON list).
const LEFT_OUT_FILE: &str = "left-out.json";
/// A site's IndexedDB bigger than 15 MB in one profile is a media/asset cache, not a login token.
const INDEXEDDB_ORIGIN_LIMIT: u64 = 15 * 1024 * 1024;
/// Any individual `.indexeddb.blob/` file larger than 4 MB is cached media, never a session token.
pub(crate) const MAX_INDEXEDDB_BLOB_BYTES: u64 = 4 * 1024 * 1024;
/// Skip huge browsing-history DBs (> 4 MB) from team sync bundles.
const MAX_HISTORY_SYNC_BYTES: u64 = 4 * 1024 * 1024;

/// Chrome leaves old `Session_*` and `Tabs_*` snapshots piling up in `Default/Sessions`.
/// Keep only the 2 newest `Session_*` and 2 newest `Tabs_*` files (plus any other tiny non-junk file).
fn add_recent_sessions<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    src: &Path,
    prefix: &str,
    opts: zip::write::SimpleFileOptions,
) -> Result<()> {
    let Ok(rd) = fs::read_dir(src) else { return Ok(()) };
    let mut sessions: Vec<(std::time::SystemTime, String, std::path::PathBuf)> = Vec::new();
    let mut tabs: Vec<(std::time::SystemTime, String, std::path::PathBuf)> = Vec::new();
    let mut others: Vec<(String, std::path::PathBuf)> = Vec::new();
    for e in rd.flatten() {
        let p = e.path();
        if !p.is_file() {
            continue;
        }
        let name = e.file_name().to_string_lossy().to_string();
        let child = format!("{prefix}/{name}");
        if is_sync_junk(&child) {
            continue;
        }
        let mtime = e
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::UNIX_EPOCH);
        if name.starts_with("Session_") {
            sessions.push((mtime, child, p));
        } else if name.starts_with("Tabs_") {
            tabs.push((mtime, child, p));
        } else {
            others.push((child, p));
        }
    }
    sessions.sort_by(|a, b| b.0.cmp(&a.0));
    tabs.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, child, p) in sessions.into_iter().take(2) {
        add_file(zip, &p, &child, opts)?;
    }
    for (_, child, p) in tabs.into_iter().take(2) {
        add_file(zip, &p, &child, opts)?;
    }
    for (child, p) in others {
        add_file(zip, &p, &child, opts)?;
    }
    Ok(())
}

/// The origin an IndexedDB entry belongs to: `https_flow.google.com_0.indexeddb.leveldb` and
/// `….indexeddb.blob` are one site's.
fn indexeddb_origin(name: &str) -> &str {
    name.split(".indexeddb.").next().unwrap_or(name)
}

/// The sites whose IndexedDB (database and stored blobs together) is over the limit, with its size.
fn oversized_indexeddb(dir: &Path) -> Vec<(String, u64)> {
    fn size(p: &Path) -> u64 {
        if p.is_file() {
            return fs::metadata(p).map(|m| m.len()).unwrap_or(0);
        }
        fs::read_dir(p).map(|rd| rd.flatten().map(|e| size(&e.path())).sum()).unwrap_or(0)
    }
    let mut by_origin: HashMap<String, u64> = HashMap::new();
    if let Ok(rd) = fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            *by_origin.entry(indexeddb_origin(&name).to_string()).or_default() += size(&e.path());
        }
    }
    let mut big: Vec<(String, u64)> = by_origin.into_iter().filter(|(_, n)| *n > INDEXEDDB_ORIGIN_LIMIT).collect();
    big.sort();
    big
}

/// Files that are compressed already (pictures, video, fonts, archives, LevelDB Snappy tables,
/// site blobs): deflating them again costs CPU/time and saves almost nothing.
fn is_precompressed(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains(".indexeddb.blob/")
        || [
            ".png", ".jpg", ".jpeg", ".webp", ".avif", ".gif", ".mp4", ".webm", ".mkv", ".mov",
            ".mp3", ".woff", ".woff2", ".zip", ".crx", ".gz", ".br", ".wasm", ".ldb", ".sst",
            ".pak", ".pdf",
        ]
        .iter()
        .any(|ext| lower.ends_with(ext))
}

fn add_file<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    src: &Path,
    name: &str,
    opts: zip::write::SimpleFileOptions,
) -> Result<()> {
    if is_sync_junk(name) {
        return Ok(());
    }
    let lower = name.to_ascii_lowercase();
    if lower.contains(".indexeddb.blob/")
        && fs::metadata(src).map(|m| m.len() > MAX_INDEXEDDB_BLOB_BYTES).unwrap_or(false)
    {
        return Ok(());
    }
    let Ok(bytes) = fs::read(src) else { return Ok(()) };
    let opts = if is_precompressed(name) {
        opts.compression_method(zip::CompressionMethod::Stored)
            .compression_level(None)
    } else {
        opts
    };
    zip.start_file(name, opts)?;
    zip.write_all(&bytes)?;
    Ok(())
}

fn add_dir<W: Write + std::io::Seek>(
    zip: &mut zip::ZipWriter<W>,
    src: &Path,
    prefix: &str,
    opts: zip::write::SimpleFileOptions,
) -> Result<()> {
    if is_sync_junk(&format!("{prefix}/_")) {
        return Ok(());
    }
    let Ok(rd) = fs::read_dir(src) else { return Ok(()) };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let child = format!("{prefix}/{name}");
        match entry.file_type() {
            Ok(t) if t.is_dir() => add_dir(zip, &entry.path(), &child, opts)?,
            Ok(_) => add_file(zip, &entry.path(), &child, opts)?,
            Err(_) => {}
        }
    }
    Ok(())
}

/// Extracts a downloaded bundle over the profile's existing files. Unlike
/// `trash::restore`, this never touches the profile's id or deletes anything
/// local first — a partial remote bundle only overwrites what it contains.
fn apply_bundle(id: &str, bytes: &[u8]) -> Result<()> {
    apply_bundle_with(id, bytes, false)
}

/// `keep_local_session`: take the profile's configuration, proxy and extensions
/// from the bundle but leave this machine's own browser data (logins, cookies,
/// storage) untouched — for a profile whose last close never reached the server.
fn apply_bundle_with(id: &str, bytes: &[u8], keep_local_session: bool) -> Result<()> {
    // A profile this machine did not have is one the team gave it.
    let arrives_new = crate::profile::load_raw(id).is_err();
    let result = apply_bundle_inner(id, bytes, keep_local_session);
    if arrives_new && result.is_ok() {
        update_state(|st| { st.pulled.insert(id.to_string()); });
    }
    result
}

fn apply_bundle_inner(id: &str, bytes: &[u8], keep_local_session: bool) -> Result<()> {
    // The session arrives whole or not at all (see `incoming_login_is_worse`).
    let keep_local_session = keep_local_session || {
        let worse = incoming_login_is_worse(id, bytes);
        if worse {
            update_state(|st| { st.pending.insert(id.to_string()); });
        }
        worse
    };
    let mut zip = zip::ZipArchive::new(std::io::Cursor::new(bytes))?;
    let udd = store::user_data_root()?.join(id);
    fs::create_dir_all(&udd)?;
    // Several of these are databases made of many files (Local Storage,
    // IndexedDB, Session Storage, Sessions). Writing the bundle's files over a
    // local copy mixes two generations of the same database — a stale manifest
    // pointing at the wrong table files — so every path the bundle carries is
    // cleared first and then written whole.
    let mut roots: std::collections::HashSet<&'static str> = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let Ok(f) = zip.by_index(i) else { continue };
        let name = f.name().replace('\\', "/");
        let Some(sub) = name.strip_prefix("user-data/") else { continue };
        if let Some(root) = raw_paths().find(|r| sub == *r || sub.starts_with(&format!("{r}/"))) {
            roots.insert(root);
        }
    }
    if keep_local_session {
        roots.clear();
    }
    // Sites the sending machine left out as caches: this machine's own copy of them stays.
    let left_out: std::collections::HashSet<String> = zip
        .by_name(LEFT_OUT_FILE)
        .ok()
        .and_then(|mut f| {
            let mut buf = String::new();
            f.read_to_string(&mut buf).ok()?;
            serde_json::from_str::<Vec<String>>(&buf).ok()
        })
        .map(|v| v.into_iter().collect())
        .unwrap_or_default();
    for root in roots {
        let p = udd.join(root);
        if root == INDEXEDDB && p.is_dir() && !left_out.is_empty() {
            if let Ok(rd) = fs::read_dir(&p) {
                for e in rd.flatten() {
                    let name = e.file_name().to_string_lossy().to_string();
                    if left_out.contains(indexeddb_origin(&name)) {
                        continue;
                    }
                    if e.path().is_dir() {
                        let _ = fs::remove_dir_all(e.path());
                    } else {
                        let _ = fs::remove_file(e.path());
                    }
                }
            }
            continue;
        }
        if p.is_dir() {
            let _ = fs::remove_dir_all(&p);
        } else if p.is_file() {
            let _ = fs::remove_file(&p);
        }
    }
    // Some(None) = the bundle says "no proxy"; None = an older bundle that says nothing.
    let mut proxy_in_bundle: Option<Option<crate::proxy::ProxyEntry>> = None;
    // When the bundle's proxy binding was last changed by a person (0 = never, or an older build).
    let mut bundle_proxy_at: u64 = 0;
    // Defer the profile JSON write until after proxy.json is read so we do ONE atomic fsync
    // per profile instead of up to 4 separate fsyncs (critical for spinning HDDs).
    let mut pending_profile: Option<crate::profile::StoredProfile> = None;
    // extension id -> (relative path, bytes) of every file the bundle carries for it
    let mut bundled_ext: HashMap<String, Vec<(String, Vec<u8>)>> = HashMap::new();
    // The portable files this bundle carried (cookies, saved passwords), by name.
    let mut saw_portable: Vec<String> = Vec::new();
    // Avoid calling fs::create_dir_all redundantly for every file in the same directory on HDD.
    let mut created_dirs: std::collections::HashSet<std::path::PathBuf> = std::collections::HashSet::new();
    for i in 0..zip.len() {
        let mut f = zip.by_index(i)?;
        let Some(rel) = f.enclosed_name() else { continue };
        let rel_str = rel.to_string_lossy().replace('\\', "/");
        if f.is_dir() {
            continue;
        }
        if let Some(sub) = rel_str.strip_prefix("user-data/") {
            if keep_local_session || is_unportable(sub) || is_sync_junk(sub) {
                continue;
            }
        }
        let mut buf = Vec::with_capacity(f.size() as usize);
        f.read_to_end(&mut buf)?;
        if let Some(rest) = rel_str.strip_prefix("extensions/") {
            if let Some((ext_id, sub)) = rest.split_once('/') {
                if !ext_id.is_empty() && !ext_id.starts_with('.') && !ext_id.contains("..") {
                    bundled_ext.entry(ext_id.to_string()).or_default().push((sub.to_string(), buf));
                }
            }
            continue;
        }
        if rel_str == "proxy.json" {
            if let Ok(p) = serde_json::from_slice::<Option<crate::proxy::ProxyEntry>>(&buf) {
                proxy_in_bundle = Some(p);
            }
            continue;
        }
        if rel_str == "profile.json" {
            if let Ok(remote) = serde_json::from_slice::<crate::profile::StoredProfile>(&buf) {
                let existed = crate::profile::load_raw(id).is_ok();
                let mut local = crate::profile::load_raw(id).unwrap_or(remote.clone());
                local.config = remote.config;
                // How the team organises the profile follows it across machines — the extension
                // list by the newer change: a list set here after the machine that uploaded this
                // bundle last heard of it is not undone by it, and goes up from here.
                match local.meta.extensions_at.cmp(&remote.meta.extensions_at) {
                    std::cmp::Ordering::Less => {
                        local.meta.extensions = remote.meta.extensions.clone();
                        local.meta.extensions_at = remote.meta.extensions_at;
                    }
                    std::cmp::Ordering::Greater => {
                        if local.meta.extensions != remote.meta.extensions {
                            slog!("{id}: the bundle's extension list is older than the one set here — kept this machine's, and it will be sent up");
                            update_state(|st| { st.pending.insert(id.to_string()); });
                        }
                    }
                    std::cmp::Ordering::Equal => {
                        // Neither has been changed since stamps began (or both agree): the union,
                        // so that nothing either list holds is lost.
                        let mut merged = remote.meta.extensions.clone();
                        for e in &local.meta.extensions {
                            if !merged.contains(e) {
                                merged.push(e.clone());
                            }
                        }
                        if merged != remote.meta.extensions {
                            update_state(|st| { st.pending.insert(id.to_string()); });
                        }
                        local.meta.extensions = merged;
                    }
                }
                // An extension removed from the library here does not come back with the team's list.
                let removed = crate::extensions::removed();
                if local.meta.extensions.iter().any(|e| removed.contains(e)) {
                    local.meta.extensions.retain(|e| !removed.contains(e));
                    local.meta.extensions_at = crate::profile::now_ms();
                    slog!("{id}: dropped the extensions removed from the library here — and it will be sent up");
                    update_state(|st| { st.pending.insert(id.to_string()); });
                }
                local.meta.color = remote.meta.color.clone();
                local.meta.android_media = remote.meta.android_media;
                if remote.meta.gpu_preset_id.is_some() {
                    local.meta.gpu_preset_id = remote.meta.gpu_preset_id.clone();
                }
                bundle_proxy_at = remote.meta.proxy_at;
                // The time zone, language and location "auto" came out as travel with the profile:
                // the newer pin wins, so every machine shows the same ones.
                let take_remote_pin = match (&local.meta.pin, &remote.meta.pin) {
                    (None, Some(_)) => true,
                    (Some(l), Some(r)) => r.at > l.at,
                    _ => false,
                };
                if take_remote_pin {
                    local.meta.pin = remote.meta.pin.clone();
                }
                if existed {
                    local.meta.pinned = remote.meta.pinned;
                    local.meta.folder = remote.meta.folder.trim().to_string();
                }
                pending_profile = Some(local);
            }
            continue;
        }
        if let Some((dest, _, kind)) = SEALED.iter().find(|(_, name, _)| *name == rel_str).map(|(d, n, k)| (*d, *n, *k)) {
            // A login travelling as a portable copy: seal it with this machine's key, then put it in place.
            saw_portable.push(rel_str.clone());
            cache_save(id, &rel_str, &buf);
            if !keep_local_session {
                match install_portable(&udd, dest, &buf, kind) {
                    Ok(n) => slog!("{id}: restored {dest}: {n} values sealed for this machine"),
                    Err(e) => slog!("{id}: could not restore {dest}: {e:#}"),
                }
            }
            continue;
        }
        let Some(sub) = rel_str.strip_prefix("user-data/") else { continue };
        let out = udd.join(sub);
        if let Some(parent) = out.parent() {
            if created_dirs.insert(parent.to_path_buf()) {
                fs::create_dir_all(parent)?;
            }
        }
        fs::write(out, buf)?;
    }
    if keep_local_session {
        slog!("{id}: kept this machine's own login (its last close had not reached the server)");
    } else if !saw_portable.iter().any(|n| n == "portable/Cookies") {
        slog!("{id}: this bundle carries no portable cookies — it was made by an older version, or the profile had none — so the login is NOT restored here. Open and close the profile on the machine that is logged in, or use \"Đẩy lại đăng nhập\" there");
    }
    // Apply proxy binding onto `pending_profile` (or load existing if bundle had no profile.json)
    // and flush to disk ONCE instead of 4 separate fsyncs.
    let mut local_to_save = pending_profile;
    let mut skip_proxy_save = false;
    if let Some(proxy) = proxy_in_bundle {
        if local_to_save.is_none() {
            local_to_save = crate::profile::load_raw(id).ok();
        }
        if let Some(local) = local_to_save.as_mut() {
            if local.meta.proxy_at > bundle_proxy_at {
                slog!("{id}: the bundle's proxy binding is older than the one set here — kept this machine's, and it will be sent up");
                update_state(|st| { st.pending.insert(id.to_string()); });
                skip_proxy_save = true;
            } else {
                match proxy {
                    Some(mut p) => {
                        if let Ok(Some(existing)) = crate::proxy::get(&p.id) {
                            p.country = existing.country;
                        }
                        if let Ok(saved) = crate::proxy::upsert(p) {
                            let pid = saved.id.clone();
                            update_state(|st| { st.team_proxies.insert(pid); });
                            local.meta.proxy_id = Some(saved.id);
                        }
                    }
                    None => local.meta.proxy_id = None,
                }
                local.meta.proxy_at = bundle_proxy_at;
            }
        }
    }
    if let Some(mut local) = local_to_save {
        let _ = crate::profile::save_raw_exact(&mut local);
    }
    // Only run the expensive library-wide canonicalize scan when a new/updated extension was
    // actually written to disk (avoids O(N^2) profile reads on HDD during bulk pulls).
    if install_bundled_extensions(bundled_ext) {
        crate::extensions::canonicalize_all();
    }
    if skip_proxy_save {
        return Ok(());
    }
    Ok(())
}

/// Where the portable login the server last gave this machine is kept (see `build_bundle`).
fn cache_file(id: &str, name: &str) -> Option<std::path::PathBuf> {
    let leaf = name.rsplit('/').next().unwrap_or(name);
    store::user_files_root().ok().map(|r| r.join("sync-cache").join(id).join(format!("{leaf}.portable")))
}

fn cache_save(id: &str, name: &str, bytes: &[u8]) {
    if let Some(p) = cache_file(id, name) {
        if let Some(dir) = p.parent() {
            let _ = fs::create_dir_all(dir);
        }
        let tmp = p.with_extension("portable.tmp");
        if fs::write(&tmp, bytes).is_ok() {
            let _ = crate::winfs::rename_replace(&tmp, &p);
        }
    }
}

fn cache_load(id: &str, name: &str) -> Option<Vec<u8>> {
    fs::read(cache_file(id, name)?).ok()
}

/// Writes the profile's login (cookies, saved passwords) into `out` as portable copies, the way a
/// sync bundle carries it: `out/portable/Cookies` and the rest. For a profile exported to a
/// folder — the sealed files themselves open only on the machine that sealed them.
/// Returns how many were written.
pub(crate) fn export_login(udd: &Path, out: &Path) -> Result<usize> {
    let mut n = 0;
    for (rel, name, kind) in SEALED {
        let src = if *kind == cookies::Sealed::Cookies { cookies::cookie_db(udd) } else { udd.join(rel) };
        if !src.is_file() {
            continue;
        }
        let (bytes, _) = cookies::portable_copy(udd, &src, *kind).with_context(|| format!("prepare {rel}"))?;
        let to = out.join(name);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(to, bytes)?;
        n += 1;
    }
    Ok(n)
}

/// Seals the portable login in `dir` (written by `export_login`) with this machine's key and puts
/// it where the browser of the profile at `udd` reads it. Returns how many were installed.
pub(crate) fn import_login(udd: &Path, dir: &Path) -> Result<usize> {
    let mut n = 0;
    for (rel, name, kind) in SEALED {
        let Ok(bytes) = fs::read(dir.join(name)) else { continue };
        install_portable(udd, rel, &bytes, *kind).with_context(|| format!("restore {rel}"))?;
        n += 1;
    }
    Ok(n)
}

/// How many long-lived cookies a cookie database held in memory has (0 when it cannot be read).
fn long_lived_in(bytes: &[u8]) -> i64 {
    let path = std::env::temp_dir().join(format!("hir-count-{}.db", uuid::Uuid::new_v4()));
    if fs::write(&path, bytes).is_err() {
        return 0;
    }
    let n = cookies::long_lived(&path).unwrap_or(0);
    let _ = fs::remove_file(&path);
    n
}

/// Whether a bundle's login should be refused in favour of the one this machine has: it holds
/// under half of this machine's long-lived cookies — what a machine that lost the login sends.
/// The answer covers the whole session (cookies and Local Storage, IndexedDB…), which only make
/// sense together.
fn incoming_login_is_worse(id: &str, bytes: &[u8]) -> bool {
    let Ok(mut zip) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) else { return false };
    let Ok(mut f) = zip.by_name("portable/Cookies") else { return false };
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return false;
    }
    let Ok(udd) = store::user_data_root().map(|r| r.join(id)) else { return false };
    let here = cookies::long_lived(&cookies::cookie_db(&udd)).unwrap_or(0);
    let incoming = long_lived_in(&buf);
    if here > 0 && incoming * 2 < here {
        slog!("{id}: the arriving copy has {incoming} long-lived cookies against this machine's {here} — kept this machine's whole session (cookies and site storage), and it will be sent up");
        return true;
    }
    false
}

/// `mine` with every row of `theirs` that it lacks (or has an older version of) added: the union of
/// two portable logins. Returns the result and how many rows came from `theirs`.
fn union_portable(mine: &[u8], theirs: &[u8], kind: cookies::Sealed) -> Result<(Vec<u8>, usize)> {
    let dir = std::env::temp_dir().join(format!("hir-union-{}", uuid::Uuid::new_v4()));
    fs::create_dir_all(&dir)?;
    let (a, b) = (dir.join("mine.db"), dir.join("theirs.db"));
    let result = (|| -> Result<(Vec<u8>, usize)> {
        fs::write(&a, mine)?;
        fs::write(&b, theirs)?;
        let added = cookies::merge_sealed(&a, &b, kind)?;
        Ok((fs::read(&a)?, added))
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// Seals a portable copy with this machine's key and puts it where the browser expects it.
fn install_portable(udd: &Path, dest_rel: &str, bytes: &[u8], kind: cookies::Sealed) -> Result<usize> {
    // Current engines read cookies from Network/Cookies and from nowhere else. A profile can
    // also carry the old Default/Cookies beside it (a Mac profile had 5 stale rows there and 76
    // live ones in Network/Cookies): writing into whichever file existed first put the restored
    // login where the browser never looks. So it always goes to the live place, and any old file
    // is left exactly as it is.
    let dest = if kind == cookies::Sealed::Cookies {
        udd.join("Default/Network/Cookies")
    } else {
        udd.join(dest_rel)
    };
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = dest.with_extension("hir-incoming");
    fs::write(&tmp, bytes)?;
    // On a Mac: which key the browser here seals with, from what it has written itself, before
    // anything is sealed or dropped on an assumption about it.
    if kind == cookies::Sealed::Cookies && dest.exists() {
        if let Some(note) = cookies::learn_from_db(&dest) {
            slog!("{dest_rel}: {note}");
        }
    }
    let done = cookies::localize_file(udd, &tmp, kind).and_then(|sealed| {
        let here = cookies::row_count(&dest, kind).unwrap_or(0);
        // Can the key this launcher assumes open what this machine's own browser wrote? If not,
        // nothing sealed with it will ever be read here, whatever else is right.
        if let Some((looked, opened)) = cookies::readable_rows(udd, &dest, kind) {
            if looked > 0 {
                let verdict = if opened == 0 {
                    " — NONE of them: the browser here seals with a different key than the one assumed, so a login written by this launcher is never read"
                } else {
                    ""
                };
                slog!("{dest_rel}: of this machine's own {looked} sealed values, {opened} can be opened with the key assumed here{verdict}");
            }
        }
        let swapped = if here > 0 && kind == cookies::Sealed::Cookies {
            // Cookies are taken whole, as the machine that closed the profile last left them, so
            // they match the site storage that arrives with them (a login that would lose to
            // this machine's was refused before anything was touched: `incoming_login_is_worse`).
            slog!("{dest_rel}: this machine's {here} values replaced by the arriving copy, whole");
            Ok(tmp.clone())
        } else if here > 0 {
            // This machine already has saved passwords of its own. They are merged with the incoming ones,
            // not replaced by it: whichever of the two is more recent stays for each cookie, and
            // nothing this machine has is lost. A copy pushed by a machine that had gone logged out
            // can therefore add what was missing and take nothing away.
            let merged = dest.with_extension("hir-merged");
            fs::copy(&dest, &merged)?;
            // Rows here that this machine's key cannot open are dropped first (see `purge_unreadable`).
            match cookies::purge_unreadable(udd, &merged, kind) {
                Ok(0) => {}
                Ok(n) => slog!("{dest_rel}: {n} of this machine's own values could not be opened with the key used here (sealed by another key) and were dropped before merging"),
                Err(e) => slog!("{dest_rel}: could not check this machine's own values: {e:#}"),
            }
            let result = cookies::merge_sealed(&merged, &tmp, kind);
            let _ = fs::remove_file(&tmp);
            match result {
                Ok(changed) => {
                    slog!("{dest_rel}: merged with this machine's own — {changed} of the incoming values were new or newer, the {here} already here were kept where they were as recent");
                    Ok(merged)
                }
                Err(e) => {
                    let _ = fs::remove_file(&merged);
                    Err(e)
                }
            }
        } else {
            Ok(tmp.clone())
        };
        let source = swapped?;
        for suffix in ["-journal", "-wal", "-shm"] {
            let mut o = dest.as_os_str().to_owned();
            o.push(suffix);
            let _ = fs::remove_file(std::path::PathBuf::from(o));
        }
        crate::winfs::rename_replace(&source, &dest).map(|_| sealed).map_err(Into::into)
    });
    if done.is_err() {
        let _ = fs::remove_file(&tmp);
        let _ = fs::remove_file(dest.with_extension("hir-merged"));
    }
    done
}

/// Puts the extensions that came in a bundle into this machine's extension
/// folder. An extension already here with the same files is left alone; a
/// different copy (an updated version) is replaced whole. Returns `true` if any
/// extension was actually installed or updated on disk.
fn install_bundled_extensions(bundled: HashMap<String, Vec<(String, Vec<u8>)>>) -> bool {
    if bundled.is_empty() {
        return false;
    }
    let Ok(root) = store::extensions_dir() else { return false };
    let removed = crate::extensions::removed();
    let mut changed = false;
    for (id, files) in bundled {
        if removed.contains(&id) {
            continue;
        }
        let dst = root.join(&id);
        let wanted: std::collections::BTreeMap<&str, usize> =
            files.iter().map(|(p, b)| (p.as_str(), b.len())).collect();
        let same = dst.is_dir() && {
            let mut have: std::collections::BTreeMap<String, usize> = Default::default();
            fn walk(base: &Path, dir: &Path, out: &mut std::collections::BTreeMap<String, usize>) {
                if let Ok(rd) = fs::read_dir(dir) {
                    for e in rd.flatten() {
                        let p = e.path();
                        if p.is_dir() {
                            walk(base, &p, out);
                        } else if let Ok(m) = e.metadata() {
                            let rel = p.strip_prefix(base).unwrap_or(&p).to_string_lossy().replace('\\', "/");
                            out.insert(rel, m.len() as usize);
                        }
                    }
                }
            }
            walk(&dst, &dst, &mut have);
            have.len() == wanted.len() && have.iter().all(|(k, v)| wanted.get(k.as_str()) == Some(v))
        };
        if same {
            continue;
        }
        // Never let an older copy from another machine replace a newer one here.
        if dst.is_dir() {
            let bundle_version = files
                .iter()
                .filter(|(p, _)| p == "manifest.json" || p.ends_with("/manifest.json"))
                .min_by_key(|(p, _)| p.matches('/').count())
                .and_then(|(_, b)| serde_json::from_slice::<serde_json::Value>(b).ok())
                .and_then(|m| m.get("version").and_then(|v| v.as_str().map(String::from)))
                .unwrap_or_default();
            if crate::extensions::version_lt(&bundle_version, &crate::extensions::version_of(&dst)) {
                continue;
            }
        }
        let tmp = root.join(format!(".incoming-{id}"));
        let _ = fs::remove_dir_all(&tmp);
        let wrote = files.iter().all(|(rel, bytes)| {
            let out = tmp.join(rel);
            out.parent().map_or(true, |p| fs::create_dir_all(p).is_ok()) && fs::write(out, bytes).is_ok()
        });
        if wrote {
            let _ = fs::remove_dir_all(&dst);
            if fs::rename(&tmp, &dst).is_err() {
                let _ = fs::remove_dir_all(&tmp);
            } else {
                changed = true;
            }
        } else {
            let _ = fs::remove_dir_all(&tmp);
        }
    }
    changed
}

/// Takes (or renews) this device's lock on a profile: pushes the expiry out
/// while we still hold it, and re-acquires it if it lapsed or the server
/// forgot it — but never takes it from another device (409).
async fn relock(c: &reqwest::Client, base: &str, token: &str, id: &str, holder: &str) -> Result<()> {
    relock_as(c, base, token, id, holder, None).await
}

/// `phase` = Some("saving") tells the team the browser has closed and the result is on its way up:
/// anyone who asks for the profile in the meantime is told to wait a moment for it.
async fn relock_as(c: &reqwest::Client, base: &str, token: &str, id: &str, holder: &str, phase: Option<&str>) -> Result<()> {
    let mut body = serde_json::json!({ "holder": holder });
    if let Some(p) = phase {
        body["phase"] = serde_json::json!(p);
    }
    let resp = c
        .post(format!("{base}/profiles/{id}/lock"))
        .bearer_auth(token)
        .json(&body)
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .context("renew lock")?;
    if resp.status().as_u16() == 401 { kicked_out(); }
    if resp.status().as_u16() == 409 {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        let other = who_has_it(&body);
        anyhow::bail!("profile is now held by {other}; this session could not be saved to the server");
    }
    if !resp.status().is_success() {
        return Err(denied(resp, "lock request").await);
    }
    Ok(())
}

/// The lock a profile is opened under lasts 6 hours and nothing renewed it, so
/// a profile left open past that lost the right to save: the close-time upload
/// was refused, the failure only went to a log, and the next open replaced the
/// local copy (with the fresh login in it) by the older one on the server.
/// While the profile runs, renew it every half hour.
/// A browser of a team profile that this app takes back after a restart (see `orphans`): its lock
/// was no longer renewed while no app tracked it, so renew it now and keep renewing it.
pub fn resume_lock(profile_id: &str) {
    let id = profile_id.to_string();
    tokio::spawn(async move {
        let Ok(Some((cfg, base, token))) = active_config() else { return };
        if stays_personal(&base, &token, &id).await {
            return;
        }
        let holder = device_name(&cfg);
        if let Err(e) = relock(&client(), &base, &token, &id, &holder).await {
            slog!("adopt {id}: could not renew its lock: {e:#}");
        }
        keep_lock_alive(&id, &holder);
    });
}

fn keep_lock_alive(profile_id: &str, holder: &str) {
    static RUNNING: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    let set = RUNNING.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    if !set.lock().map(|mut s| s.insert(profile_id.to_string())).unwrap_or(false) {
        return; // one heartbeat per profile is enough
    }
    let (id, holder) = (profile_id.to_string(), holder.to_string());
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(30 * 60)).await;
            if !crate::process::Tracker::shared().is_running(&id) {
                break;
            }
            let Ok(Some((_cfg, base, token))) = active_config() else { break };
            if let Err(e) = relock(&client(), &base, &token, &id, &holder).await {
                slog!("renewing the lock on {id}: {e:#}");
            }
        }
        if let Ok(mut s) = set.lock() {
            s.remove(&id);
        }
    });
}

/// Tells the UI a close did not reach the server, so it is never silent.
fn report_checkin_failed(profile_id: &str, err: &anyhow::Error) {
    let name = crate::profile::load_raw(profile_id).ok()
        .and_then(|p| p.config.get("name").and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_else(|| profile_id.to_string());
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("sync:checkin-failed", serde_json::json!({ "id": profile_id, "name": name, "error": format!("{err:#}") }));
    }
}

// ---- working while the team server is off ----
//
// The team's server is one of the team's own computers. When it is switched off or loses power,
// a profile this machine already has opens from its own copy (marked "not saved to the server",
// as an open always is), and its close is kept here. When the server is back, the background
// round sends those copies up — a profile still open is locked again first, so no other machine
// opens it meanwhile, and is sent when it closes.

/// When a request last could not reach the server at all; None once one got through.
fn server_down_cell() -> &'static Mutex<Option<std::time::Instant>> {
    static C: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(None))
}

pub(crate) fn note_server_down() {
    if let Ok(mut g) = server_down_cell().lock() {
        *g = Some(std::time::Instant::now());
    }
}

pub(crate) fn note_server_up() {
    if let Ok(mut g) = server_down_cell().lock() {
        *g = None;
    }
}

/// The server could not be reached a moment ago: the next open does not wait for it again.
fn server_down_recently() -> bool {
    server_down_cell().lock().ok().and_then(|g| *g).is_some_and(|at| at.elapsed() < Duration::from_secs(30))
}

/// Whether `e` means the server could not be reached (off, no network) — not that it refused.
pub(crate) fn server_unreachable(e: &anyhow::Error) -> bool {
    e.chain().any(|c| c.downcast_ref::<reqwest::Error>().is_some_and(|r| r.is_connect() || r.is_timeout()))
}

/// Profiles opened here while the server was off, not locked on it yet.
fn offline_opened() -> &'static Mutex<std::collections::HashSet<String>> {
    static S: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(Default::default()))
}

fn profile_name(id: &str) -> String {
    crate::profile::load_raw(id).ok()
        .and_then(|p| p.config.get("name").and_then(|v| v.as_str().map(String::from)))
        .unwrap_or_else(|| id.to_string())
}

fn tell_ui(event: &str, id: &str) {
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit(event, serde_json::json!({ "id": id, "name": profile_name(id) }));
    }
}

/// Opens from this machine's copy because the server cannot be reached.
fn open_offline(profile_id: &str, why: &str) -> Result<()> {
    let has_copy = store::user_data_root().map(|r| r.join(profile_id).join("Default").is_dir()).unwrap_or(false);
    if !has_copy {
        anyhow::bail!("Máy chủ team đang không kết nối được, và máy này chưa có bản nào của profile này để mở. Mở lại khi máy chủ bật lại.");
    }
    update_state(|st| { st.pending.insert(profile_id.to_string()); });
    if let Ok(mut s) = offline_opened().lock() {
        s.insert(profile_id.to_string());
    }
    slog!("{profile_id}: the team server cannot be reached ({why}) — opened from this machine's copy; it goes to the server when the server is back");
    tell_ui("sync:offline-open", profile_id);
    Ok(())
}

/// A profile opened while the server was off and still open now the server is back: locked on
/// it, so that no other machine opens it until it closes here (its close sends it up).
async fn reattach_offline(c: &reqwest::Client, base: &str, token: &str, holder: &str, id: &str) {
    let open_offline = offline_opened().lock().map(|s| s.contains(id)).unwrap_or(false);
    if !open_offline {
        return;
    }
    match relock(c, base, token, id, holder).await {
        Ok(()) => {
            keep_lock_alive(id, holder);
            if let Ok(mut s) = offline_opened().lock() {
                s.remove(id);
            }
            slog!("{id}: the server is back — locked again for this machine, sent when it closes");
        }
        Err(e) if server_unreachable(&e) => {}
        Err(e) => {
            // Someone opened it on another machine meanwhile. Said once; whichever closes last is kept.
            if let Ok(mut s) = offline_opened().lock() {
                s.remove(id);
            }
            slog!("{id}: the server is back, but the profile is open on another machine too ({e:#}) — whichever closes last is the copy kept");
            tell_ui("sync:offline-conflict", id);
        }
    }
}

/// Call before spawning the browser. Locks the profile on the server (fails
/// loudly if another device holds it) and pulls its latest bundle down. A
/// no-op when sync isn't configured.
pub async fn checkout(profile_id: &str) -> Result<()> {
    let Some((cfg, base, token)) = active_config()? else { return Ok(()) };
    // A personal profile opens like on a machine in no team: nothing to lock or bring down.
    if stays_personal(&base, &token, profile_id).await {
        return Ok(());
    }
    if server_down_recently() {
        return open_offline(profile_id, "it could not be reached a moment ago");
    }
    let started = std::time::Instant::now();
    let _busy = begin_wait(profile_id, "pull").await;
    let holder = device_name(&cfg);
    let c = client();

    // The last close never reached the server, so this machine's browser data is
    // the newer copy. Pulling it would replace it — the login included — with the
    // older one still on the server, so the session stays; the next close saves
    // it. The configuration still comes from the server: whoever may change it
    // (an admin switching a phone profile to desktop, say) must reach this
    // machine even when it cannot push its own version back.
    let state = load_state();
    let keep_session = state.pending.contains(profile_id);
    let has_local_edit = state.edited.contains(profile_id);
    let known_remote = state.items.get(profile_id).map(|k| k.remote.clone());
    if keep_session {
        slog!("{profile_id}: last close was not saved to the server — keeping this machine's session");
    }

    // The version this machine last synced, when nothing it would send has changed since:
    // then the server need not send the bundle again (it answers 304 if it still holds that
    // version). Reopening a profile on the machine that closed it last costs one round trip.
    let unchanged_since: Option<String> = state
        .items
        .get(profile_id)
        .filter(|k| {
            if keep_session || has_local_edit || k.at_ms == 0 || k.fmt != SYNC_FMT {
                return false;
            }
            let newest = local_data_time_ms(profile_id);
            newest > 0 && newest <= k.at_ms
        })
        .map(|k| k.remote.clone());

    // The lock and the bundle are asked for together: they are independent until the lock is
    // refused, and asking one after the other put a whole round trip to a far-away server
    // between "open" and the browser appearing. A refused lock simply drops the bundle.
    let lock_req = c
        .post(format!("{base}/profiles/{profile_id}/lock"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "holder": holder }))
        .timeout(Duration::from_secs(25))
        .send();
    let mut bundle_req = c.get(format!("{base}/profiles/{profile_id}/bundle")).bearer_auth(&token);
    if let Some(v) = &unchanged_since {
        bundle_req = bundle_req.header("If-None-Match", format!("\"{v}\""));
    }
    let (lock_res, bundle_res) = tokio::join!(lock_req, bundle_req.send());
    let resp = match lock_res.context("contact sync server") {
        Ok(r) => r,
        Err(e) if server_unreachable(&e) => {
            note_server_down();
            return open_offline(profile_id, &format!("{e:#}"));
        }
        Err(e) => return Err(e),
    };
    note_server_up();
    if let Ok(mut s) = offline_opened().lock() {
        s.remove(profile_id);
    }

    if resp.status().as_u16() == 409 {
        let body: serde_json::Value = resp.json().await.unwrap_or_default();
        anyhow::bail!("{}", in_use_message(&body));
    }
    if !resp.status().is_success() {
        return Err(denied(resp, "lock request").await);
    }
    keep_lock_alive(profile_id, &holder);
    // A newer server says which version of the bundle this lock sits on.
    let lock_version: Option<String> = resp
        .json::<serde_json::Value>()
        .await
        .ok()
        .and_then(|v| v.get("updatedAt").and_then(|x| x.as_str().map(String::from)))
        .filter(|s| !s.is_empty());
    let lock_ms = started.elapsed().as_millis();

    let bundle = bundle_res.context("download profile bundle")?;
    let status = bundle.status();

    // If this machine explicitly edited the profile's config/OS (e.g. switched Windows -> Android)
    // and the user clicked Start before the background sync uploaded it, push the local edit now
    // under the lock we already hold instead of letting the server's older bundle overwrite it!
    if has_local_edit {
        let server_unchanged = status.as_u16() == 404
            || lock_version.is_none()
            || lock_version == known_remote;
        let saved_local = if !server_unchanged && status.is_success() {
            crate::profile::load_raw(profile_id).ok()
        } else {
            None
        };
        if !server_unchanged && status.is_success() {
            // Another machine uploaded a newer session after we last synced: bring down its fresh
            // cookies/session first, then re-apply our local config/OS edit on top.
            let bytes = bundle.bytes().await.context("read bundle body")?;
            let id_owned = profile_id.to_string();
            let applied = tokio::task::spawn_blocking(move || apply_bundle_with(&id_owned, &bytes, keep_session))
                .await
                .map_err(|e| anyhow::anyhow!("apply task failed: {e}"))
                .and_then(|r| r);
            if let Err(e) = applied {
                let _ = unlock(&base, &token, profile_id, &holder).await;
                return Err(e.context("apply downloaded bundle"));
            }
            if let Some(edited_local) = saved_local {
                if let Ok(mut merged) = crate::profile::load_raw(profile_id) {
                    merged.config = edited_local.config;
                    merged.meta.gpu_preset_id = edited_local.meta.gpu_preset_id;
                    merged.meta.android_media = edited_local.meta.android_media;
                    merged.meta.color = edited_local.meta.color;
                    let _ = crate::profile::save_raw_exact(&mut merged);
                }
            }
        }
        // Upload our locally edited bundle using the lock we already hold.
        let id_owned = profile_id.to_string();
        let built = tokio::task::spawn_blocking(move || build_bundle(&id_owned))
            .await
            .map_err(|e| anyhow::anyhow!("zip task failed: {e}"))
            .and_then(|r| r);
        match built {
            Ok(up_bytes) => {
                let put = c
                    .put(format!("{base}/profiles/{profile_id}/bundle"))
                    .bearer_auth(&token)
                    .header("X-Sync-Holder", &holder)
                    .body(up_bytes)
                    .send()
                    .await;
                match put {
                    Ok(r) if r.status().is_success() => {
                        let new_ver = r
                            .json::<serde_json::Value>()
                            .await
                            .ok()
                            .and_then(|v| v.get("updatedAt").and_then(|x| x.as_str().map(String::from)))
                            .filter(|s| !s.is_empty());
                        let has_new_ver = new_ver.is_some();
                        update_state(|st| {
                            st.edited.remove(profile_id);
                            if let Some(v) = new_ver {
                                st.items.insert(
                                    profile_id.to_string(),
                                    StateItem { remote: v, at: unix_now(), at_ms: unix_now_ms(), proxy: proxy_signature(profile_id), fmt: SYNC_FMT },
                                );
                            }
                            st.pending.insert(profile_id.to_string());
                        });
                        if !has_new_ver {
                            let id = profile_id.to_string();
                            tokio::spawn(async move { mark_synced(&id).await });
                        }
                        slog!("{profile_id}: pushed local settings/OS edit to server before open ({} ms)", started.elapsed().as_millis());
                        return Ok(());
                    }
                    Ok(r) if r.status().as_u16() == 403 => {
                        let err = denied(r, "upload").await;
                        slog!("{profile_id}: local settings edit refused by server ({err:#}) — taking team copy");
                        update_state(|st| { st.edited.remove(profile_id); });
                        tell_ui("sync:edit-denied", profile_id);
                        // Re-fetch authoritative bundle from server and apply it below.
                        if let Ok(fresh) = c.get(format!("{base}/profiles/{profile_id}/bundle")).bearer_auth(&token).send().await {
                            if fresh.status().is_success() {
                                if let Ok(bytes) = fresh.bytes().await {
                                    let id_owned = profile_id.to_string();
                                    let _ = tokio::task::spawn_blocking(move || apply_bundle_with(&id_owned, &bytes, keep_session)).await;
                                }
                            }
                        }
                        update_state(|st| { st.pending.insert(profile_id.to_string()); });
                        return Ok(());
                    }
                    Ok(r) => {
                        slog!("{profile_id}: could not push local edit before open (HTTP {}) — opening with local edit", r.status());
                        update_state(|st| { st.pending.insert(profile_id.to_string()); });
                        return Ok(());
                    }
                    Err(e) => {
                        slog!("{profile_id}: could not push local edit before open ({e}) — opening with local edit");
                        update_state(|st| { st.pending.insert(profile_id.to_string()); });
                        return Ok(());
                    }
                }
            }
            Err(e) => {
                slog!("{profile_id}: could not zip local edit before open ({e:#}) — opening with local edit");
                update_state(|st| { st.pending.insert(profile_id.to_string()); });
                return Ok(());
            }
        }
    }

    if status.as_u16() == 304 {
        slog!("{profile_id}: opened here in {} ms — already up to date with the server, nothing downloaded", started.elapsed().as_millis());
        // Opened all the same: until its close has been saved, this machine's copy is the newer one.
        update_state(|st| { st.pending.insert(profile_id.to_string()); });
        return Ok(());
    }

    let mut download_ms = 0u128;
    let mut apply_ms = 0u128;
    let mut kb = 0usize;
    if status.is_success() {
        let etag = bundle
            .headers()
            .get("etag")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.trim().trim_matches('"').to_string());
        let t = std::time::Instant::now();
        let mut bytes = bundle.bytes().await.context("read bundle body")?;
        // A push that landed between the two requests would leave the lock on one version and
        // the bundle on another. Both say which they are; if they differ, take the bundle again.
        if let (Some(lv), Some(ev)) = (&lock_version, &etag) {
            if lv != ev {
                slog!("{profile_id}: the bundle changed while it was being fetched ({ev} → {lv}) — fetching it again");
                let again = c
                    .get(format!("{base}/profiles/{profile_id}/bundle"))
                    .bearer_auth(&token)
                    .send()
                    .await
                    .context("download profile bundle")?;
                if again.status().is_success() {
                    bytes = again.bytes().await.context("read bundle body")?;
                }
            }
        }
        download_ms = t.elapsed().as_millis();
        kb = bytes.len() / 1024;
        let t = std::time::Instant::now();
        let id_owned = profile_id.to_string();
        let applied = tokio::task::spawn_blocking(move || apply_bundle_with(&id_owned, &bytes, keep_session))
            .await
            .map_err(|e| anyhow::anyhow!("apply task failed: {e}"))
            .and_then(|r| r);
        if let Err(e) = applied {
            // Best effort: don't strand the lock on a corrupt bundle.
            let _ = unlock(&base, &token, profile_id, &holder).await;
            return Err(e.context("apply downloaded bundle"));
        }
        apply_ms = t.elapsed().as_millis();
    } else if status.as_u16() != 404 {
        let _ = unlock(&base, &token, profile_id, &holder).await;
        return Err(denied(bundle, "download").await);
    }
    // 404 = no remote copy yet (first time this profile syncs) — fine, the
    // local copy becomes the first version on checkin.
    if !keep_session {
        match &lock_version {
            // The server told us the version: record it now, no further question asked.
            Some(v) => {
                let (id, v) = (profile_id.to_string(), v.clone());
                update_state(|st| {
                    st.items.insert(id.clone(), StateItem { remote: v, at: unix_now(), at_ms: unix_now_ms(), proxy: proxy_signature(&id), fmt: SYNC_FMT });
                });
            }
            // An older server does not: look it up, but not while the person waits for the browser.
            None => {
                let id = profile_id.to_string();
                tokio::spawn(async move { mark_synced(&id).await });
            }
        }
    }
    slog!(
        "{profile_id}: opened here in {} ms — lock {lock_ms} ms, download {kb} KB in {download_ms} ms, apply {apply_ms} ms",
        started.elapsed().as_millis()
    );

    // From now until the close has been saved, this machine's copy is the newer one. If the
    // computer is switched off, loses power or the app is killed in between, the next open must
    // keep it (see the mark in `checkin`) instead of taking the server's older copy over it.
    update_state(|st| { st.pending.insert(profile_id.to_string()); });

    Ok(())
}

/// The newest modification time, in milliseconds, of anything a bundle of this profile would
/// carry (the synced folders and files, and the profile's own settings file). Compared with the
/// moment of the last sync it answers "has this machine changed the profile since?".
fn local_data_time_ms(id: &str) -> u64 {
    fn ms(m: &fs::Metadata) -> u64 {
        m.modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0)
    }
    fn walk(p: &Path, newest: &mut u64, seen: &mut usize) {
        let Ok(m) = fs::metadata(p) else { return };
        *newest = (*newest).max(ms(&m));
        if m.is_dir() && *seen < 20_000 {
            if let Ok(rd) = fs::read_dir(p) {
                for e in rd.flatten() {
                    *seen += 1;
                    walk(&e.path(), newest, seen);
                }
            }
        }
    }
    let Ok(root) = store::user_data_root() else { return 0 };
    let udd = root.join(id);
    let (mut newest, mut seen) = (0u64, 0usize);
    for rel in synced_paths() {
        walk(&udd.join(rel), &mut newest, &mut seen);
    }
    if newest == 0 {
        return 0; // nothing of it here at all: not "unchanged", simply absent
    }
    if let Ok(dir) = store::profiles_dir() {
        if let Ok(m) = fs::metadata(dir.join(format!("{id}.json"))) {
            newest = newest.max(ms(&m));
        }
    }
    newest
}

/// Call after the browser exits. Pushes the current bundle up and releases
/// the lock. A no-op when sync isn't configured. Best-effort: logged, never
/// fatal — the operator still has their local copy either way.
pub async fn checkin(profile_id: &str) -> Result<()> {
    let Some((cfg, base, token)) = active_config()? else { return Ok(()) };
    // A personal profile is not sent to the team when it closes either.
    if stays_personal(&base, &token, profile_id).await {
        return Ok(());
    }
    let _busy = begin_wait(profile_id, "push").await;
    let holder = device_name(&cfg);
    let c = client();

    // Written down BEFORE the upload starts, and cleared only once it has succeeded: a computer
    // switched off (or an app quit) in the middle of it leaves this machine with the newest copy
    // and the server with an older one, and without this mark the next open pulled the older one
    // over the newer — the login made in that session gone. With it, the next open keeps this
    // machine's copy and sends it.
    update_state(|st| { st.pending.insert(profile_id.to_string()); });

    let upload: Result<()> = async {
        let id_owned = profile_id.to_string();
        let bytes = tokio::task::spawn_blocking(move || build_bundle(&id_owned))
            .await
            .map_err(|e| anyhow::anyhow!("zip task failed: {e}"))?
            .context("zip profile for upload")?;
        // Renew first: the lock is only good for 6 hours, and an upload without
        // it is refused.
        relock_as(&c, &base, &token, profile_id, &holder, Some("saving")).await?;
        let resp = c
            .put(format!("{base}/profiles/{profile_id}/bundle"))
            .bearer_auth(&token)
            .header("X-Sync-Holder", &holder)
            .body(bytes)
            .send()
            .await
            .context("upload profile bundle")?;
        if resp.status().as_u16() == 401 { kicked_out(); }
        if !resp.status().is_success() {
            return Err(denied(resp, "upload").await);
        }
        Ok(())
    }
    .await;
    match upload {
        Ok(()) => update_state(|st| { st.pending.remove(profile_id); }),
        Err(e) => {
            update_state(|st| { st.pending.insert(profile_id.to_string()); });
            if server_unreachable(&e) {
                // The server is off: kept here, sent by the background round once it is back.
                note_server_down();
                slog!("{profile_id}: closed while the team server cannot be reached — kept on this machine, sent when the server is back");
                tell_ui("sync:checkin-deferred", profile_id);
            } else {
                report_checkin_failed(profile_id, &e);
            }
            return Err(e);
        }
    }
    note_server_up();
    if let Ok(mut s) = offline_opened().lock() {
        s.remove(profile_id);
    }
    unlock(&base, &token, profile_id, &holder).await?;
    mark_synced(profile_id).await;

    // The upload and the unlock both succeeded, so the server has the account
    // data; remove rebuildable caches and junk off the async runtime.
    if cfg.slim_local {
        let id_owned = profile_id.to_string();
        let _ = tokio::task::spawn_blocking(move || slim_local_copy(&id_owned)).await;
    }
    Ok(())
}

/// Sends every profile on this machine to the server now, login included. For the machine that
/// holds the logged-in copies, after an update changed what travels: a profile is otherwise only
/// sent when it is opened and closed here or edited, so the server can keep holding bundles
/// made before the login could cross between machines — which arrive elsewhere logged out.
/// Returns (sent, skipped); a profile that is running here, busy, or locked by another machine
/// is skipped, not failed.
pub async fn push_all_local() -> Result<(usize, usize)> {
    let Some((cfg, base, token)) = active_config()? else {
        anyhow::bail!("Team Sync is not switched on on this machine");
    };
    let holder = device_name(&cfg);
    let ids: Vec<String> = crate::profile::list_all()?.into_iter().map(|p| p.id).collect();
    let (mut sent, mut skipped) = (0usize, 0usize);
    let mut touched: Vec<String> = Vec::new();
    slog!("push all: {} profiles on this machine", ids.len());
    for id in ids {
        if crate::process::Tracker::shared().is_running(&id) {
            slog!("push all: {id} is running here — skipped");
            skipped += 1;
            continue;
        }
        let Some(_guard) = try_begin(&id, "push") else { skipped += 1; continue };
        match push_profile(&base, &token, &holder, &id).await {
            Ok(true) => { sent += 1; touched.push(id.clone()); }
            Ok(false) => { slog!("push all: {id} is locked by another machine — skipped"); skipped += 1; }
            Err(e) => { slog!("push all: {id}: {e:#}"); skipped += 1; }
        }
    }
    mark_synced_many(&touched).await;
    if sent > 0 {
        GENERATION.fetch_add(1, Ordering::Relaxed);
    }
    slog!("push all: {sent} sent, {skipped} skipped");
    Ok((sent, skipped))
}

fn slim_local_copy(profile_id: &str) {
    let Ok(root) = store::user_data_root() else { return };
    let udd = root.join(profile_id);
    let _ = crate::cache_clean::clean_all(&udd);
}

async fn unlock(base: &str, token: &str, profile_id: &str, holder: &str) -> Result<()> {
    let c = client();
    let resp = c
        .post(format!("{base}/profiles/{profile_id}/unlock"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "holder": holder }))
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .context("release lock")?;
    if !resp.status().is_success() {
        anyhow::bail!("sync server rejected unlock: {}", resp.status());
    }
    Ok(())
}

/// One row for the Settings "Team Sync" test/status action.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RemoteProfileStatus {
    pub id: String,
    pub locked: bool,
    pub holder: Option<String>,
    pub updated_by: Option<String>,
    pub updated_at: Option<String>,
    pub deleted: bool,
}

/// Takes down every profile of the team this machine does not have yet, in one go, with the
/// count reported to the window as it goes (`team:pull-progress`) — for a machine that has just
/// joined, so that no profile is missing when somebody opens it a minute later. A profile another
/// member has open is taken too (as of the server's last copy; the next round brings what they
/// change), where a normal round leaves such a profile alone. Returns how many came down; the
/// ones that could not are in the log and are tried again by the next round.
pub async fn pull_everything() -> Result<usize> {
    let Some((_cfg, base, token)) = active_config()? else {
        anyhow::bail!("sync is not enabled");
    };
    let remote = list_remote().await?;
    struct Finished;
    impl Drop for Finished {
        fn drop(&mut self) { emit_progress(0, 0); }
    }
    let _finished = Finished;
    let wanted: Vec<String> = remote
        .iter()
        .filter(|r| !r.deleted && crate::profile::load_raw(&r.id).is_err())
        .map(|r| r.id.clone())
        .collect();
    let total = wanted.len();
    let (mut pulled, mut failed) = (0usize, 0usize);
    // Pipelined download + sequential HDD extraction: download up to 2 bundles ahead over the
    // network while a single sequential disk worker extracts them onto disk. This hides Tailscale
    // latency completely without causing random-write head thrashing on spinning HDDs.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(String, Result<Option<axum::body::Bytes>>)>(2);
    let dl_base = base.clone();
    let dl_token = token.clone();
    let producer = tokio::spawn(async move {
        let c = client();
        for id in wanted {
            let res = async {
                let resp = c
                    .get(format!("{dl_base}/profiles/{id}/bundle"))
                    .bearer_auth(&dl_token)
                    .send()
                    .await
                    .context("download bundle")?;
                if resp.status().as_u16() == 404 {
                    return Ok(None);
                }
                if !resp.status().is_success() {
                    anyhow::bail!("download rejected: {}", resp.status());
                }
                let b = resp.bytes().await.context("read bundle")?;
                Ok(Some(b))
            }
            .await;
            if tx.send((id, res)).await.is_err() {
                break;
            }
        }
    });
    let mut done = 0usize;
    while let Some((id, dl_res)) = rx.recv().await {
        emit_progress(done, total);
        done += 1;
        let Some(_guard) = try_begin(&id, "pull") else { continue };
        match dl_res {
            Ok(Some(bytes)) => {
                let id_owned = id.clone();
                let applied = tokio::task::spawn_blocking(move || {
                    if store::user_data_root()
                        .map(|r| crate::process::Tracker::user_data_in_use(&r.join(&id_owned)))
                        .unwrap_or(false)
                    {
                        return Ok(false);
                    }
                    apply_bundle(&id_owned, &bytes)?;
                    Ok::<bool, anyhow::Error>(true)
                })
                .await;
                match applied {
                    Ok(Ok(true)) => pulled += 1,
                    Ok(Ok(false)) => {}
                    Ok(Err(e)) => {
                        failed += 1;
                        slog!("first download {id}: {e:#}");
                    }
                    Err(e) => {
                        failed += 1;
                        slog!("first download {id}: task failed: {e}");
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                failed += 1;
                slog!("first download {id}: {e:#}");
            }
        }
    }
    let _ = producer.await;
    emit_progress(total, total);
    let library = sync_library(&base, &token).await;
    slog!("first download: {pulled} of {total} profiles taken down{}{}", if failed > 0 { format!(", {failed} failed (the next round tries again)") } else { String::new() }, if library > 0 { format!("; {library} library items") } else { String::new() });
    if pulled + library > 0 {
        GENERATION.fetch_add(1, Ordering::Relaxed);
    }
    Ok(pulled)
}

/// Lists what the server knows about every profile it has seen. Used by the
/// Settings page to prove the connection works before the operator relies on it.
pub async fn list_remote() -> Result<Vec<RemoteProfileStatus>> {
    let Some((_cfg, base, token)) = active_config()? else {
        anyhow::bail!("sync is not enabled");
    };
    let c = client();
    let resp = c
        .get(format!("{base}/profiles"))
        .bearer_auth(&token)
        .send()
        .await
        .context("contact sync server")?;
    if resp.status().as_u16() == 401 { kicked_out(); }
    if !resp.status().is_success() {
        anyhow::bail!("sync server error: {}", resp.status());
    }
    #[derive(serde::Deserialize)]
    struct Row {
        id: String,
        locked: bool,
        holder: Option<String>,
        #[serde(rename = "updatedBy")]
        updated_by: Option<String>,
        #[serde(rename = "updatedAt")]
        updated_at: Option<String>,
        #[serde(default)]
        deleted: bool,
    }
    #[derive(serde::Deserialize)]
    struct Resp {
        profiles: Vec<Row>,
    }
    let body: Resp = resp.json().await.context("parse sync server response")?;
    Ok(body
        .profiles
        .into_iter()
        .map(|r| RemoteProfileStatus {
            id: r.id,
            locked: r.locked,
            holder: r.holder,
            updated_by: r.updated_by,
            updated_at: r.updated_at,
            deleted: r.deleted,
        })
        .collect())
}


// ---- deletions ----

/// Ids being trashed *because the team deleted them*, so the trash hook does not
/// report them straight back.
fn sync_trashing() -> &'static Mutex<std::collections::HashSet<String>> {
    static S: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Ids whose deletion this run already told the server about (so a refusal is not repeated every round).
fn deletion_reported() -> &'static Mutex<std::collections::HashSet<String>> {
    static S: OnceLock<Mutex<std::collections::HashSet<String>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

async fn report_deleted(id: String) {
    let Ok(Some((cfg, base, token))) = active_config() else { return };
    let holder = device_name(&cfg);
    let res = client()
        .post(format!("{base}/profiles/{id}/delete"))
        .bearer_auth(&token)
        .json(&serde_json::json!({ "holder": holder }))
        .timeout(Duration::from_secs(25))
        .send()
        .await;
    match res {
        Ok(r) if r.status().is_success() => mark_synced(&id).await,
        Ok(r) => slog!("delete report {id}: {}", r.status()),
        Err(e) => slog!("delete report {id}: {e}"),
    }
}

/// Called after a profile went to the trash on this machine.
pub fn on_trashed(id: &str) {
    if sync_trashing().lock().map(|s| s.contains(id)).unwrap_or(false) {
        return;
    }
    let id = id.to_string();
    tauri::async_runtime::spawn(report_deleted(id));
}

/// Called after a profile came back from the trash: put it back on the server
/// (which clears the tombstone) so the other machines get it again.
pub fn on_restored(id: &str) {
    let id = id.to_string();
    tauri::async_runtime::spawn(async move {
        let Ok(Some((cfg, base, token))) = active_config() else { return };
        let holder = device_name(&cfg);
        let Some(_guard) = try_begin(&id, "push") else { return };
        match push_profile(&base, &token, &holder, &id).await {
            Ok(_) => mark_synced(&id).await,
            Err(e) => slog!("republish {id}: {e:#}"),
        }
    });
}

// ---- shared library: custom fingerprints ----

async fn library_ids(base: &str, token: &str, kind: &str) -> Result<std::collections::HashSet<String>> {
    let resp = client()
        .get(format!("{base}/library/{kind}"))
        .bearer_auth(token)
        .send()
        .await
        .context("contact sync server")?;
    if !resp.status().is_success() {
        anyhow::bail!("library list rejected: {}", resp.status());
    }
    let v: serde_json::Value = resp.json().await.context("parse library list")?;
    Ok(v.get("items")
        .and_then(|i| i.as_array())
        .map(|a| a.iter().filter_map(|x| x.get("id").and_then(|i| i.as_str()).map(String::from)).collect())
        .unwrap_or_default())
}

async fn library_put(base: &str, token: &str, kind: &str, id: &str, bytes: Vec<u8>) -> Result<()> {
    let resp = client()
        .put(format!("{base}/library/{kind}/{id}"))
        .bearer_auth(token)
        .body(bytes)
        .send()
        .await
        .context("upload library item")?;
    if !resp.status().is_success() {
        anyhow::bail!("library upload rejected: {}", resp.status());
    }
    Ok(())
}

async fn library_get(base: &str, token: &str, kind: &str, id: &str) -> Result<Vec<u8>> {
    let resp = client()
        .get(format!("{base}/library/{kind}/{id}"))
        .bearer_auth(token)
        .send()
        .await
        .context("download library item")?;
    if !resp.status().is_success() {
        anyhow::bail!("library download rejected: {}", resp.status());
    }
    Ok(resp.bytes().await.context("read library item")?.to_vec())
}

/// Brings the two machines' fingerprint libraries to the union: what the server lacks goes
/// up, what this machine lacks comes down. Additive only — deleting an
/// extension or fingerprint on one machine does not delete it on the others.
/// Returns how many items were installed locally.
async fn sync_library(base: &str, token: &str) -> usize {
    let mut installed = 0usize;

    // Fingerprints the operator added themselves (the shipped set is already everywhere).
    if let (Ok(remote), Ok(dir)) = (library_ids(base, token, "fingerprints").await, store::fingerprints_dir()) {
        for id in crate::fingerprints::custom_ids().iter().filter(|id| !remote.contains(*id)) {
            if let Ok(bytes) = fs::read(dir.join(format!("{id}.json"))) {
                if let Err(e) = library_put(base, token, "fingerprints", id, bytes).await {
                    slog!("fingerprint {id} up: {e:#}");
                }
            }
        }
        for id in remote.iter() {
            let path = dir.join(format!("{id}.json"));
            if path.exists() {
                continue;
            }
            match library_get(base, token, "fingerprints", id).await {
                Ok(bytes) => {
                    if fs::write(&path, bytes).is_ok() {
                        crate::fingerprints::note_custom(id);
                        installed += 1;
                    }
                }
                Err(e) => slog!("fingerprint {id} down: {e:#}"),
            }
        }
    }
    installed += sync_bookmarks(base, token).await;
    installed
}

/// The team's one bookmark list: the newer copy wins. Someone who may not change it
/// (the server refuses their upload) takes the team's. A server from before this
/// does not know the kind (400): each machine keeps its own list, as before.
async fn sync_bookmarks(base: &str, token: &str) -> usize {
    let resp = match client().get(format!("{base}/library/bookmarks/list")).bearer_auth(token).send().await {
        Ok(r) => r,
        Err(e) => { slog!("bookmarks: {e:#}"); return 0; }
    };
    let status = resp.status();
    let remote = if status.is_success() {
        match resp.bytes().await { Ok(b) => Some(b.to_vec()), Err(_) => return 0 }
    } else if status == reqwest::StatusCode::NOT_FOUND {
        None
    } else {
        if status != reqwest::StatusCode::BAD_REQUEST {
            slog!("bookmarks: the server answered {status}");
        }
        return 0;
    };
    let push = match &remote {
        Some(bytes) => match crate::bookmarks::take_remote(bytes, false) {
            Ok(crate::bookmarks::RemoteOutcome::Taken) => {
                slog!("bookmarks: took the team's list");
                crate::notify_store_changed("bookmarks");
                return 1;
            }
            Ok(crate::bookmarks::RemoteOutcome::Same) => return 0,
            Ok(crate::bookmarks::RemoteOutcome::Push) => true,
            Err(e) => { slog!("bookmarks: the team's list could not be read: {e:#}"); return 0; }
        },
        None => true,
    };
    // Only a list this machine has: never an absent one, which would empty the team's.
    let Ok(Some(mine)) = crate::bookmarks::team_copy() else { return 0 };
    if !push {
        return 0;
    }
    match library_put(base, token, "bookmarks", "list", mine).await {
        Ok(()) => { slog!("bookmarks: sent this machine's list to the team"); 0 }
        Err(e) => {
            slog!("bookmarks: not sent ({e:#})");
            // Not allowed to change it: the team's list is the list here.
            if format!("{e:#}").contains("403") {
                if let Some(bytes) = remote {
                    if crate::bookmarks::take_remote(&bytes, true).is_ok() {
                        crate::notify_store_changed("bookmarks");
                        return 1;
                    }
                }
            }
            0
        }
    }
}

// ---- background sync ----

// ---- what goes to the team ----
//
// Joining a team used to send every profile on the machine to it: a person's own profiles became
// the team's, and every admin's machine took them down. A profile goes to the team now only when
// the team already has it, or when it is in one of the team's folders (made on the Folders page);
// the rest stay on this machine, as they were before it joined.

/// What of this machine goes to the team.
#[derive(Clone)]
enum TeamScope {
    /// The machine holds the server's own token: it is the team's home, everything on it is the team's.
    Everything,
    /// Profiles in these folders (the team's, as this person sees them).
    Folders(std::collections::HashSet<String>),
}

static SCOPE_CACHE: Mutex<Option<(std::time::Instant, String, TeamScope)>> = Mutex::new(None);

/// What of this machine goes to the team, as the server says; kept for a minute (a round asks about
/// every local profile). `None` when the server could not be asked — then nothing new goes up.
async fn team_scope(base: &str, token: &str) -> Option<TeamScope> {
    if let Ok(g) = SCOPE_CACHE.lock() {
        if let Some((at, key, scope)) = g.as_ref() {
            if key.as_str() == format!("{base}|{token}") && at.elapsed() < Duration::from_secs(60) {
                return Some(scope.clone());
            }
        }
    }
    // A server that could not be asked is not asked again for a few seconds: this runs once per
    // local profile in a round, and a dead server made it open two sockets for each.
    static FAILED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
    if FAILED_AT.lock().ok().and_then(|g| *g).is_some_and(|at| at.elapsed() < Duration::from_secs(10)) {
        return None;
    }
    let scope = fetch_team_scope(base, token).await;
    if scope.is_none() {
        if let Ok(mut g) = FAILED_AT.lock() {
            *g = Some(std::time::Instant::now());
        }
    }
    scope
}

async fn fetch_team_scope(base: &str, token: &str) -> Option<TeamScope> {
    let c = client();
    let me = c.get(format!("{base}/me")).bearer_auth(token).timeout(Duration::from_secs(20)).send().await.ok()?;
    if !me.status().is_success() {
        return None;
    }
    let me: serde_json::Value = me.json().await.ok()?;
    let scope = if me.get("isServerAdmin").and_then(|x| x.as_bool()).unwrap_or(false) {
        TeamScope::Everything
    } else {
        TeamScope::Folders(folders_of(&c, base, token, &me).await?)
    };
    if let Ok(mut g) = SCOPE_CACHE.lock() {
        *g = Some((std::time::Instant::now(), format!("{base}|{token}"), scope.clone()));
    }
    Some(scope)
}

/// The team folders a person sees: an admin's or manager's from the folder list, a member's from `/me`.
async fn folders_of(c: &reqwest::Client, base: &str, token: &str, me: &serde_json::Value) -> Option<std::collections::HashSet<String>> {
    let mut set = std::collections::HashSet::new();
    let staff = c.get(format!("{base}/admin/folders")).bearer_auth(token).timeout(Duration::from_secs(20)).send().await.ok()?;
    if staff.status().is_success() {
        let v: serde_json::Value = staff.json().await.ok()?;
        for f in v.get("folders").and_then(|x| x.as_array()).into_iter().flatten() {
            if let Some(n) = f.get("name").and_then(|x| x.as_str()) {
                set.insert(n.to_string());
            }
        }
    } else {
        // A member: the folders shared with them (they cannot add a profile anyway).
        for k in me.get("folders").and_then(|x| x.as_object()).into_iter().flat_map(|m| m.keys()) {
            set.insert(k.clone());
        }
    }
    Some(set)
}

/// Whether a profile stays on this machine: the team has never had it, this is not the team's own
/// machine, and it is not in one of the team's folders (a profile in no folder, or in a folder that
/// exists only here, is personal).
async fn stays_personal(base: &str, token: &str, id: &str) -> bool {
    let st = load_state();
    if st.items.contains_key(id) || st.pulled.contains(id) {
        return false;
    }
    match team_scope(base, token).await {
        Some(TeamScope::Everything) => false,
        Some(TeamScope::Folders(set)) => {
            let folder = crate::profile::load_raw(id).map(|p| p.meta.folder).unwrap_or_default();
            folder.is_empty() || !set.contains(&folder)
        }
        None => true,
    }
}

/// The server answered "no such profile" for one this machine had from the team: it is someone
/// else's now (its folder was not shared with this person, or no longer is). The copy here goes to
/// the trash — kept there a week, the team's copy untouched — and the machine forgets it.
fn lost_access(id: &str) {
    // Never from under a browser that has it open (another copy of the app may have started it).
    if store::user_data_root().map(|r| crate::process::Tracker::user_data_in_use(&r.join(id))).unwrap_or(false) {
        return;
    }
    if let Ok(mut set) = sync_trashing().lock() {
        set.insert(id.to_string());
    }
    let res = crate::trash::move_to_trash(id);
    if let Ok(mut set) = sync_trashing().lock() {
        set.remove(id);
    }
    match res {
        Ok(_) => slog!("{id}: no longer shared with this machine — moved to the trash here (the team still has it)"),
        Err(e) => slog!("{id}: no longer shared with this machine, but it could not be moved to the trash: {e:#}"),
    }
    update_state(|st| {
        st.items.remove(id);
        st.pending.remove(id);
        st.edited.remove(id);
        st.pulled.remove(id);
    });
    GENERATION.fetch_add(1, Ordering::Relaxed);
}

/// Uploads a profile the server does not have yet, or one edited here since the
/// last sync. Skips it (Ok(false)) when another device holds the lock.
async fn push_profile(base: &str, token: &str, holder: &str, id: &str) -> Result<bool> {
    if stays_personal(base, token, id).await {
        return Ok(false);
    }
    let c = client();
    let resp = c
        .post(format!("{base}/profiles/{id}/lock"))
        .bearer_auth(token)
        .json(&serde_json::json!({ "holder": holder }))
        .timeout(Duration::from_secs(25))
        .send()
        .await
        .context("contact sync server")?;
    if resp.status().as_u16() == 409 {
        return Ok(false);
    }
    if resp.status().as_u16() == 404 && load_state().items.contains_key(id) && !crate::process::Tracker::shared().is_running(id) {
        lost_access(id);
        return Ok(false);
    }
    if !resp.status().is_success() {
        return Err(denied(resp, "lock request").await);
    }
    let result: Result<()> = async {
        let id_owned = id.to_string();
        let bytes = tokio::task::spawn_blocking(move || build_bundle(&id_owned))
            .await
            .map_err(|e| anyhow::anyhow!("zip task failed: {e}"))?
            .context("zip profile for upload")?;
        let put = c
            .put(format!("{base}/profiles/{id}/bundle"))
            .bearer_auth(token)
            .header("X-Sync-Holder", holder)
            .body(bytes)
            .send()
            .await
            .context("upload profile bundle")?;
        if !put.status().is_success() {
            return Err(denied(put, "upload").await);
        }
        Ok(())
    }
    .await;
    // Always release, or a failed upload would leave the profile locked.
    let _ = unlock(base, token, id, holder).await;
    result?;
    Ok(true)
}

/// Downloads and applies a profile's bundle. Ok(false) = the server has none.
async fn pull_profile(base: &str, token: &str, id: &str) -> Result<bool> {
    let resp = client()
        .get(format!("{base}/profiles/{id}/bundle"))
        .bearer_auth(token)
        .send()
        .await
        .context("download bundle")?;
    if resp.status().as_u16() == 404 {
        return Ok(false);
    }
    if !resp.status().is_success() {
        anyhow::bail!("download rejected: {}", resp.status());
    }
    let bytes = resp.bytes().await.context("read bundle")?;
    let id_owned = id.to_string();
    let applied = tokio::task::spawn_blocking(move || -> Result<bool> {
        // A browser has this profile open — started by another copy of the app on this machine, which
        // the running-check before this call cannot see. Writing the team's copy over its files under
        // it tore the session out of a browser in use (it closed, or came back logged out).
        if store::user_data_root().map(|r| crate::process::Tracker::user_data_in_use(&r.join(&id_owned))).unwrap_or(false) {
            slog!("{id_owned}: open in a browser on this machine — the team's newer copy is taken after it closes");
            return Ok(false);
        }
        apply_bundle(&id_owned, &bytes)?;
        Ok(true)
    })
    .await
    .map_err(|e| anyhow::anyhow!("apply task failed: {e}"))??;
    Ok(applied)
}

fn local_edit_time_ms(id: &str) -> u64 {
    store::profiles_dir()
        .ok()
        .map(|d| d.join(format!("{id}.json")))
        .and_then(|p| fs::metadata(p).ok())
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Makes the next open of every profile download its bundle in full, whatever this machine
/// believes it already has: for when what it holds locally was wrongly dropped (the browser threw
/// away cookies sealed with a key it does not use) while the server still has the right ones.
pub fn force_repull() {
    update_state(|s| {
        for item in s.items.values_mut() {
            item.at_ms = 0;
        }
    });
}

/// Tells the window how far a round has got through the team's profiles — `done` of `total` —
/// so a first download (joining a team with hundreds of profiles) can show it, instead of the
/// profiles appearing one by one while the rest are still on the server.
fn emit_progress(done: usize, total: usize) {
    if let Some(app) = crate::app_handle() {
        use tauri::Emitter;
        let _ = app.emit("team:pull-progress", serde_json::json!({ "done": done, "total": total }));
    }
}

/// One pass: bring in what other machines added or changed, and send up what
/// this one added or edited. Never touches a profile that is running, mid-sync,
/// or locked by someone else. Returns how many local profiles changed.
pub async fn sync_round() -> Result<usize> {
    let Some((cfg, base, token)) = active_config()? else { return Ok(0) };
    // However the round ends — also on an error halfway — the window is told it is over.
    struct Finished;
    impl Drop for Finished {
        fn drop(&mut self) { emit_progress(0, 0); }
    }
    let _finished = Finished;
    let holder = device_name(&cfg);
    let remote = match list_remote().await {
        Ok(r) => r,
        Err(e) => {
            if server_unreachable(&e) {
                note_server_down();
            }
            return Err(e);
        }
    };
    note_server_up();
    let state = {
        let _g = state_lock().lock().unwrap_or_else(|e| e.into_inner());
        load_state()
    };
    let local: std::collections::HashSet<String> = crate::profile::list_all()?
        .into_iter()
        .map(|p| p.id)
        .collect();

    let mut changed = 0usize;
    let mut touched: Vec<String> = Vec::new();

    let total = remote.len();
    for (n, r) in remote.iter().enumerate() {
        emit_progress(n, total);
        let id = r.id.as_str();
        // Open, or closed a moment ago and still being saved by its own close: that close
        // sends it; this round would only send it a second time.
        if crate::process::Tracker::shared().is_running(id) || crate::process::is_closing(id) {
            if crate::process::Tracker::shared().is_running(id) {
                reattach_offline(&client(), &base, &token, &holder, id).await;
            }
            continue;
        }
        if r.locked && r.holder.as_deref() != Some(holder.as_str()) {
            continue;
        }
        let known = state.items.get(id);
        let Some(_guard) = try_begin(id, "pull") else { continue };

        if r.deleted {
            // Deleted on another machine. Only follow if this machine has synced
            // the profile before; otherwise it is just an old copy of something
            // that is gone, and is left alone.
            if local.contains(id) && known.is_some() {
                if let Ok(mut set) = sync_trashing().lock() {
                    set.insert(id.to_string());
                }
                let res = crate::trash::move_to_trash(id);
                if let Ok(mut set) = sync_trashing().lock() {
                    set.remove(id);
                }
                match res {
                    Ok(_) => changed += 1,
                    Err(e) => slog!("trash {id}: {e:#}"),
                }
            }
            if let Some(u) = r.updated_at.clone() {
                update_state(|st| { st.items.insert(id.to_string(), StateItem { remote: u, at: unix_now(), at_ms: 0, proxy: String::new(), fmt: SYNC_FMT }); });
            }
            continue;
        }

        if !local.contains(id) {
            // Synced before but gone here: deleted on this machine — do not bring it
            // back, unless the server has a newer version than the deletion we saw
            // (it was restored elsewhere).
            if let Some(k) = known {
                if r.updated_at.as_deref().map_or(true, |u| u == k.remote) {
                    // The report of that deletion may never have reached the server (it was
                    // unreachable, or this machine was offline): say it again, once per run.
                    let first = deletion_reported().lock().map(|mut set| set.insert(id.to_string())).unwrap_or(false);
                    if first {
                        report_deleted(id.to_string()).await;
                    }
                    continue;
                }
            }
            slog!("round: {id} is not on this machine yet — pulling it");
            match pull_profile(&base, &token, id).await {
                Ok(true) => { changed += 1; touched.push(id.to_string()); }
                Ok(false) => {}
                Err(e) => slog!("pull {id}: {e:#}"),
            }
            continue;
        }

        let Some(known) = known else {
            // Existed before auto-sync: adopt the server's current version as the
            // baseline rather than overwriting anything.
            if let Some(u) = r.updated_at.clone() {
                update_state(|st| { st.items.insert(id.to_string(), StateItem { remote: u, at: unix_now(), at_ms: 0, proxy: proxy_signature(id), fmt: SYNC_FMT }); });
            }
            continue;
        };

        // A profile whose last close never reached the server holds the newer
        // copy (a fresh login): send it up rather than pulling the older one over it.
        // The same applies to an explicit local settings/OS edit (`state.edited`).
        let unsaved = state.pending.contains(id) && load_state().pending.contains(id);
        let locally_edited = state.edited.contains(id) && load_state().edited.contains(id);
        let known_at_ms = if known.at_ms > 0 { known.at_ms } else { known.at.saturating_mul(1000) };
        if !unsaved && !locally_edited && r.updated_at.as_deref().is_some_and(|u| u != known.remote) {
            slog!("round: {id} changed on the server (by {}, {} → {}) — taking it", r.updated_by.as_deref().unwrap_or("?"), known.remote, r.updated_at.as_deref().unwrap_or("?"));
            match pull_profile(&base, &token, id).await {
                Ok(true) => { changed += 1; touched.push(id.to_string()); }
                Ok(false) => {}
                Err(e) => slog!("update {id}: {e:#}"),
            }
        } else if unsaved || locally_edited || local_edit_time_ms(id) > known_at_ms || proxy_signature(id) != known.proxy {
            let why = if unsaved { "its last close was not saved" } else if locally_edited { "its OS/settings were edited here" } else if proxy_signature(id) != known.proxy { "its proxy changed here" } else { "its settings were edited here" };
            slog!("round: sending {id} to the server — {why}");
            drop(_guard);
            let Some(_push_guard) = try_begin(id, "push") else { continue };
            match push_profile(&base, &token, &holder, id).await {
                Ok(true) => {
                    touched.push(id.to_string());
                    update_state(|st| {
                        if unsaved { st.pending.remove(id); }
                        st.edited.remove(id);
                    });
                }
                Ok(false) => {}
                Err(e) if is_permission_denied(&e) => {
                    slog!("push {id}: refused ({e:#}) — reverting to team copy");
                    update_state(|st| { st.edited.remove(id); });
                    tell_ui("sync:edit-denied", id);
                    if let Ok(true) = pull_profile(&base, &token, id).await {
                        changed += 1;
                        touched.push(id.to_string());
                    }
                }
                Err(e) => slog!("push {id}: {e:#}"),
            }
        }
    }

    // Profiles the server has never seen.
    let remote_ids: std::collections::HashSet<&str> = remote.iter().map(|r| r.id.as_str()).collect();
    for id in local.iter().filter(|id| !remote_ids.contains(id.as_str())) {
        if crate::process::Tracker::shared().is_running(id) {
            continue;
        }
        let Some(_guard) = try_begin(id, "push") else { continue };
        match push_profile(&base, &token, &holder, id).await {
            Ok(true) => touched.push(id.clone()),
            Ok(false) => {}
            Err(e) => slog!("first upload {id}: {e:#}"),
        }
    }

    mark_synced_many(&touched).await;
    changed += sync_library(&base, &token).await;
    if changed > 0 {
        GENERATION.fetch_add(1, Ordering::Relaxed);
    }
    Ok(changed)
}

/// Asks the server to say when something changes. Returns the new position and
/// the ids uploaded since `after` (None = just report where the server is now).
async fn wait_for_events(base: &str, token: &str, after: Option<u64>) -> Result<(u64, Vec<String>)> {
    let url = match after {
        Some(n) => format!("{base}/events/wait?after={n}"),
        None => format!("{base}/events/wait"),
    };
    let resp = client()
        .get(url)
        .bearer_auth(token)
        .timeout(Duration::from_secs(40))
        .send()
        .await
        .context("contact sync server")?;
    if resp.status().as_u16() == 401 { kicked_out(); }
    if !resp.status().is_success() {
        anyhow::bail!("events rejected: {}", resp.status());
    }
    #[derive(serde::Deserialize)]
    struct R {
        seq: u64,
        #[serde(default)]
        ids: Vec<String>,
    }
    let r: R = resp.json().await.context("parse events")?;
    Ok((r.seq, r.ids))
}

/// Trigger for "something changed here" (a profile was saved or created): the
/// next pass sends it up now rather than waiting for the safety-net timer.
static KICK: OnceLock<tokio::sync::Notify> = OnceLock::new();
fn kick_cell() -> &'static tokio::sync::Notify {
    KICK.get_or_init(tokio::sync::Notify::new)
}
pub fn kick() {
    kick_cell().notify_one();
}

/// Keeps this machine in step with the team server for as long as the app
/// lives. Other machines' uploads arrive as events and are pulled at once; a
/// slow safety-net pass (and `kick`) covers local edits and dropped connections.
pub async fn run_forever() {
    tokio::time::sleep(Duration::from_secs(6)).await;
    loop {
        let Ok(Some((_cfg, base, token))) = active_config() else {
            tokio::time::sleep(Duration::from_secs(5)).await;
            continue;
        };
        // Catch up on anything missed while offline, then listen from "now".
        if let Err(e) = sync_round().await {
            slog!("round failed: {e:#}");
        }
        let mut pos = match wait_for_events(&base, &token, None).await {
            Ok((seq, _)) => seq,
            Err(e) => {
                slog!("cannot listen: {e:#}");
                tokio::time::sleep(Duration::from_secs(5)).await;
                continue;
            }
        };
        let mut last_full = std::time::Instant::now();
        loop {
            // Config changed (turned off, new server)? Start over.
            match active_config() {
                Ok(Some((_, b, t))) if b == base && t == token => {}
                _ => break,
            }
            tokio::select! {
                res = wait_for_events(&base, &token, Some(pos)) => match res {
                    Ok((seq, ids)) => {
                        pos = seq;
                        if !ids.is_empty() {
                            if let Err(e) = sync_round().await {
                                slog!("round failed: {e:#}");
                            }
                            last_full = std::time::Instant::now();
                        }
                    }
                    Err(e) => {
                        slog!("listen dropped: {e:#}");
                        tokio::time::sleep(Duration::from_secs(5)).await;
                        break; // reconnect and catch up
                    }
                },
                _ = kick_cell().notified() => {
                    if let Err(e) = sync_round().await {
                        slog!("round failed: {e:#}");
                    }
                    last_full = std::time::Instant::now();
                }
            }
            if last_full.elapsed() > Duration::from_secs(300) {
                let _ = sync_round().await;
                last_full = std::time::Instant::now();
            }
        }
    }
}

#[cfg(test)]
pub(crate) static TEST_ROOT_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    /// A login sealed on one machine must open on the next. Cookies are sealed with a key
    /// that belongs to the machine (a DPAPI key on Windows), so the raw database from the
    /// first one is noise on the second — a profile arrived logged out, its saved passwords
    /// gone, and `Local State` (the key itself) would have replaced the receiving machine's.
    /// The bundle carries a portable copy instead; the receiver seals it again.
    #[test]
    fn logins_are_resealed_for_the_receiving_machine() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-logina-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-loginb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "login-1";

        // Machine A: a profile with a Facebook login cookie, sealed with A's key.
        store::set_data_root(Some(a.clone()));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.config.insert("name".into(), serde_json::json!("Login test"));
        crate::profile::save_raw(&mut stored).unwrap();
        let cookie: cookies::Cookie = serde_json::from_value(serde_json::json!({
            "domain": ".facebook.com", "name": "c_user", "value": "100012345", "path": "/",
            "expires": 1893456000.0, "secure": true, "httpOnly": false
        })).unwrap();
        cookies::import(id, &[cookie]).expect("seed a cookie");
        let udd_a = store::user_data_root().unwrap().join(id);
        let sealed_on_a = std::fs::read(cookies::cookie_db(&udd_a)).unwrap();
        let bytes = build_bundle(id).unwrap();

        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let names: Vec<String> = (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect();
        let has = |n: &str| names.iter().any(|x| x == n);
        assert!(has("portable/Cookies"), "the login must travel as a portable copy: {names:?}");
        assert!(!has("user-data/Default/Network/Cookies"), "the sealed database must not travel raw");
        assert!(!has("user-data/Local State"), "Local State holds this machine's key and must not travel");
        let mut portable = Vec::new();
        z.by_name("portable/Cookies").unwrap().read_to_end(&mut portable).unwrap();
        assert!(portable.windows(9).any(|w| w == b"100012345"), "the copy holds the plain value");
        assert!(!sealed_on_a.windows(9).any(|w| w == b"100012345"), "while the original is sealed");

        // Machine B: its own, empty data root (so its own key).
        store::set_data_root(Some(b.clone()));
        let mut stored_b = crate::profile::StoredProfile::default();
        stored_b.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored_b).unwrap();
        apply_bundle(id, &bytes).unwrap();
        let got = cookies::export(id).expect("read the cookies back with B's own key");
        let found = got.iter().find(|c| c.name == "c_user").map(|c| c.value.clone());

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(found.as_deref(), Some("100012345"), "the login must still be there on the second machine");
    }

    /// A site's own store of what it made (Google Flow: hundreds of MB of generated video in
    /// IndexedDB) stays out of the bundle — it made every open and close of the profile a long
    /// wait — and the machine that receives the bundle keeps the copy it has. A small site's
    /// store still travels, and already-compressed files are stored rather than deflated again.
    #[test]
    fn a_big_site_cache_stays_out_of_the_bundle_and_the_receiver_keeps_its_own() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-idb-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-idb-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "idb-1";
        let make = |root: &std::path::Path| {
            store::set_data_root(Some(root.to_path_buf()));
            let mut st = crate::profile::StoredProfile::default();
            st.meta.id = id.to_string();
            crate::profile::save_raw(&mut st).unwrap();
            store::user_data_root().unwrap().join(id).join(INDEXEDDB)
        };

        // Machine A: Flow's store is over the limit, Shopee's is small.
        let idb_a = make(&a);
        let flow_blob = idb_a.join("https_flow.google.com_0.indexeddb.blob/1/00");
        std::fs::create_dir_all(&flow_blob).unwrap();
        std::fs::write(flow_blob.join("a1"), vec![7u8; (INDEXEDDB_ORIGIN_LIMIT + 1024 * 1024) as usize]).unwrap();
        std::fs::create_dir_all(idb_a.join("https_flow.google.com_0.indexeddb.leveldb")).unwrap();
        std::fs::write(idb_a.join("https_flow.google.com_0.indexeddb.leveldb/CURRENT"), b"from A").unwrap();
        std::fs::create_dir_all(idb_a.join("https_shopee.sg_0.indexeddb.leveldb")).unwrap();
        std::fs::write(idb_a.join("https_shopee.sg_0.indexeddb.leveldb/000003.log"), b"shopee from A").unwrap();
        std::fs::create_dir_all(idb_a.join("https_shopee.sg_0.indexeddb.blob/1/00")).unwrap();
        std::fs::write(idb_a.join("https_shopee.sg_0.indexeddb.blob/1/00/b1"), b"small blob").unwrap();
        let bytes = build_bundle(id).unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.clone())).unwrap();
        let names: Vec<String> = (0..z.len()).map(|i| z.by_index(i).unwrap().name().to_string()).collect();
        let stored_blob = z.by_name("user-data/Default/IndexedDB/https_shopee.sg_0.indexeddb.blob/1/00/b1").map(|f| f.compression()).ok();

        // Machine B: its own Flow store, an older Shopee one, and a site A no longer has.
        let idb_b = make(&b);
        std::fs::create_dir_all(idb_b.join("https_flow.google.com_0.indexeddb.leveldb")).unwrap();
        std::fs::write(idb_b.join("https_flow.google.com_0.indexeddb.leveldb/CURRENT"), b"B's own").unwrap();
        std::fs::create_dir_all(idb_b.join("https_shopee.sg_0.indexeddb.leveldb")).unwrap();
        std::fs::write(idb_b.join("https_shopee.sg_0.indexeddb.leveldb/000001.log"), b"old").unwrap();
        std::fs::create_dir_all(idb_b.join("https_gone.example_0.indexeddb.leveldb")).unwrap();
        apply_bundle(id, &bytes).unwrap();
        let flow_b = std::fs::read(idb_b.join("https_flow.google.com_0.indexeddb.leveldb/CURRENT")).ok();
        let shopee_b = std::fs::read(idb_b.join("https_shopee.sg_0.indexeddb.leveldb/000003.log")).ok();
        let old_shopee = idb_b.join("https_shopee.sg_0.indexeddb.leveldb/000001.log").exists();
        let gone = idb_b.join("https_gone.example_0.indexeddb.leveldb").exists();

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert!(!names.iter().any(|n| n.contains("flow.google.com")), "the big site stays out: {names:?}");
        assert!(names.iter().any(|n| n.contains("shopee.sg_0.indexeddb.leveldb")), "the small one travels: {names:?}");
        assert!(bytes.len() < 5 * 1024 * 1024, "the bundle is small: {} bytes", bytes.len());
        assert_eq!(stored_blob, Some(zip::CompressionMethod::Stored), "a stored blob is not deflated again");
        assert_eq!(flow_b.as_deref(), Some(&b"B's own"[..]), "the receiver keeps its own copy of the big site");
        assert_eq!(shopee_b.as_deref(), Some(&b"shopee from A"[..]), "the small site arrives");
        assert!(!old_shopee, "whole, not mixed with the older one");
        assert!(!gone, "a site the sender no longer has goes, as before");
    }

    /// A profile can hold two cookie databases: the one the browser reads (Network/Cookies) and
    /// an old leftover (Default/Cookies) — a Mac had 76 rows in the first and 5 stale ones in
    /// the second. The restored login used to go into whichever existed first, the old file, and
    /// the profile came up logged out. It must land in the live one and leave the old one alone.
    #[test]
    fn a_restored_login_lands_in_the_cookie_file_the_browser_reads_not_a_stale_old_one() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-stale-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-stale-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "stale-1";
        let cookie = |name: &str, value: &str| -> cookies::Cookie {
            serde_json::from_value(serde_json::json!({
                "domain": ".facebook.com", "name": name, "value": value, "path": "/", "expires": 1893456000.0, "secure": true
            })).unwrap()
        };
        let count = |db: &std::path::Path, name: &str| -> i64 {
            let conn = rusqlite::Connection::open(db).unwrap();
            conn.query_row("SELECT count(1) FROM cookies WHERE name = ?1", [name], |r| r.get(0)).unwrap()
        };

        // The machine that is logged in.
        store::set_data_root(Some(a.clone()));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored).unwrap();
        cookies::import(id, &[cookie("c_user", "100012345")]).unwrap();
        let bytes = build_bundle(id).unwrap();

        // The other one: it has opened the profile (its own live database, a guest cookie in it)
        // and an old file lies beside it.
        store::set_data_root(Some(b.clone()));
        let mut stored_b = crate::profile::StoredProfile::default();
        stored_b.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored_b).unwrap();
        cookies::import(id, &[cookie("guest", "1")]).unwrap();
        let udd_b = store::user_data_root().unwrap().join(id);
        let live = udd_b.join("Default/Network/Cookies");
        let old = udd_b.join("Default/Cookies");
        assert!(live.is_file(), "the import went to the live place");
        std::fs::write(&old, b"stale leftover").unwrap();

        // Which file the profile means by "its cookies" with both there: the live one.
        assert_eq!(cookies::cookie_db(&udd_b), live);
        apply_bundle(id, &bytes).unwrap();
        let in_live = count(&live, "c_user");
        let old_after = std::fs::read(&old).unwrap();

        // And with only the old file there (a profile the new engine has not opened yet): the
        // login still goes to the live place, which the old file does not stop.
        let only_old = udd_b.parent().unwrap().join("only-old");
        std::fs::create_dir_all(only_old.join("Default")).unwrap();
        std::fs::write(only_old.join("Default/Cookies"), b"stale leftover").unwrap();
        let mut stored_c = crate::profile::StoredProfile::default();
        stored_c.meta.id = "only-old".to_string();
        crate::profile::save_raw(&mut stored_c).unwrap();
        apply_bundle("only-old", &bytes).unwrap();
        let live_c = only_old.join("Default/Network/Cookies");
        let in_live_c = if live_c.is_file() { count(&live_c, "c_user") } else { -1 };
        let old_c_after = std::fs::read(only_old.join("Default/Cookies")).unwrap();

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(in_live, 1, "the login must be in the file the browser reads");
        assert_eq!(old_after, b"stale leftover", "the old file is left exactly as it was");
        assert_eq!(in_live_c, 1, "with only an old file around, the login still goes to the live place");
        assert_eq!(old_c_after, b"stale leftover");
    }

    /// A login that arrives empty must not wipe one that is there: that is what a machine sends
    /// when it could not read its own cookies, and taking it logs the receiver out too.
    #[test]
    fn an_empty_incoming_login_does_not_replace_the_one_already_here() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-empty-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-empty-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "empty-1";
        let cookie: cookies::Cookie = serde_json::from_value(serde_json::json!({
            "domain": ".facebook.com", "name": "c_user", "value": "100077", "path": "/", "expires": 1893456000.0, "secure": true
        })).unwrap();

        // A machine whose cookie database is there but empty.
        store::set_data_root(Some(a.clone()));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored).unwrap();
        cookies::import(id, &[]).unwrap();
        let empty_bundle = build_bundle(id).unwrap();

        // One that is logged in.
        store::set_data_root(Some(b.clone()));
        let mut stored_b = crate::profile::StoredProfile::default();
        stored_b.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored_b).unwrap();
        cookies::import(id, &[cookie]).unwrap();
        apply_bundle(id, &empty_bundle).unwrap();
        // The login kept here is the better one, so it is marked to go up.
        let marked = load_state().pending.remove(id);
        // (Sync is off in this test, where a marked profile counts as a team's and is not opened.)
        update_state(|st| { st.pending.remove(id); });
        let kept = cookies::export(id).unwrap();
        let log = log_tail(20);

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(kept.iter().find(|c| c.name == "c_user").map(|c| c.value.as_str()), Some("100077"), "the login must survive an empty one arriving");
        assert!(log.contains("kept this machine's whole session"), "and the log says what was done: {log}");
        assert!(marked, "and this machine's login is marked to be sent up");
    }

    /// A profile exported to a folder and imported on another machine opens logged in: the login
    /// travels as a portable copy and is sealed again there, and this machine's key (`Local State`)
    /// and sealed files stay behind.
    #[test]
    fn a_profile_exported_to_a_folder_opens_logged_in_on_another_machine() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-exp-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-exp-b-{}", uuid::Uuid::new_v4()));
        let out = std::env::temp_dir().join(format!("hir-exp-out-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "export-1";

        store::set_data_root(Some(a.clone()));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.config.insert("name".into(), serde_json::json!("Shop 1"));
        crate::profile::save_raw(&mut stored).unwrap();
        let cookie: cookies::Cookie = serde_json::from_value(serde_json::json!({
            "domain": ".shopee.sg", "name": "SPC_ST", "value": "login-token", "path": "/",
            "expires": 1893456000.0, "secure": true
        })).unwrap();
        cookies::import(id, &[cookie]).unwrap();
        let udd_a = store::user_data_root().unwrap().join(id);
        std::fs::create_dir_all(udd_a.join("Default/Local Storage/leveldb")).unwrap();
        std::fs::write(udd_a.join("Default/Local Storage/leveldb/000003.log"), b"site storage").unwrap();
        let rep = crate::profile::export_bundle(&[id.to_string()], &out).unwrap();
        assert_eq!(rep.exported, 1, "{:?}", rep.failed);
        let folder = out.join("Shop 1");
        let raw_local_state = folder.join("userdata/Local State").exists();
        let raw_cookies = folder.join("userdata/Default/Network/Cookies").exists();
        let portable = folder.join("portable/Cookies").is_file();

        store::set_data_root(Some(b.clone()));
        let rep = crate::profile::import_bundle(&out).unwrap();
        let imported = crate::profile::list_all().unwrap();
        let new_id = imported.first().map(|p| p.id.clone()).unwrap_or_default();
        let got = cookies::export(&new_id).unwrap_or_default().into_iter().find(|c| c.name == "SPC_ST").map(|c| c.value);
        let storage = std::fs::read(store::user_data_root().unwrap().join(&new_id).join("Default/Local Storage/leveldb/000003.log")).ok();

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        let _ = std::fs::remove_dir_all(&out);
        assert!(!raw_local_state, "this machine's key must not be exported");
        assert!(!raw_cookies, "the sealed cookie file must not be exported as it is");
        assert!(portable, "the login goes as a portable copy");
        assert_eq!(rep.imported, 1, "{:?}", rep.failed);
        assert_eq!(got.as_deref(), Some("login-token"), "the login opens on the other machine");
        assert_eq!(storage.as_deref(), Some(&b"site storage"[..]), "with its site storage");
    }

    /// What goes up is this machine's cookies as its browser left them: a cookie the site deleted
    /// here is not put back from the server's copy. Only a machine that lost the login sends the
    /// server's copy back instead of its own.
    #[test]
    fn the_cookies_sent_up_are_this_machines_own_unless_it_lost_the_login() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let root = std::env::temp_dir().join(format!("hir-up-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&root).unwrap();
        let id = "up-1";
        let ck = |name: &str| -> cookies::Cookie {
            serde_json::from_value(serde_json::json!({
                "domain": ".shopee.sg", "name": name, "value": "v", "path": "/", "expires": 1893456000.0, "secure": true
            })).unwrap()
        };
        let sent = |bytes: &[u8]| -> Vec<String> {
            let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
            let mut buf = Vec::new();
            z.by_name("portable/Cookies").unwrap().read_to_end(&mut buf).unwrap();
            let p = std::env::temp_dir().join(format!("hir-up-read-{}.db", uuid::Uuid::new_v4()));
            std::fs::write(&p, &buf).unwrap();
            let conn = rusqlite::Connection::open(&p).unwrap();
            let mut st = conn.prepare("SELECT name FROM cookies ORDER BY name").unwrap();
            let names = st.query_map([], |r| r.get::<_, String>(0)).unwrap().filter_map(|r| r.ok()).collect();
            drop(st);
            drop(conn);
            let _ = std::fs::remove_file(&p);
            names
        };
        store::set_data_root(Some(root.clone()));
        let mut st = crate::profile::StoredProfile::default();
        st.meta.id = id.to_string();
        crate::profile::save_raw(&mut st).unwrap();
        let udd = store::user_data_root().unwrap().join(id);

        // First upload: the server now holds SPC_F, SPC_ST and an old device id.
        cookies::import(id, &[ck("SPC_F"), ck("SPC_ST"), ck("OLD_DEVICE")]).unwrap();
        let _ = build_bundle(id).unwrap();
        // The site deleted OLD_DEVICE here.
        let _ = std::fs::remove_dir_all(udd.join("Default"));
        cookies::import(id, &[ck("SPC_F"), ck("SPC_ST")]).unwrap();
        let second = sent(&build_bundle(id).unwrap());
        // This machine then lost the login altogether.
        let _ = std::fs::remove_dir_all(udd.join("Default"));
        cookies::import(id, &[]).unwrap();
        let third = sent(&build_bundle(id).unwrap());

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&root);
        assert_eq!(second, vec!["SPC_F", "SPC_ST"], "a cookie deleted here does not come back from the server's copy");
        assert_eq!(third, vec!["SPC_F", "SPC_ST"], "a machine that lost the login sends the server's copy back");
    }

    /// The cookies that arrive replace the ones here whole: one browser's state, the one that
    /// matches the site storage arriving with them — merged, a site saw one machine's device id
    /// beside another's storage (Shopee logged such profiles out). A copy from a machine that lost
    /// the login (under half the long-lived cookies here) is refused, so it cannot log out the rest.
    #[test]
    fn an_arriving_login_replaces_the_one_here_whole_unless_it_lost_the_login() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-merge-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-merge-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "merge-1";
        let ck = |name: &str, value: &str| -> cookies::Cookie {
            serde_json::from_value(serde_json::json!({
                "domain": ".facebook.com", "name": name, "value": value, "path": "/", "expires": 1893456000.0, "secure": true
            })).unwrap()
        };
        let make = |root: &std::path::Path| {
            store::set_data_root(Some(root.to_path_buf()));
            let mut st = crate::profile::StoredProfile::default();
            st.meta.id = id.to_string();
            crate::profile::save_raw(&mut st).unwrap();
        };
        let value_of = |name: &str| cookies::export(id).unwrap().into_iter().find(|c| c.name == name).map(|c| c.value);
        let pause = || std::thread::sleep(Duration::from_millis(30));

        // 1. This machine (B) has the newer c_user; the incoming copy (A) has an older one and a
        //    cookie B lacks.
        make(&a);
        cookies::import(id, &[ck("c_user", "from-A-older"), ck("only_a", "a")]).unwrap();
        let from_a = build_bundle(id).unwrap();
        pause();
        make(&b);
        cookies::import(id, &[ck("c_user", "from-B-newer"), ck("only_b", "b")]).unwrap();
        apply_bundle(id, &from_a).unwrap();
        let newer_here_wins = (value_of("c_user"), value_of("only_a"), value_of("only_b"));
        let key_check = log_tail(30);

        // 2. The other way round: the incoming c_user is the newer one.
        make(&b);
        let _ = std::fs::remove_dir_all(store::user_data_root().unwrap().join(id));
        cookies::import(id, &[ck("c_user", "from-B-older")]).unwrap();
        pause();
        make(&a);
        let _ = std::fs::remove_dir_all(store::user_data_root().unwrap().join(id));
        cookies::import(id, &[ck("c_user", "from-A-newer")]).unwrap();
        let from_a2 = build_bundle(id).unwrap();
        make(&b);
        apply_bundle(id, &from_a2).unwrap();
        let newer_incoming_wins = value_of("c_user");

        // 3. An empty incoming login takes nothing away.
        make(&a);
        let _ = std::fs::remove_dir_all(store::user_data_root().unwrap().join(id));
        cookies::import(id, &[]).unwrap();
        let empty = build_bundle(id).unwrap();
        make(&b);
        apply_bundle(id, &empty).unwrap();
        let after_empty = value_of("c_user");

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert!(
            key_check.contains("of this machine's own 2 sealed values, 2 can be opened with the key assumed here") && !key_check.contains("NONE of them"),
            "the log says the assumed key opens this machine's own cookies: {key_check}"
        );
        assert_eq!(newer_here_wins.0.as_deref(), Some("from-A-older"), "the arriving copy is taken as it was left");
        assert_eq!(newer_here_wins.1.as_deref(), Some("a"), "with every cookie it holds");
        assert_eq!(newer_here_wins.2, None, "and nothing of this machine's mixed into it");
        assert_eq!(newer_incoming_wins.as_deref(), Some("from-A-newer"), "a newer incoming cookie does replace an older one");
        assert_eq!(after_empty.as_deref(), Some("from-A-newer"), "an empty login takes nothing away");
    }

    /// A row this machine's key cannot open (sealed by another key: what a Mac browser writes with
    /// its Keychain key, before it is told to use the fixed one) used to win the merge whenever it
    /// was the newer, and the cookie that could be opened never got in. Such rows are dropped first.
    /// (Only meaningful where keys differ from one data folder to the next: Windows.)
    #[cfg(windows)]
    #[test]
    fn a_newer_row_this_machine_cannot_open_does_not_block_the_one_that_arrives() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-purge-a-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-purge-b-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "purge-1";
        let cookie: cookies::Cookie = serde_json::from_value(serde_json::json!({
            "domain": ".facebook.com", "name": "c_user", "value": "100555", "path": "/", "expires": 1893456000.0, "secure": true
        })).unwrap();

        // The machine that is logged in; its raw (sealed with ITS key) database is kept aside.
        store::set_data_root(Some(a.clone()));
        let mut st = crate::profile::StoredProfile::default();
        st.meta.id = id.to_string();
        crate::profile::save_raw(&mut st).unwrap();
        cookies::import(id, &[cookie]).unwrap();
        let udd_a = store::user_data_root().unwrap().join(id);
        let foreign_db = std::fs::read(cookies::cookie_db(&udd_a)).unwrap();
        let bundle = build_bundle(id).unwrap();

        // This machine: the same cookie, same age, but sealed with a key that is not this machine's.
        store::set_data_root(Some(b.clone()));
        let mut st_b = crate::profile::StoredProfile::default();
        st_b.meta.id = id.to_string();
        crate::profile::save_raw(&mut st_b).unwrap();
        let live = store::user_data_root().unwrap().join(id).join("Default/Network/Cookies");
        std::fs::create_dir_all(live.parent().unwrap()).unwrap();
        std::fs::write(&live, &foreign_db).unwrap();

        apply_bundle(id, &bundle).unwrap();
        let got = cookies::export(id).unwrap().into_iter().find(|c| c.name == "c_user").map(|c| c.value);
        let log = log_tail(30);

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert_eq!(got.as_deref(), Some("100555"), "the cookie that arrives must be the one that can be read: {log}");
        assert!(log.contains("replaced by the arriving copy, whole"), "and the log says what was done: {log}");
    }

    /// A copy that was restored by an earlier build may have its login in the wrong place or sealed
    /// with the wrong key. "Nothing new on the server" must not keep it that way: the first open after
    /// the upgrade takes the full copy once.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_copy_restored_by_an_older_build_is_pulled_in_full_once_before_it_may_be_skipped() {
        with_synced_profile(|_base, _token, cookies| async move {
            checkout("sess-1").await.expect("open");
            std::fs::write(&cookies, "logged-in").unwrap();
            checkin("sess-1").await.expect("close");
            tokio::time::sleep(Duration::from_millis(30)).await;

            // As written by a build before SYNC_FMT existed.
            update_state(|st| { st.items.get_mut("sess-1").unwrap().fmt = 0; });
            checkout("sess-1").await.expect("reopen");
            let last = log_tail(1);
            assert!(last.contains("download") && !last.contains("already up to date"), "{last}");
            checkin("sess-1").await.expect("close");
            tokio::time::sleep(Duration::from_millis(30)).await;

            // Recorded the current way, it may skip again.
            checkout("sess-1").await.expect("reopen again");
            assert!(log_tail(1).contains("already up to date"), "{}", log_tail(1));
        }).await;
    }

    /// The admin removes a member. Before, the member's machine merely switched sync off and every
    /// profile it had downloaded stayed fully usable. Now the first call that comes back 401 deletes
    /// the team's profiles from that machine — browser data, trash copy, the proxies that came with
    /// them — and leaves what was only ever local.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn removing_a_member_takes_the_team_profiles_off_their_machine() {
        with_synced_profile(|base, admin_token, _cookies| async move {
            // A staff member, and this machine becomes theirs.
            let c = reqwest::Client::new();
            let made: serde_json::Value = c.put(format!("{base}/admin/members")).bearer_auth(&admin_token)
                .json(&serde_json::json!({"name": "staff", "role": "admin"})).send().await.unwrap().json().await.unwrap();
            let (staff_token, staff_id) = (made["token"].as_str().unwrap().to_string(), made["id"].as_str().unwrap().to_string());
            // The profile is the team's: it is in a folder the server's owner made (a profile in no
            // folder would be the staff member's own, and would never have gone to the team).
            let made_folder = c.put(format!("{base}/admin/folders")).bearer_auth(&admin_token)
                .json(&serde_json::json!({"name": "Team"})).send().await.unwrap();
            assert!(made_folder.status().is_success(), "{}", made_folder.status());
            crate::profile::set_folder("sess-1", "Team").unwrap();
            let mut s = settings::load().unwrap();
            s.sync.token = Some(staff_token);
            settings::save(&s).unwrap();

            // A team profile on this machine (it syncs), a local-only one, and a team proxy.
            checkout("sess-1").await.expect("the member opens a team profile");
            checkin("sess-1").await.expect("and closes it");
            let mut local_only = crate::profile::StoredProfile::default();
            local_only.meta.id = "mine-only".into();
            crate::profile::save_raw(&mut local_only).unwrap();
            let team_proxy = crate::proxy::upsert(crate::proxy::ProxyEntry {
                id: String::new(), name: "from the team".into(), kind: crate::proxy::ProxyKind::Http,
                host: "203.0.113.5".into(), port: 3128, username: "u".into(), password: "p".into(),
                country: String::new(), notes: String::new(),
            }).unwrap();
            update_state(|st| { st.team_proxies.insert(team_proxy.id.clone()); });
            assert!(crate::profile::load_raw("sess-1").is_ok());

            // The admin removes the member.
            let gone = c.post(format!("{base}/admin/members/{staff_id}/delete")).bearer_auth(&admin_token).send().await.unwrap();
            assert!(gone.status().is_success(), "{}", gone.status());

            // The next thing the machine does is refused, and that is enough.
            assert!(checkout("sess-1").await.is_err(), "the removed member's token is refused");
            let started = std::time::Instant::now();
            while crate::profile::load_raw("sess-1").is_ok() && started.elapsed() < Duration::from_secs(10) {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }

            let udd = store::user_data_root().unwrap().join("sess-1");
            assert!(crate::profile::load_raw("sess-1").is_err(), "the team profile is gone from this machine");
            assert!(!udd.exists(), "and so is its browser data");
            assert!(crate::profile::load_raw("mine-only").is_ok(), "a profile that was only ever local stays");
            assert!(crate::proxy::get(&team_proxy.id).unwrap().is_none(), "the proxy that came with the team is removed");
            let st = load_state();
            assert!(st.items.is_empty() && st.pending.is_empty() && st.team_proxies.is_empty(), "no trace of the team's profiles in the sync state");
            let s = settings::load().unwrap();
            assert!(!s.sync.enabled && s.sync.token.is_none(), "sync is off and the token gone");
            assert!(log_tail(10).contains("removed from the team"), "{}", log_tail(10));
        }).await;
    }

    /// What happened to Huy: a manager joined with profiles of his own and every one of them went
    /// to the team, and every admin's machine took them down. Now only the profile in a folder the
    /// team has goes up; his others stay on his machine. An admin added under their own name does
    /// not see the folder he made for himself — a copy they took down earlier goes to their trash —
    /// while the server's owner still sees everything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_members_own_profiles_stay_theirs_and_other_admins_do_not_get_them() {
        with_synced_profile(|base, admin_token, _cookies| async move {
            let c = reqwest::Client::new();
            let member = |name: &'static str, role: &'static str| {
                let (c, base, admin_token) = (c.clone(), base.clone(), admin_token.clone());
                async move {
                    let v: serde_json::Value = c.put(format!("{base}/admin/members")).bearer_auth(&admin_token)
                        .json(&serde_json::json!({"name": name, "role": role})).send().await.unwrap().json().await.unwrap();
                    v["token"].as_str().unwrap().to_string()
                }
            };
            let huy = member("Huy", "manager").await;
            let home = member("CuongHome", "admin").await;
            let use_token = |t: &str| {
                let mut s = settings::load().unwrap();
                s.sync.token = Some(t.to_string());
                settings::save(&s).unwrap();
            };
            let profile = |id: &str, folder: &str| {
                let mut st = crate::profile::StoredProfile::default();
                st.meta.id = id.into();
                st.meta.folder = folder.into();
                crate::profile::save_raw(&mut st).unwrap();
            };
            let names = |v: serde_json::Value, list: &str, key: &str| -> Vec<String> {
                v[list].as_array().unwrap().iter().map(|x| x[key].as_str().unwrap().to_string()).collect()
            };

            // Huy's machine joins. He makes a folder of his own on the server and has three profiles.
            use_token(&huy);
            let made = c.put(format!("{base}/admin/folders")).bearer_auth(&huy).json(&serde_json::json!({"name": "HuyFb"})).send().await.unwrap();
            assert!(made.status().is_success(), "{}", made.status());
            profile("huy-fb", "HuyFb");
            profile("huy-loose", "");
            profile("huy-here", "OnlyOnThisMachine");
            sync_round().await.expect("a round on Huy's machine");
            let on_server = names(c.get(format!("{base}/profiles")).bearer_auth(&admin_token).send().await.unwrap().json().await.unwrap(), "profiles", "id");
            assert!(on_server.contains(&"huy-fb".to_string()), "the profile in his team folder goes up: {on_server:?}");
            assert!(!on_server.contains(&"huy-loose".to_string()), "one in no folder stays on his machine: {on_server:?}");
            assert!(!on_server.contains(&"huy-here".to_string()), "one in a folder that is only on his machine stays there: {on_server:?}");

            // Another admin, added under their own name, does not see Huy's folder or its profile.
            let home_folders = names(c.get(format!("{base}/admin/folders")).bearer_auth(&home).send().await.unwrap().json().await.unwrap(), "folders", "name");
            assert!(!home_folders.contains(&"HuyFb".to_string()), "{home_folders:?}");
            let home_profiles = names(c.get(format!("{base}/profiles")).bearer_auth(&home).send().await.unwrap().json().await.unwrap(), "profiles", "id");
            assert!(!home_profiles.contains(&"huy-fb".to_string()), "{home_profiles:?}");
            let bundle = c.get(format!("{base}/profiles/huy-fb/bundle")).bearer_auth(&home).send().await.unwrap();
            assert_eq!(bundle.status().as_u16(), 404, "nor can they download it");
            // The server's owner still sees everything.
            let all_folders = names(c.get(format!("{base}/admin/folders")).bearer_auth(&admin_token).send().await.unwrap().json().await.unwrap(), "folders", "name");
            assert!(all_folders.contains(&"HuyFb".to_string()), "{all_folders:?}");

            // That admin's machine had taken the profile down before this change: its copy goes to
            // the trash there at the next round; the profiles that were only ever on it stay.
            use_token(&home);
            sync_round().await.expect("a round on the admin's machine");
            assert!(crate::profile::load_raw("huy-fb").is_err(), "Huy's profile is no longer in the admin's list");
            assert!(crate::trash::list().unwrap().iter().any(|t| t.id == "huy-fb"), "it is in the trash, not lost");
            assert!(!load_state().items.contains_key("huy-fb"), "and forgotten by the sync");
            assert!(crate::profile::load_raw("huy-loose").is_ok() && crate::profile::load_raw("huy-here").is_ok(), "nothing else is touched");
            // The team still has it, for Huy.
            let still = names(c.get(format!("{base}/profiles")).bearer_auth(&huy).send().await.unwrap().json().await.unwrap(), "profiles", "id");
            assert!(still.contains(&"huy-fb".to_string()), "{still:?}");
        }).await;
    }

    /// The same wipe when the member leaves on their own (the Disconnect button): team profiles
    /// deleted, sync state forgotten.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn wiping_the_team_deletes_its_profiles_and_forgets_the_sync_state() {
        with_synced_profile(|_base, _token, _cookies| async move {
            checkout("sess-1").await.expect("open");
            checkin("sess-1").await.expect("close");
            assert!(crate::profile::load_raw("sess-1").is_ok());
            let n = wipe_team_data().await;
            assert_eq!(n, 1);
            assert!(crate::profile::load_raw("sess-1").is_err());
            assert!(load_state().items.is_empty());
        }).await;
    }

    /// A team profile is opened only while this machine is in the team (or hosts it). A machine that
    /// has left, was removed, or just switched sync off in the settings keeps the files but not the
    /// right to open them from the app.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_team_profile_is_not_opened_by_a_machine_that_is_out_of_the_team() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-access-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        update_state(|st| {
            st.items.insert("team-1".into(), StateItem { remote: "v".into(), at: 1, at_ms: 1, proxy: String::new(), fmt: SYNC_FMT });
        });
        let mut s = settings::load().unwrap();
        s.sync.enabled = false;
        s.server_host.token = None;
        settings::save(&s).unwrap();

        let out_of_team = ensure_access("team-1").is_err();
        let local_is_free = ensure_access("never-synced").is_ok();
        let launch = crate::launch::launch_profile_synced("team-1", false, false, None, 0, "").await;

        let mut in_team = settings::load().unwrap();
        in_team.sync.enabled = true;
        settings::save(&in_team).unwrap();
        let member_ok = ensure_access("team-1").is_ok();

        let mut host = settings::load().unwrap();
        host.sync.enabled = false;
        host.server_host.token = Some("the-servers-own-token".into());
        settings::save(&host).unwrap();
        let host_ok = ensure_access("team-1").is_ok();

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(out_of_team, "out of the team: refused");
        assert!(local_is_free, "a profile that never came from a team is nobody's business");
        let refused = launch.err().map(|e| e.to_string()).unwrap_or_default();
        assert!(refused.contains("thuộc nhóm"), "the launch is refused with a reason: {refused:?}");
        assert!(member_ok, "in the team: allowed");
        assert!(host_ok, "the machine that hosts the team: allowed");
    }

    // ---- a long day across several machines ----

    fn at(root: &std::path::Path) {
        store::set_data_root(Some(root.to_path_buf()));
    }

    fn sim_cookie(name: &str, value: &str) -> cookies::Cookie {
        serde_json::from_value(serde_json::json!({
            "domain": ".facebook.com", "name": name, "value": value, "path": "/", "expires": 1893456000.0, "secure": true
        })).unwrap()
    }

    /// The login this machine's profile holds: the number inside its `c_user` cookie ("u-7" → 7).
    fn sim_login(id: &str) -> Option<u32> {
        let all = cookies::export(id).ok()?;
        all.iter().find(|c| c.name == "c_user").and_then(|c| c.value.strip_prefix("u-")).and_then(|v| v.parse().ok())
    }

    /// The site's own storage (a stand-in for Local Storage): "tok-7" → 7.
    fn sim_token(id: &str) -> Option<u32> {
        let f = store::user_data_root().ok()?.join(id).join("Default/Local Storage/leveldb/000003.log");
        std::fs::read_to_string(f).ok()?.strip_prefix("tok-")?.trim().parse().ok()
    }

    async fn sim_login_on(root: &std::path::Path, id: &str, k: u32) {
        at(root);
        checkout(id).await.expect("open");
        cookies::import(id, &[sim_cookie("c_user", &format!("u-{k}")), sim_cookie("xs", &format!("x-{k}"))]).unwrap();
        let tok = store::user_data_root().unwrap().join(id).join("Default/Local Storage/leveldb/000003.log");
        std::fs::create_dir_all(tok.parent().unwrap()).unwrap();
        std::fs::write(tok, format!("tok-{k}")).unwrap();
        checkin(id).await.expect("close");
    }

    async fn sim_visit_on(root: &std::path::Path, id: &str) {
        at(root);
        checkout(id).await.expect("open");
        checkin(id).await.expect("close");
    }

    /// A machine whose login cannot be restored (what a Mac whose browser seals with another key
    /// looks like to the launcher): it opens the profile, finds no cookies it can use, and closes.
    async fn sim_broken_visit_on(root: &std::path::Path, id: &str) {
        at(root);
        checkout(id).await.expect("open");
        let udd = store::user_data_root().unwrap().join(id);
        let _ = std::fs::remove_file(udd.join("Default/Network/Cookies"));
        let _ = std::fs::remove_file(udd.join("Default/Cookies"));
        checkin(id).await.expect("close");
    }

    /// Several machines share one profile through the team server for a long, random stretch: logins
    /// on two healthy machines, visits, background rounds, and a third machine that cannot restore
    /// the login and keeps pushing what it has. A healthy machine must never lose a login it had
    /// (or see an older one come back over a newer), and a machine added at the end must start from
    /// the latest login — the server's copy must not have been emptied by the broken machine.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_long_day_of_logins_and_syncs_never_costs_a_healthy_machine_its_login() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-sim-{}", uuid::Uuid::new_v4()));
        for d in ["srv", "A", "B", "C", "W"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        // Puts everything back even if an assertion below stops the test: left in place, the
        // server and its data folder would bleed into every test that runs after this one.
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                crate::team_server::set_server_dir_for_tests(None);
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(tmp.clone());
        crate::team_server::set_server_dir_for_tests(Some(tmp.join("srv")));
        at(&tmp.join("srv"));
        let token = "sim-token-123456789";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let id = "sim-1";
        let setup = |name: &str| {
            at(&tmp.join(name));
            let mut s = settings::load().unwrap();
            s.sync.enabled = true;
            s.sync.server_url = Some(base.clone());
            s.sync.token = Some(token.to_string());
            s.sync.device_name = Some(format!("machine-{name}"));
            s.sync.slim_local = false;
            settings::save(&s).unwrap();
        };
        for m in ["A", "B", "C"] {
            setup(m);
        }
        at(&tmp.join("A"));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.config.insert("name".into(), serde_json::json!("Shared account"));
        crate::profile::save_raw(&mut stored).unwrap();

        let mut x: u64 = 0x5eed_1234_abcd_0001;
        let mut next = move |n: u32| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as u32) % n
        };
        let (a, b, c) = (tmp.join("A"), tmp.join("B"), tmp.join("C"));
        let mut latest = 1u32;
        sim_login_on(&a, id, latest).await;
        // What each healthy machine has held, so a step backwards is caught.
        let mut seen: std::collections::HashMap<&str, (u32, u32)> = std::collections::HashMap::new();
        let mut trail: Vec<String> = vec!["A logs in (1)".into()];

        for step in 0..120 {
            let who = ["A", "B", "C"][next(3) as usize];
            let root = tmp.join(who);
            let what = match next(10) {
                0 | 1 if who != "B" => {
                    latest += 1;
                    sim_login_on(&root, id, latest).await;
                    format!("{who} logs in ({latest})")
                }
                2..=5 => {
                    if who == "B" { sim_broken_visit_on(&root, id).await } else { sim_visit_on(&root, id).await }
                    format!("{who} opens and closes")
                }
                _ => {
                    at(&root);
                    let _ = sync_round().await;
                    format!("{who} background round")
                }
            };
            trail.push(format!("{step}: {what}"));
            tokio::time::sleep(Duration::from_millis(3)).await;

            // Healthy machines only.
            for (m, root) in [("A", &a), ("C", &c)] {
                at(root);
                let (login, token) = (sim_login(id), sim_token(id));
                if let Some((had_login, had_token)) = seen.get(m).copied() {
                    assert!(login.is_some_and(|k| k >= had_login), "{m} lost or went back on its login (had {had_login}, now {login:?}) after: {}", trail.join(" | "));
                    assert!(token.is_some_and(|k| k >= had_token), "{m}'s site storage went back (had {had_token}, now {token:?}) after: {}", trail.join(" | "));
                }
                if let (Some(l), Some(t)) = (login, token) {
                    let e = seen.entry(m).or_insert((0, 0));
                    *e = (e.0.max(l), e.1.max(t));
                }
            }
        }

        // The broken machine pushes last, and then a machine that has never seen the profile joins.
        sim_login_on(&a, id, latest + 1).await;
        latest += 1;
        sim_broken_visit_on(&b, id).await;
        sim_visit_on(&c, id).await;
        at(&c);
        let c_after = (sim_login(id), sim_token(id));
        setup("W");
        at(&tmp.join("W"));
        checkout(id).await.expect("a new machine opens the profile");
        let w_login = sim_login(id);
        let w_token = sim_token(id);
        let _ = checkin(id).await;

        assert_eq!(c_after.0, Some(latest), "a healthy machine ends on the latest login");
        assert_eq!(c_after.1, Some(latest), "and the latest site storage");
        assert_eq!(w_login, Some(latest), "a machine added at the end starts logged in: the broken machine's pushes did not empty the server's copy");
        assert_eq!(w_token, Some(latest));
    }

    /// A machine that has just joined takes down every profile of the team in one go — the one a
    /// colleague has open right now included — with its login, and a normal round after that
    /// finds nothing left to fetch.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn joining_a_team_takes_every_profile_down_even_one_that_is_open_elsewhere() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-join-{}", uuid::Uuid::new_v4()));
        for d in ["srv", "A", "W"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        crate::team_server::set_server_dir_for_tests(Some(tmp.join("srv")));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                crate::team_server::set_server_dir_for_tests(None);
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(tmp.clone());
        at(&tmp.join("srv"));
        let token = "join-token-123456789";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let setup = |name: &str| {
            at(&tmp.join(name));
            let mut s = settings::load().unwrap();
            s.sync.enabled = true;
            s.sync.server_url = Some(base.clone());
            s.sync.token = Some(token.to_string());
            s.sync.device_name = Some(format!("machine-{name}"));
            s.sync.slim_local = false;
            settings::save(&s).unwrap();
        };
        setup("A");
        at(&tmp.join("A"));
        let ids = ["join-1", "join-2", "join-3"];
        for id in ids {
            let mut stored = crate::profile::StoredProfile::default();
            stored.meta.id = id.to_string();
            stored.config.insert("name".into(), serde_json::json!(id));
            crate::profile::save_raw(&mut stored).unwrap();
        }
        let a = tmp.join("A");
        for (k, id) in ids.iter().enumerate() {
            sim_login_on(&a, id, k as u32 + 1).await;
        }
        // A colleague has the third open right now.
        at(&a);
        checkout("join-3").await.expect("open on A");

        // A new machine joins.
        setup("W");
        at(&tmp.join("W"));
        let taken = pull_everything().await.expect("first download");
        assert_eq!(taken, 3, "all three came down, the open one too");
        for (k, id) in ids.iter().enumerate() {
            assert!(crate::profile::load_raw(id).is_ok(), "{id} is on the new machine");
            assert_eq!(sim_login(id), Some(k as u32 + 1), "{id} came with its login");
        }
        assert_eq!(pull_everything().await.expect("again"), 0, "nothing is missing the second time");
        assert_eq!(sync_round().await.expect("round"), 0, "and a round has nothing to fetch for the profiles it holds");
    }

    /// Leaving the team takes back what the team gave the machine and nothing else: a profile that
    /// was here before it joined stays, with its folder — even though it was uploaded to the team
    /// too. A person who chooses to keep everything keeps everything.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn leaving_the_team_keeps_the_profiles_that_were_here_before_it_and_their_folders() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-leave-{}", uuid::Uuid::new_v4()));
        for d in ["srv", "A", "W"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        crate::team_server::set_server_dir_for_tests(Some(tmp.join("srv")));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                crate::team_server::set_server_dir_for_tests(None);
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(tmp.clone());
        at(&tmp.join("srv"));
        let token = "leave-token-123456789";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let join = |name: &str| {
            at(&tmp.join(name));
            let mut s = settings::load().unwrap();
            s.sync.enabled = true;
            s.sync.server_url = Some(base.clone());
            s.sync.token = Some(token.to_string());
            s.sync.device_name = Some(format!("machine-{name}"));
            s.sync.slim_local = false;
            settings::save(&s).unwrap();
        };
        let leave_settings = |name: &str| {
            at(&tmp.join(name));
            let mut s = settings::load().unwrap();
            s.sync.enabled = false;
            s.sync.server_url = None;
            s.sync.token = None;
            settings::save(&s).unwrap();
        };
        let make = |id: &str, folder: &str| {
            let mut stored = crate::profile::StoredProfile::default();
            stored.meta.id = id.to_string();
            stored.meta.folder = folder.to_string();
            stored.config.insert("name".into(), serde_json::json!(id));
            crate::profile::save_raw(&mut stored).unwrap();
        };
        // The team has two profiles, made on machine A.
        join("A");
        at(&tmp.join("A"));
        make("team-1", "Nhóm");
        make("team-2", "Nhóm");
        sim_login_on(&tmp.join("A"), "team-1", 1).await;
        sim_login_on(&tmp.join("A"), "team-2", 2).await;

        // W has a profile of its own, in a personal folder, from before it joins.
        at(&tmp.join("W"));
        make("mine-1", "Của tôi");
        cookies::import("mine-1", &[sim_cookie("c_user", "u-9"), sim_cookie("xs", "x-9")]).unwrap();
        join("W");
        note_joined();
        assert_eq!(pull_everything().await.expect("download"), 2, "the team's two came down");
        let _ = sync_round().await; // sends mine-1 up as well
        assert!(load_state().items.contains_key("mine-1"), "it was uploaded: the state knows it");

        // Leaving: the team's profiles go, W's own stays — folder and login included.
        leave_settings("W");
        let gone = wipe_team_data().await;
        assert_eq!(gone, 2, "only what the team gave");
        assert!(crate::profile::load_raw("team-1").is_err() && crate::profile::load_raw("team-2").is_err());
        let mine = crate::profile::load_raw("mine-1").expect("its own profile stays");
        assert_eq!(mine.meta.folder, "Của tôi", "with its personal folder");
        assert_eq!(sim_login("mine-1"), Some(9), "and its login");
        assert!(load_state().items.is_empty(), "nothing is left of the team in the state");
        assert!(ensure_access("mine-1").is_ok(), "and it opens: it is nobody's but its owner's now");

        // Joining again and then choosing to keep everything keeps everything.
        join("W");
        note_joined();
        assert_eq!(pull_everything().await.expect("download again"), 2);
        leave_settings("W");
        forget_team();
        for id in ["team-1", "team-2", "mine-1"] {
            assert!(crate::profile::load_raw(id).is_ok(), "{id} was kept");
            assert!(ensure_access(id).is_ok(), "and opens");
        }
        assert!(load_state().items.is_empty());
    }

    /// An open profile is marked as "this machine holds the newer copy" from the moment it opens
    /// until its close has reached the server: a computer switched off in between (before or in the
    /// middle of the upload) leaves the mark, and the next open keeps this machine's login instead
    /// of taking the server's older copy over it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_profile_is_marked_unsaved_from_open_to_a_finished_close() {
        with_synced_profile(|_base, _token, _cookies| async move {
            checkout("sess-1").await.expect("open");
            assert!(load_state().pending.contains("sess-1"), "open: the newer copy is here, not on the server");
            checkin("sess-1").await.expect("close");
            assert!(!load_state().pending.contains("sess-1"), "closed and saved: the mark is gone");

            // Power cut: opened, never closed.
            checkout("sess-1").await.expect("open again");
            assert!(load_state().pending.contains("sess-1"));
            // The next start finds the mark, and the next open keeps this machine's session.
            checkout("sess-1").await.expect("open after the cut");
            checkin("sess-1").await.expect("close");
            assert!(!load_state().pending.contains("sess-1"));
        }).await;
    }

    /// One profile that is both closing and being uploaded is one profile of work, not two.
    #[test]
    fn a_profile_that_is_closing_and_uploading_counts_once() {
        let id = "count-once-1";
        crate::process::closing_begin(id);
        let guard = try_begin(id, "push").expect("free");
        let other = try_begin("count-once-2", "push").expect("free");
        let pulling = try_begin("count-once-3", "pull").expect("free");
        let ids = working_ids();
        assert!(ids.contains(id) && ids.contains("count-once-2"));
        assert!(!ids.contains("count-once-3"), "a profile being brought down is not work that must not be cut short");
        assert_eq!(ids.iter().filter(|i| i.starts_with("count-once-")).count(), 2, "{ids:?}");
        drop(guard);
        drop(other);
        drop(pulling);
        crate::process::closing_end(id);
        assert!(!working_ids().iter().any(|i| i.starts_with("count-once-")));
    }

    /// A proxy set on one machine must survive another machine, that has not heard of it, closing
    /// the profile afterwards. (It did not: the machine that uploaded last decided the binding, the
    /// profile came up without its proxy on the next open, and with the machine's own address a
    /// logged-in Google account was logged out.)
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_proxy_set_on_one_machine_is_not_undone_by_another_closing_the_profile_later() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-px-{}", uuid::Uuid::new_v4()));
        for d in ["srv", "A", "B"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        crate::team_server::set_server_dir_for_tests(Some(tmp.join("srv")));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                crate::team_server::set_server_dir_for_tests(None);
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(tmp.clone());
        at(&tmp.join("srv"));
        let token = "px-token-123456789";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let setup = |name: &str| {
            at(&tmp.join(name));
            let mut s = settings::load().unwrap();
            s.sync.enabled = true;
            s.sync.server_url = Some(base.clone());
            s.sync.token = Some(token.to_string());
            s.sync.device_name = Some(format!("machine-{name}"));
            s.sync.slim_local = false;
            settings::save(&s).unwrap();
        };
        let (a, b) = (tmp.join("A"), tmp.join("B"));
        let id = "px-1";
        setup("A");
        setup("B");
        at(&a);
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.config.insert("name".into(), serde_json::json!("Proxied"));
        crate::profile::save_raw(&mut stored).unwrap();
        sim_login_on(&a, id, 1).await;
        let proxy_of = |root: &std::path::Path| {
            at(root);
            crate::profile::load_raw(id).unwrap().meta.proxy_id
        };
        // B has the profile, without a proxy, and has it open.
        at(&b);
        checkout(id).await.expect("B opens");
        assert_eq!(proxy_of(&b), None);

        // Meanwhile a person on A binds a proxy. A cannot send it: B has the profile open.
        at(&a);
        let p1 = crate::proxy::upsert(crate::proxy::ProxyEntry {
            id: String::new(), name: "the proxy".into(), kind: crate::proxy::ProxyKind::Http,
            host: "203.0.113.7".into(), port: 8080, username: "u".into(), password: "p".into(),
            country: String::new(), notes: String::new(),
        }).unwrap();
        let mut p = crate::profile::load_raw(id).unwrap();
        crate::profile::bind_proxy_stamped(&mut p.meta, Some(p1.id.clone()));
        crate::profile::save_raw(&mut p).unwrap();
        let _ = sync_round().await;

        // B closes: its own copy, with no proxy, goes up.
        at(&b);
        checkin(id).await.expect("B closes");

        // A hears of B's upload. B's binding is older, so A's stays — and goes up on the next round.
        at(&a);
        let _ = sync_round().await;
        assert_eq!(proxy_of(&a), Some(p1.id.clone()), "the proxy set here was undone by the older upload");
        let _ = sync_round().await;
        assert!(!load_state().pending.contains(id), "the newer binding was sent");

        // B opens again and finds the proxy.
        at(&b);
        checkout(id).await.expect("B opens again");
        let got = crate::profile::load_raw(id).unwrap().meta.proxy_id.and_then(|pid| crate::proxy::get(&pid).ok().flatten());
        assert_eq!(got.map(|p| p.host), Some("203.0.113.7".to_string()), "the other machine got the proxy");
        checkin(id).await.expect("B closes");
        // And a stale close after that does not undo it either.
        at(&a);
        let _ = sync_round().await;
        assert_eq!(proxy_of(&a), Some(p1.id), "the proxy is still there");
    }

    /// Three machines share one profile through a long, random day: logins, proxies bound and
    /// unbound, ordinary visits, background rounds — and power cuts, where a machine opens the
    /// profile (sometimes logs in first) and is never closed. Once every machine has been through a
    /// last open and close, they must all hold the newest login and the proxy that was set last: no
    /// machine's older copy, uploaded late, may undo a newer change.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn machines_converge_on_the_newest_login_and_proxy_after_a_random_day_with_power_cuts() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-day-{}", uuid::Uuid::new_v4()));
        for d in ["srv", "A", "B", "C"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        crate::team_server::set_server_dir_for_tests(Some(tmp.join("srv")));
        struct Cleanup(std::path::PathBuf);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                crate::team_server::set_server_dir_for_tests(None);
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _cleanup = Cleanup(tmp.clone());
        at(&tmp.join("srv"));
        let token = "day-token-123456789";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let id = "day-1";
        for m in ["A", "B", "C"] {
            at(&tmp.join(m));
            let mut s = settings::load().unwrap();
            s.sync.enabled = true;
            s.sync.server_url = Some(base.clone());
            s.sync.token = Some(token.to_string());
            s.sync.device_name = Some(format!("machine-{m}"));
            s.sync.slim_local = false;
            settings::save(&s).unwrap();
            for (pid, host) in [("px-a", "203.0.113.1"), ("px-b", "203.0.113.2")] {
                crate::proxy::upsert(crate::proxy::ProxyEntry {
                    id: pid.into(), name: pid.into(), kind: crate::proxy::ProxyKind::Http, host: host.into(), port: 8080,
                    username: "u".into(), password: "p".into(), country: String::new(), notes: String::new(),
                }).unwrap();
            }
        }
        let root = |m: &str| tmp.join(m);
        at(&root("A"));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.config.insert("name".into(), serde_json::json!("A day"));
        crate::profile::save_raw(&mut stored).unwrap();
        sim_login_on(&root("A"), id, 1).await;

        let mut x: u64 = 0x0dd5_eed5_1234_9876;
        let mut next = move |n: u32| {
            x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            ((x >> 33) as u32) % n
        };
        let mut latest = 1u32;
        let mut expected_proxy: Option<&str> = None;
        let mut trail: Vec<String> = Vec::new();
        for step in 0..240 {
            let m = ["A", "B", "C"][next(3) as usize];
            at(&root(m));
            let what = match next(12) {
                // an ordinary visit
                0..=1 => {
                    let ok = checkout(id).await.is_ok();
                    if ok { let _ = checkin(id).await; }
                    format!("{m} visits ({})", if ok { "ok" } else { "profile is open elsewhere" })
                }
                // a login, closed properly
                2 => {
                    if checkout(id).await.is_ok() {
                        latest += 1;
                        cookies::import(id, &[sim_cookie("c_user", &format!("u-{latest}")), sim_cookie("xs", &format!("x-{latest}"))]).unwrap();
                        let _ = checkin(id).await;
                        format!("{m} logs in ({latest})")
                    } else { format!("{m} could not open to log in") }
                }
                // a login, then the computer is switched off before the close reaches the team
                3 => {
                    if checkout(id).await.is_ok() {
                        latest += 1;
                        cookies::import(id, &[sim_cookie("c_user", &format!("u-{latest}")), sim_cookie("xs", &format!("x-{latest}"))]).unwrap();
                        format!("{m} logs in ({latest}) and is switched off")
                    } else { format!("{m} could not open to log in") }
                }
                // a person binds or unbinds a proxy (the profile has to be here first)
                4..=6 => {
                    let choice = [Some("px-a"), Some("px-b"), None][next(3) as usize];
                    if crate::profile::load_raw(id).is_ok() {
                        let mut p = crate::profile::load_raw(id).unwrap();
                        crate::profile::bind_proxy_stamped(&mut p.meta, choice.map(String::from));
                        crate::profile::save_raw(&mut p).unwrap();
                        expected_proxy = choice;
                        format!("{m} binds {choice:?}")
                    } else { format!("{m} has no copy yet") }
                }
                // a power cut with the profile open and nothing done
                7..=8 => {
                    let ok = checkout(id).await.is_ok();
                    format!("{m} opens and is switched off ({})", if ok { "ok" } else { "refused" })
                }
                _ => {
                    let _ = sync_round().await;
                    format!("{m} background round")
                }
            };
            trail.push(format!("{step}: {what}"));
            tokio::time::sleep(Duration::from_millis(3)).await;

            // Now and then everything is brought to rest — every machine opens and closes the
            // profile, with rounds between, so no profile is left open — and then they must agree.
            if (step + 1) % 40 == 0 {
                settle(&[root("A"), root("B"), root("C")], id).await;
                for m in ["A", "B", "C"] {
                    at(&root(m));
                    let proxy = crate::profile::load_raw(id).unwrap().meta.proxy_id;
                    assert_eq!(proxy.as_deref(), expected_proxy, "{m}'s proxy at step {step}: {}", trail.join(" | "));
                    assert_eq!(sim_login(id), Some(latest), "{m}'s login at step {step}: {}", trail.join(" | "));
                }
            }
        }
    }

    /// Every machine opens and closes the profile, three times around, with rounds between.
    async fn settle(roots: &[std::path::PathBuf], id: &str) {
        for _ in 0..3 {
            for r in roots {
                at(r);
                let _ = sync_round().await;
                if checkout(id).await.is_ok() {
                    let _ = checkin(id).await;
                }
                let _ = sync_round().await;
            }
        }
    }

    /// The time zone, language and location a profile's "auto" came out as travel with it, and
    /// the newer pin wins when two machines made one.
    #[test]
    fn the_pinned_time_zone_and_language_travel_with_the_profile_and_the_newer_pin_wins() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-pin-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        struct Reset(std::path::PathBuf);
        impl Drop for Reset {
            fn drop(&mut self) {
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _reset = Reset(tmp.clone());
        let id = "pin-1";
        let make = |root: &std::path::Path| {
            at(root);
            let mut stored = crate::profile::StoredProfile::default();
            stored.meta.id = id.to_string();
            stored.config.insert("name".into(), serde_json::json!("Pinned"));
            stored.config.insert("timezone".into(), serde_json::json!("auto"));
            crate::profile::save_raw(&mut stored).unwrap();
        };
        let pin = |tz: &str, at_ms: u64| crate::profile::FpPin {
            proxy: "px-1".into(), timezone: tz.into(), locale: "vi-VN".into(), lat: Some(21.0), lng: Some(105.8), at: at_ms,
        };
        let bundle_of = |root: &std::path::Path| {
            at(root);
            build_bundle(id).unwrap()
        };
        let pin_of = |root: &std::path::Path| {
            at(root);
            crate::profile::load_raw(id).unwrap().meta.pin
        };
        let (a, b) = (tmp.join("A"), tmp.join("B"));
        make(&a);
        make(&b);
        at(&a);
        crate::profile::set_fp_pin(id, pin("Asia/Bangkok", 100)).unwrap();

        // B has none: it takes A's.
        let from_a = bundle_of(&a);
        at(&b);
        apply_bundle(id, &from_a).unwrap();
        assert_eq!(pin_of(&b), Some(pin("Asia/Bangkok", 100)));

        // B makes a newer one (the proxy changed there): A's older bundle does not undo it.
        at(&b);
        crate::profile::set_fp_pin(id, pin("Asia/Ho_Chi_Minh", 200)).unwrap();
        at(&b);
        apply_bundle(id, &from_a).unwrap();
        assert_eq!(pin_of(&b), Some(pin("Asia/Ho_Chi_Minh", 200)));

        // A takes B's newer one, and an edit of the profile in the editor keeps the pin.
        let from_b = bundle_of(&b);
        at(&a);
        apply_bundle(id, &from_b).unwrap();
        assert_eq!(pin_of(&a), Some(pin("Asia/Ho_Chi_Minh", 200)));
        at(&a);
        let mut edited = crate::profile::load_raw(id).unwrap();
        edited.meta.pin = None; // the editor's form does not carry it
        edited.config.insert("notes".into(), serde_json::json!("edited"));
        crate::profile::save_raw(&mut edited).unwrap();
        assert_eq!(pin_of(&a), Some(pin("Asia/Ho_Chi_Minh", 200)), "saving the profile in the editor must not lose the pin");
    }

    /// The extensions a profile loads travel with it, and the newer change wins: an extension added
    /// to every profile here is not undone by another machine, that had not heard of it, uploading
    /// the profile afterwards; and where neither side has a stamp the lists are united.
    #[test]
    fn an_extension_added_here_is_not_undone_by_an_older_upload_from_another_machine() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-extsync-{}", uuid::Uuid::new_v4()));
        for d in ["A", "B"] {
            std::fs::create_dir_all(tmp.join(d)).unwrap();
        }
        struct Reset(std::path::PathBuf);
        impl Drop for Reset {
            fn drop(&mut self) {
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _reset = Reset(tmp.clone());
        let id = "ext-1";
        let make = |root: &std::path::Path| {
            at(root);
            let mut stored = crate::profile::StoredProfile::default();
            stored.meta.id = id.to_string();
            stored.config.insert("name".into(), serde_json::json!("Extended"));
            crate::profile::save_raw(&mut stored).unwrap();
        };
        let list_of = |root: &std::path::Path| {
            at(root);
            crate::profile::load_raw(id).unwrap().meta.extensions
        };
        let bundle_of = |root: &std::path::Path| {
            at(root);
            build_bundle(id).unwrap()
        };
        let (a, b) = (tmp.join("A"), tmp.join("B"));
        make(&a);
        make(&b);

        // A adds an extension to every profile; B has not heard of it.
        at(&a);
        assert_eq!(crate::profile::add_extension_to_all("ext-x").unwrap(), 1);
        let from_b_old = bundle_of(&b);

        // B's older upload arrives at A: A keeps its list, and holds the newer copy.
        at(&a);
        apply_bundle(id, &from_b_old).unwrap();
        assert_eq!(list_of(&a), vec!["ext-x".to_string()], "the extension was undone by the older upload");
        assert!(load_state().pending.contains(id), "the newer list is to be sent up");

        // A's bundle reaches B: B takes it, stamp included, so a later upload of B's keeps it.
        let from_a = bundle_of(&a);
        at(&b);
        apply_bundle(id, &from_a).unwrap();
        assert_eq!(list_of(&b), vec!["ext-x".to_string()]);
        let from_b_new = bundle_of(&b);
        at(&a);
        apply_bundle(id, &from_b_new).unwrap();
        assert_eq!(list_of(&a), vec!["ext-x".to_string()]);

        // Lists nobody has stamped (older builds) are united, never replaced.
        let (c, d) = (tmp.join("A"), tmp.join("B"));
        at(&c);
        let mut p = crate::profile::load_raw(id).unwrap();
        p.meta.extensions = vec!["old-1".into()];
        p.meta.extensions_at = 0;
        crate::profile::save_raw_exact(&mut p).unwrap();
        at(&d);
        let mut q = crate::profile::load_raw(id).unwrap();
        q.meta.extensions = vec!["old-2".into()];
        q.meta.extensions_at = 0;
        crate::profile::save_raw_exact(&mut q).unwrap();
        let from_d = bundle_of(&d);
        at(&c);
        apply_bundle(id, &from_d).unwrap();
        let mut united = list_of(&c);
        united.sort();
        assert_eq!(united, vec!["old-1".to_string(), "old-2".to_string()]);
    }

    /// The refusal to open a profile names the member, in words the UI turns into a sentence —
    /// and an older server that only knows machine names still gets a readable message.
    #[test]
    fn the_refusal_to_open_names_the_member() {
        let by = serde_json::json!({"holder": "DESKTOP-F3N1GCR", "by": "Ann", "self": false});
        assert_eq!(in_use_message(&by), "this profile is in use by Ann — try again once they close it");
        let me = serde_json::json!({"holder": "MacBook-Air", "by": "Ann", "self": true});
        assert!(in_use_message(&me).starts_with("this profile is in use by you on another machine"));
        let old = serde_json::json!({"holder": "DESKTOP-F3N1GCR"});
        assert!(in_use_message(&old).contains("DESKTOP-F3N1GCR"));
        assert!(in_use_message(&serde_json::json!({})).contains("another member"));
        let saving = serde_json::json!({"holder": "PC", "by": "Ann", "self": false, "phase": "saving"});
        assert_eq!(in_use_message(&saving), "this profile is being saved by Ann — try again in a moment");
        let mine = serde_json::json!({"holder": "PC", "by": "Ann", "self": true, "phase": "saving"});
        assert!(in_use_message(&mine).starts_with("this profile is being saved by you on another machine"));
    }

    /// After the browser threw away cookies it could not read, the next open of every profile
    /// downloads in full instead of trusting that nothing changed.
    #[test]
    fn forcing_a_full_pull_makes_every_profile_download_again() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-repull-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        struct Reset(std::path::PathBuf);
        impl Drop for Reset {
            fn drop(&mut self) {
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _reset = Reset(tmp);
        update_state(|s| {
            s.items.insert("a".into(), StateItem { remote: "v1".into(), at: 5, at_ms: 5000, proxy: String::new(), fmt: SYNC_FMT });
            s.items.insert("b".into(), StateItem { remote: "v2".into(), at: 6, at_ms: 6000, proxy: String::new(), fmt: SYNC_FMT });
        });
        force_repull();
        let st = load_state();
        assert!(st.items.values().all(|k| k.at_ms == 0), "no profile is trusted to be up to date");
        assert_eq!(st.items["a"].remote, "v1", "what the server version was is kept");
    }

    /// A computer switched off under the browser can leave its cookie file damaged, missing, or
    /// without the login. The copy kept beside it puts the login back — and does nothing while the
    /// live file still has it, or when there is no copy to put back.
    #[test]
    fn the_logins_lost_with_the_computer_are_put_back_from_the_saved_copy() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-keep-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        struct Reset(std::path::PathBuf);
        impl Drop for Reset {
            fn drop(&mut self) {
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _reset = Reset(tmp.clone());

        let id = "keep-1";
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored).unwrap();
        let udd = store::user_data_root().unwrap().join(id);
        let live = cookies::cookie_db(&udd);
        let sites = |n: u32| -> Vec<cookies::Cookie> {
            let mut v = vec![sim_cookie("c_user", "u-5"), sim_cookie("xs", "x-5")];
            for i in 0..n {
                let mut c = sim_cookie(&format!("SID{i}"), "g");
                c.domain = ".google.com".into();
                v.push(c);
            }
            v
        };

        assert!(cookies::restore_if_lost(id).is_none(), "no copy, nothing to put back");
        cookies::import(id, &sites(6)).unwrap();
        assert!(cookies::snapshot(id).unwrap(), "a profile with logins is copied");
        assert!(cookies::restore_if_lost(id).is_none(), "the live file still has them");

        // The file is damaged.
        std::fs::write(&live, b"this is not a database").unwrap();
        assert!(cookies::snapshot(id).is_ok_and(|made| !made), "a damaged file never replaces the good copy");
        let note = cookies::restore_if_lost(id).expect("restored");
        assert!(note.contains("unreadable"), "{note}");
        assert_eq!(sim_login(id), Some(5));
        assert_eq!(cookies::export(id).unwrap().len(), 8, "Gmail's cookies came back with Facebook's");

        // The file is gone.
        std::fs::remove_file(&live).unwrap();
        assert!(cookies::restore_if_lost(id).expect("restored").contains("missing"));
        assert_eq!(cookies::export(id).unwrap().len(), 8);

        // The file is there but emptied down to a stray cookie or two.
        std::fs::remove_file(&live).unwrap();
        cookies::import(id, &[sim_cookie("fr", "other")]).unwrap();
        assert!(cookies::snapshot(id).is_ok_and(|made| !made), "an emptied file never replaces the good copy");
        assert!(cookies::restore_if_lost(id).expect("restored").contains("down to"));
        assert_eq!(cookies::export(id).unwrap().len(), 8);

        // Logging out of one site changes nothing: most of the file is still there.
        cookies::import(id, &sites(6)).unwrap();
        assert!(cookies::restore_if_lost(id).is_none());
        let line = cookies::census(id);
        assert!(line.contains("c_user=yes") && line.contains("xs=yes") && line.contains("saved copy"), "{line}");
        assert!(line.contains("Google SID=no") && line.contains("Shopee SPC_ST=no"), "{line}");

    }

    /// "Why am I logged out on this machine?" has an answer in the sync log: how many cookies a
    /// bundle was made with, how many were restored here, and — the case that left a Mac logged
    /// out with nothing to show for it — when a bundle carried no login at all.
    #[test]
    fn the_sync_log_says_what_travelled_and_what_was_missing() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-loga-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-logb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "trail-1";

        store::set_data_root(Some(a.clone()));
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored).unwrap();
        let cookie: cookies::Cookie = serde_json::from_value(serde_json::json!({
            "domain": ".facebook.com", "name": "c_user", "value": "100099", "path": "/", "expires": 1893456000.0, "secure": true
        })).unwrap();
        cookies::import(id, &[cookie]).unwrap();
        let bytes = build_bundle(id).unwrap();
        let made = log_tail(50);

        // Another machine takes it: the login is restored, and the log counts it.
        store::set_data_root(Some(b.clone()));
        let mut stored_b = crate::profile::StoredProfile::default();
        stored_b.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored_b).unwrap();
        apply_bundle(id, &bytes).unwrap();
        let restored = log_tail(50);

        // A bundle from before logins could travel: nothing to restore, and the log says so.
        let mut old = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut old);
            zip.start_file("user-data/Default/Bookmarks", zip::write::SimpleFileOptions::default()).unwrap();
            zip.write_all(b"x").unwrap();
            zip.finish().unwrap();
        }
        apply_bundle(id, &old.into_inner()).unwrap();
        let after_old = log_tail(50);

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);

        assert!(made.contains("portable/Cookies: 1 rows, 1 made portable, 0 dropped"), "{made}");
        assert!(restored.contains("restored Default/Network/Cookies: 1 values sealed for this machine"), "{restored}");
        assert!(!restored.contains("carries no portable cookies"), "a bundle with a login must not say it has none: {restored}");
        assert!(after_old.contains("carries no portable cookies") && after_old.contains("NOT restored"), "{after_old}");
    }

    /// An older build sent `Local State` and the sealed databases raw. Taking them would put
    /// the other machine's key over this one's, so a bundle's copies of them are ignored.
    #[test]
    fn an_older_bundles_raw_sealed_files_are_not_applied() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-oldb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        store::set_data_root(Some(a.clone()));
        let id = "old-1";
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        crate::profile::save_raw(&mut stored).unwrap();
        let udd = store::user_data_root().unwrap().join(id);
        std::fs::create_dir_all(udd.join("Default")).unwrap();
        std::fs::write(udd.join("Local State"), "MY-OWN-KEY").unwrap();
        std::fs::write(udd.join("Default/Bookmarks"), "old").unwrap();

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("user-data/Local State", opts).unwrap();
            zip.write_all(b"THEIR-KEY").unwrap();
            zip.start_file("user-data/Default/Bookmarks", opts).unwrap();
            zip.write_all(b"new").unwrap();
            zip.finish().unwrap();
        }
        apply_bundle(id, &buf.into_inner()).unwrap();
        let key = std::fs::read_to_string(udd.join("Local State")).unwrap();
        let marks = std::fs::read_to_string(udd.join("Default/Bookmarks")).unwrap();

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        assert_eq!(key, "MY-OWN-KEY", "this machine's key must survive a pull");
        assert_eq!(marks, "new", "ordinary files still come across");
    }

    /// An extension removed from the library leaves every profile, and a team bundle that still
    /// carries it (an older one, or one changed later on a machine that has not heard) does not
    /// put it back. Importing it again lifts that.
    #[test]
    fn a_removed_extension_does_not_come_back_with_the_team() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-exra-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-exrb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let src = std::env::temp_dir().join(format!("hir-exrs-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("manifest.json"), "{\"name\":\"rm\",\"version\":\"1\"}").unwrap();
        let ids = ["profile-exr-1", "profile-exr-2"];

        // Both machines: two profiles using the extension.
        let mut ext = String::new();
        for root in [&a, &b] {
            store::set_data_root(Some(root.clone()));
            ext = crate::extensions::import(&src).unwrap().id;
            for id in ids {
                let mut stored = crate::profile::StoredProfile::default();
                stored.meta.id = id.to_string();
                stored.meta.extensions = vec![ext.clone()];
                stored.config.insert("name".into(), serde_json::json!(id));
                crate::profile::save_raw(&mut stored).unwrap();
            }
        }
        store::set_data_root(Some(a.clone()));
        let old_bundle = build_bundle(ids[0]).unwrap();

        // Machine B removes it from the library.
        store::set_data_root(Some(b.clone()));
        let dropped = crate::extensions::delete(&ext).unwrap();
        let uses = |id: &str| crate::profile::load_raw(id).unwrap().meta.extensions;
        let gone_here = dropped == 2 && uses(ids[0]).is_empty() && uses(ids[1]).is_empty()
            && !store::extensions_dir().unwrap().join(&ext).exists();

        // A's bundle from before, then one A changed after the removal: neither brings it back.
        apply_bundle(ids[0], &old_bundle).unwrap();
        let after_old = uses(ids[0]).is_empty() && !store::extensions_dir().unwrap().join(&ext).exists();
        store::set_data_root(Some(a.clone()));
        std::thread::sleep(Duration::from_millis(5));
        let mut p = crate::profile::load_raw(ids[1]).unwrap();
        p.meta.extensions_at = crate::profile::now_ms();
        crate::profile::save_raw_exact(&mut p).unwrap();
        let newer_bundle = build_bundle(ids[1]).unwrap();
        store::set_data_root(Some(b.clone()));
        apply_bundle(ids[1], &newer_bundle).unwrap();
        let after_newer = uses(ids[1]).is_empty() && !store::extensions_dir().unwrap().join(&ext).exists();

        // Imported again on purpose: it is a library extension again.
        let back = crate::extensions::import(&src).unwrap().id == ext && !crate::extensions::removed().contains(&ext);

        store::set_data_root(None);
        for d in [&a, &b, &src] {
            let _ = std::fs::remove_dir_all(d);
        }
        assert!(gone_here, "delete takes it off every profile and out of the library");
        assert!(after_old, "an older team bundle brought it back");
        assert!(after_newer, "a newer team bundle still listing it brought it back");
        assert!(back, "importing it again lifts the removal");
    }

    /// Extensions ride inside the profile's own bundle: a machine that never had
    /// them installs them on pull, leaves identical ones alone, and replaces changed ones.
    #[test]
    fn extensions_travel_inside_the_profile_bundle() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let a = std::env::temp_dir().join(format!("hir-exta-{}", uuid::Uuid::new_v4()));
        let b = std::env::temp_dir().join(format!("hir-extb-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        let id = "profile-ext-1";

        // Machine A: a profile that uses one extension (stored under its canonical id).
        store::set_data_root(Some(a.clone()));
        let staging = store::extensions_dir().unwrap().join("staging");
        std::fs::create_dir_all(staging.join("_locales/vi")).unwrap();
        std::fs::write(staging.join("manifest.json"), "{\"name\":\"x\",\"version\":\"1\"}").unwrap();
        std::fs::write(staging.join("_locales/vi/messages.json"), "{}").unwrap();
        let ext = crate::extensions::canonical_id(&staging).unwrap();
        let ext = ext.as_str();
        let ext_dir = store::extensions_dir().unwrap().join(ext);
        std::fs::rename(&staging, &ext_dir).unwrap();
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = id.to_string();
        stored.meta.extensions = vec![ext.to_string()];
        stored.config.insert("name".into(), serde_json::json!("P"));
        crate::profile::save_raw(&mut stored).unwrap();
        let bytes = build_bundle(id).unwrap();

        // Machine B: nothing installed yet.
        store::set_data_root(Some(b.clone()));
        apply_bundle(id, &bytes).unwrap();
        let dst = store::extensions_dir().unwrap().join(ext);
        let installed = dst.join("manifest.json").exists() && dst.join("_locales/vi/messages.json").exists();
        let uses = crate::profile::load_raw(id).map(|p| p.meta.extensions).unwrap_or_default();

        // Identical bundle again: untouched (the marker survives). Changed manifest: replaced.
        let stamp = || std::fs::metadata(dst.join("manifest.json")).unwrap().modified().unwrap();
        let before = stamp();
        std::thread::sleep(Duration::from_millis(1100));
        apply_bundle(id, &bytes).unwrap();
        let untouched = stamp() == before;
        store::set_data_root(Some(a.clone()));
        std::fs::write(ext_dir.join("manifest.json"), "{\"name\":\"x\",\"version\":\"2.0\"}").unwrap();
        let bytes2 = build_bundle(id).unwrap();
        store::set_data_root(Some(b.clone()));
        apply_bundle(id, &bytes2).unwrap();
        let replaced = std::fs::read_to_string(dst.join("manifest.json")).unwrap().contains("\"2.0\"");

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&a);
        let _ = std::fs::remove_dir_all(&b);
        assert!(installed, "extension was not installed from the bundle");
        assert_eq!(uses, vec![ext.to_string()], "profile should keep using the extension");
        assert!(untouched, "an identical extension was needlessly rewritten");
        assert!(replaced, "a changed extension was not replaced");
    }

    /// A pulled bundle must replace whole databases, not blend into the local
    /// files, must bring the open tabs along, and must leave caches alone.
    #[test]
    fn apply_bundle_replaces_databases_and_carries_tabs() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-sync-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        let id = "test-profile-1";

        // Stale local state from an earlier session on this machine.
        let udd = store::user_data_root().unwrap().join(id);
        for (rel, body) in [
            ("Default/Sessions/Tabs_OLD", "old tabs"),
            ("Default/Local Storage/leveldb/000003.ldb", "stale table"),
            ("Default/Cache/keep-me", "cache"),
        ] {
            let p = udd.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, body).unwrap();
        }

        // The other machine's bundle: new tabs, a new database generation.
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            let mut put = |name: &str, body: &str| {
                zip.start_file(name, opts).unwrap();
                zip.write_all(body.as_bytes()).unwrap();
            };
            put("proxy.json", "null");
            put("user-data/Default/Sessions/Tabs_NEW", "youtube tab");
            put("user-data/Default/Session Storage/000010.ldb", "tab storage");
            put("user-data/Default/Local Storage/leveldb/000007.ldb", "fresh table");
            put("user-data/Default/Top Sites", "top");
            zip.finish().unwrap();
        }
        apply_bundle(id, &buf.into_inner()).expect("apply");

        let exists = |rel: &str| udd.join(rel).exists();
        let ok = exists("Default/Sessions/Tabs_NEW")
            && exists("Default/Session Storage/000010.ldb")
            && exists("Default/Local Storage/leveldb/000007.ldb")
            && exists("Default/Top Sites")
            && !exists("Default/Sessions/Tabs_OLD")
            && !exists("Default/Local Storage/leveldb/000003.ldb")
            && exists("Default/Cache/keep-me");
        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&tmp);
        assert!(ok, "bundle was blended into stale local files or dropped the open tabs");
    }

    /// The real server on a random port, driven through the client functions:
    /// shared library, deletion tombstone, and the change-notification channel.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn server_library_tombstone_and_events() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-srv-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        let token = "test-token-1234";
        let port = crate::team_server::start(0, token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");

        // Library: upload, list, download.
        library_put(&base, token, "fingerprints", "fp1", b"zipbytes".to_vec()).await.unwrap();
        library_put(&base, token, "fingerprints", "fp0", b"{}".to_vec()).await.unwrap();
        let fp_ids = library_ids(&base, token, "fingerprints").await.unwrap();
        let got = library_get(&base, token, "fingerprints", "fp1").await.unwrap();
        // Extensions are not a server-side library any more: they ride with the profile.
        // The team's bookmark list is one item of its own kind.
        library_put(&base, token, "bookmarks", "list", br#"{"updated_ms":5,"bookmarks":[]}"#.to_vec()).await.unwrap();
        assert_eq!(library_get(&base, token, "bookmarks", "list").await.unwrap(), br#"{"updated_ms":5,"bookmarks":[]}"#.to_vec());
        let bad_kind = library_ids(&base, token, "extensions").await.is_err();
        let bad_token = library_ids(&base, "wrong-token-000", "fingerprints").await.is_err();

        // Events: baseline, then an upload wakes a waiting client.
        let (pos, _) = wait_for_events(&base, token, None).await.unwrap();
        let waiter = {
            let (b, t) = (base.clone(), token.to_string());
            tokio::spawn(async move { wait_for_events(&b, &t, Some(pos)).await })
        };
        tokio::time::sleep(Duration::from_millis(300)).await;
        library_put(&base, token, "fingerprints", "fp2", b"more".to_vec()).await.unwrap();
        let (new_pos, ids) = tokio::time::timeout(Duration::from_secs(5), waiter).await
            .expect("waiter woke up in time").unwrap().unwrap();

        // Deletion leaves a tombstone the listing reports.
        let c = client();
        let del = c.post(format!("{base}/profiles/p-1/delete")).bearer_auth(token)
            .json(&serde_json::json!({"holder": "machine-a"})).send().await.unwrap();
        let list: serde_json::Value = c.get(format!("{base}/profiles")).bearer_auth(token)
            .send().await.unwrap().json().await.unwrap();
        let row = list["profiles"].as_array().unwrap().iter().find(|r| r["id"] == "p-1").cloned();

        let _ = crate::team_server::stop();
        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(fp_ids.contains("fp1") && fp_ids.contains("fp0"));
        assert_eq!(got, b"zipbytes");
        assert!(bad_kind && bad_token, "bad kind / bad token must be refused");
        assert!(new_pos > pos && ids.iter().any(|i| i == "lib:fingerprints/fp2"), "{ids:?}");
        assert!(del.status().is_success());
        let row = row.expect("tombstone listed");
        assert_eq!(row["deleted"], true);
        assert_eq!(row["updatedBy"], "machine-a");
    }

    /// A member disabled or deleted from above leaves this machine holding a
    /// token the server no longer recognises. The very next call that notices
    /// (here, `list_remote`, one of a few entry points instrumented for this)
    /// must switch sync off locally right away — not just report an error and
    /// keep quietly retrying with the same dead token forever.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_401_from_the_team_server_disables_sync_locally() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-kick-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));

        let real_token = "server-admin-token-1234";
        let port = crate::team_server::start(0, real_token.to_string()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");

        let mut s = settings::load().unwrap();
        s.sync.enabled = true;
        s.sync.server_url = Some(base.clone());
        // A token the server has never heard of, exactly what a disabled or
        // deleted member's now-stale token looks like from this machine.
        s.sync.token = Some("a-token-the-server-does-not-know".to_string());
        settings::save(&s).unwrap();

        let err = list_remote().await;

        // The refusal is checked a few more times before it counts.
        let started = std::time::Instant::now();
        while settings::load().unwrap().sync.enabled && started.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let after = settings::load().unwrap();

        let _ = crate::team_server::stop();
        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(err.is_err(), "an unrecognised token must be refused");
        assert!(!after.sync.enabled, "sync should be switched off locally once the token is rejected");
        assert_eq!(after.sync.server_url, None);
        assert_eq!(after.sync.token, None);
    }

    /// Runs `body` against a live team server, with this machine set up as
    /// "machine-a" and one profile ("sess-1") holding a login cookie.
    async fn with_synced_profile<F, Fut>(body: F)
    where
        F: FnOnce(String, String, std::path::PathBuf) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-sess-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));
        // A body that stops on a failed assertion must still stop the server and put the data
        // root back, or the tests that run after it start against a server that is already up.
        struct Teardown(std::path::PathBuf);
        impl Drop for Teardown {
            fn drop(&mut self) {
                let _ = crate::team_server::stop();
                store::set_data_root(None);
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _teardown = Teardown(tmp.clone());
        // A test that switched its server off must not make the next one open offline.
        note_server_up();
        if let Ok(mut set) = offline_opened().lock() {
            set.clear();
        }
        let token = "session-test-token-1234".to_string();
        let port = crate::team_server::start(0, token.clone()).await.expect("start");
        let base = format!("http://127.0.0.1:{port}");
        let mut s = settings::load().unwrap();
        s.sync.enabled = true;
        s.sync.server_url = Some(base.clone());
        s.sync.token = Some(token.clone());
        s.sync.device_name = Some("machine-a".into());
        s.sync.slim_local = false;
        settings::save(&s).unwrap();
        let mut stored = crate::profile::StoredProfile::default();
        stored.meta.id = "sess-1".into();
        stored.config.insert("name".into(), serde_json::json!("Session test"));
        crate::profile::save_raw(&mut stored).unwrap();
        // Stand-in for "the login": a file that travels as it is. The real cookie and
        // password databases are sealed per machine and travel as portable copies, which
        // have their own tests (`logins_are_resealed_for_the_receiving_machine`).
        let cookies = store::user_data_root().unwrap().join("sess-1/Default/Bookmarks");
        std::fs::create_dir_all(cookies.parent().unwrap()).unwrap();
        std::fs::write(&cookies, "logged-out").unwrap();

        body(base, token, cookies).await;
    }

    /// The cookie file inside the bundle the server currently holds.
    async fn server_cookie(base: &str, token: &str) -> String {
        let bytes = client().get(format!("{base}/profiles/sess-1/bundle")).bearer_auth(token)
            .send().await.unwrap().bytes().await.unwrap();
        let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes.to_vec())).unwrap();
        let mut f = z.by_name("user-data/Default/Bookmarks").unwrap();
        let mut out = String::new();
        f.read_to_string(&mut out).unwrap();
        out
    }

    /// A profile that has been logged into carries megabytes of state (local
    /// storage, IndexedDB, cookies). axum caps a request body at 2 MB unless told
    /// otherwise, so the server refused every such close with 413 — a fresh,
    /// empty profile saved fine, a logged-in one never did, and the next open
    /// pulled the old empty copy back over it: "log in, close, reopen, logged out".
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_logged_in_profile_bigger_than_two_megabytes_saves_and_comes_back() {
        with_synced_profile(|base, token, cookies| async move {
            checkout("sess-1").await.expect("open");
            // Incompressible, so the zipped bundle really is ~6 MB.
            let big: Vec<u8> = (0..400_000).flat_map(|_| *uuid::Uuid::new_v4().as_bytes()).collect();
            let idb = cookies.parent().unwrap().join("IndexedDB/https_mail.google.com_0.indexeddb.leveldb/000005.ldb");
            std::fs::create_dir_all(idb.parent().unwrap()).unwrap();
            std::fs::write(&idb, &big).unwrap();
            std::fs::write(&cookies, "logged-in").unwrap();
            assert!(build_bundle("sess-1").unwrap().len() > 3_000_000, "the bundle must really exceed axum's 2 MB default");

            checkin("sess-1").await.expect("a big logged-in profile must save on close");
            assert_eq!(server_cookie(&base, &token).await, "logged-in");

            // Wipe the local copy the way a fresh machine (or a pull) would find it,
            // then open again: everything comes back from the server.
            std::fs::remove_file(&idb).unwrap();
            std::fs::write(&cookies, "logged-out").unwrap();
            checkout("sess-1").await.expect("reopen");
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in");
            assert_eq!(std::fs::read(&idb).unwrap(), big);
        }).await;
    }

    /// The team's server is one of the team's computers; when it loses power, a profile this
    /// machine has still opens and closes, and what was done meanwhile reaches the server once it
    /// is back.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_profile_opens_and_closes_while_the_server_is_off_and_syncs_when_it_is_back() {
        with_synced_profile(|base, token, cookies| async move {
            checkout("sess-1").await.expect("open");
            checkin("sess-1").await.expect("close");
            let port: u16 = base.rsplit(':').next().unwrap().parse().unwrap();

            crate::team_server::stop().unwrap();
            tokio::time::sleep(Duration::from_millis(300)).await;
            checkout("sess-1").await.expect("opens from this machine's copy while the server is off");
            assert!(load_state().pending.contains("sess-1"));
            std::fs::write(&cookies, "logged-in-offline").unwrap();
            let e = checkin("sess-1").await.expect_err("nothing can be sent while the server is off");
            assert!(server_unreachable(&e), "{e:#}");
            assert!(load_state().pending.contains("sess-1"), "the close is kept here");
            // Opening again does not wait for the dead server a second time.
            let t2 = std::time::Instant::now();
            checkout("sess-1").await.expect("reopen offline");
            assert!(t2.elapsed() < Duration::from_secs(2), "took {:?}", t2.elapsed());
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in-offline");
            let _ = checkin("sess-1").await;

            crate::team_server::start(port, token.clone()).await.expect("server back");
            sync_round().await.expect("round once the server is back");
            assert_eq!(server_cookie(&base, &token).await, "logged-in-offline");
            assert!(!load_state().pending.contains("sess-1"));
            // And it opens normally again, locked on the server.
            checkout("sess-1").await.expect("open online");
            assert!(offline_opened().lock().unwrap().is_empty());
        }).await;
    }

    /// A profile this machine has never had cannot open while the server is off.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_profile_never_had_here_does_not_open_while_the_server_is_off() {
        with_synced_profile(|_base, _token, cookies| async move {
            checkout("sess-1").await.expect("open");
            checkin("sess-1").await.expect("close");
            crate::team_server::stop().unwrap();
            std::fs::remove_dir_all(cookies.parent().unwrap()).unwrap();
            let e = checkout("sess-1").await.expect_err("nothing to open");
            assert!(format!("{e:#}").contains("chưa có bản nào"), "{e:#}");
        }).await;
    }

    /// The lock a profile opens under lasts 6 hours and nothing renewed it, so a
    /// profile left open past that could not be saved on close — silently — and
    /// the next open pulled the older server copy over the fresh login. Closing
    /// now renews the lock first, so a lapsed (or forgotten) lock no longer
    /// costs the session.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_saves_the_session_even_after_the_lock_lapsed() {
        with_synced_profile(|base, token, cookies| async move {
            checkout("sess-1").await.expect("open");
            std::fs::write(&cookies, "logged-in").unwrap();
            // The lock lapses / the server forgets it while the profile is open.
            unlock(&base, &token, "sess-1", "machine-a").await.unwrap();

            checkin("sess-1").await.expect("close saves despite the lost lock");

            assert_eq!(server_cookie(&base, &token).await, "logged-in");
            assert!(!load_state().pending.contains("sess-1"));
        }).await;
    }

    /// If a close cannot be saved, the next open must not replace this
    /// machine's newer copy (the login) with the older one on the server; the
    /// following successful close then saves it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_close_is_not_overwritten_by_the_next_open() {
        with_synced_profile(|base, token, cookies| async move {
            checkout("sess-1").await.expect("open");
            checkin("sess-1").await.expect("first close");
            assert_eq!(server_cookie(&base, &token).await, "logged-out");

            // Second session: log in, but another device grabs the lock before the close.
            checkout("sess-1").await.expect("reopen");
            std::fs::write(&cookies, "logged-in").unwrap();
            unlock(&base, &token, "sess-1", "machine-a").await.unwrap();
            let steal = client().post(format!("{base}/profiles/sess-1/lock")).bearer_auth(&token)
                .json(&serde_json::json!({"holder": "machine-b"})).send().await.unwrap();
            assert!(steal.status().is_success());

            assert!(checkin("sess-1").await.is_err(), "close cannot be saved while another device holds it");
            assert!(load_state().pending.contains("sess-1"));
            assert_eq!(server_cookie(&base, &token).await, "logged-out", "server still has the old copy");

            // Meanwhile someone with edit rights changes the profile's configuration on
            // the server (machine-b holds the lock, so its upload is accepted).
            let original = crate::profile::load_raw("sess-1").unwrap();
            let mut edited = original.clone();
            edited.config.insert("name".into(), serde_json::json!("Renamed by admin"));
            crate::profile::save_raw(&mut edited).unwrap();
            let edited_bundle = build_bundle("sess-1").unwrap();
            let mut restore = original.clone();
            crate::profile::save_raw(&mut restore).unwrap();
            let put = client().put(format!("{base}/profiles/sess-1/bundle")).bearer_auth(&token)
                .header("X-Sync-Holder", "machine-b").body(edited_bundle).send().await.unwrap();
            assert!(put.status().is_success(), "{}", put.status());

            // The other device lets go; this machine opens the profile again.
            unlock(&base, &token, "sess-1", "machine-b").await.unwrap();
            checkout("sess-1").await.expect("reopen again");
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in", "the login survived the reopen");
            let cfg_name = crate::profile::load_raw("sess-1").unwrap().config.get("name").and_then(|v| v.as_str()).map(String::from);
            assert_eq!(cfg_name.as_deref(), Some("Renamed by admin"), "the configuration still follows the server");

            checkin("sess-1").await.expect("close saves now");
            assert_eq!(server_cookie(&base, &token).await, "logged-in");
            assert!(!load_state().pending.contains("sess-1"));
        }).await;
    }

    /// Opening a profile used to download the whole bundle every time, even on the machine that
    /// closed it a minute ago — seconds spent fetching what was already there. A machine whose
    /// copy is untouched since its last sync now gets "304, nothing new" and goes straight on; a
    /// copy that changed here since is still replaced by the server's, as before.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn reopening_where_it_was_closed_downloads_nothing_and_a_local_change_pulls_again() {
        with_synced_profile(|_base, _token, cookies| async move {
            checkout("sess-1").await.expect("open");
            std::fs::write(&cookies, "logged-in").unwrap();
            checkin("sess-1").await.expect("close");
            tokio::time::sleep(Duration::from_millis(30)).await;

            // Nothing changed on this machine since the close: nothing is downloaded or applied.
            checkout("sess-1").await.expect("reopen");
            let log = log_tail(40);
            assert!(log.contains("already up to date"), "{log}");
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in");
            checkin("sess-1").await.expect("close again");
            tokio::time::sleep(Duration::from_millis(30)).await;

            // A change made here and never saved: the next open still takes the server's copy.
            std::fs::write(&cookies, "edited-and-never-saved").unwrap();
            checkout("sess-1").await.expect("reopen after a local change");
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in", "the server's copy came back");
            let log = log_tail(40);
            assert!(log.contains("download") && log.contains("apply"), "{log}");
        }).await;
    }

    /// A server older than this build knows nothing of versions: its lock names none and its bundle
    /// carries no ETag. The client must open the profile exactly as before — whole bundle, applied.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_missing_version_means_the_whole_bundle_is_taken_as_before() {
        with_synced_profile(|base, token, cookies| async move {
            checkout("sess-1").await.expect("open");
            std::fs::write(&cookies, "logged-in").unwrap();
            checkin("sess-1").await.expect("close");
            // This machine has no record of a version it could name (what an older build's state
            // looks like): the bundle is fetched in full, with no If-None-Match.
            update_state(|st| { st.items.remove("sess-1"); });
            std::fs::write(&cookies, "logged-out").unwrap();
            checkout("sess-1").await.expect("reopen");
            assert_eq!(std::fs::read_to_string(&cookies).unwrap(), "logged-in");
            assert_eq!(server_cookie(&base, &token).await, "logged-in");
        }).await;
    }

    fn write_ext(dir: &std::path::Path, name: &str, version: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("manifest.json"), format!("{{\"name\":\"{name}\",\"version\":\"{version}\"}}")).unwrap();
    }

    fn ext_dirs() -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(store::extensions_dir().unwrap()).unwrap()
            .flatten().filter(|e| e.path().is_dir())
            .map(|e| e.file_name().to_string_lossy().to_string()).collect();
        v.sort();
        v
    }

    /// The same extension must exist once per machine: importing it twice,
    /// old random-id copies, and a bundle from another machine all collapse to
    /// one folder, and profiles point at that one id.
    #[test]
    fn an_extension_never_exists_twice() {
        let _g = TEST_ROOT_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = std::env::temp_dir().join(format!("hir-dup-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        store::set_data_root(Some(tmp.clone()));

        // 1. Importing the same extension twice (different source folders).
        let (s1, s2, s3) = (tmp.join("src1"), tmp.join("src2"), tmp.join("src3"));
        write_ext(&s1, "Cool Tool", "1.0");
        write_ext(&s2, "Cool Tool", "1.2");
        write_ext(&s3, "Other Tool", "3.0");
        let e1 = crate::extensions::import(&s1).unwrap();
        let e2 = crate::extensions::import(&s2).unwrap();
        let e3 = crate::extensions::import(&s3).unwrap();
        let after_imports = ext_dirs();
        let version_kept = crate::extensions::version_of(&store::extensions_dir().unwrap().join(&e2.id));

        // 2. Old-style duplicates (random ids) used by two profiles.
        let legacy_a = store::extensions_dir().unwrap().join("aaaaaaaa11111111aaaaaaaa11111111");
        let legacy_b = store::extensions_dir().unwrap().join("bbbbbbbb22222222bbbbbbbb22222222");
        write_ext(&legacy_a, "Legacy Tool", "1.0");
        write_ext(&legacy_b, "Legacy Tool", "2.0");
        for (pid, exts) in [("p-a", vec!["aaaaaaaa11111111aaaaaaaa11111111"]), ("p-b", vec!["bbbbbbbb22222222bbbbbbbb22222222", "aaaaaaaa11111111aaaaaaaa11111111"])] {
            let mut st = crate::profile::StoredProfile::default();
            st.meta.id = pid.to_string();
            st.meta.extensions = exts.into_iter().map(String::from).collect();
            st.config.insert("name".into(), serde_json::json!(pid));
            crate::profile::save_raw(&mut st).unwrap();
        }
        let merged = crate::extensions::canonicalize_all();
        let dirs = ext_dirs();
        let pa = crate::profile::load_raw("p-a").unwrap().meta.extensions;
        let pb = crate::profile::load_raw("p-b").unwrap().meta.extensions;
        let legacy_version = crate::extensions::version_of(&store::extensions_dir().unwrap().join(&pa[0]));

        // 3. A bundle from another machine that already uses the canonical id of
        //    "Legacy Tool" while this machine has another copy under a random id.
        let canon = pa[0].clone();
        let other = tmp.join("other");
        std::fs::create_dir_all(&other).unwrap();
        let mut bundle_stored = crate::profile::StoredProfile::default();
        bundle_stored.meta.id = "p-remote".into();
        bundle_stored.meta.extensions = vec![canon.clone()];
        bundle_stored.config.insert("name".into(), serde_json::json!("R"));
        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default();
            zip.start_file("profile.json", opts).unwrap();
            zip.write_all(serde_json::to_string(&bundle_stored).unwrap().as_bytes()).unwrap();
            zip.start_file(format!("extensions/{canon}/manifest.json"), opts).unwrap();
            zip.write_all(b"{\"name\":\"Legacy Tool\",\"version\":\"1.5\"}").unwrap(); // OLDER than the 2.0 here
            zip.finish().unwrap();
        }
        apply_bundle("p-remote", &buf.into_inner()).unwrap();
        let after_bundle = ext_dirs();
        let downgrade_blocked = crate::extensions::version_of(&store::extensions_dir().unwrap().join(&canon)) == "2.0";
        let remote_uses = crate::profile::load_raw("p-remote").unwrap().meta.extensions;

        store::set_data_root(None);
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(e1.id, e2.id, "same extension imported twice got two ids");
        assert_ne!(e1.id, e3.id);
        assert_eq!(after_imports.len(), 2, "{after_imports:?}");
        assert_eq!(version_kept, "1.2", "the newer import should win");
        assert_eq!(merged, 2, "both legacy copies get renamed/merged");
        assert_eq!(dirs.len(), 3, "two imports + one merged Legacy Tool: {dirs:?}");
        assert_eq!(pa.len(), 1);
        assert_eq!(pb, pa, "p-b listed the extension twice under old ids; now once, same id");
        assert_eq!(legacy_version, "2.0", "the newer legacy copy wins");
        assert_eq!(after_bundle.len(), 3, "the bundle must not add a copy: {after_bundle:?}");
        assert!(downgrade_blocked, "an older bundled copy replaced a newer local one");
        assert_eq!(remote_uses, vec![canon]);
    }

    #[test]
    fn add_file_handles_stored_and_deflated_with_level_1() {
        let tmp = std::env::temp_dir().join(format!("hir-zip-lvl-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let json_p = tmp.join("Preferences");
        let ldb_p = tmp.join("000001.ldb");
        std::fs::write(&json_p, b"{\"ok\":true}").unwrap();
        std::fs::write(&ldb_p, b"snappy-bytes").unwrap();

        let mut buf = std::io::Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buf);
            let opts = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .compression_level(Some(1));
            add_file(&mut zip, &json_p, "user-data/Default/Preferences", opts).unwrap();
            add_file(&mut zip, &ldb_p, "user-data/Default/Local Storage/leveldb/000001.ldb", opts).unwrap();
            zip.finish().unwrap();
        }
        let _ = std::fs::remove_dir_all(&tmp);
        let mut archive = zip::ZipArchive::new(std::io::Cursor::new(buf.into_inner())).unwrap();
        assert_eq!(archive.len(), 2);
        assert_eq!(archive.by_name("user-data/Default/Preferences").unwrap().compression(), zip::CompressionMethod::Deflated);
        assert_eq!(archive.by_name("user-data/Default/Local Storage/leveldb/000001.ldb").unwrap().compression(), zip::CompressionMethod::Stored);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_os_edit_is_pushed_and_survives_immediate_checkout() {
        with_synced_profile(|base, token, _cookies| async move {
            // Baseline: synced profile on the server starts as Windows.
            checkout("sess-1").await.expect("initial open");
            checkin("sess-1").await.expect("initial close");
            let before = crate::profile::load_raw("sess-1").unwrap();
            assert!(!crate::profile::claims_mobile(&before.config));

            // User switches the profile to Android locally and IMMEDIATELY clicks Start
            // (before any background sync_round runs): checkout must push the Android edit
            // instead of pulling the server's stale Windows bundle over it.
            let mut edited = before.clone();
            edited.config.insert(
                "navigator".into(),
                serde_json::json!({
                    "platform": "Android",
                    "user_agent": "Mozilla/5.0 (Linux; Android 10; K) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/158.0.0.0 Mobile Safari/537.36"
                }),
            );
            edited.config.insert("client_hints".into(), serde_json::json!({ "mobile": true }));
            edited.meta.gpu_preset_id = Some("android-anyreal-note56-x".into());
            crate::profile::save_raw(&mut edited).unwrap();
            assert!(load_state().edited.contains("sess-1"));

            checkout("sess-1").await.expect("open right after OS switch");
            let after = crate::profile::load_raw("sess-1").unwrap();
            assert!(crate::profile::claims_mobile(&after.config), "Android edit was overwritten by server's stale Windows copy");
            assert_eq!(after.meta.gpu_preset_id.as_deref(), Some("android-anyreal-note56-x"));
            assert!(!load_state().edited.contains("sess-1"));

            // Server bundle itself now carries Android too.
            let resp = client().get(format!("{base}/profiles/sess-1/bundle")).bearer_auth(&token).send().await.unwrap();
            let bytes = resp.bytes().await.unwrap();
            let mut z = zip::ZipArchive::new(std::io::Cursor::new(bytes)).unwrap();
            let mut pj = String::new();
            std::io::Read::read_to_string(&mut z.by_name("profile.json").unwrap(), &mut pj).unwrap();
            assert!(pj.contains("android-anyreal-note56-x"), "server bundle did not receive Android edit: {pj}");
        }).await;
    }
}
