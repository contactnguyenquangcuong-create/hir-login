import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "@proxyshard/shardx-ui-kit";
import {
  CheckIcon,
  CloseIcon,
  CopyIcon,
  GlobeIcon,
  InboxAppIcon,
  InfoIcon,
  MailIcon,
  RefreshIcon,
  SearchIcon,
  UserAppIcon,
} from "../../shared/icons";
import { clip } from "../../shared/lib/clipboard";
import { toast } from "../../shared/model/toast";

type OutlookMessage = {
  id: string;
  folder: string;
  subject: string;
  from_name: string;
  from_email: string;
  date: string;
  is_read: boolean;
  snippet: string;
  body_text: string;
  body_html: string;
  otp_codes: string[];
};

type OutlookFetchResult = {
  email: string;
  protocol: string;
  total_in_folder: number;
  messages: OutlookMessage[];
  refreshed_token: string | null;
};

type ParsedAccount = {
  raw: string;
  email: string;
  password: string;
  refresh_token: string;
  client_id: string;
  client_secret: string;
};

const UUID_RE =
  /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/**
 * Parses common Outlook/Hotmail account formats:
 * - `email|password|refreshToken|clientId`
 * - `email|password|refreshToken|clientId|clientSecret`
 * - `email|refreshToken|clientId`
 * - `email|password`
 */
function parseAccountLine(line: string): ParsedAccount | null {
  const clean = line.trim();
  if (!clean || clean.startsWith("#")) return null;

  const parts = clean.includes("|")
    ? clean.split("|").map((s) => s.trim())
    : clean.includes("\t")
      ? clean.split("\t").map((s) => s.trim())
      : clean.split(":").map((s) => s.trim());

  if (parts.length < 2 || !parts[0].includes("@")) return null;

  const email = parts[0];

  // 2 fields: email|password
  if (parts.length === 2) {
    return {
      raw: clean,
      email,
      password: parts[1],
      refresh_token: "",
      client_id: "",
      client_secret: "",
    };
  }

  // 3 fields: email|refreshToken|clientId (or email|clientId|refreshToken)
  if (parts.length === 3) {
    const [a, b] = [parts[1], parts[2]];
    if (UUID_RE.test(a) && !UUID_RE.test(b)) {
      return {
        raw: clean,
        email,
        password: "",
        refresh_token: b,
        client_id: a,
        client_secret: "",
      };
    }
    return {
      raw: clean,
      email,
      password: "",
      refresh_token: a,
      client_id: b,
      client_secret: "",
    };
  }

  // 4+ fields: email|password|refreshToken|clientId[|clientSecret]
  // Also tolerate email|password|clientId|refreshToken if field 2 is UUID.
  const p2 = parts[2];
  const p3 = parts[3];
  const isSwapped = UUID_RE.test(p2) && !UUID_RE.test(p3);
  return {
    raw: clean,
    email,
    password: parts[1],
    refresh_token: isSwapped ? p3 : p2,
    client_id: isSwapped ? p2 : p3,
    client_secret: parts[4] ?? "",
  };
}

function formatShortDate(raw: string): string {
  if (!raw) return "";
  const d = new Date(raw);
  if (Number.isNaN(d.getTime())) return raw.slice(0, 22);
  const now = new Date();
  const sameDay =
    d.getFullYear() === now.getFullYear() &&
    d.getMonth() === now.getMonth() &&
    d.getDate() === now.getDate();
  if (sameDay) {
    return d.toLocaleTimeString("vi-VN", { hour: "2-digit", minute: "2-digit" });
  }
  return d.toLocaleString("vi-VN", {
    day: "2-digit",
    month: "2-digit",
    hour: "2-digit",
    minute: "2-digit",
  });
}

function wrapHtmlForIframe(html: string): string {
  const baseStyle =
    "<style>body{margin:16px;font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;font-size:13.5px;line-height:1.5;color:#111827;background:#ffffff;word-break:break-word;}img{max-width:100%;height:auto;}a{color:#2563eb;}</style>";
  if (/<head[\s>]/i.test(html)) {
    return html.replace(/<head([^>]*)>/i, `<head$1><base target="_blank">${baseStyle}`);
  }
  return `<!doctype html><html><head><meta charset="utf-8"><base target="_blank">${baseStyle}</head><body>${html}</body></html>`;
}

export function OutlookOAuthPlugin() {
  const [accountInput, setAccountInput] = useState("");
  const [proxyInput, setProxyInput] = useState("");
  const [limit, setLimit] = useState(50);
  const [folder, setFolder] = useState<"inbox" | "junk" | "all">("inbox");

  // Multi-account queue when user pastes several lines at once
  const [queue, setQueue] = useState<ParsedAccount[]>([]);
  const [bulkOpen, setBulkOpen] = useState(false);
  const [bulkText, setBulkText] = useState("");

  // Filters
  const [subjectFilter, setSubjectFilter] = useState("");
  const [senderFilter, setSenderFilter] = useState("");

  // Mail state
  const [loading, setLoading] = useState(false);
  const [errorMsg, setErrorMsg] = useState<string | null>(null);
  const [result, setResult] = useState<OutlookFetchResult | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [viewMode, setViewMode] = useState<"html" | "text">("html");
  const [autoRefresh, setAutoRefresh] = useState(false);
  const [copiedOtp, setCopiedOtp] = useState<string | null>(null);

  const fetchingRef = useRef(false);

  const fetchForLine = useCallback(
    async (rawLine: string, opts?: { silent?: boolean; folderOverride?: "inbox" | "junk" | "all" }) => {
      const parsed = parseAccountLine(rawLine);
      if (!parsed) {
        if (!opts?.silent) {
          toast.err(
            "Sai định dạng tài khoản — dùng email|password, email|refreshToken|clientId hoặc email|password|refreshToken|clientId",
          );
        }
        return;
      }
      if (fetchingRef.current) return;
      fetchingRef.current = true;
      setLoading(true);
      setErrorMsg(null);
      try {
        const res = await invoke<OutlookFetchResult>("plugin_outlook_fetch", {
          req: {
            email: parsed.email,
            password: parsed.password,
            refresh_token: parsed.refresh_token,
            client_id: parsed.client_id,
            client_secret: parsed.client_secret,
            proxy: proxyInput.trim(),
            folder: opts?.folderOverride ?? folder,
            limit: Math.max(1, Math.min(50, Number(limit) || 50)),
            subject_filter: "",
            sender_filter: "",
          },
        });
        setResult(res);
        setSelectedId((prev) => {
          if (prev && res.messages.some((m) => m.id === prev)) return prev;
          return res.messages[0]?.id ?? null;
        });
        if (!opts?.silent) {
          toast.ok(`Đã tải ${res.messages.length} mail (${res.protocol.toUpperCase()})`);
        }
      } catch (e: any) {
        const msg = String(e);
        setErrorMsg(msg);
        if (!opts?.silent) {
          toast.err(`Không đọc được hộp thư: ${msg}`);
        }
      } finally {
        setLoading(false);
        fetchingRef.current = false;
      }
    },
    [folder, limit, proxyInput],
  );

  // Auto-refresh every 5s when enabled (for live OTP waiting)
  useEffect(() => {
    if (!autoRefresh || !accountInput.trim()) return;
    const id = window.setInterval(() => {
      void fetchForLine(accountInput, { silent: true });
    }, 5000);
    return () => window.clearInterval(id);
  }, [autoRefresh, accountInput, fetchForLine]);

  const handleAccountPaste = (e: React.ClipboardEvent<HTMLInputElement>) => {
    const pasted = e.clipboardData.getData("text");
    const lines = pasted
      .split(/\r?\n/)
      .map((l) => l.trim())
      .filter((l) => l && !l.startsWith("#"));
    if (lines.length > 1) {
      e.preventDefault();
      const parsed = lines
        .map(parseAccountLine)
        .filter((x): x is ParsedAccount => x !== null);
      if (parsed.length > 0) {
        setQueue(parsed);
        setAccountInput(parsed[0].raw);
        toast.ok(`Đã nạp ${parsed.length} tài khoản vào hàng đợi`);
        void fetchForLine(parsed[0].raw);
      }
    }
  };

  const handleLoadBulkText = () => {
    const parsed = bulkText
      .split(/\r?\n/)
      .map(parseAccountLine)
      .filter((x): x is ParsedAccount => x !== null);
    if (parsed.length === 0) {
      toast.err("Không tìm thấy dòng tài khoản hợp lệ nào");
      return;
    }
    setQueue(parsed);
    setAccountInput(parsed[0].raw);
    setBulkOpen(false);
    toast.ok(`Đã nạp ${parsed.length} tài khoản`);
    void fetchForLine(parsed[0].raw);
  };

  const filteredMessages = useMemo(() => {
    const list = result?.messages ?? [];
    const subQ = subjectFilter.trim().toLowerCase();
    const sndQ = senderFilter.trim().toLowerCase();
    if (!subQ && !sndQ) return list;
    return list.filter((m) => {
      if (subQ && !m.subject.toLowerCase().includes(subQ)) return false;
      if (sndQ) {
        const hitName = m.from_name.toLowerCase().includes(sndQ);
        const hitEmail = m.from_email.toLowerCase().includes(sndQ);
        if (!hitName && !hitEmail) return false;
      }
      return true;
    });
  }, [result, subjectFilter, senderFilter]);

  const selectedMessage = useMemo(
    () =>
      filteredMessages.find((m) => m.id === selectedId) ??
      result?.messages.find((m) => m.id === selectedId) ??
      null,
    [filteredMessages, result, selectedId],
  );

  const copyOtp = (code: string) => {
    clip.write(code);
    setCopiedOtp(code);
    toast.ok(`Đã copy mã OTP: ${code}`);
    window.setTimeout(() => {
      setCopiedOtp((cur) => (cur === code ? null : cur));
    }, 1800);
  };

  return (
    <div className="flex flex-col gap-3 pb-4">
      {/* Top input card (matching reference layout) */}
      <div className="flex flex-col gap-2 rounded-xl bg-bg-white-0 p-4 ring-1 ring-inset ring-stroke-soft-200">
        <div className="grid grid-cols-1 gap-2.5 lg:grid-cols-[1fr_240px_88px_auto] lg:items-end">
          {/* Account string */}
          <label className="flex flex-col gap-1">
            <span className="text-label-xs font-medium text-text-strong-950">
              Tài khoản mail
            </span>
            <div className="relative flex items-center">
              <MailIcon className="pointer-events-none absolute left-3 size-4 text-text-soft-400" />
              <input
                value={accountInput}
                onChange={(e) => setAccountInput(e.target.value)}
                onPaste={handleAccountPaste}
                onKeyDown={(e) => {
                  if (e.key === "Enter") void fetchForLine(accountInput);
                }}
                placeholder="email|refreshToken|clientId"
                className="mono h-9 w-full rounded-lg border border-stroke-soft-200 bg-bg-white-0 pl-9 pr-3 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </div>
          </label>

          {/* Optional proxy */}
          <label className="flex flex-col gap-1">
            <span className="text-label-xs font-medium text-text-strong-950">
              Proxy (tuỳ chọn)
            </span>
            <div className="relative flex items-center">
              <GlobeIcon className="pointer-events-none absolute left-3 size-4 text-text-soft-400" />
              <input
                value={proxyInput}
                onChange={(e) => setProxyInput(e.target.value)}
                placeholder="IP:Port:User:Pass"
                className="mono h-9 w-full rounded-lg border border-stroke-soft-200 bg-bg-white-0 pl-9 pr-3 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
              />
            </div>
          </label>

          {/* Message count */}
          <label className="flex flex-col gap-1">
            <span className="text-label-xs font-medium text-text-strong-950">
              Số mail
            </span>
            <input
              type="number"
              min={1}
              max={50}
              value={limit}
              onChange={(e) => setLimit(Math.max(1, Math.min(50, Number(e.target.value) || 1)))}
              className="mono h-9 w-full rounded-lg border border-stroke-soft-200 bg-bg-white-0 px-2.5 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base"
            />
          </label>

          {/* Fetch CTA */}
          <Button
            variant="primary"
            mode="filled"
            size="small"
            className="h-9"
            isLoading={loading}
            leftIcon={<InboxAppIcon className="size-4" />}
            onClick={() => void fetchForLine(accountInput)}
          >
            Đọc mail
          </Button>
        </div>

        {/* Hint + folder / auto-refresh / bulk queue bar */}
        <div className="flex flex-wrap items-center justify-between gap-2 pt-0.5">
          <div className="flex items-center gap-1.5 text-[11px] text-text-soft-400">
            <InfoIcon className="size-3.5 shrink-0" />
            <span>
              Định dạng: <code className="mono">email|password</code>,{" "}
              <code className="mono">email|refreshToken|clientId</code> hoặc{" "}
              <code className="mono">email|password|refreshToken|clientId</code> (dán nhiều dòng để nạp hàng loạt)
            </span>
          </div>

          <div className="flex flex-wrap items-center gap-2">
            {/* Folder switcher */}
            <div className="flex items-center rounded-lg bg-bg-weak-50 p-0.5 ring-1 ring-inset ring-stroke-soft-200">
              {(
                [
                  ["inbox", "Hộp thư đến"],
                  ["junk", "Thư rác"],
                  ["all", "Tất cả"],
                ] as const
              ).map(([id, label]) => (
                <button
                  key={id}
                  type="button"
                  onClick={() => {
                    setFolder(id);
                    if (accountInput.trim() && result) {
                      void fetchForLine(accountInput, { folderOverride: id });
                    }
                  }}
                  className={`cursor-pointer rounded-md px-2 py-0.5 text-[11px] font-medium transition-colors ${
                    folder === id
                      ? "bg-bg-white-0 text-primary-base shadow-xs"
                      : "text-text-sub-600 hover:text-text-strong-950"
                  }`}
                >
                  {label}
                </button>
              ))}
            </div>

            {/* Auto-refresh 5s toggle */}
            <button
              type="button"
              onClick={() => setAutoRefresh((v) => !v)}
              className={`inline-flex cursor-pointer items-center gap-1 rounded-lg px-2 py-1 text-[11px] font-medium ring-1 ring-inset transition-colors ${
                autoRefresh
                  ? "bg-success-alpha-10 text-success-base ring-success-base/30"
                  : "bg-bg-weak-50 text-text-sub-600 ring-stroke-soft-200 hover:text-text-strong-950"
              }`}
              title="Tự động kiểm tra mail mới mỗi 5 giây để bắt OTP"
            >
              <RefreshIcon className={`size-3 ${autoRefresh ? "animate-spin" : ""}`} />
              <span>Tự làm mới 5s</span>
            </button>

            {/* Bulk drawer toggle */}
            <button
              type="button"
              onClick={() => setBulkOpen((v) => !v)}
              className="cursor-pointer rounded-lg bg-bg-weak-50 px-2 py-1 text-[11px] font-medium text-text-sub-600 ring-1 ring-inset ring-stroke-soft-200 hover:text-text-strong-950"
            >
              Nạp nhiều mail{queue.length > 0 ? ` (${queue.length})` : ""}
            </button>
          </div>
        </div>

        {/* Collapsible bulk paste drawer */}
        {bulkOpen && (
          <div className="mt-1 flex flex-col gap-2 rounded-lg border border-stroke-soft-200 bg-bg-weak-50 p-2.5">
            <textarea
              rows={4}
              value={bulkText}
              onChange={(e) => setBulkText(e.target.value)}
              placeholder={"Dán mỗi dòng 1 tài khoản:\nmail1@hotmail.com|pass|refreshToken|clientId\nmail2@outlook.com|pass|refreshToken|clientId"}
              className="mono w-full resize-y rounded-lg border border-stroke-soft-200 bg-bg-white-0 p-2 text-[11px] text-text-strong-950 outline-none focus:border-primary-base"
            />
            <div className="flex items-center justify-end gap-2">
              <Button variant="neutral" mode="ghost" size="2xsmall" onClick={() => setBulkOpen(false)}>
                Đóng
              </Button>
              <Button variant="primary" mode="filled" size="2xsmall" onClick={handleLoadBulkText}>
                Nạp danh sách & đọc mail đầu tiên
              </Button>
            </div>
          </div>
        )}

        {/* Multi-account quick switch strip */}
        {queue.length > 0 && (
          <div className="flex flex-wrap items-center gap-1.5 border-t border-stroke-soft-200 pt-2">
            <span className="text-[11px] font-medium text-text-soft-400">
              Hàng đợi ({queue.length}):
            </span>
            {queue.map((acc) => {
              const isCur = accountInput.trim() === acc.raw;
              return (
                <button
                  key={acc.raw}
                  type="button"
                  onClick={() => {
                    setAccountInput(acc.raw);
                    void fetchForLine(acc.raw);
                  }}
                  className={`mono cursor-pointer rounded-md px-2 py-0.5 text-[11px] transition-colors ${
                    isCur
                      ? "bg-primary-alpha-10 font-semibold text-primary-base ring-1 ring-inset ring-primary-alpha-24"
                      : "bg-bg-weak-50 text-text-sub-600 hover:text-text-strong-950"
                  }`}
                >
                  {acc.email}
                </button>
              );
            })}
            <button
              type="button"
              onClick={() => setQueue([])}
              className="ml-auto inline-flex cursor-pointer items-center gap-0.5 text-[11px] text-text-soft-400 hover:text-error-base"
            >
              <CloseIcon className="size-3" />
              Xoá hàng đợi
            </button>
          </div>
        )}

        {errorMsg && (
          <div className="rounded-lg border border-error-base/30 bg-error-alpha-10 px-3 py-2 text-paragraph-xs text-error-base">
            {errorMsg}
          </div>
        )}
      </div>

      {/* Main 2-column inbox + reader split (matching reference screenshot) */}
      <div
        className="grid min-h-[480px] grid-cols-1 gap-3 lg:grid-cols-[360px_1fr]"
        style={{ height: "calc(100vh - 280px)" }}
      >
        {/* Left column: Inbox list */}
        <div className="flex min-h-0 flex-col overflow-hidden rounded-xl bg-bg-white-0 ring-1 ring-inset ring-stroke-soft-200">
          <div className="flex flex-col gap-2 border-b border-stroke-soft-200 p-3">
            <div className="flex items-center justify-between gap-2">
              <div className="flex items-center gap-1.5 text-label-sm font-semibold text-text-strong-950">
                <InboxAppIcon className="size-4 text-primary-base" />
                <span>Hộp thư</span>
                {result && (
                  <span className="rounded bg-bg-weak-50 px-1.5 py-0.5 text-[10px] font-medium uppercase text-text-soft-400">
                    {result.protocol}
                  </span>
                )}
              </div>
              <span className="mono text-label-xs font-semibold text-primary-base">
                {filteredMessages.length}
                {result && result.total_in_folder > result.messages.length
                  ? ` / ${result.total_in_folder}`
                  : ""}
              </span>
            </div>

            {/* Side-by-side Subject + Sender filters */}
            <div className="grid grid-cols-2 gap-1.5">
              <div className="relative flex items-center">
                <SearchIcon className="pointer-events-none absolute left-2.5 size-3.5 text-text-soft-400" />
                <input
                  value={subjectFilter}
                  onChange={(e) => setSubjectFilter(e.target.value)}
                  placeholder="Tiêu đề chứa..."
                  className="h-8 w-full rounded-lg border border-stroke-soft-200 bg-bg-weak-50/70 pl-7 pr-2 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base focus:bg-bg-white-0"
                />
              </div>
              <div className="relative flex items-center">
                <UserAppIcon className="pointer-events-none absolute left-2.5 size-3.5 text-text-soft-400" />
                <input
                  value={senderFilter}
                  onChange={(e) => setSenderFilter(e.target.value)}
                  placeholder="Người gửi chứa..."
                  className="h-8 w-full rounded-lg border border-stroke-soft-200 bg-bg-weak-50/70 pl-7 pr-2 text-paragraph-xs text-text-strong-950 outline-none focus:border-primary-base focus:bg-bg-white-0"
                />
              </div>
            </div>
          </div>

          <div className="flex-1 overflow-y-auto">
            {filteredMessages.length === 0 ? (
              <div className="flex h-full flex-col items-center justify-center gap-2 px-6 py-12 text-center text-text-soft-400">
                <MailIcon className="size-9 opacity-40" />
                <p className="m-0 text-paragraph-xs">
                  {result
                    ? "Không có mail nào khớp bộ lọc."
                    : "Chưa có mail. Nhập tài khoản và nhấn Đọc mail"}
                </p>
              </div>
            ) : (
              <div className="divide-y divide-stroke-soft-200">
                {filteredMessages.map((m) => {
                  const active = m.id === selectedMessage?.id;
                  return (
                    <div
                      key={m.id}
                      onClick={() => setSelectedId(m.id)}
                      className={`cursor-pointer px-3 py-2.5 transition-colors ${
                        active
                          ? "bg-primary-alpha-10"
                          : "hover:bg-bg-weak-50"
                      }`}
                    >
                      <div className="flex items-start justify-between gap-2">
                        <div className="flex min-w-0 items-center gap-1.5">
                          {!m.is_read && (
                            <span className="size-1.5 shrink-0 rounded-full bg-primary-base" />
                          )}
                          <span
                            className={`truncate text-label-xs ${
                              m.is_read
                                ? "font-medium text-text-strong-950"
                                : "font-semibold text-text-strong-950"
                            }`}
                            title={m.subject}
                          >
                            {m.subject || "(Không có tiêu đề)"}
                          </span>
                        </div>
                        <span className="shrink-0 text-[10px] text-text-soft-400">
                          {formatShortDate(m.date)}
                        </span>
                      </div>

                      <div className="mt-0.5 flex items-center justify-between gap-2 text-[11px] text-text-sub-600">
                        <span className="truncate">
                          {m.from_name || m.from_email || "Không rõ người gửi"}
                        </span>
                        {m.folder === "junk" && (
                          <span className="shrink-0 rounded bg-warning-alpha-10 px-1.5 py-0.2 text-[10px] font-medium text-warning-base">
                            Junk
                          </span>
                        )}
                      </div>

                      {m.otp_codes.length > 0 && (
                        <div className="mt-1.5 flex flex-wrap items-center gap-1">
                          {m.otp_codes.map((code) => (
                            <button
                              key={code}
                              type="button"
                              onClick={(ev) => {
                                ev.stopPropagation();
                                copyOtp(code);
                              }}
                              className="mono inline-flex cursor-pointer items-center gap-1 rounded-md bg-success-alpha-10 px-2 py-0.5 text-[11px] font-semibold text-success-base ring-1 ring-inset ring-success-base/30 hover:opacity-85"
                              title="Bấm để copy mã OTP"
                            >
                              <span>OTP: {code}</span>
                              {copiedOtp === code ? (
                                <CheckIcon className="size-3" />
                              ) : (
                                <CopyIcon className="size-3" />
                              )}
                            </button>
                          ))}
                        </div>
                      )}

                      {m.snippet && (
                        <p className="m-0 mt-1 line-clamp-2 text-[11px] text-text-soft-400">
                          {m.snippet}
                        </p>
                      )}
                    </div>
                  );
                })}
              </div>
            )}
          </div>
        </div>

        {/* Right column: Mail body viewer */}
        <div className="flex min-h-0 flex-col overflow-hidden rounded-xl bg-bg-white-0 ring-1 ring-inset ring-stroke-soft-200">
          {!selectedMessage ? (
            <div className="flex h-full flex-col items-center justify-center gap-2 px-6 py-12 text-center text-text-soft-400">
              <MailIcon className="size-10 opacity-40" />
              <p className="m-0 text-paragraph-xs">Chọn một mail để xem nội dung</p>
            </div>
          ) : (
            <>
              <div className="flex flex-col gap-2 border-b border-stroke-soft-200 px-4 py-3">
                <div className="flex items-start justify-between gap-3">
                  <h3 className="m-0 text-label-md font-semibold text-text-strong-950">
                    {selectedMessage.subject || "(Không có tiêu đề)"}
                  </h3>
                  {selectedMessage.body_html && (
                    <div className="flex shrink-0 items-center rounded-lg bg-bg-weak-50 p-0.5 ring-1 ring-inset ring-stroke-soft-200">
                      <button
                        type="button"
                        onClick={() => setViewMode("html")}
                        className={`cursor-pointer rounded-md px-2 py-0.5 text-[11px] font-medium ${
                          viewMode === "html"
                            ? "bg-bg-white-0 text-primary-base shadow-xs"
                            : "text-text-sub-600"
                        }`}
                      >
                        HTML
                      </button>
                      <button
                        type="button"
                        onClick={() => setViewMode("text")}
                        className={`cursor-pointer rounded-md px-2 py-0.5 text-[11px] font-medium ${
                          viewMode === "text"
                            ? "bg-bg-white-0 text-primary-base shadow-xs"
                            : "text-text-sub-600"
                        }`}
                      >
                        Văn bản
                      </button>
                    </div>
                  )}
                </div>

                <div className="flex flex-wrap items-center justify-between gap-2 text-paragraph-xs text-text-sub-600">
                  <div>
                    <span className="font-medium text-text-strong-950">
                      {selectedMessage.from_name || selectedMessage.from_email}
                    </span>
                    {selectedMessage.from_name && selectedMessage.from_email && (
                      <span className="mono ml-1.5 text-[11px] text-text-soft-400">
                        &lt;{selectedMessage.from_email}&gt;
                      </span>
                    )}
                  </div>
                  <span className="text-[11px] text-text-soft-400">
                    {selectedMessage.date}
                  </span>
                </div>

                {selectedMessage.otp_codes.length > 0 && (
                  <div className="flex flex-wrap items-center gap-2 rounded-lg bg-success-alpha-10 px-3 py-2 ring-1 ring-inset ring-success-base/25">
                    <span className="text-label-xs font-medium text-success-base">
                      Mã OTP phát hiện:
                    </span>
                    {selectedMessage.otp_codes.map((code) => (
                      <button
                        key={code}
                        type="button"
                        onClick={() => copyOtp(code)}
                        className="mono inline-flex cursor-pointer items-center gap-1.5 rounded-md bg-bg-white-0 px-2.5 py-1 text-label-sm font-bold text-success-base ring-1 ring-inset ring-success-base/40 hover:bg-success-alpha-10"
                      >
                        <span>{code}</span>
                        {copiedOtp === code ? (
                          <CheckIcon className="size-3.5" />
                        ) : (
                          <CopyIcon className="size-3.5" />
                        )}
                      </button>
                    ))}
                  </div>
                )}
              </div>

              <div className="min-h-0 flex-1 overflow-auto bg-white">
                {selectedMessage.body_html && viewMode === "html" ? (
                  <iframe
                    title="Nội dung mail"
                    sandbox=""
                    srcDoc={wrapHtmlForIframe(selectedMessage.body_html)}
                    className="h-full w-full border-0 bg-white"
                  />
                ) : (
                  <pre className="m-0 whitespace-pre-wrap break-words bg-bg-white-0 p-4 font-sans text-paragraph-sm text-text-strong-950">
                    {selectedMessage.body_text || "(Mail không có nội dung văn bản)"}
                  </pre>
                )}
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
