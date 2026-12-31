//! The bulk of the SECCOMP Logic.
#![allow(clippy::absolute_paths)]

use crate::shared::{
    Map, Set, ThreadMap, atomic_write, create_parent,
    env::CACHE_DIR,
    profile::seccomp::{Policy, Seccomp},
    sortvec::SortVec,
    store::{CACHE_STORE, Object, USER_STORE},
};
use anyhow::Result;
use inotify::{Inotify, WatchMask};
use log::{error, warn};
use nix::{
    errno::Errno,
    libc::EPERM,
    poll::{PollFd, PollFlags, PollTimeout, poll},
    sys::socket::{self, ControlMessage, ControlMessageOwned, MsgFlags, recvmsg},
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
    fs::File,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, IoSlice, IoSliceMut},
    os::{
        fd::{AsFd, AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd},
        unix::net::{UnixListener, UnixStream},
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
    pub binaries: Map<String, SortVec<i32>>,

    /// The URLs/hosts allowed for this profile.
    pub allow_urls: SortVec<String>,

    /// The URLs/hosts denied for this profile.
    pub deny_urls: SortVec<String>,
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
///
/// ## Examples
///
/// ```rust
/// use antimony::shared::seccomp::get_num;
///
/// let read = get_num("read").unwrap();
/// let write = get_num("write").unwrap();
/// assert_ne!(read, write);
/// ```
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

    'outer: loop {
        if term.load(Ordering::Relaxed) {
            break;
        }

        match poll(&mut pollfd, PollTimeout::from(100u16)) {
            Ok(0) => {
                if dirty {
                    policies = flush_policies(policies);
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
                break 'outer;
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

    _ = flush_policies(policies);
    term
}

/// Persist every accumulated policy to the store, warning on any that fail.
fn flush_policies(policies: Map<String, SeccompPolicy>) -> Map<String, SeccompPolicy> {
    policies
        .into_iter()
        .map(|(name, policy)| {
            let policy = merge(policy, &name);
            (name, policy)
        })
        .collect()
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
type PolicyPair = (SortVec<i32>, SortVec<i32>);

/// Calls that need to be notifying when we're monitoring networking
const NETWORK_CALLS: [&str; 3] = ["connect", "sendto", "sendmmsg"];

/// Calls that are blocked by the second-level reaper filter.
///
/// Many of these syscalls already require privilege (`AF_PACKET` requires `NET_ADMIN`, kernel loading),
/// or are already blocked by another layer (`mount` and `CLONE_*` are blocked by Landlock), but this
/// provides a general layer of defense, and compensates for potential failure in any other layer.
#[rustfmt::skip]
const REAPER_CALLS: [&str; 49] = [
    // io_uring is historically buggy and opens nodes outside the sandbox.
    // Use the io_uring feature if you need it
    "io_uring_setup", "io_uring_enter", "io_uring_register",

    // libaio is io_uring's legacy predecessor, with a similar history.
    // Databases are its primary consumer, and they rarely run in the sandbox.
    // Use the aio feature if you need it
    "io_setup", "io_destroy", "io_submit", "io_getevents", "io_cancel", "io_pgetevents",

    // Socket domains and netlink protocols. The socket feature allows all of these, but you
    // can also selectively enable which ones you need.
    "socket 16 _ 12",  // AF_NETLINK + NETLINK_NETFILTER: nftables has a long CVE history
    "socket 38",       // AF_ALG: the crypto socket has had issues of its own
    "socket 17",       // AF_PACKET: raw packet sniffing and crafting
    "socket 40",       // AF_VSOCK: VM networking.

    // Keyrings persist across the sandbox.
    // Use the keyctl feature if you need it
    "keyctl", "add_key", "request_key",

    // SysV IPC segments persist across the sandbox when the IPC namespace is shared.
    // Use the sysv feature if you need it
    "shmget", "semget", "msgget",

    // Mounting can expose host paths and devices. Landlock already blocks this.
    // Use the mount feature if you need it
    "mount", "umount2", "fsopen", "fsconfig", "fsmount", "move_mount", "open_tree", "mount_setattr",

    // No new namespaces
    // Use the user-ns feature if you need it for user-namespaces.
    "unshare",

    // The sandbox should not be allowed to join another namespace.
    "setns",

    // ptrace and friends read and write another process's memory.
    "ptrace", "process_vm_readv", "process_vm_writev", "pidfd_getfd",

    // Prevent accessing performance counters
    "perf_event_open",

    // Deny userfaultfd
    "userfaultfd",

    // eBPF verifier bugs are a recurring escape vector, and unprivileged BPF
    // can be re-enabled from within a user namespace.
    "bpf",

    // Module loading, kexec, reboot, swap, accounting
    "init_module", "finit_module", "delete_module",
    "kexec_load", "kexec_file_load",
    "reboot",
    "swapon", "swapoff",
    "acct",
    "quotactl", "quotactl_fd",

    // Reading the kernel log leaks kernel pointers (defeating KASLR), and
    // personality(READ_IMPLIES_EXEC) weakens ASLR.
    "syslog",
    "personality",
];

/// Get all syscalls for the profile.
#[must_use]
pub fn get_calls(
    name: &str,
    p_binaries: &Option<SortVec<String>>,
    network: Option<Policy>,
) -> PolicyPair {
    let mut syscalls = SortVec::default();
    let mut policy = SeccompPolicy::load(name);

    // Extra syscalls are the one only needed by the sandbox harness (i.e bwrap)
    let mut extra = SortVec::default();

    if let Some(binaries) = &p_binaries {
        for b in binaries {
            if let Some(pair) = policy.binaries.remove_entry(b) {
                syscalls.merge(pair.1);
            }
        }
    }

    for (bin, calls) in policy.binaries {
        if bin.ends_with("bwrap") {
            extra.merge(calls);
        } else {
            syscalls.merge(calls);
        }
    }

    // Strip connect and sendto from our filters, since we notify on them.
    if network.is_some() {
        for call in NETWORK_CALLS {
            if let Ok(i) = get_num(call) {
                syscalls.remove(&i);
            }
        }
    }

    (syscalls, extra)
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
    binaries: &Option<SortVec<String>>,
    lockdown: bool,
    proxy: bool,
    network: Option<Policy>,
) -> Result<Option<(Filter, Option<OwnedFd>, bool)>> {
    let seccomp = seccomp.get_or_insert_default();
    let allowed = seccomp.allowed.get_or_insert_default();
    let name = config.as_ref().map_or(Cow::Borrowed(name), |config| {
        Cow::Owned(format!("{name}-{config}"))
    });

    let (mut syscalls, extras) =
        if let Ok(bytes) = CACHE_STORE.borrow().bytes(&name, Object::Seccomp) {
            bitcode::decode(&bytes)?
        } else {
            let (syscalls, bwrap) = get_calls(&name, binaries, network);
            CACHE_STORE.borrow().dump(
                &name,
                Object::Seccomp,
                &bitcode::encode(&(syscalls.clone(), bwrap.clone())),
            )?;
            (syscalls, bwrap)
        };

    let filter = match seccomp.policy.unwrap_or(Policy::Disabled) {
        Policy::Disabled if network.is_some() => Some(Filter::new(Action::Allow)?),
        Policy::Disabled => None,
        Policy::Permissive | Policy::Notifying => Some(Filter::new(Action::Notify)?),
        Policy::Enforcing => Some(Filter::new(Action::Errno(EPERM))?),
    };

    let ret = if let Some(mut filter) = filter {
        let notify = matches!(filter.default_action(), Action::Notify);
        let allow = matches!(seccomp.policy, Some(Policy::Disabled) | None);

        if notify || network.is_some() {
            filter.set_notifier(Notifier::new(
                instance.full().join("monitor"),
                name.to_string(),
            ));
        }

        filter.set_attribute(Attribute::ThreadSync(true))?;

        // Bubblewrap already sets NoNewPrivileges anyways, so this is mostly redundant.
        // Lockdown runs SetUID, so it necessarily needs new privileges.
        if lockdown {
            filter.set_attribute(Attribute::NoNewPrivileges(false))?;
        }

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

        if !allow {
            for allow in allowed.iter() {
                from_string(allow, &mut filter, Action::Allow)?;
            }
        }

        // If we are already default notifying, then stripping it from the syscall list
        // is sufficient already; otherwise, add a notify rule.
        if network.is_some() && !notify {
            for syscall in NETWORK_CALLS {
                filter.add_rule(Action::Notify, Syscall::from_name(syscall)?)?;
            }
        }

        let fd = if seccomp.policy == Some(Policy::Enforcing) && network.is_none() {
            as_effective!({
                create_parent(CACHE_DIR.join(".seccomp").as_path())?;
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
                anyhow::Ok(Some(File::open(&bpf)?.into()))
            })?
        } else {
            None
        };

        if !allow {
            for syscall in extras {
                filter.add_rule(Action::Allow, Syscall::from_number(syscall))?;
            }
        }

        Some((filter, fd, audit))
    } else {
        None
    };

    if !seccomp.no_internal.unwrap_or(false) {
        let mut reaper_filter = REAPER_CALLS
            .into_iter()
            .filter(|&r| !allowed.contains(r))
            .map(String::from)
            .collect::<Set<_>>();

        // The proxy's internal filter cannot be modified
        if !proxy && let Some(denied) = &seccomp.denied {
            for deny in denied {
                reaper_filter.insert(deny.clone());
            }
        }

        let out = sys_dir.join(name.as_ref()).with_added_extension("filter");
        if !out.exists() {
            as_effective!(atomic_write(&out, &bitcode::encode(&reaper_filter)))?;
        }
        #[rustfmt::skip]
        handle.args_i([
            "--ro-bind", &out.to_string_lossy(), "/seccomp.filter",
            "--setenv", "SECCOMP_FILTER", "/seccomp.filter",
        ]);
    }

    Ok(ret)
}

/// Merge an imported SECCOMP policy into the store.
///
/// ## Errors
/// If the imported policy could not be decoded, or the merge failed.
#[must_use]
pub fn merge(policy: SeccompPolicy, name: &str) -> SeccompPolicy {
    let mut existing = SeccompPolicy::load(name);
    existing.allow_urls.merge(policy.allow_urls);
    existing.deny_urls.merge(policy.deny_urls);
    for (path, calls) in policy.binaries {
        existing.binaries.entry(path).or_default().merge(calls);
    }
    if let Err(e) = existing.flush(name) {
        warn!("Failed to flush policy {name}: {e}");
    }
    existing
}

/// Pre-computed comparison operators as strings
static COMPARE_OPS: LazyLock<Vec<(Compare, String)>> = LazyLock::new(|| {
    compare::COMPARES
        .iter()
        .map(|op| (*op, op.to_string()))
        .collect()
});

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
                for (op, op_str) in COMPARE_OPS.iter() {
                    // MaskedEqual uses mask~=value
                    if matches!(op, Compare::MaskedEqual)
                        && let Some((lhs, rhs)) = a.split_once(op_str)
                    {
                        args.push(ArgCmp::masked_eq(i, lhs.parse()?, rhs.parse()?));
                        added = true;
                        break;

                    // Others use ==value, >=value, etc
                    } else if let Some(v) = a.strip_prefix(op_str) {
                        args.push(ArgCmp::new(i, *op, v.parse()?));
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

/// Receive a file descriptor from a Unix socket as an `OwnedFd`.
///
/// ## Errors
/// This function will fail if the message cannot be sent.
pub fn receive_fd(listener: &UnixListener) -> Result<Option<(OwnedFd, String)>, io::Error> {
    listener.set_nonblocking(true)?;

    let fd = listener.as_fd();
    let mut fds = [PollFd::new(fd, PollFlags::POLLIN)];
    let res = poll(&mut fds, PollTimeout::from(1000u16))?;

    let stream = if res == 0 {
        None
    } else {
        match listener.accept() {
            Ok((stream, _addr)) => Some(stream),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => None,
            Err(e) => return Err(e),
        }
    };

    if let Some(stream) = stream {
        let mut buf = [0u8; 256];
        let pair = || -> Result<Option<(OwnedFd, usize)>, Errno> {
            let raw_fd = stream.as_raw_fd();

            let mut io = [IoSliceMut::new(&mut buf)];
            let mut msg_space = nix::cmsg_space!([RawFd; 1]);
            let msg = recvmsg::<()>(raw_fd, &mut io, Some(&mut msg_space), MsgFlags::empty())?;
            for cmsg in msg.cmsgs()? {
                if let ControlMessageOwned::ScmRights(fds) = cmsg
                    && let Some(fd) = fds.first()
                {
                    let owned_fd = unsafe { OwnedFd::from_raw_fd(*fd) };
                    return Ok(Some((owned_fd, msg.bytes)));
                }
            }
            Ok(None)
        }()?;

        if let Some((fd, bytes)) = pair {
            let name = String::from_utf8_lossy(&buf[..bytes])
                .trim_end_matches(char::from(0))
                .to_owned();
            return Ok(Some((fd, name)));
        }
    }
    Ok(None)
}
