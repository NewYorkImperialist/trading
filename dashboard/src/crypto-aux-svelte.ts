// Second monitor, crypto mode (Svelte): mounts the crypto aux view into the page.
import "./crypto.css";
import { mount } from "svelte";
import CryptoAux from "./ui/CryptoAux.svelte";
import { wireToggle } from "./mode";

document.title = "Trading Lab Aux · Crypto";
document.body.innerHTML = "";
mount(CryptoAux, { target: document.body });
wireToggle("aux", "crypto");
