// macOS vs everything else (Windows). The app's copy is written with Mac
// keys (⌘, ⌥); `keys()` translates it at render time so there's one source.
const ua = typeof navigator === "undefined" ? "" : navigator.platform || navigator.userAgent;
export const IS_MAC = /Mac|iPhone|iPad/i.test(ua);

/** The primary shortcut modifier: ⌘ on a Mac, Ctrl elsewhere. */
export function modKey(e: { metaKey: boolean; ctrlKey: boolean }): boolean {
  return IS_MAC ? e.metaKey : e.ctrlKey;
}

/** "⌘K" → "Ctrl+K", "⌥⌘I" → "Ctrl+Shift+I" (the dev-tools shortcut) off a Mac. */
export function keys(text: string): string {
  if (IS_MAC) return text;
  return text.replace(/⌥⌘/g, "Ctrl+Shift+").replace(/⌘\s?/g, "Ctrl+").replace(/⌥\s?/g, "Alt+");
}

/** Where the vault key lives, by its user-facing name. */
export const KEY_STORE = IS_MAC ? "macOS Keychain" : "Windows Credential Manager";

/** For CSS: the Mac window buttons overlay the top bar; Windows has a real title bar. */
export function markPlatform(): void {
  document.documentElement.dataset.platform = IS_MAC ? "mac" : "other";
}
