// Main monitor entry: stocks terminal, crypto terminal or market making (all Svelte), per the page's mode.
import { pageMode, wireToggle, setupViews } from "./mode";

const mode = pageMode("terminal");
const view = mode === "mm" ? import("./mm-svelte") : mode === "crypto" ? import("./crypto-terminal-svelte") : import("./terminal-svelte");
view.then(() => {
  // Both views render their own header and tabs; wire the toggle and the PORTFOLIO/MARKET views once mounted.
  wireToggle("terminal", mode);
  if (mode !== "mm") setupViews();
});
