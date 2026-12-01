import { useCallback, useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "@proxyshard/shardx-ui-kit";
import {
  AddIcon,
  CopyIcon,
  DeleteIcon,
  GlobeIcon,
  PlayIcon,
  RefreshIcon,
  StopIcon,
} from "../../shared/icons";
import { clip } from "../../shared/lib/clipboard";
import { toast } from "../../shared/model/toast";

export type Ipv6Interface = {
  name: string;
  index: number;
  prefix: string;
  prefix_len: number;
  primary_ip: string;
  current_count: number;
  status: string;
};

export type Ipv6EnvInfo = {
  interfaces: Ipv6Interface[];
  public_ipv6: string | null;
  managed_count: number;
  managed_interface: string | null;
  managed_ips: string[];
};

export type Ipv6ProxyItem = {
  host: string;
  port: number;
  username: string;
  password: string;
  ipv6: string;
  formatted: string;
};

export type Ipv6ProxyStatus = {
  running: boolean;
  mode: string;
  bind_host: string;
  start_port: number;
  port_count: number;
  ip_count: number;
  username: string;
  password: string;
  items: Ipv6ProxyItem[];
};

type GenerateReply = {
  prefix: string;
  prefix_len: number;
  ips: string[];
};

type ListTab = "proxies" | "generated" | "managed";

const QUICK_COUNTS = [10, 50, 100, 500, 1000, 2000];

export function Ipv6Plugin({
  onStatusChange,
}: {
  onStatusChange?: (s: Ipv6ProxyStatus) => void;
}) {
  const [env, setEnv] = useState<Ipv6EnvInfo | null>(null);
  const [loadingEnv, setLoadingEnv] = useState(false);

  const [selectedIface, setSelectedIface] = useState("");
  const [prefix, setPrefix] = useState("");
  const [prefixLen, setPrefixLen] = useState(64);
  const [count, setCount] = useState(100);

  const [generatedIps, setGeneratedIps] = useState<string[]>([]);
  const [busyGen, setBusyGen] = useState(false);
  const [busyApply, setBusyApply] = useState(false);
  const [busyRemove, setBusyRemove] = useState(false);

  // Local HTTP proxy pool state
  const [mode, setMode] = useState<"dedicated" | "rotating">("dedicated");
  const [bindHost, setBindHost] = useState("127.0.0.1");
  const [startPort, setStartPort] = useState(30000);
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [proxyStatus, setProxyStatus] = useState<Ipv6ProxyStatus | null>(null);
  const [busyProxy, setBusyProxy] = useState(false);
  const [busyImport, setBusyImport] = useState(false);

  const [tab, setTab] = useState<ListTab>("generated");
  const [filterText, setFilterText] = useState("");

  const refreshEnv = useCallback(async () => {
    setLoadingEnv(true);
    try {
      const info = await invoke<Ipv6EnvInfo>("plugin_ipv6_env");
      setEnv(info);
      if (info.interfaces.length > 0) {
        setSelectedIface((prev) => {
          const match = info.interfaces.find((i) => i.name === prev);
          const pick = match ?? info.interfaces[0];
          if (!prev || !match) {
            setPrefix(pick.prefix);
            setPrefixLen(pick.prefix_len || 64);
          }
          return pick.name;
        });
      }
      const st = await invoke<Ipv6ProxyStatus>("plugin_ipv6_proxy_status");
      setProxyStatus(st);
      onStatusChange?.(st);
      if (st.running) setTab("proxies");
    } catch (e: any) {
      toast.err(`Không đọc được thông tin card mạng IPv6: ${e}`);
    } finally {
      setLoadingEnv(false);
    }
  }, [onStatusChange]);

  useEffect(() => {
    void refreshEnv();
  }, [refreshEnv]);

  const handleSelectIface = (name: string) => {
    setSelectedIface(name);
    const found = env?.interfaces.find((i) => i.name === name);
    if (found) {
      setPrefix(found.prefix);
      setPrefixLen(found.prefix_len || 64);
    }
  };

  const handleGenerate = async () => {
    const cleanPrefix = prefix.trim();
    if (!cleanPrefix) {
      toast.err("Nhập dải IPv6 (prefix) trước khi tạo, ví dụ 2402:800:xxxx:xxxx::/64");
      return;
    }
    setBusyGen(true);
    try {
      const res = await invoke<GenerateReply>("plugin_ipv6_generate", {
        prefix: cleanPrefix,
        prefixLen,
        count: Math.max(1, Math.min(10000, count)),
      });
      setPrefix(res.prefix);
      setPrefixLen(res.prefix_len);
      setGeneratedIps(res.ips);
      setTab("generated");
      toast.ok(`Đã tạo ${res.ips.length.toLocaleString()} địa chỉ IPv6 trong dải ${res.prefix}/${res.prefix_len}`);
    } catch (e: any) {
      toast.err(`Không tạo được danh sách IPv6: ${e}`);
    } finally {
      setBusyGen(false);
    }
  };

  const handleApplyToAdapter = async () => {
    if (!selectedIface) {
      toast.err("Chưa chọn card mạng để gắn IPv6");
      return;
    }
    if (generatedIps.length === 0) {
      toast.err("Hãy bấm “Tạo danh sách IPv6” trước");
      return;
    }
    setBusyApply(true);
    try {
      const added = await invoke<number>("plugin_ipv6_apply", {
        interface: selectedIface,
        prefixLen,
        ips: generatedIps,
      });
      toast.ok(`Đã gắn ${added.toLocaleString()} IPv6 lên card mạng "${selectedIface}"`);
      await refreshEnv();
    } catch (e: any) {
      toast.err(`Gắn IPv6 lên card mạng thất bại: ${e}`);
    } finally {
      setBusyApply(false);
    }
  };

  const handleRemoveManaged = async () => {
    const targets = env?.managed_ips?.length ? env.managed_ips : generatedIps;
    if (targets.length === 0) {
      toast.info("Không có IPv6 nào do Hir-Login gắn để xoá");
      return;
    }
    setBusyRemove(true);
    try {
      const removed = await invoke<number>("plugin_ipv6_remove", {
        interface: env?.managed_interface || selectedIface || null,
        ips: targets,
      });
      toast.ok(`Đã gỡ ${removed.toLocaleString()} IPv6 khỏi card mạng`);
      await refreshEnv();
    } catch (e: any) {
      toast.err(`Gỡ IPv6 thất bại: ${e}`);
    } finally {
      setBusyRemove(false);
    }
  };

  const handleStartProxy = async () => {
    const poolIps =
      env?.managed_ips && env.managed_ips.length > 0
        ? env.managed_ips
        : generatedIps;
    if (poolIps.length === 0) {
      toast.err("Chưa có danh sách IPv6 — hãy tạo và gắn IPv6 lên card mạng trước");
      return;
    }
    setBusyProxy(true);
    try {
      const st = await invoke<Ipv6ProxyStatus>("plugin_ipv6_proxy_start", {
        ips: poolIps,
        bindHost: bindHost.trim() || "127.0.0.1",
        startPort: Number(startPort) || 30000,
        mode,
        username: username.trim(),
        password: password.trim(),
      });
      setProxyStatus(st);
      onStatusChange?.(st);
      setTab("proxies");
      toast.ok(
        st.mode === "rotating"
          ? `Đã bật 1 cổng proxy xoay vòng (${st.bind_host}:${st.start_port}) dùng ${st.ip_count} IPv6`
          : `Đã bật ${st.port_count} cổng proxy HTTP (${st.start_port}–${st.start_port + st.port_count - 1})`,
      );
    } catch (e: any) {
      toast.err(`Không bật được Proxy Server IPv6: ${e}`);
    } finally {
      setBusyProxy(false);
    }
  };

  const handleStopProxy = async () => {
    setBusyProxy(true);
    try {
      const st = await invoke<Ipv6ProxyStatus>("plugin_ipv6_proxy_stop");
      setProxyStatus(st);
      onStatusChange?.(st);
      toast.info("Đã tắt Proxy Server IPv6");
    } catch (e: any) {
      toast.err(`Không tắt được Proxy Server: ${e}`);
    } finally {
      setBusyProxy(false);
    }
  };

  const handleImportToProxies = async () => {
    const items = proxyStatus?.items ?? [];
    if (items.length === 0) {
      toast.err("Hãy bật Proxy Server trước rồi nhập vào mục Proxy");
      return;
    }
    setBusyImport(true);
    try {
      const n = await invoke<number>("plugin_ipv6_import_proxies", { items });
      toast.ok(`Đã thêm ${n} proxy IPv6 vào mục Proxy của Hir-Login`);
    } catch (e: any) {
      toast.err(`Nhập proxy thất bại: ${e}`);
    } finally {
      setBusyImport(false);
    }
  };

  const copyAllCurrent = () => {
    let lines: string[] = [];
    if (tab === "proxies") {
      lines = (proxyStatus?.items ?? []).map((x) => x.formatted);
    } else if (tab === "managed") {
      lines = env?.managed_ips ?? [];
    } else {
      lines = generatedIps;
    }
    if (lines.length === 0) {
      toast.info("Danh sách đang trống");
      return;
    }
    clip.write(lines.join("\n"));
    toast.ok(`Đã copy ${lines.length.toLocaleString()} dòng`);
  };

  const q = filterText.trim().toLowerCase();
  const filteredProxies = useMemo(() => {
    const list = proxyStatus?.items ?? [];
    if (!q) return list;
    return list.filter(
      (x) =>
        x.formatted.toLowerCase().includes(q) ||
        x.ipv6.toLowerCase().includes(q) ||
        String(x.port).includes(q),
    );
  }, [proxyStatus, q]);

  const filteredGenerated = useMemo(() => {
    if (!q) return generatedIps;
    return generatedIps.filter((ip) => ip.toLowerCase().includes(q));
  }, [generatedIps, q]);

  const filteredManaged = useMemo(() => {
    const list = env?.managed_ips ?? [];
    if (!q) return list;
    return list.filter((ip) => ip.toLowerCase().includes(q));
  }, [env, q]);

  return (
    <div className="flex flex-col gap-3.5 pb-6">
      {/* Environment summary strip */}
      <div className="flex flex-wrap items-center justify-between gap-3 rounded-xl bg-bg-white-0 px-4 py-3 ring-1 ring-inset ring-stroke-soft-200">
        <div className="flex flex-wrap items-center gap-3 text-paragraph-xs">
          <div className="flex items-center gap-2">
            <GlobeIcon className="size-4 text-primary-base" />
            <span className="text-text-soft-400">IPv6 công khai:</span>
            {env?.public_ipv6 ? (
              <button
                type="button"
                className="mono cursor-pointer rounded bg-success-alpha-10 px-2 py-0.5 font-medium text-success-base hover:opacity-80"
                onClick={() => {
                  clip.write(env.public_ipv6!);
                  toast.ok("Đã copy IPv6 công khai");
                }}
                title="Bấm để copy"
              >
                {env.public_ipv6}
              </button>
            ) : (
              <span className="rounded bg-bg-weak-50 px-2 py-0.5 text-text-soft-400">
                {loadingEnv ? "Đang kiểm tra…" : "Chưa phát hiện IPv6 công khai"}
              </span>
            )}
          </div>
          <span className="text-stroke-sub-300">|</span>
          <div className="text-text-sub-600">
            Đang gắn trên máy:{" "}
            <strong className="text-text-strong-950">
              {(env?.managed_count ?? 0).toLocaleString()}
            </strong>{" "}
            IPv6
            {env?.managed_interface ? ` (${env.managed_interface})` : ""}
          </div>
        </div>
        <Button
          variant="neutral"
          mode="stroke"
          size="xsmall"
          isLoading={loadingEnv}
          leftIcon={<RefreshIcon className="size-3.5" />}
          onClick={() => void refreshEnv()}
        >
          Quét lại card mạng
        </Button>
      </div>

      {/* Main 2-column config grid */}
      <div className="grid grid-cols-1 gap-3.5 lg:grid-cols-2">
        {/* Card 1: Generate & bind IPv6 */}
        <div className="flex flex-col gap-3 rounded-xl bg-bg-white-0 p-4 ring-1 ring-inset ring-stroke-soft-200">
          <div className="flex items-center justify-between">
            <h2 className="m-0 text-label-sm font-semibold text-text-strong-950">
              1. Tạo & gắn IPv6 trên thiết bị
            </h2>
            <span className="text-paragraph-xs text-text-soft-400">
              Tối đa 10.000 IP / lần
            </span>
          </div>

          <div className="grid grid-cols-1 gap-2.5 sm:grid-cols-2">
            <label className="flex flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">Card mạng (Adapter)</span>
              <select
                value={selectedIface}
                onChange={(e) => handleSelectIface(e.target.value)}
                className="h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              >
                {env?.interfaces.length ? (
                  env.interfaces.map((it) => (
                    <option key={it.name} value={it.name}>
                      {it.name} ({it.prefix}/{it.prefix_len} · {it.current_count} IP)
                    </option>
                  ))
                ) : (
                  <option value="">Không tìm thấy card có IPv6 toàn cục</option>
                )}
              </select>
            </label>

            <div className="grid grid-cols-[1fr_76px] gap-2">
              <label className="flex flex-col gap-1">
                <span className="text-label-xs text-text-sub-600">Dải Prefix IPv6</span>
                <input
                  value={prefix}
                  onChange={(e) => setPrefix(e.target.value)}
                  placeholder="2402:800:xxxx:xxxx::"
                  className="mono h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
                />
              </label>
              <label className="flex flex-col gap-1">
                <span className="text-label-xs text-text-sub-600">Prefix</span>
                <input
                  type="number"
                  min={32}
                  max={120}
                  value={prefixLen}
                  onChange={(e) => setPrefixLen(Number(e.target.value) || 64)}
                  className="mono h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
                />
              </label>
            </div>
          </div>

          <div className="flex flex-wrap items-end gap-2">
            <label className="flex w-28 flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">Số lượng IPv6</span>
              <input
                type="number"
                min={1}
                max={10000}
                value={count}
                onChange={(e) => setCount(Math.max(1, Math.min(10000, Number(e.target.value) || 1)))}
                className="mono h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </label>
            <div className="flex flex-wrap items-center gap-1.5 pb-0.5">
              {QUICK_COUNTS.map((n) => (
                <button
                  key={n}
                  type="button"
                  onClick={() => setCount(n)}
                  className={`cursor-pointer rounded-md px-2 py-1 text-[11px] font-medium transition-colors ${
                    count === n
                      ? "bg-primary-alpha-10 text-primary-base ring-1 ring-inset ring-primary-alpha-24"
                      : "bg-bg-weak-50 text-text-sub-600 hover:text-text-strong-950"
                  }`}
                >
                  {n}
                </button>
              ))}
            </div>
          </div>

          <div className="flex flex-wrap items-center gap-2 pt-1">
            <Button
              variant="primary"
              mode="filled"
              size="small"
              isLoading={busyGen}
              leftIcon={<AddIcon className="size-4" />}
              onClick={() => void handleGenerate()}
            >
              Tạo danh sách IPv6
            </Button>
            <Button
              variant="neutral"
              mode="stroke"
              size="small"
              isLoading={busyApply}
              disabled={generatedIps.length === 0 || !selectedIface}
              onClick={() => void handleApplyToAdapter()}
            >
              Gắn lên card mạng ({generatedIps.length})
            </Button>
            <Button
              variant="error"
              mode="ghost"
              size="small"
              isLoading={busyRemove}
              disabled={(env?.managed_count ?? 0) === 0 && generatedIps.length === 0}
              leftIcon={<DeleteIcon className="size-3.5" />}
              onClick={() => void handleRemoveManaged()}
            >
              Gỡ IPv6 đã gắn
            </Button>
          </div>
          <p className="m-0 text-[11px] text-text-soft-400">
            Trên Windows sẽ bật 1 hộp thoại xác nhận quyền Admin (UAC) duy nhất và gắn với cờ{" "}
            <code className="mono">-SkipAsSource</code> để không ảnh hưởng kết nối mặc định của máy.
          </p>
        </div>

        {/* Card 2: Built-in HTTP Proxy pool */}
        <div className="flex flex-col gap-3 rounded-xl bg-bg-white-0 p-4 ring-1 ring-inset ring-stroke-soft-200">
          <div className="flex items-center justify-between">
            <h2 className="m-0 text-label-sm font-semibold text-text-strong-950">
              2. Phát thành Proxy HTTP cho Profile
            </h2>
            {proxyStatus?.running ? (
              <span className="rounded-full bg-success-alpha-10 px-2.5 py-0.5 text-[11px] font-medium text-success-base">
                Đang chạy · {proxyStatus.port_count} cổng / {proxyStatus.ip_count} IP
              </span>
            ) : (
              <span className="rounded-full bg-bg-weak-50 px-2.5 py-0.5 text-[11px] text-text-soft-400">
                Đang tắt
              </span>
            )}
          </div>

          <div className="flex gap-2">
            <button
              type="button"
              onClick={() => setMode("dedicated")}
              className={`flex-1 cursor-pointer rounded-lg border px-3 py-2 text-left text-paragraph-xs transition-colors ${
                mode === "dedicated"
                  ? "border-primary-base bg-primary-alpha-10 text-primary-base"
                  : "border-stroke-soft-200 bg-bg-weak-50 text-text-sub-600 hover:text-text-strong-950"
              }`}
            >
              <div className="font-semibold">Mỗi IPv6 một cổng</div>
              <div className="text-[11px] opacity-80">1 port cố định / 1 IPv6 (tối đa 500 cổng)</div>
            </button>
            <button
              type="button"
              onClick={() => setMode("rotating")}
              className={`flex-1 cursor-pointer rounded-lg border px-3 py-2 text-left text-paragraph-xs transition-colors ${
                mode === "rotating"
                  ? "border-primary-base bg-primary-alpha-10 text-primary-base"
                  : "border-stroke-soft-200 bg-bg-weak-50 text-text-sub-600 hover:text-text-strong-950"
              }`}
            >
              <div className="font-semibold">1 cổng xoay vòng</div>
              <div className="text-[11px] opacity-80">Mỗi request đổi sang IPv6 tiếp theo</div>
            </button>
          </div>

          <div className="grid grid-cols-2 gap-2.5 sm:grid-cols-4">
            <label className="flex flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">IP lắng nghe</span>
              <select
                value={bindHost}
                onChange={(e) => setBindHost(e.target.value)}
                className="mono h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              >
                <option value="127.0.0.1">127.0.0.1</option>
                <option value="0.0.0.0">0.0.0.0 (LAN)</option>
              </select>
            </label>
            <label className="flex flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">Port bắt đầu</span>
              <input
                type="number"
                min={1024}
                max={64000}
                value={startPort}
                onChange={(e) => setStartPort(Number(e.target.value) || 30000)}
                className="mono h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </label>
            <label className="flex flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">User (tuỳ chọn)</span>
              <input
                value={username}
                onChange={(e) => setUsername(e.target.value)}
                placeholder="để trống"
                className="h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </label>
            <label className="flex flex-col gap-1">
              <span className="text-label-xs text-text-sub-600">Pass (tuỳ chọn)</span>
              <input
                value={password}
                onChange={(e) => setPassword(e.target.value)}
                placeholder="để trống"
                className="h-9 rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </label>
          </div>

          <div className="flex flex-wrap items-center gap-2 pt-1">
            {proxyStatus?.running ? (
              <Button
                variant="error"
                mode="filled"
                size="small"
                isLoading={busyProxy}
                leftIcon={<StopIcon className="size-3.5" />}
                onClick={() => void handleStopProxy()}
              >
                Tắt Proxy Server
              </Button>
            ) : (
              <Button
                variant="primary"
                mode="filled"
                size="small"
                isLoading={busyProxy}
                leftIcon={<PlayIcon className="size-3.5" />}
                onClick={() => void handleStartProxy()}
              >
                Bật Proxy Server
              </Button>
            )}
            <Button
              variant="neutral"
              mode="stroke"
              size="small"
              isLoading={busyImport}
              disabled={!proxyStatus?.running || (proxyStatus.items?.length ?? 0) === 0}
              onClick={() => void handleImportToProxies()}
            >
              Nhập vào mục Proxy ({proxyStatus?.items?.length ?? 0})
            </Button>
          </div>
          <p className="m-0 text-[11px] text-text-soft-400">
            Mỗi cổng HTTP sẽ tự động ép outbound đi ra đúng địa chỉ IPv6 đã gắn — chỉ cần bấm{" "}
            <strong>Nhập vào mục Proxy</strong> là gán thẳng vào Profile Hir-Login được ngay.
          </p>
        </div>
      </div>

      {/* Output list table */}
      <div className="flex flex-col overflow-hidden rounded-xl bg-bg-white-0 ring-1 ring-inset ring-stroke-soft-200">
        <div className="flex flex-wrap items-center justify-between gap-2 border-b border-stroke-soft-200 px-3.5 py-2.5">
          <div className="flex items-center gap-1.5">
            {(
              [
                ["proxies", `Proxy đang chạy (${proxyStatus?.items?.length ?? 0})`],
                ["generated", `IPv6 vừa tạo (${generatedIps.length})`],
                ["managed", `IPv6 đã gắn (${env?.managed_ips?.length ?? 0})`],
              ] as [ListTab, string][]
            ).map(([id, label]) => (
              <button
                key={id}
                type="button"
                onClick={() => setTab(id)}
                className={`cursor-pointer rounded-lg px-2.5 py-1 text-label-xs transition-colors ${
                  tab === id
                    ? "bg-primary-alpha-10 font-semibold text-primary-base"
                    : "text-text-sub-600 hover:bg-bg-weak-50 hover:text-text-strong-950"
                }`}
              >
                {label}
              </button>
            ))}
          </div>
          <div className="flex items-center gap-2">
            <input
              value={filterText}
              onChange={(e) => setFilterText(e.target.value)}
              placeholder="Tìm IP / Port…"
              className="h-8 w-44 rounded-lg border border-stroke-soft-200 bg-bg-weak-50 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
            />
            <Button
              variant="neutral"
              mode="stroke"
              size="xsmall"
              leftIcon={<CopyIcon className="size-3.5" />}
              onClick={copyAllCurrent}
            >
              Copy tất cả
            </Button>
          </div>
        </div>

        <div className="max-h-[340px] overflow-y-auto">
          {tab === "proxies" && (
            filteredProxies.length === 0 ? (
              <div className="py-10 text-center text-paragraph-xs text-text-soft-400">
                Chưa có cổng proxy nào đang chạy. Tạo IPv6, gắn lên card mạng rồi bấm “Bật Proxy Server”.
              </div>
            ) : (
              <table className="w-full border-collapse text-left text-paragraph-xs">
                <thead className="sticky top-0 bg-bg-weak-50 text-text-soft-400">
                  <tr>
                    <th className="w-12 px-3.5 py-2">#</th>
                    <th className="px-3.5 py-2">Proxy HTTP</th>
                    <th className="px-3.5 py-2">IPv6 Outbound</th>
                    <th className="w-20 px-3.5 py-2 text-right">Copy</th>
                  </tr>
                </thead>
                <tbody className="divide-y divide-stroke-soft-200">
                  {filteredProxies.slice(0, 500).map((it, idx) => (
                    <tr key={`${it.port}-${idx}`} className="hover:bg-bg-weak-50/60">
                      <td className="mono px-3.5 py-1.5 text-text-soft-400">{idx + 1}</td>
                      <td className="mono px-3.5 py-1.5 text-text-strong-950">{it.formatted}</td>
                      <td className="mono px-3.5 py-1.5 text-text-sub-600">{it.ipv6}</td>
                      <td className="px-3.5 py-1.5 text-right">
                        <button
                          type="button"
                          onClick={() => {
                            clip.write(it.formatted);
                            toast.ok(`Đã copy ${it.formatted}`);
                          }}
                          className="cursor-pointer rounded p-1 text-text-soft-400 hover:bg-bg-weak-50 hover:text-text-strong-950"
                          title="Copy proxy"
                        >
                          <CopyIcon className="size-3.5" />
                        </button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            )
          )}

          {tab === "generated" && (
            filteredGenerated.length === 0 ? (
              <div className="py-10 text-center text-paragraph-xs text-text-soft-400">
                Chưa tạo danh sách IPv6 nào. Chọn card mạng hoặc nhập prefix rồi bấm “Tạo danh sách IPv6”.
              </div>
            ) : (
              <div className="divide-y divide-stroke-soft-200">
                {filteredGenerated.slice(0, 500).map((ip, idx) => (
                  <div
                    key={ip}
                    className="flex items-center justify-between px-3.5 py-1.5 text-paragraph-xs hover:bg-bg-weak-50/60"
                  >
                    <div className="flex items-center gap-3">
                      <span className="mono w-10 text-text-soft-400">{idx + 1}</span>
                      <span className="mono text-text-strong-950">{ip}</span>
                    </div>
                    <button
                      type="button"
                      onClick={() => {
                        clip.write(ip);
                        toast.ok(`Đã copy ${ip}`);
                      }}
                      className="cursor-pointer rounded p-1 text-text-soft-400 hover:bg-bg-weak-50 hover:text-text-strong-950"
                    >
                      <CopyIcon className="size-3.5" />
                    </button>
                  </div>
                ))}
                {filteredGenerated.length > 500 && (
                  <div className="px-3.5 py-2 text-center text-[11px] text-text-soft-400">
                    Đang hiển thị 500 / {filteredGenerated.length.toLocaleString()} dòng đầu — bấm “Copy tất cả” để lấy trọn bộ.
                  </div>
                )}
              </div>
            )
          )}

          {tab === "managed" && (
            filteredManaged.length === 0 ? (
              <div className="py-10 text-center text-paragraph-xs text-text-soft-400">
                Chưa có IPv6 nào được Hir-Login gắn lên card mạng.
              </div>
            ) : (
              <div className="divide-y divide-stroke-soft-200">
                {filteredManaged.slice(0, 500).map((ip, idx) => (
                  <div
                    key={ip}
                    className="flex items-center justify-between px-3.5 py-1.5 text-paragraph-xs hover:bg-bg-weak-50/60"
                  >
                    <div className="flex items-center gap-3">
                      <span className="mono w-10 text-text-soft-400">{idx + 1}</span>
                      <span className="mono text-text-strong-950">{ip}</span>
                    </div>
                    <button
                      type="button"
                      onClick={() => {
                        clip.write(ip);
                        toast.ok(`Đã copy ${ip}`);
                      }}
                      className="cursor-pointer rounded p-1 text-text-soft-400 hover:bg-bg-weak-50 hover:text-text-strong-950"
                    >
                      <CopyIcon className="size-3.5" />
                    </button>
                  </div>
                ))}
                {filteredManaged.length > 500 && (
                  <div className="px-3.5 py-2 text-center text-[11px] text-text-soft-400">
                    Đang hiển thị 500 / {filteredManaged.length.toLocaleString()} IP đang gắn trên máy.
                  </div>
                )}
              </div>
            )
          )}
        </div>
      </div>
    </div>
  );
}
