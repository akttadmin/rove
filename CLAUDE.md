# CLAUDE.md

Guidance for Claude Code (and anyone else) working in this repository.

## What this is

Rove is a third-party Roblox client written in Rust. It embeds the official Luau VM, joins live games (HTTPS join flow, then QUIC/WebTransport), replicates the world, runs scripts against it, and simulates local physics. Around that core:

| Path | What it is |
|---|---|
| `client-core/` | World model, replication, wire formats, transport (Quinn/WebTransport + RUPP routing), SOCKS5 (`socks5.rs`), Windows private-file ACLs. No VM. |
| `rust-client/` | The `headless_luau` crate and the `rove` binary: account auth, join coordinator, live session, engine host (`rust_host/`), HTTP/WebSocket for scripts (`network.rs`), worker proxy routing (`proxy.rs`). |
| `rust-runtime-sys/` | FFI to the vendored official Luau VM (needs CMake + a C++17 compiler). |
| `terminal/` | Ratatui dashboard. Its `--worker` mode (feature `embedded-worker`) is the **session worker** every frontend spawns, one process per account. |
| `desktop/` | Tauri 2 + React/TypeScript app (macOS and Windows): encrypted account vault, batch launching, Monaco editor. Talks to workers over newline-delimited JSON on stdin/stdout. |
| `ui/` | Browser preview served by `rove serve`. |
| `animation-codec/` | Animation asset decoder. |
| `runtime/` | Legacy C++ host, kept only for comparison (`--no-default-features`). Not in the normal build. |
| `vendor/` | Pinned, patched upstream code (luau, quinn-proto, wtransport, …). Don't edit without a reason recorded in `THIRD_PARTY.md`. |
| `docs/` | One markdown file per feature/finding. Check here before changing a subsystem. |

Platforms: **Windows** (MSVC, `build-windows.ps1` → `dist/rove-windows-x64/rove.exe`, plus the desktop app) and **macOS** (desktop app + terminal). Linux mostly works for development. A change must not break either platform. Use `#[cfg(windows)]` / `#[cfg(unix)]` branches, never assume `HOME`, `/tmp`, `open`, or a missing `.exe` suffix.

## Commands

Toolchain: Rust 1.92 (CI), CMake, C++17. Desktop also needs Node and the Tauri CLI.

```sh
# tests (mirror CI in .github/workflows/rust-desktop.yml)
cargo test --locked --manifest-path client-core/Cargo.toml --features transport-test -- --test-threads=1
cargo test --locked --manifest-path rust-client/Cargo.toml --all-targets -- --test-threads=1
cargo test --locked --manifest-path rust-runtime-sys/Cargo.toml --test vm_boundary -- --test-threads=1
cargo test --locked --manifest-path animation-codec/Cargo.toml
cargo test --locked --manifest-path terminal/Cargo.toml --features embedded-worker --all-targets -- --test-threads=1
cargo test --manifest-path desktop/src-tauri/Cargo.toml --lib
(cd desktop && npm run build)          # tsc --noEmit + vite build: the frontend type check

# run a script against a local fixture world (no network, no account)
cargo run --release --locked --manifest-path rust-client/Cargo.toml --bin rove -- \
  run --snapshot tests/fixtures/world_snapshot.json --script examples/hello.luau --json

# desktop UI in a browser with simulated data (src/lib/mock.ts)
(cd desktop && npm run dev)
```

Run one test while iterating: `cargo test --locked --manifest-path client-core/Cargo.toml --features transport-test socks5 -- --test-threads=1`.

## How to work here: test-driven

1. **Understand first.** Read the relevant `docs/*.md` and the module you're changing. Find the existing tests for it (often `*_tests.rs` beside the module, or `#[cfg(test)] mod tests` at the bottom).
2. **Red.** Write a failing test that states the behavior you want: a parser case, a wire-format vector, a fake server exchange. Run it and watch it fail for the right reason.
3. **Green.** Write the smallest change that passes it.
4. **Refactor** with the tests green. Then run the whole crate's suite, not just your test.
5. **Before calling it done:** run every test command above that covers code you touched. For desktop frontend changes, run `npm run build` too. If you couldn't run something, for example because the toolchain is missing, say exactly what wasn't run. Never report untested code as working.

Testing conventions in this repo:

- **No real Roblox, no real accounts, no internet in tests.** Use loopback fakes. Examples: the fake SOCKS5 server in `client-core/src/socks5.rs` (`mod fake`), the loopback WebTransport server and RUPP relay in `client-core/src/transport.rs`, and local `TcpListener` servers in `rust-client/src/network.rs`. Live checks belong behind explicit opt-ins (see `asset_crypto_live_tests.rs`).
- Tests run with `--test-threads=1`, because some code uses process-wide state (`OnceLock`, env vars). Prefer functions that take their configuration as a parameter, and keep the process-global wrapper thin. Example: `connect_webtransport_through(…, proxy)` vs `connect_webtransport_with_delivery`.
- Pin behavior with vectors when there's a reference (`client-core/tests/fixtures/*`, `python_reference_vectors.json`).
- Test the failure paths as well as the happy path: malformed input, refusal, timeout, "fails closed".

## Principles and house rules

- **Fail closed on anything security- or privacy-relevant.** A configured proxy that can't carry a connection fails that connection and never falls back to direct. Invalid stored config is an error, never a silent default. Look at `socks5.rs`, `proxy.rs` and `vault.rs` for the pattern.
- **Secrets stay secret.** `.ROBLOSECURITY` cookies and proxy passwords:
  - never appear in logs, `Debug` output, IPC views, or command lines;
  - reach workers through a one-use owner-only file (cookie) or the environment (`ROVE_PROXY`);
  - go only to `*.roblox.com` (desktop `Rbx::call` enforces this).
  Redact in `Debug` impls (see `IssuedAllocation`, `ProxyConfig`).
- **Bound everything that comes from outside:** body sizes, frame sizes, header counts, retry counts, cache sizes. Follow the existing `MAX_*` constants.
- **Dependencies are pinned and builds are `--locked`.** Adding a crate or a crate feature changes `Cargo.lock` in several workspaces (`rust-client`, `terminal`, `client-core`). Prefer std when it's small. Shared std-only code can be included across crates with `#[path = …]`, as `terminal` does with `memory.rs` and `desktop` does with `socks5.rs` and `windows_private.rs`. If you must add a dependency, update every affected lockfile and `THIRD_PARTY.md`.
- **Small, focused changes.** Match the surrounding style. The codebase is dense; don't reformat code you aren't changing. Explain *why* in comments, not *what*.
- **One account per worker process.** Per-account settings (cookie, proxy, lightweight mode) are process-wide in the worker. Frontends (desktop `instances.rs`, terminal `backend.rs`) translate them into worker args or env.
- **Desktop platform differences** go through `desktop/src/lib/platform.ts` (`modKey`, `keys()`, `KEY_STORE`) on the frontend and `#[cfg]` in `src-tauri`. Copy is written with Mac keys; `keys()` turns ⌘ into Ctrl on Windows. Secret files go through `util.rs` helpers, never `fs::write`.
- **Keep frontends in sync.** A desktop IPC change touches `src-tauri/src/lib.rs` (command + `generate_handler!`), `src/lib/types.ts`, the page, and `src/lib/mock.ts` so `npm run dev` keeps working.
- **Document user-visible behavior** in `docs/` and link it from `README.md` or the component README. User-facing docs here are short and lowercase-casual. Match that voice.
- **Log every change in `CHANGELOG.md`.** Add a dated entry at the top: what changed, design notes, the tests you added, which suites you ran and their results, anything fixed along the way, and known issues. Put it in the same commit as the change.
- Commit only when asked. Branch first if you're on `main`.
