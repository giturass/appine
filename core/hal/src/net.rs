//! Host sockets (the kernel/net map).
//!
//! A guest TCP/UDP socket maps directly to a host socket. Guest and host both use the arm64 Linux
//! ABI, so the byte layouts of sockaddrs, socket options and control messages are identical, and
//! they are passed through byte for byte here. Host sockets are always nonblocking; blocking
//! semantics are emulated by the kernel layer in its common waiting mechanism.

#[cfg(any(not(target_os = "android"), test))]
use std::time::Duration;

use super::last_errno;

// ---- Host sockets ----

/// Creates a nonblocking, close-on-exec host socket.
pub fn socket(domain: i32, ty: i32, protocol: i32) -> Result<i32, i32> {
    let fd = unsafe {
        libc::socket(
            domain,
            ty | libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
            protocol,
        )
    };
    if fd < 0 { Err(last_errno()) } else { Ok(fd) }
}

/// bind(2).
pub fn bind(fd: i32, addr: &[u8]) -> Result<(), i32> {
    check(unsafe { libc::bind(fd, addr.as_ptr().cast(), addr.len() as libc::socklen_t) })
}

/// connect(2). On a nonblocking socket `EINPROGRESS` means the connection is in progress.
pub fn connect(fd: i32, addr: &[u8]) -> Result<(), i32> {
    check(unsafe { libc::connect(fd, addr.as_ptr().cast(), addr.len() as libc::socklen_t) })
}

/// listen(2).
pub fn listen(fd: i32, backlog: i32) -> Result<(), i32> {
    check(unsafe { libc::listen(fd, backlog) })
}

/// accept4(2): the new socket is nonblocking and close-on-exec too. Returns (fd, peer address).
pub fn accept(fd: i32) -> Result<(i32, Vec<u8>), i32> {
    let mut addr = [0u8; 128];
    let mut len = addr.len() as libc::socklen_t;
    let new = unsafe {
        libc::accept4(
            fd,
            addr.as_mut_ptr().cast(),
            &mut len,
            libc::SOCK_NONBLOCK | libc::SOCK_CLOEXEC,
        )
    };
    if new < 0 {
        return Err(last_errno());
    }
    Ok((new, addr[..len as usize].to_vec()))
}

/// getsockname(2) or getpeername(2).
pub fn sockname(fd: i32, peer: bool) -> Result<Vec<u8>, i32> {
    let mut addr = [0u8; 128];
    let mut len = addr.len() as libc::socklen_t;
    let rc = unsafe {
        if peer {
            libc::getpeername(fd, addr.as_mut_ptr().cast(), &mut len)
        } else {
            libc::getsockname(fd, addr.as_mut_ptr().cast(), &mut len)
        }
    };
    check(rc)?;
    Ok(addr[..len as usize].to_vec())
}

/// setsockopt(2).
pub fn setsockopt(fd: i32, level: i32, name: i32, value: &[u8]) -> Result<(), i32> {
    check(unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            value.as_ptr().cast(),
            value.len() as libc::socklen_t,
        )
    })
}

/// getsockopt(2): takes at most `len` bytes.
pub fn getsockopt(fd: i32, level: i32, name: i32, len: usize) -> Result<Vec<u8>, i32> {
    let mut buf = vec![0u8; len];
    let mut l = len as libc::socklen_t;
    check(unsafe { libc::getsockopt(fd, level, name, buf.as_mut_ptr().cast(), &mut l) })?;
    buf.truncate(l as usize);
    Ok(buf)
}

/// Byte offset of the input capacity and output match count in Linux's tcp_ao_getsockopt.
pub const TCP_AO_NKEYS: usize = 272;
pub const TCP_AO_GET_KEYS: i32 = 41;

/// A TCP-AO key dump. Records use the query's stride. Linux returns the native record size
/// in optlen and the total number of matches even for a count-only query.
pub struct TcpAoKeys {
    pub records: Vec<u8>,
    pub record_size: u32,
    pub matched: u32,
}

pub fn get_ao_keys(fd: i32, query: &[u8]) -> Result<TcpAoKeys, i32> {
    const COUNT_END: usize = TCP_AO_NKEYS + 4;
    const MAX_DUMP: usize = 1 << 20;
    let stride = query.len();
    if stride > MAX_DUMP {
        return Err(libc::ENOBUFS);
    }
    // Linux zero-extends a short input struct and writes nkeys even for short strides.
    let mut buf = vec![0; stride.max(COUNT_END)];
    buf[..stride].copy_from_slice(query);
    let requested = u32::from_ne_bytes(buf[TCP_AO_NKEYS..COUNT_END].try_into().unwrap());
    let capacity = requested.min((MAX_DUMP / stride.max(1)) as u32);
    buf[TCP_AO_NKEYS..COUNT_END].copy_from_slice(&capacity.to_ne_bytes());
    buf.resize(buf.len().max(capacity as usize * stride), 0);
    let mut size = stride as libc::socklen_t;
    check(unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            TCP_AO_GET_KEYS,
            buf.as_mut_ptr().cast(),
            &mut size,
        )
    })?;
    let matched = u32::from_ne_bytes(buf[TCP_AO_NKEYS..COUNT_END].try_into().unwrap());
    if matched.min(requested) > capacity {
        return Err(libc::ENOBUFS);
    }
    buf.truncate(matched.min(capacity) as usize * stride);
    Ok(TcpAoKeys {
        records: buf,
        record_size: size,
        matched,
    })
}

/// getsockopt(`SO_GET_FILTER`): the classic BPF program attached to a socket. Linux's
/// `sk_get_filter` takes optlen as a count of instructions, 8 bytes each, and answers the
/// program's count, so the buffer holds `count` instructions (with 0 only the count is asked);
/// a program longer than `count` is `EINVAL`. Returns the count and the instructions copied.
pub fn get_filter(fd: i32, count: u32) -> Result<(u32, Vec<u8>), i32> {
    let mut buf = vec![0u8; count as usize * 8];
    let mut l = count as libc::socklen_t;
    check(unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_GET_FILTER,
            buf.as_mut_ptr().cast(),
            &mut l,
        )
    })?;
    // With a nonzero count the host copied `l` instructions, never more than `count`
    buf.truncate(l.min(count) as usize * 8);
    Ok((l, buf))
}

/// sendmsg(2): an empty `addr` sends to the connected peer. Always adds `MSG_NOSIGNAL`, so a
/// broken connection returns EPIPE instead of the host receiving SIGPIPE.
pub fn sendmsg(
    fd: i32,
    data: &[u8],
    addr: &[u8],
    control: &[u8],
    flags: i32,
) -> Result<usize, i32> {
    let mut iov = [libc::iovec {
        iov_base: data.as_ptr() as *mut libc::c_void,
        iov_len: data.len(),
    }];
    // SAFETY: `data` is valid for reads of `data.len()` bytes for the duration of the call.
    unsafe { sendmsg_raw(fd, &mut iov, addr, control, flags) }
}

/// Vectored sendmsg(2) directly from caller-validated host buffers. Always adds `MSG_NOSIGNAL`.
///
/// # Safety
/// Every `(ptr, len)` in `iovecs` must be valid for reads of `len` bytes for the duration of the
/// call.
pub unsafe fn sendmsg_iov(
    fd: i32,
    iovecs: &[(*const u8, usize)],
    addr: &[u8],
    control: &[u8],
    flags: i32,
) -> Result<usize, i32> {
    with_iovecs(
        iovecs,
        |ptr| ptr as *mut libc::c_void,
        |iov| {
            // SAFETY: Caller guarantees every `(ptr, len)` in `iovecs` is valid for reads of
            // `len` bytes for the duration of the call.
            unsafe { sendmsg_raw(fd, iov, addr, control, flags) }
        },
    )
}

/// Builds a stack-backed `libc::iovec` array (up to 64 spans, heap fallback above) and passes it
/// to `f`.
#[inline]
fn with_iovecs<P: Copy, R>(
    iovecs: &[(P, usize)],
    to_void: impl Fn(P) -> *mut libc::c_void,
    f: impl FnOnce(&mut [libc::iovec]) -> R,
) -> R {
    const STACK_IOV: usize = 64;
    if iovecs.len() <= STACK_IOV {
        let mut iov = [libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        }; STACK_IOV];
        for (dst, &(ptr, len)) in iov.iter_mut().zip(iovecs) {
            dst.iov_base = to_void(ptr);
            dst.iov_len = len;
        }
        f(&mut iov[..iovecs.len()])
    } else {
        let mut iov: Vec<libc::iovec> = iovecs
            .iter()
            .map(|&(ptr, len)| libc::iovec {
                iov_base: to_void(ptr),
                iov_len: len,
            })
            .collect();
        f(&mut iov)
    }
}

/// # Safety
/// Every entry in `iov` must refer to a readable buffer of `iov_len` bytes for the duration of the
/// syscall.
unsafe fn sendmsg_raw(
    fd: i32,
    iov: &mut [libc::iovec],
    addr: &[u8],
    control: &[u8],
    flags: i32,
) -> Result<usize, i32> {
    // SAFETY: `libc::msghdr` is a plain C struct; all-zero is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    if !addr.is_empty() {
        msg.msg_name = addr.as_ptr() as *mut libc::c_void;
        msg.msg_namelen = addr.len() as libc::socklen_t;
    }
    if !iov.is_empty() {
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = iov.len() as _;
    }
    if !control.is_empty() {
        msg.msg_control = control.as_ptr() as *mut libc::c_void;
        msg.msg_controllen = control.len() as _;
    }
    // SAFETY: `iov` (per caller), `addr`, and `control` remain valid for reads during the syscall.
    let n = unsafe { libc::sendmsg(fd, &msg, flags | libc::MSG_NOSIGNAL) };
    if n < 0 {
        Err(last_errno())
    } else {
        Ok(n as usize)
    }
}

/// The result of recvmsg(2).
pub struct Received {
    /// Data length (may exceed the buffer with `MSG_TRUNC`).
    pub len: usize,
    /// Peer address.
    pub addr: Vec<u8>,
    /// Control messages.
    pub control: Vec<u8>,
    /// `msg_flags`.
    pub flags: i32,
}

/// recvmsg(2): reads the data into `buf` and takes at most `control_len` bytes of control
/// messages.
pub fn recvmsg(fd: i32, buf: &mut [u8], control_len: usize, flags: i32) -> Result<Received, i32> {
    recvmsg_opt(fd, buf, control_len, true, flags)
}

/// recvmsg(2) with optional peer-address capture: when `need_addr` is false, `msg_name` is left
/// null so the host skips copying the peer sockaddr and no address `Vec` is allocated; when
/// `control_len == 0`, `msg_control` is left null and no control buffer is allocated.
pub fn recvmsg_opt(
    fd: i32,
    buf: &mut [u8],
    control_len: usize,
    need_addr: bool,
    flags: i32,
) -> Result<Received, i32> {
    let mut iov = [libc::iovec {
        iov_base: buf.as_mut_ptr().cast(),
        iov_len: buf.len(),
    }];
    // SAFETY: `buf` is valid for writes of `buf.len()` bytes for the duration of the call.
    unsafe { recvmsg_raw(fd, &mut iov, control_len, need_addr, flags) }
}

/// Vectored recvmsg(2) directly into caller-validated host buffers.
///
/// # Safety
/// Every `(ptr, len)` in `iovecs` must be valid for writes of `len` bytes for the duration of the
/// call.
pub unsafe fn recvmsg_iov(
    fd: i32,
    iovecs: &[(*mut u8, usize)],
    control_len: usize,
    need_addr: bool,
    flags: i32,
) -> Result<Received, i32> {
    with_iovecs(iovecs, <*mut u8>::cast, |iov| {
        // SAFETY: Caller guarantees every `(ptr, len)` in `iovecs` is valid for writes of `len`
        // bytes for the duration of the call.
        unsafe { recvmsg_raw(fd, iov, control_len, need_addr, flags) }
    })
}

/// Issues `recvmsg(2)` with optional caller-owned scratch buffers for `msg_name` and
/// `msg_control`, returning `(len, addr_len, control_len, msg_flags)` with lengths clamped to the
/// provided buffer capacities.
///
/// # Safety
/// Every entry in `iov` must refer to a writable buffer of `iov_len` bytes for the duration of the
/// syscall.
#[inline]
unsafe fn recvmsg_call(
    fd: i32,
    iov: &mut [libc::iovec],
    addr: Option<&mut [u8]>,
    control: Option<&mut [u8]>,
    flags: i32,
) -> Result<(usize, usize, usize, i32), i32> {
    // SAFETY: `libc::msghdr` is a plain C struct; all-zero is a valid empty header.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    if !iov.is_empty() {
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = iov.len() as _;
    }
    let addr_cap = if let Some(a) = addr {
        msg.msg_name = a.as_mut_ptr().cast();
        msg.msg_namelen = a.len() as libc::socklen_t;
        a.len()
    } else {
        0
    };
    let ctrl_cap = if let Some(c) = control {
        msg.msg_control = c.as_mut_ptr().cast();
        msg.msg_controllen = c.len() as _;
        c.len()
    } else {
        0
    };
    // SAFETY: `iov` (per caller), `addr`, and `control` remain valid for writes during the syscall.
    let n = unsafe { libc::recvmsg(fd, &mut msg, flags) };
    if n < 0 {
        return Err(last_errno());
    }
    let alen = (msg.msg_namelen as usize).min(addr_cap);
    // msg_controllen is size_t in glibc and bionic but socklen_t in musl.
    #[allow(clippy::unnecessary_cast)]
    let clen = (msg.msg_controllen as usize).min(ctrl_cap);
    Ok((n as usize, alen, clen, msg.msg_flags))
}

/// # Safety
/// Every entry in `iov` must refer to a writable buffer of `iov_len` bytes for the duration of the
/// syscall.
unsafe fn recvmsg_raw(
    fd: i32,
    iov: &mut [libc::iovec],
    control_len: usize,
    need_addr: bool,
    flags: i32,
) -> Result<Received, i32> {
    // Fast path for address-less, control-less receives (e.g. TCP read/recv): avoid initializing
    // stack buffers for sockaddr and ancillary data or touching the heap.
    if !need_addr && control_len == 0 {
        // SAFETY: Caller guarantees `iov` buffers are writable for the duration of the syscall.
        let (len, _, _, msg_flags) = unsafe { recvmsg_call(fd, iov, None, None, flags) }?;
        return Ok(Received {
            len,
            addr: Vec::new(),
            control: Vec::new(),
            flags: msg_flags,
        });
    }
    const STACK_CONTROL: usize = 512;
    let mut addr_buf = [0u8; 128];
    let addr_slice = need_addr.then_some(&mut addr_buf[..]);
    let ((len, alen, _, msg_flags), control) = if control_len == 0 {
        // SAFETY: Caller guarantees `iov` buffers are writable for the duration of the syscall.
        let res = unsafe { recvmsg_call(fd, iov, addr_slice, None, flags) }?;
        (res, Vec::new())
    } else if control_len <= STACK_CONTROL {
        let mut stack_ctrl = [0u8; STACK_CONTROL];
        // SAFETY: Caller guarantees `iov` buffers are writable for the duration of the syscall.
        let res = unsafe {
            recvmsg_call(
                fd,
                iov,
                addr_slice,
                Some(&mut stack_ctrl[..control_len]),
                flags,
            )
        }?;
        let ctrl = if res.2 > 0 {
            stack_ctrl[..res.2].to_vec()
        } else {
            Vec::new()
        };
        (res, ctrl)
    } else {
        let mut heap_ctrl = vec![0u8; control_len];
        // SAFETY: Caller guarantees `iov` buffers are writable for the duration of the syscall.
        let res = unsafe { recvmsg_call(fd, iov, addr_slice, Some(&mut heap_ctrl), flags) }?;
        let ctrl = if res.2 > 0 {
            heap_ctrl.truncate(res.2);
            heap_ctrl
        } else {
            Vec::new()
        };
        (res, ctrl)
    };
    let addr = if alen > 0 {
        addr_buf[..alen].to_vec()
    } else {
        Vec::new()
    };
    Ok(Received {
        len,
        addr,
        control,
        flags: msg_flags,
    })
}

/// shutdown(2).
pub fn shutdown(fd: i32, how: i32) -> Result<(), i32> {
    check(unsafe { libc::shutdown(fd, how) })
}

/// Closes a host fd.
pub fn close(fd: i32) {
    unsafe { libc::close(fd) };
}

fn check(rc: libc::c_int) -> Result<(), i32> {
    if rc < 0 { Err(last_errno()) } else { Ok(()) }
}

// ---- Interfaces and routes ----

/// A network interface on the host (for the netlink emulation).
#[derive(Debug, Clone, Default)]
pub struct Interface {
    /// Name.
    pub name: String,
    /// Interface index.
    pub index: u32,
    /// `IFF_*` flags.
    pub flags: u32,
    /// MTU.
    pub mtu: u32,
    /// Hardware address.
    pub mac: Option<[u8; 6]>,
    /// Addresses: (address family, address, prefix length).
    pub addrs: Vec<(i32, Vec<u8>, u8)>,
}

/// The host's network interfaces (getifaddrs).
pub fn interfaces() -> Vec<Interface> {
    let mut list: Vec<Interface> = Vec::new();
    let mut ifa: *mut libc::ifaddrs = std::ptr::null_mut();
    if unsafe { libc::getifaddrs(&mut ifa) } < 0 {
        return list;
    }
    let mut cur = ifa;
    while !cur.is_null() {
        let a = unsafe { &*cur };
        cur = a.ifa_next;
        let name = unsafe { std::ffi::CStr::from_ptr(a.ifa_name) }.to_string_lossy();
        let entry = match list.iter_mut().position(|i| i.name == name.as_ref()) {
            Some(i) => &mut list[i],
            None => {
                list.push(Interface {
                    name: name.into_owned(),
                    index: 0,
                    flags: a.ifa_flags,
                    mtu: if a.ifa_flags & libc::IFF_LOOPBACK as u32 != 0 {
                        65536
                    } else {
                        1500
                    },
                    ..Default::default()
                });
                list.last_mut().unwrap()
            }
        };
        if a.ifa_addr.is_null() {
            continue;
        }
        let family = unsafe { (*a.ifa_addr).sa_family } as i32;
        match family {
            libc::AF_INET => {
                let sin = unsafe { &*(a.ifa_addr as *const libc::sockaddr_in) };
                let mask = unsafe { (a.ifa_netmask as *const libc::sockaddr_in).as_ref() };
                let prefix = mask.map_or(32, |m| prefix_len(&m.sin_addr.s_addr.to_ne_bytes()));
                entry
                    .addrs
                    .push((family, sin.sin_addr.s_addr.to_ne_bytes().to_vec(), prefix));
            }
            libc::AF_INET6 => {
                let sin6 = unsafe { &*(a.ifa_addr as *const libc::sockaddr_in6) };
                let mask = unsafe { (a.ifa_netmask as *const libc::sockaddr_in6).as_ref() };
                let prefix = mask.map_or(128, |m| prefix_len(&m.sin6_addr.s6_addr));
                entry
                    .addrs
                    .push((family, sin6.sin6_addr.s6_addr.to_vec(), prefix));
            }
            libc::AF_PACKET => {
                let ll = unsafe { &*(a.ifa_addr as *const libc::sockaddr_ll) };
                if ll.sll_ifindex > 0 {
                    entry.index = ll.sll_ifindex as u32;
                }
                if ll.sll_halen == 6 {
                    let mut mac = [0u8; 6];
                    mac.copy_from_slice(&ll.sll_addr[..6]);
                    entry.mac = Some(mac);
                }
            }
            _ => {}
        }
    }
    unsafe { libc::freeifaddrs(ifa) };
    // Fallback if the host omitted an AF_PACKET entry for an interface: query its index once.
    for entry in &mut list {
        if entry.index == 0
            && let Ok(name) = std::ffi::CString::new(entry.name.as_str())
        {
            entry.index = unsafe { libc::if_nametoindex(name.as_ptr()) };
        }
    }
    list.sort_by_key(|i| i.index);
    list
}

fn prefix_len(mask: &[u8]) -> u8 {
    mask.iter().map(|b| b.count_ones() as u8).sum()
}

/// The transmit queue length of interface `name` on the host
/// (`/sys/class/net/<interface>/tx_queue_len`); None when it cannot be read (on Android the app
/// may be unable to read these sysfs files).
pub fn tx_queue_len(name: &str) -> Option<u32> {
    if name.is_empty() || name.contains('/') || name.starts_with('.') {
        return None;
    }
    std::fs::read_to_string(format!("/sys/class/net/{name}/tx_queue_len"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

/// One route in the host routing table (the main table), for the routing table emulation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Route {
    /// `AF_INET` or `AF_INET6`.
    pub family: i32,
    /// Destination network: 4 bytes for IPv4, 16 bytes for IPv6.
    pub dst: Vec<u8>,
    /// Prefix length.
    pub prefix: u8,
    /// Gateway; directly connected networks have none.
    pub gateway: Option<Vec<u8>>,
    /// Name of the outgoing interface.
    pub iface: String,
    /// Metric (the metric of `ip route`).
    pub metric: u32,
}

/// Unicast routes in the host's main table, read from the host's `/proc/net/route` and
/// `/proc/net/ipv6_route`. None when they cannot be read (since Android 10 apps cannot read
/// `/proc/net`).
pub fn routes() -> Option<Vec<Route>> {
    let v4 = std::fs::read_to_string("/proc/net/route").ok()?;
    let mut out = parse_route(&v4);
    // Hosts without IPv6 lack this file
    if let Ok(v6) = std::fs::read_to_string("/proc/net/ipv6_route") {
        out.extend(parse_ipv6_route(&v6));
    }
    Some(out)
}

const RTF_GATEWAY: u32 = 0x2;
const RTF_REJECT: u32 = 0x200;
const RTF_ANYCAST: u32 = 0x10_0000;
const RTF_CACHE: u32 = 0x100_0000;
const RTF_LOCAL: u32 = 0x8000_0000;

/// `/proc/net/route` (Linux's `fib_route_seq_show`): only the main table, with addresses printed
/// as little-endian 32-bit words. Unreachable and other reject routes are dropped.
fn parse_route(text: &str) -> Vec<Route> {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    text.lines()
        .skip(1)
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dst, gw, flags, metric, mask) = (
                hex(f.get(1)?)?,
                hex(f.get(2)?)?,
                hex(f.get(3)?)?,
                f.get(6)?,
                hex(f.get(7)?)?,
            );
            (flags & RTF_REJECT == 0).then_some(())?;
            Some(Route {
                family: libc::AF_INET,
                dst: dst.to_le_bytes().to_vec(),
                prefix: mask.count_ones() as u8,
                gateway: (flags & RTF_GATEWAY != 0).then(|| gw.to_le_bytes().to_vec()),
                iface: f[0].to_owned(),
                metric: metric.parse().ok()?,
            })
        })
        .collect()
}

/// `/proc/net/ipv6_route` (Linux's `ipv6_route_native_seq_show`): every table is in it; only
/// unicast routes of the kind in the main table are kept, and local-table addresses, multicast,
/// anycast, cache and reject routes (each table's null routes) are dropped.
fn parse_ipv6_route(text: &str) -> Vec<Route> {
    let addr = |s: &str| -> Option<Vec<u8>> {
        (s.len() == 32)
            .then(|| {
                (0..16)
                    .map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok())
                    .collect()
            })
            .flatten()
    };
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    text.lines()
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (dst, prefix, gw) = (addr(f.first()?)?, hex(f.get(1)?)?, addr(f.get(4)?)?);
            let (metric, flags, iface) = (hex(f.get(5)?)?, hex(f.get(8)?)?, f.get(9)?);
            let rejected = RTF_REJECT | RTF_ANYCAST | RTF_CACHE | RTF_LOCAL;
            (flags & rejected == 0 && dst[0] != 0xff).then_some(())?;
            Some(Route {
                family: libc::AF_INET6,
                dst,
                prefix: prefix as u8,
                gateway: (flags & RTF_GATEWAY != 0).then_some(gw),
                iface: (*iface).to_owned(),
                metric,
            })
        })
        .collect()
}

/// The local address the host chooses when sending to `dst` (4 bytes for IPv4, 16 for IPv6):
/// connects a UDP socket to it without sending a datagram. Without a route, it is connect's error
/// (ENETUNREACH and the like).
pub fn source_for(dst: &[u8]) -> Result<Vec<u8>, i32> {
    let ip: std::net::IpAddr = match dst.len() {
        4 => <[u8; 4]>::try_from(dst).unwrap().into(),
        16 => <[u8; 16]>::try_from(dst).unwrap().into(),
        _ => return Err(libc::EINVAL),
    };
    let family = if ip.is_ipv4() {
        libc::AF_INET
    } else {
        libc::AF_INET6
    };
    let fd = socket(family, libc::SOCK_DGRAM, 0)?;
    let local = connect(fd, &sockaddr(std::net::SocketAddr::new(ip, 53)))
        .and_then(|()| sockname(fd, false));
    close(fd);
    let local = local?;
    Ok(if family == libc::AF_INET {
        local[4..8].to_vec()
    } else {
        local[8..24].to_vec()
    })
}

// ---- DNS ----

pub const DNS_MAX_INFLIGHT: usize = 128;

#[cfg(any(target_os = "android", test))]
mod android_dns;

#[cfg(target_os = "android")]
pub use android_dns::submit_dns;

#[cfg(any(target_os = "android", test))]
type AndroidResNsend = unsafe extern "C" fn(u64, *const u8, usize, u32) -> i32;
#[cfg(any(target_os = "android", test))]
type AndroidResNresult = unsafe extern "C" fn(i32, *mut i32, *mut u8, usize) -> i32;
#[cfg(any(target_os = "android", test))]
type AndroidResCancel = unsafe extern "C" fn(i32);

#[cfg(any(target_os = "android", test))]
struct AndroidResolver {
    send: AndroidResNsend,
    result: AndroidResNresult,
    cancel: AndroidResCancel,
}

#[cfg(target_os = "android")]
impl AndroidResolver {
    fn load() -> Result<Self, i32> {
        // Keep libandroid and its graphics/runtime dependencies out of CLI startup.
        // A successful load keeps the handle open for the lifetime of the cached pointers.
        unsafe {
            let handle = libc::dlopen(c"libandroid.so".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL);
            if handle.is_null() {
                return Err(libc::ENOSYS);
            }
            let send = libc::dlsym(handle, c"android_res_nsend".as_ptr());
            let result = libc::dlsym(handle, c"android_res_nresult".as_ptr());
            let cancel = libc::dlsym(handle, c"android_res_cancel".as_ptr());
            if send.is_null() || result.is_null() || cancel.is_null() {
                libc::dlclose(handle);
                return Err(libc::ENOSYS);
            }
            // These public NDK symbols use the C signatures declared above.
            Ok(Self {
                send: std::mem::transmute::<*mut libc::c_void, AndroidResNsend>(send),
                result: std::mem::transmute::<*mut libc::c_void, AndroidResNresult>(result),
                cancel: std::mem::transmute::<*mut libc::c_void, AndroidResCancel>(cancel),
            })
        }
    }
}

#[cfg(target_os = "android")]
fn android_resolver() -> Result<&'static AndroidResolver, i32> {
    static RESOLVER: std::sync::OnceLock<Result<AndroidResolver, i32>> = std::sync::OnceLock::new();
    RESOLVER
        .get_or_init(AndroidResolver::load)
        .as_ref()
        .map_err(|&err| err)
}

#[cfg(target_os = "android")]
/// Load the same system resolver that DNS queries use, without sending a query.
pub fn preload_android_resolver() -> Result<(), i32> {
    android_resolver().map(|_| ())
}

#[cfg(not(target_os = "android"))]
pub fn submit_dns(
    query: Vec<u8>,
    done: impl FnOnce(&[u8], Result<Vec<u8>, i32>) + Send + 'static,
) -> Result<(), i32> {
    std::thread::Builder::new()
        .name("dns-stub".into())
        .spawn(move || done(&query, dns_query(&query)))
        .map(|_| ())
        .map_err(|_| libc::EAGAIN)
}

/// Hands a DNS query (message) to the host to resolve and returns the answer message (the DNS
/// stub in the kernel/net map).
///
#[cfg(not(target_os = "android"))]
pub fn dns_query(query: &[u8]) -> Result<Vec<u8>, i32> {
    if query.len() < 12 {
        return Err(libc::EINVAL);
    }
    let mut last = libc::EHOSTUNREACH;
    for server in nameservers() {
        match query_server(&server, query) {
            Ok(answer) => return Ok(answer),
            Err(e) => last = e,
        }
    }
    Err(last)
}

/// The name servers in the host's `/etc/resolv.conf` (as sockaddr bytes).
#[cfg(not(target_os = "android"))]
fn nameservers() -> Vec<Vec<u8>> {
    let Ok(conf) = std::fs::read_to_string("/etc/resolv.conf") else {
        return Vec::new();
    };
    conf.lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|a| a.trim().parse::<std::net::IpAddr>().ok())
        .map(|ip| sockaddr(std::net::SocketAddr::new(ip, 53)))
        .take(3)
        .collect()
}

/// Queries one name server over UDP, switching to TCP when the answer is truncated (the TC bit).
#[cfg(not(target_os = "android"))]
fn query_server(server: &[u8], query: &[u8]) -> Result<Vec<u8>, i32> {
    const TIMEOUT: Duration = Duration::from_secs(3);
    let family = u16::from_ne_bytes([server[0], server[1]]) as i32;
    let fd = socket(family, libc::SOCK_DGRAM, 0)?;
    let result = (|| -> Result<Vec<u8>, i32> {
        connect(fd, server)?;
        sendmsg(fd, query, &[], &[], 0)?;
        let mut buf = vec![0u8; 65536];
        // One deadline for the query: datagrams with another ID do not start the wait again
        let deadline = std::time::Instant::now() + TIMEOUT;
        loop {
            wait_fd(fd, libc::POLLIN, deadline)?;
            let r = recvmsg_opt(fd, &mut buf, 0, false, 0)?;
            // Accept only answers with the same ID as the query
            if r.len >= 12 && buf[..2] == query[..2] {
                buf.truncate(r.len);
                return Ok(buf);
            }
        }
    })();
    close(fd);
    let answer = result?;
    if answer[2] & 0x02 == 0 {
        return Ok(answer);
    }
    query_tcp(server, query, TIMEOUT)
}

#[cfg(not(target_os = "android"))]
fn query_tcp(server: &[u8], query: &[u8], timeout: Duration) -> Result<Vec<u8>, i32> {
    let family = u16::from_ne_bytes([server[0], server[1]]) as i32;
    let fd = socket(family, libc::SOCK_STREAM, 0)?;
    let deadline = std::time::Instant::now() + timeout;
    let result = (|| -> Result<Vec<u8>, i32> {
        match connect(fd, server) {
            Err(libc::EINPROGRESS) => wait_fd(fd, libc::POLLOUT, deadline)?,
            r => r?,
        }
        let mut msg = (query.len() as u16).to_be_bytes().to_vec();
        msg.extend_from_slice(query);
        let mut sent = 0;
        while sent < msg.len() {
            wait_fd(fd, libc::POLLOUT, deadline)?;
            sent += sendmsg(fd, &msg[sent..], &[], &[], 0)?;
        }
        let mut answer = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            if answer.len() >= 2 {
                let want = u16::from_be_bytes([answer[0], answer[1]]) as usize + 2;
                if answer.len() >= want {
                    answer.truncate(want);
                    return Ok(answer.split_off(2));
                }
            }
            wait_fd(fd, libc::POLLIN, deadline)?;
            match recvmsg_opt(fd, &mut buf, 0, false, 0)?.len {
                0 => return Err(libc::ECONNRESET),
                n => answer.extend_from_slice(&buf[..n]),
            }
        }
    })();
    close(fd);
    result
}

/// Waits for an fd to become ready; a timeout returns `ETIMEDOUT`.
#[cfg(not(target_os = "android"))]
fn wait_fd(fd: i32, events: i16, deadline: std::time::Instant) -> Result<(), i32> {
    let mut fds = [(fd, events, 0)];
    match poll_until(&mut fds, deadline)? {
        0 => Err(libc::ETIMEDOUT),
        _ => Ok(()),
    }
}

/// Polls until `deadline`, going on after a host signal interrupts the wait (the CLI's SIGWINCH
/// handler, say): an EINTR is not the server failing to answer.
#[cfg(any(not(target_os = "android"), test))]
fn poll_until(fds: &mut [(i32, i16, i16)], deadline: std::time::Instant) -> Result<usize, i32> {
    loop {
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        match super::poll(fds, Some(left)) {
            Err(libc::EINTR) if !left.is_zero() => {}
            r => return r,
        }
    }
}

/// Encodes a `SocketAddr` as sockaddr bytes.
pub fn sockaddr(addr: std::net::SocketAddr) -> Vec<u8> {
    match addr {
        std::net::SocketAddr::V4(a) => {
            let mut b = vec![0u8; 16];
            b[..2].copy_from_slice(&(libc::AF_INET as u16).to_ne_bytes());
            b[2..4].copy_from_slice(&a.port().to_be_bytes());
            b[4..8].copy_from_slice(&a.ip().octets());
            b
        }
        std::net::SocketAddr::V6(a) => {
            let mut b = vec![0u8; 28];
            b[..2].copy_from_slice(&(libc::AF_INET6 as u16).to_ne_bytes());
            b[2..4].copy_from_slice(&a.port().to_be_bytes());
            b[8..24].copy_from_slice(&a.ip().octets());
            b[24..28].copy_from_slice(&a.scope_id().to_ne_bytes());
            b
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `/proc/net/route` and `/proc/net/ipv6_route` in a docker container: only the main table's
    /// unicast routes are kept.
    #[test]
    fn parses_the_host_routing_tables() {
        let v4 = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\t\tMTU\tWindow\tIRTT\n\
                  eth0\t00000000\t010011AC\t0003\t0\t0\t0\t00000000\t0\t0\t0\n\
                  eth0\t000011AC\t00000000\t0001\t0\t0\t0\t0000FFFF\t0\t0\t0\n\
                  eth0\t000013AC\t00000000\t0201\t0\t0\t0\t0000FFFF\t0\t0\t0\n";
        let r = parse_route(v4);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].gateway.as_deref(), Some(&[172, 17, 0, 1][..]));
        assert_eq!((r[0].prefix, &r[0].dst[..]), (0, &[0; 4][..]));
        assert_eq!(
            (r[1].prefix, &r[1].dst[..], r[1].gateway.is_none()),
            (16, &[172, 17, 0, 0][..], true)
        );
        let z = "00000000000000000000000000000000";
        let v6 = format!(
            "{z} 00 {z} 00 {z} ffffffff 00000001 00000000 00200200       lo\n\
             fe800000000000000000000000000000 40 {z} 00 {z} 00000100 00000001 00000000 00000001     eth0\n\
             {z} 00 {z} 00 fe800000000000000000000000000001 00000400 00000001 00000000 00450003     eth0\n\
             00000000000000000000000000000001 80 {z} 00 {z} 00000000 00000002 00000000 80200001       lo\n\
             ff000000000000000000000000000000 08 {z} 00 {z} 00000100 00000001 00000000 00000001     eth0\n"
        );
        let r = parse_ipv6_route(&v6);
        assert_eq!(r.len(), 2);
        assert_eq!(
            (r[0].prefix, r[0].metric, &r[0].iface[..]),
            (64, 256, "eth0")
        );
        assert_eq!(r[0].dst[..2], [0xfe, 0x80]);
        assert_eq!(r[1].gateway.as_ref().map(|g| g[15]), Some(1));
        assert_eq!(r[1].metric, 1024);
    }

    #[test]
    fn recvmsg_opt_and_vectored_io_skip_unused_addr_and_control() {
        // UDP: need_addr=false skips address capture; need_addr=true captures it; control_len
        // works across 0, stack (<=512), and heap (>512) thresholds.
        let srv = socket(libc::AF_INET, libc::SOCK_DGRAM, 0).unwrap();
        let cli = socket(libc::AF_INET, libc::SOCK_DGRAM, 0).unwrap();
        let lo = sockaddr("127.0.0.1:0".parse().unwrap());
        bind(srv, &lo).unwrap();
        let srv_addr = sockname(srv, false).unwrap();
        setsockopt(srv, libc::SOL_IP, libc::IP_PKTINFO, &1i32.to_ne_bytes()).unwrap();

        let mut buf = [0u8; 64];
        assert_eq!(
            recvmsg_opt(srv, &mut buf, 0, false, 0).err(),
            Some(libc::EAGAIN)
        );
        assert_eq!(
            recvmsg_opt(srv, &mut buf, 128, false, 0).err(),
            Some(libc::EAGAIN)
        );

        sendmsg(cli, b"first", &srv_addr, &[], 0).unwrap();
        let r = recvmsg_opt(srv, &mut buf, 0, false, 0).unwrap();
        assert_eq!((r.len, &buf[..r.len]), (5, &b"first"[..]));
        assert!(r.addr.is_empty());
        assert!(r.control.is_empty());

        sendmsg(cli, b"second", &srv_addr, &[], 0).unwrap();
        let r = recvmsg_opt(srv, &mut buf, 128, true, 0).unwrap();
        assert_eq!((r.len, &buf[..r.len]), (6, &b"second"[..]));
        assert_eq!(r.addr.len(), 16);
        assert!(!r.control.is_empty());

        sendmsg(cli, b"third", &srv_addr, &[], 0).unwrap();
        let r = recvmsg_opt(srv, &mut buf, 1024, false, 0).unwrap();
        assert_eq!((r.len, &buf[..r.len]), (5, &b"third"[..]));
        assert!(r.addr.is_empty());
        assert!(!r.control.is_empty());

        close(cli);
        close(srv);

        // TCP: vectored sendmsg_iov / recvmsg_iov round-trip across multiple spans.
        let listener = socket(libc::AF_INET, libc::SOCK_STREAM, 0).unwrap();
        bind(listener, &lo).unwrap();
        listen(listener, 4).unwrap();
        let laddr = sockname(listener, false).unwrap();
        let c = socket(libc::AF_INET, libc::SOCK_STREAM, 0).unwrap();
        match connect(c, &laddr) {
            Ok(()) | Err(libc::EINPROGRESS) => {}
            Err(e) => panic!("connect failed: {e}"),
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let wait_ready = |fd: i32, events: i16| {
            let mut fds = [(fd, events, 0)];
            assert_eq!(poll_until(&mut fds, deadline), Ok(1));
        };
        wait_ready(listener, libc::POLLIN);
        let (s, _) = accept(listener).unwrap();
        wait_ready(c, libc::POLLOUT);

        let p1 = b"hello ";
        let p2 = b"vectored ";
        let p3 = b"world!";
        let tx = [
            (p1.as_ptr(), p1.len()),
            (p2.as_ptr(), p2.len()),
            (p3.as_ptr(), p3.len()),
        ];
        let sent = unsafe { sendmsg_iov(c, &tx, &[], &[], 0) }.unwrap();
        assert_eq!(sent, p1.len() + p2.len() + p3.len());

        wait_ready(s, libc::POLLIN);
        let mut r1 = [0u8; 5];
        let mut r2 = [0u8; 16];
        let rx = [(r1.as_mut_ptr(), r1.len()), (r2.as_mut_ptr(), r2.len())];
        let got = unsafe { recvmsg_iov(s, &rx, 0, false, 0) }.unwrap();
        assert_eq!(got.len, sent);
        assert!(got.addr.is_empty());
        assert!(got.control.is_empty());
        assert_eq!(&r1, b"hello");
        assert_eq!(&r2[..got.len - r1.len()], b" vectored world!");

        // Exercise heap fallback (> 64 spans) in both sendmsg_iov and recvmsg_iov.
        let many_tx: Vec<u8> = (0u8..70).collect();
        let tx_many: Vec<(*const u8, usize)> =
            many_tx.iter().map(|b| (b as *const u8, 1)).collect();
        let sent_many = unsafe { sendmsg_iov(c, &tx_many, &[], &[], 0) }.unwrap();
        assert_eq!(sent_many, many_tx.len());
        wait_ready(s, libc::POLLIN);
        let mut many_rx = vec![0u8; 70];
        let rx_many: Vec<(*mut u8, usize)> =
            many_rx.iter_mut().map(|b| (b as *mut u8, 1)).collect();
        let got_many = unsafe { recvmsg_iov(s, &rx_many, 0, false, 0) }.unwrap();
        assert_eq!(got_many.len, many_tx.len());
        assert_eq!(many_rx, many_tx);

        close(s);
        close(c);
        close(listener);
    }

    #[test]
    fn interfaces_deduplicate_names_and_match_if_nametoindex() {
        let list = interfaces();
        assert!(!list.is_empty(), "expected at least loopback interface");
        let mut names = std::collections::HashSet::new();
        for iface in &list {
            assert!(
                names.insert(iface.name.as_str()),
                "duplicate interface name {}",
                iface.name
            );
            let cname = std::ffi::CString::new(iface.name.as_str()).unwrap();
            let expected = unsafe { libc::if_nametoindex(cname.as_ptr()) };
            assert_eq!(iface.index, expected, "index mismatch for {}", iface.name);
            assert!(iface.index > 0);
        }
        assert!(list.windows(2).all(|w| w[0].index <= w[1].index));
    }
}
