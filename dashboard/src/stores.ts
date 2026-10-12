// Shared live data for Svelte views: one poller per data source, shared by every panel that subscribes.
// Pollers start on the first subscriber, stop on the last, pause while the page is hidden and slow down
// while the window is unfocused (see poll() in live.ts).
import { readable, type Readable } from "svelte/store";

export type Live<T> = { data: T | null; error: unknown; at: number };

type Source<T> = { store: Readable<Live<T>>; refresh: () => Promise<void> };
const sources = new Map<string, Source<any>>();

/** A polled source keyed by `key`; the same key always returns the same store. */
export function live<T>(key: string, fetcher: () => Promise<T>, focusedMs: number, blurredMs = focusedMs * 3): Source<T> {
  const existing = sources.get(key);
  if (existing) return existing;
  let set: ((v: Live<T>) => void) | null = null, current: Live<T> = { data: null, error: null, at: 0 };
  let timer: ReturnType<typeof setTimeout> | undefined, inFlight: Promise<void> | null = null;

  const refresh = () => {
    if (inFlight) return inFlight;
    inFlight = (async () => {
      try { current = { data: await fetcher(), error: null, at: Date.now() }; }
      catch (error) { current = { data: current.data, error, at: Date.now() }; }
      set?.(current);
      inFlight = null;
    })();
    return inFlight;
  };
  const every = () => (document.hasFocus() ? focusedMs : blurredMs);
  const schedule = () => {
    clearTimeout(timer);
    if (!set || document.visibilityState === "hidden") return;
    timer = setTimeout(async () => { await refresh(); schedule(); }, Math.max(0, every() - (Date.now() - current.at)));
  };
  const onVisible = () => {
    if (document.visibilityState !== "visible") { clearTimeout(timer); return; }
    if (Date.now() - current.at >= Math.min(every(), 2000)) refresh().then(schedule); else schedule();
  };

  const store = readable<Live<T>>(current, s => {
    set = s; s(current);
    document.addEventListener("visibilitychange", onVisible);
    window.addEventListener("focus", schedule);
    window.addEventListener("blur", schedule);
    refresh().then(schedule);
    return () => {
      set = null; clearTimeout(timer);
      document.removeEventListener("visibilitychange", onVisible);
      window.removeEventListener("focus", schedule);
      window.removeEventListener("blur", schedule);
    };
  });
  const src = { store, refresh: () => refresh().then(schedule) };
  sources.set(key, src);
  return src;
}

/** A 1-second clock store (local only, no network). */
export const now = readable(new Date(), set => {
  const id = setInterval(() => set(new Date()), 1000);
  return () => clearInterval(id);
});
