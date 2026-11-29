// Builds src/lib/api-data.json for the editor's completions from:
//  - vendor/roblox-player-scripts-745/API-Dump.json (classes, members, enums)
//  - scripts/env-globals.txt (every global Rove's sandbox actually exposes;
//    regenerate it by listing getfenv(0)/getgenv() inside a Rove client)
import { readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const here = dirname(fileURLToPath(import.meta.url));
const dump = JSON.parse(readFileSync(join(here, "../../vendor/roblox-player-scripts-745/API-Dump.json"), "utf8"));
const env = readFileSync(join(here, "env-globals.txt"), "utf8").trim().split("\n").map((l) => l.split("|"));

const tags = (x) => new Set((x.Tags || []).filter((t) => typeof t === "string"));
const security = (m) => (typeof m.Security === "string" ? m.Security : m.Security?.Read) || "None";
const classes = {};
const services = [];
for (const c of dump.Classes) {
  const t = tags(c);
  if (t.has("Service")) services.push(c.Name);
  const members = { s: c.Superclass, p: [], f: [], e: [] };
  for (const m of c.Members) {
    const mt = tags(m);
    if (security(m) !== "None" || mt.has("Deprecated") || mt.has("Hidden") || mt.has("NotScriptable")) continue;
    if (m.MemberType === "Property") members.p.push([m.Name, m.ValueType?.Name || ""]);
    else if (m.MemberType === "Function") members.f.push([m.Name, m.ReturnType?.Name || "", (m.Parameters || []).map((p) => p.Name).join(", ")]);
    else if (m.MemberType === "Event") members.e.push(m.Name);
  }
  classes[c.Name] = members;
}
const enums = {};
for (const e of dump.Enums || []) {
  const t = tags(e);
  if (t.has("Deprecated")) continue;
  enums[e.Name] = e.Items.filter((i) => !tags(i).has("Deprecated")).map((i) => i.Name);
}
const globals = {};
for (const [name, type] of env) {
  if (!name || name.startsWith("_") && name !== "_G") continue;
  globals[name] = type;
}
const out = { services: services.sort(), classes, enums, globals };
writeFileSync(join(here, "../src/lib/api-data.json"), JSON.stringify(out));
console.log(`classes ${Object.keys(classes).length}, services ${services.length}, enums ${Object.keys(enums).length}, globals ${Object.keys(globals).length}`);
