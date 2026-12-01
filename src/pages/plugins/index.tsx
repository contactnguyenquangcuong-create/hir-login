import { useEffect, useMemo, useState } from "react";
import { invoke } from "@tauri-apps/api/core";
import { Button } from "@proxyshard/shardx-ui-kit";
import { Topbar } from "../../shared/ui/Topbar";
import {
  ArrowLeftIcon,
  MailOpenAppIcon,
  NetworkTopologyIcon,
} from "../../shared/icons";
import { useT } from "../../shared/i18n";
import { Ipv6Plugin, type Ipv6ProxyStatus } from "./Ipv6Plugin";
import { OutlookOAuthPlugin } from "./OutlookOAuthPlugin";

type ActivePlugin = null | "ipv6" | "outlook";

export function PluginsPage() {
  const t = useT();
  const [active, setActive] = useState<ActivePlugin>(null);
  const [search, setSearch] = useState("");
  const [ipv6Status, setIpv6Status] = useState<Ipv6ProxyStatus | null>(null);

  useEffect(() => {
    invoke<Ipv6ProxyStatus>("plugin_ipv6_proxy_status")
      .then(setIpv6Status)
      .catch(() => {});
  }, [active]);

  const plugins = useMemo(
    () => [
      {
        id: "ipv6" as const,
        name: t("plugins.ipv6Name"),
        author: "Hir-Login Team",
        version: "1.0.0",
        description: t("plugins.ipv6Desc"),
        icon: <NetworkTopologyIcon className="size-6 text-text-strong-950" />,
        badge: ipv6Status?.running
          ? t("plugins.runningBadge", { n: ipv6Status.port_count })
          : null,
      },
      {
        id: "outlook" as const,
        name: t("plugins.outlookName"),
        author: "Hir-Login Team",
        version: "1.0.0",
        description: t("plugins.outlookDesc"),
        icon: <MailOpenAppIcon className="size-6 text-text-strong-950" />,
        badge: null,
      },
    ],
    [t, ipv6Status],
  );

  const visible = useMemo(() => {
    const q = search.trim().toLowerCase();
    if (!q) return plugins;
    return plugins.filter(
      (p) =>
        p.name.toLowerCase().includes(q) ||
        p.description.toLowerCase().includes(q),
    );
  }, [plugins, search]);

  return (
    <section className="flex flex-col">
      {active === null && (
        <>
          <Topbar
            crumbs={[t("plugins.crumbLibrary"), t("plugins.crumbPlugins")]}
            search={search}
            onSearch={setSearch}
          />

          <div className="mb-4 rounded-xl border border-primary-alpha-24 bg-primary-alpha-10 px-4 py-2.5 text-paragraph-xs text-text-sub-600">
            {t("plugins.subtitle")}
          </div>

          <div className="overflow-hidden rounded-xl bg-bg-white-0 ring-1 ring-inset ring-stroke-soft-200">
            <table className="w-full border-collapse text-left">
              <thead>
                <tr className="border-b border-stroke-soft-200 bg-bg-weak-50 text-label-xs text-text-sub-600">
                  <th className="w-[300px] px-4 py-3 font-medium">
                    {t("plugins.colName")}
                  </th>
                  <th className="px-4 py-3 font-medium">
                    {t("plugins.colDesc")}
                  </th>
                  <th className="w-[116px] px-4 py-3 text-right font-medium">
                    {t("plugins.colAction")}
                  </th>
                </tr>
              </thead>
              <tbody className="divide-y divide-stroke-soft-200">
                {visible.map((p) => (
                  <tr
                    key={p.id}
                    className="transition-colors hover:bg-bg-weak-50/70"
                  >
                    <td className="px-4 py-3.5 align-middle">
                      <div className="flex items-center gap-3">
                        <div className="grid size-10 shrink-0 place-items-center rounded-lg bg-bg-weak-50 ring-1 ring-inset ring-stroke-soft-200">
                          {p.icon}
                        </div>
                        <div className="min-w-0">
                          <div className="flex items-center gap-2">
                            <span className="truncate text-label-sm font-semibold text-text-strong-950">
                              {p.name}
                            </span>
                            {p.badge && (
                              <span className="shrink-0 rounded-full bg-success-alpha-10 px-2 py-0.5 text-[11px] font-medium text-success-base">
                                {p.badge}
                              </span>
                            )}
                          </div>
                          <div className="mt-0.5 flex items-center gap-2 text-paragraph-xs text-text-soft-400">
                            <span>{p.author}</span>
                            <span>·</span>
                            <span className="mono">v{p.version}</span>
                          </div>
                        </div>
                      </div>
                    </td>
                    <td className="px-4 py-3.5 align-middle text-paragraph-xs text-text-sub-600">
                      {p.description}
                    </td>
                    <td className="px-4 py-3.5 text-right align-middle">
                      <button
                        type="button"
                        onClick={() => setActive(p.id)}
                        className="inline-flex cursor-pointer items-center justify-center rounded-lg border border-success-base/40 bg-bg-white-0 px-3.5 py-1.5 text-label-xs font-medium text-success-base transition-colors hover:border-success-base hover:bg-success-alpha-10"
                      >
                        {t("plugins.open")}
                      </button>
                    </td>
                  </tr>
                ))}
              </tbody>
            </table>
          </div>
        </>
      )}

      {/* Kept mounted once loaded so switching back to the plugin list never wipes
          fetched mailboxes, account queues, or generated IPv6 lists. */}
      <div className={active === "ipv6" ? "flex flex-col" : "hidden"}>
        <div className="mb-3 flex items-center justify-between gap-3">
          <Button
            variant="neutral"
            mode="stroke"
            size="xsmall"
            leftIcon={<ArrowLeftIcon className="size-3.5" />}
            onClick={() => setActive(null)}
          >
            {t("plugins.back")}
          </Button>
          <span className="text-label-sm font-semibold text-text-strong-950">
            {t("plugins.ipv6Name")}
          </span>
        </div>
        <Ipv6Plugin onStatusChange={setIpv6Status} />
      </div>

      <div className={active === "outlook" ? "flex flex-col" : "hidden"}>
        <div className="mb-3 flex items-center justify-between gap-3">
          <Button
            variant="neutral"
            mode="stroke"
            size="xsmall"
            leftIcon={<ArrowLeftIcon className="size-3.5" />}
            onClick={() => setActive(null)}
          >
            {t("plugins.back")}
          </Button>
          <span className="text-label-sm font-semibold text-text-strong-950">
            {t("plugins.outlookName")}
          </span>
        </div>
        <OutlookOAuthPlugin />
      </div>
    </section>
  );
}
