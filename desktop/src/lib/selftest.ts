// ROVE_SELFTEST=1 only: exercise the real IPC paths the interface uses.
import { call } from "./ipc";
import { useStore } from "./store";
import type { Instance, LogLine } from "./types";

const wait = (ms: number) => new Promise((r) => setTimeout(r, ms));

async function until<T>(what: string, check: () => T | undefined | false, ms = 30000): Promise<T> {
  const start = Date.now();
  for (;;) {
    const value = check();
    if (value) return value;
    if (Date.now() - start > ms) throw new Error(`timed out waiting for ${what}`);
    await wait(150);
  }
}

export async function selftest() {
  const steps: Record<string, unknown> = {};
  try {
    const store = useStore.getState();
    await until("init", () => useStore.getState().settings);
    steps.info = await call("app_info");
    steps.scripts = (await call<unknown[]>("scripts_list")).length;
    steps.saved = await call("games_saved");
    steps.accounts = await call<unknown[]>("accounts_list").then((a) => a.length).catch((e) => `error: ${e}`);
    await store.launch({ accounts: [], sandbox: 1, target: {}, server_mode: "any", stagger_seconds: 0,
      options: { lightweight: false, physics: true, lua_memory_mib: 32, minutes: 2, auto_rejoin: false } });
    const inst = await until<Instance>("a ready sandbox", () => useStore.getState().instances.find((i) => i.sandbox && i.luau_ready));
    steps.instance = { id: inst.id, status: inst.status, rss: inst.rss };
    await useStore.getState().execute("print('selftest ' .. _VERSION); return 6 * 7", [inst.id]);
    const result = await until<LogLine>("the script result", () => useStore.getState().logs.find((l) => l.instance === inst.id && l.level === "result"));
    steps.result = result.text;
    steps.printed = useStore.getState().logs.filter((l) => l.instance === inst.id && l.level === "print").map((l) => l.text);
    steps.history = (await call<unknown[]>("instance_history", { id: inst.id })).length;
    await useStore.getState().stop([inst.id]);
    await until("the sandbox to end", () => useStore.getState().instances.find((i) => i.id === inst.id && i.ended_at));
    steps.ok = true;
  } catch (e) {
    steps.ok = false;
    steps.error = String(e);
  }
  await call("selftest_report", { report: steps });
}
