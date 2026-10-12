// Main monitor, stocks mode (Svelte): mounts the stock terminal into the page.
import { mount } from "svelte";
import StockTerminal from "./ui/StockTerminal.svelte";

document.body.innerHTML = "";
mount(StockTerminal, { target: document.body });
