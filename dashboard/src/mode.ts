// STOCKS / CRYPTO / MARKET MAKING toggle. Each page (terminal, aux) remembers its own mode; ?mode= in the URL overrides it,
// so the desktop app can open each window in a chosen mode.
import { store } from "./live";

export type Mode = "stocks" | "crypto" | "mm";
const MODES: Mode[] = ["stocks", "crypto", "mm"];
const key = (page: string) => `tradinglab-mode-${page}`;

export function pageMode(page: string): Mode {
  const q = new URLSearchParams(location.search).get("mode");
  if (MODES.includes(q as Mode)) {
    store.set(key(page), q!);
    return q as Mode;
  }
  const saved = store.get(key(page)) as Mode;
  return MODES.includes(saved) ? saved : "stocks";
}

export function switchMode(page: string, mode: Mode) {
  store.set(key(page), mode);
  const url = new URL(location.href);
  url.searchParams.set("mode", mode);
  location.href = url.toString();
}

/** Wire every [data-mode] button on the page to the toggle and mark the current one. */
export function wireToggle(page: string, current: Mode) {
  document.querySelectorAll<HTMLElement>("[data-mode]").forEach(b => {
    b.classList.toggle("on", b.dataset.mode === current);
    b.onclick = () => { if (b.dataset.mode !== current) switchMode(page, b.dataset.mode as Mode); };
  });
}

// Terminal layout: "portfolio" (default — the equity race first), "market" (candles first), or any other view the
// page offers as a #viewTabs button (the stock terminal adds "leaderboard"). Keys 1–9 pick the tabs in order.
// URL ?view= overrides; the choice is remembered per window. A remembered view this page lacks falls back to portfolio.
export function setupViews() {
  const key = "tradinglab-view";
  const tabs = () => [...document.querySelectorAll<HTMLElement>("#viewTabs button")];
  const views = tabs().map(b => b.dataset.view!);
  const ok = (x: string | null) => !!x && views.includes(x);
  const url = new URLSearchParams(location.search).get("view");
  const saved = (() => { try { return localStorage.getItem(key); } catch { return null; } })();
  let view = ok(url) ? url! : ok(saved) ? saved! : "portfolio";
  const apply = () => {
    for (const v of views) document.body.classList.toggle("view-" + v, v === view);
    tabs().forEach(b => b.classList.toggle("on", b.dataset.view === view));
  };
  const pick = (v: string) => { view = v; try { localStorage.setItem(key, view); } catch { /* storage unavailable */ } apply(); };
  tabs().forEach(b => b.onclick = () => pick(b.dataset.view!));
  document.addEventListener("keydown", e => {
    if (e.target instanceof HTMLInputElement || e.target instanceof HTMLSelectElement || e.metaKey || e.ctrlKey || e.altKey) return;
    const i = +e.key - 1;
    if (Number.isInteger(i) && i >= 0 && i < views.length) pick(views[i]);
  });
  apply();
}
