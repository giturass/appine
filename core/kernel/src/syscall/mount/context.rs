//! File descriptions for fsopen/fspick. A created tree owns its anonymous namespace
//! until fsmount transfers it to an O_PATH description or the context is closed.

use super::*;
use crate::cell::RefCell;
use crate::fd::{FileRef, OpenFile, oflags};
use crate::uaccess::UserSlice;

const MAX_NAME: usize = 255;
const MAX_BINARY_PARAM: i32 = 1024 * 1024;
const CLOEXEC: u32 = 1;
const FSPICK_SYMLINK_NOFOLLOW: u32 = 2;
const FSPICK_NO_AUTOMOUNT: u32 = 4;
const FSPICK_EMPTY_PATH: u32 = 8;
const SET_FLAG: u32 = 0;
const SET_STRING: u32 = 1;
const SET_BINARY: u32 = 2;
const SET_PATH: u32 = 3;
const SET_PATH_EMPTY: u32 = 4;
const SET_FD: u32 = 5;
const CMD_CREATE: u32 = 6;
const CMD_RECONFIGURE: u32 = 7;
const CMD_CREATE_EXCL: u32 = 8;

/// fsconfig copies or acquires the value before passing the parameter to the filesystem.
enum ParamValue {
    Flag,
    String(Vec<u8>),
    Binary,
    Path(Vec<u8>),
    File(FileRef),
}

enum Phase {
    Create,
    Reconfigure(Box<Mount>),
    AwaitingMount(Rc<MntNs>, MountId),
    Failed,
}

/// fsconfig resolves each overlay directory when it receives the parameter. Keep the
/// node even when the directory is renamed or the caller later changes its cwd.
pub(super) struct LayerPath {
    pub(super) name: Vec<u8>,
    pub(super) node: Node,
}

impl Drop for LayerPath {
    fn drop(&mut self) {
        crate::vfs::released(self.node.mnt());
    }
}

impl LayerPath {
    fn encode(&self, out: &mut Vec<u8>, escape_colon: bool) {
        for &byte in &self.name {
            if matches!(byte, b',' | b'\\') || (escape_colon && byte == b':') {
                out.push(b'\\');
            }
            out.push(byte);
        }
    }
}

#[derive(Default)]
pub(super) struct LayerPaths {
    used_lowerdir_eq: bool,
    pub(super) upper: Option<LayerPath>,
    pub(super) work: Option<LayerPath>,
    pub(super) lower: Vec<LayerPath>,
    pub(super) data: Vec<LayerPath>,
}

impl LayerPaths {
    fn set(&mut self, key: &[u8], layer: LayerPath) -> Result<(), Errno> {
        match key {
            b"upperdir" => self.upper = Some(layer),
            b"workdir" => self.work = Some(layer),
            b"lowerdir" => {
                self.used_lowerdir_eq = true;
                self.lower = vec![layer];
                self.data.clear();
            }
            b"lowerdir+" | b"datadir+" => {
                overlay::append_layer(
                    self.used_lowerdir_eq,
                    &mut self.lower,
                    &mut self.data,
                    key == b"datadir+",
                    layer,
                )?;
            }
            _ => return Err(Errno::EINVAL),
        }
        Ok(())
    }

    fn encode(&self, out: &mut Vec<u8>) {
        for (key, layer) in [
            (b",upperdir=".as_slice(), &self.upper),
            (b",workdir=", &self.work),
        ] {
            if let Some(layer) = layer {
                out.extend_from_slice(key);
                layer.encode(out, false);
            }
        }
        if self.used_lowerdir_eq {
            out.extend_from_slice(b",lowerdir=");
            for (i, layer) in self.lower.iter().enumerate() {
                if i != 0 {
                    out.push(b':');
                }
                layer.encode(out, true);
            }
            for layer in &self.data {
                out.extend_from_slice(b"::");
                layer.encode(out, true);
            }
        } else {
            for (key, layers) in [
                (b",lowerdir+=".as_slice(), &self.lower),
                (b",datadir+=", &self.data),
            ] {
                for layer in layers {
                    out.extend_from_slice(key);
                    layer.encode(out, false);
                }
            }
        }
    }
}

fn layer_key(key: &[u8]) -> bool {
    matches!(
        key,
        b"upperdir" | b"workdir" | b"lowerdir" | b"lowerdir+" | b"datadir+"
    )
}

/// The shared state of an fsopen or fspick file description.
pub(crate) struct FsContextFile {
    phase: Phase,
    pub(super) fs: Fs,
    pub(super) name: Vec<u8>,
    pub(super) source: Option<Vec<u8>>,
    pub(super) sb_flags: u64,
    sb_mask: u64,
    options: Vec<Vec<u8>>,
    pub(super) fuse_fd: Option<FileRef>,
    pub(super) layers: LayerPaths,
    log: std::collections::VecDeque<Vec<u8>>,
}

impl FsContextFile {
    pub(super) fn new(name: Vec<u8>) -> Result<Self, Errno> {
        let fs = Fs::from_type(&name).ok_or(Errno::ENODEV)?;
        if name == b"fuse." {
            return Err(Errno::EINVAL);
        }
        Ok(Self::for_fs(fs, name, Phase::Create))
    }

    fn for_fs(fs: Fs, name: Vec<u8>, phase: Phase) -> Self {
        Self {
            fs,
            name,
            phase,
            source: None,
            sb_flags: 0,
            sb_mask: 0,
            options: Vec::new(),
            fuse_fd: None,
            layers: LayerPaths::default(),
            log: Default::default(),
        }
    }

    fn install(self, cx: &Cx<'_>, flags: u32) -> SysResult {
        let file = OpenFile::new(
            FileKind::FsContext(Rc::new(RefCell::new(self))),
            oflags::O_RDWR,
        );
        Ok(cx.install_fd(file, flags & CLOEXEC != 0)? as u64)
    }

    fn get(cx: &Cx<'_>, fd: i32) -> Result<Rc<RefCell<Self>>, Errno> {
        let file = cx.fds().get(fd)?;
        match &file.borrow().kind {
            FileKind::FsContext(ctx) => Ok(ctx.clone()),
            _ => Err(Errno::EINVAL),
        }
    }

    pub(super) fn note_mounts(&self, used: &mut HashSet<MountId>, collecting: bool) {
        if collecting && let Phase::Reconfigure(m) = &self.phase {
            used.insert(m.id);
        }
        used.extend(
            self.layers
                .lower
                .iter()
                .chain(&self.layers.data)
                .chain(&self.layers.upper)
                .chain(&self.layers.work)
                .map(|l| l.node.mnt()),
        );
    }

    pub(in crate::syscall) fn read_log(&mut self, buf: &mut [u8]) -> Result<usize, Errno> {
        let message = self.log.pop_front().ok_or(Errno::ENODATA)?;
        let dst = buf.get_mut(..message.len()).ok_or(Errno::EMSGSIZE)?;
        dst.copy_from_slice(&message);
        Ok(message.len())
    }

    fn sb_flag(&mut self, key: &[u8]) -> bool {
        let (bit, set) = match key {
            b"ro" => (ms::RDONLY, true),
            b"rw" => (ms::RDONLY, false),
            b"sync" => (ms::SYNCHRONOUS, true),
            b"async" => (ms::SYNCHRONOUS, false),
            b"dirsync" => (ms::DIRSYNC, true),
            b"mand" => (ms::MANDLOCK, true),
            b"nomand" => (ms::MANDLOCK, false),
            b"lazytime" => (ms::LAZYTIME, true),
            b"nolazytime" => (ms::LAZYTIME, false),
            _ => return false,
        };
        self.sb_mask |= bit;
        if set {
            self.sb_flags |= bit;
        } else {
            self.sb_flags &= !bit;
        }
        true
    }

    /// Validate a single parameter before adding it to the legacy filesystem parser's input.
    fn option(&mut self, cx: &Cx<'_>, key: &[u8], value: Option<&[u8]>) -> Result<(), Errno> {
        if key.is_empty() || key.iter().any(|b| b"=,\\".contains(b)) {
            return Err(Errno::EINVAL);
        }
        if key == b"source" {
            if self.source.is_some() {
                return Err(Errno::EINVAL);
            }
            self.source = Some(value.ok_or(Errno::EINVAL)?.to_vec());
            return Ok(());
        }
        if self.fs == Fs::Overlay && layer_key(key) {
            let name = value.ok_or(Errno::EINVAL)?;
            let vfs = cx.vfs()?;
            let resolve = |path: Vec<u8>| -> Result<LayerPath, Errno> {
                let (mnt, ino) = overlay_dir(cx, &vfs, &path)?;
                Ok(LayerPath {
                    name: path,
                    node: Node::Store(mnt, ino),
                })
            };
            if key == b"lowerdir" {
                let (lower, data) = overlay::split_lowerdir(name)?;
                let resolve_all = |paths: Vec<Vec<u8>>| {
                    paths
                        .into_iter()
                        .map(resolve)
                        .collect::<Result<Vec<_>, _>>()
                };
                let lower = resolve_all(lower)?;
                let data = resolve_all(data)?;
                self.layers.lower = lower;
                self.layers.data = data;
                self.layers.used_lowerdir_eq = true;
                return Ok(());
            }
            return self.layers.set(key, resolve(name.to_vec())?);
        }
        let mut option = key.to_vec();
        if let Some(v) = value {
            if v.contains(&b',') || (self.fs == Fs::Overlay && v.last() == Some(&b'\\')) {
                return Err(Errno::EINVAL);
            }
            option.push(b'=');
            option.extend(v);
        }
        let cred = cx.cred();
        match self.fs {
            Fs::Tmpfs => {
                tmpfs_options(&option, &cred)?;
            }
            Fs::Pts => {
                crate::tty::PtsOptions::parse(&option, |u| cred.uid_in(u), |g| cred.gid_in(g))?;
            }
            Fs::Overlay => {
                overlay::Options::parse(&option)?;
            }
            Fs::Fuse => {
                fuse::Options::parse(&option, &cred)?;
            }
            Fs::Proc
                if matches!(
                    (key, value),
                    (
                        b"hidepid",
                        Some(
                            b"0" | b"1"
                                | b"2"
                                | b"4"
                                | b"off"
                                | b"noaccess"
                                | b"invisible"
                                | b"ptraceable"
                        )
                    ) | (b"subset", Some(b"pid"))
                ) || (key == b"gid"
                    && value
                        .and_then(parse_num)
                        .and_then(|n| u32::try_from(n).ok())
                        .and_then(|n| cred.gid_in(n))
                        .is_some()) => {}
            Fs::Cgroup
                if value.is_none()
                    && matches!(
                        key,
                        b"nsdelegate"
                            | b"memory_localevents"
                            | b"memory_recursiveprot"
                            | b"memory_hugetlb_accounting"
                            | b"favordynmods"
                    ) => {}
            _ => return Err(Errno::EINVAL),
        }
        if self.fs == Fs::Fuse && key == b"fd" {
            let fd = value
                .and_then(parse_num)
                .and_then(|n| i32::try_from(n).ok())
                .ok_or(Errno::EINVAL)?;
            let file = cx.fds().get(fd)?;
            if !matches!(file.borrow().kind, FileKind::FuseDev(_)) {
                return Err(Errno::EINVAL);
            }
            self.fuse_fd = Some(file);
        }
        self.options
            .retain(|opt| opt.split(|&b| b == b'=').next() != Some(key));
        self.options.push(option);
        Ok(())
    }

    fn data(&self) -> Vec<u8> {
        let mut data = self.options.join(&b',');
        self.layers.encode(&mut data);
        data
    }

    fn clean_for_reconfigure(&mut self, sb_flags: u64) {
        self.source = None;
        self.sb_flags = sb_flags;
        self.sb_mask = 0;
        self.options.clear();
        self.layers = LayerPaths::default();
        self.fuse_fd = None;
    }

    fn set_layer(
        &mut self,
        cx: &Cx<'_>,
        key: &[u8],
        node: Node,
        at: Option<Dentry>,
    ) -> Result<(), Errno> {
        let vfs = cx.vfs()?;
        let path = vfs.found_path(&cx.view(&vfs), &cx.root(), &node, at.as_ref())?;
        overlay_node(cx, &vfs, node.clone())?;
        self.layers.set(key, LayerPath { name: path, node })
    }

    fn parse_param(
        &mut self,
        cx: &Cx<'_>,
        key: &[u8],
        value: ParamValue,
        aux: i32,
    ) -> Result<(), Errno> {
        if !matches!(self.phase, Phase::Create | Phase::Reconfigure(_)) {
            return Err(Errno::EBUSY);
        }
        // vfs_parse_sb_flag uses only the key, even for a filename or file parameter.
        if self.sb_flag(key) {
            return Ok(());
        }
        match value {
            ParamValue::Flag => self.option(cx, key, None),
            ParamValue::String(s) => self.option(cx, key, Some(&s)),
            ParamValue::File(_) if self.fs == Fs::Fuse && key == b"fd" => {
                self.option(cx, key, Some(aux.to_string().as_bytes()))
            }
            ParamValue::File(file) if self.fs == Fs::Overlay && layer_key(key) => {
                let f = file.borrow();
                self.set_layer(cx, key, f.node().ok_or(Errno::EINVAL)?, f.current_dentry())
            }
            ParamValue::Path(path) if self.fs == Fs::Overlay && layer_key(key) => {
                let (node, at) = walk_path_at(cx, aux, &path, true, true)?;
                self.set_layer(cx, key, node, at)
            }
            _ => Err(Errno::EINVAL),
        }
    }

    fn command(&mut self, cx: &mut Cx<'_>, cmd: u32) -> SysResult {
        let vfs = cx.vfs()?;
        let data = self.data();
        match (&self.phase, cmd) {
            (Phase::Create, CMD_CREATE | CMD_CREATE_EXCL) => {
                if !may_mount(cx) {
                    return Err(Errno::EPERM);
                }
                let ns = alloc_anon_ns(cx, &vfs)?;
                let created = create_mount(
                    cx,
                    self,
                    MountLocation::Anonymous(ns.id),
                    ms::RELATIME,
                    &data,
                    cmd == CMD_CREATE_EXCL,
                );
                match created {
                    Ok(id) => self.phase = Phase::AwaitingMount(ns, id),
                    Err(Errno::FUSE_RETRY) => return Err(Errno::FUSE_RETRY),
                    Err(err) => {
                        self.phase = Phase::Failed;
                        return Err(err);
                    }
                }
                self.layers = LayerPaths::default();
                self.fuse_fd = None;
            }
            (Phase::Reconfigure(m), CMD_RECONFIGURE) => {
                reconfigure_super(cx, &vfs, m, self.sb_flags, self.sb_mask, &data)?;
                self.clean_for_reconfigure(vfs.sb_flags(m));
                cx.shared.fast_changed();
            }
            _ => return Err(Errno::EBUSY),
        }
        Ok(0)
    }
}

impl Drop for FsContextFile {
    fn drop(&mut self) {
        if let Phase::Reconfigure(m) = &self.phase {
            crate::vfs::released(m.id);
        }
    }
}

/// Allocate a file description accepting creation parameters for the named filesystem.
pub(in crate::syscall) fn fsopen(cx: &mut Cx<'_>, name: u64, flags: u32) -> SysResult {
    if flags & !CLOEXEC != 0 {
        return Err(Errno::EINVAL);
    }
    if !may_mount(cx) {
        return Err(Errno::EPERM);
    }
    FsContextFile::new(cx.mm().read_cstr(name, MAX_NAME)?)?.install(cx, flags)
}

/// Pin the superblock at an attached mount root for subsequent reconfiguration.
pub(in crate::syscall) fn fspick(cx: &mut Cx<'_>, fd: i32, path: u64, flags: u32) -> SysResult {
    if flags & !(CLOEXEC | FSPICK_SYMLINK_NOFOLLOW | FSPICK_NO_AUTOMOUNT | FSPICK_EMPTY_PATH) != 0 {
        return Err(Errno::EINVAL);
    }
    if !may_mount(cx) {
        return Err(Errno::EPERM);
    }
    let (node, _) = walk_at(
        cx,
        (fd, path),
        flags & FSPICK_EMPTY_PATH != 0,
        flags & FSPICK_SYMLINK_NOFOLLOW == 0,
    )?;
    let vfs = cx.vfs()?;
    let id = vfs.mount_root(&node).ok_or(Errno::EINVAL)?;
    check_mnt(cx, &vfs, id)?;
    let m = vfs.mount(id).ok_or(Errno::EINVAL)?;
    let flags_sb = vfs.sb_flags(&m);
    let mut config = FsContextFile::for_fs(
        m.fs,
        m.fs.type_name().as_bytes().to_vec(),
        Phase::Reconfigure(Box::new(m)),
    );
    config.sb_flags = flags_sb;
    config.install(cx, flags)
}

pub(in crate::syscall) fn fsconfig(
    cx: &mut Cx<'_>,
    fd: i32,
    cmd: u32,
    key: u64,
    value: u64,
    aux: i32,
) -> SysResult {
    if fd < 0 {
        return Err(Errno::EINVAL);
    }
    let valid = match cmd {
        SET_FLAG => key != 0 && value == 0 && aux == 0,
        SET_STRING => key != 0 && value != 0 && aux == 0,
        SET_BINARY => key != 0 && value != 0 && (1..=MAX_BINARY_PARAM).contains(&aux),
        SET_PATH | SET_PATH_EMPTY => key != 0 && value != 0 && (aux >= 0 || aux == AT_FDCWD),
        SET_FD => key != 0 && value == 0 && aux >= 0,
        CMD_CREATE | CMD_CREATE_EXCL | CMD_RECONFIGURE => key == 0 && value == 0 && aux == 0,
        _ => return Err(Errno::EOPNOTSUPP),
    };
    if !valid {
        return Err(Errno::EINVAL);
    }
    let ctx = FsContextFile::get(cx, fd)?;
    if cmd >= CMD_CREATE {
        return ctx.borrow_mut().command(cx, cmd);
    }
    // strndup_user limits both parameter strings to 256 bytes including NUL.
    let string = |addr| {
        cx.mm().read_cstr(addr, MAX_NAME).map_err(|err| {
            if err == Errno::ENAMETOOLONG {
                Errno::EINVAL
            } else {
                err
            }
        })
    };
    let key = string(key)?;
    let value = match cmd {
        SET_FLAG => ParamValue::Flag,
        SET_STRING => ParamValue::String(string(value)?),
        SET_BINARY => {
            let mut bytes = vec![0; aux as usize];
            cx.mm()
                .read(UserSlice::new(value, bytes.len()), &mut bytes)?;
            ParamValue::Binary
        }
        SET_PATH | SET_PATH_EMPTY => {
            let path = read_path(cx, value)?;
            if path.is_empty() && cmd == SET_PATH {
                return Err(Errno::ENOENT);
            }
            ParamValue::Path(path)
        }
        SET_FD => ParamValue::File(cx.fds().get(aux)?),
        _ => unreachable!(),
    };
    let mut config = ctx.borrow_mut();
    if let Err(err) = config.parse_param(cx, &key, value, aux) {
        if err == Errno::EINVAL {
            const LOG_ENTRIES: usize = 8;
            if config.log.len() == LOG_ENTRIES {
                config.log.pop_front();
            }
            let name = config.fs.type_name();
            let key = String::from_utf8_lossy(&key);
            config
                .log
                .push_back(format!("e {name}: Invalid parameter '{key}'\n").into_bytes());
        }
        return Err(err);
    }
    Ok(0)
}

/// Transfer a created tree to an O_PATH file after validating its per-mount attributes.
pub(in crate::syscall) fn fsmount(cx: &mut Cx<'_>, fd: i32, flags: u32, attrs: u32) -> SysResult {
    if !may_mount(cx) {
        return Err(Errno::EPERM);
    }
    let attrs = u64::from(attrs);
    if flags & !CLOEXEC != 0 || attrs & !(attr::VALID & !attr::IDMAP) != 0 {
        return Err(Errno::EINVAL);
    }
    let atime = match attrs & attr::ATIME {
        0 => ms::RELATIME,
        attr::NOATIME => ms::NOATIME,
        attr::STRICTATIME => 0,
        _ => return Err(Errno::EINVAL),
    };
    let ctx = FsContextFile::get(cx, fd)?;
    let mut config = ctx.borrow_mut();
    if matches!(config.phase, Phase::Create | Phase::Failed) {
        return Err(Errno::EINVAL);
    }
    let mount_flags = attr::to_ms(attrs) | atime;
    let locks = visible_locks(cx, config.fs, mount_flags)?;
    let Phase::AwaitingMount(ns, id) = &config.phase else {
        return Err(Errno::EBUSY);
    };
    let vfs = cx.vfs()?;
    let mut m = vfs.mount(*id).ok_or(Errno::EINVAL)?;
    let file = OpenFile::new(FileKind::Path(m.root.clone()), oflags::O_PATH);
    file.borrow_mut().pin_fuse_path(&vfs)?;
    file.borrow_mut().tree = Some(ns.clone());
    let fd = cx.install_fd(file, flags & CLOEXEC != 0)?;
    m.flags = mount_flags;
    m.locks |= locks;
    vfs.update_mount(m.id, |mount| {
        mount.flags = m.flags;
        mount.locks = m.locks;
    });
    config.clean_for_reconfigure(vfs.sb_flags(&m));
    config.phase = Phase::Reconfigure(Box::new(m));
    Ok(fd as u64)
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

    fn open_context(cx: &mut Cx<'_>, path: u64, name: &[u8]) -> i32 {
        write_cstr(cx, path, name);
        fsopen(cx, path, CLOEXEC).unwrap() as i32
    }

    fn set(cx: &mut Cx<'_>, addr: u64, fd: i32, key: &[u8], value: Option<&[u8]>) -> SysResult {
        write_cstr(cx, addr, key);
        if let Some(v) = value {
            write_cstr(cx, addr + 256, v);
            fsconfig(cx, fd, SET_STRING, addr, addr + 256, 0)
        } else {
            fsconfig(cx, fd, SET_FLAG, addr, 0, 0)
        }
    }

    #[test]
    fn tmpfs_context_create_attach_and_reconfigure() {
        const STAT_MODE_OFFSET: u64 = 16;
        const INVALID_ATIME_HIGH: u64 = 0x40;
        const MOUNT_ATTR_SIZE_VER0: usize = 32;
        with_guest(0, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            let fd = open_context(cx, addr, b"tmpfs");
            assert_eq!(fs::read(cx, fd, addr, 32), Err(Errno::ENODATA));
            assert_eq!(fs::write(cx, fd, addr, 1), Err(Errno::EINVAL));
            assert_eq!(fs::lseek(cx, fd, 0, 0), Err(Errno::ESPIPE));
            assert_eq!(fs::fstat(cx, fd, addr), Ok(0));
            assert_eq!(
                u32::from_le_bytes(get(cx, addr + STAT_MODE_OFFSET).unwrap()),
                0o600
            );
            assert_eq!(
                fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0),
                Err(Errno::EBUSY)
            );
            assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EINVAL));
            assert_eq!(set(cx, addr, fd, b"size", Some(b"2m")), Ok(0));
            assert_eq!(set(cx, addr, fd, b"source", Some(b"context-test")), Ok(0));
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Ok(0));
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Err(Errno::EBUSY));
            assert_eq!(
                fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0),
                Err(Errno::EBUSY)
            );
            assert_eq!(set(cx, addr, fd, b"ro", None), Err(Errno::EBUSY));
            for attrs in [
                attr::IDMAP,
                attr::NOATIME | attr::STRICTATIME,
                INVALID_ATIME_HIGH,
                1 << 31,
            ] {
                assert_eq!(fsmount(cx, fd, 0, attrs as u32), Err(Errno::EINVAL));
            }
            let tree =
                fsmount(cx, fd, CLOEXEC, (attr::NOSUID | attr::NOATIME) as u32).unwrap() as i32;
            let node = cx.fds().get(tree).unwrap().borrow().node().unwrap();
            let m = vfs.mount(node.mnt()).unwrap();
            assert_eq!(m.flags, ms::NOSUID | ms::NOATIME);
            assert_eq!(m.source, b"context-test");
            assert!(vfs.sb_options(&m).contains("size=2048k"));
            assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EBUSY));
            for cmd in [CMD_CREATE, CMD_CREATE_EXCL] {
                assert_eq!(fsconfig(cx, fd, cmd, 0, 0, 0), Err(Errno::EBUSY));
            }
            write_cstr(cx, addr, b"");
            let attr_buf = addr + 512;
            put(cx, attr_buf, [0; MOUNT_ATTR_SIZE_VER0]).unwrap();
            put(cx, attr_buf, attr::NOEXEC.to_le_bytes()).unwrap();
            assert_eq!(
                mount_setattr(
                    cx,
                    (tree, addr),
                    AT_EMPTY_PATH,
                    attr_buf,
                    MOUNT_ATTR_SIZE_VER0
                ),
                Ok(0)
            );
            write_cstr(cx, addr + 256, b"/tmp");
            assert_eq!(
                sys_move_mount(
                    cx,
                    (tree, addr),
                    (AT_FDCWD, addr + 256),
                    move_flags::F_EMPTY_PATH
                ),
                Ok(0)
            );
            assert_eq!(vfs.mount_ns(m.id), Some(cx.mnt_ns()));
            let pick = fspick(cx, tree, addr, FSPICK_EMPTY_PATH).unwrap() as i32;
            assert_eq!(fsmount(cx, pick, 0, 0), Err(Errno::EBUSY));
            assert_eq!(fsconfig(cx, pick, CMD_CREATE, 0, 0, 0), Err(Errno::EBUSY));
            assert_eq!(set(cx, addr, fd, b"size", Some(b"4m")), Ok(0));
            assert_eq!(set(cx, addr, fd, b"source", Some(b"reconfigure")), Ok(0));
            assert_eq!(set(cx, addr, fd, b"sync", Some(b"false")), Ok(0));
            for key in [b"ro".as_slice(), b"lazytime", b"mand", b"inode32"] {
                assert_eq!(set(cx, addr, fd, key, None), Ok(0));
            }
            write_cstr(cx, addr, b"file");
            let writer =
                fs::openat(cx, tree, addr, oflags::O_CREAT | oflags::O_RDWR, 0o600).unwrap() as i32;
            assert_eq!(
                fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0),
                Err(Errno::EBUSY)
            );
            assert!(!vfs.readonly(&node));
            fs::close(cx, writer).unwrap();
            assert_eq!(fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0), Ok(0));
            assert!(vfs.readonly(&node));
            assert_eq!(
                vfs.sb_flags(&m),
                ms::RDONLY | ms::SYNCHRONOUS | ms::LAZYTIME | ms::MANDLOCK
            );
            write_cstr(cx, addr, b"/proc/self/mountinfo");
            let info = fs::openat(cx, AT_FDCWD, addr, oflags::O_RDONLY, 0).unwrap() as i32;
            let n = fs::read(cx, info, addr, 4096).unwrap() as usize;
            let mut listing = vec![0; n];
            cx.read_user(UserSlice::new(addr, n), &mut listing).unwrap();
            assert!(
                str::from_utf8(&listing)
                    .unwrap()
                    .contains(" - tmpfs context-test ro,sync,mand,lazytime,size=4096k,inode32")
            );
            fs::close(cx, info).unwrap();
            // A second context can update the instance between rounds on the original fd.
            assert_eq!(set(cx, addr, pick, b"size", Some(b"3m")), Ok(0));
            assert_eq!(fsconfig(cx, pick, CMD_RECONFIGURE, 0, 0, 0), Ok(0));
            for key in [
                b"rw".as_slice(),
                b"async",
                b"nolazytime",
                b"nomand",
                b"inode64",
            ] {
                assert_eq!(set(cx, addr, fd, key, None), Ok(0));
            }
            assert_eq!(set(cx, addr, fd, b"source", Some(b"again")), Ok(0));
            assert_eq!(fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0), Ok(0));
            assert!(!vfs.readonly(&node));
            assert_eq!(vfs.sb_flags(&m), 0);
            assert_eq!(vfs.sb_options(&m), ",size=3072k,inode64");
            assert_eq!(set(cx, addr, fd, b"dirsync", None), Ok(0));
            assert_eq!(
                fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0),
                Err(Errno::EINVAL)
            );
            assert_eq!(vfs.sb_flags(&m), 0);
            for desc in [pick, fd, tree] {
                fs::close(cx, desc).unwrap();
            }
            write_cstr(cx, addr, b"/tmp");
            umount2(cx, addr, 0).unwrap();
            assert!(!vfs.has_instance(Fs::Tmpfs, m.dev));
        });
    }

    fn enter_proc_namespaces(cx: &mut Cx<'_>) {
        let flags = NsKind::User.clone_flag() | NsKind::Mnt.clone_flag() | NsKind::Pid.clone_flag();
        crate::syscall::proc::unshare(cx, flags).unwrap();
        // Run as a child in the PID namespace owned by the new user namespace.
        let pid_ns = cx.pid_ns_children();
        cx.t.group.borrow_mut().pid_ns = pid_ns;
    }

    #[test]
    fn proc_fsmount_rejects_locked_child_after_create() {
        with_guest(0, |cx, addr, _| {
            write_cstr(cx, addr, b"/tmp");
            write_cstr(cx, addr + 256, b"/proc/sys");
            mount(cx, addr, addr + 256, 0, MS_BIND, 0).unwrap();
            enter_proc_namespaces(cx);
            let vfs = cx.vfs().unwrap();
            let fd = open_context(cx, addr, b"proc");
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Ok(0));
            assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EPERM));
            let ctx = FsContextFile::get(cx, fd).unwrap();
            let (ns, id) = match &ctx.borrow().phase {
                Phase::AwaitingMount(ns, id) => (ns.id, *id),
                _ => panic!("expected a pending anonymous mount"),
            };
            drop(ctx);
            fs::close(cx, fd).unwrap();
            collect_released(
                cx.k(),
                &vfs,
                true,
                crate::syscall::tl_sweep::ReleasedInos::Any,
            );
            assert!(vfs.find_ns(ns).is_none());
            assert_eq!(vfs.unique_mount_id(id), Err(Errno::ENOENT));
        });
    }

    #[test]
    fn proc_fsmount_retries_with_locked_readonly_and_atime() {
        for superblock_only in [false, true] {
            with_guest(0, |cx, addr, _| {
                let vfs = cx.vfs().unwrap();
                let proc = lookup_at(cx, AT_FDCWD, b"/proc", true).unwrap();
                if superblock_only {
                    vfs.set_sb_flags(vfs.mount_dev(proc.mnt()).unwrap(), ms::RDONLY);
                } else {
                    vfs.update_mount(proc.mnt(), |m| m.flags |= ms::RDONLY);
                }
                enter_proc_namespaces(cx);
                let fd = open_context(cx, addr, b"proc");
                assert_eq!(fsconfig(cx, fd, CMD_CREATE_EXCL, 0, 0, 0), Ok(0));
                assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EPERM));
                assert_eq!(
                    fsmount(cx, fd, 0, (attr::RDONLY | attr::NOATIME) as u32),
                    Err(Errno::EPERM)
                );
                let tree = fsmount(cx, fd, 0, attr::RDONLY as u32).unwrap() as i32;
                let m = vfs
                    .mount(cx.fds().get(tree).unwrap().borrow().mnt_id())
                    .unwrap();
                assert_eq!(m.flags, ms::RDONLY | ms::RELATIME);
                assert_eq!(m.locks, lock::READONLY | lock::ATIME);
                // With a pinned root, visibility is checked before the phase.
                assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EPERM));
                assert_eq!(fsmount(cx, fd, 0, attr::RDONLY as u32), Err(Errno::EBUSY));
            });
        }
    }

    #[test]
    fn fsmount_context_pins_detached_instance_until_close() {
        with_guest(0, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            let fd = open_context(cx, addr, b"tmpfs");
            fsconfig(cx, fd, CMD_CREATE, 0, 0, 0).unwrap();
            let tree = fsmount(cx, fd, 0, 0).unwrap() as i32;
            let id = cx.fds().get(tree).unwrap().borrow().mnt_id();
            let dev = vfs.mount_dev(id).unwrap();
            fs::close(cx, tree).unwrap();
            collect_released(
                cx.k(),
                &vfs,
                true,
                crate::syscall::tl_sweep::ReleasedInos::Any,
            );
            assert_eq!(vfs.mount_ns(id), None);
            assert_eq!(vfs.mount_dev(id), Some(dev));
            assert_eq!(set(cx, addr, fd, b"size", Some(b"3m")), Ok(0));
            assert_eq!(fsconfig(cx, fd, CMD_RECONFIGURE, 0, 0, 0), Ok(0));
            fs::close(cx, fd).unwrap();
            collect_released(
                cx.k(),
                &vfs,
                true,
                crate::syscall::tl_sweep::ReleasedInos::Any,
            );
            assert_eq!(vfs.mount_dev(id), None);
            assert!(!vfs.has_instance(Fs::Tmpfs, dev));
        });
    }

    #[test]
    fn overlay_context_validates_each_parameter_and_the_completed_stack() {
        with_guest(0, |cx, addr, _| {
            let fd = open_context(cx, addr, b"overlay");
            for (key, value, error) in [
                (b"verity".as_slice(), b"on".as_slice(), Errno::EOPNOTSUPP),
                (b"verity", b"require", Errno::EOPNOTSUPP),
                (b"verity", b"bad", Errno::EINVAL),
                (b"uuid", b"bad", Errno::EINVAL),
                (b"override_creds", b"off", Errno::EINVAL),
                (b"override_creds", b"on", Errno::EINVAL),
            ] {
                assert_eq!(set(cx, addr, fd, key, Some(value)), Err(error));
            }
            assert_eq!(set(cx, addr, fd, b"verity", Some(b"off")), Ok(0));
            for mode in [b"auto".as_slice(), b"null", b"on", b"off"] {
                assert_eq!(set(cx, addr, fd, b"uuid", Some(mode)), Ok(0));
            }
            assert_eq!(set(cx, addr, fd, b"datadir+", Some(b"/tmp")), Ok(0));
            assert_eq!(
                set(cx, addr, fd, b"lowerdir+", Some(b"/tmp")),
                Err(Errno::EINVAL)
            );
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Err(Errno::EINVAL));

            let fd = open_context(cx, addr, b"overlay");
            assert_eq!(set(cx, addr, fd, b"lowerdir+", Some(b"/tmp")), Ok(0));
            assert_eq!(set(cx, addr, fd, b"lowerdir", Some(b"/tmp::/tmp")), Ok(0));
            for key in [b"lowerdir+".as_slice(), b"datadir+"] {
                assert_eq!(set(cx, addr, fd, key, Some(b"/tmp")), Err(Errno::EINVAL));
            }
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Err(Errno::EINVAL));
        });
    }

    #[test]
    fn overlay_context_pins_path_and_fd_layers_and_keeps_data_layers_hidden() {
        with_guest(0, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            let root = vfs
                .store()
                .lookup(crate::vfs::store::ROOT, b"tmp")
                .unwrap()
                .unwrap();
            for (dir, file) in [
                (b"visible".as_slice(), b"entry".as_slice()),
                (b"data", b"hidden"),
            ] {
                let ino = vfs.store().mkdir(root, dir, 0o700, 0, 0).unwrap();
                vfs.store().create_file(ino, file, 0o600, 0, 0).unwrap();
            }
            write_cstr(cx, addr, b"/tmp");
            let tmp = fs::openat(cx, AT_FDCWD, addr, oflags::O_PATH, 0).unwrap() as i32;
            write_cstr(cx, addr, b"data");
            let data = fs::openat(cx, tmp, addr, oflags::O_PATH, 0).unwrap() as i32;
            let fd = open_context(cx, addr, b"overlay");
            assert_eq!(set(cx, addr, fd, b"metacopy", Some(b"on")), Ok(0));
            write_cstr(cx, addr, b"lowerdir+");
            write_cstr(cx, addr + 256, b"visible");
            assert_eq!(fsconfig(cx, fd, SET_PATH, addr, addr + 256, tmp), Ok(0));
            write_cstr(cx, addr, b"datadir+");
            assert_eq!(fsconfig(cx, fd, SET_FD, addr, 0, data), Ok(0));
            fs::close(cx, data).unwrap();
            write_cstr(cx, addr, b"visible");
            write_cstr(cx, addr + 256, b"renamed");
            fs::renameat2(cx, tmp, addr, tmp, addr + 256, 0).unwrap();
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Ok(0));
            let tree = fsmount(cx, fd, 0, 0).unwrap() as i32;
            write_cstr(cx, addr, b"entry");
            assert!(fs::openat(cx, tree, addr, oflags::O_RDONLY, 0).is_ok());
            write_cstr(cx, addr, b"hidden");
            assert_eq!(
                fs::openat(cx, tree, addr, oflags::O_RDONLY, 0),
                Err(Errno::ENOENT)
            );
            let id = cx.fds().get(tree).unwrap().borrow().mnt_id();
            assert!(
                vfs.sb_options(&vfs.mount(id).unwrap())
                    .contains("lowerdir+=/tmp/visible,datadir+=/tmp/data")
            );
        });
    }

    #[test]
    fn fuse_context_pins_device_across_fd_close_and_observes_exclusive_reuse() {
        with_guest(0, |cx, addr, _| {
            write_cstr(cx, addr, b"/dev/fuse");
            let dev = fs::openat(cx, AT_FDCWD, addr, oflags::O_RDWR, 0).unwrap() as i32;
            let ctx = open_context(cx, addr, b"fuse.test");
            let second = open_context(cx, addr, b"fuse");
            write_cstr(cx, addr, b"fd");
            for fd in [ctx, second] {
                assert_eq!(fsconfig(cx, fd, SET_FD, addr, 0, dev), Ok(0));
            }
            fs::close(cx, dev).unwrap();
            for (key, value) in [
                (b"rootmode".as_slice(), b"40000".as_slice()),
                (b"user_id", b"0"),
                (b"group_id", b"0"),
            ] {
                assert_eq!(set(cx, addr, ctx, key, Some(value)), Ok(0));
            }
            assert_eq!(fsconfig(cx, ctx, CMD_CREATE_EXCL, 0, 0, 0), Ok(0));
            assert_eq!(
                fsconfig(cx, second, CMD_CREATE_EXCL, 0, 0, 0),
                Err(Errno::EBUSY)
            );
            let tree = fsmount(cx, ctx, 0, 0).unwrap() as i32;
            let vfs = cx.vfs().unwrap();
            let m = vfs
                .mount(cx.fds().get(tree).unwrap().borrow().mnt_id())
                .unwrap();
            assert_eq!(vfs.type_of(&m), "fuse.test");
        });
    }

    #[test]
    fn fsconfig_copies_typed_values_before_parsing_common_flags() {
        with_guest(0, |cx, key, _| {
            let value = key + 256;
            let fd = open_context(cx, key, b"tmpfs");
            write_cstr(cx, key, b"source");
            write_cstr(cx, value, b"missing");
            assert_eq!(
                fsconfig(cx, fd, SET_PATH, key, value, fd),
                Err(Errno::EINVAL)
            );
            assert_eq!(fsconfig(cx, fd, SET_FD, key, 0, fd), Err(Errno::EINVAL));
            assert_eq!(fsconfig(cx, fd, SET_STRING, key, value, 0), Ok(0));
            assert_eq!(
                fsconfig(cx, fd, SET_STRING, key, value, 0),
                Err(Errno::EINVAL)
            );
            write_cstr(cx, key, b"sync");
            assert_eq!(fsconfig(cx, fd, SET_PATH, key, value, fd), Ok(0));
            write_cstr(cx, value, b"");
            assert_eq!(
                fsconfig(cx, fd, SET_PATH, key, value, fd),
                Err(Errno::ENOENT)
            );
            assert_eq!(fsconfig(cx, fd, SET_PATH_EMPTY, key, value, fd), Ok(0));
            assert_eq!(fsconfig(cx, fd, SET_FD, key, 0, fd), Ok(0));
            assert_eq!(
                fsconfig(cx, fd, SET_FD, key, 0, i32::MAX),
                Err(Errno::EBADF)
            );
            assert_eq!(fsconfig(cx, fd, SET_BINARY, key, value, 1), Ok(0));
            assert_eq!(
                fsconfig(cx, fd, SET_BINARY, key, u64::MAX, 1),
                Err(Errno::EFAULT)
            );
            assert_eq!(fsconfig(cx, fd, CMD_CREATE, 0, 0, 0), Ok(0));
            let tree = fsmount(cx, fd, 0, 0).unwrap() as i32;
            let vfs = cx.vfs().unwrap();
            let m = vfs
                .mount(cx.fds().get(tree).unwrap().borrow().mnt_id())
                .unwrap();
            assert_ne!(vfs.sb_flags(&m) & ms::SYNCHRONOUS, 0);
        });
    }

    #[test]
    fn context_errors_singleton_reuse_and_cleanup() {
        with_guest(0, |cx, addr, _| {
            let vfs = cx.vfs().unwrap();
            for name in [b"sysfs".as_slice(), b"mqueue", b"cgroup2"] {
                let fd = open_context(cx, addr, name);
                assert_eq!(
                    fsconfig(cx, fd, CMD_CREATE_EXCL, 0, 0, 0),
                    Err(Errno::EBUSY)
                );
                assert_eq!(fsmount(cx, fd, 0, 0), Err(Errno::EINVAL));
                fs::close(cx, fd).unwrap();
            }
            for name in [b"".as_slice(), b"unknown"] {
                write_cstr(cx, addr, name);
                assert_eq!(fsopen(cx, addr, 0), Err(Errno::ENODEV));
            }
            write_cstr(cx, addr, b"/tmp");
            assert_eq!(fspick(cx, AT_FDCWD, addr, 0), Err(Errno::EINVAL));
            let fd = open_context(cx, addr, b"tmpfs");
            assert_eq!(fsconfig(cx, fd, u32::MAX, 0, 0, 0), Err(Errno::EOPNOTSUPP));
            for (cmd, k, v, aux) in [
                (SET_FLAG, addr, addr, 0),
                (SET_STRING, 0, addr, 0),
                (SET_BINARY, addr, addr, 0),
                (SET_BINARY, addr, addr, MAX_BINARY_PARAM + 1),
                (SET_PATH, addr, 0, 0),
                (SET_FD, addr, 0, -1),
                (CMD_CREATE, addr, 0, 0),
            ] {
                assert_eq!(fsconfig(cx, fd, cmd, k, v, aux), Err(Errno::EINVAL));
            }
            assert_eq!(
                fsconfig(cx, fd, SET_FD, addr, 0, i32::MAX),
                Err(Errno::EBADF)
            );
            assert_eq!(set(cx, addr, fd, b"size", Some(b"bad")), Err(Errno::EINVAL));
            assert_eq!(set(cx, addr, fd, b"unknown", None), Err(Errno::EINVAL));
            assert_eq!(fs::read(cx, fd, addr, 1), Err(Errno::EMSGSIZE));
            assert!(fs::read(cx, fd, addr, 256).unwrap() > 0);
            assert_eq!(fs::read(cx, fd, addr, 256), Err(Errno::ENODATA));
            assert_eq!(fsconfig(cx, -1, SET_FLAG, addr, 0, 0), Err(Errno::EINVAL));
            assert_eq!(fsconfig(cx, -1, u32::MAX, 0, 0, 0), Err(Errno::EINVAL));
            assert_eq!(
                fsconfig(cx, i32::MAX, SET_FLAG, 0, 0, 0),
                Err(Errno::EINVAL)
            );
            assert_eq!(
                fsconfig(cx, i32::MAX, SET_FLAG, addr, 0, 0),
                Err(Errno::EBADF)
            );
            assert_eq!(
                fsconfig(cx, i32::MAX, u32::MAX, 0, 0, 0),
                Err(Errno::EOPNOTSUPP)
            );
            let count = vfs.mounts().len();
            assert_eq!(fsconfig(cx, fd, CMD_CREATE_EXCL, 0, 0, 0), Ok(0));
            let m = vfs.mounts().pop().unwrap();
            assert!(vfs.find_ns(m.ns).unwrap().anon);
            fs::close(cx, fd).unwrap();
            vfs.collect(&HashSet::new());
            assert_eq!(vfs.mounts().len(), count);
            assert!(vfs.unique_mount_id(m.id).is_err());
            assert!(!vfs.has_instance(Fs::Tmpfs, m.dev));
        });
        with_guest(1000, |cx, addr, _| {
            assert_eq!(fsopen(cx, addr, 0), Err(Errno::EPERM));
            assert_eq!(fspick(cx, AT_FDCWD, addr, 0), Err(Errno::EPERM));
            assert_eq!(fsmount(cx, 0, 0, 0), Err(Errno::EPERM));
            assert_eq!(fsmount(cx, 0, u32::MAX, u32::MAX), Err(Errno::EPERM));
        });
    }
}
