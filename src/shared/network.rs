//! This file contains helpers for parsing networking syscalls.
//!
//! The Monitor can mediate network requests through two methods:
//!
//! 1. Directly intercepting send-kind syscalls, and particularly capturing connect and inspecting
//!    the destination.
//! 2. Indirectly intercepting recv-kind syscalls. Because we gain control before the syscall fires,
//!    the Monitor records the address the response should be dumped to, and then checks it on subsequent
//!    requests. This works because usually programs will connect to a DNS server to resolve a name, then
//!    immediately connect to that resolved address. On the connect call, we can grab those resolutions
//!    and use them to decide on whether the connect is permitted.
//!
//! We try and avoid asking the user to decide on raw IPs, since they're subject to change and aren't
//! very informative.
#![allow(clippy::missing_docs_in_private_items)]
#![allow(
    clippy::cast_possible_truncation,
    reason = "We don't support 32 bit addresses"
)]

use crate::shared::{Set, ThreadMap, syscalls};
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
    io::{Read, Seek, SeekFrom},
    mem,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV6},
    ptr,
    sync::LazyLock,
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

/// Maximum amount of addresses to hold onto for the next sweep.
pub const MAX_PENDING_RECVS: usize = 64;

/// Recorded receives, bounded to keep the sweep cheap.
static PENDING_RECVS: LazyLock<ThreadMap<u32, Vec<PendingRecv>>> =
    LazyLock::new(ThreadMap::default);

/// A receive syscall whose buffers were recorded at notify entry, to be
/// swept once at the next notification.
#[derive(Clone, Copy)]
struct PendingRecv {
    call: NetworkCall,
    args: [u64; 6],
}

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

#[derive(Copy, Clone)]
pub enum NetworkCall {
    Connect,
    SendTo,
    SendMsg,
    SendMMsg,
    RecvFrom,
    RecvMsg,
    RecvMMsg,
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
        if call == syscalls::get_num("connect").unwrap() {
            Some(Self::Connect)
        } else if call == syscalls::get_num("sendto").unwrap() {
            Some(Self::SendTo)
        } else if call == syscalls::get_num("sendmsg").unwrap() {
            Some(Self::SendMsg)
        } else if call == syscalls::get_num("sendmmsg").unwrap() {
            Some(Self::SendMMsg)
        } else if call == syscalls::get_num("recvfrom").unwrap() {
            Some(Self::RecvFrom)
        } else if call == syscalls::get_num("recvmsg").unwrap() {
            Some(Self::RecvMsg)
        } else if call == syscalls::get_num("recvmmsg").unwrap() {
            Some(Self::RecvMMsg)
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
            _ => None,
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
            _ => bail!("Cannot extract from recv-call"),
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
            _ => None,
        }
    }
}

/// Record a recv-family syscall for sweeping.
///
/// When we encounter a receive call, we cannot actually probe the returned information (Importantly for us, resolved DNS),
/// because SECCOMP stops before the syscall is run. However, the most common pattern is getting the DNS record (Using recv),
/// then immediately connecting to it (Which we also intercept), so keeping a small tally of recv calls, and checking their
/// address on subsequent notifications can help recover more addresses.
#[allow(clippy::significant_drop_tightening)]
pub fn record_pending_recv(pid: u32, call: i32, args: &[u64; 6]) {
    if let Some(net_call) = NetworkCall::new(call)
        && matches!(
            net_call,
            NetworkCall::RecvFrom | NetworkCall::RecvMMsg | NetworkCall::RecvMsg
        )
    {
        let mut pending = PENDING_RECVS.entry(pid).or_default();

        if pending.len() < MAX_PENDING_RECVS {
            pending.push(PendingRecv {
                call: net_call,
                args: *args,
            });
        }
    }
}

/// Sweep recorded receive buffers for DNS responses.
#[allow(clippy::unreachable)]
pub fn sweep_pending_recv(pid: u32) -> Result<()> {
    if let Some(mut pending) = PENDING_RECVS.get_mut(&pid) {
        for p in pending.drain(..) {
            match p.call {
                NetworkCall::RecvFrom => {
                    let buf_ptr = p.args[1];
                    let len = (p.args[2].min(MAX_PACKET as u64)) as usize;
                    if buf_ptr != 0
                        && len >= 12
                        && let Ok(pkt) = read_child_mem(pid, buf_ptr, len)
                    {
                        harvest_dns_packet(&pkt);
                    }
                }
                NetworkCall::RecvMsg => {
                    if p.args[1] != 0
                        && let Ok(hdr) = read_child_mem(pid, p.args[1], MSGHDR_SIZE)
                        && let Ok(Some(m)) = MsgHdr::new(&hdr)
                    {
                        let _ = harvest_iov_packets(pid, m.iov_ptr, m.iov_count, None);
                    }
                }

                NetworkCall::RecvMMsg => {
                    let vec_ptr = p.args[1];
                    let vlen = (p.args[2].min(MAX_VECTOR as u64)) as usize;
                    if vec_ptr != 0
                        && vlen != 0
                        && let Some(total) = vlen.checked_mul(MMSGHDR_SIZE)
                        && let Ok(vec) = read_child_mem(pid, vec_ptr, total)
                    {
                        for entry in vec.as_chunks::<MMSGHDR_SIZE>().0 {
                            if let Ok(got) = entry[56..64].try_into() {
                                let got = u64::from_ne_bytes(got) as usize;
                                if got != 0
                                    && let Ok(Some(m)) = MsgHdr::new(&entry[..MSGHDR_SIZE])
                                    && m.iov_ptr != 0
                                    && m.iov_count != 0
                                {
                                    let _ =
                                        harvest_iov_packets(pid, m.iov_ptr, m.iov_count, Some(got));
                                }
                            }
                        }
                    }
                }
                _ => unreachable!(),
            }
        }
    }
    Ok(())
}

/// Wildcard parents of a host or IP address.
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
#[must_use]
pub fn ip_wildcard_matches(pattern: &str, ip: IpAddr) -> bool {
    let candidate = ip.to_string();
    let pattern_parts: Vec<_> = pattern.split('.').collect();
    let candidate_parts: Vec<_> = candidate.split('.').collect();
    if pattern_parts.len() == candidate_parts.len() {
        pattern_parts
            .iter()
            .zip(candidate_parts.iter())
            .all(|(p, c)| *p == "*" || p == c)
    } else {
        false
    }
}

/// Check whether an IP address belongs to a CIDR network.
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
#[must_use]
pub fn host_allowed(
    hosts: &Set<String>,
    blocked: &Set<String>,
    candidate: &str,
    destinations: &[Option<SocketAddr>],
) -> Option<bool> {
    let parents = wildcard_parents(candidate);
    let host_blocked = blocked.contains(candidate) || parents.iter().any(|w| blocked.contains(w));
    let host_allowed = hosts.contains(candidate) || parents.iter().any(|w| hosts.contains(w));

    let ip_matches = |addr: &SocketAddr, rules: &Set<String>| {
        let ip = addr.ip();
        let ip_string = ip.to_string();

        rules.contains(&ip_string)
            || rules
                .iter()
                .any(|entry| cidr_contains(entry, ip) || ip_wildcard_matches(entry, ip))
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

/// Read a possibly-compressed DNS name from `pkt` at `pos`.
/// Returns (name, offset just past the name in the original stream).
fn read_dns_name(pkt: &[u8], mut pos: usize) -> Option<(String, usize)> {
    let mut labels = Vec::new();
    let mut total = 0usize;
    let mut jumped = false;
    let mut end = pos;

    for _ in 0..128 {
        let len = *pkt.get(pos)? as usize;

        let p1 = pos.checked_add(1)?;
        let p2 = pos.checked_add(2)?;

        match len & 0xC0 {
            0xC0 => {
                let lo = *pkt.get(p1)? as usize;
                let target = ((len & 0x3F) << 8) | lo;

                if target >= pos || target >= pkt.len() {
                    return None;
                }

                if !jumped {
                    end = p2;
                    jumped = true;
                }

                pos = target;
            }

            0x00 if len == 0 => {
                if !jumped {
                    end = p1;
                }

                return Some((labels.join("."), end));
            }

            0x00 => {
                let encoded_len = len.checked_add(1)?;
                total = total.checked_add(encoded_len)?;

                if total > MAX_NAME {
                    return None;
                }

                let label_end = p1.checked_add(len)?;
                let label = pkt.get(p1..label_end)?;

                if !label.is_ascii() {
                    return None;
                }

                labels.push(str::from_utf8(label).ok()?.to_ascii_lowercase());

                pos = label_end;
            }

            _ => return None,
        }
    }
    None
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

/// Record A/AAAA mappings and CNAME aliases from a DNS response packet.
/// Returns true when at least one address mapping was harvested.
#[allow(
    clippy::arithmetic_side_effects,
    clippy::similar_names,
    clippy::too_many_lines
)]
fn harvest_dns_packet(pkt: &[u8]) -> bool {
    // Handle TCP DNS framing. The receive buffer may be larger than the
    // actual response, so don't require the framed length to equal pkt.len().
    if pkt.len() >= 14 {
        let tcp_len = u16::from_be_bytes([pkt[0], pkt[1]]) as usize;
        if tcp_len >= 12
            && tcp_len.checked_add(2).is_some_and(|end| end <= pkt.len())
            && harvest_dns_packet(&pkt[2..2 + tcp_len])
        {
            return true;
        }
    }

    if pkt.len() < 12
        || pkt[2] & 0x80 == 0
        || pkt[2] & 0x78 != 0
        || pkt[2] & 0x02 != 0
        || pkt[3] & 0x0F != 0
    {
        return false;
    }

    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]) as usize;
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]) as usize;
    let nscount = u16::from_be_bytes([pkt[8], pkt[9]]) as usize;
    let arcount = u16::from_be_bytes([pkt[10], pkt[11]]) as usize;

    let mut pos = 12;

    for _ in 0..qdcount {
        if let Some((_, name_end)) = read_dns_name(pkt, pos)
            && let Some(next) = name_end.checked_add(4)
            && next <= pkt.len()
        {
            pos = next;
        } else {
            return false;
        }
    }

    let Some(record_count) = ancount
        .checked_add(nscount)
        .and_then(|n| n.checked_add(arcount))
    else {
        return false;
    };
    if record_count == 0 {
        return false;
    }

    let mut cnames = Vec::new();
    let mut addresses = Vec::new();

    for _ in 0..record_count {
        let Some((name, name_end)) = read_dns_name(pkt, pos) else {
            break;
        };
        let Some(rdata) = name_end.checked_add(10) else {
            break;
        };
        if rdata > pkt.len() {
            break;
        }

        let rtype = u16::from_be_bytes([pkt[name_end], pkt[name_end + 1]]);
        let class = u16::from_be_bytes([pkt[name_end + 2], pkt[name_end + 3]]);
        let rdlen = u16::from_be_bytes([pkt[name_end + 8], pkt[name_end + 9]]) as usize;

        let Some(rdata_end) = rdata.checked_add(rdlen) else {
            break;
        };
        if rdata_end > pkt.len() {
            break;
        }

        if class == 1 {
            let name = name.trim_end_matches('.').to_owned();
            match rtype {
                // A
                1 if rdlen == 4 => {
                    let ip =
                        Ipv4Addr::new(pkt[rdata], pkt[rdata + 1], pkt[rdata + 2], pkt[rdata + 3]);
                    addresses.push((name, IpAddr::V4(ip)));
                }
                // CNAME
                5 => {
                    if let Some((target, target_end)) = read_dns_name(pkt, rdata)
                        && target_end == rdata_end
                        && !target.is_empty()
                    {
                        cnames.push((name, target));
                    }
                }
                // AAAA
                28 if rdlen == 16 => {
                    if let Ok(octets) = <[u8; 16]>::try_from(&pkt[rdata..rdata_end]) {
                        addresses.push((name, IpAddr::V6(Ipv6Addr::from(octets))));
                    }
                }

                _ => {}
            }
        }
        pos = rdata_end;
    }
    let mut harvested = false;
    for (name, ip) in &addresses {
        DNS.entry(*ip).or_default().insert(name.clone());
        harvested = true;
    }

    for (alias, target) in &cnames {
        for (owner, ip) in &addresses {
            let mut current = target.as_str();
            for _ in 0..16 {
                if current == owner {
                    DNS.entry(*ip).or_default().insert(alias.clone());
                    harvested = true;
                    break;
                }
                if let Some((_, next)) = cnames.iter().find(|(name, _)| name == current) {
                    current = next;
                } else {
                    break;
                }
            }
        }
    }
    harvested
}

/// Walk an iovec array in child memory and harvest every buffer that
/// parses as a DNS response. Returns true if at least one parsed.
fn harvest_iov_packets(
    pid: u32,
    iov_ptr: u64,
    iov_count: usize,
    received: Option<usize>,
) -> Result<bool> {
    if iov_ptr == 0 || iov_count == 0 {
        return Ok(false);
    }

    let count = iov_count.min(MAX_VECTOR);
    let total = count
        .checked_mul(IOVEC_SIZE)
        .ok_or_else(|| anyhow!("iovec array size overflow"))?;

    let iovs = read_child_mem(pid, iov_ptr, total)?;
    let mut any = false;
    let mut remaining = received.unwrap_or(usize::MAX);

    for iov in iovs.as_chunks::<IOVEC_SIZE>().0 {
        if remaining == 0 {
            break;
        }
        let base = u64::from_ne_bytes(iov[0..8].try_into()?);
        let capacity = u64::from_ne_bytes(iov[8..16].try_into()?).min(MAX_PACKET as u64) as usize;
        let len = capacity.min(remaining);
        remaining = remaining.saturating_sub(len);

        if base == 0 || len < 12 {
            continue;
        }
        if let Ok(pkt) = read_child_mem(pid, base, len)
            && harvest_dns_packet(&pkt)
        {
            any = true;
        }
    }
    Ok(any)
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

/// Reverse-resolve an address via getnameinfo, requiring an actual name.
#[allow(clippy::cast_possible_truncation)]
#[must_use]
pub fn rdns(addr: SocketAddr) -> Option<String> {
    const HOST_LEN: u32 = 256;

    let mut host = [0 as libc::c_char; HOST_LEN as usize];

    let ret = unsafe {
        let (sa, len) = match addr {
            SocketAddr::V4(v4) => {
                let sa = sockaddr_in {
                    sin_family: AF_INET as _,
                    sin_port: v4.port().to_be(),
                    sin_addr: in_addr {
                        s_addr: u32::from_ne_bytes(v4.ip().octets()),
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
