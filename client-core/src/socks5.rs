//! SOCKS5 client (RFC 1928) with username/password authentication (RFC 1929).
//!
//! A session worker runs exactly one account, so a proxy is configured per
//! process: the launcher passes the account's proxy in `ROVE_PROXY` (or a CLI
//! calls [`set_process_proxy`]). Every outbound path of the worker (HTTPS
//! through [`ConnectBridge`], script WebSockets through [`connect`], and the
//! game's QUIC datagrams through [`udp_associate`]) then goes through it.
//!
//! Failures are closed: when a proxy is configured and cannot carry a
//! connection, that connection fails. Nothing here falls back to a direct
//! route, because a silent fallback would expose the user's own address.
//! Host names are sent to the proxy unresolved (ATYP 3), so DNS also happens
//! on the proxy side.
//!
//! This file is std-only on purpose: the desktop app includes it with
//! `#[path]` instead of depending on the whole core crate.

use std::{
    collections::hash_map::RandomState,
    fmt,
    hash::{BuildHasher, Hasher},
    io::{self, Read, Write},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs},
    sync::{Arc, OnceLock},
    thread,
    time::{Duration, Instant},
};

/// Environment variable a launcher uses to hand a worker its proxy.
pub const PROXY_ENV: &str = "ROVE_PROXY";
/// Largest SOCKS5 UDP request header: RSV(2) FRAG(1) ATYP(1) + 255-byte name + port.
pub const MAX_UDP_HEADER: usize = 4 + 1 + 255 + 2;
/// Default budget for reaching the proxy and finishing its handshake.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(15);

const VERSION: u8 = 5;
const CMD_CONNECT: u8 = 1;
const CMD_UDP_ASSOCIATE: u8 = 3;
const METHOD_NONE: u8 = 0;
const METHOD_USERPASS: u8 = 2;
const METHOD_REFUSED: u8 = 0xFF;
const ATYP_V4: u8 = 1;
const ATYP_DOMAIN: u8 = 3;
const ATYP_V6: u8 = 4;
const MAX_REQUEST_HEAD: usize = 8 * 1024;

// ---------- configuration ----------

/// A parsed SOCKS5 proxy. `Debug` and [`ProxyConfig::redacted`] never show the
/// password.
#[derive(Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
}

impl fmt::Debug for ProxyConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProxyConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("auth", &self.username.is_some())
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyError(pub String);

impl fmt::Display for ProxyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ProxyError {}

fn bad(message: impl Into<String>) -> ProxyError {
    ProxyError(message.into())
}

impl ProxyConfig {
    /// Accepts the shapes proxy providers hand out:
    /// `socks5://[user:pass@]host:port`, `socks5h://…`, `user:pass@host:port`,
    /// `host:port` and `host:port:user:pass`. IPv6 hosts need brackets.
    pub fn parse(raw: &str) -> Result<Self, ProxyError> {
        let text = raw.trim();
        if text.is_empty() {
            return Err(bad("The proxy is empty"));
        }
        if text.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err(bad("A proxy can't contain spaces"));
        }
        let (rest, from_url) = match text.find("://") {
            Some(index) => {
                let scheme = text[..index].to_ascii_lowercase();
                if scheme != "socks5" && scheme != "socks5h" {
                    return Err(bad("Only SOCKS5 proxies are supported (socks5://host:port)"));
                }
                (text[index + 3..].strip_suffix('/').unwrap_or(&text[index + 3..]), true)
            }
            None => (text, false),
        };
        if rest.contains(['/', '?', '#']) {
            return Err(bad("A proxy is only host:port, with an optional user:password"));
        }
        let (userinfo, hostport) = match rest.rfind('@') {
            Some(index) => (Some(&rest[..index]), &rest[index + 1..]),
            None => (None, rest),
        };
        let (host, port, mut username, mut password) = match userinfo {
            Some(info) => {
                let (user, pass) = info.split_once(':').unwrap_or((info, ""));
                let (host, port) = split_host_port(hostport)?;
                (host, port, Some(percent_decode(user)?), Some(percent_decode(pass)?))
            }
            // host:port:user:pass, the usual proxy-list line.
            None if !from_url && !hostport.starts_with('[') && hostport.matches(':').count() == 3 => {
                let mut parts = hostport.splitn(4, ':');
                let host = parts.next().unwrap_or_default();
                let port = parse_port(parts.next().unwrap_or_default())?;
                let user = parts.next().unwrap_or_default().to_owned();
                let pass = parts.next().unwrap_or_default().to_owned();
                (host.to_owned(), port, Some(user), Some(pass))
            }
            None => {
                let (host, port) = split_host_port(hostport)?;
                (host, port, None, None)
            }
        };
        if username.as_deref() == Some("") {
            if password.as_deref().is_some_and(|p| !p.is_empty()) {
                return Err(bad("The proxy has a password but no username"));
            }
            username = None;
            password = None;
        }
        if let Some(user) = &username {
            if user.len() > 255 {
                return Err(bad("The proxy username is longer than 255 bytes"));
            }
        }
        if let Some(pass) = &password {
            if pass.len() > 255 {
                return Err(bad("The proxy password is longer than 255 bytes"));
            }
        }
        validate_host(&host)?;
        Ok(Self { host, port, username, password })
    }

    /// `host:port`, safe to show and log.
    pub fn redacted(&self) -> String {
        format!("{}:{}", bracket(&self.host), self.port)
    }

    pub fn has_auth(&self) -> bool {
        self.username.is_some()
    }

    /// The canonical `socks5h://` form (credentials percent-encoded). Parsing
    /// it again gives back the same configuration.
    pub fn to_url(&self) -> String {
        let auth = match (&self.username, &self.password) {
            (Some(user), pass) => format!(
                "{}:{}@",
                percent_encode(user),
                percent_encode(pass.as_deref().unwrap_or(""))
            ),
            _ => String::new(),
        };
        format!("socks5h://{auth}{}:{}", bracket(&self.host), self.port)
    }

    fn resolve(&self) -> io::Result<Vec<SocketAddr>> {
        let addresses: Vec<SocketAddr> = (self.host.as_str(), self.port).to_socket_addrs()?.collect();
        if addresses.is_empty() {
            return Err(io::Error::new(io::ErrorKind::NotFound, "the proxy host name did not resolve"));
        }
        Ok(addresses)
    }
}

fn bracket(host: &str) -> String {
    if host.contains(':') { format!("[{host}]") } else { host.to_owned() }
}

fn parse_port(text: &str) -> Result<u16, ProxyError> {
    text.parse::<u16>()
        .ok()
        .filter(|port| *port > 0)
        .ok_or_else(|| bad("The proxy port must be 1-65535"))
}

fn split_host_port(text: &str) -> Result<(String, u16), ProxyError> {
    if let Some(inner) = text.strip_prefix('[') {
        let (host, rest) = inner.split_once(']').ok_or_else(|| bad("The proxy IPv6 address is missing a ]"))?;
        let port = rest.strip_prefix(':').ok_or_else(|| bad("The proxy needs a port (host:port)"))?;
        host.parse::<Ipv6Addr>().map_err(|_| bad("The proxy IPv6 address is invalid"))?;
        return Ok((host.to_owned(), parse_port(port)?));
    }
    let (host, port) = text.rsplit_once(':').ok_or_else(|| bad("The proxy needs a port (host:port)"))?;
    if host.contains(':') {
        return Err(bad("Put IPv6 proxy addresses in brackets, like [2001:db8::1]:1080"));
    }
    Ok((host.to_owned(), parse_port(port)?))
}

fn validate_host(host: &str) -> Result<(), ProxyError> {
    if host.parse::<IpAddr>().is_ok() {
        return Ok(());
    }
    let valid = !host.is_empty()
        && host.len() <= 253
        && host.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= 63
                && label.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });
    if valid { Ok(()) } else { Err(bad("The proxy host name is invalid")) }
}

fn percent_decode(text: &str) -> Result<String, ProxyError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let hex = text.get(index + 1..index + 3).ok_or_else(|| bad("The proxy credentials have a broken %-escape"))?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| bad("The proxy credentials have a broken %-escape"))?);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| bad("The proxy credentials are not valid text"))
}

fn percent_encode(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for byte in text.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

// ---------- process-wide proxy ----------

static PROCESS_PROXY: OnceLock<Result<Option<ProxyConfig>, String>> = OnceLock::new();

/// This process's proxy, read once from `ROVE_PROXY` unless a CLI already
/// called [`set_process_proxy`]. An unreadable or invalid value is an error,
/// never "no proxy".
pub fn process_proxy() -> Result<Option<&'static ProxyConfig>, String> {
    let value = PROCESS_PROXY.get_or_init(|| match std::env::var(PROXY_ENV) {
        Ok(value) if value.trim().is_empty() => Ok(None),
        Ok(value) => ProxyConfig::parse(&value)
            .map(Some)
            .map_err(|e| format!("{PROXY_ENV} is invalid: {e}")),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(_)) => Err(format!("{PROXY_ENV} is not valid text")),
    });
    match value {
        Ok(proxy) => Ok(proxy.as_ref()),
        Err(error) => Err(error.clone()),
    }
}

/// Fix this process's proxy before any connection is made. Fails if the
/// proxy was already decided (read or set) earlier.
pub fn set_process_proxy(proxy: Option<ProxyConfig>) -> Result<(), String> {
    PROCESS_PROXY
        .set(Ok(proxy))
        .map_err(|_| "The proxy was already chosen for this process".to_owned())
}

// ---------- wire format ----------

/// Where the proxy should connect or send. Domain names are resolved by the
/// proxy, not locally.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    Addr(SocketAddr),
    Domain(String, u16),
}

impl Target {
    /// An IP literal (optionally bracketed) becomes an address; anything else
    /// stays a name for the proxy to resolve.
    pub fn host(host: &str, port: u16) -> Self {
        let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        match bare.parse::<IpAddr>() {
            Ok(ip) => Self::Addr(SocketAddr::new(ip, port)),
            Err(_) => Self::Domain(bare.to_owned(), port),
        }
    }
}

impl fmt::Display for Target {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Addr(addr) => write!(f, "{addr}"),
            Self::Domain(host, port) => write!(f, "{host}:{port}"),
        }
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message.to_owned())
}

fn encode_target(out: &mut Vec<u8>, target: &Target) -> io::Result<()> {
    match target {
        Target::Addr(SocketAddr::V4(addr)) => {
            out.push(ATYP_V4);
            out.extend_from_slice(&addr.ip().octets());
            out.extend_from_slice(&addr.port().to_be_bytes());
        }
        Target::Addr(SocketAddr::V6(addr)) => {
            out.push(ATYP_V6);
            out.extend_from_slice(&addr.ip().octets());
            out.extend_from_slice(&addr.port().to_be_bytes());
        }
        Target::Domain(host, port) => {
            if host.is_empty() || host.len() > 255 {
                return Err(io::Error::new(io::ErrorKind::InvalidInput, "host name must be 1-255 bytes"));
            }
            out.push(ATYP_DOMAIN);
            out.push(host.len() as u8);
            out.extend_from_slice(host.as_bytes());
            out.extend_from_slice(&port.to_be_bytes());
        }
    }
    Ok(())
}

/// Parse an ATYP-prefixed address from the front of `bytes`; returns the
/// target and how many bytes it used.
fn decode_target(bytes: &[u8]) -> io::Result<(Target, usize)> {
    let truncated = || invalid("truncated SOCKS5 address");
    match *bytes.first().ok_or_else(truncated)? {
        ATYP_V4 => {
            let b = bytes.get(1..7).ok_or_else(truncated)?;
            let ip = Ipv4Addr::new(b[0], b[1], b[2], b[3]);
            Ok((Target::Addr(SocketAddr::new(ip.into(), u16::from_be_bytes([b[4], b[5]]))), 7))
        }
        ATYP_V6 => {
            let b = bytes.get(1..19).ok_or_else(truncated)?;
            let mut octets = [0u8; 16];
            octets.copy_from_slice(&b[..16]);
            let port = u16::from_be_bytes([b[16], b[17]]);
            Ok((Target::Addr(SocketAddr::new(Ipv6Addr::from(octets).into(), port)), 19))
        }
        ATYP_DOMAIN => {
            let length = *bytes.get(1).ok_or_else(truncated)? as usize;
            let name = bytes.get(2..2 + length).ok_or_else(truncated)?;
            let port = bytes.get(2 + length..4 + length).ok_or_else(truncated)?;
            let host = String::from_utf8(name.to_vec()).map_err(|_| invalid("SOCKS5 host name is not text"))?;
            Ok((Target::Domain(host, u16::from_be_bytes([port[0], port[1]])), 4 + length))
        }
        _ => Err(invalid("unknown SOCKS5 address type")),
    }
}

fn read_target(stream: &mut impl Read) -> io::Result<Target> {
    let mut atyp = [0u8; 1];
    stream.read_exact(&mut atyp)?;
    let rest = match atyp[0] {
        ATYP_V4 => 6,
        ATYP_V6 => 18,
        ATYP_DOMAIN => {
            let mut length = [0u8; 1];
            stream.read_exact(&mut length)?;
            let mut buf = vec![ATYP_DOMAIN, length[0]];
            buf.resize(2 + length[0] as usize + 2, 0);
            stream.read_exact(&mut buf[2..])?;
            return decode_target(&buf).map(|(target, _)| target);
        }
        _ => return Err(invalid("unknown SOCKS5 address type")),
    };
    let mut buf = vec![0u8; 1 + rest];
    buf[0] = atyp[0];
    stream.read_exact(&mut buf[1..])?;
    decode_target(&buf).map(|(target, _)| target)
}

fn reply_error(code: u8) -> io::Error {
    let (kind, message) = match code {
        1 => (io::ErrorKind::Other, "the proxy failed"),
        2 => (io::ErrorKind::PermissionDenied, "the proxy's rules refused this connection"),
        3 => (io::ErrorKind::Other, "the proxy says the network is unreachable"),
        4 => (io::ErrorKind::Other, "the proxy says the host is unreachable"),
        5 => (io::ErrorKind::ConnectionRefused, "the destination refused the proxy's connection"),
        6 => (io::ErrorKind::TimedOut, "the proxy's connection timed out"),
        7 => (io::ErrorKind::Unsupported, "the proxy does not support this (UDP may be disabled on it)"),
        8 => (io::ErrorKind::Unsupported, "the proxy does not support this address type"),
        _ => (io::ErrorKind::Other, "the proxy sent an unknown error"),
    };
    io::Error::new(kind, message)
}

/// Run the SOCKS5 greeting, optional login and one command on `stream`.
/// Returns the address the proxy reports as bound (BND.ADDR / BND.PORT).
pub fn handshake<S: Read + Write>(stream: &mut S, proxy: &ProxyConfig, command: u8, target: &Target) -> io::Result<Target> {
    let greeting: &[u8] = if proxy.has_auth() {
        &[VERSION, 2, METHOD_NONE, METHOD_USERPASS]
    } else {
        &[VERSION, 1, METHOD_NONE]
    };
    stream.write_all(greeting)?;
    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice)?;
    if choice[0] != VERSION {
        return Err(invalid("that address is not a SOCKS5 proxy"));
    }
    match choice[1] {
        METHOD_NONE => {}
        METHOD_USERPASS if proxy.has_auth() => {
            let user = proxy.username.as_deref().unwrap_or_default().as_bytes();
            let pass = proxy.password.as_deref().unwrap_or_default().as_bytes();
            let mut login = Vec::with_capacity(3 + user.len() + pass.len());
            login.extend_from_slice(&[1, user.len() as u8]);
            login.extend_from_slice(user);
            login.push(pass.len() as u8);
            login.extend_from_slice(pass);
            stream.write_all(&login)?;
            let mut status = [0u8; 2];
            stream.read_exact(&mut status)?;
            if status[1] != 0 {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the proxy rejected the username or password"));
            }
        }
        METHOD_USERPASS => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the proxy needs a username and password"));
        }
        METHOD_REFUSED if !proxy.has_auth() => {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the proxy needs a username and password"));
        }
        _ => return Err(io::Error::new(io::ErrorKind::PermissionDenied, "the proxy refused every sign-in method")),
    }
    let mut request = vec![VERSION, command, 0];
    encode_target(&mut request, target)?;
    stream.write_all(&request)?;
    let mut head = [0u8; 3];
    stream.read_exact(&mut head)?;
    if head[0] != VERSION {
        return Err(invalid("the proxy sent a malformed reply"));
    }
    if head[1] != 0 {
        return Err(reply_error(head[1]));
    }
    read_target(stream)
}

/// Wrap one datagram for the proxy's UDP relay (RFC 1928 §7).
pub fn wrap_udp(destination: SocketAddr, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(22 + payload.len());
    out.extend_from_slice(&[0, 0, 0]);
    // A socket address always encodes.
    let _ = encode_target(&mut out, &Target::Addr(destination));
    out.extend_from_slice(payload);
    out
}

/// Split a datagram from the proxy's relay into its source and payload.
/// Fragments are refused: no proxy fragments in practice and reassembly would
/// be unbounded state; they're dropped like ordinary UDP loss.
pub fn unwrap_udp(datagram: &[u8]) -> io::Result<(Target, &[u8])> {
    if datagram.len() < 4 {
        return Err(invalid("truncated SOCKS5 datagram"));
    }
    if datagram[2] != 0 {
        return Err(invalid("fragmented SOCKS5 datagrams are not supported"));
    }
    let (source, used) = decode_target(&datagram[3..])?;
    Ok((source, &datagram[3 + used..]))
}

// ---------- connections ----------

fn dial_proxy(proxy: &ProxyConfig, deadline: Instant) -> io::Result<TcpStream> {
    let mut last = None;
    for address in proxy.resolve()? {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        match TcpStream::connect_timeout(&address, remaining) {
            Ok(stream) => return Ok(stream),
            Err(error) => last = Some(error),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "timed out reaching the proxy")))
}

fn with_deadline<T>(stream: &TcpStream, deadline: Instant, f: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    let remaining = deadline.saturating_duration_since(Instant::now()).max(Duration::from_millis(1));
    stream.set_read_timeout(Some(remaining))?;
    stream.set_write_timeout(Some(remaining))?;
    let result = f();
    stream.set_read_timeout(None)?;
    stream.set_write_timeout(None)?;
    result
}

/// Open a TCP connection to `target` through the proxy. `timeout` covers
/// reaching the proxy and its handshake; the returned stream has no timeouts.
pub fn connect(proxy: &ProxyConfig, target: &Target, timeout: Duration) -> io::Result<TcpStream> {
    let deadline = Instant::now() + timeout;
    let stream = dial_proxy(proxy, deadline)?;
    let mut handshake_stream = stream.try_clone()?;
    with_deadline(&stream, deadline, || handshake(&mut handshake_stream, proxy, CMD_CONNECT, target))?;
    stream.set_nodelay(true)?;
    // From here on, bytes go straight to (and come from) the destination.
    Ok(stream)
}

/// A UDP association: datagrams wrapped with [`wrap_udp`] and sent to
/// [`UdpAssociation::relay`] leave from the proxy. The proxy ends the
/// association when this value (its control connection) is dropped.
pub struct UdpAssociation {
    relay: SocketAddr,
    _control: TcpStream,
}

impl fmt::Debug for UdpAssociation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UdpAssociation").field("relay", &self.relay).finish_non_exhaustive()
    }
}

impl UdpAssociation {
    pub fn relay(&self) -> SocketAddr {
        self.relay
    }
}

/// Ask the proxy to relay UDP. Many proxies (most residential ones) only do
/// TCP; they answer with "command not supported" and this returns an error.
pub fn udp_associate(proxy: &ProxyConfig, timeout: Duration) -> io::Result<UdpAssociation> {
    let deadline = Instant::now() + timeout;
    let control = dial_proxy(proxy, deadline)?;
    let mut handshake_stream = control.try_clone()?;
    // 0.0.0.0:0: we don't know our public source address in advance (NAT).
    let any = Target::Addr(SocketAddr::new(Ipv4Addr::UNSPECIFIED.into(), 0));
    let bound = with_deadline(&control, deadline, || handshake(&mut handshake_stream, proxy, CMD_UDP_ASSOCIATE, &any))?;
    let relay = match bound {
        // "Send to the address you reached me on."
        Target::Addr(addr) if addr.ip().is_unspecified() => SocketAddr::new(control.peer_addr()?.ip(), addr.port()),
        Target::Addr(addr) => addr,
        Target::Domain(host, port) => (host.as_str(), port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| invalid("the proxy's UDP relay name did not resolve"))?,
    };
    if relay.port() == 0 {
        return Err(invalid("the proxy did not give a UDP relay port"));
    }
    Ok(UdpAssociation { relay, _control: control })
}

// ---------- local HTTP CONNECT bridge ----------

/// A loopback HTTP CONNECT proxy that tunnels through a SOCKS5 proxy. HTTP
/// clients that only speak HTTP proxies (ureq without extra features,
/// reqwest without `socks`) use it via [`ConnectBridge::proxy_url`]. TLS
/// stays end to end; the bridge only sees the CONNECT line.
///
/// It listens on 127.0.0.1 and requires a random per-bridge password, so
/// other local programs can't borrow it. Only `CONNECT` is accepted: plain
/// `http://` requests through it are refused (fail closed), not sent direct.
pub struct ConnectBridge {
    addr: SocketAddr,
    secret: String,
}

impl fmt::Debug for ConnectBridge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConnectBridge").field("addr", &self.addr).finish_non_exhaustive()
    }
}

impl ConnectBridge {
    /// Start the bridge; it runs for the rest of the process.
    pub fn start(upstream: ProxyConfig) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let addr = listener.local_addr()?;
        let secret = random_hex();
        let expected = Arc::new(base64(format!("rove:{secret}").as_bytes()));
        let upstream = Arc::new(upstream);
        thread::Builder::new().name("rove-proxy-bridge".into()).spawn(move || {
            for stream in listener.incoming().flatten() {
                let upstream = upstream.clone();
                let expected = expected.clone();
                let _ = thread::Builder::new()
                    .name("rove-proxy-tunnel".into())
                    .spawn(move || bridge_one(stream, &upstream, &expected));
            }
        })?;
        Ok(Self { addr, secret })
    }

    /// `http://rove:<secret>@127.0.0.1:<port>`, for an HTTP client's proxy setting.
    pub fn proxy_url(&self) -> String {
        format!("http://rove:{}@{}", self.secret, self.addr)
    }

    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }
}

fn random_hex() -> String {
    // RandomState keys come from the OS's random source.
    let mut out = String::new();
    for salt in 0..2u64 {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(salt);
        hasher.write_u128(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or_default(),
        );
        out.push_str(&format!("{:016x}", hasher.finish()));
    }
    out
}

fn base64(bytes: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16 | (*chunk.get(1).unwrap_or(&0) as u32) << 8 | *chunk.get(2).unwrap_or(&0) as u32;
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(TABLE[(n >> (18 - 6 * index) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

fn respond(stream: &mut TcpStream, status: &str, extra: &str) {
    let _ = stream.write_all(format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\nConnection: close\r\n\r\n").as_bytes());
    let _ = stream.flush();
}

/// Read up to the end of the request head; returns (head, bytes after it).
fn read_head(stream: &mut TcpStream) -> io::Result<(String, Vec<u8>)> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let n = stream.read(&mut chunk)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "closed before the request"));
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rest = buf.split_off(end + 4);
            let head = String::from_utf8(buf).map_err(|_| invalid("request head is not text"))?;
            return Ok((head, rest));
        }
        if buf.len() > MAX_REQUEST_HEAD {
            return Err(invalid("request head too large"));
        }
    }
}

fn authorised(head: &str, expected: &str) -> bool {
    head.lines().skip(1).any(|line| {
        let Some((name, value)) = line.split_once(':') else { return false };
        if !name.trim().eq_ignore_ascii_case("proxy-authorization") {
            return false;
        }
        let mut parts = value.trim().splitn(2, ' ');
        let scheme = parts.next().unwrap_or_default();
        let token = parts.next().unwrap_or_default().trim();
        scheme.eq_ignore_ascii_case("basic") && constant_time_eq(token.as_bytes(), expected.as_bytes())
    })
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn connect_target(authority: &str) -> Option<Target> {
    let (host, port) = if let Some(inner) = authority.strip_prefix('[') {
        let (host, rest) = inner.split_once(']')?;
        (host, rest.strip_prefix(':')?)
    } else {
        authority.rsplit_once(':')?
    };
    let port = port.parse::<u16>().ok().filter(|p| *p > 0)?;
    if host.is_empty() || host.len() > 255 {
        return None;
    }
    Some(Target::host(host, port))
}

fn bridge_one(mut client: TcpStream, upstream: &ProxyConfig, expected: &str) {
    let _ = client.set_read_timeout(Some(HANDSHAKE_TIMEOUT));
    let Ok((head, early)) = read_head(&mut client) else { return };
    let mut request = head.lines().next().unwrap_or_default().split(' ');
    let (method, authority) = (request.next().unwrap_or_default(), request.next().unwrap_or_default());
    if !authorised(&head, expected) {
        return respond(&mut client, "407 Proxy Authentication Required", "Proxy-Authenticate: Basic realm=\"rove\"\r\n");
    }
    if method != "CONNECT" {
        // Plain http:// through the bridge is refused rather than sent direct.
        return respond(&mut client, "405 Method Not Allowed", "");
    }
    let Some(target) = connect_target(authority) else {
        return respond(&mut client, "400 Bad Request", "");
    };
    let mut server = match connect(upstream, &target, HANDSHAKE_TIMEOUT) {
        Ok(server) => server,
        Err(_) => return respond(&mut client, "502 Bad Gateway", ""),
    };
    if client.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").is_err()
        || (!early.is_empty() && server.write_all(&early).is_err())
    {
        return;
    }
    let _ = client.set_read_timeout(None);
    splice(client, server);
}

/// Copy both directions until each side finishes.
fn splice(a: TcpStream, b: TcpStream) {
    let (Ok(mut a_read), Ok(mut b_write)) = (a.try_clone(), b.try_clone()) else { return };
    let upload = thread::spawn(move || {
        let _ = io::copy(&mut a_read, &mut b_write);
        let _ = b_write.shutdown(Shutdown::Write);
    });
    let (mut b_read, mut a_write) = (b, a);
    let _ = io::copy(&mut b_read, &mut a_write);
    let _ = a_write.shutdown(Shutdown::Write);
    let _ = upload.join();
}

// ---------- tests ----------

/// A small in-process SOCKS5 server for tests (CONNECT and UDP ASSOCIATE).
#[cfg(test)]
#[allow(dead_code)]
pub(crate) mod fake {
    use super::*;
    use std::{
        net::UdpSocket,
        sync::{atomic::{AtomicBool, Ordering}, Mutex},
    };

    pub struct FakeSocks {
        pub addr: SocketAddr,
        /// Every (command, target) the server was asked for.
        pub seen: Arc<Mutex<Vec<(u8, Target)>>>,
    }

    pub struct Options {
        pub login: Option<(String, String)>,
        pub udp: bool,
    }

    pub fn start(options: Options) -> FakeSocks {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        let options = Arc::new(options);
        thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let (log, options) = (log.clone(), options.clone());
                thread::spawn(move || {
                    let _ = serve(stream, &options, &log);
                });
            }
        });
        FakeSocks { addr, seen }
    }

    fn serve(mut stream: TcpStream, options: &Options, log: &Mutex<Vec<(u8, Target)>>) -> io::Result<()> {
        let mut head = [0u8; 2];
        stream.read_exact(&mut head)?;
        let mut methods = vec![0u8; head[1] as usize];
        stream.read_exact(&mut methods)?;
        match &options.login {
            Some((user, pass)) => {
                if !methods.contains(&METHOD_USERPASS) {
                    return stream.write_all(&[VERSION, METHOD_REFUSED]);
                }
                stream.write_all(&[VERSION, METHOD_USERPASS])?;
                let mut ver_len = [0u8; 2];
                stream.read_exact(&mut ver_len)?;
                let mut got_user = vec![0u8; ver_len[1] as usize];
                stream.read_exact(&mut got_user)?;
                let mut plen = [0u8; 1];
                stream.read_exact(&mut plen)?;
                let mut got_pass = vec![0u8; plen[0] as usize];
                stream.read_exact(&mut got_pass)?;
                let ok = got_user == user.as_bytes() && got_pass == pass.as_bytes();
                stream.write_all(&[1, if ok { 0 } else { 1 }])?;
                if !ok {
                    return Ok(());
                }
            }
            None => stream.write_all(&[VERSION, METHOD_NONE])?,
        }
        let mut request = [0u8; 3];
        stream.read_exact(&mut request)?;
        let target = read_target(&mut stream)?;
        log.lock().unwrap().push((request[1], target.clone()));
        match request[1] {
            CMD_CONNECT => {
                let addresses: Vec<SocketAddr> = match &target {
                    Target::Addr(addr) => vec![*addr],
                    // "localhost" may list ::1 first while the test server is on 127.0.0.1.
                    Target::Domain(host, port) => (host.as_str(), *port).to_socket_addrs()?.collect(),
                };
                let Ok(server) = TcpStream::connect(&addresses[..]) else {
                    return stream.write_all(&[VERSION, 5, 0, ATYP_V4, 0, 0, 0, 0, 0, 0]);
                };
                stream.write_all(&[VERSION, 0, 0, ATYP_V4, 0, 0, 0, 0, 0, 0])?;
                splice(stream, server);
                Ok(())
            }
            CMD_UDP_ASSOCIATE if options.udp => {
                let relay = UdpSocket::bind("127.0.0.1:0")?;
                let port = relay.local_addr()?.port().to_be_bytes();
                // Answer 0.0.0.0 so the client must use the proxy's own address.
                stream.write_all(&[VERSION, 0, 0, ATYP_V4, 0, 0, 0, 0, port[0], port[1]])?;
                let open = Arc::new(AtomicBool::new(true));
                let flag = open.clone();
                let relay_thread = thread::spawn(move || relay_loop(relay, &flag));
                // The association lasts as long as the control connection.
                let mut sink = [0u8; 64];
                while matches!(stream.read(&mut sink), Ok(n) if n > 0) {}
                open.store(false, Ordering::Relaxed);
                let _ = relay_thread.join();
                Ok(())
            }
            _ => stream.write_all(&[VERSION, 7, 0, ATYP_V4, 0, 0, 0, 0, 0, 0]),
        }
    }

    fn relay_loop(relay: UdpSocket, open: &AtomicBool) {
        relay.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let mut client = None;
        let mut buf = vec![0u8; 70_000];
        while open.load(Ordering::Relaxed) {
            let Ok((n, source)) = relay.recv_from(&mut buf) else { continue };
            if client.is_none() || client == Some(source) {
                let Ok((Target::Addr(destination), payload)) = unwrap_udp(&buf[..n]) else { continue };
                client = Some(source);
                let _ = relay.send_to(payload, destination);
            } else if let Some(client) = client {
                let _ = relay.send_to(&wrap_udp(source, &buf[..n]), client);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::UdpSocket;

    fn proxy(addr: SocketAddr, login: Option<(&str, &str)>) -> ProxyConfig {
        ProxyConfig {
            host: addr.ip().to_string(),
            port: addr.port(),
            username: login.map(|(u, _)| u.to_owned()),
            password: login.map(|(_, p)| p.to_owned()),
        }
    }

    fn echo_server() -> SocketAddr {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                thread::spawn(move || {
                    let mut reader = stream.try_clone().unwrap();
                    let _ = io::copy(&mut reader, &mut stream);
                });
            }
        });
        addr
    }

    #[test]
    fn parses_every_common_proxy_shape() {
        let plain = ProxyConfig { host: "proxy.example.com".into(), port: 1080, username: None, password: None };
        let login = ProxyConfig { username: Some("user".into()), password: Some("p@ss:word".into()), ..plain.clone() };
        assert_eq!(ProxyConfig::parse("proxy.example.com:1080").unwrap(), plain);
        assert_eq!(ProxyConfig::parse(" socks5://proxy.example.com:1080/ ").unwrap(), plain);
        assert_eq!(ProxyConfig::parse("SOCKS5H://proxy.example.com:1080").unwrap(), plain);
        assert_eq!(ProxyConfig::parse("socks5://user:p%40ss%3Aword@proxy.example.com:1080").unwrap(), login);
        assert_eq!(ProxyConfig::parse("user:p%40ss%3Aword@proxy.example.com:1080").unwrap(), login);
        let list_line = ProxyConfig::parse("proxy.example.com:1080:user:secret").unwrap();
        assert_eq!((list_line.username.as_deref(), list_line.password.as_deref()), (Some("user"), Some("secret")));
        let v6 = ProxyConfig::parse("socks5://[2001:db8::1]:9050").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("2001:db8::1", 9050));
        assert_eq!(v6.redacted(), "[2001:db8::1]:9050");
    }

    #[test]
    fn rejects_what_is_not_a_socks5_proxy() {
        for raw in [
            "", "   ", "http://proxy:8080", "socks4://proxy:1080", "proxy", "proxy:0", "proxy:70000",
            "proxy:port", "2001:db8::1:1080", "pro xy:1080", "socks5://proxy:1080/path", "bad_%zz@proxy:1080",
            ":secret@proxy:1080", "-bad..host:1080",
        ] {
            assert!(ProxyConfig::parse(raw).is_err(), "{raw:?} should be rejected");
        }
        let long = format!("{}:x@proxy:1080", "u".repeat(256));
        assert!(ProxyConfig::parse(&long).is_err());
    }

    #[test]
    fn never_shows_the_password() {
        let config = ProxyConfig::parse("socks5://alice:hunter2@10.0.0.1:1080").unwrap();
        assert!(!format!("{config:?}").contains("hunter2"));
        assert!(!config.redacted().contains("hunter2"));
        assert_eq!(config.redacted(), "10.0.0.1:1080");
    }

    #[test]
    fn canonical_url_round_trips() {
        for raw in ["alice:p@ss w%3Ard@host.example:1", "host.example:1080", "[::1]:1080"] {
            let raw = raw.replace(' ', "%20");
            let config = ProxyConfig::parse(&raw).unwrap();
            assert_eq!(ProxyConfig::parse(&config.to_url()).unwrap(), config);
        }
    }

    #[test]
    fn targets_keep_names_for_the_proxy_to_resolve() {
        assert_eq!(Target::host("users.roblox.com", 443), Target::Domain("users.roblox.com".into(), 443));
        assert_eq!(Target::host("[::1]", 80), Target::Addr("[::1]:80".parse().unwrap()));
        let mut bytes = Vec::new();
        encode_target(&mut bytes, &Target::Domain("ab".into(), 443)).unwrap();
        assert_eq!(bytes, [ATYP_DOMAIN, 2, b'a', b'b', 1, 187]);
        bytes.clear();
        encode_target(&mut bytes, &Target::Addr("1.2.3.4:5".parse().unwrap())).unwrap();
        assert_eq!(bytes, [ATYP_V4, 1, 2, 3, 4, 0, 5]);
        assert!(encode_target(&mut bytes, &Target::Domain("x".repeat(256), 1)).is_err());
    }

    #[test]
    fn udp_header_round_trips_and_refuses_fragments() {
        let v4: SocketAddr = "128.116.1.2:50000".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::7]:443".parse().unwrap();
        for destination in [v4, v6] {
            let wrapped = wrap_udp(destination, b"quic");
            let (source, payload) = unwrap_udp(&wrapped).unwrap();
            assert_eq!((source, payload), (Target::Addr(destination), &b"quic"[..]));
        }
        let mut fragment = wrap_udp(v4, b"x");
        fragment[2] = 1;
        assert!(unwrap_udp(&fragment).is_err());
        assert!(unwrap_udp(&[0, 0, 0]).is_err());
        assert!(unwrap_udp(&[0, 0, 0, ATYP_V4, 1, 2]).is_err());
    }

    /// Scripted peer: reads go to `input`, writes are collected.
    struct Scripted {
        input: io::Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl Read for Scripted {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl Write for Scripted {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }
    fn scripted(reply: &[u8]) -> Scripted {
        Scripted { input: io::Cursor::new(reply.to_vec()), output: Vec::new() }
    }

    #[test]
    fn handshake_sends_login_then_command() {
        let config = proxy("127.0.0.1:1".parse().unwrap(), Some(("u", "pw")));
        let mut peer = scripted(&[5, 2, 1, 0, 5, 0, 0, 1, 9, 9, 9, 9, 0, 80]);
        let bound = handshake(&mut peer, &config, CMD_CONNECT, &Target::Domain("a.b".into(), 443)).unwrap();
        assert_eq!(bound, Target::Addr("9.9.9.9:80".parse().unwrap()));
        assert_eq!(
            peer.output,
            [&[5, 2, 0, 2][..], &[1, 1, b'u', 2, b'p', b'w'], &[5, 1, 0, 3, 3, b'a', b'.', b'b', 1, 187]].concat()
        );
    }

    #[test]
    fn handshake_reports_proxy_refusals_clearly() {
        let open = proxy("127.0.0.1:1".parse().unwrap(), None);
        let login = proxy("127.0.0.1:1".parse().unwrap(), Some(("u", "bad")));
        let target = Target::Addr("1.1.1.1:443".parse().unwrap());
        let cases: [(&ProxyConfig, &[u8], &str); 5] = [
            (&login, &[5, 2, 1, 1], "username or password"),
            (&open, &[5, 2], "needs a username"),
            (&open, &[5, 0xFF], "needs a username"),
            (&open, &[5, 0, 5, 7, 0], "UDP may be disabled"),
            (&open, &[4, 0], "not a SOCKS5 proxy"),
        ];
        for (config, reply, expected) in cases {
            let error = handshake(&mut scripted(reply), config, CMD_CONNECT, &target).unwrap_err();
            assert!(error.to_string().contains(expected), "{error} should mention {expected:?}");
        }
    }

    #[test]
    fn connect_tunnels_tcp_and_lets_the_proxy_resolve_names() {
        let echo = echo_server();
        let server = fake::start(fake::Options { login: Some(("u".into(), "pw".into())), udp: false });
        let config = proxy(server.addr, Some(("u", "pw")));
        let mut stream = connect(&config, &Target::Domain("localhost".into(), echo.port()), HANDSHAKE_TIMEOUT).unwrap();
        stream.write_all(b"ping").unwrap();
        let mut reply = [0u8; 4];
        stream.read_exact(&mut reply).unwrap();
        assert_eq!(&reply, b"ping");
        assert_eq!(server.seen.lock().unwrap()[0], (CMD_CONNECT, Target::Domain("localhost".into(), echo.port())));
    }

    #[test]
    fn connect_fails_closed_on_a_wrong_password() {
        let server = fake::start(fake::Options { login: Some(("u".into(), "pw".into())), udp: false });
        let config = proxy(server.addr, Some(("u", "nope")));
        let target = Target::Addr("127.0.0.1:9".parse().unwrap());
        assert_eq!(connect(&config, &target, HANDSHAKE_TIMEOUT).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
    }

    #[test]
    fn udp_association_relays_datagrams_both_ways() {
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let echo_addr = echo.local_addr().unwrap();
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while let Ok((n, from)) = echo.recv_from(&mut buf) {
                let _ = echo.send_to(&buf[..n], from);
            }
        });
        let server = fake::start(fake::Options { login: None, udp: true });
        let association = udp_associate(&proxy(server.addr, None), HANDSHAKE_TIMEOUT).unwrap();
        // The fake answered 0.0.0.0; the relay must be the proxy's own address.
        assert_eq!(association.relay().ip(), server.addr.ip());
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        socket.send_to(&wrap_udp(echo_addr, b"datagram"), association.relay()).unwrap();
        let mut buf = [0u8; 2048];
        let (n, from) = socket.recv_from(&mut buf).unwrap();
        assert_eq!(from, association.relay());
        let (source, payload) = unwrap_udp(&buf[..n]).unwrap();
        assert_eq!((source, payload), (Target::Addr(echo_addr), &b"datagram"[..]));
    }

    #[test]
    fn udp_association_errors_when_the_proxy_is_tcp_only() {
        let server = fake::start(fake::Options { login: None, udp: false });
        let error = udp_associate(&proxy(server.addr, None), HANDSHAKE_TIMEOUT).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    }

    fn bridge_request(bridge: &ConnectBridge, head: &str) -> (TcpStream, String) {
        let mut stream = TcpStream::connect(bridge.local_addr()).unwrap();
        stream.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        stream.write_all(head.as_bytes()).unwrap();
        let mut reply = Vec::new();
        let mut byte = [0u8; 1];
        while !reply.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap() == 1 {
            reply.push(byte[0]);
        }
        (stream, String::from_utf8(reply).unwrap())
    }

    #[test]
    fn bridge_tunnels_authorised_connect_requests() {
        let echo = echo_server();
        let server = fake::start(fake::Options { login: None, udp: false });
        let bridge = ConnectBridge::start(proxy(server.addr, None)).unwrap();
        let url = bridge.proxy_url();
        let secret = url.trim_start_matches("http://rove:").split('@').next().unwrap();
        let auth = base64(format!("rove:{secret}").as_bytes());
        let (mut stream, reply) = bridge_request(
            &bridge,
            &format!("CONNECT localhost:{} HTTP/1.1\r\nHost: x\r\nProxy-Authorization: basic {auth}\r\n\r\n", echo.port()),
        );
        assert!(reply.starts_with("HTTP/1.1 200"), "{reply}");
        stream.write_all(b"tls bytes").unwrap();
        let mut back = [0u8; 9];
        stream.read_exact(&mut back).unwrap();
        assert_eq!(&back, b"tls bytes");
        assert_eq!(server.seen.lock().unwrap()[0].1, Target::Domain("localhost".into(), echo.port()));
    }

    #[test]
    fn bridge_refuses_strangers_and_plain_http() {
        let server = fake::start(fake::Options { login: None, udp: false });
        let bridge = ConnectBridge::start(proxy(server.addr, None)).unwrap();
        let (_, reply) = bridge_request(&bridge, "CONNECT example.com:443 HTTP/1.1\r\n\r\n");
        assert!(reply.starts_with("HTTP/1.1 407"), "{reply}");
        let wrong = base64(b"rove:guess");
        let (_, reply) = bridge_request(&bridge, &format!("CONNECT example.com:443 HTTP/1.1\r\nProxy-Authorization: Basic {wrong}\r\n\r\n"));
        assert!(reply.starts_with("HTTP/1.1 407"), "{reply}");
        let secret = bridge.proxy_url().trim_start_matches("http://rove:").split('@').next().unwrap().to_owned();
        let auth = base64(format!("rove:{secret}").as_bytes());
        let (_, reply) = bridge_request(&bridge, &format!("GET http://example.com/ HTTP/1.1\r\nProxy-Authorization: Basic {auth}\r\n\r\n"));
        assert!(reply.starts_with("HTTP/1.1 405"), "{reply}");
        assert!(server.seen.lock().unwrap().is_empty(), "nothing may reach the upstream proxy");
    }

    #[test]
    fn base64_matches_rfc_4648_vectors() {
        for (plain, encoded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(plain.as_bytes()), encoded);
        }
    }
}
