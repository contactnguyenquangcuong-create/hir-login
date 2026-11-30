//! A closed profile's browser caches, removed.
//!
//! What a browser keeps only to load pages faster — downloaded pages and media, compiled scripts,
//! GPU shaders, the offline copies sites put in Cache Storage — is most of a profile's folder: a
//! profile that makes videos grew to 370 MB, of which logins, extensions and site data were a
//! few tens. None of it goes to the team, and none of it is needed: the next open fetches what it
//! needs again. So it is removed once the profile has closed (and, at startup, from every profile
//! that is not open). Logins, extensions, site data (Local Storage, IndexedDB), history and
//! settings are not touched.
//!
//! Only once they have grown past `KEEP_UNDER` (28/10): removed at every close, a tool that closes
//! and reopens a profile for each job (HirS, every 3-4 minutes) made every open start cold — the
//! site downloaded, its scripts compiled and the GPU shaders rebuilt again, ten profiles at once.

use std::path::Path;

/// Folders the browser rebuilds on its own, relative to the profile's user-data folder.
const CACHES: &[&str] = &[
    "Default/Cache",
    "Default/Code Cache",
    "Default/GPUCache",
    "Default/DawnCache",
    "Default/DawnGraphiteCache",
    "Default/DawnWebGPUCache",
    "Default/Media Cache",
    "Default/Shared Dictionary",
    "Default/Service Worker/CacheStorage",
    "Default/Service Worker/ScriptCache",
    "Default/blob_storage",
    "Default/VideoDecodeStats",
    "Default/Application Cache",
    "Default/Safe Browsing",
    "Default/Site Characteristics Database",
    "Default/BudgetDatabase",
    "Default/Feature Engagement Tracker",
    "Default/shared_proto_db",
    "GrShaderCache",
    "GraphiteDawnCache",
    "ShaderCache",
    "component_crx_cache",
    "extensions_crx_cache",
    "Crashpad",
    "Safe Browsing",
    "Crowd Deny",
    "Subresource Filter",
    "OptimizationHints",
    "ZxcvbnData",
    "MEIPreload",
    "FirstPartySetsPreloaded",
    "PKIMetadata",
    "OriginTrials",
    "TrustTokenKeyCommitments",
    "SafetyTips",
    "SSLErrorAssistant",
    "FileTypePolicies",
    "CertificateRevocation",
    "hyphen-data",
    "SwReporter",
    "InterventionPolicyDatabase",
    "DesktopSharingHub",
    "hir-proxy-ext",
];

/// Caches smaller than this together stay so frequently reopened profiles stay warm;
/// above this threshold (40 MB) they are trimmed automatically on close and startup.
const KEEP_UNDER: u64 = 40_000_000;

/// Removes all rebuildable browser caches and junk files immediately regardless of size
/// (used by `slim_local` after a profile closes and uploads to the team server).
pub fn clean_all(udd: &Path) -> u64 {
    clean_over(udd, 0) + slim(udd)
}

/// Removes the caches of the profile in `udd` once they have grown past `KEEP_UNDER`, unless a
/// browser has it open. Returns the bytes freed.
pub fn clean(udd: &Path) -> u64 {
    clean_over(udd, KEEP_UNDER)
}

fn clean_over(udd: &Path, keep_under: u64) -> u64 {
    if !udd.is_dir() || crate::process::Tracker::user_data_in_use(udd) {
        return 0;
    }
    if CACHES.iter().map(|rel| dir_size(&udd.join(rel))).sum::<u64>() < keep_under {
        return 0;
    }
    let mut freed = 0;
    for rel in CACHES {
        let dir = udd.join(rel);
        if !dir.is_dir() {
            continue;
        }
        let size = dir_size(&dir);
        // A file still held by a process of the browser that is ending stays; the rest goes.
        if crate::winfs::remove_dir_all(&dir).is_ok() || !dir.exists() {
            freed += size;
        } else {
            freed += size.saturating_sub(dir_size(&dir));
        }
    }
    freed
}

/// Cleans the caches of every profile that is not open, one at a time, gently. Run once, a while
/// after startup: profiles closed by an earlier version kept theirs.
pub async fn sweep() {
    #[allow(unused_mut)]
    let mut wait = std::time::Duration::from_secs(90);
    // Debug builds: an end-to-end test sets the wait.
    #[cfg(debug_assertions)]
    if let Some(ms) = std::env::var("HIR_LOGIN_CACHE_SWEEP_MS").ok().and_then(|v| v.parse().ok()) {
        wait = std::time::Duration::from_millis(ms);
    }
    tokio::time::sleep(wait).await;
    // Same moment, same reason: a temporary proxy left on a profile by an app that quit while it
    // was in use ends here, for every profile not open.
    let ended = crate::profile::end_stale_temp_proxies(|id| crate::process::Tracker::shared().is_running(id) || crate::launch::is_starting(id), 10 * 60 * 1000);
    if ended > 0 {
        crate::cloud_sync::log_line(&format!("temporary proxies: ended on {ended} closed profiles"));
        crate::notify_store_changed("profiles");
    }
    let Ok(root) = crate::store::user_data_root() else { return };
    let Ok(dirs) = std::fs::read_dir(&root) else { return };
    let ids: Vec<String> = dirs.flatten().filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().into_owned()).collect();
    let (mut freed, mut n) = (0u64, 0usize);
    for id in ids {
        if crate::process::Tracker::shared().is_running(&id) || crate::launch::is_starting(&id) {
            continue;
        }
        let udd = root.join(&id);
        let f = tokio::task::spawn_blocking(move || clean(&udd) + slim(&udd)).await.unwrap_or(0);
        if f > 0 {
            freed += f;
            n += 1;
        }
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
    }
    if freed > 0 {
        crate::cloud_sync::log_line(&format!("browser caches and leftovers: {} MB freed from {n} closed profiles", freed / 1_000_000));
    }
}

// ---- what every profile carries twice ----

/// Chromium components kept one folder per version; the browser leaves the old ones behind.
const VERSIONED: &[&str] = &["WidevineCdm", "WasmTtsEngine", "OnDeviceHeadSuggestModel"];
/// Left over and never read again: copies of the profile from an older browser version,
/// usage-metrics files, crash dumps, and rebuildable prediction/telemetry DBs.
const LEFTOVERS: &[&str] = &[
    "Snapshots",
    "BrowserMetrics",
    "BrowserMetrics-spare.pma",
    "Crashpad",
    "Default/JumpListIcons",
    "Default/JumpListIconsOld",
    "Default/JumpListIconsRecentClosed",
    "Default/JumpListIconsMostVisited",
    "Default/Network Action Predictor",
    "Default/Network Action Predictor-journal",
    "Default/DIPS",
    "Default/DIPS-wal",
    "Default/DIPS-shm",
    "Default/History Provider Cache",
    "Default/DownloadMetadata",
    "Default/Favicons-journal",
    "Default/History-journal",
    "Default/Local Storage/leveldb/LOG",
    "Default/Local Storage/leveldb/LOG.old",
    "Default/Session Storage/LOG",
    "Default/Session Storage/LOG.old",
];
/// The Widevine version whose files this profile shares with the launcher's cache.
const LINKED_MARK: &str = ".hir-widevine-linked";

/// Frees what a closed profile keeps for nothing: older versions of the browser's components,
/// leftovers, and its own copy of the Widevine module (about 10 MB a profile) — shared with
/// the launcher's cache instead, as a hard link, when the two are on the same disk. Returns
/// the bytes freed.
pub fn slim(udd: &Path) -> u64 {
    if !udd.is_dir() || crate::process::Tracker::user_data_in_use(udd) {
        return 0;
    }
    let mut freed = 0;
    for comp in VERSIONED {
        freed += prune_versions(&udd.join(comp));
    }
    for rel in LEFTOVERS {
        let p = udd.join(rel);
        if p.is_dir() {
            let size = dir_size(&p);
            if crate::winfs::remove_dir_all(&p).is_ok() {
                freed += size;
            }
        } else if let Ok(m) = std::fs::metadata(&p) {
            if std::fs::remove_file(&p).is_ok() {
                freed += m.len();
            }
        }
    }
    if let Ok(cache) = crate::store::widevine_cache_dir() {
        freed += link_widevine(udd, &cache);
    }
    freed
}

fn version_of(name: &str) -> Option<Vec<u64>> {
    let parts: Option<Vec<u64>> = name.split('.').map(|p| p.parse().ok()).collect();
    parts.filter(|p| p.len() >= 2)
}

/// Keeps only the newest version folder in `dir`.
fn prune_versions(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let mut versions: Vec<(Vec<u64>, std::path::PathBuf)> = rd
        .flatten()
        .filter(|e| e.path().is_dir())
        .filter_map(|e| version_of(&e.file_name().to_string_lossy()).map(|v| (v, e.path())))
        .collect();
    if versions.len() < 2 {
        return 0;
    }
    versions.sort();
    versions.pop(); // the newest stays
    let mut freed = 0;
    for (_, old) in versions {
        let size = dir_size(&old);
        if crate::winfs::remove_dir_all(&old).is_ok() {
            freed += size;
        }
    }
    freed
}

/// Hard-links every file of `src` into a new `dst`. Fails, leaving nothing, if any one cannot be
/// linked (another disk, a file system without links).
pub(crate) fn link_dir(src: &Path, dst: &Path) -> std::io::Result<()> {
    fn go(src: &Path, dst: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            let to = dst.join(e.file_name());
            if e.file_type()?.is_dir() {
                go(&e.path(), &to)?;
            } else {
                std::fs::hard_link(e.path(), &to)?;
            }
        }
        Ok(())
    }
    let out = go(src, dst);
    if out.is_err() {
        let _ = std::fs::remove_dir_all(dst);
    }
    out
}

/// The profile's copy of the cached Widevine version, replaced by links to the cache.
fn link_widevine(udd: &Path, cache: &Path) -> u64 {
    let Some(version) = crate::launch::cdm_version_of(cache) else { return 0 };
    let mark = udd.join(LINKED_MARK);
    if std::fs::read_to_string(&mark).ok().as_deref() == Some(version.as_str()) {
        return 0;
    }
    let mine = udd.join("WidevineCdm").join(&version);
    if crate::launch::cdm_version_of(&mine).as_deref() != Some(version.as_str()) {
        return 0;
    }
    // Same files or nothing: a copy that differs from the cache (a partial download) stays.
    if dir_size(&mine) != dir_size(cache) {
        return 0;
    }
    let staging = udd.join("WidevineCdm").join(format!("{version}.linking"));
    let _ = std::fs::remove_dir_all(&staging);
    if link_dir(cache, &staging).is_err() {
        return 0;
    }
    let size = dir_size(&mine);
    let old = udd.join("WidevineCdm").join(format!("{version}.old"));
    let _ = std::fs::remove_dir_all(&old);
    if std::fs::rename(&mine, &old).is_err() {
        let _ = std::fs::remove_dir_all(&staging);
        return 0;
    }
    if std::fs::rename(&staging, &mine).is_err() {
        let _ = std::fs::rename(&old, &mine);
        let _ = std::fs::remove_dir_all(&staging);
        return 0;
    }
    let _ = crate::winfs::remove_dir_all(&old);
    let _ = std::fs::write(&mark, &version);
    size
}

fn dir_size(dir: &Path) -> u64 {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    rd.flatten()
        .map(|e| match e.file_type() {
            Ok(t) if t.is_dir() => dir_size(&e.path()),
            Ok(_) => e.metadata().map(|m| m.len()).unwrap_or(0),
            Err(_) => 0,
        })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_component_versions_and_leftovers_go_and_widevine_is_shared() {
        let base = std::env::temp_dir().join(format!("slim-{}", uuid::Uuid::new_v4()));
        let udd = base.join("udd");
        let cache = base.join("cdm");
        let put = |p: std::path::PathBuf, bytes: usize| {
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![7u8; bytes]).unwrap();
        };
        put(udd.join("WasmTtsEngine/20261005.1/bindings_main.wasm"), 300);
        put(udd.join("WasmTtsEngine/20261029.1/bindings_main.wasm"), 200);
        put(udd.join("Snapshots/156.0/Default/History"), 50);
        put(udd.join("BrowserMetrics-spare.pma"), 40);
        put(udd.join("Default/Preferences"), 10);
        let manifest = br#"{"version":"4.10.1.0"}"#;
        for root in [cache.clone(), udd.join("WidevineCdm/4.10.1.0")] {
            std::fs::create_dir_all(&root).unwrap();
            std::fs::write(root.join("manifest.json"), manifest).unwrap();
            put(root.join("_platform_specific/win_x64/widevinecdm.dll"), 1000);
        }

        let freed = prune_versions(&udd.join("WasmTtsEngine"));
        assert_eq!(freed, 300, "the older version goes");
        assert!(udd.join("WasmTtsEngine/20261029.1/bindings_main.wasm").exists(), "the newest stays");

        let linked = link_widevine(&udd, &cache);
        assert!(linked > 1000, "{linked}");
        let dll = udd.join("WidevineCdm/4.10.1.0/_platform_specific/win_x64/widevinecdm.dll");
        assert_eq!(std::fs::read(&dll).unwrap().len(), 1000);
        // A link: a write through the cache is seen in the profile.
        std::fs::write(cache.join("_platform_specific/win_x64/widevinecdm.dll"), b"x").unwrap();
        assert_eq!(std::fs::read(&dll).unwrap(), b"x");
        assert_eq!(link_widevine(&udd, &cache), 0, "done once");

        for rel in ["Snapshots", "BrowserMetrics-spare.pma"] {
            let p = udd.join(rel);
            if p.is_dir() { std::fs::remove_dir_all(&p).unwrap() } else { std::fs::remove_file(&p).unwrap() }
        }
        assert!(udd.join("Default/Preferences").exists());
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn removes_the_caches_and_keeps_what_matters() {
        let udd = std::env::temp_dir().join(format!("cache-clean-{}", uuid::Uuid::new_v4()));
        let put = |rel: &str, bytes: usize| {
            let p = udd.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![0u8; bytes]).unwrap();
        };
        put("Default/Cache/Cache_Data/data_1", 5000);
        put("Default/Code Cache/js/abc", 3000);
        put("GrShaderCache/data_0", 2000);
        put("Default/Service Worker/CacheStorage/x/1", 1000);
        put("Default/Service Worker/Database/CURRENT", 10);
        put("Default/Network/Cookies", 10);
        put("Default/Local Storage/leveldb/000003.log", 10);
        put("Default/IndexedDB/https_x/1.log", 10);
        put("Default/Extensions/abc/1.0_0/manifest.json", 10);
        put("Default/Preferences", 10);

        assert_eq!(clean(&udd), 0, "small caches stay");
        assert!(udd.join("Default/Code Cache/js/abc").exists());
        assert_eq!(clean_over(&udd, 0), 11000);
        for gone in ["Default/Cache", "Default/Code Cache", "GrShaderCache", "Default/Service Worker/CacheStorage"] {
            assert!(!udd.join(gone).exists(), "{gone} stays");
        }
        for kept in ["Default/Service Worker/Database/CURRENT", "Default/Network/Cookies", "Default/Local Storage/leveldb/000003.log", "Default/IndexedDB/https_x/1.log", "Default/Extensions/abc/1.0_0/manifest.json", "Default/Preferences"] {
            assert!(udd.join(kept).exists(), "{kept} was removed");
        }
        assert_eq!(clean_over(&udd, 0), 0, "nothing left to free");
        let _ = std::fs::remove_dir_all(&udd);
    }
}
