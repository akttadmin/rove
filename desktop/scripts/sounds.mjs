#!/usr/bin/env node
// Generates Rove's sound effects and the wizard's background music with
// ElevenLabs, then evens out their loudness with ffmpeg.
//
//   npm run sounds            generate new or changed sounds
//   npm run sounds -- --all   generate everything again
//
// The API key is read from ELEVENLABS_SOUND_KEY, or from the macOS Keychain
// (`security add-generic-password -a rove -s elevenlabs-sound-key -w <key>`).
// It is never written to the repository or shipped in the app.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

// Short, soft, magical: the wizard is pixel art, so a little 8-bit flavour.
const EFFECTS = {
  appear: { seconds: 1.3, prompt: "Magical sparkle poof as a small pixel-art wizard appears, bright twinkling chimes, soft and friendly" },
  whoosh: { seconds: 0.9, prompt: "Gentle airy magical whoosh for a screen transition, soft, with a faint shimmer" },
  flip: { seconds: 0.7, prompt: "Quick card flip with a soft magical shimmer" },
  select: { seconds: 0.5, prompt: "Tiny soft user interface tick with a faint sparkle, very short and quiet" },
  step: { seconds: 1.1, prompt: "Short cheerful magical success chime, two ascending sparkly notes with a light 8-bit flavour" },
  oops: { seconds: 0.8, prompt: "Soft playful oops sound, a low cartoony descending two-note bloop, gentle, not harsh" },
  charge: { seconds: 3.2, prompt: "Rising magical energy charging up, building hum with crackling sparkles, getting brighter, ends at its peak" },
  fire: { seconds: 1.0, prompt: "Powerful magic bolt launching and flying fast toward the listener, bright zap whoosh" },
  impact: { seconds: 2.6, prompt: "Big satisfying magical impact boom with shimmering glass-like sparkles scattering, deep bass thump" },
  fanfare: { seconds: 2.8, prompt: "Short triumphant magical fanfare, sparkly 8-bit chiptune flourish, celebratory, bright" },
  join: { seconds: 0.9, prompt: "Soft pleasant connection chime, two warm rising notes, subtle and calm" },
  cast: { seconds: 0.6, prompt: "Quick light magical zap of a spell being cast, crisp and short" },
  fail: { seconds: 0.7, prompt: "Soft low muted error tone, short, not alarming" },
  leave: { seconds: 0.7, prompt: "Soft descending whoosh as something leaves, subtle" },
};

const MUSIC = {
  "wizard-theme": {
    ms: 120000,
    prompt:
      "Cozy magical lo-fi chiptune for a pixel-art wizard's tutorial. Soft 8-bit arpeggios, warm synth pads, gentle lo-fi drums and a round bass. " +
      "Curious, friendly and calm, like exploring a wizard's tower at night. Steady tempo around 85 BPM, no big changes, loops smoothly. Instrumental, no vocals.",
  },
};

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const all = process.argv.includes("--all");
const manifestPath = join(root, "src/assets/sounds/manifest.json");
mkdirSync(join(root, "src/assets/sounds"), { recursive: true });
mkdirSync(join(root, "src/assets/music"), { recursive: true });
const manifest = existsSync(manifestPath) ? JSON.parse(readFileSync(manifestPath, "utf8")) : {};

function apiKey() {
  if (process.env.ELEVENLABS_SOUND_KEY) return process.env.ELEVENLABS_SOUND_KEY.trim();
  try {
    return execFileSync("security", ["find-generic-password", "-a", "rove", "-s", "elevenlabs-sound-key", "-w"], { encoding: "utf8" }).trim();
  } catch {
    console.error("No ElevenLabs sound key: set ELEVENLABS_SOUND_KEY or add it to the Keychain (see the top of this file).");
    process.exit(1);
  }
}
const key = apiKey();
const ffmpeg = ["/opt/homebrew/bin/ffmpeg", "/usr/local/bin/ffmpeg"].find((p) => existsSync(p)) ?? "ffmpeg";
const hash = (value) => createHash("sha1").update(JSON.stringify(value)).digest("hex").slice(0, 16);

async function request(url, body) {
  for (let attempt = 1; ; attempt++) {
    const res = await fetch(url, {
      method: "POST",
      headers: { "xi-api-key": key, "Content-Type": "application/json", Accept: "audio/mpeg" },
      body: JSON.stringify(body),
    });
    if (res.ok) return Buffer.from(await res.arrayBuffer());
    const detail = (await res.text()).slice(0, 200);
    if ((res.status === 429 || res.status >= 500) && attempt < 5) {
      await new Promise((r) => setTimeout(r, 2000 * attempt));
      continue;
    }
    throw new Error(`HTTP ${res.status} ${detail}`);
  }
}

/** Even loudness; trim leading silence on effects; soft ends on music so the loop seam is gentle. */
function finish(raw, out, kind) {
  const filter = kind === "music"
    ? "loudnorm=I=-23:TP=-2:LRA=11,afade=t=in:d=1.5,areverse,afade=t=in:d=2.5,areverse"
    : "silenceremove=start_periods=1:start_threshold=-55dB,loudnorm=I=-19:TP=-1.5:LRA=7";
  execFileSync(ffmpeg, ["-y", "-v", "error", "-i", raw, "-af", filter, "-ar", "44100", "-b:a", kind === "music" ? "160k" : "128k", out]);
  rmSync(raw);
}

const jobs = [
  ...Object.entries(EFFECTS).map(([id, e]) => ({
    id, kind: "sfx", out: join(root, `src/assets/sounds/${id}.mp3`), sig: hash({ ...e, v: 1 }),
    run: () => request("https://api.elevenlabs.io/v1/sound-generation?output_format=mp3_44100_128", {
      text: e.prompt, duration_seconds: e.seconds, prompt_influence: 0.6,
    }),
  })),
  ...Object.entries(MUSIC).map(([id, m]) => ({
    id, kind: "music", out: join(root, `src/assets/music/${id}.mp3`), sig: hash({ ...m, v: 1 }),
    run: () => request("https://api.elevenlabs.io/v1/music?output_format=mp3_44100_192", {
      prompt: m.prompt, music_length_ms: m.ms,
    }),
  })),
].filter((j) => all || manifest[j.id] !== j.sig || !existsSync(j.out));

console.log(`${jobs.length} to generate`);
const failed = [];
await Promise.all(Array.from({ length: 3 }, async () => {
  for (let job = jobs.shift(); job; job = jobs.shift()) {
    try {
      const raw = `${job.out}.raw.mp3`;
      writeFileSync(raw, await job.run());
      finish(raw, `${job.out}.tmp.mp3`, job.kind);
      renameSync(`${job.out}.tmp.mp3`, job.out);
      manifest[job.id] = job.sig;
      console.log(`  ${job.kind} ${job.id}`);
    } catch (e) {
      failed.push(`${job.id}: ${e.message}`);
    }
  }
}));
writeFileSync(manifestPath, `${JSON.stringify(Object.fromEntries(Object.entries(manifest).sort()), null, 2)}\n`);
if (failed.length) {
  console.error(`${failed.length} failed:\n  ${failed.join("\n  ")}`);
  process.exit(1);
}
console.log("sounds are up to date");
