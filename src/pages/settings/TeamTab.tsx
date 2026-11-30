import { useEffect, useState } from "react";
import { openUrl } from "@tauri-apps/plugin-opener";
import { Button, Input, Switch } from "@proxyshard/shardx-ui-kit";
import { toast } from "../../shared/model/toast";
import { useT } from "../../shared/i18n";
import { startTeamRole, useTeam } from "../../shared/model/teamRole";
import type { Settings, RemoteProfileStatus } from "../../entities/settings";
import { teamSyncList, teamSyncPull, teamServerStart, teamServerStop, teamServerStatus, teamServerConflict, teamSyncedElsewhere, firewallStatus, firewallGrant, type FirewallStatus, teamInviteJoin, tailscaleStatus, tailscaleLogin, tailscaleEnsureAcl, type AclSyncOutcome, autostartGet, autostartSet, tailscaleOauthGet, tailscaleOauthSet, tailscaleOauthVerify, tailscaleOauthClear } from "../../entities/settings";
import { clip } from "../../shared/lib/clipboard";
import { confirmModal } from "../../shared/model/confirm";
import { MembersPanel } from "./MembersPanel";
import { FirstDownload } from "./FirstDownload";
import { Section, Row, Block, Pill, Dot, Segmented } from "./ui";

const ROLE_LABEL = { admin: "Quản trị", manager: "Quản lý nhóm", member: "Thành viên" } as const;

function generateAdminToken(): string {
  const bytes = new Uint8Array(12);
  crypto.getRandomValues(bytes);
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function buildRecommendedAcl(tag: string, port: number): string {
  const cleanTag = (tag.trim() || "tag:hirlogin").startsWith("tag:")
    ? (tag.trim() || "tag:hirlogin")
    : `tag:${tag.trim()}`;
  return JSON.stringify(
    {
      tagOwners: { [cleanTag]: ["autogroup:admin"] },
      grants: [
        { src: ["autogroup:member"], dst: ["*"], ip: ["*"] },
        { src: [cleanTag], dst: ["*"], ip: [`tcp:${port || 8787}`] },
      ],
    },
    null,
    2,
  );
}

export function TeamTab({
  sync, onSyncChange, onSyncCommit, onDisconnect,
}: {
  sync: Settings["sync"];
  onSyncChange: (patch: Record<string, unknown>) => void;
  // Like onSyncChange, but persists to disk immediately instead of waiting
  // for "Lưu cài đặt". Every backend call reads the token from the saved
  // settings.json, not from this page's in-memory state — so a token handed
  // out by joining or starting a server must land on disk before anything
  // else (a `/me` refresh, an admin action) tries to use it, or that request
  // reads the previous, now-wrong token and gets a bogus 401.
  onSyncCommit: (patch: Record<string, unknown>) => Promise<void>;
  onDisconnect: () => void;
}) {
  const t = useT();
  const role = useTeam((s) => s.role);
  const [mode, setMode] = useState<"join" | "host">("join");
  const [serverRunning, setServerRunning] = useState(false);
  const [fw, setFw] = useState<FirewallStatus | null>(null);
  const [conflict, setConflict] = useState(false);
  const [syncedElsewhere, setSyncedElsewhere] = useState(false);
  const [fwBusy, setFwBusy] = useState(false);
  const [serverPort, setServerPort] = useState(8787);
  const [serverIp, setServerIp] = useState<string | null>(null);
  const [serverBusy, setServerBusy] = useState(false);
  const [joinCode, setJoinCode] = useState("");
  const [joinBusy, setJoinBusy] = useState(false);
  const [tsInstalled, setTsInstalled] = useState<boolean | null>(null);
  const [tsConnected, setTsConnected] = useState(false);
  const [tsIp, setTsIp] = useState<string | null>(null);
  const [tsLoggingIn, setTsLoggingIn] = useState(false);
  const [pulling, setPulling] = useState(false);
  const [autoStart, setAutoStart] = useState(false);
  const [advancedOpen, setAdvancedOpen] = useState(false);
  const [hostExtraOpen, setHostExtraOpen] = useState(false);
  const [syncTesting, setSyncTesting] = useState(false);
  const [firstDownload, setFirstDownload] = useState(false);
  const [syncRows, setSyncRows] = useState<RemoteProfileStatus[] | null>(null);
  const [oauth, setOauth] = useState({ clientId: "", hasSecret: false, isApiKey: false, tag: "" });
  const [oauthMode, setOauthMode] = useState<"oauth" | "apikey">("oauth");
  const [oauthEdit, setOauthEdit] = useState({ clientId: "", clientSecret: "", apiKey: "", tag: "tag:hirlogin" });
  const [oauthOpen, setOauthOpen] = useState(false);
  const [oauthSaving, setOauthSaving] = useState(false);
  const [aclOutcome, setAclOutcome] = useState<AclSyncOutcome | null>(null);
  const [aclBusy, setAclBusy] = useState(false);
  useEffect(() => {
    tailscaleOauthGet().then((o) => {
      const isApi = !!o.is_api_key;
      setOauth({ clientId: o.client_id, hasSecret: o.has_secret, isApiKey: isApi, tag: o.tag });
      setOauthMode(isApi ? "apikey" : "oauth");
      setOauthEdit((e) => ({ ...e, clientId: isApi ? "" : o.client_id, tag: o.tag || "tag:hirlogin" }));
    }).catch(() => {});
  }, []);
  const oauthReady = oauth.hasSecret && !!oauth.clientId;
  const runEnsureAcl = async (port = serverPort, silent = false) => {
    setAclBusy(true);
    try {
      const res = await tailscaleEnsureAcl(port);
      setAclOutcome(res);
      if (!silent) {
        if (res.status === "updated") toast.ok(res.message);
        else if (res.status === "already_ok") toast.ok(res.message);
        else toast.info("OAuth Client chưa có quyền Policy File — dùng nút Copy ACL chuẩn bên dưới nếu máy thành viên không vào được.");
      }
      return res;
    } catch (e) {
      if (!silent) toast.err(String(e));
      return null;
    } finally {
      setAclBusy(false);
    }
  };
  const saveOauth = async () => {
    const nextTag = oauthEdit.tag.trim() || "tag:hirlogin";
    let cid = "";
    let sec = "";
    if (oauthMode === "apikey") {
      const key = oauthEdit.apiKey.trim();
      if (!key && !(oauth.hasSecret && oauth.isApiKey)) {
        toast.err("Dán Tailscale API Access Token (bắt đầu bằng tskey-api-...).");
        return;
      }
      if (key && !key.startsWith("tskey-api-")) {
        toast.err("API Access Token của Tailscale phải bắt đầu bằng tskey-api-...");
        return;
      }
      cid = "api-key";
      sec = key;
    } else {
      cid = oauthEdit.clientId.trim();
      sec = oauthEdit.clientSecret.trim();
      const canKeepSecret = oauth.hasSecret && !oauth.isApiKey && cid === oauth.clientId;
      if (!cid || (!sec && !canKeepSecret)) { toast.err("Cần đủ Client ID và Client Secret."); return; }
    }
    setOauthSaving(true);
    try {
      await tailscaleOauthSet(cid, sec, nextTag);
      const isApi = oauthMode === "apikey";
      setOauth({ clientId: cid, hasSecret: true, isApiKey: isApi, tag: nextTag });
      setOauthEdit((e) => ({ ...e, clientSecret: "", apiKey: "" }));
      setOauthOpen(false);
      // Automatically patch Tailscale ACL (`tagOwners` + `tcp:{serverPort}`) when credential allows it.
      const acl = await runEnsureAcl(serverPort, true);
      if (acl?.status === "updated") {
        toast.ok(`Đã lưu & tự động mở cổng ${serverPort} + khai báo thẻ trên Tailscale ACL! Giờ chỉ cần tạo mã cho nhân sự.`);
      } else if (acl?.status === "already_ok") {
        toast.ok(`Đã lưu & xác nhận Tailscale ACL đã mở sẵn cổng ${serverPort}.`);
      } else {
        toast.ok("Đã lưu cấu hình Tailscale. Từ giờ mỗi mã nhân sự tự kèm quyền vào mạng.");
      }
      try {
        const matches = await tailscaleOauthVerify();
        if (matches === false) {
          toast.err("Key/OAuth này thuộc một tài khoản Tailscale khác với máy chủ — mã mời tạo ra sẽ đưa nhân sự vào nhầm mạng. Hãy lấy key từ đúng tài khoản Tailscale máy này đang đăng nhập.");
        }
      } catch { /* offline */ }
    } catch (e) { toast.err(String(e)); }
    finally { setOauthSaving(false); }
  };
  const clearOauth = async () => {
    const ok = await confirmModal({
      title: "Xoá cấu hình tự tạo mã Tailscale?",
      message: "App sẽ ngừng tự tạo Auth Key — quay lại phải dán tay như trước. Cấu hình trên Tailscale không bị ảnh hưởng, chỉ xoá khỏi máy này.",
      danger: true,
    });
    if (ok !== true) return;
    try {
      await tailscaleOauthClear();
      setOauth({ clientId: "", hasSecret: false, isApiKey: false, tag: "" });
      setOauthEdit({ clientId: "", clientSecret: "", apiKey: "", tag: "tag:hirlogin" });
      setAclOutcome(null);
      setOauthOpen(false);
      toast.ok("Đã xoá cấu hình Tailscale API.");
    } catch (e) { toast.err(String(e)); }
  };
  const isConnected = !!(sync?.enabled && sync?.server_url && sync?.token);
  const serverUrl = serverRunning ? `http://${serverIp ?? "127.0.0.1"}:${serverPort}` : (sync?.server_url ?? "");
  // Re-reads the live Tailscale IP right before minting a code — the Tailscale
  // address can change while this page sits open (reconnect, network switch),
  // and a code baked from a few minutes ago would send the new person to an
  // address that no longer answers.
  const getServerUrl = async () => {
    if (!serverRunning) return sync?.server_url ?? "";
    const st = await teamServerStatus().catch(() => null);
    if (st?.running) { setServerIp(st.tailscale_ip ?? null); return `http://${st.tailscale_ip ?? "127.0.0.1"}:${serverPort}`; }
    return serverUrl;
  };

  const refreshServer = async () => {
    try {
      const st = await teamServerStatus();
      setServerRunning(st.running);
      if (st.running) { setServerPort(st.port ?? 8787); setServerIp(st.tailscale_ip ?? null); setMode("host"); }
    } catch { /* ignore */ }
  };
  const refreshTs = () => tailscaleStatus().then((s) => {
    setTsInstalled(s.installed);
    setTsConnected(s.connected);
    setTsIp(s.ip ?? null);
    return s;
  }).catch(() => {
    setTsInstalled(false);
    setTsConnected(false);
    setTsIp(null);
    return { installed: false, connected: false, ip: null };
  });
  const loginTailscale = async () => {
    setTsLoggingIn(true);
    try {
      const res = await tailscaleLogin();
      if (res.connected && res.ip) {
        setTsConnected(true);
        setTsIp(res.ip);
        toast.ok(`Đã đăng nhập Tailscale (${res.ip})`);
        return true;
      }
      if (res.url) {
        await openUrl(res.url).catch(() => {});
      }
      toast.info("Hãy hoàn tất đăng nhập Tailscale trên trình duyệt vừa mở — app sẽ tự nhận khi xong.");
      for (let i = 0; i < 45; i++) {
        await new Promise((r) => setTimeout(r, 2000));
        const st = await refreshTs();
        if (st.connected && st.ip) {
          toast.ok(`Đã đăng nhập Tailscale (${st.ip}) — sẵn sàng bật máy chủ!`);
          return true;
        }
      }
      return false;
    } catch (e) {
      toast.err(String(e));
      return false;
    } finally {
      setTsLoggingIn(false);
    }
  };
  const refreshFw = () => firewallStatus().then(setFw).catch(() => setFw(null));
  // One admin prompt adds a rule for the app itself, so every port it uses is open.
  const grantFw = async () => {
    setFwBusy(true);
    try { await firewallGrant(); toast.ok("Đã cấp quyền mạng cho Hir-Login"); }
    catch (e) { toast.err(String(e)); }
    finally { setFwBusy(false); refreshFw(); }
  };
  const refreshConflict = () => teamServerConflict().then(setConflict).catch(() => setConflict(false));
  const refreshSyncedElsewhere = () => teamSyncedElsewhere().then(setSyncedElsewhere).catch(() => setSyncedElsewhere(false));
  useEffect(() => { startTeamRole(); refreshServer(); refreshTs(); refreshFw(); refreshConflict(); refreshSyncedElsewhere(); autostartGet().then(setAutoStart).catch(() => {}); }, []);

  const toggleServer = async () => {
    setServerBusy(true);
    try {
      if (serverRunning) {
        const synCleared = await teamServerStop();
        setServerRunning(false);
        // The file just changed under us — `sync` here is the Settings page's
        // own loaded-once copy, so nothing else tells it that.
        if (synCleared) onSyncChange({ enabled: false, server_url: null, token: null });
        useTeam.getState().refresh();
      } else {
        // Step 1: Ensure Tailscale is installed & logged in on this server PC before hosting.
        const ts = await refreshTs();
        if (!ts.installed) {
          toast.err("Máy này chưa cài Tailscale — bấm nút Tải & cài Tailscale rồi đăng nhập trước khi bật máy chủ.");
          return;
        }
        if (!ts.connected) {
          toast.info("Cần đăng nhập Tailscale trước khi bật máy chủ — đang mở trang đăng nhập…");
          const ok = await loginTailscale();
          if (!ok) return;
        }
        // Step 2: Auto-generate a strong admin token if the user left it blank.
        let token = (sync?.token ?? "").trim();
        if (token.length < 8) {
          token = generateAdminToken();
          onSyncChange({ token });
        }
        const actualPort = await teamServerStart(serverPort, token);
        setServerPort(actualPort);
        setServerRunning(true);
        const st = await teamServerStatus();
        setServerIp(st.tailscale_ip ?? null);
        const url = `http://${st.tailscale_ip ?? "127.0.0.1"}:${actualPort}`;
        await onSyncCommit({ enabled: true, server_url: url, token, device_name: sync?.device_name ?? null, slim_local: sync?.slim_local ?? true });
        useTeam.getState().refresh();
        // Step 3: Auto-grant Windows firewall so members are never blocked.
        const f = await firewallStatus().catch(() => null);
        setFw(f);
        if (f?.supported && !f.granted) await grantFw();
        // Step 4: Auto-configure Tailscale ACL (tagOwners + tcp:8787) if API Key / OAuth is saved.
        if (oauthReady) {
          await runEnsureAcl(actualPort, true);
        } else {
          setOauthOpen(true);
        }
        toast.ok(`Đã bật máy chủ tại ${st.tailscale_ip ?? "127.0.0.1"}:${actualPort}`);
      }
      refreshConflict();
      refreshSyncedElsewhere();
    } catch (e) { toast.err(String(e)); }
    finally { setServerBusy(false); }
  };

  const join = async () => {
    if (!joinCode.trim()) return;
    setJoinBusy(true);
    try {
      const res = await teamInviteJoin(joinCode.trim());
      await onSyncCommit({ enabled: true, server_url: res.url, token: res.token as string });
      toast.ok(`Đã kết nối tới ${res.url}`);
      setJoinCode("");
      // Take every profile of the team down now, once, with the count on screen — so none is
      // missing when somebody opens it a minute later.
      setFirstDownload(true);
      try {
        const n = await teamSyncPull();
        if (n > 0) { toast.ok(`Đã tải ${n} profile của nhóm`); window.dispatchEvent(new CustomEvent("store-changed")); }
      } catch (e) { toast.err(String(e)); }
      finally { setFirstDownload(false); }
      refreshTs();
      useTeam.getState().refresh();
      refreshConflict();
      refreshSyncedElsewhere();
    } catch (e) { toast.err(String(e)); }
    finally { setJoinBusy(false); }
  };

  const pull = async () => {
    setPulling(true);
    try {
      const n = await teamSyncPull();
      if (n === 0) toast.ok("Đã đồng bộ, không có profile mới");
      else { toast.ok(`Đã kéo ${n} profile mới`); window.dispatchEvent(new CustomEvent("store-changed")); }
    } catch (e) { toast.err(String(e)); }
    finally { setPulling(false); }
  };

  const testSync = async () => {
    setSyncTesting(true);
    setSyncRows(null);
    try {
      const rows = await teamSyncList();
      setSyncRows(rows);
      toast.ok(t("settings.syncTestOk", { n: rows.length }));
    } catch (e) { toast.err(String(e)); }
    finally { setSyncTesting(false); }
  };

  return (
    <div className="flex flex-col gap-4">
      <FirstDownload open={firstDownload} />
      {/* Where this machine stands */}
      <Section title="Kết nối">
        <Row
          label={serverRunning ? "Máy này đang làm máy chủ" : isConnected ? "Đã kết nối tới team" : "Chưa kết nối"}
          hint={
            serverRunning ? <span className="mono">{serverIp ?? "127.0.0.1"} · cổng {serverPort}</span>
            : isConnected ? <span className="mono">{sync?.server_url}</span>
            : "Tham gia bằng mã của quản trị, hoặc bật máy này làm máy chủ."
          }
        >
          <div className="flex flex-wrap items-center gap-2 sm:justify-end">
            <Pill tone={serverRunning || isConnected ? "success" : "neutral"}><Dot on={serverRunning || isConnected} />{serverRunning || isConnected ? "Đang hoạt động" : "Đang tắt"}</Pill>
            {isConnected && !serverRunning && (
              <>
                <Button variant="neutral" mode="stroke" size="small" isLoading={pulling} onClick={pull}>Đồng bộ ngay</Button>
                <Button variant="neutral" mode="stroke" size="small" onClick={async () => { await onDisconnect(); refreshSyncedElsewhere(); refreshConflict(); }}>Ngắt</Button>
              </>
            )}
          </div>
        </Row>
        {isConnected && role && (
          <Row label="Vai trò của bạn" hint={role === "member" ? "Chỉ dùng profile trong thư mục được chia sẻ." : role === "manager" ? "Toàn quyền trong thư mục được giao hoặc tự tạo." : "Toàn quyền."}>
            <div className="sm:text-right"><Pill tone={role === "admin" ? "primary" : "neutral"}>{ROLE_LABEL[role]}</Pill></div>
          </Row>
        )}
      </Section>

      {conflict && (
        <Section title="⚠️ Máy này đang dính 2 team cùng lúc" desc="Máy này vừa làm máy chủ cho team của bạn, vừa đang là thành viên của một team khác — rất dễ nhầm hồ sơ giữa hai bên. Nếu không cố ý, hãy tắt một trong hai: tắt máy chủ ở dưới, hoặc vào mục Nâng cao xoá kết nối tới team kia.">
          <div />
        </Section>
      )}

      <div><Segmented value={mode} onChange={setMode} options={[{ value: "join", label: "Tham gia team" }, { value: "host", label: "Làm máy chủ" }]} /></div>

      {mode === "join" && (
        <Section title="Tham gia team bằng mã" desc="Dán mã quản trị gửi cho bạn (bắt đầu bằng HIR-). Mã mới sẽ thay kết nối hiện tại.">
          <Block>
            {serverRunning && (
              <div className="rounded-lg bg-warning-alpha-10 p-3 text-paragraph-xs text-warning-base">
                Máy này đang làm máy chủ cho team của bạn — tắt máy chủ ở mục "Làm máy chủ" trước khi tham gia team khác.
              </div>
            )}
            <div className="flex gap-2">
              <div className="flex-1"><Input inputSize="small" value={joinCode} onChange={(e) => setJoinCode(e.target.value)} placeholder="HIR-XXXX-XXXX-..." disabled={serverRunning} /></div>
              <Button variant="primary" mode="filled" size="small" onClick={join} isLoading={joinBusy} disabled={!joinCode.trim() || serverRunning}>Kết nối</Button>
            </div>
            {tsInstalled === false && !isConnected && (
              <div className="flex flex-wrap items-center gap-2 rounded-lg bg-warning-alpha-10 p-3 text-paragraph-xs">
                <span className="text-warning-base">Máy này chưa cài HirLogin Server (Tailscale).</span>
                <Button variant="neutral" mode="stroke" size="xsmall" onClick={() => openUrl("https://tailscale.com/download").catch(() => {})}>Tải và cài</Button>
                <span className="text-text-soft-400">Cài xong dán mã là tự vào mạng.</span>
              </div>
            )}
          </Block>
        </Section>
      )}

      {mode === "host" && (
        <Section title="Làm máy chủ" desc="Đăng nhập Tailscale rồi bấm Bật máy chủ — app tự tạo token, mở tường lửa và cấu hình mạng cho nhân sự.">
          {!serverRunning && syncedElsewhere && (
            <Block>
              <div className="rounded-lg bg-warning-alpha-10 p-3 text-paragraph-xs text-warning-base">
                Máy này đang là thành viên của một team khác — vào mục Nâng cao bên dưới, bấm Ngắt để rời team đó trước khi làm máy chủ.
              </div>
            </Block>
          )}
          <Row
            label="Bước 1 · Tài khoản Tailscale"
            hint={
              tsInstalled === false
                ? "Chưa cài Tailscale trên máy này."
                : tsConnected && tsIp
                  ? <>Đã đăng nhập · <span className="mono">{tsIp}</span></>
                  : "Chưa đăng nhập Tailscale. Đăng nhập tài khoản quản trị để máy nhân sự kết nối vào."
            }
          >
            <div className="flex flex-wrap items-center gap-2 sm:justify-end">
              {tsInstalled === false ? (
                <Button variant="primary" mode="stroke" size="small" onClick={() => openUrl("https://tailscale.com/download").catch(() => {})}>
                  Tải & cài Tailscale
                </Button>
              ) : tsConnected ? (
                <Pill tone="success"><Dot on />Đã đăng nhập</Pill>
              ) : (
                <Button variant="primary" mode="filled" size="small" onClick={loginTailscale} isLoading={tsLoggingIn}>
                  Đăng nhập Tailscale
                </Button>
              )}
            </div>
          </Row>
          <Row label="Bước 2 · Máy chủ Hir-Login" hint={serverRunning ? `Đang chạy ở cổng ${serverPort}` : "Tự tạo Token quản trị & cấp tường lửa khi bật"}>
            <div className="sm:text-right">
              <Button variant={serverRunning ? "neutral" : "primary"} mode={serverRunning ? "stroke" : "filled"} size="small" onClick={toggleServer} isLoading={serverBusy || tsLoggingIn} disabled={!serverRunning && syncedElsewhere}>
                {serverRunning ? "Tắt máy chủ" : "Bật máy chủ"}
              </Button>
            </div>
          </Row>
          {!serverRunning && (
            <Block>
              <button type="button" onClick={() => setHostExtraOpen((v) => !v)} className="self-start border-0 bg-transparent p-0 text-label-xs text-text-soft-400 hover:text-text-strong-950">
                {hostExtraOpen ? "▾ Ẩn tuỳ chọn cổng & token riêng" : "▸ Tuỳ chọn cổng & token riêng (mặc định tự tạo)"}
              </button>
              {hostExtraOpen && (
                <div className="mt-2 flex flex-col gap-2">
                  <Input inputSize="small" type="number" label="Cổng" value={serverPort} onChange={(e) => setServerPort(Number(e.target.value) || 8787)} />
                  <Input inputSize="small" type="password" label="Token quản trị (để trống = tự tạo ngẫu nhiên)" value={sync?.token ?? ""} onChange={(e) => onSyncChange({ token: e.target.value })} placeholder="Tự động tạo khi bấm Bật máy chủ" />
                </div>
              )}
            </Block>
          )}
          <Row label="Tự mở khi bật máy" hint="Máy chủ tự chạy lại và thu nhỏ vào khay hệ thống.">
            <div className="sm:flex sm:justify-end">
              <Switch checked={autoStart} onChange={async (v) => { try { await autostartSet(v); setAutoStart(v); toast.ok(v ? "Sẽ tự mở khi bật máy" : "Đã tắt tự mở"); } catch (e) { toast.err(String(e)); } }} />
            </div>
          </Row>
          {serverRunning && (
            <Block>
              <div className="flex flex-col gap-0.5">
                <span className="text-label-sm text-text-strong-950">Bước 3 · Tự động mở ACL & cấp mã Tailscale cho nhân sự</span>
                <span className="text-paragraph-xs text-text-soft-400">
                  Dán 1 lần duy nhất để app tự cấu hình ACL cổng {serverPort} và tự gắn quyền mạng vào mỗi mã ở mục <b>Nhân sự</b> bên dưới.
                </span>
              </div>
              {oauthReady ? (
                <div className="flex flex-col gap-2">
                  <div className="flex flex-wrap items-center gap-2">
                    <Pill tone="success"><Dot on />{oauth.isApiKey ? "Đã bật (API Key)" : "Đã bật (OAuth)"} · {oauth.tag || "tag:hirlogin"}</Pill>
                    <Button variant="neutral" mode="stroke" size="xsmall" isLoading={aclBusy} onClick={() => runEnsureAcl(serverPort, false)}>
                      Kiểm tra & tự mở cổng {serverPort} trên Tailscale
                    </Button>
                  </div>
                  {aclOutcome?.status === "no_permission" && (
                    <div className="flex flex-col gap-2 rounded-lg bg-warning-alpha-10 p-3 text-paragraph-xs text-warning-base">
                      <span>OAuth Client hiện chưa có quyền sửa ACL (Policy File). Nếu máy thành viên báo <b>hết thời gian chờ</b>, dán nhanh đoạn ACL chuẩn dưới đây vào <b>console.tailscale.com → Access controls → JSON editor</b> (dùng được cho mọi máy chủ, không cần sửa IP nữa):</span>
                      <div className="flex flex-wrap gap-2">
                        <Button variant="primary" mode="stroke" size="xsmall" onClick={async () => { await clip.write(buildRecommendedAcl(oauth.tag || "tag:hirlogin", serverPort)); toast.ok("Đã copy ACL chuẩn — dán vào Tailscale JSON editor rồi bấm Save"); }}>
                          Copy ACL chuẩn
                        </Button>
                        <Button variant="neutral" mode="stroke" size="xsmall" onClick={() => openUrl("https://login.tailscale.com/admin/acls/file").catch(() => {})}>
                          Mở Tailscale ACL
                        </Button>
                      </div>
                    </div>
                  )}
                  <div className="flex gap-3">
                    <button type="button" className="self-start border-0 bg-transparent p-0 text-paragraph-xs text-text-soft-400 underline hover:text-text-sub-600" onClick={() => setOauthOpen((v) => !v)}>
                      Đổi cấu hình
                    </button>
                    <button type="button" className="self-start border-0 bg-transparent p-0 text-paragraph-xs text-text-soft-400 underline hover:text-error-base" onClick={clearOauth}>
                      Xoá cấu hình
                    </button>
                  </div>
                </div>
              ) : (
                <div>
                  <Button variant="primary" mode="stroke" size="small" onClick={() => setOauthOpen((v) => !v)}>Thiết lập tự động</Button>
                </div>
              )}
              {oauthOpen && (
                <div className="flex flex-col gap-2.5 rounded-lg bg-bg-weak-50 p-3 ring-1 ring-inset ring-stroke-soft-200">
                  <Segmented
                    value={oauthMode}
                    onChange={(v) => setOauthMode(v as "oauth" | "apikey")}
                    options={[
                      { value: "oauth", label: "OAuth Client (vĩnh viễn · khuyên dùng)" },
                      { value: "apikey", label: "API Key (nhanh · hạn 90 ngày)" },
                    ]}
                  />
                  {oauthMode === "oauth" ? (
                    <>
                      <div className="flex flex-col gap-1.5 rounded-md bg-bg-white-0 p-2.5 text-paragraph-xs text-text-sub-600 ring-1 ring-inset ring-stroke-soft-200">
                        <div className="flex flex-wrap items-center justify-between gap-2">
                          <span className="font-medium text-text-strong-950">Tạo 1 lần — dùng vĩnh viễn cho mọi máy chủ:</span>
                          <Button variant="primary" mode="stroke" size="xsmall" onClick={() => openUrl("https://login.tailscale.com/admin/settings/trust-credentials/add").catch(() => {})}>
                            Mở trang tạo OAuth Client
                          </Button>
                        </div>
                        <span>Chọn <b>OAuth</b> → bước <b>2 Scopes</b> tick <b>Write</b> đúng 3 mục:</span>
                        <ul className="m-0 list-disc pl-4 text-text-strong-950">
                          <li><b>General → Policy File</b>: Write <span className="text-text-soft-400">(tự mở cổng {serverPort} & khai báo thẻ trên ACL)</span></li>
                          <li><b>Devices → Core</b>: Write <span className="text-text-soft-400">(kiểm tra đúng tailnet máy chủ)</span></li>
                          <li><b>Keys → Auth Keys</b>: Write + chọn thẻ <span className="text-text-soft-400">(vd: tag:hirgroup — tự tạo mã nhân sự)</span></li>
                        </ul>
                      </div>
                      <Input inputSize="small" value={oauthEdit.clientId} onChange={(e) => setOauthEdit((s) => ({ ...s, clientId: e.target.value }))} label="Client ID" placeholder="k..." />
                      <Input inputSize="small" type="password" value={oauthEdit.clientSecret} onChange={(e) => setOauthEdit((s) => ({ ...s, clientSecret: e.target.value }))} label="Client Secret" placeholder={oauth.hasSecret && !oauth.isApiKey ? "Đã lưu — dán lại nếu muốn đổi" : "tskey-client-..."} />
                      <Input inputSize="small" value={oauthEdit.tag} onChange={(e) => setOauthEdit((s) => ({ ...s, tag: e.target.value }))} label="Thẻ (tag) đã gán cho OAuth Client — gõ đúng tên bạn đã đặt" placeholder="vd: tag:hirgroup" />
                    </>
                  ) : (
                    <>
                      <span className="text-paragraph-xs text-text-sub-600">
                        Vào <a href="#" className="text-primary-base hover:underline" onClick={(e) => { e.preventDefault(); openUrl("https://login.tailscale.com/admin/settings/keys").catch(() => {}); }}>Tailscale → Settings → Keys</a>, bấm <b>Generate access token</b> rồi dán vào đây — app sẽ <b>tự khai báo thẻ, tự mở cổng {serverPort} trong ACL</b> và tự cấp mã cho từng nhân sự (hạn tối đa 90 ngày).
                      </span>
                      <Input inputSize="small" type="password" value={oauthEdit.apiKey} onChange={(e) => setOauthEdit((s) => ({ ...s, apiKey: e.target.value }))} label="Tailscale API Access Token" placeholder={oauth.hasSecret && oauth.isApiKey ? "Đã lưu — dán lại nếu muốn đổi" : "tskey-api-..."} />
                      <Input inputSize="small" value={oauthEdit.tag} onChange={(e) => setOauthEdit((s) => ({ ...s, tag: e.target.value }))} label="Tên thẻ cho nhân sự (mặc định tag:hirlogin, app tự tạo giúp)" placeholder="tag:hirlogin" />
                    </>
                  )}
                  <div><Button variant="primary" mode="filled" size="small" onClick={saveOauth} isLoading={oauthSaving}>Lưu & tự cấu hình</Button></div>
                </div>
              )}
            </Block>
          )}
        </Section>
      )}

      {fw?.supported && (
        <Section title="Quyền mạng (tường lửa Windows)" desc="Cho phép Hir-Login và trình duyệt của nó đi qua tường lửa, mọi cổng — hết các hộp hỏi quyền và lỗi không kết nối được. Chỉ cần làm một lần trên mỗi máy.">
          <Row label="Trạng thái" hint={fw.granted ? "Đã cho phép." : "Chưa cho phép. Bấm nút, Windows sẽ hỏi quyền quản trị một lần."}>
            <div className="flex flex-wrap items-center gap-2 sm:justify-end">
              {fw.granted ? (
                <>
                  <Pill tone="success"><Dot on />Đã cấp</Pill>
                  <Button variant="neutral" mode="stroke" size="xsmall" onClick={grantFw} isLoading={fwBusy}>Cấp lại</Button>
                </>
              ) : (
                <Button variant="primary" mode="stroke" size="small" onClick={grantFw} isLoading={fwBusy}>Cấp quyền mạng</Button>
              )}
            </div>
          </Row>
        </Section>
      )}

      {/* Nhân sự belongs to whichever team this tab is actually showing — hiding
          it when the tab doesn't match keeps the page from implying you can
          manage a team's people while a banner just above says you can't touch
          that team from here right now (hosting while on "Tham gia", or vice
          versa).
          No separate Auth Key panel: deleting a member already revokes their
          key (MembersPanel's `revokeKeysFor`), so there is nothing routine left
          to manage by hand — only an edge case (a member renamed after their
          key was minted) would need Tailscale's own console instead. */}
      {mode === (serverRunning ? "host" : "join") && (
        <MembersPanel getServerUrl={getServerUrl} oauthReady={oauthReady} onOpenOauthSetup={() => setOauthOpen(true)} />
      )}

      <button type="button" onClick={() => setAdvancedOpen((v) => !v)} className="self-start border-0 bg-transparent p-0 text-label-xs text-text-sub-600 hover:text-text-strong-950">
        {advancedOpen ? "▾ Ẩn cấu hình nâng cao" : "▸ Cấu hình nâng cao"}
      </button>
      {advancedOpen && (
        <Section title="Nâng cao" desc="Tự điền khi dùng mã. Chỉ chỉnh tay nếu bạn tự host sync server riêng.">
          <Row label={t("settings.syncServerUrlLabel")}>
            <Input inputSize="small" value={sync?.server_url ?? ""} placeholder="http://100.x.x.x:8787"
              onChange={(e) => onSyncChange({ server_url: e.target.value, enabled: !!(e.target.value.trim() && (sync?.token ?? "").trim()) })} />
          </Row>
          <Row label={t("settings.syncTokenLabel")}>
            <Input inputSize="small" type="password" value={sync?.token ?? ""}
              onChange={(e) => onSyncChange({ token: e.target.value, enabled: !!(e.target.value.trim() && (sync?.server_url ?? "").trim()) })} />
          </Row>
          <Row label={t("settings.syncSlimLocalLabel")} hint={t("settings.syncSlimLocalHint")}>
            <div className="sm:flex sm:justify-end"><Switch checked={sync?.slim_local ?? true} onChange={(c) => onSyncChange({ slim_local: c })} /></div>
          </Row>
          <Row label={t("settings.syncDeviceNameLabel")}>
            <Input inputSize="small" value={sync?.device_name ?? ""} placeholder={t("settings.syncDeviceNamePlaceholder")} onChange={(e) => onSyncChange({ device_name: e.target.value })} />
          </Row>
          <Row label={t("settings.syncTestBtn")} hint={t("settings.syncTestHint")}>
            <div className="sm:text-right"><Button variant="neutral" mode="stroke" size="small" onClick={testSync} isLoading={syncTesting}>{t("settings.syncTestBtn")}</Button></div>
          </Row>
          {syncRows && (
            <Block>
              {syncRows.length === 0 && <span className="text-paragraph-xs text-text-soft-400">{t("settings.syncNoProfilesYet")}</span>}
              {syncRows.map((r) => (
                <div key={r.id} className="flex items-center justify-between gap-2 text-paragraph-xs">
                  <span className="mono truncate text-text-sub-600">{r.id}</span>
                  <span className={r.locked ? "text-warning-base" : "text-success-base"}>{r.locked ? t("settings.syncLockedBy", { holder: r.holder ?? "?" }) : t("settings.syncFree")}</span>
                </div>
              ))}
            </Block>
          )}
        </Section>
      )}
    </div>
  );
}
