// Main monitor entry: stocks terminal or crypto terminal, per the page's mode.
import { pageMode, wireToggle } from "./mode";

const mode = pageMode("terminal");
if (mode === "crypto") {
  import("./crypto-terminal");
} else {
  wireToggle("terminal", mode);
  import("./terminal");
}
