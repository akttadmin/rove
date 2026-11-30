//! The worker's per-process SOCKS5 proxy for HTTP and WebSockets.
//!
//! The proxy itself is chosen in `rove_client_core::socks5` (from
//! `ROVE_PROXY`, or a CLI calling `set_process_proxy`). This module makes
//! every HTTP client in the crate honour it: build agents with
//! [`agent_builder`] instead of `ureq::AgentBuilder::new()`. ureq here has no
//! SOCKS feature, so requests go through a loopback CONNECT bridge that
//! tunnels over SOCKS5.
//!
//! Fail closed: if the proxy is misconfigured or the bridge can't start,
//! agents point at an address that refuses connections rather than going
//! direct. [`check`] reports that error up front so the worker can stop
//! before it touches the network.
use rove_client_core::socks5::{self, ConnectBridge, ProxyConfig};
use std::sync::OnceLock;

/// Nothing listens on the discard port of an unused loopback address; a
/// request through it fails instead of leaving from the user's own address.
const UNREACHABLE_PROXY: &str = "http://127.0.0.1:9";

static BRIDGE: OnceLock<Result<Option<ConnectBridge>, String>> = OnceLock::new();

fn bridge() -> &'static Result<Option<ConnectBridge>, String> {
    BRIDGE.get_or_init(|| match socks5::process_proxy()? {
        None => Ok(None),
        Some(proxy) => ConnectBridge::start(proxy.clone())
            .map(Some)
            .map_err(|e| format!("Could not start the proxy bridge: {e}")),
    })
}

/// Validate this process's proxy and start its bridge. Returns the proxy as
/// `host:port` (never the password) when one is in use.
pub fn check() -> Result<Option<String>, String> {
    bridge().as_ref().map_err(Clone::clone)?;
    Ok(upstream()?.map(ProxyConfig::redacted))
}

/// The SOCKS5 proxy, for code that dials TCP itself.
pub fn upstream() -> Result<Option<&'static ProxyConfig>, String> {
    socks5::process_proxy()
}

/// `ureq::AgentBuilder::new()`, routed through this process's proxy.
pub fn agent_builder() -> ureq::AgentBuilder {
    let builder = ureq::AgentBuilder::new();
    let url = match bridge() {
        Ok(None) => return builder,
        Ok(Some(bridge)) => bridge.proxy_url(),
        Err(_) => UNREACHABLE_PROXY.to_owned(),
    };
    match ureq::Proxy::new(&url).or_else(|_| ureq::Proxy::new(UNREACHABLE_PROXY)) {
        Ok(proxy) => builder.proxy(proxy),
        // Both URLs are fixed, well-formed shapes; this is unreachable, and
        // still never means "go direct".
        Err(_) => builder.proxy(ureq::Proxy::new(UNREACHABLE_PROXY).expect("fixed proxy URL")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        io::{Read, Write},
        net::{SocketAddr, TcpListener},
        thread,
    };

    /// A one-shot SOCKS5 server (no auth) that accepts one CONNECT, records
    /// the requested host, then closes. Gives up after 5 s so a test that
    /// never reaches it fails instead of hanging.
    fn one_shot_socks() -> (SocketAddr, thread::JoinHandle<Option<Vec<u8>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            let mut s = loop {
                match listener.accept() {
                    Ok((s, _)) => break s,
                    Err(_) if std::time::Instant::now() < deadline => {
                        thread::sleep(std::time::Duration::from_millis(10))
                    }
                    Err(_) => return None,
                }
            };
            s.set_nonblocking(false).unwrap();
            s.set_read_timeout(Some(std::time::Duration::from_secs(5))).unwrap();
            let mut greeting = [0u8; 3];
            s.read_exact(&mut greeting).ok()?;
            s.write_all(&[5, 0]).ok()?;
            let mut head = [0u8; 5];
            s.read_exact(&mut head).ok()?;
            let mut rest = vec![0u8; head[4] as usize + 2];
            s.read_exact(&mut rest).ok()?;
            rest.truncate(head[4] as usize);
            // Refuse the connection: the test only needs what was requested.
            let _ = s.write_all(&[5, 5, 0, 1, 0, 0, 0, 0, 0, 0]);
            Some(rest)
        });
        (addr, handle)
    }

    #[test]
    fn ureq_https_goes_to_the_socks_proxy_with_the_name_unresolved() {
        let (socks, server) = one_shot_socks();
        let bridge = ConnectBridge::start(ProxyConfig {
            host: socks.ip().to_string(),
            port: socks.port(),
            username: None,
            password: None,
        })
        .unwrap();
        let agent = ureq::AgentBuilder::new()
            .timeout(std::time::Duration::from_secs(10))
            .proxy(ureq::Proxy::new(bridge.proxy_url()).unwrap())
            .build();
        // The fake proxy refuses the tunnel, so the request must fail: it
        // may never be answered by a direct connection instead.
        let response = agent.get("https://users.roblox.com/v1/ping").call();
        assert_eq!(server.join().unwrap().as_deref(), Some(&b"users.roblox.com"[..]));
        assert!(response.is_err(), "a refused tunnel must not produce a response");
    }
}
