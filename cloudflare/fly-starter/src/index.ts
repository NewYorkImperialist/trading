interface Env {
  FLY_APP: string;
  FLY_API_TOKEN: string;
}

const API = "https://api.machines.dev/v1";
const STOP_CRON = "13 22 * * 1-5";

async function fly(env: Env, path: string, init?: RequestInit): Promise<Response> {
  return fetch(`${API}/apps/${env.FLY_APP}${path}`, {
    ...init,
    headers: { Authorization: env.FLY_API_TOKEN, "Content-Type": "application/json" },
  });
}

async function machine(env: Env): Promise<{ id: string; state: string }> {
  const res = await fly(env, "/machines");
  if (!res.ok) throw new Error(`list machines: ${res.status} ${await res.text()}`);
  const machines = (await res.json()) as { id: string; state: string }[];
  if (machines.length !== 1) throw new Error(`expected exactly 1 machine, found ${machines.length}`);
  return machines[0];
}

async function run(env: Env, action: "start" | "stop"): Promise<void> {
  const want = action === "start" ? "started" : "stopped";
  for (let attempt = 1; attempt <= 6; attempt++) {
    const m = await machine(env);
    if (m.state === want) {
      console.log(`${m.id} already ${want}`);
      return;
    }
    // A machine mid-transition rejects start/stop; wait and look again.
    if (m.state === "started" || m.state === "stopped") {
      const res = await fly(env, `/machines/${m.id}/${action}`, { method: "POST" });
      console.log(`${action} ${m.id}: ${res.status}`);
      if (res.ok) return;
    }
    await new Promise((r) => setTimeout(r, 15_000));
  }
  throw new Error(`could not ${action} machine`);
}

export default {
  async scheduled(controller, env, ctx) {
    ctx.waitUntil(run(env, controller.cron === STOP_CRON ? "stop" : "start"));
  },
} satisfies ExportedHandler<Env>;
