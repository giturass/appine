//! Mount queries use unique IDs. The namespace file's inode number and mountinfo IDs
//! belong to separate ID spaces.

use super::*;
use crate::uaccess::UserSlice;
use crate::vfs::MNT_UNIQUE_ID_OFFSET;

const REQ_VER0: usize = 24;
const REQ_VER1: usize = 32;
const REQ_MAX_SIZE: usize = 4096;
const FIXED_SIZE: usize = 512;
const LSMT_ROOT: u64 = u64::MAX;
const LISTMOUNT_REVERSE: u32 = 1;

fn check_output_range(buf: u64, size: usize) -> Result<(), Errno> {
    const TASK_SIZE_MAX: u64 = 1 << 48;
    if buf
        .checked_add(size as u64)
        .is_none_or(|end| end > TASK_SIZE_MAX)
    {
        return Err(Errno::EFAULT);
    }
    Ok(())
}

/// Byte offsets in Linux 6.12 `struct mnt_id_req` and `struct statmount`.
mod off {
    pub(super) const REQ_SPARE: usize = 4;
    pub(super) const REQ_MNT_ID: usize = 8;
    pub(super) const REQ_PARAM: usize = 16;
    pub(super) const REQ_MNT_NS_ID: usize = 24;

    pub(super) const SIZE: usize = 0;
    pub(super) const MNT_OPTS: usize = 4;
    pub(super) const MASK: usize = 8;
    pub(super) const SB_DEV_MAJOR: usize = 16;
    pub(super) const SB_DEV_MINOR: usize = 20;
    pub(super) const SB_MAGIC: usize = 24;
    pub(super) const SB_FLAGS: usize = 32;
    pub(super) const FS_TYPE: usize = 36;
    pub(super) const MNT_ID: usize = 40;
    pub(super) const MNT_PARENT_ID: usize = 48;
    pub(super) const MNT_ID_OLD: usize = 56;
    pub(super) const MNT_PARENT_ID_OLD: usize = 60;
    pub(super) const MNT_ATTR: usize = 64;
    pub(super) const MNT_PROPAGATION: usize = 72;
    pub(super) const MNT_PEER_GROUP: usize = 80;
    pub(super) const MNT_MASTER: usize = 88;
    pub(super) const PROPAGATE_FROM: usize = 96;
    pub(super) const MNT_ROOT: usize = 104;
    pub(super) const MNT_POINT: usize = 108;
    pub(super) const MNT_NS_ID: usize = 112;
    #[cfg(test)]
    pub(super) const SPARE2: usize = 120;
}

const SB_BASIC: u64 = 0x01;
const MNT_BASIC: u64 = 0x02;
const PROPAGATE_FROM: u64 = 0x04;
const MNT_ROOT: u64 = 0x08;
const MNT_POINT: u64 = 0x10;
const FS_TYPE: u64 = 0x20;
const MNT_NS_ID: u64 = 0x40;
const MNT_OPTS: u64 = 0x80;
const SUPPORTED: u64 =
    SB_BASIC | MNT_BASIC | PROPAGATE_FROM | MNT_ROOT | MNT_POINT | FS_TYPE | MNT_NS_ID | MNT_OPTS;

struct Request {
    id: u64,
    param: u64,
    ns: u64,
}

impl Request {
    fn read(cx: &Cx<'_>, ptr: u64) -> Result<Self, Errno> {
        let size = u32::from_le_bytes(get(cx, ptr)?) as usize;
        if size < REQ_VER0 {
            return Err(Errno::EINVAL);
        }
        if size > REQ_MAX_SIZE {
            return Err(Errno::E2BIG);
        }
        let mut raw = vec![0; size.max(REQ_VER1)];
        cx.mm().read(UserSlice::new(ptr, size), &mut raw[..size])?;
        if raw[REQ_VER1..].iter().any(|&b| b != 0) {
            return Err(Errno::E2BIG);
        }
        if raw[off::REQ_SPARE..off::REQ_MNT_ID] != [0; 4] {
            return Err(Errno::EINVAL);
        }
        let word = |i: usize| u64::from_le_bytes(raw[i..i + 8].try_into().unwrap());
        let id = word(off::REQ_MNT_ID);
        if id <= MNT_UNIQUE_ID_OFFSET {
            return Err(Errno::EINVAL);
        }
        Ok(Self {
            id,
            param: word(off::REQ_PARAM),
            ns: word(off::REQ_MNT_NS_ID),
        })
    }

    fn scope(&self, cx: &Cx<'_>, vfs: &Vfs) -> Result<(Rc<MntNs>, Node), Errno> {
        let own = cx.t.fs.borrow().mnt_ns.clone();
        if self.ns == 0 || self.ns == own.unique_ns_id {
            return Ok((own, cx.root()));
        }
        let ns = vfs.find_unique_ns(self.ns).ok_or(Errno::ENOENT)?;
        if !cx.cred().ns_capable(&ns.owner, cap::SYS_ADMIN) {
            return Err(Errno::ENOENT);
        }
        let root = vfs.ns_root_mount(ns.id).ok_or(Errno::ENOENT)?;
        Ok((ns, root))
    }
}

/// Offsets of variable-length fields are relative to the end of the fixed header.
struct StatMount(Vec<u8>);

impl StatMount {
    fn field<const N: usize>(&mut self, offset: usize, value: [u8; N]) {
        self.0[offset..offset + N].copy_from_slice(&value);
    }

    fn string(&mut self, field: usize, value: &[u8]) {
        self.field(field, ((self.0.len() - FIXED_SIZE) as u32).to_le_bytes());
        self.0.extend_from_slice(value);
        self.0.push(0);
    }

    fn mount_basic(&mut self, vfs: &Vfs, m: &Mount) -> Result<(), Errno> {
        let parent = m.parent().unwrap_or(m.id);
        self.field(off::MNT_ID, m.unique_id.to_le_bytes());
        self.field(
            off::MNT_PARENT_ID,
            vfs.unique_mount_id(parent)?.to_le_bytes(),
        );
        self.field(off::MNT_ID_OLD, m.id.to_le_bytes());
        self.field(off::MNT_PARENT_ID_OLD, parent.to_le_bytes());
        let mut attrs = 0;
        for (attr, ms) in attr::FLAGS {
            if m.flags & ms != 0 {
                attrs |= attr;
            }
        }
        if m.flags & ms::NOATIME != 0 {
            attrs |= attr::NOATIME;
        } else if m.flags & ms::RELATIME == 0 {
            attrs |= attr::STRICTATIME;
        }
        self.field(off::MNT_ATTR, attrs.to_le_bytes());
        let mut prop = 0;
        if m.prop.group != 0 {
            prop |= MS_SHARED;
        }
        if m.prop.master != 0 {
            prop |= MS_SLAVE;
        }
        if m.prop.unbindable {
            prop |= MS_UNBINDABLE;
        }
        if prop == 0 {
            prop = MS_PRIVATE;
        }
        self.field(off::MNT_PROPAGATION, prop.to_le_bytes());
        self.field(off::MNT_PEER_GROUP, u64::from(m.prop.group).to_le_bytes());
        self.field(off::MNT_MASTER, u64::from(m.prop.master).to_le_bytes());
        Ok(())
    }
}

/// Serialize only the field groups defined in the 6.12 statmount ABI.
pub(in crate::syscall) fn statmount(
    cx: &Cx<'_>,
    req: u64,
    buf: u64,
    size: usize,
    flags: u32,
) -> SysResult {
    if flags != 0 {
        return Err(Errno::EINVAL);
    }
    let req = Request::read(cx, req)?;
    let vfs = cx.vfs()?;
    let (ns, root) = req.scope(cx, &vfs)?;
    check_output_range(buf, size)?;
    let mask = req.param & SUPPORTED;
    if size == FIXED_SIZE && mask & (MNT_ROOT | MNT_POINT | FS_TYPE | MNT_OPTS) != 0 {
        return Err(Errno::EOVERFLOW);
    }
    let m = vfs.find_unique_mount(ns.id, req.id).ok_or(Errno::ENOENT)?;
    let view = cx.view(&vfs);
    let visible = vfs.mount_reachable(&view, m.id, &root);
    if !visible && !cx.cred().ns_capable(&ns.owner, cap::SYS_ADMIN) {
        return Err(Errno::EPERM);
    }

    let mut out = StatMount(vec![0; FIXED_SIZE]);
    out.field(off::MASK, mask.to_le_bytes());
    if mask & SB_BASIC != 0 {
        let major = (m.dev >> 8 & 0xfff) | (m.dev >> 32 & !0xfff);
        let minor = (m.dev & 0xff) | (m.dev >> 12 & !0xff);
        out.field(off::SB_DEV_MAJOR, (major as u32).to_le_bytes());
        out.field(off::SB_DEV_MINOR, (minor as u32).to_le_bytes());
        out.field(
            off::SB_MAGIC,
            super::super::fs::fs_magic(m.fs).to_le_bytes(),
        );
        let sb = vfs.sb_flags(&m) & (ms::RDONLY | ms::SYNCHRONOUS | ms::DIRSYNC | ms::LAZYTIME);
        out.field(off::SB_FLAGS, (sb as u32).to_le_bytes());
    }
    if mask & MNT_BASIC != 0 {
        out.mount_basic(&vfs, &m)?;
    }
    if mask & PROPAGATE_FROM != 0 && m.prop.master != 0 {
        let mut group = m.prop.master;
        let mounts = vfs.mounts();
        let mut visited = HashSet::new();
        while group != 0 && visited.insert(group) {
            if mounts.iter().any(|p| {
                p.prop.group == group && p.ns == ns.id && vfs.mount_reachable(&view, p.id, &root)
            }) {
                out.field(off::PROPAGATE_FROM, u64::from(group).to_le_bytes());
                break;
            }
            group = mounts
                .iter()
                .find(|p| p.prop.group == group)
                .map_or(0, |p| p.prop.master);
        }
    }
    if mask & FS_TYPE != 0 {
        out.string(off::FS_TYPE, m.fs.type_name().as_bytes());
    }
    if mask & MNT_ROOT != 0 {
        out.string(off::MNT_ROOT, &vfs.root_path(&view, &m));
    }
    if mask & MNT_POINT != 0 {
        let point = if visible {
            let (path, reached) = vfs.reach(&view, &root, &m.root)?;
            if reached { path } else { Vec::new() }
        } else {
            Vec::new()
        };
        out.string(off::MNT_POINT, &point);
    }
    if mask & MNT_NS_ID != 0 {
        out.field(off::MNT_NS_ID, ns.unique_ns_id.to_le_bytes());
    }
    if mask & MNT_OPTS != 0 {
        out.string(
            off::MNT_OPTS,
            vfs.sb_options(&m).trim_start_matches(',').as_bytes(),
        );
    }
    if out.0.len() > FIXED_SIZE && out.0.len() > size {
        return Err(Errno::EOVERFLOW);
    }
    let len = size.min(out.0.len());
    out.field(off::SIZE, (len as u32).to_le_bytes());
    if len != 0 {
        cx.mm().write(UserSlice::new(buf, len), &out.0[..len])?;
    }
    Ok(0)
}

/// Return a page of unique IDs, with an exclusive cursor in either direction.
pub(in crate::syscall) fn listmount(
    cx: &Cx<'_>,
    req: u64,
    buf: u64,
    count: usize,
    flags: u32,
) -> SysResult {
    if flags & !LISTMOUNT_REVERSE != 0 {
        return Err(Errno::EINVAL);
    }
    if count > 1_000_000 {
        return Err(Errno::EOVERFLOW);
    }
    check_output_range(buf, count * 8)?;
    let req = Request::read(cx, req)?;
    if req.param != 0 && req.param <= MNT_UNIQUE_ID_OFFSET {
        return Err(Errno::EINVAL);
    }
    let vfs = cx.vfs()?;
    let (ns, root) = req.scope(cx, &vfs)?;
    let view = cx.view(&vfs);
    let origin = if req.id == LSMT_ROOT {
        root
    } else {
        let m = vfs.find_unique_mount(ns.id, req.id).ok_or(Errno::ENOENT)?;
        if !vfs.mount_reachable(&view, m.id, &root)
            && !cx.cred().ns_capable(&ns.owner, cap::SYS_ADMIN)
        {
            return Err(Errno::EPERM);
        }
        m.root
    };
    let reverse = flags & LISTMOUNT_REVERSE != 0;
    // is_path_reachable climbs mount parents first. Once a direct child's mountpoint is
    // under the origin, its whole subtree qualifies, including covered mounts.
    let mut ids: Vec<_> = vfs
        .children(origin.mnt())
        .into_iter()
        .filter(|m| vfs.is_under(&view, &m.root, &origin))
        .flat_map(|m| vfs.subtree(m.id))
        .chain(vfs.mount_root(&origin).filter(|_| req.id == LSMT_ROOT))
        .filter_map(|id| vfs.mount(id))
        .filter(|m| m.ns == ns.id)
        .map(|m| m.unique_id)
        .filter(|&id| {
            req.param == 0
                || if reverse {
                    id < req.param
                } else {
                    id >= req.param.wrapping_add(1)
                }
        })
        .collect();
    ids.sort_unstable();
    if reverse {
        ids.reverse();
    }
    ids.truncate(count);
    if !ids.is_empty() {
        let bytes: Vec<_> = ids.iter().flat_map(|id| id.to_le_bytes()).collect();
        cx.mm().write(UserSlice::new(buf, bytes.len()), &bytes)?;
    }
    Ok(ids.len() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::syscall::{
        fs::{
            self,
            tests::{with_guest, write_cstr},
        },
        put,
    };
    use crate::vfs::{DEV_MOUNT, ROOT_MOUNT, SHM_MOUNT};

    fn request(cx: &Cx<'_>, ptr: u64, id: u64, param: u64, ns: u64) {
        put(cx, ptr, (REQ_VER1 as u64).to_le_bytes()).unwrap();
        for (offset, value) in [
            (off::REQ_MNT_ID, id),
            (off::REQ_PARAM, param),
            (off::REQ_MNT_NS_ID, ns),
        ] {
            put(cx, ptr + offset as u64, value.to_le_bytes()).unwrap();
        }
    }

    fn word(cx: &Cx<'_>, ptr: u64) -> u64 {
        u64::from_le_bytes(get(cx, ptr).unwrap())
    }

    #[test]
    fn statmount_layout_masks_sizes_and_request_versions() {
        const LATER_FIELDS: u64 = 0x100 | 0x200 | 0x400 | 0x800 | 0x1000;
        const TRUNCATED_SIZE: usize = off::MNT_ATTR;
        with_guest(0, |cx, req, _| {
            let buf = req + FIXED_SIZE as u64;
            let vfs = cx.vfs().unwrap();
            let id = vfs.unique_mount_id(SHM_MOUNT).unwrap();
            request(cx, req, id, u64::MAX, 0);
            assert_eq!(statmount(cx, req, buf, 1024, 0), Ok(0));
            let raw = get::<1024>(cx, buf).unwrap();
            let field = |i: usize| u32::from_le_bytes(raw[i..i + 4].try_into().unwrap());
            let total = field(off::SIZE) as usize;
            let string = |i| {
                raw[FIXED_SIZE + field(i) as usize..total]
                    .split(|&b| b == 0)
                    .next()
                    .unwrap()
            };
            assert_eq!(word(cx, buf + off::MASK as u64), SUPPORTED);
            assert_eq!(
                word(cx, buf + off::SB_MAGIC as u64),
                crate::syscall::fs::fs_magic(Fs::Tmpfs)
            );
            assert_eq!(word(cx, buf + off::MNT_ID as u64), id);
            assert_eq!(
                word(cx, buf + off::MNT_PARENT_ID as u64),
                vfs.unique_mount_id(DEV_MOUNT).unwrap()
            );
            assert_eq!(
                (field(off::MNT_ID_OLD), field(off::MNT_PARENT_ID_OLD)),
                (SHM_MOUNT, DEV_MOUNT)
            );
            assert_eq!(word(cx, buf + off::MNT_PROPAGATION as u64), MS_PRIVATE);
            assert_eq!(word(cx, buf + off::PROPAGATE_FROM as u64), 0);
            assert_eq!(
                word(cx, buf + off::MNT_NS_ID as u64),
                cx.t.fs.borrow().mnt_ns.unique_ns_id
            );
            assert_eq!(string(off::FS_TYPE), b"tmpfs");
            assert_eq!(string(off::MNT_ROOT), b"/");
            assert_eq!(string(off::MNT_POINT), b"/dev/shm");
            assert_eq!(
                string(off::MNT_OPTS),
                vfs.sb_options(&vfs.mount(SHM_MOUNT).unwrap())
                    .trim_start_matches(',')
                    .as_bytes()
            );
            assert!(raw[off::SPARE2..FIXED_SIZE].iter().all(|&b| b == 0));
            assert_eq!(
                statmount(cx, req, buf, FIXED_SIZE, 0),
                Err(Errno::EOVERFLOW)
            );
            assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 1), Err(Errno::EINVAL));
            request(cx, req, id, MNT_BASIC | LATER_FIELDS, 0);
            put(cx, req, (REQ_VER0 as u32).to_le_bytes()).unwrap();
            put(cx, buf + TRUNCATED_SIZE as u64, [0xff; 8]).unwrap();
            assert_eq!(statmount(cx, req, buf, TRUNCATED_SIZE, 0), Ok(0));
            assert_eq!(word(cx, buf + off::SIZE as u64), TRUNCATED_SIZE as u64);
            assert_eq!(word(cx, buf + off::MASK as u64), MNT_BASIC);
            assert_eq!(word(cx, buf + TRUNCATED_SIZE as u64), u64::MAX);
            assert_eq!(statmount(cx, req, 0, 0, 0), Ok(0));
            for (size, spare, tail, err) in [
                (REQ_VER0 - 1, 0u32, 0, Errno::EINVAL),
                (REQ_MAX_SIZE + 1, 0, 0, Errno::E2BIG),
                (REQ_VER1 + 1, 0, 1, Errno::E2BIG),
                (REQ_VER1, 1, 0, Errno::EINVAL),
            ] {
                put(cx, req, (size as u32).to_le_bytes()).unwrap();
                put(cx, req + off::REQ_SPARE as u64, spare.to_le_bytes()).unwrap();
                put(cx, req + REQ_VER1 as u64, [tail]).unwrap();
                assert_eq!(statmount(cx, req, buf, 1024, 0), Err(err));
                assert_eq!(listmount(cx, req, buf, 0, 0), Err(err));
            }
            request(cx, req, LSMT_ROOT, 0, 0);
            assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Err(Errno::ENOENT));
        });
    }

    #[test]
    fn mount_queries_validate_unique_ids_and_list_cursors() {
        with_guest(0, |cx, req, _| {
            let buf = req + 512;
            for id in [0, 1, 1 << 31] {
                request(cx, req, id, 0, 0);
                assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Err(Errno::EINVAL));
                assert_eq!(listmount(cx, req, buf, 0, 0), Err(Errno::EINVAL));
            }
            for cursor in [5, 1 << 31] {
                request(cx, req, LSMT_ROOT, cursor, 0);
                for flags in [0, LISTMOUNT_REVERSE] {
                    assert_eq!(listmount(cx, req, buf, 1, flags), Err(Errno::EINVAL));
                }
            }
            request(cx, req, LSMT_ROOT, u64::MAX, 0);
            assert_eq!(listmount(cx, req, buf, 1, 0), Ok(1));
            assert_eq!(listmount(cx, req, u64::MAX, 1, 0), Err(Errno::EFAULT));
            assert_eq!(listmount(cx, 0, 0, 1_000_001, 0), Err(Errno::EOVERFLOW));
            request(cx, req, LSMT_ROOT - 1, FS_TYPE, 0);
            assert_eq!(
                statmount(cx, req, u64::MAX, FIXED_SIZE, 0),
                Err(Errno::EFAULT)
            );
            assert_eq!(
                statmount(cx, req, buf, FIXED_SIZE, 0),
                Err(Errno::EOVERFLOW)
            );
            request(cx, req, LSMT_ROOT - 1, 0, 0);
            assert_eq!(listmount(cx, req, buf, 0, 0), Err(Errno::ENOENT));
        });
    }

    #[test]
    fn mount_queries_use_namespace_capability_and_chroot_visibility() {
        with_guest(0, |cx, req, _| {
            let vfs = cx.vfs().unwrap();
            let mut cred = cx.cred();
            cred.enter_user_ns(UserNs::child(&cred.user_ns, 0, true));
            let (ns, ids) = vfs.copy_ns(cx.mnt_ns(), cred.user_ns.clone());
            cx.t.fs.borrow_mut().mnt_ns = ns.clone();
            cx.t.fs
                .borrow_mut()
                .set_root(vfs.ns_root_mount(ns.id).unwrap());
            cx.set_cred(cred);
            let root_id = vfs.unique_mount_id(ids[&ROOT_MOUNT]).unwrap();
            let buf = req + 512;
            write_cstr(cx, req, b"/tmp/inside");
            fs::mkdirat(cx, AT_FDCWD, req, 0o755).unwrap();
            write_cstr(cx, buf, b"tmpfs");
            mount(cx, 0, req, buf, 0, 0).unwrap();
            let inside = lookup_at(cx, AT_FDCWD, b"/tmp/inside", true).unwrap();
            let inside_id = vfs.unique_mount_id(inside.mnt()).unwrap();
            write_cstr(cx, req, b"/tmp");
            fs::chroot(cx, req).unwrap();

            for admin in [true, false] {
                if !admin {
                    let mut cred = cx.cred();
                    cred.cap_effective &= !(1 << cap::SYS_ADMIN);
                    cx.set_cred(cred);
                }
                request(cx, req, LSMT_ROOT, 0, ns.unique_ns_id);
                assert_eq!(listmount(cx, req, buf, 32, 0), Ok(1));
                assert_eq!(word(cx, buf), inside_id);
                request(cx, req, inside_id, SB_BASIC, 0);
                assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Ok(0));
                request(cx, req, root_id, SB_BASIC | MNT_POINT, 0);
                let stat = statmount(cx, req, buf, FIXED_SIZE + 32, 0);
                if admin {
                    assert_eq!(stat, Ok(0));
                    assert_eq!(get::<1>(cx, buf + FIXED_SIZE as u64).unwrap(), [0]);
                } else {
                    assert_eq!(stat, Err(Errno::EPERM));
                }
                request(cx, req, root_id, 0, 0);
                let list = listmount(cx, req, buf, 32, 0);
                if admin {
                    let n = list.unwrap();
                    let outside = vfs.unique_mount_id(ids[&DEV_MOUNT]).unwrap();
                    assert!((0..n).any(|i| word(cx, buf + 8 * i) == outside));
                } else {
                    assert_eq!(list, Err(Errno::EPERM));
                }
            }
        });
    }

    #[test]
    fn listmount_subtrees_cursors_and_foreign_namespace_permissions() {
        with_guest(0, |cx, req, _| {
            let vfs = cx.vfs().unwrap();
            let own = vfs.init_ns();
            cx.t.fs.borrow_mut().mnt_ns = own.clone();
            let buf = req + FIXED_SIZE as u64;
            request(cx, req, LSMT_ROOT, 0, own.unique_ns_id);
            let n = listmount(cx, req, buf, 128, 0).unwrap();
            let all: Vec<_> = (0..n).map(|i| word(cx, buf + i * 8)).collect();
            assert!(all.len() >= 3 && all.windows(2).all(|w| w[0] < w[1]));
            assert!(all.contains(&vfs.unique_mount_id(ROOT_MOUNT).unwrap()));
            assert_eq!(listmount(cx, req, 0, 0, 0), Ok(0));
            assert_eq!(listmount(cx, req, 0, 1, 0), Err(Errno::EFAULT));
            assert_eq!(listmount(cx, req, buf, 1, 2), Err(Errno::EINVAL));
            request(cx, req, LSMT_ROOT, all[1], 0);
            assert_eq!(listmount(cx, req, buf, 1, 0), Ok(1));
            assert_eq!(word(cx, buf), all[2]);
            assert_eq!(listmount(cx, req, buf, 1, LISTMOUNT_REVERSE), Ok(1));
            assert_eq!(word(cx, buf), all[0]);
            request(cx, req, vfs.unique_mount_id(DEV_MOUNT).unwrap(), 0, 0);
            let n = listmount(cx, req, buf, 128, 0).unwrap();
            let kids: Vec<_> = (0..n).map(|i| word(cx, buf + i * 8)).collect();
            assert!(kids.contains(&vfs.unique_mount_id(SHM_MOUNT).unwrap()));
            assert!(!kids.contains(&vfs.unique_mount_id(DEV_MOUNT).unwrap()));

            write_cstr(cx, req, b"/");
            mount(cx, req, req, 0, MS_BIND, 0).unwrap();
            let (foreign, ids) = vfs.copy_ns(own.id, own.owner.clone());
            let foreign_root = vfs.unique_mount_id(ids[&ROOT_MOUNT]).unwrap();
            request(cx, req, LSMT_ROOT, 0, foreign.unique_ns_id);
            assert_eq!(listmount(cx, req, buf, 1, 0), Ok(1));
            assert_eq!(word(cx, buf), foreign_root);
            request(cx, req, foreign_root, MNT_NS_ID, foreign.unique_ns_id);
            assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Ok(0));
            assert_eq!(word(cx, buf + off::MNT_NS_ID as u64), foreign.unique_ns_id);
            request(cx, req, foreign_root, 0, foreign.unique_ns_id);
            assert_eq!(listmount(cx, req, buf, 1, 0), Ok(1));
            let mut cred = cx.cred();
            cred.user_ns = UserNs::child(&cred.user_ns, 0, true);
            cx.set_cred(cred);
            assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Err(Errno::ENOENT));
            assert_eq!(listmount(cx, req, buf, 1, 0), Err(Errno::ENOENT));
            drop(foreign);
            assert_eq!(statmount(cx, req, buf, FIXED_SIZE, 0), Err(Errno::ENOENT));
            assert_eq!(listmount(cx, req, buf, 1, 0), Err(Errno::ENOENT));
        });
    }
}
