//! Extended attributes (the kernel/xattr map): setxattr, getxattr, listxattr, removexattr, and the
//! variants that act on the symlink itself (`l`) and on an fd (`f`).
//!
//! Store-backed inodes keep extended attributes in the inode store. Overlay reads the visible
//! inode and writes to the upper layer. FUSE forwards requests to its daemon.
//! [`permission`] checks namespace access. Store-backed files validate nonempty
//! `security.capability` values on write and convert them on read with [`FileCaps::xattr_for_reader`].
//! They support two `system.*` attributes, the access and default POSIX ACLs. Stored ACLs use
//! kernel IDs for access checks and inheritance. Reads translate IDs into the reader's namespace.

use super::fs::{AT_FDCWD, attrib_at, attrib_fd, lookup_at};
use super::{SysResult, inotify, read_path};
use crate::cred::{Cred, FileCaps, MAY_READ, MAY_WRITE, XATTR_NAME_CAPS, cap};
use crate::errno::Errno;
use crate::fd::oflags;
use crate::kernel::Cx;
use crate::uaccess::UserSlice;
use crate::vfs::Node;
use crate::vfs::acl::{
    self, ACL_ACCESS, ACL_DEFAULT, ACL_GROUP, ACL_USER, AclEntry, acl_encode, acl_entries,
    acl_valid,
};
use crate::vfs::store::{Ino, Stat, inode_flags, mode};

pub(super) const XATTR_CREATE: u32 = 1;
pub(super) const XATTR_REPLACE: u32 = 2;
/// Maximum name length.
const XATTR_NAME_MAX: usize = 255;
/// Maximum value length.
const XATTR_SIZE_MAX: usize = 65536;
/// Names must carry one of these namespace prefixes.
const NAMESPACES: [&[u8]; 4] = [b"security.", b"system.", b"trusted.", b"user."];
/// The object operated on.
#[derive(Clone, Copy)]
pub(super) enum Target {
    /// A path, and whether to follow the last symlink.
    Path(u64, bool),
    Fd(i32),
}

pub(super) fn setxattr(
    cx: &mut Cx<'_>,
    target: Target,
    name: u64,
    value: u64,
    size: usize,
    flags: u32,
) -> SysResult {
    if flags & !(XATTR_CREATE | XATTR_REPLACE) != 0 {
        return Err(Errno::EINVAL);
    }
    let name = read_name(cx, name)?;
    if size > XATTR_SIZE_MAX {
        return Err(Errno::E2BIG);
    }
    let mut v = vec![0u8; size];
    cx.mm().read(UserSlice::new(value, size), &mut v)?;
    let node = node_of(cx, target)?;
    if let Node::Fuse(_, f) = node {
        return fuse_change(cx, target, &node, f, &name, Some((&v, flags)));
    }
    if name.starts_with(b"system.") {
        return change_acl(cx, target, node, &name, Some(&v));
    }
    let vfs = cx.vfs()?;
    if vfs.readonly(&node) {
        return Err(Errno::EROFS);
    }
    let real = readable_ino(cx, &node, &name)?;
    let st = vfs.store().attrs(real)?;
    if st.flags & inode_flags::PROTECTED != 0 {
        return Err(Errno::EPERM);
    }
    // Program file capabilities: non-empty values validate the header before CAP_SETFCAP
    // (cap_convert_nscap -> EINVAL before EPERM), while empty values skip header conversion
    // but still require CAP_SETFCAP over the inode in permission() before any overlay copy-up.
    if name == XATTR_NAME_CAPS && !v.is_empty() && !FileCaps::valid_xattr(&v) {
        return Err(Errno::EINVAL);
    }
    permission(cx, &st, &name, true)?;
    if name == XATTR_NAME_CAPS && !v.is_empty() {
        v = FileCaps::xattr_to_store(&v, &cx.cred())?;
    }
    let ino = match node {
        Node::Overlay(_, o) => super::fs::copy_up(cx, &vfs, o, crate::vfs::overlay::CopyUp::All)?,
        _ => real,
    };
    vfs.store().set_xattr(
        ino,
        &name,
        &v,
        flags & XATTR_CREATE != 0,
        flags & XATTR_REPLACE != 0,
    )?;
    attrib(cx, target, ino);
    Ok(0)
}

pub(super) fn getxattr(
    cx: &mut Cx<'_>,
    target: Target,
    name: u64,
    value: u64,
    size: usize,
) -> SysResult {
    let name = read_name(cx, name)?;
    let node = node_of(cx, target)?;
    if let Node::Fuse(_, f) = node {
        let vfs = cx.vfs()?;
        super::fuse::xattr_permission(&vfs, &cx.cred(), f, &name, false)?;
        let size = size.min(XATTR_SIZE_MAX);
        return match crate::vfs::fuse::getxattr(cx, &vfs, f, Some(&name), size)? {
            Err(len) => Ok(len as u64),
            Ok(v) => reply(cx, value, size, &v),
        };
    }
    if let Node::Pseudo(_, pseudo) = node {
        let vfs = cx.vfs()?;
        let st = crate::pseudo::stat(&cx.view(&vfs), &pseudo)?;
        if name.starts_with(b"system.") {
            return Err(Errno::EOPNOTSUPP);
        }
        permission(cx, &st, &name, false)?;
        return Err(if pseudo_has_xattr(&pseudo) {
            Errno::ENODATA
        } else {
            Errno::EOPNOTSUPP
        });
    }
    let ino = readable_ino(cx, &node, &name)?;
    let vfs = cx.vfs()?;
    let st = vfs.store().attrs(ino)?;
    // Only the ACL attributes exist under system.*, and symlinks have none (posix_acl_xattr_get)
    if name.starts_with(b"system.") && (!is_acl(&name) || st.kind() == mode::S_IFLNK) {
        return Err(Errno::EOPNOTSUPP);
    }
    permission(cx, &st, &name, false)?;
    let mut v = vfs.store().get_xattr(ino, &name)?;
    if name == XATTR_NAME_CAPS {
        v = FileCaps::xattr_for_reader(&v, &cx.cred())?;
    }
    // ACL entries are kept with kernel IDs and shown in the reader's namespace
    // (posix_acl_fix_xattr_to_user: an unmapped one as -1)
    if is_acl(&name)
        && let Ok(mut entries) = acl_entries(&v)
    {
        let cred = cx.cred();
        for e in &mut entries {
            e.2 = match e.0 {
                ACL_USER => cred.user_ns.uid_map.borrow().up(e.2).unwrap_or(u32::MAX),
                ACL_GROUP => cred.user_ns.gid_map.borrow().up(e.2).unwrap_or(u32::MAX),
                _ => e.2,
            };
        }
        v = acl_encode(&entries);
    }
    reply(cx, value, size, &v)
}

pub(super) fn listxattr(cx: &mut Cx<'_>, target: Target, list: u64, size: usize) -> SysResult {
    // A FUSE daemon's list is passed on as it is (6.1's fuse_listxattr)
    if let Node::Fuse(_, f) = node_of(cx, target)? {
        let vfs = cx.vfs()?;
        vfs.fuse_permission(&cx.cred(), f, 0)?;
        let size = size.min(XATTR_SIZE_MAX);
        return match crate::vfs::fuse::getxattr(cx, &vfs, f, None, size)? {
            Err(len) => Ok(len as u64),
            Ok(v) => reply(cx, list, size, &v),
        };
    }
    let names = match node_of(cx, target)? {
        Node::Store(_, ino) => cx.vfs()?.store().list_xattr(ino)?,
        Node::Pseudo(..) | Node::Fuse(..) => Vec::new(),
        // The overlay's own attributes are not listed (Linux's ovl_listxattr)
        Node::Overlay(_, o) => {
            let vfs = cx.vfs()?;
            let ovl = vfs.overlay();
            let mut names = vfs.store().list_xattr(ovl.node(o).real())?;
            names.retain(|n| !ovl.is_private_xattr(o, n));
            names
        }
    };
    // As in Linux's trusted handler, trusted.* is not listed without CAP_SYS_ADMIN
    let trusted = cx.cred().capable(cap::SYS_ADMIN);
    let mut out = Vec::new();
    for n in names
        .into_iter()
        .filter(|n| trusted || !n.starts_with(b"trusted."))
    {
        out.extend_from_slice(&n);
        out.push(0);
    }
    reply(cx, list, size, &out)
}

pub(super) fn removexattr(cx: &mut Cx<'_>, target: Target, name: u64) -> SysResult {
    let name = read_name(cx, name)?;
    let node = node_of(cx, target)?;
    if let Node::Fuse(_, f) = node {
        return fuse_change(cx, target, &node, f, &name, None);
    }
    if name.starts_with(b"system.") {
        return change_acl(cx, target, node, &name, None);
    }
    let ino = writable_ino(cx, node, &name)?;
    let vfs = cx.vfs()?;
    let store = vfs.store();
    let st = store.attrs(ino)?;
    permission(cx, &st, &name, true)?;
    store.remove_xattr(ino, &name)?;
    attrib(cx, target, ino);
    Ok(0)
}

/// Sets or removes a POSIX ACL on a store or overlay inode. Linux 6.12 treats an empty
/// ACL as removal and ignores `XATTR_CREATE` and `XATTR_REPLACE` for ACLs. Access ACL
/// permissions and the corresponding mode bits change in the same store transaction.
fn change_acl(
    cx: &mut Cx<'_>,
    target: Target,
    node: Node,
    name: &[u8],
    value: Option<&[u8]>,
) -> SysResult {
    let vfs = cx.vfs()?;
    if vfs.readonly(&node) {
        return Err(Errno::EROFS);
    }
    let shown = match node {
        Node::Store(_, ino) => Some(vfs.store().attrs(ino)?),
        Node::Overlay(_, o) => Some(vfs.store().attrs(vfs.overlay().node(o).real())?),
        Node::Pseudo(..) | Node::Fuse(..) => None,
    };
    if shown
        .as_ref()
        .is_some_and(|st| st.flags & inode_flags::PROTECTED != 0)
    {
        return Err(Errno::EPERM);
    }
    if !is_acl(name) {
        return Err(Errno::EOPNOTSUPP);
    }
    let cred = cx.cred();
    let acl = acl_from_user(value.unwrap_or_default(), &cred)?;
    let shown = shown.ok_or(Errno::EOPNOTSUPP)?;
    if shown.kind() == mode::S_IFLNK {
        return Err(Errno::EOPNOTSUPP);
    }
    if name == ACL_DEFAULT && shown.kind() != mode::S_IFDIR {
        return if acl.is_some() {
            Err(Errno::EACCES)
        } else {
            Ok(0)
        };
    }
    if !cred.owns(&shown) {
        return Err(Errno::EPERM);
    }
    if let Some(e) = &acl {
        acl_valid(e)?;
    }
    let tmpfs = super::fs::backing_tmpfs_dev(&vfs, &node).is_some();
    // shmem updates the access mode even on removal. Overlay clears SGID before
    // checking for a missing lower ACL. Direct ext4 removals preserve the mode.
    let update_mode =
        name == ACL_ACCESS && (acl.is_some() || tmpfs || matches!(node, Node::Overlay(..)));
    let clear_sgid = |st: &Stat| {
        update_mode
            && st.mode & mode::S_ISGID != 0
            && !cred.in_group(st.gid)
            && !cred.capable_wrt(st, cap::FSETID)
    };
    if acl.is_none()
        && !clear_sgid(&shown)
        && let Node::Overlay(_, o) = node
        && vfs.overlay().node(o).upper.is_none()
    {
        vfs.store().get_xattr(vfs.overlay().node(o).real(), name)?;
    }
    let ino = writable_ino(cx, node, name)?;
    let store = vfs.store();
    store.transaction(|s| {
        let mut keep = acl.as_deref();
        let mut mode_changed = false;
        if update_mode {
            let st = s.attrs(ino)?;
            let mut perm = st.mode;
            if let Some(entries) = keep {
                perm = (perm & !0o777) | acl::mode_bits(entries);
                keep = keep.filter(|e| acl::extended(e));
            }
            if clear_sgid(&st) {
                perm &= !mode::S_ISGID;
            }
            if perm != st.mode {
                s.set_mode(ino, perm)?;
                mode_changed = true;
            }
        }
        if let Some(entries) = keep {
            s.set_xattr(ino, name, &acl_encode(entries), false, false)
        } else {
            match s.remove_xattr(ino, name) {
                Err(Errno::ENODATA) if tmpfs && !mode_changed => s.touch_ctime(ino),
                Err(Errno::ENODATA) => Ok(()),
                result => result,
            }
        }
    })?;
    attrib(cx, target, ino);
    Ok(0)
}

/// Whether `name` is one of the POSIX ACL attributes.
fn is_acl(name: &[u8]) -> bool {
    name == ACL_ACCESS || name == ACL_DEFAULT
}

/// A zero-length value and a version-2 header with no entries both request removal.
fn acl_value_entries(value: &[u8]) -> Result<Vec<AclEntry>, Errno> {
    if value.is_empty() {
        Ok(Vec::new())
    } else {
        acl_entries(value)
    }
}

/// Maps named users and groups into kernel IDs. An unmapped ID gives EINVAL.
fn acl_from_user(v: &[u8], cred: &Cred) -> Result<Option<Vec<AclEntry>>, Errno> {
    let mut entries = acl_value_entries(v)?;
    for e in &mut entries {
        e.2 = match e.0 {
            ACL_USER => cred.uid_in(e.2).ok_or(Errno::EINVAL)?,
            ACL_GROUP => cred.gid_in(e.2).ok_or(Errno::EINVAL)?,
            _ => e.2,
        };
    }
    Ok((!entries.is_empty()).then_some(entries))
}

/// setxattr (`value` Some) or removexattr on FUSE node `id`: EROFS on a read-only mount, the
/// permission rules, then the daemon. `security.capability` is passed as it is (Linux converts
/// namespaced capabilities first).
fn fuse_change(
    cx: &mut Cx<'_>,
    target: Target,
    node: &Node,
    id: crate::vfs::fuse::FuseId,
    name: &[u8],
    value: Option<(&[u8], u32)>,
) -> SysResult {
    let vfs = cx.vfs()?;
    if vfs.readonly(node) {
        return Err(Errno::EROFS);
    }
    super::fuse::xattr_permission(&vfs, &cx.cred(), id, name, true)?;
    let value = match value {
        Some((bytes, _)) if is_acl(name) => {
            // An empty ACL uses FUSE_REMOVEXATTR. FUSE_SETXATTR for an ACL carries zero flags.
            (!acl_value_entries(bytes)?.is_empty()).then_some((bytes, 0))
        }
        other => other,
    };
    super::fuse::set_xattr(cx, &vfs, id, name, value)?;
    attrib(cx, target, crate::vfs::fuse::key(id));
    Ok(0)
}

fn read_name(cx: &Cx<'_>, addr: u64) -> Result<Vec<u8>, Errno> {
    let name = cx.mm().read_cstr(addr, XATTR_NAME_MAX).map_err(|e| {
        if e == Errno::ENAMETOOLONG {
            Errno::ERANGE
        } else {
            e
        }
    })?;
    if name.is_empty() {
        return Err(Errno::ERANGE);
    }
    if !NAMESPACES.iter().any(|ns| name.starts_with(ns)) {
        return Err(Errno::EOPNOTSUPP);
    }
    Ok(name)
}

/// Finds the object's node; EOPNOTSUPP for files not in a filesystem.
fn node_of(cx: &Cx<'_>, target: Target) -> Result<Node, Errno> {
    match target {
        Target::Path(path, follow) => {
            let path = read_path(cx, path)?;
            lookup_at(cx, AT_FDCWD, &path, follow)
        }
        Target::Fd(fd) => {
            let file = cx.fds().get(fd)?;
            let f = file.borrow();
            if f.flags & oflags::O_PATH != 0 {
                return Err(Errno::EBADF);
            }
            f.node().ok_or(Errno::EOPNOTSUPP)
        }
    }
}

/// The inode whose extended attribute `name` is about to change: EROFS on a read-only mount
/// (Linux's `mnt_want_write`, before the other checks). In an overlay the attribute changes in
/// the upper layer, after a copy-up that needs the permission to change it on what the overlay
/// shows; the overlay's own attributes cannot be changed (EOPNOTSUPP, 6.1's
/// `ovl_own_xattr_set`).
fn writable_ino(cx: &Cx<'_>, node: Node, name: &[u8]) -> Result<Ino, Errno> {
    let vfs = cx.vfs()?;
    if vfs.readonly(&node) {
        return Err(Errno::EROFS);
    }
    let real = readable_ino(cx, &node, name)?;
    if let Node::Overlay(_, o) = node {
        permission(cx, &vfs.store().attrs(real)?, name, true)?;
        return super::fs::copy_up(cx, &vfs, o, crate::vfs::overlay::CopyUp::All);
    }
    Ok(real)
}

/// Whether synthetic node `node` belongs to a filesystem with xattr handlers in Linux 6.1:
/// kernfs-backed filesystems (sysfs, cgroup2) have xattr handlers and answer `ENODATA` for
/// missing attributes, whereas procfs, devpts, nsfs and mqueue have no xattr handlers and answer
/// `EOPNOTSUPP`.
fn pseudo_has_xattr(node: &crate::pseudo::PseudoNode) -> bool {
    matches!(
        crate::pseudo::fs_of(node),
        crate::vfs::Fs::Sys | crate::vfs::Fs::Cgroup
    )
}

/// The inode whose attribute `name` is read: a store node's own, or the one behind an overlay
/// node, whose overlay keeps the attributes with its private prefix to itself (EOPNOTSUPP, as
/// 6.1's `ovl_own_xattr_get`).
fn readable_ino(cx: &Cx<'_>, node: &Node, name: &[u8]) -> Result<Ino, Errno> {
    match *node {
        Node::Overlay(_, o) => {
            let vfs = cx.vfs()?;
            let ovl = vfs.overlay();
            if ovl.is_private_xattr(o, name) {
                return Err(Errno::EOPNOTSUPP);
            }
            Ok(ovl.node(o).real())
        }
        _ => node.ino().ok_or(Errno::EOPNOTSUPP),
    }
}

/// Permission to read (`write` false) or write the extended attribute named `name`:
///
/// - `trusted.*` needs `CAP_SYS_ADMIN`; without it writes are EPERM and reads ENODATA (they are
///   invisible);
/// - `user.*` only on regular files and directories (otherwise writes are EPERM and reads
///   ENODATA); on a sticky directory only the owner may write; reads and writes need read and
///   write permission, respectively, on the file itself;
/// - `security.capability` writes and removals need `CAP_SETFCAP` over the inode (`capable_wrt`),
///   other `security.*` writes need `CAP_SYS_ADMIN`, and reads are unrestricted;
/// - `system.*` (the ACLs) needs the owner or `CAP_FOWNER` to write ([`change_acl`] checks it
///   first), reads are unrestricted.
fn permission(cx: &Cx<'_>, st: &Stat, name: &[u8], write: bool) -> Result<(), Errno> {
    if write && st.flags & inode_flags::PROTECTED != 0 {
        return Err(Errno::EPERM);
    }
    let cred = cx.cred();
    let hidden = if write { Errno::EPERM } else { Errno::ENODATA };
    if name.starts_with(b"trusted.") {
        return if cred.capable(cap::SYS_ADMIN) {
            Ok(())
        } else {
            Err(hidden)
        };
    }
    if name.starts_with(b"user.") {
        let dir = st.kind() == mode::S_IFDIR;
        if !dir && st.kind() != mode::S_IFREG {
            return Err(hidden);
        }
        if dir && st.mode & mode::S_ISVTX != 0 && write && !cred.owns(st) {
            return Err(Errno::EPERM);
        }
        return cred.permission(st, if write { MAY_WRITE } else { MAY_READ });
    }
    if write && name == XATTR_NAME_CAPS {
        return if cred.capable_wrt(st, cap::SETFCAP) {
            Ok(())
        } else {
            Err(Errno::EPERM)
        };
    }
    if write && name.starts_with(b"security.") && !cred.capable(cap::SYS_ADMIN) {
        return Err(Errno::EPERM);
    }
    if write && name.starts_with(b"system.") && !cred.owns(st) {
        return Err(Errno::EPERM);
    }
    Ok(())
}

/// An extended attribute changed: report inotify's IN_ATTRIB.
fn attrib(cx: &Cx<'_>, target: Target, ino: Ino) {
    match target {
        Target::Path(path, follow) if inotify::active(cx.kr()) => {
            if let Ok(path) = read_path(cx, path) {
                attrib_at(cx, ino, AT_FDCWD, &path, follow);
            }
        }
        Target::Path(..) => {}
        Target::Fd(fd) => attrib_fd(cx, fd),
    }
}

/// Writes the result back to the guest: with `size` 0 only the length is returned, and ERANGE if
/// the buffer is too small.
fn reply(cx: &Cx<'_>, buf: u64, size: usize, data: &[u8]) -> SysResult {
    if size == 0 {
        return Ok(data.len() as u64);
    }
    if size < data.len() {
        return Err(Errno::ERANGE);
    }
    cx.mm().write(UserSlice::new(buf, data.len()), data)?;
    Ok(data.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::{Target, getxattr, pseudo_has_xattr, removexattr, setxattr};
    use crate::cred::{UserNs, XATTR_NAME_CAPS, cap};
    use crate::errno::Errno;
    use crate::kernel::Cx;
    use crate::pseudo::{NsKind, PseudoNode};
    use crate::syscall::{
        SysResult,
        fs::tests::{with_guest, write_cstr},
    };
    use crate::uaccess::UserSlice;
    use crate::vfs::{
        Node, ROOT_MOUNT, Vfs, overlay,
        store::{Ino, ROOT, inode_flags},
    };

    fn cap_v2() -> Vec<u8> {
        let mut v = Vec::with_capacity(20);
        for word in [0x0200_0001u32, 1 << cap::NET_RAW, 0, 0, 0] {
            v.extend_from_slice(&word.to_le_bytes());
        }
        v
    }

    fn mount_overlay(vfs: &Vfs) -> (Ino, Ino) {
        let store = vfs.store();
        let lower = store.mkdir(ROOT, b"lower", 0o755, 0, 0).unwrap();
        let upper = store.mkdir(ROOT, b"upper", 0o755, 0, 0).unwrap();
        let merged = store.mkdir(ROOT, b"merged", 0o755, 0, 0).unwrap();
        vfs.new_overlay(
            (
                Node::Store(ROOT_MOUNT, merged),
                Some((Node::ROOT, b"merged".to_vec())),
            ),
            0,
            b"overlay".to_vec(),
            ((Some(upper), vec![lower]), (0, 0), Vec::new()),
            overlay::Options::default(),
        );
        (lower, upper)
    }

    fn call_setxattr(
        cx: &mut Cx<'_>,
        addr: u64,
        path: &[u8],
        name: &[u8],
        value: &[u8],
    ) -> SysResult {
        write_cstr(cx, addr, path);
        write_cstr(cx, addr + 128, name);
        if !value.is_empty() {
            cx.mm()
                .write(UserSlice::new(addr + 256, value.len()), value)
                .unwrap();
        }
        setxattr(
            cx,
            Target::Path(addr, true),
            addr + 128,
            addr + 256,
            value.len(),
            0,
        )
    }

    fn call_removexattr(cx: &mut Cx<'_>, addr: u64, path: &[u8], name: &[u8]) -> SysResult {
        write_cstr(cx, addr, path);
        write_cstr(cx, addr + 128, name);
        removexattr(cx, Target::Path(addr, true), addr + 128)
    }

    fn call_getxattr(
        cx: &mut Cx<'_>,
        addr: u64,
        path: &[u8],
        name: &[u8],
    ) -> Result<Vec<u8>, Errno> {
        write_cstr(cx, addr, path);
        write_cstr(cx, addr + 128, name);
        let len = getxattr(cx, Target::Path(addr, true), addr + 128, addr + 256, 64)? as usize;
        let mut out = vec![0u8; len];
        cx.mm()
            .read(UserSlice::new(addr + 256, len), &mut out)
            .unwrap();
        Ok(out)
    }

    #[test]
    fn only_kernfs_nodes_have_xattr_handlers() {
        for node in [
            PseudoNode::SysDevBlock(7, 0),
            PseudoNode::SysDevBlock(8, 1),
            PseudoNode::SysBlock(0, b""),
            PseudoNode::SysBrif(1, 2),
            PseudoNode::Cgroup(1, b"", 1),
        ] {
            assert!(pseudo_has_xattr(&node), "{node:?}");
        }
        for node in [
            PseudoNode::ProcRoot,
            PseudoNode::PtsRoot(1),
            PseudoNode::NsFile(NsKind::Net, 1),
            PseudoNode::MqRoot(1),
        ] {
            assert!(!pseudo_has_xattr(&node), "{node:?}");
        }
    }

    #[test]
    fn unprivileged_security_capability_writes_and_removals_need_setfcap() {
        with_guest(1000, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            let (lower, upper) = mount_overlay(&vfs);
            let store = vfs.store();
            let tmp = store.lookup(ROOT, b"tmp").unwrap().unwrap();
            let (store_ino, _) = store.create_file(tmp, b"file", 0o755, 1000, 1000).unwrap();
            let (lower_ino, _) = store.create_file(lower, b"bin", 0o755, 1000, 1000).unwrap();
            let caps = cap_v2();
            store
                .set_xattr(store_ino, XATTR_NAME_CAPS, &caps, false, false)
                .unwrap();
            store
                .set_xattr(lower_ino, XATTR_NAME_CAPS, &caps, false, false)
                .unwrap();

            for path in [b"/tmp/file".as_slice(), b"/merged/bin".as_slice()] {
                // Zero-length and valid writes as well as removals require CAP_SETFCAP.
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, b""),
                    Err(Errno::EPERM)
                );
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, &caps),
                    Err(Errno::EPERM)
                );
                assert_eq!(
                    call_removexattr(cx, addr, path, XATTR_NAME_CAPS),
                    Err(Errno::EPERM)
                );
                // Invalid non-empty headers fail EINVAL before CAP_SETFCAP (cap_convert_nscap).
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, b"bad"),
                    Err(Errno::EINVAL)
                );
                assert_eq!(
                    call_getxattr(cx, addr, path, XATTR_NAME_CAPS),
                    Ok(caps.clone())
                );
            }
            // None of the rejected operations may trigger overlay copy-up or corrupt stored caps.
            assert_eq!(store.lookup(upper, b"bin").unwrap(), None);
            assert_eq!(store.get_xattr(store_ino, XATTR_NAME_CAPS).unwrap(), caps);
            assert_eq!(store.get_xattr(lower_ino, XATTR_NAME_CAPS).unwrap(), caps);
        });
    }

    #[test]
    fn privileged_security_capability_empty_and_invalid_values() {
        with_guest(0, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            let (lower, upper) = mount_overlay(&vfs);
            let store = vfs.store();
            let tmp = store.lookup(ROOT, b"tmp").unwrap().unwrap();
            let (store_ino, _) = store.create_file(tmp, b"file", 0o755, 0, 0).unwrap();
            let (lower_ino, _) = store.create_file(lower, b"bin", 0o755, 0, 0).unwrap();
            let caps = cap_v2();
            store
                .set_xattr(store_ino, XATTR_NAME_CAPS, &caps, false, false)
                .unwrap();
            store
                .set_xattr(lower_ino, XATTR_NAME_CAPS, &caps, false, false)
                .unwrap();

            // Immutable/append-only inodes reject writes with EPERM before cap header validation
            // and before overlay copy-up.
            for (ino, path) in [
                (store_ino, b"/tmp/file".as_slice()),
                (lower_ino, b"/merged/bin"),
            ] {
                store.set_flags(ino, inode_flags::IMMUTABLE).unwrap();
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, b"bad"),
                    Err(Errno::EPERM)
                );
                store.set_flags(ino, 0).unwrap();
            }
            assert_eq!(store.lookup(upper, b"bin").unwrap(), None);

            // Invalid non-empty values return EINVAL without triggering overlay copy-up.
            let v1 = [0x0100_0000u32, 1 << cap::NET_RAW, 0]
                .into_iter()
                .flat_map(u32::to_le_bytes)
                .collect::<Vec<_>>();
            for path in [b"/tmp/file".as_slice(), b"/merged/bin".as_slice()] {
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, b"bad"),
                    Err(Errno::EINVAL)
                );
                assert_eq!(
                    call_setxattr(cx, addr, path, XATTR_NAME_CAPS, &v1),
                    Err(Errno::EINVAL)
                );
            }
            assert_eq!(store.lookup(upper, b"bin").unwrap(), None);

            // CAP_SETFCAP in a child userns where the inode's uid/gid are unmapped still gets EPERM.
            let saved = cx.cred();
            let mut ns_cred = saved.clone();
            let child = UserNs::child(&saved.user_ns, 1000, true);
            ns_cred.enter_user_ns(child);
            cx.set_cred(ns_cred);
            assert_eq!(
                call_setxattr(cx, addr, b"/tmp/file", XATTR_NAME_CAPS, b""),
                Err(Errno::EPERM)
            );
            assert_eq!(
                call_setxattr(cx, addr, b"/merged/bin", XATTR_NAME_CAPS, b""),
                Err(Errno::EPERM)
            );
            assert_eq!(store.lookup(upper, b"bin").unwrap(), None);
            cx.set_cred(saved);

            // With CAP_SETFCAP over the inode, Linux 6.12 skips cap_convert_nscap for size == 0
            // and stores an empty xattr, which subsequently reads back as EINVAL.
            assert_eq!(
                call_setxattr(cx, addr, b"/tmp/file", XATTR_NAME_CAPS, b""),
                Ok(0)
            );
            assert_eq!(store.get_xattr(store_ino, XATTR_NAME_CAPS).unwrap(), b"");
            assert_eq!(
                call_getxattr(cx, addr, b"/tmp/file", XATTR_NAME_CAPS),
                Err(Errno::EINVAL)
            );

            assert_eq!(
                call_setxattr(cx, addr, b"/merged/bin", XATTR_NAME_CAPS, b""),
                Ok(0)
            );
            let copied = store.lookup(upper, b"bin").unwrap().unwrap();
            assert_eq!(store.get_xattr(copied, XATTR_NAME_CAPS).unwrap(), b"");
            assert_eq!(store.get_xattr(lower_ino, XATTR_NAME_CAPS).unwrap(), caps);
            assert_eq!(
                call_getxattr(cx, addr, b"/merged/bin", XATTR_NAME_CAPS),
                Err(Errno::EINVAL)
            );
        });
    }
}
