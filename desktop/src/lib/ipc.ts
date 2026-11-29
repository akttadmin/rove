// Bridge to the Rust backend. Inside the app this is Tauri IPC; in a plain
// browser (design previews only) it falls back to an in-memory simulation.
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

export const inApp = typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export async function call<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  if (inApp) return invoke<T>(cmd, args);
  const { mockCall } = await import("./mock");
  return (await mockCall(cmd, args ?? {})) as T;
}

export async function on<T>(event: string, cb: (payload: T) => void): Promise<() => void> {
  if (inApp) return listen<T>(event, (e) => cb(e.payload));
  const { mockListen } = await import("./mock");
  return mockListen(event, cb as (p: unknown) => void);
}

export function errorText(e: unknown): string {
  if (typeof e === "string") return e;
  if (e && typeof e === "object" && "message" in e) return String((e as { message: unknown }).message);
  return "Something went wrong";
}
