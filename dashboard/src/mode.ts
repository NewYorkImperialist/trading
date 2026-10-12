// STOCKS / CRYPTO toggle. Each page (terminal, aux) remembers its own mode; ?mode= in the URL overrides it,
// so the desktop app can open each window in a chosen mode.
import { store } from "./live";

export type Mode = "stocks" | "crypto";
const key = (page: string) => `tradinglab-mode-${page}`;

export function pageMode(page: string): Mode {
  const q = new URLSearchParams(location.search).get("mode");
  if (q === "stocks" || q === "crypto") {
    store.set(key(page), q);
    return q;
  }
  return store.get(key(page)) === "crypto" ? "crypto" : "stocks";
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
