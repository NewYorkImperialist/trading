// Shared stock data sources for Svelte views (one poller each, visibility-aware).
import { live } from "./stores";
import { getStatus, getQuotes, getEquity, equityDays, type Obj, type Quote } from "./live";

export const sStatus = live<Obj>("stock-status", getStatus, 5000, 15000);
export const sQuotes = live<Record<string, Quote>>("stock-quotes", getQuotes, 3000, 10000);
/** Equity history for a chart range; each range is its own source so switching ranges doesn't refetch others. */
export const sEquity = (range: string) => live<Obj>(`stock-equity-${range}`, () => getEquity(equityDays(range)), 60000, 120000);
/** 60 days of equity points for the leaderboard (slow refresh: it ranks whole days). */
export const sEquityLB = live<Obj>("stock-equity-lb", () => getEquity(60), 300000, 600000);
