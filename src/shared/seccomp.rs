//! The bulk of the SECCOMP Logic.
#![allow(clippy::absolute_paths)]

use crate::shared::{
    Map, Set, ThreadMap, create_parent,
    env::CACHE_DIR,
    profile::seccomp::{Policy, Seccomp},
    store::{Object, USER_STORE},
};
use anyhow::Result;
use inotify::{Inotify, WatchMask};
use log::{debug, error, warn};
use nix::{
    libc::{AF_ALG, AF_NETLINK, EPERM},
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, ControlMessage, MsgFlags},
    unistd::{read, write},
};
use parking_lot::ReentrantMutex;
use seccomp::{
    self,
    action::Action,
    attribute::Attribute,
    compare::{self, ArgCmp, Compare},
    filter::Filter,
    syscall::Syscall,
};
use spawn::Spawner;
use std::{
    borrow::Cow,
    fs::{self, File},
    hash::{DefaultHasher, Hash, Hasher},
    io::IoSlice,
    os::{
        fd::{AsFd, AsRawFd, IntoRawFd, OwnedFd},
        unix::net::UnixStream,
    },
    path::{Path, PathBuf},
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    thread::sleep,
    time::Duration,
};
use temp::Temp;
use user::as_effective;

/// A profile's SECCOMP policy
#[derive(bitcode::Encode, bitcode::Decode, Default, Debug)]
pub struct SeccompPolicy {
    /// The syscalls each binary uses, by path.
    pub binaries: Map<String, Set<i32>>,

    /// The URLs/hosts allowed for this profile.
    pub allow_urls: Set<String>,

    /// The URLs/hosts denied for this profile.
    pub deny_urls: Set<String>,
}

impl SeccompPolicy {
    /// Load a profile's policy from the store, defaulting to empty.
    #[must_use]
    pub fn load(name: &str) -> Self {
        USER_STORE
            .borrow()
            .bytes(name, Object::Seccomp)
            .map_or_else(
                |_| Self::default(),
                |bytes| bitcode::decode(bytes.as_slice()).unwrap_or_default(),
            )
    }

    /// Persist this policy to the store.
    ///
    /// ## Errors
    /// If the document could not be written.
    pub fn flush(&self, name: &str) -> Result<()> {
        let bytes = bitcode::encode(self);
        USER_STORE.borrow().dump(name, Object::Seccomp, &bytes)?;
        Ok(())
    }
}

/// Cache syscall names.
static CACHE: LazyLock<ThreadMap<String, i32>> = LazyLock::new(ThreadMap::default);

/// Get the number for a given name.
pub fn get_num(name: &str) -> Result<i32, seccomp::syscall::Error> {
    // Insert if missing
    CACHE.get(name).map_or_else(
        || {
            Syscall::from_name(name).map(|syscall| {
                *CACHE
                    .entry(name.to_owned())
                    .or_insert(syscall.get_number())
                    .value()
            })
        },
        |pair| Ok(*pair.value()),
    )
}

/// A packet of information sent to the main antimony process to commit to the Database.
#[derive(bitcode::Encode, bitcode::Decode, Debug)]
pub struct Packet {
    /// The profile name
    pub profile: String,

    /// The syscall, or None if this is a URL
    pub call: Option<i32>,

    /// The binary path or URL
    pub path: String,

    /// Whether to whitelist or blacklist the path
    pub allow: bool,
}

/// Poll from the Monitor and update the SECCOMP store with new rules.
#[allow(clippy::needless_pass_by_value)]
pub fn packet_reader(r: OwnedFd, term: Arc<AtomicBool>) -> Arc<AtomicBool> {
    const HEADER_LEN: usize = 4;
    const MAX_PACKET: usize = 64 * 1024;

    let mut pollfd = [PollFd::new(r.as_fd(), PollFlags::POLLIN)];
    let mut buf: Vec<u8> = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    let mut policies: Map<String, SeccompPolicy> = Map::default();

    // Whether anything has been added to `policies` since the last commit.
    let mut dirty = false;

    loop {
        if term.load(Ordering::Relaxed) {
            break;
        }

        match poll(&mut pollfd, PollTimeout::from(100u16)) {
            Ok(0) => {
                if dirty {
                    flush_policies(&mut policies);
                    dirty = false;
                }
                continue;
            }
            Err(nix::errno::Errno::EINTR) => continue,
            Ok(_) => {}
            Err(e) => {
                error!("Failed to poll monitor: {e}");
                break;
            }
        }

        match read(r.as_fd(), &mut chunk) {
            Ok(0) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(nix::errno::Errno::EINTR | nix::errno::Errno::EAGAIN) => continue,
            Err(e) => {
                error!("Failed to read monitor: {e}");
                break;
            }
        }

        let mut offset = 0usize;
        #[allow(
            clippy::arithmetic_side_effects,
            reason = "We guard against the buffer being less than the offset, and ensure the buffer is at least HEADER_LEN bytes long"
        )]
        loop {
            if buf.len() < offset.saturating_add(HEADER_LEN) || buf.len() - offset < HEADER_LEN {
                break;
            }

            let len = u32::from_le_bytes([
                buf[offset],
                buf[offset + 1],
                buf[offset + 2],
                buf[offset + 3],
            ]) as usize;

            if len > MAX_PACKET {
                error!("Oversized frame ({len} bytes)");
                break;
            }
            if buf.len() - offset - HEADER_LEN < len {
                break;
            }

            let body = &buf[offset + HEADER_LEN..offset + HEADER_LEN + len];
            offset += HEADER_LEN + len;

            match bitcode::decode::<Packet>(body) {
                Ok(pkt) => {
                    let policy = policies.entry(pkt.profile.clone()).or_default();
                    match pkt.call {
                        None => {
                            if pkt.allow {
                                policy.allow_urls.insert(pkt.path);
                            } else {
                                policy.deny_urls.insert(pkt.path);
                            }
                        }
                        Some(call) => {
                            policy.binaries.entry(pkt.path).or_default().insert(call);
                        }
                    }

                    dirty = true;
                }
                Err(e) => {
                    error!("Failed to decode monitor packet: {e}");
                    continue;
                }
            }
        }
        // Drop consumed bytes, keep partial tail
        buf.drain(..offset);
    }

    flush_policies(&mut policies);

    term
}

/// Persist every accumulated policy to the store, warning on any that fail.
fn flush_policies(policies: &mut Map<String, SeccompPolicy>) {
    for (name, policy) in policies.iter_mut() {
        match merge(policy, name) {
            Ok(merged) => *policy = merged,
            Err(e) => warn!("Failed to flush SECCOMP policy for {name}: {e}"),
        }
    }
}

pub fn send_packet(
    profile: String,
    path: String,
    call: Option<i32>,
    allow: bool,
    fd: &Arc<ReentrantMutex<OwnedFd>>,
) -> Result<()> {
    let packet = Packet {
        profile,
        call,
        path,
        allow,
    };

    let body = bitcode::encode(&packet);
    if let Ok(len) = u32::try_from(body.len())
        && let Some(res) = len.checked_add(4)
    {
        let mut buf = Vec::with_capacity(res as usize);
        buf.extend_from_slice(&(len).to_le_bytes());
        buf.extend_from_slice(&body);
        write(fd.lock().as_fd(), &buf)?;
    } else {
        warn!("Packet too large to transmit");
    }
    Ok(())
}

/// The Antimony Monitor Notifier Implementation.
pub struct Notifier {
    /// The path to the socket.
    path: PathBuf,

    /// The name of the profile to pass to the monitor
    name: String,

    /// The stream to the monitor, established in `prepare()`
    stream: Option<UnixStream>,

    /// An optional inotify instance to use instead of busy-waiting for the monitor.
    notify: Option<Inotify>,
}
impl Notifier {
    /// Construct a new Notifier from the path the monitor should listen,
    /// and the name of the process.
    #[must_use]
    pub fn new(path: PathBuf, name: String) -> Self {
        let notify = if let Ok(notify) = Inotify::init()
            && let Some(parent) = path.parent()
            && notify.watches().add(parent, WatchMask::ALL_EVENTS).is_ok()
        {
            Some(notify)
        } else {
            None
        };

        Self {
            path,
            name,
            stream: None,
            notify,
        }
    }
}
impl seccomp::notify::Notifier for Notifier {
    /// The Notifier needs sendmsg.
    fn exempt(&self) -> Vec<(Action, Syscall)> {
        vec![(
            Action::Log,
            Syscall::from_name("sendmsg").expect("Failed to get syscall"),
        )]
    }

    /// Setup the `UnixStream`. We wait for the Monitor to setup the socket.
    fn prepare(&mut self) -> Result<(), String> {
        let res = {
            let mut notify = self.notify.take();
            let mut buffer = [0; 1024];
            while !self.path.exists() {
                debug!("Waiting for {}", self.path.display());
                if let Some(notify) = &mut notify {
                    let _ = notify.read_events_blocking(&mut buffer);
                } else {
                    sleep(Duration::from_millis(10));
                }
            }
            match UnixStream::connect(&self.path) {
                Ok(stream) => {
                    self.stream = Some(stream);
                    Ok(())
                }
                Err(e) => Err(format!("Failed to connect to stream: {e}")),
            }
        };
        match res {
            Ok(()) => Ok(()),
            Err(e) => Err(format!("Failed to switch user: {e}")),
        }
    }

    /// Send the FD to the Monitor.
    fn handle(&mut self, fd: OwnedFd) {
        let stream = self.stream.take().expect("Failed to get stream");
        let raw_fd = stream.as_raw_fd();
        let name_bytes = self.name.as_bytes();
        let io = [IoSlice::new(name_bytes)];
        let fds = [fd.into_raw_fd()];
        let msgs = [ControlMessage::ScmRights(&fds)];

        socket::sendmsg::<()>(raw_fd, &io, &msgs, MsgFlags::empty(), None)
            .expect("Failed to send the FD");
    }
}

/// The system + bubblewrap definitions.
type PolicyPair = (Set<i32>, Set<i32>);

/// Calls that need to be notifying when we're monitoring networking
const NETWORK_CALLS: [&str; 3] = ["connect", "sendto", "sendmmsg"];

/// Get all syscalls for the profile.
#[must_use]
pub fn get_calls(name: &str, p_binaries: &Set<String>, network: Option<Policy>) -> PolicyPair {
    let mut syscalls = Set::default();
    let mut bwrap = Set::default();

    let policy = SeccompPolicy::load(name);
    let mut binaries = policy.binaries.keys().cloned().collect::<Set<_>>();
    for b in p_binaries {
        binaries.insert(b.clone());
    }

    for bin in &binaries {
        if let Some(calls) = policy.binaries.get(bin) {
            syscalls.extend(calls.iter().copied());
        } else {
            warn!("{bin} not found in the SECCOMP store");
        }
    }

    // Strip connect and sendto from our filters, since we notify on them.
    if network.is_some() {
        for call in NETWORK_CALLS {
            if let Ok(i) = get_num(call) {
                syscalls.remove(&i);
                bwrap.remove(&i);
            }
        }
    }

    bwrap = bwrap.difference(&syscalls).copied().collect();

    (syscalls, bwrap)
}

/// Return a new Policy
#[allow(
    clippy::unwrap_used,
    clippy::missing_panics_doc,
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "If your kernel does not have the sendmsg syscall then you need to update your computer."
)]
pub fn new(
    name: &str,
    config: &Option<String>,
    handle: &Spawner,
    instance: &Temp,
    sys_dir: &Path,
    seccomp: &mut Option<Seccomp>,
    binaries: &Option<Set<String>>,
    lockdown: bool,
    network: Option<Policy>,
) -> Result<Option<(Filter, Option<OwnedFd>, bool)>> {
    let policy = seccomp
        .as_ref()
        .map_or_else(|| Policy::Disabled, |s| s.policy.unwrap_or_default());

    let name = config.as_ref().map_or(Cow::Borrowed(name), |config| {
        Cow::Owned(format!("{name}-{config}"))
    });

    let (mut syscalls, bwrap) = binaries
        .as_ref()
        .map_or_default(|binaries| get_calls(&name, binaries, network));

    let mut filter = match policy {
        Policy::Disabled => Filter::new(Action::Allow),
        Policy::Permissive | Policy::Notifying => Filter::new(Action::Notify),
        Policy::Enforcing => Filter::new(Action::Errno(EPERM)),
    }?;

    let notify = matches!(filter.default_action(), Action::Notify);
    let allow = matches!(policy, Policy::Disabled);

    if notify || network.is_some() {
        filter.set_notifier(Notifier::new(
            instance.full().join("monitor"),
            name.into_owned(),
        ));
    }

    filter.set_attribute(Attribute::ThreadSync(true))?;

    // Bubblewrap already sets NoNewPrivileges anyways, so this is mostly redundant.
    // Lockdown runs SetUID, so it necessarily needs new privileges.
    if lockdown {
        filter.set_attribute(Attribute::NoNewPrivileges(false))?;
    }

    let allowed = if let Some(seccomp) = &seccomp
        && let Some(allowed) = &seccomp.allowed
        && !allow
    {
        for allow in allowed {
            from_string(allow, &mut filter, Action::Allow)?;
        }
        allowed
    } else {
        &Set::default()
    };

    // The reaper filter is applied by the reaper, and includes rich rules/deny rules
    // that should supersede the database set.
    #[rustfmt::skip]
    let mut reaper_filter =
    [
        // io_uring is historically buggy and opens nodes outside the sandbox.
        // Use the io_uring feature if you need it
        "io_uring_setup", "io_uring_enter", "io_uring_register",

        // NFTables cause a lot of CVEs
        &format!("socket {AF_NETLINK} _ 12"),

        // Cypto socket has a lot of issues, too.
        &format!("socket {AF_ALG}"),

        // Keyrings persist across the sandbox.
        // Use the keyctl feature if you need it
        "keyctl", "add_key", "request_key",

        // The sandbox should not be allowed to join another namespace.
        "setns",

        // Prevent accessing performance counters
        "perf_event_open",

        // Deny userfaultfd
        "userfaultfd"
        ].into_iter().map(String::from).filter(|r| !allowed.contains(r.as_str())).collect::<Set<_>>();

    if let Some(seccomp) = seccomp.as_mut()
        && let Some(denied) = seccomp.denied.take()
    {
        for deny in denied {
            reaper_filter.insert(deny);
        }
    }

    let out = sys_dir.join("seccomp.filter");
    if !out.exists() {
        as_effective!(fs::write(&out, bitcode::encode(&reaper_filter)))?;
    }
    #[rustfmt::skip]
    handle.args_i([
        "--ro-bind", &out.to_string_lossy(), "/seccomp.filter",
        "--setenv", "SECCOMP_FILTER", "/seccomp.filter",
    ]);

    let audit = if allow {
        false
    } else {
        for required in ["execve", "wait4", "exit"] {
            syscalls.insert(Syscall::from_name(required)?.get_number());
        }
        let audit = !syscalls.contains(&get_num("sendmsg").unwrap());
        let syscalls = syscalls.into_iter().collect::<Vec<_>>();
        for syscall in &syscalls {
            filter.add_rule(Action::Allow, Syscall::from_number(*syscall))?;
        }
        audit
    };

    // If we are already default notifying, then stripping it from the syscall list
    // is sufficient already; otherwise, add a notify rule.
    if network.is_some() && !notify {
        for syscall in NETWORK_CALLS {
            filter.add_rule(Action::Notify, Syscall::from_name(syscall)?)?;
        }
    }

    let fd = if policy == Policy::Enforcing && network.is_none() {
        as_effective!(Result<_>, {
            create_parent(CACHE_DIR.join(".seccomp").as_path())?;

            // Content-address the cache by the compiled filter itself. Hashing only the
            // allowed syscall numbers leaves stale entries behind when deny rules,
            // default denies, or the policy change without altering that set.
            let tmp = CACHE_DIR
                .join(".seccomp")
                .join(format!("{}.bpf.tmp", std::process::id()));
            create_parent(tmp.as_path())?;
            filter.write(&tmp)?;

            let mut s = DefaultHasher::new();
            std::fs::read(&tmp)?.hash(&mut s);
            let hash = format!("{}", s.finish());

            let bpf = CACHE_DIR.join(".seccomp").join(format!("{hash}.bpf"));
            std::fs::rename(&tmp, &bpf)?;
            Ok(Some(File::open(&bpf)?.into()))
        })?
    } else {
        None
    };

    for syscall in bwrap {
        filter.add_rule(Action::Allow, Syscall::from_number(syscall))?;
    }
    Ok(Some((filter, fd, audit)))
}

/// Merge an imported SECCOMP policy into the store.
///
/// ## Errors
/// If the imported policy could not be decoded, or the merge failed.
pub fn merge(policy: &SeccompPolicy, name: &str) -> Result<SeccompPolicy> {
    let mut existing = SeccompPolicy::load(name);
    for (path, calls) in &policy.binaries {
        existing
            .binaries
            .entry(path.clone())
            .or_default()
            .extend(calls.iter().copied());
    }
    existing
        .allow_urls
        .extend(policy.allow_urls.iter().cloned());
    existing.deny_urls.extend(policy.deny_urls.iter().cloned());
    existing.flush(name)?;
    Ok(existing)
}

pub fn from_string(string: &str, filter: &mut Filter, action: Action) -> Result<()> {
    // Try and split the string, and move past the syscall
    if let Some((syscall, arguments)) = string.split_once(' ') {
        let mut args = Vec::new();
        for (i, a) in arguments.split(' ').enumerate() {
            if let Ok(i) = u32::try_from(i) {
                if a == "_" {
                    continue;
                }

                let mut added = false;
                for op in compare::COMPARES {
                    // MaskedEqual uses mask~=value
                    if matches!(op, Compare::MaskedEqual)
                        && let Some((lhs, rhs)) = a.split_once(&op.to_string())
                    {
                        args.push(ArgCmp::masked_eq(i, lhs.parse()?, rhs.parse()?));
                        added = true;
                        break;

                    // Others use ==value, >=value, etc
                    } else if let Some(v) = a.strip_prefix(&op.to_string()) {
                        args.push(ArgCmp::new(i, op, v.parse()?));
                        added = true;
                        break;
                    }
                }
                if !added {
                    args.push(ArgCmp::new(i, Compare::Equal, a.parse()?));
                }
            } else {
                warn!("Rule contains too many arguments! Ignoring...");
                return Ok(());
            }
        }
        filter.add_rule_rich(action, Syscall::from_name(syscall)?, &args)?;
    } else {
        filter.add_rule(action, Syscall::from_name(string)?)?;
    }
    Ok(())
}
