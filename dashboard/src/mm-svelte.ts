// MARKET MAKING mode (Svelte): the Citadel-mode screen, on the main terminal or the aux window.
import "./mm.css";
import { mount } from "svelte";
import MarketMaking from "./ui/MarketMaking.svelte";

document.title = "Trading Lab · Market Making";
document.body.className = "mmode";
document.body.innerHTML = "";
mount(MarketMaking, { target: document.body });
