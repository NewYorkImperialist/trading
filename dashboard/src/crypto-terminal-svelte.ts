// Main monitor, crypto mode (Svelte): mounts the crypto terminal into the page.
import "./crypto.css";
import { mount } from "svelte";
import CryptoTerminal from "./ui/CryptoTerminal.svelte";
import { wireToggle } from "./mode";

document.title = "Trading Lab Terminal · Crypto";
document.body.className = "cterm";
document.body.innerHTML = "";
mount(CryptoTerminal, { target: document.body });
wireToggle("terminal", "crypto");
