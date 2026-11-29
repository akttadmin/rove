#!/usr/bin/env node
// Renders the wizard's lines (src/tour/lines.ts) to MP3 with ElevenLabs.
//
//   npm run voice            render new or changed lines
//   npm run voice -- --all   render everything again
//
// The API key is read from ELEVENLABS_API_KEY, or from the macOS Keychain
// (`security add-generic-password -a rove -s elevenlabs-api-key -w <key>`).
// It is never written to the repository or shipped in the app.
import { execFileSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, unlinkSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const VOICE_ID = "BBfN7Spa3cqLPH1xAS22";
const MODEL = "eleven_v3";
const SETTINGS = { stability: 0.5, similarity_boost: 0.75, use_speaker_boost: true };
const CONCURRENCY = 3;

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const outDir = join(root, "src/assets/voice");
const manifestPath = join(outDir, "manifest.json");
const all = process.argv.includes("--all");

function apiKey() {
  if (process.env.ELEVENLABS_API_KEY) return process.env.ELEVENLABS_API_KEY.trim();
  try {
    return execFileSync("security", ["find-generic-password", "-a", "rove", "-s", "elevenlabs-api-key", "-w"], { encoding: "utf8" }).trim();
  } catch {
    console.error("No ElevenLabs key: set ELEVENLABS_API_KEY or add it to the Keychain (see the top of this file).");
    process.exit(1);
  }
}

const { VOICE } = await import(join(root, "src/tour/lines.ts"));
const key = apiKey();
mkdirSync(outDir, { recursive: true });
const manifest = existsSync(manifestPath) ? JSON.parse(readFileSync(manifestPath, "utf8")) : {};
const hashOf = (text) => createHash("sha1").update(`${VOICE_ID}\n${MODEL}\n${JSON.stringify(SETTINGS)}\n${text}`).digest("hex").slice(0, 16);

const todo = Object.entries(VOICE).filter(([id, text]) => all || manifest[id] !== hashOf(text) || !existsSync(join(outDir, `${id}.mp3`)));
console.log(`${Object.keys(VOICE).length} lines, ${todo.length} to render`);

async function render(id, text) {
  for (let attempt = 1; ; attempt++) {
    const res = await fetch(`https://api.elevenlabs.io/v1/text-to-speech/${VOICE_ID}?output_format=mp3_44100_128`, {
      method: "POST",
      headers: { "xi-api-key": key, "Content-Type": "application/json", Accept: "audio/mpeg" },
      body: JSON.stringify({ text, model_id: MODEL, voice_settings: SETTINGS }),
    });
    if (res.ok) {
      writeFileSync(join(outDir, `${id}.mp3`), Buffer.from(await res.arrayBuffer()));
      manifest[id] = hashOf(text);
      return;
    }
    const detail = (await res.text()).slice(0, 200);
    if ((res.status === 429 || res.status >= 500) && attempt < 5) {
      await new Promise((r) => setTimeout(r, 1500 * attempt));
      continue;
    }
    throw new Error(`${id}: HTTP ${res.status} ${detail}`);
  }
}

let done = 0;
const failed = [];
const queue = [...todo];
await Promise.all(Array.from({ length: CONCURRENCY }, async () => {
  for (let next = queue.shift(); next; next = queue.shift()) {
    const [id, text] = next;
    try {
      await render(id, text);
      done++;
      process.stdout.write(`\r  rendered ${done}/${todo.length}`);
    } catch (e) {
      failed.push(e.message);
    }
  }
}));
process.stdout.write("\n");

// Drop audio for lines that no longer exist.
for (const file of readdirSync(outDir)) {
  const id = file.replace(/\.mp3$/, "");
  if (file.endsWith(".mp3") && !(id in VOICE)) {
    unlinkSync(join(outDir, file));
    delete manifest[id];
  }
}
writeFileSync(manifestPath, `${JSON.stringify(Object.fromEntries(Object.entries(manifest).sort()), null, 2)}\n`);
if (failed.length) {
  console.error(`${failed.length} failed:\n  ${failed.join("\n  ")}`);
  process.exit(1);
}
console.log("voice lines are up to date");
