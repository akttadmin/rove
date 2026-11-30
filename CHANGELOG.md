# changelog

newest first. each entry says what changed, how it was tested, and what's still open.

## 2026-11-29: windows builds no longer need `CMAKE` set

### fixed

- `.cargo/config.toml` forced `CMAKE = "/opt/homebrew/bin/cmake"` on every platform. on windows that path doesn't exist, so building the official luau vm (`rove-runtime-sys`) failed with "the system cannot find the path specified". that broke `build-windows.ps1`, `cargo test` and the windows ci jobs, unless `CMAKE` was set by hand.
  - the setting is removed. cargo's `[env]` can't be per-platform, so cmake is now found on `PATH` like any other tool.
  - the arm64-mac workaround (homebrew cmake under rosetta can't load libxcrun) stays where it already lived, in `bin/cargo`. `terminal/run.sh` now pins `/opt/homebrew/bin/cmake` on the mac too, when `CMAKE` isn't already set.
- the entry below said ci wasn't affected. that was wrong: the windows ci jobs use the same config and don't set `CMAKE`.

### tests

- with `CMAKE` unset and a fresh target dir on windows 11, `rove-runtime-sys` built from scratch and `vm_boundary` passed (8/8).
- not run: the mac paths (`bin/cargo`, `terminal/run.sh`). there was no mac available.

### process

- `CLAUDE.md` now asks for a `CHANGELOG.md` entry with every change.

## 2026-11-29: per-account socks5 proxies

### added

- **socks5 client** (`client-core/src/socks5.rs`): std-only, rfc 1928 / 1929.
  - covers `CONNECT`, `UDP ASSOCIATE`, and username/password auth.
  - host names are sent unresolved (socks5h), so dns goes through the proxy too.
  - accepts `socks5://`, `socks5h://`, `user:pass@host:port`, `host:port`, `host:port:user:pass` and `[v6]:port`.
  - passwords are redacted in `Debug` and in every view.
- **loopback http `CONNECT` bridge** (`ConnectBridge`): lets ureq (worker) and reqwest (desktop) use socks5 without new crates, so no lockfile changed.
  - it listens on 127.0.0.1 and requires a random per-process password.
  - only `CONNECT` is allowed: plain `http://` gets a 405 and is never sent direct.
- **udp/quic through the proxy**: `RuppUdpSocket` wraps game datagrams in socks5 udp headers.
  - it only talks to the proxy's relay; packets from anywhere else are dropped.
  - `connect_webtransport_through(…, proxy)` takes the proxy as a parameter. the old entry points read it from the process.
- **worker** (`rust-client/src/proxy.rs`):
  - reads `ROVE_PROXY`. a set but invalid value stops the worker before any network use.
  - every ureq agent now goes through `proxy::agent_builder()`: allocation, assets, client version, script http, web lookups.
  - script websockets dial through socks5 too.
- **terminal**: `--proxy URL`. it's handed to the worker in the environment, never on the command line, and the dashboard shows `Connecting through SOCKS5 proxy host:port`.
- **desktop app**:
  - each account stores a proxy in the encrypted vault (`Account.proxy`, `#[serde(default)]`, so old vaults load fine).
  - new ipc commands `accounts_set_proxy` and `proxy_check`.
    - `proxy_check` tests https through the proxy, measures latency, and checks that udp associate works.
  - accounts page:
    - a shield button per row and a bulk **proxy** action. one proxy per line, handed out in order and cycled when there are fewer proxies than accounts.
    - test and remove buttons, a warning when a proxy has no udp, and a proxy field in **add accounts**.
  - the account's own api calls (sign-in check, robux, presence, follow) use its proxy. public lookups stay direct.
  - launches pass the proxy to the worker in its environment, and auto-rejoin keeps it.
- **docs**:
  - `docs/proxies.md`: the user guide.
  - `CLAUDE.md`: repo map, test commands, the tdd workflow, and house rules.
  - links from `README.md` and `desktop/README.md`.

### design notes

- **fail closed everywhere.** if a proxied account's connection can't go through the proxy, it fails. it never uses your own connection instead.
  - a tcp-only proxy gives a clear `proxy: the proxy could not relay the game's UDP traffic` error.
  - if the bridge can't start, agents point at `127.0.0.1:9`, which refuses connections.
  - an invalid proxy stored in the vault is an error on launch, not a silent switch to direct.
- **one proxy per worker process**, the same model as the cookie: per-account settings are process-wide in the worker.

### tests

new tests:

- `client-core`: 15 socks5 tests plus a fake socks5 server (`socks5::fake`). they cover:
  - parsing and the wire format
  - udp header wrap and unwrap
  - auth, plus refusal of bad credentials
  - timeouts
  - the bridge's 407, 405 and 502 responses
- `client-core` transport:
  - a full loopback webtransport session through a fake socks5 udp relay.
  - a check that a proxy with no udp fails closed.
- `rust-client`: ureq https reaches the socks proxy with the host name unresolved, and a refused tunnel gives no response.
- desktop vault: proxy assignment and cycling, line-numbered errors, and redaction in views.

all suites were run locally on windows 11 (rust 1.92.0, msvc):

| suite | result |
|---|---|
| client-core (`--features transport-test`) | 293 passed, 1 ignored |
| rust-client `--all-targets` | 1167 lib tests + every integration binary passed |
| rust-runtime-sys `vm_boundary` | 8 passed |
| animation-codec | 7 passed |
| terminal (`embedded-worker`, all targets) | 61 + 4 passed |
| desktop `--lib` | 21 passed, including a real sandboxed worker run |
| desktop `npm run build` | passed |

### fixed during the work

- **two desktop compile errors in the new code**: a stale tuple type in `accounts_check`, and an `instances` test still calling `spawn` with the old arguments.
- **a hanging test** in `rust-client/src/proxy.rs`. the first version sent a plain `http://` request.
  - ureq doesn't use `CONNECT` for `http://`, so the bridge correctly refused it, and the fake server waited forever in `accept()`. the suite hung for about 45 minutes.
  - the test now uses `https://`, and the fake gives up after 5 s, so a broken test fails instead of hanging.

### known issues / not done

- ~~`.cargo/config.toml` sets a macos-only `CMAKE`~~: fixed in the entry above.
- the desktop app is still macos-only.
  - a windows port needs a keyring instead of keychain, a windows handoff-file acl, and bundle targets.
  - on windows today, proxies work through `rove.exe`, the terminal, and `ROVE_PROXY`.
- residential or "rotating" proxies that only do tcp can sign in but can't join games, because roblox game traffic is udp. use **test** in the desktop app to check a proxy before you assign it.
