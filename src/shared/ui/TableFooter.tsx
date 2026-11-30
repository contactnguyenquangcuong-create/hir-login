import { Pagination } from "@proxyshard/shardx-ui-kit";
import { useT } from "../i18n";

export const PAGE_SIZE_OPTIONS = [20, 50, 100] as const;

export function loadPageSize(storageKey: string, fallback = 20): number {
  try {
    const raw = Number(localStorage.getItem(storageKey));
    if (PAGE_SIZE_OPTIONS.includes(raw as (typeof PAGE_SIZE_OPTIONS)[number])) return raw;
  } catch { /* private mode */ }
  return fallback;
}

export function savePageSize(storageKey: string, size: number) {
  try { localStorage.setItem(storageKey, String(size)); } catch { /* ignore */ }
}

type Props = {
  page: number;
  pageSize: number;
  total: number;
  selected?: number;
  onPageChange: (page: number) => void;
  onPageSizeChange: (size: number) => void;
  onSelectAll?: () => void;
};

/** Unified footer embedded at the bottom of paged tables: shows the current
 *  slice (`1–20 / 29`), a compact page-size switcher (`20 / 50 / 100`), an
 *  unobtrusive select-all shortcut when multi-page, and right-aligned pagination. */
export function TableFooter({
  page,
  pageSize,
  total,
  selected = 0,
  onPageChange,
  onPageSizeChange,
  onSelectAll,
}: Props) {
  const t = useT();
  const pageCount = Math.max(1, Math.ceil(total / pageSize));
  if (total === 0 || (total <= PAGE_SIZE_OPTIONS[0] && pageSize === PAGE_SIZE_OPTIONS[0])) {
    return null;
  }
  const start = (page - 1) * pageSize + 1;
  const end = Math.min(page * pageSize, total);

  return (
    <div className="flex flex-wrap items-center justify-between gap-3 border-t border-stroke-soft-200 bg-bg-weak-50/60 px-4 py-2.5 text-paragraph-xs text-text-sub-600">
      <div className="flex flex-wrap items-center gap-2.5">
        <span className="tabular-nums text-text-sub-600">
          {t("tableFooter.showing", { start, end, total })}
        </span>
        <span className="h-3.5 w-px bg-stroke-soft-200" aria-hidden />
        <div className="inline-flex items-center gap-1.5">
          <span className="text-text-soft-400">{t("tableFooter.perPage")}</span>
          <div className="inline-flex items-center rounded-lg bg-bg-white-0 p-0.5 ring-1 ring-inset ring-stroke-soft-200">
            {PAGE_SIZE_OPTIONS.map((opt) => {
              const active = opt === pageSize;
              return (
                <button
                  key={opt}
                  type="button"
                  onClick={() => onPageSizeChange(opt)}
                  className={`cursor-pointer rounded-md border-0 px-2 py-0.5 text-label-xs tabular-nums transition-colors ${
                    active
                      ? "bg-primary-alpha-10 font-medium text-primary-base"
                      : "bg-transparent text-text-sub-600 hover:text-text-strong-950"
                  }`}
                >
                  {opt}
                </button>
              );
            })}
          </div>
        </div>
        {pageCount > 1 && selected === 0 && onSelectAll && (
          <>
            <span className="h-3.5 w-px bg-stroke-soft-200" aria-hidden />
            <button
              type="button"
              onClick={onSelectAll}
              className="cursor-pointer rounded-md border-0 bg-transparent px-2 py-1 text-label-xs text-text-sub-600 transition-colors hover:bg-bg-white-0 hover:text-primary-base hover:ring-1 hover:ring-inset hover:ring-stroke-soft-200"
            >
              {t("selectStrip.selectAll", { n: total })}
            </button>
          </>
        )}
      </div>
      {pageCount > 1 && (
        <Pagination
          page={page}
          totalPages={pageCount}
          asLinks={false}
          showInfo={false}
          onPageChange={onPageChange}
        />
      )}
    </div>
  );
}
