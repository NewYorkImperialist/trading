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

// Terminal layout: "portfolio" (default — the equity race first) or "market" (candles first).
// URL ?view= overrides; the choice is remembered per window.
export function setupViews() {
  const key = "tradinglab-view";
  const url = new URLSearchParams(location.search).get("view");
  let view = url === "market" || url === "portfolio" ? url : (() => { try { return localStorage.getItem(key) || "portfolio"; } catch { return "portfolio"; } })();
  const apply = () => {
    document.body.classList.toggle("view-portfolio", view === "portfolio");
    document.querySelectorAll<HTMLElement>("#viewTabs button").forEach(b => b.classList.toggle("on", b.dataset.view === view));
  };
  document.querySelectorAll<HTMLElement>("#viewTabs button").forEach(b => b.onclick = () => {
    view = b.dataset.view!; try { localStorage.setItem(key, view); } catch { /* storage unavailable */ } apply();
  });
  document.addEventListener("keydown", e => {
    if (e.target instanceof HTMLInputElement || e.metaKey || e.ctrlKey || e.altKey) return;
    if (e.key === "1" || e.key === "2") { view = e.key === "1" ? "portfolio" : "market"; try { localStorage.setItem(key, view); } catch { /* */ } apply(); }
  });
  apply();
}
