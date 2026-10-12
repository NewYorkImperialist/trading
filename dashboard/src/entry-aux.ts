// Second monitor entry: stocks aux view or crypto aux view, per the page's mode.
import { pageMode, wireToggle } from "./mode";

const mode = pageMode("aux");
if (mode === "crypto") {
  import("./crypto-aux-svelte");
} else {
  import("./aux-svelte").then(() => wireToggle("aux", mode));
}
