import { invoke } from "@tauri-apps/api/core";
import type { ProfileMeta } from "./types";

export const profileList = () => invoke<ProfileMeta[]>("profile_list");
export const profileGet = (id: string) => invoke<any>("profile_get", { id });
export const profileSave = (payload: any) => invoke<ProfileMeta>("profile_save", { payload });
export const profileDelete = (id: string) => invoke("profile_delete", { id });
export const profileBulkAndroidToDesktop = (ids: string[], os: string) =>
  invoke<{ index: number; ok: boolean; id: string | null; error: string | null }[]>("profile_bulk_android_to_desktop", { ids, os });
export const profileSwitchOs = (ids: string[], os: string) =>
  invoke<{ index: number; ok: boolean; id: string | null; error: string | null }[]>("profile_switch_os", { ids, os });
export interface CloneResult {
  profile: ProfileMeta;
  /** Cookies copied over; null when the clone was made without them. */
  cookies: number | null;
  cookie_error: string | null;
}
export const profileClone = (id: string, withCookies = false) =>
  invoke<CloneResult>("profile_clone", { id, withCookies });
export const profileSetPin = (id: string, pinned: boolean) => invoke("profile_set_pin", { id, pinned });
export const profileSetFolder = (id: string, folder: string) => invoke("profile_set_folder", { id, folder });
export const profileBindProxy = (profileId: string, proxyId: string | null) => invoke("profile_bind_proxy", { profileId, proxyId });
export const profileImport = (payloads: any[]) => invoke<number>("profile_import", { payloads });
/// Folder-per-profile bundle: pairs with profileImportFolder for machine-to-machine moves.
export type BundleFailure = { name: string; error: string };
export type ExportReport = { exported: number; failed: BundleFailure[]; warnings: string[] };
export type ImportReport = { imported: number; skipped?: number; failed: BundleFailure[]; warnings: string[] };
export const profileExportFolder = (ids: string[], dest: string) => invoke<ExportReport>("profile_export_folder", { ids, dest });
export const profileImportFolder = (src: string) => invoke<ImportReport>("profile_import_folder", { src });
export const profileCreateFromTemplate = (templateId: string) => invoke<ProfileMeta>("profile_create_from_template", { templateId });
export const processList = () => invoke<{ profile_id: string; pid: number; uptime_ms: number; opened_by?: string }[]>("process_list");
export const processKill = (profileId: string) => invoke<boolean>("process_kill", { profileId });
export const launch = (profileId: string) => invoke<number>("launch", { profileId });

/** A group of profiles that mirror each other's input. Returns the group name. */
export const syncLaunch = (profileIds: string[], group?: string) =>
  invoke<string>("sync_launch", { profileIds, group });

export type SyncMember = { profile: string; excluded: boolean; driving: boolean };
export type SyncStatus = { group: string; members: SyncMember[]; paused: boolean };
export type SyncLayout = "row" | "grid" | "cascade";

export const syncStatus = (group: string) => invoke<SyncStatus>("sync_status", { group });
export const syncSetPaused = (group: string, paused: boolean) =>
  invoke<void>("sync_set_paused", { group, paused });
export const syncArrange = (group: string, layout: SyncLayout) =>
  invoke<void>("sync_arrange", { group, layout });
export const syncStop = (group: string) => invoke<void>("sync_stop", { group });
export const syncSetExcluded = (group: string, profile: string, excluded: boolean) =>
  invoke<void>("sync_set_excluded", { group, profile, excluded });
export const syncClosePanel = () => invoke<void>("sync_close_panel");

export type HelperField = { kind: string; select: boolean; x: number; y: number };
export type HelperReport = { fields: HelperField[] } | null;

export const helperProfiles = () => invoke<string[]>("helper_profiles");
export const helperFields = (profile: string) => invoke<HelperReport>("helper_fields", { profile });
/** Returns how many windows were told to fill — the whole group, when in one. */
export const helperFill = (profile: string) => invoke<number>("helper_fill", { profile });
export const helperShow = (profile: string) => invoke<void>("helper_show", { profile });
export const helperClose = () => invoke<void>("helper_close");
/** The operator closed the panel — a refusal about this page only. */
export const helperDismiss = (profile: string) => invoke<void>("helper_dismiss", { profile });
export const folderRename = (old: string, next: string) => invoke<number>("folder_rename", { old, new: next });
export const folderDelete = (folder: string, deleteProfiles: boolean) => invoke<number>("folder_delete", { folder, deleteProfiles });
/** The partner tools that may borrow profiles: HirS (Shopee video tool) and Hir-F (Flow tool). */
export type PartnerKey = "hirs" | "hirf";
/** How far a folder is shared with one: "use" = open, close; "manage" = also add, edit, delete. */
export type ShareLevel = "use" | "manage";
export const partnerFolders = (partner: PartnerKey) => invoke<Record<string, ShareLevel>>("partner_folders", { partner });
export const partnerFolderSet = (partner: PartnerKey, folder: string, level: ShareLevel | "none") =>
  invoke<Record<string, ShareLevel>>("partner_folder_set", { partner, folder, level });
/** Their "Cho phép … kết nối" switches (Settings → Nâng cao). */
export const partnersAllowed = () =>
  invoke<{ hirs_allowed?: boolean; hirf_allowed?: boolean }>("settings_get").then((s) => ({ hirs: s.hirs_allowed === true, hirf: s.hirf_allowed === true }));
export const cookiesExportToFile = (profileId: string, path: string) => invoke<number>("cookies_export_to_file", { profileId, path });
export const cookiesImport = (profileId: string, cookies: any[]) => invoke<number>("cookies_import", { profileId, cookies });
/** The text of a cookie file: JSON (array or {cookies}), Netscape cookies.txt, or a Facebook cookie string. */
export const cookiesImportText = (profileId: string, text: string) => invoke<number>("cookies_import_text", { profileId, text });
/** Many profiles at once: one cookie file each, in a folder. */
export type CookieExportRow = { id: string; name: string; file: string | null; count: number; error: string | null };
export type CookieFile = { path: string; name: string; size: number };
export type CookieImportRow = { id: string; path: string; count: number; error: string | null };
export const cookiesExportMany = (ids: string[], dir: string) => invoke<CookieExportRow[]>("cookies_export_many", { ids, dir });
export const cookiesListFiles = (dir: string) => invoke<CookieFile[]>("cookies_list_files", { dir });
export const cookiesImportMany = (items: { id: string; path: string }[]) => invoke<CookieImportRow[]>("cookies_import_many", { items });
export const enrichPicksForPreset = (presetId: string) => invoke<{ hardware_concurrency?: number; device_memory?: number; platform_version?: string }>("enrich_picks_for_preset", { presetId });
export const hostPlatform = () => invoke<string>("host_platform");

/// Profiles being pulled/pushed right now, plus a counter that moves whenever a
/// background pull changed a local profile (so the list should reload).
export const syncActivity = () => invoke<{ busy: string[]; generation: number; elsewhere: { id: string; by: string; saving: boolean }[] }>("sync_activity");
/// A profile was saved or created here: tell the team now instead of waiting.
export const syncKick = () => invoke<void>("sync_kick");
/** Brings a running profile's window back on screen if automation had put it out of sight. */
export const profileShowWindow = (id: string) => invoke<boolean>("profile_show_window", { id });
