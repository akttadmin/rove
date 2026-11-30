// Turn an error from Rove or Roblox into what happened and how to fix it.
import type { VoiceId } from "./lines";
import { IS_MAC, KEY_STORE } from "../lib/platform";
export interface Explained {
  title: string;
  fix: string;
  /** The spoken line for this problem (see lines.ts). */
  voice?: VoiceId;
}

type Rule = [RegExp, (m: RegExpMatchArray) => Explained];

const RULES: Rule[] = [
  [/look like a \.ROBLOSECURITY/i, () => ({
    voice: "err.cookie",
    title: "That isn't a cookie I recognise",
    fix: "Copy the whole Value of the .ROBLOSECURITY cookie. It starts with _|WARNING:-DO-NOT-SHARE-THIS. On roblox.com open your browser's developer tools → Application (Storage in Firefox) → Cookies → .ROBLOSECURITY, then paste that one line.",
  })],
  [/expired|signed-out|logged out/i, () => ({
    voice: "err.expired",
    title: "That sign-in has expired",
    fix: "Roblox retires a cookie when you log out of that browser or after a while. Log in on roblox.com again, copy the fresh .ROBLOSECURITY cookie, and add it here.",
  })],
  [/HTTP 5\d\d|did not answer in time/i, () => ({
    voice: "err.server",
    title: "Roblox is having a moment",
    fix: "Roblox's servers didn't answer properly. Wait a minute and try again.",
  })],
  [/rate limit/i, () => ({
    voice: "err.rate",
    title: "Roblox is rate limiting",
    fix: "Too many requests in a short time. Wait about a minute, then try again.",
  })],
  [/reach Roblox|did not answer|connection|network/i, () => ({
    voice: "err.offline",
    title: "I couldn't reach Roblox",
    fix: "Check your internet connection (and any VPN or firewall that blocks roblox.com), then try again.",
  })],
  [/keychain|credential manager|key store|vault/i, () => ({
    voice: "err.vault",
    title: "The vault is locked",
    fix: IS_MAC ? "Rove keeps the vault's key in your macOS Keychain. When macOS asks, choose Allow (or Always Allow), then try again." : `Rove keeps the vault's key in the ${KEY_STORE}, under wtf.rove.desktop. Make sure you're signed in to your own Windows account, then try again.`,
  })],
  [/worker is missing|client worker/i, () => ({
    voice: "err.worker",
    title: "Rove's client is missing",
    fix: "The rove-session-worker inside Rove.app is gone. Copy a fresh Rove.app into Applications and open it again.",
  })],
  [/account check|challenge|verif/i, () => ({
    voice: "err.verify",
    title: "Roblox wants to verify this account",
    fix: "Sign in to that account on roblox.com in a browser, finish the check Roblox shows, then launch again.",
  })],
  [/still queued/i, () => ({
    voice: "err.queued",
    title: "That server stayed full",
    fix: "Choose “any” server on the Play page, or pick an emptier one on the Servers page.",
  })],
  [/server is full/i, () => ({
    voice: "err.full",
    title: "That server is full",
    fix: "Choose “any” server on the Play page, or pick an emptier one on the Servers page.",
  })],
  [/rejected this join: (.+)/i, (m) => ({
    voice: "err.refused",
    title: "Roblox refused the join",
    fix: `Roblox said: “${m[1].trim()}”. Try another game or server. Some games only allow certain accounts.`,
  })],
  [/rejected this join/i, () => ({
    voice: "err.refused",
    title: "Roblox refused the join",
    fix: "Try another server (or “any” server), or another game. If it keeps happening, check the account on roblox.com.",
  })],
  [/attempt to index nil with '([^']+)'/i, (m) => ({
    voice: "err.nil",
    title: "Something in your script is nil",
    fix: `The script asked for “${m[1]}” on something that doesn't exist (yet). Names are case-sensitive: check the spelling, or wait for it with :WaitForChild("${m[1]}").`,
  })],
  [/attempt to call a nil value/i, () => ({
    voice: "err.not_fn",
    title: "That isn't a function",
    fix: "A function name is misspelled or doesn't exist. Find the line in the output, fix the name, and press ⌘↵ again.",
  })],
  [/client (exited|was stopped|stopped unexpectedly)/i, () => ({
    voice: "err.stopped",
    title: "The client stopped",
    fix: "It closed before it finished. Launch it again; if it keeps happening, turn on Lightweight in Settings and try once more.",
  })],
  [/:(\d+): ?(Expected|Incomplete|Malformed|Unexpected|Unfinished)/i, (m) => ({
    voice: "err.typo",
    title: `Typo on line ${m[1]}`,
    fix: "Luau couldn't read that line. Look for a missing end, bracket or quote, fix it, and press ⌘↵ again.",
  })],
  [/:(\d+):/, (m) => ({
    voice: "err.line",
    title: `Your script stopped on line ${m[1]}`,
    fix: "The red line in the output says why. Fix that line and press ⌘↵ again.",
  })],
];

export function explain(raw: string): Explained {
  const text = raw.trim();
  for (const [pattern, make] of RULES) {
    const m = text.match(pattern);
    if (m) return make(m);
  }
  return { voice: "err.generic", title: "That didn't work", fix: text.length > 220 ? `${text.slice(0, 220)}…` : text || "Try that once more." };
}

const COOKIE: Record<string, Explained> = {
  "not-cookie": {
    voice: "err.cookie",
    title: "That isn't a cookie I recognise",
    fix: "Copy the Value of the .ROBLOSECURITY cookie, not its name or another cookie. It starts with _|WARNING:-DO-NOT-SHARE-THIS. Open “How do I get it?” below for the exact clicks.",
  },
  short: {
    voice: "err.cookie_short",
    title: "It looks cut off",
    fix: "The cookie is several hundred characters long. Click the Value once, press ⌘A then ⌘C so you copy all of it, and paste again.",
  },
  spaces: {
    voice: "err.cookie_spaces",
    title: "There are spaces in it",
    fix: "One cookie goes on one line with no spaces. If you're adding several accounts, put each cookie on its own line.",
  },
  long: {
    voice: "err.cookie_long",
    title: "That's much too long",
    fix: "Only paste the .ROBLOSECURITY Value. It looks like more than one cookie ended up on the same line.",
  },
};

export function cookieAdvice(problem: string): Explained {
  return COOKIE[problem] ?? COOKIE["not-cookie"];
}
