// Main monitor entry: stocks terminal or crypto terminal, per the page's mode.
import { pageMode, wireToggle, setupViews } from "./mode";

const mode = pageMode("terminal");
if (mode === "crypto") {
  // The crypto terminal renders its own header and tabs, so wire the views after it loads.
  import("./crypto-terminal").then(() => setupViews());
} else {
  wireToggle("terminal", mode);
  setupViews();
  import("./terminal");
}
