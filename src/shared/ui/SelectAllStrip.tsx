import { useT } from "../i18n";

type Props = {
  /** Rows on the page being shown. */
  pageCount: number;
  /** Rows in the whole (filtered) list, every page. */
  total: number;
  /** How many of those `total` rows are ticked. */
  selected: number;
  allPageSelected: boolean;
  onSelectPage: () => void;
  onSelectAll: () => void;
  onClearAll: () => void;
};

const btnNeutral =
  "cursor-pointer rounded-md bg-bg-white-0 px-2.5 py-1 text-label-xs text-text-sub-600 ring-1 ring-inset ring-stroke-soft-200 transition-colors hover:bg-bg-weak-50 hover:text-text-strong-950";
const btnPrimary =
  "cursor-pointer rounded-md bg-primary-alpha-10 px-2.5 py-1 text-label-xs font-medium text-primary-base ring-1 ring-inset ring-primary-alpha-24 transition-colors hover:bg-primary-base hover:text-white";

/** Contextual selection bar shown only once at least one row is ticked.
 *  Keeps the table header clean at rest instead of pinning a permanent banner
 *  under the column titles, while still allowing one-click select-all across pages. */
export function SelectAllStrip({
  pageCount, total, selected, allPageSelected, onSelectPage, onSelectAll, onClearAll,
}: Props) {
  const t = useT();
  if (selected <= 0) return null;
  const allSelected = total > 0 && selected >= total;
  return (
    <div className="flex flex-wrap items-center justify-between gap-2 border-b border-stroke-soft-200 bg-bg-weak-50/90 px-4 py-2 text-paragraph-xs">
      <div className="flex items-center gap-2">
        <span className="inline-flex items-center rounded-full bg-primary-alpha-10 px-2.5 py-0.5 text-label-xs font-medium tabular-nums text-primary-base ring-1 ring-inset ring-primary-alpha-24">
          {t("selectStrip.selected", { n: selected, total })}
        </span>
      </div>
      <div className="flex flex-wrap items-center gap-1.5">
        {!allPageSelected && pageCount > 0 && (
          <button type="button" className={btnNeutral} onClick={onSelectPage}>
            {t("selectStrip.selectPage", { n: pageCount })}
          </button>
        )}
        {!allSelected && (
          <button type="button" className={btnPrimary} onClick={onSelectAll}>
            {t("selectStrip.selectAll", { n: total })}
          </button>
        )}
        <button type="button" className={btnNeutral} onClick={onClearAll}>
          {t("selectStrip.clearAll")}
        </button>
      </div>
    </div>
  );
}
