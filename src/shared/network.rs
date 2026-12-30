//! This file contains helpers for parsing networking syscalls.
//!
//! We try and avoid asking the user to decide on raw IPs, since they're subject to change and aren't
//! very informative.
#![allow(
    clippy::cast_possible_truncation,
    reason = "We don't support 32 bit addresses"
)]

use crate::shared::{Set, ThreadMap, ThreadSet, seccomp};
use anyhow::{Result, anyhow, bail};
use nix::{
    libc::{
        self, AF_INET, AF_INET6, NI_NAMEREQD, getnameinfo, in_addr, in6_addr, sockaddr_in,
        sockaddr_in6,
    },
    sys::socket::AddressFamily,
};
use std::{
    ffi::CStr,
    fs::File,
    io::{self, Read, Seek, SeekFrom},
    mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6, ToSocketAddrs, UdpSocket},
    ptr,
    sync::{Arc, LazyLock},
    time::Duration,
};

/// Hostnames learned from intercepted DNS traffic.
/// Multiple hostnames can resolve to the same IP address.
pub static DNS: LazyLock<ThreadMap<IpAddr, Set<String>>> = LazyLock::new(ThreadMap::default);

/// Cap on a single packet read from child memory
pub const MAX_PACKET: usize = 4096;

/// Cap on iovec / mmsghdr array lengths we are willing to walk.
pub const MAX_VECTOR: usize = 64;

/// `x86_64` sizes: msghdr 56, mmsghdr 64, iovec 16.
pub const MSGHDR_SIZE: usize = 56;
pub const MMSGHDR_SIZE: usize = 64;
pub const IOVEC_SIZE: usize = 16;

/// Maximum DNS wire name length in encoded form.
const MAX_NAME: usize = 254;

/// Cache of resolved hostnames to IP addresses.
static RESOLVED: LazyLock<ThreadMap<String, Set<IpAddr>>> = LazyLock::new(ThreadMap::default);

/// Resolver addresses observed from intercepted DNS traffic (port 53).
/// Used to query the same resolver the child uses, ensuring identical responses.
pub static RESOLVERS: LazyLock<ThreadSet<IpAddr>> = LazyLock::new(ThreadSet::default);

/// The fields of an msghdr we actually care about.
pub struct MsgHdr {
    pub name_ptr: u64,
    pub name_len: u64,
    pub iov_ptr: u64,
    pub iov_count: usize,
}
impl MsgHdr {
    pub fn new(hdr: &[u8]) -> Result<Option<Self>> {
        if hdr.len() < MSGHDR_SIZE {
            return Ok(None);
        }
        Ok(Some(Self {
            name_ptr: u64::from_ne_bytes(hdr[0..8].try_into()?),
            name_len: u64::from(u32::from_ne_bytes(hdr[8..12].try_into()?)),
            iov_ptr: u64::from_ne_bytes(hdr[16..24].try_into()?),
            iov_count: (u64::from_ne_bytes(hdr[24..32].try_into()?).min(MAX_VECTOR as u64))
                as usize,
        }))
    }
}

pub enum NetworkCall {
    Connect,
    SendTo,
    SendMsg,
    SendMMsg,
}
impl NetworkCall {
    /// Construct a new `NetworkCall`. Returns `None` if the syscall isn't a networking syscall.
    ///
    /// ## Panics
    /// If you're running a weird kernel that doesn't have basic syscalls.
    #[must_use]
    #[allow(
        clippy::unwrap_used,
        reason = "If your kernel doesn't support basic networking syscalls we cannot parse them."
    )]
    pub fn new(call: i32) -> Option<Self> {
        if call == seccomp::get_num("connect").unwrap() {
            Some(Self::Connect)
        } else if call == seccomp::get_num("sendto").unwrap() {
            Some(Self::SendTo)
        } else if call == seccomp::get_num("sendmsg").unwrap() {
            Some(Self::SendMsg)
        } else if call == seccomp::get_num("sendmmsg").unwrap() {
            Some(Self::SendMMsg)
        } else {
            None
        }
    }

    #[must_use]
    pub const fn index(&self) -> Option<usize> {
        match self {
            Self::Connect => Some(1),
            Self::SendTo => Some(4),
            Self::SendMsg | Self::SendMMsg => Some(0),
        }
    }

    pub fn destinations(
        &self,
        pid: u32,
        args: &[u64; 6],
        i: usize,
    ) -> Result<Vec<Option<SocketAddr>>> {
        match self {
            Self::Connect | Self::SendTo => Ok(vec![read_destination(pid, args, i)?]),
            Self::SendMsg => {
                let dest = || -> Result<Option<SocketAddr>> {
                    let hdr_ptr = args[1];
                    if hdr_ptr == 0 {
                        return Ok(None);
                    }
                    let hdr = read_child_mem(pid, hdr_ptr, MSGHDR_SIZE)?;
                    let Some(m) = MsgHdr::new(&hdr)? else {
                        return Ok(None);
                    };
                    if m.name_ptr == 0 || m.name_len == 0 {
                        return Ok(None);
                    }

                    let mut args = [0u64; 6];
                    args[1] = m.name_ptr;
                    args[2] = m.name_len;

                    read_destination(pid, &args, 1)
                };
                Ok(vec![dest()?])
            }
            Self::SendMMsg => {
                let vec_ptr = args[1];
                let count = (args[2].min(MAX_VECTOR as u64)) as usize;

                if vec_ptr == 0 || count == 0 {
                    return Ok(Vec::new());
                }

                let Some(total) = count.checked_mul(MMSGHDR_SIZE) else {
                    anyhow::bail!("sendmmsg vector size overflow");
                };
                let messages = read_child_mem(pid, vec_ptr, total)?;

                let mut destinations = Vec::with_capacity(count);
                for entry in messages.as_chunks::<MMSGHDR_SIZE>().0 {
                    let Some(m) = MsgHdr::new(&entry[..MSGHDR_SIZE])? else {
                        destinations.push(None);
                        continue;
                    };
                    if m.name_ptr == 0 || m.name_len == 0 {
                        destinations.push(None);
                        continue;
                    }
                    let mut dargs = [0u64; 6];
                    dargs[1] = m.name_ptr;
                    dargs[2] = m.name_len;
                    destinations.push(read_destination(pid, &dargs, 1)?);
                }

                Ok(destinations)
            }
        }
    }

    #[must_use]
    pub fn names(&self, pid: u32, args: &[u64; 6]) -> Option<Vec<String>> {
        match self {
            Self::SendTo => {
                let buf_ptr = args[1];
                let len = (args[2].min(MAX_PACKET as u64)) as usize;
                if buf_ptr != 0
                    && len >= 12
                    && let Ok(pkt) = read_child_mem(pid, buf_ptr, len)
                {
                    parse_qname(strip_tcp_prefix(&pkt)).map_or_default(|s| Some(vec![s]))
                } else {
                    None
                }
            }
            Self::SendMsg => {
                let hdr_ptr = args[1];
                if hdr_ptr != 0
                    && let Ok(hdr) = read_child_mem(pid, hdr_ptr, MSGHDR_SIZE)
                    && let Ok(Some(m)) = MsgHdr::new(&hdr)
                    && let Ok(name) = iovec_qname(pid, m.iov_ptr, m.iov_count)
                {
                    name.map_or_default(|s| Some(vec![s]))
                } else {
                    None
                }
            }
            Self::SendMMsg => {
                let vec_ptr = args[1];
                let vlen = (args[2].min(MAX_VECTOR as u64)) as usize;
                if vec_ptr == 0 || vlen == 0 {
                    return Some(Vec::new());
                }
                if let Some(total) = vlen.checked_mul(MMSGHDR_SIZE)
                    && let Ok(vec) = read_child_mem(pid, vec_ptr, total)
                {
                    let mut out = Vec::new();
                    for entry in vec.as_chunks::<MMSGHDR_SIZE>().0 {
                        let Ok(Some(m)) = MsgHdr::new(&entry[..MSGHDR_SIZE]) else {
                            continue;
                        };
                        if m.iov_ptr == 0 || m.iov_count == 0 {
                            continue;
                        }
                        if let Ok(Some(name)) = iovec_qname(pid, m.iov_ptr, m.iov_count) {
                            out.push(name);
                        }
                    }
                    Some(out)
                } else {
                    None
                }
            }
            Self::Connect => None,
        }
    }
}

/// Resolve a hostname to IP addresses and cache the result.
pub fn resolve(hostname: &str) -> Option<Set<IpAddr>> {
    if hostname.is_empty() {
        return None;
    }

    // Check cache first
    if let Some(cached) = RESOLVED.get(hostname) {
        let value = cached.value().clone();
        return Some(value);
    }

    // Try to use observed resolvers first
    let ips = if RESOLVERS.is_empty() {
        let addrs = (hostname, 0).to_socket_addrs().ok()?;
        let ips: Set<IpAddr> = addrs.map(|addr| addr.ip()).collect();
        if ips.is_empty() { None } else { Some(ips) }
    } else {
        let mut ips = Set::default();
        let query = build_dns_query_with_type(hostname, 1)?;

        for resolver in RESOLVERS.iter() {
            let addr = SocketAddr::new(*resolver.key(), 53);
            if let Ok(response) = query_resolver(addr, &query)
                && let Some(resolved) = parse_dns_response(&response)
            {
                ips.extend(resolved);
            }
        }

        if ips.is_empty() { None } else { Some(ips) }
    }?;

    if ips.is_empty() {
        return None;
    }

    // Cache the result
    RESOLVED.insert(hostname.to_owned(), ips.clone());
    Some(ips)
}

/// Resolve a hostname and record the resulting IP mappings in the DNS map, so
/// that later `rdns` lookups for those addresses can recover the hostname.
pub fn learn_hostname(qname: &str) {
    if qname.parse::<IpAddr>().is_ok() {
        return;
    }
    if let Some(ips) = resolve(qname) {
        for ip in ips {
            DNS.entry(ip).or_default().insert(qname.to_owned());
        }
    }
}

/// Build a minimal DNS query for a hostname with an explicit QTYPE.
fn build_dns_query_with_type(hostname: &str, qtype: u16) -> Option<Vec<u8>> {
    let mut query = Vec::with_capacity(64);
    query.extend_from_slice(&[0x00, 0x00]); // ID
    query.extend_from_slice(&[0x01, 0x00]); // Flags: RD=1
    query.extend_from_slice(&[0x00, 0x01]); // QDCOUNT=1
    query.extend_from_slice(&[0x00, 0x00]); // ANCOUNT=0
    query.extend_from_slice(&[0x00, 0x00]); // NSCOUNT=0
    query.extend_from_slice(&[0x00, 0x00]); // ARCOUNT=0

    // QNAME: length-prefixed labels
    for label in hostname.split('.') {
        if label.is_empty() {
            continue;
        }
        if label.len() > 63 {
            return None;
        }
        query.push(label.len() as u8);
        query.extend_from_slice(label.as_bytes());
    }
    query.push(0x00); // Root label
    query.extend_from_slice(&qtype.to_be_bytes()); // QTYPE
    query.extend_from_slice(&[0x00, 0x01]); // QCLASS=IN

    Some(query)
}

/// Build the reverse-DNS name for an IP address (in-addr.arpa / ip6.arpa).
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::reverse_name;
/// use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
///
/// assert_eq!(
///     reverse_name(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))),
///     "1.1.168.192.in-addr.arpa"
/// );
///
/// let v6 = reverse_name(IpAddr::V6("::1".parse::<Ipv6Addr>().unwrap()));
/// assert_eq!(v6.split('.').count(), 34);
/// assert!(v6.starts_with("1."));
/// assert!(v6.ends_with(".ip6.arpa"));
/// ```
#[must_use]
pub fn reverse_name(ip: IpAddr) -> String {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            format!("{}.{}.{}.{}.in-addr.arpa", o[3], o[2], o[1], o[0])
        }
        IpAddr::V6(v6) => {
            format!(
                "{}.ip6.arpa",
                v6.octets()
                    .iter()
                    .flat_map(|b| [*b >> 4, *b & 0xF])
                    .map(|n| format!("{n:x}"))
                    .rev()
                    .collect::<Vec<_>>()
                    .join(".")
            )
        }
    }
}

/// Read a DNS name (with compression-pointer support) from a wire-format buffer.
fn read_dns_name(buf: &[u8], pos: &mut usize) -> Option<String> {
    let mut labels = Vec::new();
    let mut return_pos = None;
    let mut cur = *pos;
    let mut pointers = 0usize;

    loop {
        let len = *buf.get(cur)? as usize;
        if len & 0xC0 == 0xC0 {
            pointers = pointers.saturating_add(1);
            if pointers > 128 {
                return None;
            }
            let second = *buf.get(cur.checked_add(1)?)? as usize;
            let ptr = (len & 0x3F).checked_mul(256)?.checked_add(second)?;
            return_pos.get_or_insert(cur.checked_add(2)?);
            cur = ptr;
        } else if len == 0 {
            cur = cur.checked_add(1)?;
            break;
        } else {
            cur = cur.checked_add(1)?;
            let end = cur.checked_add(len)?;
            labels.push(
                str::from_utf8(buf.get(cur..end)?)
                    .ok()?
                    .to_ascii_lowercase(),
            );
            cur = end;
        }
    }

    *pos = return_pos.unwrap_or(cur);
    if labels.is_empty() {
        None
    } else {
        Some(labels.join("."))
    }
}

/// Parse a DNS response and extract the first PTR record's name.
/// If no PTR record is found, falls back to the SOA RNAME in the authority section.
#[allow(clippy::arithmetic_side_effects)]
fn parse_ptr_response(response: &[u8]) -> Option<String> {
    if response.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([response[6], response[7]]) as usize;
    let nscount = u16::from_be_bytes([response[8], response[9]]) as usize;

    // Skip the question section.
    let mut pos = 12;
    read_dns_name(response, &mut pos)?;
    pos = pos.checked_add(4)?; // QTYPE + QCLASS

    // Try to find a PTR record in the answer section.
    for _ in 0..ancount {
        read_dns_name(response, &mut pos)?;
        if pos.checked_add(10)? > response.len() {
            break;
        }
        let rtype = u16::from_be_bytes([response[pos], response[pos + 1]]);
        let rdlen = u16::from_be_bytes([response[pos + 8], response[pos + 9]]) as usize;
        pos = pos.checked_add(10)?;

        if rtype == 12 {
            let mut name_pos = pos;
            if let Some(name) = read_dns_name(response, &mut name_pos) {
                return Some(name.trim_end_matches('.').to_ascii_lowercase());
            }
        }
        pos = pos.checked_add(rdlen)?;
    }

    // No PTR record found. Fall back to the SOA RNAME in the authority section.
    // This is useful for IPs that don't have a PTR record but are associated with
    // a domain via the SOA record (e.g., Azure IPs).
    for _ in 0..nscount {
        read_dns_name(response, &mut pos)?;
        if pos.checked_add(10)? > response.len() {
            break;
        }
        let rtype = u16::from_be_bytes([response[pos], response[pos + 1]]);
        let rdlen = u16::from_be_bytes([response[pos + 8], response[pos + 9]]) as usize;
        pos = pos.checked_add(10)?;

        if rtype == 6 {
            // SOA record: MNAME RNAME SERIAL REFRESH RETRY EXPIRE MINIMUM
            // Skip MNAME and extract RNAME.
            let mut mname_pos = pos;
            read_dns_name(response, &mut mname_pos)?;
            pos = mname_pos;

            let mut rname_pos = pos;
            if let Some(rname) = read_dns_name(response, &mut rname_pos) {
                return Some(rname.trim_end_matches('.').to_ascii_lowercase());
            }
        }
        pos = pos.checked_add(rdlen)?;
    }

    None
}

/// Cached, connected resolver sockets, keyed by resolver address.
static RESOLVER_SOCKETS: LazyLock<ThreadMap<IpAddr, Arc<UdpSocket>>> =
    LazyLock::new(ThreadMap::default);

/// Send a DNS query to a resolver and return the response.
fn query_resolver(addr: SocketAddr, query: &[u8]) -> Result<Vec<u8>> {
    let socket = {
        let cached = RESOLVER_SOCKETS.entry(addr.ip()).or_try_insert_with(
            || -> io::Result<Arc<UdpSocket>> {
                let socket = UdpSocket::bind("0.0.0.0:0")?;
                socket.set_read_timeout(Some(Duration::from_secs(1)))?;
                socket.connect(addr)?;
                Ok(Arc::new(socket))
            },
        )?;
        Arc::clone(cached.value())
    };
    socket.send(query)?;
    let mut buf = vec![0u8; MAX_PACKET];
    let n = socket.recv(&mut buf)?;
    buf.truncate(n);
    Ok(buf)
}

/// Parse a DNS response and extract A records.
#[allow(clippy::arithmetic_side_effects)]
fn parse_dns_response(response: &[u8]) -> Option<Set<IpAddr>> {
    if response.len() < 12 {
        return None;
    }
    let ancount = u16::from_be_bytes([response[6], response[7]]) as usize;
    if ancount == 0 {
        return None;
    }

    let mut pos = 12;
    loop {
        if pos >= response.len() {
            return None;
        }
        let len = response[pos] as usize;
        pos += 1;
        if len == 0 {
            break;
        }
        if len > 63 || pos + len > response.len() {
            return None;
        }
        pos += len;
    }

    pos += 4;
    let mut ips = Set::default();
    for _ in 0..ancount {
        if pos + 10 > response.len() {
            break;
        }

        // Compressed pointer
        if response[pos] & 0xC0 == 0xC0 {
            pos += 2;
        } else {
            loop {
                if pos >= response.len() {
                    return None;
                }
                let len = response[pos] as usize;
                pos += 1;
                if len == 0 {
                    break;
                }
                if len > 63 {
                    return None;
                }
                pos += len;
            }
        }

        if pos + 10 > response.len() {
            break;
        }

        let rtype = u16::from_be_bytes([response[pos], response[pos + 1]]);
        let rdlen = u16::from_be_bytes([response[pos + 8], response[pos + 9]]) as usize;
        pos += 10;

        if rtype == 1 && rdlen == 4 {
            // A record
            if pos + 4 <= response.len() {
                let ip = Ipv4Addr::new(
                    response[pos],
                    response[pos + 1],
                    response[pos + 2],
                    response[pos + 3],
                );
                ips.insert(IpAddr::V4(ip));
            }
        }

        pos += rdlen;
    }

    if ips.is_empty() { None } else { Some(ips) }
}

/// Wildcard parents of a host or IP address.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::wildcard_parents;
///
/// assert_eq!(
///     wildcard_parents("foo.bar.example.com"),
///     vec![String::from("*.bar.example.com"), String::from("*.example.com")]
/// );
///
/// assert!(wildcard_parents("localhost").is_empty());
/// ```
#[must_use]
pub fn wildcard_parents(host: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = host;
    while let Some((_, tail)) = rest.split_once('.') {
        if tail.contains('.') {
            out.push(format!("*.{tail}"));
        }
        rest = tail;
    }
    out
}

/// Check whether an IP address matches a dotted wildcard pattern.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::ip_wildcard_matches;
/// use std::net::{IpAddr, Ipv4Addr};
///
/// let ip = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1));
/// assert!(ip_wildcard_matches("192.168.*.*", ip));
/// assert!(ip_wildcard_matches("*.*.*.*", ip));
///
/// assert!(!ip_wildcard_matches("10.0.0.*", ip));
/// assert!(!ip_wildcard_matches("192.168.1.0/24", ip));
/// ```
#[must_use]
pub fn ip_wildcard_matches(pattern: &str, ip: IpAddr) -> bool {
    let candidate = ip.to_string();
    let pattern_parts: Vec<_> = pattern.split('.').collect();
    let candidate_parts: Vec<_> = candidate.split('.').collect();
    pattern_parts.len() == candidate_parts.len()
        && pattern_parts
            .iter()
            .zip(candidate_parts.iter())
            .all(|(p, c)| *p == "*" || p == c)
}

/// Check whether a destination port satisfies a rule's port specification.
///
/// The spec may be empty (any port), `*` (any port), a single port, or a
/// `start-end` range. Anything else never matches.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::port_matches;
///
/// assert!(port_matches("", 80));
/// assert!(port_matches("*", 80));
///
/// assert!(port_matches("80", 80));
/// assert!(!port_matches("80", 81));
///
/// assert!(port_matches("8000-8100", 8050));
/// assert!(!port_matches("8000-8100", 8200));
///
/// assert!(!port_matches("not-a-port", 80));
/// ```
#[must_use]
pub fn port_matches(spec: &str, port: u16) -> bool {
    match spec {
        "" | "*" => true,
        spec if spec.contains('-') => {
            let Some((start, end)) = spec.split_once('-') else {
                return false;
            };
            let Ok(start) = start.parse::<u16>() else {
                return false;
            };
            let Ok(end) = end.parse::<u16>() else {
                return false;
            };
            port >= start && port <= end
        }
        spec => spec.parse::<u16>().is_ok_and(|p| p == port),
    }
}

/// Split a rule entry into its address part and its port specification.
///
/// Handles bracketed IPv6 (`[::1]:53`), bare IPv4/CIDR with a port
/// (`0.0.0.0/0:53`), bare IPv6 without a port (`2001:db8::1`), and
/// port-only rules (`:53`, which match any address). A rule with no port
/// constraint returns an empty port spec.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::split_rule;
///
/// assert_eq!(split_rule("[::1]:53"), ("::1", "53"));
///
/// assert_eq!(split_rule(":53"), ("*", "53"));
///
/// assert_eq!(split_rule("example.com"), ("example.com", ""));
///
/// assert_eq!(split_rule("10.0.0.0/8:53"), ("10.0.0.0/8", "53"));
/// ```
#[must_use]
pub fn split_rule(entry: &str) -> (&str, &str) {
    if let Some(rest) = entry.strip_prefix('[')
        && let Some(close) = rest.find(']')
        && let Some(c1) = close.checked_add(1)
    {
        let addr = &rest[..close];
        let port = rest[c1..].strip_prefix(':').unwrap_or("");
        return (addr, port);
    }

    if let Some(port) = entry.strip_prefix(':') {
        return ("*", port);
    }

    match entry.rsplit_once(':') {
        Some((addr, port))
            if addr.parse::<IpAddr>().is_ok()
                || addr.contains('*')
                || addr.split_once('/').is_some_and(|(n, p)| {
                    n.parse::<IpAddr>().is_ok() && p.parse::<u8>().is_ok()
                })
                || (entry.matches(':').count() == 1
                    && addr
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '*'))) =>
        {
            (addr, port)
        }
        _ => (entry, ""),
    }
}

/// Check whether a destination socket address matches an address rule.
///
/// The rule may be an exact IP, a CIDR network, a dotted wildcard pattern, or
/// any combination of those with a port constraint (`:53`, `:8000-8100`, or
/// `*`).
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::addr_rule_matches;
/// use std::net::SocketAddr;
///
/// let addr: SocketAddr = "10.1.2.3:53".parse().unwrap();
///
/// assert!(addr_rule_matches("10.0.0.0/8", &addr));
/// assert!(!addr_rule_matches("192.168.0.0/16", &addr));
///
/// assert!(addr_rule_matches(":53", &addr));
/// assert!(!addr_rule_matches(":80", &addr));
/// ```
#[must_use]
pub fn addr_rule_matches(entry: &str, addr: &SocketAddr) -> bool {
    let (addr_part, port_part) = split_rule(entry);
    port_matches(port_part, addr.port())
        && (addr_part.is_empty()
            || addr_part == "*"
            || ip_wildcard_matches(addr_part, addr.ip())
            || cidr_contains(addr_part, addr.ip()))
}

/// Check whether an IP address belongs to a CIDR network.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::cidr_contains;
/// use std::net::{IpAddr, Ipv4Addr};
///
/// assert!(cidr_contains("192.168.1.0/24", IpAddr::V4(Ipv4Addr::new(192, 168, 1, 42))));
/// assert!(!cidr_contains("192.168.1.0/24", IpAddr::V4(Ipv4Addr::new(192, 168, 2, 42))));
///
/// assert!(!cidr_contains("192.168.1.0/24", IpAddr::V6("::1".parse().unwrap())));
/// ```
#[must_use]
#[allow(
    clippy::arithmetic_side_effects,
    reason = "We guard against the size before subtracting."
)]
pub fn cidr_contains(cidr: &str, ip: IpAddr) -> bool {
    if let Some((network, prefix)) = cidr.split_once('/')
        && let Ok(network) = network.parse::<IpAddr>()
        && let Ok(prefix) = prefix.parse::<u8>()
    {
        match (network, ip) {
            (IpAddr::V4(network), IpAddr::V4(ip)) if prefix <= 32 => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };

                (u32::from(network) & mask) == (u32::from(ip) & mask)
            }
            (IpAddr::V6(network), IpAddr::V6(ip)) if prefix <= 128 => {
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };

                (u128::from(network) & mask) == (u128::from(ip) & mask)
            }
            _ => false,
        }
    } else {
        false
    }
}

/// Whether a host or any of its destination IP addresses is allowed.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::{Set, network::host_allowed};
///
/// let mut hosts = Set::default();
/// hosts.insert(String::from("example.com"));
/// let blocked = Set::default();
///
/// assert_eq!(host_allowed(&hosts, &blocked, "example.com", &[]), Some(true));
/// assert_eq!(host_allowed(&hosts, &blocked, "other.com", &[]), None);
///
/// let mut blocked = Set::default();
/// blocked.insert(String::from("evil.com"));
/// assert_eq!(host_allowed(&hosts, &blocked, "evil.com", &[]), Some(false));
/// ```
#[must_use]
pub fn host_allowed(
    hosts: &Set<String>,
    blocked: &Set<String>,
    candidate: &str,
    destinations: &[Option<SocketAddr>],
) -> Option<bool> {
    let parents = wildcard_parents(candidate);

    // Hostname rules may carry a port constraint (e.g. `example.com:443`),
    // which only makes sense against an actual destination port.
    let host_matches = |rules: &Set<String>| {
        rules.contains(candidate)
            || parents.iter().any(|w| rules.contains(w))
            || rules.iter().any(|entry| {
                let (addr_part, port_part) = split_rule(entry);
                // A rule like `microsoft.com` should match `azuredns-hostmaster.microsoft.com`
                // because the candidate ends with `.microsoft.com`.
                let domain_matches = addr_part == candidate
                    || parents.iter().any(|w| w == addr_part)
                    || candidate.ends_with(&format!(".{addr_part}"));
                domain_matches
                    && destinations
                        .iter()
                        .flatten()
                        .any(|addr| port_matches(port_part, addr.port()))
            })
    };

    let host_blocked = host_matches(blocked);
    let host_allowed = host_matches(hosts);

    let ip_matches = |addr: &SocketAddr, rules: &Set<String>| {
        let ip = addr.ip();
        let ip_string = ip.to_string();

        rules.contains(&ip_string) || rules.iter().any(|entry| addr_rule_matches(entry, addr))
    };

    let ip_blocked = destinations
        .iter()
        .flatten()
        .any(|addr| ip_matches(addr, blocked));

    let ip_allowed = destinations
        .iter()
        .flatten()
        .any(|addr| ip_matches(addr, hosts));

    if host_blocked || ip_blocked {
        Some(false)
    } else if host_allowed || ip_allowed {
        Some(true)
    } else {
        None
    }
}

/// Read an absolute range from the child's memory via /proc/{pid}/mem.
pub fn read_child_mem(pid: u32, addr: u64, len: usize) -> Result<Vec<u8>> {
    let mut mem_file = File::open(format!("/proc/{pid}/mem"))?;
    addr.checked_add(u64::try_from(len).map_err(|_| anyhow!("child memory length overflow"))?)
        .ok_or_else(|| anyhow!("child memory range overflow at {addr:#x} + {len}"))?;
    if len == 0 {
        return Ok(Vec::new());
    }

    mem_file.seek(SeekFrom::Start(addr))?;
    let mut buf = vec![0u8; len];
    mem_file
        .read_exact(&mut buf)
        .map_err(|e| anyhow!("failed to read {len} bytes from child memory at {addr:#x}: {e}"))?;

    Ok(buf)
}

/// Parse the QNAME from a DNS query packet body.
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::parse_qname;
///
/// let mut pkt = vec![0u8; 12];
/// pkt[4] = 0x00;
/// pkt[5] = 0x01;
/// pkt.extend_from_slice(&[3, b'W', b'W', b'W', 7, b'e', b'x', b'a', b'm', b'p', b'l', b'e', 0]);
/// pkt.extend_from_slice(&[0x00, 0x01, 0x00, 0x01]);
/// assert_eq!(parse_qname(&pkt).as_deref(), Some("www.example"));
///
/// assert_eq!(parse_qname(&[]), None);
/// assert_eq!(parse_qname(&pkt[..6]), None);
/// ```
#[must_use]
pub fn parse_qname(pkt: &[u8]) -> Option<String> {
    if pkt.len() < 12 || pkt[2] & 0x80 != 0 || pkt[2] & 0x78 != 0 {
        return None;
    }

    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    if qdcount == 0 {
        return None;
    }

    let mut pos = 12;
    let mut labels = Vec::new();
    let mut total = 0usize;

    loop {
        let len = *pkt.get(pos)? as usize;
        pos = pos.checked_add(1)?;

        if len == 0 {
            break;
        }

        if len > 63 || len & 0xC0 != 0 {
            return None;
        }

        total = total.checked_add(len + 1)?;
        if total > MAX_NAME {
            return None;
        }

        let end = pos.checked_add(len)?;
        let label = pkt.get(pos..end)?;
        if !label.is_ascii() {
            return None;
        }

        labels.push(str::from_utf8(label).ok()?.to_ascii_lowercase());
        pos = end;
    }

    if pos.checked_add(4)? > pkt.len() || labels.is_empty() {
        return None;
    }

    Some(labels.join("."))
}

/// Handle the 2-byte length prefix of TCP-DNS
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::network::strip_tcp_prefix;
///
/// let pkt = [0x00, 0x03, b'a', b'b', b'c'];
/// assert_eq!(strip_tcp_prefix(&pkt), &pkt[2..]);
///
/// let short = [0x00u8];
/// assert_eq!(strip_tcp_prefix(&short), &short[..]);
/// ```
#[must_use]
#[inline]
pub fn strip_tcp_prefix(pkt: &[u8]) -> &[u8] {
    if pkt.len() > 2 {
        let plen = u16::from_be_bytes([pkt[0], pkt[1]]) as usize;
        if plen + 2 == pkt.len() {
            return &pkt[2..];
        }
    }
    pkt
}

/// Read the first iovec from an iovec array in child memory and parse it.
#[inline]
pub fn iovec_qname(pid: u32, iov_ptr: u64, iov_count: usize) -> Result<Option<String>> {
    read_iovec_packet(pid, iov_ptr, iov_count)?.map_or_else(
        || Ok(None),
        |packet| Ok(parse_qname(strip_tcp_prefix(&packet))),
    )
}

/// Read multiple iovecs
#[allow(clippy::arithmetic_side_effects)]
fn read_iovec_packet(pid: u32, iov_ptr: u64, iov_count: usize) -> Result<Option<Vec<u8>>> {
    if iov_ptr == 0 || iov_count == 0 {
        return Ok(None);
    }

    let count = iov_count.min(MAX_VECTOR);
    let total = count
        .checked_mul(IOVEC_SIZE)
        .ok_or_else(|| anyhow!("iovec array size overflow"))?;

    let iovs = read_child_mem(pid, iov_ptr, total)?;
    let mut packet = Vec::with_capacity(MAX_PACKET);

    for iov in iovs.as_chunks::<IOVEC_SIZE>().0 {
        if packet.len() >= MAX_PACKET {
            break;
        }

        let base = u64::from_ne_bytes(iov[0..8].try_into()?);
        let capacity = u64::from_ne_bytes(iov[8..16].try_into()?).min(MAX_PACKET as u64) as usize;

        let len = capacity.min(MAX_PACKET - packet.len());
        if base == 0 || len == 0 {
            continue;
        }

        if let Ok(buf) = read_child_mem(pid, base, len) {
            packet.extend_from_slice(&buf);
        }
    }

    if packet.is_empty() {
        Ok(None)
    } else {
        Ok(Some(packet))
    }
}

/// Read the destination address out of a connect or sendto syscall.
///
/// ## Errors
/// If the sockaddr was readable but carries an unparseable address family.
pub fn read_destination(pid: u32, args: &[u64; 6], addr_arg: usize) -> Result<Option<SocketAddr>> {
    const SOCKADDR_IN_LEN: usize = 16;
    const SOCKADDR_IN6_LEN: usize = 28;

    let addr_ptr = *args
        .get(addr_arg)
        .ok_or_else(|| anyhow!("invalid sockaddr argument index"))?;
    let addrlen_index = addr_arg
        .checked_add(1)
        .ok_or_else(|| anyhow!("malformed sockaddr argument index"))?;
    let addrlen = *args
        .get(addrlen_index)
        .ok_or_else(|| anyhow!("missing sockaddr length argument"))?;

    if addr_ptr == 0 {
        return Ok(None);
    }
    if addrlen < 2 {
        bail!("sockaddr length too short: {addrlen}");
    }

    let family_buf = read_child_mem(pid, addr_ptr, 2)?;
    let family_raw = u16::from_ne_bytes(family_buf[..2].try_into()?);
    let family = AddressFamily::from_i32(i32::from(family_raw));

    match family {
        Some(AddressFamily::Inet) => {
            if addrlen < SOCKADDR_IN_LEN as u64 {
                bail!("truncated IPv4 sockaddr: {addrlen} bytes");
            }
            let buf = read_child_mem(pid, addr_ptr, SOCKADDR_IN_LEN)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            Ok(Some(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::new(buf[4], buf[5], buf[6], buf[7])),
                port,
            )))
        }

        Some(AddressFamily::Inet6) => {
            if addrlen < SOCKADDR_IN6_LEN as u64 {
                bail!("truncated IPv6 sockaddr: {addrlen} bytes");
            }
            let buf = read_child_mem(pid, addr_ptr, SOCKADDR_IN6_LEN)?;
            let port = u16::from_be_bytes([buf[2], buf[3]]);
            let flowinfo = u32::from_be_bytes(buf[4..8].try_into()?);
            let octets: [u8; 16] = buf[8..24].try_into()?;
            let scope_id = u32::from_ne_bytes(buf[24..28].try_into()?);
            Ok(Some(SocketAddr::V6(SocketAddrV6::new(
                Ipv6Addr::from(octets),
                port,
                flowinfo,
                scope_id,
            ))))
        }
        Some(AddressFamily::Unix | AddressFamily::Netlink | AddressFamily::Packet) => Ok(None),
        _ if family_raw == 0 => Ok(None),
        _ => bail!("unhandled address family {family_raw}"),
    }
}

/// Reverse-resolve an address.
///
/// Tries a real PTR query against the observed resolvers first, then falls back
/// to hostnames learned from intercepted DNS traffic, and finally to
/// getnameinfo.
#[must_use]
pub fn rdns(addr: SocketAddr) -> Option<String> {
    if let Some(name) = ptr_rdns(addr.ip()) {
        return Some(name);
    }

    if let Some(names) = DNS.get(&addr.ip())
        && let Some(name) = names.iter().next()
    {
        return Some(name.clone());
    }

    getnameinfo_rdns(addr)
}

/// Reverse-resolve an address via a PTR query against the observed resolvers.
fn ptr_rdns(ip: IpAddr) -> Option<String> {
    if RESOLVERS.is_empty() {
        return None;
    }

    let name = reverse_name(ip);
    let query = build_dns_query_with_type(&name, 12)?;

    for resolver in RESOLVERS.iter() {
        let addr = SocketAddr::new(*resolver.key(), 53);
        if let Ok(response) = query_resolver(addr, &query)
            && let Some(resolved) = parse_ptr_response(&response)
        {
            return Some(resolved);
        }
    }

    None
}

/// Reverse-resolve an address via getnameinfo, requiring an actual name.
#[allow(clippy::cast_possible_truncation)]
fn getnameinfo_rdns(addr: SocketAddr) -> Option<String> {
    const HOST_LEN: u32 = 256;
    let mut host = [0 as libc::c_char; HOST_LEN as usize];
    let ret = unsafe {
        let (sa, len) = match addr {
            SocketAddr::V4(v4) => {
                let sa = sockaddr_in {
                    sin_family: AF_INET as _,
                    sin_port: v4.port().to_be(),
                    sin_addr: in_addr {
                        s_addr: u32::from_be_bytes(v4.ip().octets()),
                    },
                    sin_zero: [0; 8],
                };
                (
                    (&raw const sa).cast(),
                    mem::size_of::<sockaddr_in>() as libc::socklen_t,
                )
            }
            SocketAddr::V6(v6) => {
                let sa = sockaddr_in6 {
                    sin6_family: AF_INET6 as _,
                    sin6_port: v6.port().to_be(),
                    sin6_flowinfo: v6.flowinfo().to_be(),
                    sin6_addr: in6_addr {
                        s6_addr: v6.ip().octets(),
                    },
                    sin6_scope_id: v6.scope_id(),
                };
                (
                    (&raw const sa).cast(),
                    mem::size_of::<sockaddr_in6>() as libc::socklen_t,
                )
            }
        };

        getnameinfo(
            sa,
            len,
            host.as_mut_ptr(),
            HOST_LEN,
            ptr::null_mut(),
            0,
            NI_NAMEREQD,
        )
    };

    if ret != 0 {
        return None;
    }

    let hostname = unsafe { CStr::from_ptr(host.as_ptr()).to_string_lossy().into_owned() };
    let hostname = hostname.trim_end_matches('.').to_ascii_lowercase();
    if hostname.is_empty() {
        None
    } else {
        Some(hostname)
    }
}
