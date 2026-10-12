// Shared crypto data sources for Svelte views (one poller each, visibility-aware).
import { live } from "./stores";
import { getCStatus, getCQuotes, getCEquity } from "./crypto-live";
import type { Obj } from "./live";

export const cStatus = live<Obj>("crypto-status", getCStatus, 5000, 15000);
export const cQuotes = live<Record<string, { px: number; ref24: number }>>("crypto-quotes", getCQuotes, 3000, 10000);
export const cEquity = live<Obj>("crypto-equity", getCEquity, 60000, 120000);
