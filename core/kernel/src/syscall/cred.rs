//! Credential syscalls for user and group IDs, supplementary groups, capabilities (rules in
//! [`crate::cred`]), and Linux Security Modules (LSMs). The caller's user namespace maps user
//! and group IDs. Reads return 65534 for unmapped IDs, and an unmapped input ID gives EINVAL.

use std::mem::size_of_val;

use appine_engine::PAGE_SIZE;

use super::{SysResult, get, put};
use crate::cred::{Cred, NGROUPS_MAX};
use crate::errno::Errno;
use crate::kernel::Cx;
use crate::uaccess::UserSlice;

// ---- Id syscalls ----

pub(super) fn getuid(cx: &mut Cx<'_>, effective: bool) -> SysResult {
    let c = cx.cred();
    Ok(c.uid_out(if effective { c.euid } else { c.ruid }) as u64)
}

pub(super) fn getgid(cx: &mut Cx<'_>, effective: bool) -> SysResult {
    let c = cx.cred();
    Ok(c.gid_out(if effective { c.egid } else { c.rgid }) as u64)
}

pub(super) fn setuid(cx: &mut Cx<'_>, uid: u64) -> SysResult {
    let uid = uid_arg(cx, uid)?.ok_or(Errno::EINVAL)?;
    update(cx, |c| c.setuid(uid)).map(|()| 0)
}

pub(super) fn setgid(cx: &mut Cx<'_>, gid: u64) -> SysResult {
    let gid = gid_arg(cx, gid)?.ok_or(Errno::EINVAL)?;
    update(cx, |c| c.setgid(gid)).map(|()| 0)
}

pub(super) fn setreuid(cx: &mut Cx<'_>, r: u64, e: u64) -> SysResult {
    let (r, e) = (uid_arg(cx, r)?, uid_arg(cx, e)?);
    update(cx, |c| c.setreuid(r, e)).map(|()| 0)
}

pub(super) fn setregid(cx: &mut Cx<'_>, r: u64, e: u64) -> SysResult {
    let (r, e) = (gid_arg(cx, r)?, gid_arg(cx, e)?);
    update(cx, |c| c.setregid(r, e)).map(|()| 0)
}

pub(super) fn setresuid(cx: &mut Cx<'_>, r: u64, e: u64, s: u64) -> SysResult {
    let (r, e, s) = (uid_arg(cx, r)?, uid_arg(cx, e)?, uid_arg(cx, s)?);
    update_if_changed(cx, |c| c.setresuid(r, e, s)).map(|()| 0)
}

pub(super) fn setresgid(cx: &mut Cx<'_>, r: u64, e: u64, s: u64) -> SysResult {
    let (r, e, s) = (gid_arg(cx, r)?, gid_arg(cx, e)?, gid_arg(cx, s)?);
    update_if_changed(cx, |c| c.setresgid(r, e, s)).map(|()| 0)
}

/// getresuid, getresgid: the three IDs are written to three addresses.
pub(super) fn getres(cx: &mut Cx<'_>, gid: bool, addrs: [u64; 3]) -> SysResult {
    let c = cx.cred();
    let ids = if gid {
        [c.rgid, c.egid, c.sgid].map(|g| c.gid_out(g))
    } else {
        [c.ruid, c.euid, c.suid].map(|u| c.uid_out(u))
    };
    for (addr, id) in addrs.into_iter().zip(ids) {
        put(cx, addr, id.to_le_bytes())?;
    }
    Ok(0)
}

/// setfsuid: an unmapped ID is silently ignored like a disallowed one; returns the old fsuid
/// (mapped).
pub(super) fn setfsuid(cx: &mut Cx<'_>, uid: u64) -> SysResult {
    let uid = uid_arg(cx, uid).ok().flatten();
    update_if_changed(cx, |c| {
        let old = c.setfsuid(uid);
        Ok(c.uid_out(old) as u64)
    })
}

pub(super) fn setfsgid(cx: &mut Cx<'_>, gid: u64) -> SysResult {
    let gid = gid_arg(cx, gid).ok().flatten();
    update_if_changed(cx, |c| {
        let old = c.setfsgid(gid);
        Ok(c.gid_out(old) as u64)
    })
}

pub(super) fn getgroups(cx: &mut Cx<'_>, size: i32, list: u64) -> SysResult {
    let cred = cx.cred();
    let groups: Vec<u32> = cred.groups.iter().map(|&g| cred.gid_out(g)).collect();
    let size = usize::try_from(size).map_err(|_| Errno::EINVAL)?;
    if size == 0 {
        return Ok(groups.len() as u64);
    }
    if size < groups.len() {
        return Err(Errno::EINVAL);
    }
    for (i, gid) in groups.iter().enumerate() {
        put(cx, list + 4 * i as u64, gid.to_le_bytes())?;
    }
    Ok(groups.len() as u64)
}

pub(super) fn setgroups(cx: &mut Cx<'_>, size: i32, list: u64) -> SysResult {
    // Linux's sys_setgroups checks may_setgroups() (EPERM) before gidsetsize (EINVAL),
    // copying the full list from user space (EFAULT), and mapping each gid (EINVAL).
    if !cx.cred().may_setgroups() {
        return Err(Errno::EPERM);
    }
    let size = usize::try_from(size)
        .ok()
        .filter(|&n| n <= NGROUPS_MAX)
        .ok_or(Errno::EINVAL)?;
    let mut raw = vec![0u8; size * 4];
    if !raw.is_empty() {
        cx.mm().read(UserSlice::new(list, raw.len()), &mut raw)?;
    }
    let mut groups = Vec::with_capacity(size);
    for chunk in raw.chunks_exact(4) {
        let gid = u32::from_le_bytes(chunk.try_into().unwrap());
        groups.push(gid_arg(cx, gid as u64)?.ok_or(Errno::EINVAL)?);
    }
    update(cx, |c| c.setgroups(groups)).map(|()| 0)
}

/// Converts a user ID argument to a kernel ID: -1 is `None`, unmapped is EINVAL (`uid_valid`
/// after `make_kuid`).
fn uid_arg(cx: &Cx<'_>, id: u64) -> Result<Option<u32>, Errno> {
    id_arg(id)
        .map(|id| cx.cred().uid_in(id).ok_or(Errno::EINVAL))
        .transpose()
}

/// Converts a group ID argument to a kernel ID, with the same rules as [`uid_arg`].
fn gid_arg(cx: &Cx<'_>, id: u64) -> Result<Option<u32>, Errno> {
    id_arg(id)
        .map(|id| cx.cred().gid_in(id).ok_or(Errno::EINVAL))
        .transpose()
}

/// An ID argument meaning "unchanged" (-1) is `None`.
fn id_arg(id: u64) -> Option<u32> {
    (id as u32 != u32::MAX).then_some(id as u32)
}

// ---- Capabilities ----

/// Versions for capget and capset: v1 has only the low 32 bits, v2 and v3 have two 32-bit sets.
const CAPABILITY_VERSION_1: u32 = 0x1998_0330;
const CAPABILITY_VERSION_2: u32 = 0x2007_1026;
const CAPABILITY_VERSION_3: u32 = 0x2008_0522;

pub(super) fn capget(cx: &mut Cx<'_>, hdr: u64, data: u64) -> SysResult {
    let header = cap_header(cx, hdr);
    // A null data pointer only probes the version: an unknown version also returns 0 after the
    // kernel's version is written back, and the pid is ignored (Linux's capget;
    // moby/sys/capability gets the version this way, and podman and runc both use it)
    if data == 0 {
        return match header {
            Ok(_) | Err(Errno::EINVAL) => Ok(0),
            Err(e) => Err(e),
        };
    }
    let (words, pid) = header?;
    if pid < 0 {
        return Err(Errno::EINVAL);
    }
    let cred = if pid == 0 {
        cx.cred()
    } else {
        // The thread's own, or a main thread's that has ended and is still a zombie
        cx.kr().cred_of(cx.pid_in(pid)).ok_or(Errno::ESRCH)?
    };
    for i in 0..words {
        let mut b = [0u8; 12];
        for (j, set) in [cred.cap_effective, cred.cap_permitted, cred.cap_inheritable]
            .into_iter()
            .enumerate()
        {
            b[j * 4..j * 4 + 4].copy_from_slice(&((set >> (32 * i)) as u32).to_le_bytes());
        }
        put(cx, data + 12 * i as u64, b)?;
    }
    Ok(0)
}

pub(super) fn capset(cx: &mut Cx<'_>, hdr: u64, data: u64) -> SysResult {
    let (words, pid) = cap_header(cx, hdr)?;
    if pid != 0 && cx.pid_in(pid) != cx.tid() {
        return Err(Errno::EPERM);
    }
    let mut sets = [0u64; 3];
    for i in 0..words {
        let b: [u8; 12] = get(cx, data + 12 * i as u64)?;
        for (j, set) in sets.iter_mut().enumerate() {
            let word = u32::from_le_bytes(b[j * 4..j * 4 + 4].try_into().unwrap());
            *set |= (word as u64) << (32 * i);
        }
    }
    let [effective, permitted, inheritable] = sets;
    update(cx, |c| c.capset(effective, permitted, inheritable)).map(|()| 0)
}

/// Header of capget and capset: checks the version (when unknown, writes back the kernel's
/// version and returns EINVAL), and returns the number of data sets and the pid.
fn cap_header(cx: &Cx<'_>, hdr: u64) -> Result<(usize, i32), Errno> {
    let h: [u8; 8] = get(cx, hdr)?;
    let version = u32::from_le_bytes(h[..4].try_into().unwrap());
    let pid = i32::from_le_bytes(h[4..].try_into().unwrap());
    match version {
        CAPABILITY_VERSION_1 => Ok((1, pid)),
        CAPABILITY_VERSION_2 | CAPABILITY_VERSION_3 => Ok((2, pid)),
        _ => {
            put(cx, hdr, CAPABILITY_VERSION_3.to_le_bytes())?;
            Err(Errno::EINVAL)
        }
    }
}

// ---- LSM syscalls ----

const LSM_ID_UNDEF: u64 = 0;
const LSM_ID_CAPABILITY: u64 = 100;
const ACTIVE_LSMS: [u64; 1] = [LSM_ID_CAPABILITY];
const LSM_ATTR_UNDEF: u32 = 0;
const LSM_FLAG_SINGLE: u32 = 1;
const LSM_CTX_SIZE: usize = size_of::<[u64; 4]>();

/// Queries the caller's LSM attribute. Capability has no get hook, so a valid query
/// writes back size zero and returns `EOPNOTSUPP`.
pub(super) fn lsm_get_self_attr(
    cx: &mut Cx<'_>,
    attr: u32,
    ctx: u64,
    size: u64,
    flags: u32,
) -> SysResult {
    if attr == LSM_ATTR_UNDEF || size == 0 {
        return Err(Errno::EINVAL);
    }
    // Linux reads the size before checking flags, even with no getselfattr hooks.
    get::<4>(cx, size)?;
    if flags & !LSM_FLAG_SINGLE != 0 {
        return Err(Errno::EINVAL);
    }
    if flags == LSM_FLAG_SINGLE {
        if ctx == 0 {
            return Err(Errno::EINVAL);
        }
        let header = get::<LSM_CTX_SIZE>(cx, ctx)?;
        let (id, _, _) = lsm_ctx_header(&header);
        if id == LSM_ID_UNDEF {
            return Err(Errno::EINVAL);
        }
    }
    put(cx, size, 0u32.to_le_bytes())?;
    Err(Errno::EOPNOTSUPP)
}

/// Validates the caller's LSM context. A valid update returns `EOPNOTSUPP` because
/// capability has no set hook.
pub(super) fn lsm_set_self_attr(
    cx: &mut Cx<'_>,
    _attr: u32,
    ctx: u64,
    size: u32,
    flags: u32,
) -> SysResult {
    if flags != 0 {
        return Err(Errno::EINVAL);
    }
    let size = size as usize;
    if size > PAGE_SIZE as usize {
        return Err(Errno::E2BIG);
    }
    if size < LSM_CTX_SIZE {
        return Err(Errno::EINVAL);
    }
    // Linux copies the entire supplied buffer before interpreting its header.
    let mut buf = [0u8; PAGE_SIZE as usize];
    cx.mm().read(UserSlice::new(ctx, size), &mut buf[..size])?;
    let (_, len, ctx_len) = lsm_ctx_header(buf.first_chunk().unwrap());
    let required = (LSM_CTX_SIZE as u64)
        .checked_add(ctx_len)
        .ok_or(Errno::EINVAL)?;
    if len > size as u64 || len < required {
        return Err(Errno::EINVAL);
    }
    Err(Errno::EOPNOTSUPP)
}

/// Decodes the ID, total length and context length from a guest `struct lsm_ctx`.
fn lsm_ctx_header(raw: &[u8; LSM_CTX_SIZE]) -> (u64, u64, u64) {
    let (words, _) = raw.as_chunks::<8>();
    // The second word holds the module-specific flags.
    (
        u64::from_le_bytes(words[0]),
        u64::from_le_bytes(words[2]),
        u64::from_le_bytes(words[3]),
    )
}

/// Writes the required byte count before copying the active LSM IDs and returns the module count.
pub(super) fn lsm_list_modules(cx: &mut Cx<'_>, ids: u64, size: u64, flags: u32) -> SysResult {
    if flags != 0 {
        return Err(Errno::EINVAL);
    }
    let user_size = u32::from_le_bytes(get(cx, size)?);
    let total_size = size_of_val(&ACTIVE_LSMS) as u32;
    put(cx, size, total_size.to_le_bytes())?;
    if total_size > user_size {
        return Err(Errno::E2BIG);
    }
    for (i, id) in ACTIVE_LSMS.iter().enumerate() {
        put(cx, ids + (i * size_of_val(id)) as u64, id.to_le_bytes())?;
    }
    Ok(ACTIVE_LSMS.len() as u64)
}

// ---- Committing credentials ----

/// Modifies the current thread's credentials: if `f` fails, the credentials stay unchanged. As
/// with Linux's `commit_creds`, when the effective or filesystem user or group changes, or new
/// capabilities are gained, the process is no longer dumpable (the files in `/proc/<pid>` then
/// belong to root), and the thread's children no longer get a signal when it exits.
fn update<T>(cx: &Cx<'_>, f: impl FnOnce(&mut Cred) -> Result<T, Errno>) -> Result<T, Errno> {
    apply(cx, true, f)
}

/// setres[ug]id and setfs[ug]id skip commit_creds on a no-op, preserving f_cred identity.
fn update_if_changed<T>(
    cx: &Cx<'_>,
    f: impl FnOnce(&mut Cred) -> Result<T, Errno>,
) -> Result<T, Errno> {
    apply(cx, false, f)
}

fn apply<T>(
    cx: &Cx<'_>,
    commit_noop: bool,
    f: impl FnOnce(&mut Cred) -> Result<T, Errno>,
) -> Result<T, Errno> {
    let old = cx.cred();
    let mut cred = old.clone();
    let result = f(&mut cred)?;
    if commit_noop || cred != old {
        let ids = |c: &Cred| (c.euid, c.egid, c.fsuid, c.fsgid);
        if ids(&cred) != ids(&old) || cred.cap_permitted & !old.cap_permitted != 0 {
            let mode = crate::coredump::suid_dumpable(cx.kr());
            cx.t.group.borrow_mut().set_dumpable_mode(mode);
            cx.task.pdeathsig.set(0);
        }
        cx.set_cred(cred);
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coredump::{SUID_DUMP_DISABLE, SUID_DUMP_USER};
    use crate::syscall::fs::tests::with_guest;
    use appine_engine::prot;

    fn write_lsm_ctx(cx: &Cx<'_>, ctx: u64, id: u64, flags: u64, len: u64, ctx_len: u64) {
        for (i, word) in [id, flags, len, ctx_len].into_iter().enumerate() {
            put(cx, ctx + i as u64 * 8, word.to_le_bytes()).unwrap();
        }
    }

    #[test]
    fn lsm_list_modules_publishes_size_before_ids() {
        with_guest(1000, |cx, size, _| {
            let ids = size + 8;
            let unmapped = size + 2 * PAGE_SIZE;
            for capacity in [8u32, 64] {
                put(cx, size, capacity.to_le_bytes()).unwrap();
                put(cx, ids, [0xff; 16]).unwrap();
                assert_eq!(lsm_list_modules(cx, ids, size, 0), Ok(1));
                assert_eq!(get(cx, size).unwrap(), 8u32.to_le_bytes());
                assert_eq!(get(cx, ids).unwrap(), 100u64.to_le_bytes());
                assert_eq!(get(cx, ids + 8).unwrap(), [0xff; 8]);
            }
            assert_eq!(lsm_list_modules(cx, 0, 0, 1), Err(Errno::EINVAL));
            put(cx, size, 64u32.to_le_bytes()).unwrap();
            assert_eq!(lsm_list_modules(cx, ids, size, 1), Err(Errno::EINVAL));
            assert_eq!(get(cx, size).unwrap(), 64u32.to_le_bytes());
            for bad in [0, unmapped] {
                assert_eq!(lsm_list_modules(cx, ids, bad, 0), Err(Errno::EFAULT));
                put(cx, size, 64u32.to_le_bytes()).unwrap();
                assert_eq!(lsm_list_modules(cx, bad, size, 0), Err(Errno::EFAULT));
                assert_eq!(get(cx, size).unwrap(), 8u32.to_le_bytes());
            }
            put(cx, ids, [0xff; 8]).unwrap();
            for dst in [0, unmapped, ids] {
                for capacity in [0u32, 4] {
                    put(cx, size, capacity.to_le_bytes()).unwrap();
                    assert_eq!(lsm_list_modules(cx, dst, size, 0), Err(Errno::E2BIG));
                    assert_eq!(get(cx, size).unwrap(), 8u32.to_le_bytes());
                    assert_eq!(get(cx, ids).unwrap(), [0xff; 8]);
                }
            }
        });
    }

    #[test]
    fn lsm_read_only_outputs_fault_at_writeback() {
        with_guest(1000, |cx, size, _| {
            let ro = size + PAGE_SIZE;
            put(cx, ro, 0u32.to_le_bytes()).unwrap();
            put(cx, ro + 4, 64u32.to_le_bytes()).unwrap();
            cx.mm_mut().mprotect(ro, PAGE_SIZE, prot::READ).unwrap();
            put(cx, size, 64u32.to_le_bytes()).unwrap();
            assert_eq!(lsm_list_modules(cx, ro, size, 0), Err(Errno::EFAULT));
            assert_eq!(get(cx, size).unwrap(), 8u32.to_le_bytes());
            let ctx = size + 8;
            write_lsm_ctx(cx, ctx, 999, 0, 32, 0);
            for ro_size in [ro, ro + 4] {
                assert_eq!(lsm_list_modules(cx, ctx, ro_size, 0), Err(Errno::EFAULT));
                assert_eq!(get(cx, ctx).unwrap(), 999u64.to_le_bytes());
                for flags in [2, 3] {
                    assert_eq!(
                        lsm_get_self_attr(cx, 100, ctx, ro_size, flags),
                        Err(Errno::EINVAL)
                    );
                }
                for flags in [0, LSM_FLAG_SINGLE] {
                    assert_eq!(
                        lsm_get_self_attr(cx, 100, ctx, ro_size, flags),
                        Err(Errno::EFAULT)
                    );
                }
            }
        });
    }

    #[test]
    fn lsm_get_checks_size_then_flags_then_single_header() {
        with_guest(1000, |cx, size, _| {
            let end = size + 2 * PAGE_SIZE;
            put(cx, size, 64u32.to_le_bytes()).unwrap();
            for (attr, ctx, size_ptr, flags, errno) in [
                (0, end, end, 2, Errno::EINVAL),
                (0, end, size, 1, Errno::EINVAL),
                (100, end, 0, 1, Errno::EINVAL),
                (100, end, 0, 2, Errno::EINVAL),
                (100, 0, end, 1, Errno::EFAULT),
                (100, end, end, 2, Errno::EFAULT),
                (100, end, size, 2, Errno::EINVAL),
                (100, end, size, 3, Errno::EINVAL),
                (100, 0, size, 1, Errno::EINVAL),
                (100, end, size, 1, Errno::EFAULT),
            ] {
                assert_eq!(
                    lsm_get_self_attr(cx, attr, ctx, size_ptr, flags),
                    Err(errno)
                );
                assert_eq!(get(cx, size).unwrap(), 64u32.to_le_bytes());
            }

            write_lsm_ctx(cx, end - 32, 0, 1, u64::MAX, u64::MAX);
            assert_eq!(
                lsm_get_self_attr(cx, 100, end - 32, size, 1),
                Err(Errno::EINVAL)
            );
            assert_eq!(get(cx, size).unwrap(), 64u32.to_le_bytes());
            for capacity in [0u32, 64] {
                put(cx, size, capacity.to_le_bytes()).unwrap();
                put(cx, end - 8, 100u64.to_le_bytes()).unwrap();
                assert_eq!(
                    lsm_get_self_attr(cx, 100, end - 8, size, 1),
                    Err(Errno::EFAULT)
                );
                assert_eq!(get(cx, size).unwrap(), capacity.to_le_bytes());
                for id in [100, 999] {
                    put(cx, size, capacity.to_le_bytes()).unwrap();
                    write_lsm_ctx(cx, end - 32, id, 1, u64::MAX, u64::MAX);
                    assert_eq!(
                        lsm_get_self_attr(cx, 100, end - 32, size, 1),
                        Err(Errno::EOPNOTSUPP)
                    );
                    assert_eq!(get(cx, size).unwrap(), 0u32.to_le_bytes());
                }
            }
        });
    }

    #[test]
    fn lsm_get_without_single_ignores_ctx_for_all_attributes() {
        with_guest(1000, |cx, size, _| {
            for attr in 99..=106 {
                for ctx in [size + 8, 0, size + 2 * PAGE_SIZE] {
                    put(cx, size, 64u32.to_le_bytes()).unwrap();
                    assert_eq!(
                        lsm_get_self_attr(cx, attr, ctx, size, 0),
                        Err(Errno::EOPNOTSUPP)
                    );
                    assert_eq!(get(cx, size).unwrap(), 0u32.to_le_bytes());
                }
            }
        });
    }

    #[test]
    fn lsm_set_validates_flags_and_size_before_copying_the_full_buffer() {
        with_guest(1000, |cx, base, _| {
            let end = base + 2 * PAGE_SIZE;
            for flags in [LSM_FLAG_SINGLE, 2] {
                for size in [0, 32, 4097] {
                    assert_eq!(
                        lsm_set_self_attr(cx, 100, end, size, flags),
                        Err(Errno::EINVAL)
                    );
                }
            }
            for size in [4097, u32::MAX] {
                assert_eq!(lsm_set_self_attr(cx, 100, end, size, 0), Err(Errno::E2BIG));
            }
            for size in [0, 16, 31] {
                assert_eq!(lsm_set_self_attr(cx, 100, end, size, 0), Err(Errno::EINVAL));
            }
            write_lsm_ctx(cx, end - 32, 100, 0, 32, 0);
            for (ctx, size) in [(0, 32), (end, 32), (end - 32, 64)] {
                assert_eq!(lsm_set_self_attr(cx, 100, ctx, size, 0), Err(Errno::EFAULT));
            }
        });
    }

    #[test]
    fn lsm_set_checks_context_lengths_before_hook_lookup() {
        with_guest(1000, |cx, ctx, _| {
            for (size, len, ctx_len) in [
                (32, 0, 0),
                (32, 31, 0),
                (32, 33, 0),
                (32, 32, 1),
                (64, 40, u64::MAX),
                (4096, 4096, 4065),
            ] {
                write_lsm_ctx(cx, ctx, 100, 0, len, ctx_len);
                assert_eq!(
                    lsm_set_self_attr(cx, 100, ctx, size, 0),
                    Err(Errno::EINVAL),
                    "size={size} len={len} ctx_len={ctx_len}"
                );
            }
            for (attr, id, size, len, ctx_len) in [
                (100, 100, 32, 32, 0),
                (0, 0, 64, 32, 0),
                (999, 100, 64, 40, 1),
                (100, 100, 4096, 4096, 4064),
            ] {
                write_lsm_ctx(cx, ctx, id, 7, len, ctx_len);
                assert_eq!(
                    lsm_set_self_attr(cx, attr, ctx, size, 0),
                    Err(Errno::EOPNOTSUPP)
                );
            }
        });
    }

    #[test]
    fn lsm_dispatch_uses_arm64_argument_widths() {
        with_guest(1000, |cx, size, cpu| {
            let ctx = size + 8;
            let high = 1u64 << 32;
            put(cx, size, 64u32.to_le_bytes()).unwrap();
            write_lsm_ctx(cx, ctx, 0, 0, 32, 0);
            for (nr, args, result) in [
                (461, [ctx, size, high, 0], 1),
                (
                    459,
                    [high | 100, ctx, size, high | 1],
                    Errno::EOPNOTSUPP.to_syscall_return(),
                ),
                (
                    460,
                    [100, ctx, high | 32, high],
                    Errno::EOPNOTSUPP.to_syscall_return(),
                ),
            ] {
                cpu.state_mut().x[8] = nr;
                cpu.state_mut().x[..4].copy_from_slice(&args);
                crate::syscall::dispatch(cx, cpu);
                assert_eq!(cpu.state().x[0], result, "syscall {nr}");
            }
            assert_eq!(u64::from_le_bytes(get(cx, ctx).unwrap()), 100);
            assert_eq!(u32::from_le_bytes(get(cx, size).unwrap()), 0);
        });
    }

    #[test]
    fn setres_noop_preserves_fs_ids_dumpable_and_pdeathsig() {
        const ROOT_ID: u64 = 0;
        const FS_ID: u64 = 1000;
        const UNCHANGED: u64 = u32::MAX as u64;
        const SIGTERM: i32 = 15;

        super::super::unix::tests::with_test_cx(|cx, _| {
            assert_eq!(setfsuid(cx, FS_ID), Ok(ROOT_ID));
            assert_eq!(setfsgid(cx, FS_ID), Ok(ROOT_ID));
            cx.t.group.borrow_mut().set_dumpable_mode(SUID_DUMP_USER);
            cx.task.pdeathsig.set(SIGTERM);

            assert_eq!(setresuid(cx, UNCHANGED, UNCHANGED, UNCHANGED), Ok(0));
            assert_eq!(setresgid(cx, UNCHANGED, UNCHANGED, UNCHANGED), Ok(0));
            assert_eq!(setfsuid(cx, UNCHANGED), Ok(FS_ID));
            assert_eq!(setfsgid(cx, UNCHANGED), Ok(FS_ID));
            assert_eq!(cx.t.group.borrow().dumpable_mode(), SUID_DUMP_USER);
            assert_eq!(cx.task.pdeathsig.get(), SIGTERM);

            // An explicit effective ID matching euid still resets a diverged fsuid/fsgid.
            assert_eq!(setresuid(cx, UNCHANGED, ROOT_ID, UNCHANGED), Ok(0));
            assert_eq!(setresgid(cx, UNCHANGED, ROOT_ID, UNCHANGED), Ok(0));
            assert_eq!(setfsuid(cx, UNCHANGED), Ok(ROOT_ID));
            assert_eq!(setfsgid(cx, UNCHANGED), Ok(ROOT_ID));
            assert_eq!(cx.t.group.borrow().dumpable_mode(), SUID_DUMP_DISABLE);
            assert_eq!(cx.task.pdeathsig.get(), 0);
        });
    }
}
