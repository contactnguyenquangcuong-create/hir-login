import { create } from "zustand";
import { open, save as saveDialog } from "@tauri-apps/plugin-dialog";
import { openPath } from "@tauri-apps/plugin-opener";
import { toast } from "../../../shared/lib/toast";
import { confirmModal } from "../../../shared/lib/confirm";
import { clip } from "../../../shared/lib/clipboard";
import { readTextFile } from "../../../shared/lib/utils";
import { storeBus } from "../../../shared/lib/storeBus";
import { offerTeamFolder } from "../../../shared/model/folderSync";
import { teamCall, useTeam } from "../../../shared/model/teamRole";
import { t } from "../../../shared/i18n";
import { useExtensions } from "../../extension";
import { proxyList, type ProxyEntry } from "../../proxy";
import { fingerprintList, fingerprintGet, type FingerprintEntry } from "../../fingerprint";
import type { ProfileMeta, ProfileForm } from "../model/types";
import {
  profileList, profileGet, profileSave, profileDelete, profileClone, profileBulkAndroidToDesktop, profileSwitchOs,
  profileSetPin, profileSetFolder, profileBindProxy,
  profileExportFolder, profileImportFolder, syncActivity, syncKick,
  profileCreateFromTemplate, processList, processKill, launch, syncLaunch,
  folderRename, folderDelete, cookiesExportToFile, cookiesImportText, cookiesExportMany,
} from "../model/api";
import { defaultForm, fromStored, toStored } from "../model/form";

const FOLDERS_KEY = "shardx-folders";

const loadFolderRegistry = (): string[] => {
  try { return JSON.parse(localStorage.getItem(FOLDERS_KEY) || "[]"); }
  catch { return []; }
};

export type QuickEditTarget = { kind: "proxy" | "notes"; profile: ProfileMeta };
export type FolderModalTarget = { profileId: string | null; /** Several profiles at once: the selection. */ profileIds?: string[] };

/** Narrows the list beyond the folder tab and the search box. */
export type ProfileFilters = {
  status: "all" | "running" | "idle";
  /** Country code of the bound proxy, or "" for any. */
  country: string;
  /** "bound" = has a proxy, "direct" = none. */
  proxy: "all" | "bound" | "direct";
};

export const emptyFilters = (): ProfileFilters => ({ status: "all", country: "", proxy: "all" });

/** What a column title sorts by. */
export type SortKey = "name" | "status" | "proxy" | "notes" | "runtime" | "launched" | "created";
export type SortDir = "asc" | "desc";

/** Row order: a column and a direction. "added" is the order the store returns them in — how it
 *  always was. The strings are what the choice is saved as, so 0.2.x's names stay valid. */
export type ProfileSort = "added" | `${SortKey}-${SortDir}`;

export const parseSort = (s: ProfileSort): { key: SortKey; dir: SortDir } | null => {
  if (s === "added") return null;
  const i = s.lastIndexOf("-");
  return { key: s.slice(0, i) as SortKey, dir: s.slice(i + 1) as SortDir };
};

/** What the next click on a column title asks for: text goes A→Z first, while the biggest, the
 *  newest and "running" come first for numbers, dates and status. A third click clears it. */
export function nextSort(current: ProfileSort, key: SortKey): ProfileSort {
  const first: SortDir = key === "name" || key === "proxy" || key === "notes" ? "asc" : "desc";
  const second: SortDir = first === "asc" ? "desc" : "asc";
  const cur = parseSort(current);
  if (!cur || cur.key !== key) return `${key}-${first}`;
  return cur.dir === first ? `${key}-${second}` : "added";
}

const SORT_KEY = "shardx.profiles.sort";

export const loadSort = (): ProfileSort => {
  try {
    const v = localStorage.getItem(SORT_KEY);
    return v && parseSort(v as ProfileSort) ? (v as ProfileSort) : "added";
  } catch {
    return "added";
  }
};

const saveSort = (v: ProfileSort) => {
  try { localStorage.setItem(SORT_KEY, v); } catch { /* private mode */ }
};

/** A stamp as milliseconds: the store's "@1700000000" (seconds), or a date string. NaN = none. */
export function stampMs(s: string | null | undefined): number {
  if (!s) return NaN;
  if (s.startsWith("@")) {
    const n = parseInt(s.slice(1), 10);
    return Number.isFinite(n) ? n * 1000 : NaN;
  }
  return Date.parse(s);
}

/** What a sort needs besides the profiles themselves. */
export type SortContext = {
  running: Record<string, number>;
  proxies: Map<string, ProxyEntry>;
};

/** Empty values (no date, no proxy, no note) sort last, whichever direction is asked for. */
function ordered<T>(a: T | null, b: T | null, cmp: (x: T, y: T) => number, desc: boolean): number {
  if (a === null && b === null) return 0;
  if (a === null) return 1;
  if (b === null) return -1;
  return desc ? cmp(b, a) : cmp(a, b);
}

const byText = (x: string, y: string) => x.localeCompare(y, undefined, { numeric: true });
const byNumber = (x: number, y: number) => x - y;
const orNull = (n: number) => (Number.isNaN(n) ? null : n);

export function sortProfiles(list: ProfileMeta[], sort: ProfileSort, ctx: SortContext): ProfileMeta[] {
  const parsed = parseSort(sort);
  if (!parsed) return list;
  // Pinning is the operator saying "keep this one where I can see it", and an
  // ordering that scatters pinned rows among two hundred others makes the pin
  // button look broken. Every order sorts within the pinned rows and within
  // the rest, and keeps the two groups apart.
  const pinned = list.filter((p) => p.pinned);
  const rest = list.filter((p) => !p.pinned);
  return [...sortGroup(pinned, parsed.key, parsed.dir, ctx), ...sortGroup(rest, parsed.key, parsed.dir, ctx)];
}

function sortGroup(list: ProfileMeta[], key: SortKey, dir: SortDir, ctx: SortContext): ProfileMeta[] {
  const desc = dir === "desc";
  const out = [...list];
  const proxyText = (p: ProfileMeta) => {
    const x = p.proxy_id ? ctx.proxies.get(p.proxy_id) : undefined;
    return x ? `${x.host}:${x.port}` : null;
  };
  switch (key) {
    case "name":
      out.sort((a, b) => ordered(a.name, b.name, byText, desc));
      break;
    case "status":
      // desc = running first; ties keep the order they had.
      out.sort((a, b) => ordered(ctx.running[a.id] ? 1 : 0, ctx.running[b.id] ? 1 : 0, byNumber, desc));
      break;
    case "proxy":
      out.sort((a, b) => ordered(proxyText(a), proxyText(b), byText, desc));
      break;
    case "notes":
      out.sort((a, b) => ordered(a.notes.trim() || null, b.notes.trim() || null, byText, desc));
      break;
    case "runtime":
      out.sort((a, b) => ordered(a.total_runtime_ms ?? 0, b.total_runtime_ms ?? 0, byNumber, desc));
      break;
    case "launched":
      out.sort((a, b) => ordered(orNull(stampMs(a.last_launched_at)), orNull(stampMs(b.last_launched_at)), byNumber, desc));
      break;
    case "created":
      out.sort((a, b) => ordered(orNull(stampMs(a.created_at)), orNull(stampMs(b.created_at)), byNumber, desc));
      break;
  }
  return out;
}

export type ProfileStore = {
  status: "idle" | "loading" | "ready" | "error";
  error: string | null;

  profiles: ProfileMeta[];
  proxies: ProxyEntry[];
  fingerprints: FingerprintEntry[];

  /// Value = epoch ms at which the engine was first observed running. Used both
  /// as a truthy flag (any number = running) and as the anchor for the ticking
  /// uptime display in the Status column.
  running: Record<string, number>;
  /// Profiles whose `launch()` call is in-flight (pre-flight probes can be slow).
  startBusy: Set<string>;
  /// Profiles mid-sync with the team server (download on open, upload after close).
  syncing: Set<string>;
  /** Profiles another machine has open or is still saving: who, and whether it is saving. */
  elsewhere: Record<string, { by: string; saving: boolean }>;
  /** Running browsers a partner tool (HirS, Hir-F) opened: profile → the tool's name. That tool
   *  works in it and closes it; here it is shown as in use, and Stop asks first. */
  openedBy: Record<string, string>;
  selected: Set<string>;

  // UI state lives in the store so feature buttons stay prop-free.
  search: string;
  folder: string;
  expanded: string | null;
  draft: ProfileForm | null;
  /// Empty folders persist here until a profile lands in them.
  folderRegistry: string[];
  folderModal: FolderModalTarget | null;
  /// Folder name currently highlighted as a drag-and-drop target ("__all__"
  /// for the All tab). Cleared in dragleave/drop.
  dropTarget: string | null;
  templatePickerOpen: boolean;
  quickEdit: QuickEditTarget | null;
  filters: ProfileFilters;
  sort: ProfileSort;
  /// Row the last plain click landed on; a shift-click selects the run from it.
  anchorId: string | null;
  /// True while `importProfilesFromFolder` is running; drives the progress overlay
  /// and blocks accidental double-imports.
  importingBundle: boolean;

  init: () => Promise<void>;
  reload: () => Promise<void>;
  startProcessPolling: () => () => void;

  setSearch: (q: string) => void;
  setFolder: (f: string) => void;
  setDraft: (draft: ProfileForm | null) => void;
  setDropTarget: (target: string | null) => void;
  setTemplatePickerOpen: (open: boolean) => void;
  setQuickEdit: (target: QuickEditTarget | null) => void;
  setFolderModal: (target: FolderModalTarget | null) => void;
  setFilters: (f: Partial<ProfileFilters>) => void;
  setSort: (v: ProfileSort) => void;
  clearFilters: () => void;

  rememberFolder: (f: string) => void;
  rememberFolderSilent: (f: string) => void;
  forgetFolder: (f: string) => void;

  selectProfiles: (isChecked: boolean, profiles: ProfileMeta[]) => void;
  toggleSelect: (id: string) => void;
  /** Shift-click: selects every row between the anchor and `id`. */
  selectRangeTo: (id: string) => void;
  clearSelected: () => void;

  expand: (id: string) => Promise<void>;
  newProfile: () => void;
  cancelEdit: () => void;
  saveDraft: () => Promise<void>;

  startStop: (p: ProfileMeta) => Promise<void>;
  remove: (id: string) => Promise<void>;
  cloneProfile: (id: string, withCookies?: boolean) => Promise<void>;
  togglePin: (p: ProfileMeta) => Promise<void>;
  exportCookies: (p: ProfileMeta) => Promise<void>;
  importCookies: (p: ProfileMeta) => Promise<void>;

  setProfileFolder: (id: string, f: string) => Promise<void>;
  renameFolder: (oldName: string, newName: string) => Promise<boolean>;
  deleteFolder: (f: string) => Promise<void>;
  createFromTemplate: (tplId: string) => Promise<void>;

  bulkLaunch: () => Promise<void>;
  /** Launches the selection as one synchronised group. */
  bulkLaunchSynced: () => Promise<void>;
  /** Group currently being synchronised, or null. */
  syncGroup: string | null;
  bulkStop: () => Promise<void>;
  bulkDelete: () => Promise<void>;
  /** Moves profiles to a folder ("" = no folder), one by one; says how many moved and why any did not. */
  bulkMoveToFolder: (ids: string[], folder: string) => Promise<{ moved: number; failed: number }>;
  /** Unbinds the proxy from every selected profile that has one (direct connection). */
  bulkUnbindProxy: () => Promise<void>;
  /** Turns the Android profiles in the selection into desktop ones (asks which OS). */
  bulkAndroidToDesktop: () => Promise<void>;
  /** Same, for every Android profile there is. */
  androidToDesktopAll: () => Promise<void>;
  convertAndroid: (ids: string[]) => Promise<void>;
  /** Switches any profile(s) to Windows / macOS / Linux / Android while keeping cookies/logins intact. */
  switchOs: (ids: string[]) => Promise<void>;
  bulkExport: () => Promise<void>;
  /** Selected profiles' cookies → one file each in a picked folder. */
  bulkExportCookies: () => Promise<void>;
  /** Export the current selection (or every profile, if none selected) as a
   *  folder-per-profile bundle — carry it to another machine and import it
   *  back with `importProfilesFromFolder`. */
  exportProfilesToFolder: () => Promise<void>;
  /** Import every subfolder of a chosen folder as a profile. */
  importProfilesFromFolder: () => Promise<void>;
};

export const useProfile = create<ProfileStore>((set, get) => ({
  status: "idle",
  error: null,

  profiles: new Array<ProfileMeta>(),
  proxies: new Array<ProxyEntry>(),
  fingerprints: new Array<FingerprintEntry>(),

  running: {},
  startBusy: new Set<string>(),
  syncing: new Set<string>(),
  elsewhere: {},
  openedBy: {},
  selected: new Set<string>(),

  search: "",
  folder: "all",
  expanded: null,
  draft: null,
  folderRegistry: loadFolderRegistry(),
  folderModal: null,
  dropTarget: null,
  templatePickerOpen: false,
  quickEdit: null,
  filters: emptyFilters(),
  sort: loadSort(),
  anchorId: null,
  importingBundle: false,

  init: async () => {
    if (get().status === "loading" || get().status === "ready") return;
    set({ status: "loading" });
    try {
      const [profiles, proxies, fingerprints] = await Promise.all([
        profileList(), proxyList(), fingerprintList(),
      ]);
      set({ profiles, proxies, fingerprints, status: "ready" });
      // A proxy added on the Proxies page has to reach the editor's select, and
      // a proxy bound there — by the distribute dialog — has to reach the table.
      storeBus.on("proxies", () => { void get().reload(); });
      storeBus.on("profiles", () => { void get().reload(); });
    } catch (e) {
      set({ status: "error", error: (e as Error).message });
      toast.err(String(e));
    }
  },

  reload: async () => {
    try {
      const [profiles, proxies] = await Promise.all([profileList(), proxyList()]);
      set({ profiles, proxies });
    } catch (e) { toast.err(String(e)); }
  },

  // 2s poll for real child status; not optimistic UI state. Uptime is anchored
  // to the moment the engine actually started (now - uptime_ms), preserved
  // across polls so the displayed clock doesn't jitter. When a profile
  // transitions running → not-running, the backend has just bumped its persisted
  // total_runtime_ms — re-fetch so the Time column reflects the new total.
  startProcessPolling: () => {
    let cancelled = false;
    let lastGen = -1;
    const tick = async () => {
      try {
        const act = await syncActivity();
        if (!cancelled) {
          const prevSyncing = get().syncing;
          const same = prevSyncing.size === act.busy.length && act.busy.every((id) => prevSyncing.has(id));
          if (!same) set({ syncing: new Set(act.busy) });
          const other: Record<string, { by: string; saving: boolean }> = {};
          for (const l of act.elsewhere ?? []) other[l.id] = { by: l.by, saving: l.saving };
          const before = get().elsewhere;
          const ids = Object.keys(other);
          if (ids.length !== Object.keys(before).length || ids.some((id) => before[id]?.by !== other[id].by || before[id]?.saving !== other[id].saving)) {
            set({ elsewhere: other });
          }
          // A pull from another machine changed local profiles: reload the table.
          if (lastGen !== -1 && act.generation !== lastGen) get().reload();
          lastGen = act.generation;
        }
      } catch {}
      try {
        const list = await processList();
        if (cancelled) return;
        const now = Date.now();
        const prev = get().running;
        const next: Record<string, number> = {};
        const by: Record<string, string> = {};
        for (const r of list) {
          next[r.profile_id] = prev[r.profile_id] ?? (now - r.uptime_ms);
          if (r.opened_by) by[r.profile_id] = r.opened_by;
        }
        const prevBy = get().openedBy;
        const byIds = Object.keys(by);
        if (byIds.length !== Object.keys(prevBy).length || byIds.some((id) => prevBy[id] !== by[id])) set({ openedBy: by });
        const justExited = Object.keys(prev).some((id) => !(id in next));
        // A new object every 2 s redrew everything that reads `running` (the
        // whole profile table) even with nothing running: only set it on change.
        const nextIds = Object.keys(next);
        const unchanged = nextIds.length === Object.keys(prev).length && nextIds.every((id) => prev[id] === next[id]);
        if (!unchanged) set({ running: next });
        if (justExited) get().reload();
      } catch {}
    };
    tick();
    const handle = setInterval(tick, 2000);
    return () => { cancelled = true; clearInterval(handle); };
  },

  setSearch: (search) => set({ search }),
  setFolder: (folder) => set({ folder }),
  setDraft: (draft) => set({ draft }),
  setDropTarget: (dropTarget) => set({ dropTarget }),
  setTemplatePickerOpen: (templatePickerOpen) => set({ templatePickerOpen }),
  setQuickEdit: (quickEdit) => set({ quickEdit }),
  setFolderModal: (folderModal) => set({ folderModal }),
  setFilters: (f) => set({ filters: { ...get().filters, ...f } }),
  setSort: (v) => { saveSort(v); set({ sort: v }); },
  clearFilters: () => set({ filters: emptyFilters() }),

  rememberFolder: (f) => {
    // A folder this machine has not had before (a new name typed in the editor, the move dialog,
    // a bulk create…): on a team, whoever may make team folders is asked whether it is the team's.
    const isNew = !get().folderRegistry.includes(f) && !get().profiles.some((p) => p.folder === f);
    if (isNew) void offerTeamFolder(f);
    const next = get().folderRegistry.includes(f)
      ? get().folderRegistry
      : [...get().folderRegistry, f];
    localStorage.setItem(FOLDERS_KEY, JSON.stringify(next));
    set({ folderRegistry: next });
  },
  rememberFolderSilent: (f) => {
    const next = get().folderRegistry.includes(f)
      ? get().folderRegistry
      : [...get().folderRegistry, f];
    localStorage.setItem(FOLDERS_KEY, JSON.stringify(next));
    set({ folderRegistry: next });
  },
  forgetFolder: (f) => {
    const next = get().folderRegistry.filter((x) => x !== f);
    localStorage.setItem(FOLDERS_KEY, JSON.stringify(next));
    set({ folderRegistry: next });
  },

  selectProfiles: (isChecked, profiles) => {
    const next = new Set(get().selected);
    if (isChecked) {
      for (const p of profiles) next.add(p.id);
    } else {
      for (const p of profiles) next.delete(p.id);
    }
    set({ selected: next });
  },
  toggleSelect: (id) => {
    const next = new Set(get().selected);
    if (next.has(id)) next.delete(id); else next.add(id);
    set({ selected: next, anchorId: id });
  },
  // Ordered as the table paints it. The clicked row decides the direction: a
  // ticked one clears the run, an unticked one selects it.
  selectRangeTo: (id) => {
    const order = visibleIds(get());
    const to = order.indexOf(id);
    if (to < 0) return;
    const anchor = get().anchorId;
    // Only a still-ticked anchor has a run to extend; spanning back over a
    // cleared one would put its tick straight back.
    const from = anchor && get().selected.has(anchor) ? order.indexOf(anchor) : -1;
    if (from < 0) { get().toggleSelect(id); return; }
    const [lo, hi] = from <= to ? [from, to] : [to, from];
    const removing = get().selected.has(id);
    const next = new Set(get().selected);
    for (let i = lo; i <= hi; i++) {
      if (removing) next.delete(order[i]); else next.add(order[i]);
    }
    set({ selected: next });
  },
  clearSelected: () => set({ selected: new Set<string>(), anchorId: null }),

  expand: async (id) => {
    if (get().expanded === id) { set({ expanded: null, draft: null }); return; }
    const stored = await profileGet(id);
    set({ draft: fromStored(stored), expanded: id });
  },
  newProfile: () => {
    const { folder } = get();
    const extState = useExtensions.getState();
    if (extState.status === "idle") void extState.init();
    const defaultExts = extState.items.filter((e) => e.all_profiles).map((e) => e.id);
    set({
      draft: {
        ...defaultForm(),
        folder: folder && folder !== "all" ? folder : "",
        extensions: defaultExts,
      },
      expanded: "__new__",
    });
  },
  cancelEdit: () => set({ expanded: null, draft: null }),

  saveDraft: async () => {
    const { draft } = get();
    if (!draft) return;
    try {
      // `fingerprints` (the bulk list) carries no payload — fetch the one
      // entry we're about to write to disk directly.
      const fp = draft.gpu_preset_id ? await fingerprintGet(draft.gpu_preset_id) : null;
      const saved = await profileSave(toStored(draft, fp));
      void syncKick().catch(() => {});
      await profileBindProxy(saved.id, draft.proxy_id);
      // A profile created while a folder tab is active should land in that
      // folder (otherwise it pops into "All" and the user has to drag it back).
      // `!draft.id` scopes this to creations only — edits keep their folder.
      // The folder is chosen in the editor now; the active tab only pre-fills it.
      const before = get().profiles.find((p) => p.id === saved.id)?.folder ?? "";
      if ((draft.folder ?? "") !== before) {
        try {
          await profileSetFolder(saved.id, draft.folder ?? "");
          if (draft.folder) get().rememberFolder(draft.folder);
        } catch (e) { toast.err(String(e)); }
      }
      // Cookies picked in the editor: the profile has to exist first, so the
      // import happens here rather than on the form.
      if (draft.cookies_file) {
        try {
          // Chromium keeps its cookie database open and writes it back on
          // exit, so anything put there under a running browser is either
          // lost or corrupts the file.
          if (get().running[saved.id]) {
            throw new Error(t("useProfile.cookiesNeedStop"));
          }
          const text = await readTextFile(draft.cookies_file);
          const n = await cookiesImportText(saved.id, text);
          toast.ok(n === 1
            ? t("useProfile.draftCookieImportedOne")
            : t("useProfile.draftCookiesImportedMany", { n }));
        } catch (e) {
          toast.err(t("useProfile.draftCookiesLoadFailed", { e: String(e) }));
        }
      }
      set({ expanded: null, draft: null });
      get().reload();
      storeBus.emit("profiles");
      toast.ok(draft.id
        ? t("useProfile.profileSaved")
        : t("useProfile.profileCreated", { name: saved.name }));
    } catch (e) { toast.err(String(e)); }
  },

  // Block the Start button until launch() returns. The launch includes
  // pre-flight steps that can take real time (UDP probe, geo, Widevine
  // pre-warm); surfacing the busy state is what the user reads as "did it work?".
  startStop: async (p) => {
    if (get().running[p.id]) {
      const tool = get().openedBy[p.id];
      // Normally the tool closes what it opened, but it can lose track of a browser (it crashed, or
      // its close never got here): the owner must still have a way to end it, knowing what it costs.
      if (tool && (await confirmModal({
        title: t("useProfile.stopToolProfileTitle", { who: tool }),
        message: t("useProfile.stopToolProfileMessage", { who: tool }),
        danger: true,
      })) !== true) return;
      try { await processKill(p.id); }
      catch (e) { toast.err(String(e)); }
      return;
    }
    if (get().startBusy.has(p.id)) return;
    // Not offered while its close is still being saved here, or while another machine has it open
    // or is saving it: the button says so, and so do the menu and the bulk start.
    if (get().syncing.has(p.id)) { toast.err(t("profileRowActions.syncingTitle")); return; }
    const other = get().elsewhere[p.id];
    if (other) { toast.err(t(other.saving ? "profileRowActions.savedByTitle" : "profileRowActions.usedByTitle", { who: other.by })); return; }
    set({ startBusy: new Set([...get().startBusy, p.id]) });
    try {
      await launch(p.id);
      // Launch geolocates the proxy live and refreshes its country tag —
      // reload so the flag in the Proxy column follows.
      void get().reload();
      // Don't optimistically flip `running`; the 2s poll picks up the new child.
    } catch (e) {
      toast.err(String(e));
    } finally {
      const n = new Set(get().startBusy);
      n.delete(p.id);
      set({ startBusy: n });
    }
  },

  remove: async (id) => {
    if ((await confirmModal({
      title: t("useProfile.deleteProfileTitle"),
      message: t("useProfile.deleteProfileMessage"),
      danger: true,
    })) !== true) return;
    try {
      await profileDelete(id);
      get().reload();
      storeBus.emit("profiles");
    } catch (e) { toast.err(String(e)); }
  },

  cloneProfile: async (id, withCookies = false) => {
    try {
      const r = await profileClone(id, withCookies);
      get().reload();
      if (r.cookie_error) toast.err(t("profileRow.cloneCookiesFailed", { error: r.cookie_error }));
      else if (r.cookies != null) toast.ok(t("profileRow.cloneWithCookiesDone", { count: r.cookies }));
    }
    catch (e) { toast.err(String(e)); }
  },

  togglePin: async (p) => {
    try { await profileSetPin(p.id, !p.pinned); get().reload(); }
    catch (e) { toast.err(String(e)); }
  },

  exportCookies: async (p) => {
    try {
      const path = await saveDialog({
        defaultPath: `${(p.name || p.id).replace(/[^\w.-]+/g, "_")}-cookies.json`,
        filters: [{ name: "JSON", extensions: ["json"] }],
      });
      if (typeof path !== "string") return; // cancelled
      const n = await cookiesExportToFile(p.id, path);
      toast.ok(n === 1
        ? t("useProfile.cookieExportedOne")
        : t("useProfile.cookiesExportedMany", { n }));
      // Open the containing folder so the user sees exactly where it went.
      const dir = path.replace(/[/\\][^/\\]*$/, "");
      try { await openPath(dir); } catch {}
    } catch (e) { toast.err(String(e)); }
  },

  importCookies: async (p) => {
    if (get().running[p.id]) { toast.err(t("useProfile.stopBeforeCookieImport")); return; }
    try {
      const path = await open({
        multiple: false, directory: false, title: t("useProfile.selectCookiesDialogTitle"),
        filters: [{ name: "Cookies", extensions: ["json", "txt"] }],
      });
      if (typeof path !== "string") return;
      const text = await readTextFile(path);
      const n = await cookiesImportText(p.id, text);
      toast.ok(n === 1
        ? t("useProfile.cookieImportedOne")
        : t("useProfile.cookiesImportedMany", { n }));
    } catch (e) { toast.err(String(e)); }
  },

  setProfileFolder: async (id, f) => {
    // Dropping a profile onto the folder it already lives in is a no-op — tell
    // the user instead of silently doing nothing.
    const p = get().profiles.find((x) => x.id === id);
    if (p && p.folder === f) {
      const who = p.name || id.slice(0, 8);
      toast.info(f
        ? t("useProfile.alreadyInFolder", { who, f })
        : t("useProfile.notInAnyFolder", { who }));
      return;
    }
    try {
      await profileSetFolder(id, f);
      if (f) get().rememberFolder(f);
      get().reload();
      storeBus.emit("profiles");
    } catch (e) { toast.err(String(e)); }
  },

  renameFolder: async (oldName, newName) => {
    const next = newName.trim();
    if (!next || next === oldName) return false;
    const { configured, folderNames } = useTeam.getState();
    const onTeamServer = configured === true && !!folderNames?.includes(oldName);
    if (onTeamServer) {
      try {
        await teamCall("POST", `/admin/folders/${encodeURIComponent(oldName)}/rename`, { name: next });
      } catch (e) {
        const msg = String(e);
        toast.err(
          /409|exists/i.test(msg)
            ? t("folderModal.duplicateError", { name: next })
            : /404|405/.test(msg)
              ? t("useProfile.folderRenameServerOld")
              : msg,
        );
        return false;
      }
    }
    try {
      await folderRename(oldName, next);
      get().forgetFolder(oldName);
      get().rememberFolderSilent(next);
      if (get().folder === oldName) set({ folder: next });
      await get().reload();
      storeBus.emit("profiles");
      if (onTeamServer) void useTeam.getState().refresh();
      toast.ok(t("useProfile.folderRenamed", { old: oldName, next }));
      return true;
    } catch (e) {
      toast.err(String(e));
      return false;
    }
  },

  deleteFolder: async (f) => {
    const count = get().profiles.filter((p) => p.folder === f).length;
    // Three outcomes: delete profiles, unfile, cancel.
    const choice = await confirmModal({
      title: t("useProfile.deleteFolderTitle", { f }),
      message:
        count > 0
          ? count === 1
            ? t("useProfile.deleteFolderWithOneProfile")
            : t("useProfile.deleteFolderWithProfiles", { count })
          : t("useProfile.deleteEmptyFolder", { f }),
      buttons:
        count > 0
          ? [
              { label: t("useProfile.deleteFolderCancel"), value: "cancel" },
              { label: t("useProfile.deleteFolderKeepProfiles"), value: "keep" },
              { label: t("useProfile.deleteFolderDeleteProfiles"), value: "delete", danger: true },
            ]
          : [
              { label: t("useProfile.deleteEmptyFolderCancel"), value: "cancel" },
              { label: t("useProfile.deleteEmptyFolderConfirm"), value: "keep", danger: true },
            ],
    });
    if (choice == null || choice === "cancel") return;
    const alsoDelete = choice === "delete";
    try {
      const n = await folderDelete(f, alsoDelete);
      // The folder lives in two places: profile tags (cleared by folder_delete)
      // and the localStorage registry of empty folders. Drop it from the
      // registry too, otherwise the tab lingers after every profile is gone.
      get().forgetFolder(f);
      if (get().folder === f) set({ folder: "all" });
      get().reload();
      toast.ok(
        alsoDelete
          ? n === 1
            ? t("useProfile.folderDeletedWithOneProfile", { f })
            : t("useProfile.folderDeletedWithProfiles", { f, n })
          : n === 1
            ? t("useProfile.folderRemovedOneProfileKept", { f })
            : t("useProfile.folderRemovedProfilesKept", { f, n }),
      );
    } catch (e) { toast.err(String(e)); }
  },

  createFromTemplate: async (tplId) => {
    try {
      const meta = await profileCreateFromTemplate(tplId);
      set({ templatePickerOpen: false });
      get().reload();
      toast.ok(t("useProfile.templateProfileCreated", { name: meta.name }));
      // Auto-open the new profile in the editor.
      const stored = await profileGet(meta.id);
      set({ draft: fromStored(stored), expanded: meta.id });
    } catch (e) { toast.err(String(e)); }
  },

  syncGroup: null,

  bulkLaunchSynced: async () => {
    const ids = [...get().selected];
    if (ids.length < 2) return;
    // Per launch, not fixed: two fleets must not share session files.
    const group = `fleet-${Date.now().toString(36)}`;
    try {
      const name = await syncLaunch(ids, group);
      set({ syncGroup: name });
      get().clearSelected();
      toast.ok(t("useProfile.synchronisingProfiles", { n: ids.length }));
    } catch (e) {
      toast.err(String(e));
    }
  },

  bulkLaunch: async () => {
    const { selected, running } = get();
    for (const id of selected) {
      if (running[id]) continue;
      try { await launch(id); } catch {}
    }
    get().clearSelected();
  },

  bulkStop: async () => {
    for (const id of get().selected) {
      if (get().openedBy[id]) continue; // the partner tool's: it closes it
      try { await processKill(id); } catch {}
    }
    get().clearSelected();
  },

  bulkDelete: async () => {
    const ids = [...get().selected];
    if (ids.length === 0) return;
    if ((await confirmModal({
      title: t("useProfile.deleteProfilesTitle"),
      message: ids.length === 1
        ? t("useProfile.deleteProfilesMessageOne")
        : t("useProfile.deleteProfilesMessageMany", { n: ids.length }),
      danger: true,
    })) !== true) return;
    for (const id of ids) {
      try { await profileDelete(id); } catch (e) { toast.err(String(e)); }
    }
    get().clearSelected();
    get().reload();
    storeBus.emit("profiles");
    toast.ok(t("useProfile.movedToTrash", { n: ids.length }));
  },

  bulkMoveToFolder: async (ids, folder) => {
    const target = folder.trim();
    let moved = 0, failed = 0, same = 0, last = "";
    for (const id of ids) {
      const p = get().profiles.find((x) => x.id === id);
      if (p && p.folder === target) { same++; continue; }
      try { await profileSetFolder(id, target); moved++; }
      catch (e) { failed++; last = String(e); }
    }
    if (target && moved > 0) get().rememberFolder(target);
    if (moved > 0) {
      get().reload();
      storeBus.emit("profiles");
      // A team profile's new folder goes to the team with the next round.
      void syncKick().catch(() => {});
    }
    const to = target ? `thư mục "${target}"` : "không thư mục";
    if (moved > 0) toast.ok(`Đã chuyển ${moved} profile sang ${to}${same ? ` (${same} profile đã ở đó)` : ""}`);
    else if (same > 0 && failed === 0) toast.info(`Các profile đã ở sẵn trong ${to}`);
    if (failed > 0) toast.err(`${failed} profile chưa chuyển được: ${last}`);
    return { moved, failed };
  },

  bulkUnbindProxy: async () => {
    const { selected, profiles } = get();
    const ids = [...selected].filter((id) => profiles.find((p) => p.id === id)?.proxy_id);
    if (ids.length === 0) { toast.info(t("useProfile.noProxyNone")); return; }
    if ((await confirmModal({
      title: t("useProfile.noProxyTitle", { n: ids.length }),
      message: t("useProfile.noProxyMessage"),
      buttons: [
        { label: t("confirm.cancel"), value: false },
        { label: t("useProfile.noProxyConfirm"), value: true, primary: true },
      ],
    })) !== true) return;
    let done = 0;
    for (const id of ids) {
      try { await profileBindProxy(id, null); done++; } catch (e) { toast.err(String(e)); }
    }
    get().clearSelected();
    get().reload();
    storeBus.emit("profiles");
    if (done > 0) toast.ok(t("useProfile.noProxyDone", { n: done }));
  },

  bulkAndroidToDesktop: async () => {
    const { selected, profiles } = get();
    await get().convertAndroid([...selected].filter((id) => profiles.find((p) => p.id === id)?.mobile));
  },

  androidToDesktopAll: async () => {
    await get().convertAndroid(get().profiles.filter((p) => p.mobile).map((p) => p.id));
  },

  convertAndroid: async (ids) => {
    if (ids.length === 0) return;
    const os = await confirmModal({
      title: `Đổi ${ids.length} profile Android sang máy tính`,
      message:
        "Chọn hệ điều hành mới. Tên, ghi chú, thư mục, proxy và màu được giữ nguyên; chỉ vân tay (fingerprint) và cấu hình phần cứng được tạo lại. " +
        "Tài khoản đã đăng nhập trên profile đó có thể bị yêu cầu đăng nhập lại. Profile không phải Android trong phần đã chọn không bị đổi.",
      buttons: [
        { label: "Huỷ", value: "cancel" },
        { label: "Tự động (Windows/macOS/Linux)", value: "auto" },
        { label: "Windows", value: "Windows" },
        { label: "macOS", value: "macOS" },
        { label: "Linux", value: "Linux" },
      ],
    });
    if (os == null || os === "cancel") return;
    try {
      const res = await profileBulkAndroidToDesktop(ids, os === "auto" ? "" : String(os));
      const ok = res.filter((r) => r.ok).length;
      const fail = res.filter((r) => !r.ok);
      get().reload();
      storeBus.emit("profiles");
      if (ok > 0) toast.ok(`Đã đổi ${ok} profile sang máy tính${fail.length ? `, ${fail.length} lỗi` : ""}`);
      if (fail.length > 0) toast.err(fail.map((f) => f.error).filter(Boolean).slice(0, 3).join("; "));
      if (fail.length === 0) get().clearSelected();
    } catch (e) { toast.err(String(e)); }
  },

  switchOs: async (ids) => {
    if (ids.length === 0) return;
    const os = await confirmModal({
      title: ids.length === 1 ? "Đổi hệ điều hành profile" : `Đổi hệ điều hành ${ids.length} profile`,
      message:
        "Chọn hệ điều hành mới. Tài khoản đã đăng nhập (cookie/phiên), tên, ghi chú, thư mục, proxy và màu đều được giữ nguyên; chỉ tạo lại vân tay (fingerprint) và cấu hình phần cứng theo hệ điều hành mới. Hãy đóng profile trước nếu đang chạy.",
      buttons: [
        { label: "Huỷ", value: "cancel" },
        { label: "Windows", value: "Windows", primary: true },
        { label: "macOS", value: "macOS" },
        { label: "Linux", value: "Linux" },
        { label: "Android", value: "Android" },
      ],
    });
    if (os == null || os === "cancel") return;
    try {
      const res = await profileSwitchOs(ids, String(os));
      const ok = res.filter((r) => r.ok).length;
      const fail = res.filter((r) => !r.ok);
      get().reload();
      storeBus.emit("profiles");
      void syncKick().catch(() => {});
      if (ok > 0) toast.ok(`Đã đổi ${ok} profile sang ${os}${fail.length ? `, ${fail.length} lỗi` : ""}`);
      if (fail.length > 0) toast.err(fail.map((f) => f.error).filter(Boolean).slice(0, 3).join("; "));
      if (fail.length === 0 && ids.length > 1) get().clearSelected();
    } catch (e) { toast.err(String(e)); }
  },

  bulkExportCookies: async () => {
    const { selected, profiles } = get();
    const ids = profiles.filter((p) => selected.has(p.id)).map((p) => p.id);
    if (ids.length === 0) return;
    try {
      const dir = await open({ directory: true, title: t("useProfile.cookiesExportPickFolder") });
      if (!dir || Array.isArray(dir)) return;
      const rows = await cookiesExportMany(ids, dir);
      const written = rows.filter((r) => r.file);
      const total = written.reduce((n, r) => n + r.count, 0);
      const failed = rows.filter((r) => r.error);
      const empty = rows.filter((r) => !r.file && !r.error).length;
      if (written.length > 0) {
        toast.ok(t("useProfile.cookiesBulkExported", { n: total, p: written.length }) + (empty > 0 ? t("useProfile.cookiesBulkEmpty", { n: empty }) : ""));
        try { await openPath(dir); } catch {}
      } else if (failed.length === 0) {
        toast.info(t("useProfile.cookiesBulkNone"));
      }
      if (failed.length > 0) {
        toast.err(t("useProfile.cookiesBulkFailed", { n: failed.length, why: failed.slice(0, 2).map((r) => `${r.name}: ${r.error}`).join("; ") }));
      }
    } catch (e) { toast.err(String(e)); }
  },

  // Dump selected profile FingerprintConfigs as a JSON array to clipboard.
  bulkExport: async () => {
    const ids = [...get().selected];
    if (ids.length === 0) return;
    try {
      const payloads = await Promise.all(ids.map((id) => profileGet(id)));
      await clip.write(JSON.stringify(payloads, null, 2));
      toast.ok(t("useProfile.copiedToClipboard", { n: payloads.length }));
    } catch (e) { toast.err(String(e)); }
  },

  // Selection (or everything) → one subfolder per profile, picked destination.
  exportProfilesToFolder: async () => {
    const { selected, profiles } = get();
    const ids = selected.size > 0 ? [...selected] : profiles.map((p) => p.id);
    if (ids.length === 0) return;
    try {
      const dest = await open({ directory: true, title: t("useProfile.exportPickFolderTitle") });
      if (!dest || Array.isArray(dest)) return;
      const r = await profileExportFolder(ids, dest);
      reportBundle("export", r.exported, ids.length, r.failed, r.warnings);
    } catch (e) { toast.err(t("useProfile.exportFailed", { e: String(e) })); }
  },

  // Picked folder's subfolders → fresh profiles (each subfolder = one profile).
  importProfilesFromFolder: async () => {
    if (get().importingBundle) return;
    try {
      const src = await open({ directory: true, title: t("useProfile.importPickFolderTitle") });
      if (!src || Array.isArray(src)) return;
      set({ importingBundle: true });
      try {
        const r = await profileImportFolder(src);
        await get().reload();
        storeBus.emit("profiles");
        if (r.imported > 0) void syncKick().catch(() => {});
        const skipped = r.skipped ?? 0;
        reportBundle("import", r.imported, r.imported + r.failed.length, r.failed, r.warnings, skipped);
      } finally {
        set({ importingBundle: false });
      }
    } catch (e) { toast.err(t("useProfile.importFailed", { e: String(e) })); }
  },
}));

/// One message for a bulk export/import that says what actually happened: all
/// done, or X of Y with the names and reasons of the rest — never a bare
/// "failed" that leaves 72 selected and 2 done unexplained.
function reportBundle(
  kind: "export" | "import",
  done: number,
  total: number,
  failed: { name: string; error: string }[],
  warnings: string[],
  skipped = 0,
) {
  if (failed.length === 0) {
    if (kind === "export") {
      toast.ok(t("useProfile.profilesExportedMany", { n: done }));
    } else if (done === 0 && skipped > 0) {
      toast.info(t("useProfile.profilesAllDuplicates", { skipped }));
    } else if (done === 0) {
      toast.info(t("useProfile.profilesImportEmpty"));
    } else if (skipped > 0) {
      toast.ok(t("useProfile.profilesImportedWithSkipped", { n: done, skipped }));
    } else if (done === 1) {
      toast.ok(t("useProfile.profileImportedOne"));
    } else {
      toast.ok(t("useProfile.profilesImportedMany", { n: done }));
    }
  } else {
    const detail = failed.slice(0, 5).map((f) => `${f.name}: ${f.error}`).join("; ") + (failed.length > 5 ? ` … (+${failed.length - 5})` : "");
    const vars = { ok: done, total, bad: failed.length, skipped, detail };
    if (kind === "export") toast.err(t("useProfile.exportPartial", vars));
    else if (skipped > 0) toast.err(t("useProfile.importPartialWithSkipped", vars));
    else toast.err(t("useProfile.importPartial", vars));
  }
  if (warnings.length > 0) {
    const w = warnings.slice(0, 3).join("; ") + (warnings.length > 3 ? ` … (+${warnings.length - 3})` : "");
    toast.err(t("useProfile.bundleWarnings", { n: warnings.length, detail: w }));
  }
}

/// The ids in the order the table paints them — a range covers what is visible.
function visibleIds(s: ProfileStore): string[] {
  return applyProfileFilters(
    s.profiles, s.proxies, s.search, s.folder, s.filters, s.running, s.sort,
  ).map((p) => p.id);
}

/// Shared with `useVisibleProfiles` so the rows on screen and the rows a range
/// covers cannot drift apart.
export function applyProfileFilters(
  profiles: ProfileMeta[],
  proxies: ProxyEntry[],
  search: string,
  folder: string,
  filters: ProfileFilters,
  running: Record<string, number> = {},
  sort: ProfileSort = "added",
): ProfileMeta[] {
  const q = search.trim().toLowerCase();
  const byId = new Map(proxies.map((p) => [p.id, p]));
  const kept = profiles.filter((p) => {
    if (folder !== "all" && p.folder !== folder) return false;
    if (q && !p.name.toLowerCase().includes(q) && !p.notes.toLowerCase().includes(q)) return false;
    if (filters.proxy === "bound" && !p.proxy_id) return false;
    if (filters.proxy === "direct" && p.proxy_id) return false;
    if (filters.country) {
      const cc = p.proxy_id ? byId.get(p.proxy_id)?.country ?? "" : "";
      if (cc.toUpperCase() !== filters.country.toUpperCase()) return false;
    }
    if (filters.status !== "all") {
      const isRunning = !!running[p.id];
      if ((filters.status === "running") !== isRunning) return false;
    }
    return true;
  });
  // Sorted here rather than in the table, so the rows on screen and the rows a
  // shift-click range covers stay the same list.
  return sortProfiles(kept, sort, { running, proxies: byId });
}
