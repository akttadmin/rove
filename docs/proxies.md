# socks5 proxies

each account can have its own socks5 proxy. a client then sends everything through it: the sign-in check, join requests, asset and script http, script websockets, and the game's udp/quic traffic.

if the proxy can't carry something, that thing fails. rove never falls back to your own connection. host names are resolved by the proxy (socks5h), so dns doesn't leave from your address either.

**the proxy needs udp support.** roblox game traffic is quic over udp, which goes through socks5 `UDP ASSOCIATE`. many residential and "rotating" proxies only do tcp. with one of those an account can still sign in, but joining a game fails with `proxy: the proxy could not relay the game's UDP traffic`. use the desktop app's **test** button to check a proxy before you assign it.

## accepted formats

```
socks5://host:1080
socks5://user:pass@host:1080
socks5h://user:pass@host:1080
user:pass@host:1080
host:1080
host:1080:user:pass
[2001:db8::1]:1080
```

`%`-escape special characters in a url-form username or password (`p%40ss` for `p@ss`). http and socks4 proxies are refused.

## desktop app (macos)

- **accounts → shield icon** on a row assigns that account's proxy. **select several → proxy** pastes one proxy per line. they're handed out in order, and repeat when there are fewer proxies than accounts. **remove proxy** goes back to direct.
- **add accounts** has an optional proxy field. it's used for the sign-in check too, so roblox first sees the cookie from the proxy's address.
- the account's own api calls (sign-in checks, robux, presence) use its proxy. public lookups (search, server lists, thumbnails) carry no account and stay direct.
- proxy logins are stored in the encrypted vault. the interface only ever sees `host:port`.
- a change applies on the account's next launch. auto-rejoin keeps the proxy.

## windows and the command line

the session worker reads its proxy from `ROVE_PROXY`. a value that's set but invalid stops the worker before it makes any connection.

```powershell
# windows (rove.exe)
$env:ROVE_PROXY = 'socks5://user:pass@host:1080'
.\rove.exe join --place-id 1818 --credential-file C:\path\alt1.cookie --session-seconds 600

# terminal dashboard
.\terminal\run.ps1 --credential-file C:\path\alt1.cookie --proxy socks5://user:pass@host:1080
```

```sh
# macos / linux
ROVE_PROXY='socks5://user:pass@host:1080' rust-client/target/release/rove join --place-id 1818 --credential-file ~/alt1.cookie --session-seconds 600
./terminal/run.sh --credential-file ~/alt1.cookie --proxy socks5://user:pass@host:1080
```

to run one account per proxy, start one process per credential file, each with its own `ROVE_PROXY` or `--proxy`. the terminal passes `--proxy` to its worker in the environment, never on the command line.

## how it works

- `client-core/src/socks5.rs`: the std-only socks5 client (rfc 1928 / 1929), the `UDP ASSOCIATE` relay, and a loopback http `CONNECT` bridge with a random password. the desktop app includes this same file.
- http: ureq (worker) and reqwest (desktop) are pointed at the bridge, which tunnels each `CONNECT` over socks5. tls stays end to end. plain `http://` through the bridge is refused rather than sent direct.
- udp: `RuppUdpSocket` wraps each rupp datagram in a socks5 udp header and only exchanges packets with the proxy's relay. the association lasts as long as the session.
- the loopback webtransport test runs a full session through a fake socks5 udp relay. other tests check that a tcp-only proxy fails closed.
