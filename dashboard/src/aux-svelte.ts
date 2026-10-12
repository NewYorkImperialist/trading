// Second monitor, stocks mode (Svelte): mounts the stock aux view into the page.
import { mount } from "svelte";
import StockAux from "./ui/StockAux.svelte";

document.body.innerHTML = "";
mount(StockAux, { target: document.body });
