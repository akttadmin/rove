# Rove desktop

A macOS and Windows app for running Rove clients: an encrypted account vault, a smart
Play box, batch launching across servers, a public server browser, live
memory/CPU monitoring, and a Monaco Luau editor that runs scripts in any
selection of clients. It looks like rove.wtf (same palette, type, window
frames, circle cursor and dotted R).

Each client is its own `rove-session-worker` process (the worker the
terminal UI uses), so the RAM shown per client is that process's own RSS.

## Pages

- **home**: running clients with live memory, ping and uptime; stacked RAM
  chart; leave / run script / output per client. Empty state is the R.
- **accounts**: add accounts by pasting `.ROBLOSECURITY` cookies (checked with
  Roblox first, bulk paste works), groups, aliases, notes, colours,
  favourites, drag to reorder, presence and Robux, sign-in checks.
- **play**: paste a place ID, game link, `roblox://` link, share link, server
  ID or `@username` (follows them when Roblox allows), or search by name.
  Pick accounts, then any server, the same server for everyone, a different
  server each, or a specific server ID. Auto-rejoin, physics, lightweight,
  Luau memory, session length and stagger per launch. Local sandbox clients
  need no account or network.
- **servers**: public servers of the selected game with fill, ping, FPS and
  which of your clients are in each; join any of them.
- **execute**: Monaco editor with Luau highlighting and completions from the
  Roblox API dump (typed member chains, services, enums) plus every global a
  Rove client exposes. Script library with autosave and auto-execute on join,
  ⌘↵ to run (the selection, if any) in the ticked clients, merged output. The
  console's **debug** view adds the client's own log, including each script
  HTTP request (method, host and path, status, size, time; never query
  strings, where keys go).
- **monitor**: per-client memory over 90 s / 5 min / 15 min, CPU, ping.
- **settings**: launch defaults, execution, accent colours, cursor, grain,
  reduced motion, vault status, data folder.

⌘1–7 switch pages, ⌘K opens the command menu.

## Proxies

Each account can have its own SOCKS5 proxy (shield icon on its row, or select
several → **proxy**, one per line). The client sends everything through it,
including game UDP, and fails rather than going direct. See
[../docs/proxies.md](../docs/proxies.md).

## Security

- The vault (`vault.bin`) is AES-256-GCM encrypted; its random key lives in
  the macOS Keychain or the Windows Credential Manager (`wtf.rove.desktop` /
  `vault-key`), never on disk.
- Cookies are only sent to `*.roblox.com`. A client receives its cookie
  through a single-use private file in an owner-only folder (0600/0700 on
  macOS; on Windows an ACL for only you, SYSTEM and administrators, the same
  rule the client checks before it reads the file), deleted as soon as
  the client has signed in (or after 45 s, or when it exits).
- Data lives in `~/Library/Application Support/wtf.rove.desktop` (0700) on
  macOS, and `%APPDATA%\wtf.rove.desktop` on Windows.

## Build

macOS:

```sh
# the session worker (bundled as a sidecar)
TC=$HOME/.rustup/toolchains/1.92.0-aarch64-apple-darwin/bin
RUSTC=$TC/rustc CARGO=$TC/cargo ../bin/cargo build --locked --release --features embedded-worker \
  --manifest-path ../terminal/Cargo.toml --target-dir ~/.cache/rove-terminal/target
cp ~/.cache/rove-terminal/target/release/rove-terminal src-tauri/binaries/rove-session-worker-aarch64-apple-darwin

npm install
npx tauri build --bundles app   # needs a native cargo first on PATH on this Mac
```

Windows (PowerShell, from the repo root; needs Rust MSVC, CMake, Node):

```powershell
cargo build --locked --release --features embedded-worker --manifest-path terminal/Cargo.toml --target-dir target/terminal
Copy-Item target\terminal\release\rove-terminal.exe desktop\src-tauri\binaries\rove-session-worker-x86_64-pc-windows-msvc.exe -Force
cd desktop
npm install
npx tauri dev     # run it with live reload
npx tauri build   # → src-tauri\target\release\bundle\nsis\Rove_<version>_x64-setup.exe
```

`tauri.windows.conf.json` switches the bundle to an NSIS installer. Shortcuts
use Ctrl where the Mac uses ⌘. Window recording (demo mode) is macOS-only.

`npm run dev` serves the interface in a browser with simulated clients
(design previews only). `npm run api-data` regenerates the editor's API data.
Tests: `cargo test --manifest-path src-tauri/Cargo.toml --lib` (includes a
real sandbox client run when a worker build exists). `ROVE_SELFTEST=1`
makes the built app drive a sandbox through its own IPC and quit.
