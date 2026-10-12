// Main monitor entry: stocks terminal or crypto terminal (both Svelte), per the page's mode.
import { pageMode, wireToggle, setupViews } from "./mode";

const mode = pageMode("terminal");
import(mode === "crypto" ? "./crypto-terminal-svelte" : "./terminal-svelte").then(() => {
  // Both views render their own header and tabs; wire the toggle and the PORTFOLIO/MARKET views once mounted.
  wireToggle("terminal", mode);
  setupViews();
});
