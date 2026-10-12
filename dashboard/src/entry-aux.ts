// Second monitor entry: stocks aux view or crypto aux view, per the page's mode.
import { pageMode, wireToggle } from "./mode";

const mode = pageMode("aux");
if (mode === "crypto") {
  import("./crypto-aux");
} else {
  wireToggle("aux", mode);
  import("./aux");
}
