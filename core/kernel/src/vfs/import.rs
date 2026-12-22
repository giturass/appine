//! Imports a rootfs tar.gz into the inode store (the kernel/store-host and android/setup maps).
//!
//! The whole import is done in one transaction, keeping permission bits (setuid included),
//! owners, mtimes, symlinks and hardlinks. Paths are resolved only in the store's namespace, so
//! `..`, absolute paths and symlinks pointing outside in the tar never touch the host filesystem
//! (§12 item 3).

use std::borrow::Cow;
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::read::GzDecoder;

use crate::cred::{FileCaps, XATTR_NAME_CAPS};
use crate::errno::Errno;
use crate::vfs::acl::{self, ACL_ACCESS, ACL_DEFAULT};
use crate::vfs::store::{FileTime, Ino, ROOT, Store, mode};

/// Prefix used by PAX extended headers (GNU tar `--xattrs`, libarchive/bsdtar, OCI layers) for
/// extended attributes.
const PAX_XATTR_PREFIX: &[u8] = b"SCHILY.xattr.";
/// Maximum xattr name and value sizes matching `syscall/xattr.rs`.
const XATTR_NAME_MAX: usize = 255;
const XATTR_SIZE_MAX: usize = 65536;

/// Import statistics.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Number of directories.
    pub dirs: u64,
    /// Number of regular files.
    pub files: u64,
    /// Number of symlinks.
    pub symlinks: u64,
    /// Number of hardlinks.
    pub hardlinks: u64,
    /// Number of device nodes and FIFOs.
    pub nodes: u64,
}

/// Copy buffer size for streaming regular file payloads (64 KiB).
const COPY_BUF_SIZE: usize = 64 * 1024;
/// Minimum compressed byte interval between import progress callbacks (256 KiB).
const PROGRESS_BYTES: u64 = 256 * 1024;

/// Imports from a gzip-compressed tar stream.
pub fn import_tar_gz(store: &Store, reader: impl Read) -> Result<ImportReport, Errno> {
    let cancel = AtomicBool::new(false);
    import_tar_gz_cancellable(store, reader, &cancel, |_| {})
}

/// Imports from a gzip-compressed tar stream with mid-stream cancellation and throttled
/// compressed-byte progress reporting.
pub fn import_tar_gz_cancellable(
    store: &Store,
    reader: impl Read,
    cancel: &AtomicBool,
    on_progress: impl FnMut(u64),
) -> Result<ImportReport, Errno> {
    store.transaction(|store| {
        let counting = CountingReader::new(reader, cancel, on_progress);
        let mut archive = tar::Archive::new(GzDecoder::new(counting));
        let mut report = ImportReport::default();
        // Directory mtimes are set last: creating entries in a directory later would set its mtime
        // to now (GNU tar does the same). Hardlinked regular files have their cached stat
        // refreshed after all links are created (link() bumps ctime and clears obj_size).
        let mut dir_times = Vec::new();
        let mut hardlinked_inos = Vec::new();
        let mut copy_buf = vec![0u8; COPY_BUF_SIZE];
        {
            let entries = archive.entries().map_err(|e| tar_err(e, cancel))?;
            for entry in entries {
                if cancel.load(Ordering::Relaxed) {
                    return Err(Errno::ECANCELED);
                }
                let mut entry = entry.map_err(|e| tar_err(e, cancel))?;
                let path = entry.path_bytes().into_owned();
                let comps = components(&path)?;
                let xattrs = extract_xattrs(&mut entry, cancel)?;
                let header = entry.header();
                let perm = header.mode().map_err(|e| tar_err(e, cancel))? & 0o7777;
                let uid = header.uid().map_err(|e| tar_err(e, cancel))? as u32;
                let gid = header.gid().map_err(|e| tar_err(e, cancel))? as u32;
                let mtime_ns =
                    header.mtime().map_err(|e| tar_err(e, cancel))? as i64 * 1_000_000_000;
                let kind = header.entry_type();
                let Some((name, parents)) = comps.split_last() else {
                    // The root directory in the tar: only update its attributes
                    store.set_owner_mode(ROOT, perm, uid, gid)?;
                    apply_xattrs(store, ROOT, mode::S_IFDIR, &xattrs)?;
                    dir_times.push((ROOT, mtime_ns));
                    continue;
                };
                let parent = ensure_dir(store, parents, &mut report)?;
                let existing = store.lookup(parent, name)?;

                let (ino, file_type, reg_file) = if kind.is_dir() {
                    let ino = match existing {
                        Some(ino) => {
                            if store.kind(ino)? != mode::S_IFDIR {
                                return Err(Errno::ENOTDIR);
                            }
                            ino
                        }
                        None => {
                            report.dirs += 1;
                            store.mkdir(parent, name, perm, uid, gid)?
                        }
                    };
                    store.set_owner_mode(ino, perm, uid, gid)?;
                    apply_xattrs(store, ino, mode::S_IFDIR, &xattrs)?;
                    dir_times.push((ino, mtime_ns));
                    continue;
                } else if existing.is_some() {
                    return Err(Errno::EEXIST);
                } else if kind.is_file() {
                    report.files += 1;
                    let (ino, mut file) = store.create_file(parent, name, perm, uid, gid)?;
                    copy_cancellable(&mut entry, &mut file, &mut copy_buf, cancel)?;
                    (ino, mode::S_IFREG, Some(file))
                } else if kind.is_symlink() {
                    report.symlinks += 1;
                    let target = entry.link_name_bytes().ok_or(Errno::EINVAL)?.into_owned();
                    (
                        store.symlink(parent, name, &target, uid, gid)?,
                        mode::S_IFLNK,
                        None,
                    )
                } else if kind.is_hard_link() {
                    report.hardlinks += 1;
                    let target = entry.link_name_bytes().ok_or(Errno::EINVAL)?.into_owned();
                    let target_comps = components(&target)?;
                    let mut ino = ROOT;
                    for c in &target_comps {
                        ino = store.lookup(ino, c)?.ok_or(Errno::ENOENT)?;
                    }
                    store.link(parent, name, ino)?;
                    hardlinked_inos.push(ino);
                    continue;
                } else if kind.is_character_special() || kind.is_block_special() || kind.is_fifo() {
                    report.nodes += 1;
                    let ty = if kind.is_character_special() {
                        mode::S_IFCHR
                    } else if kind.is_block_special() {
                        mode::S_IFBLK
                    } else {
                        mode::S_IFIFO
                    };
                    let major = header.device_major().ok().flatten().unwrap_or(0) as u64;
                    let minor = header.device_minor().ok().flatten().unwrap_or(0) as u64;
                    let rdev = encode_rdev(major, minor);
                    (
                        store.mknod(parent, name, ty | perm, rdev, uid, gid)?,
                        ty,
                        None,
                    )
                } else {
                    continue; // metadata entries such as pax headers
                };
                apply_xattrs(store, ino, file_type, &xattrs)?;
                if let Some(file) = reg_file {
                    store.set_times_open(ino, &file, None, Some(FileTime::At(mtime_ns)))?;
                    store.cache_object_stat(ino, &file)?;
                } else {
                    store.set_mtime(ino, mtime_ns)?;
                }
            }
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(Errno::ECANCELED);
        }
        // Drain trailing zero blocks through GzDecoder so its CRC32 and ISIZE trailer are verified.
        let mut gz = archive.into_inner();
        copy_cancellable(&mut gz, &mut io::sink(), &mut copy_buf, cancel)?;
        gz.into_inner().finish_progress();

        hardlinked_inos.sort_unstable();
        hardlinked_inos.dedup();
        for ino in hardlinked_inos {
            if store.kind(ino)? == mode::S_IFREG
                && let Ok(file) = store.open_object(ino, false)
            {
                store.cache_object_stat(ino, &file)?;
            }
        }
        for (ino, mtime_ns) in dir_times {
            store.set_mtime(ino, mtime_ns)?;
        }
        Ok(report)
    })
}

struct CountingReader<'a, R, F> {
    inner: R,
    cancel: &'a AtomicBool,
    on_progress: F,
    bytes: u64,
    last_reported: u64,
}

impl<'a, R: Read, F: FnMut(u64)> CountingReader<'a, R, F> {
    fn new(inner: R, cancel: &'a AtomicBool, on_progress: F) -> Self {
        Self {
            inner,
            cancel,
            on_progress,
            bytes: 0,
            last_reported: 0,
        }
    }

    fn finish_progress(&mut self) {
        if self.bytes > self.last_reported {
            self.last_reported = self.bytes;
            (self.on_progress)(self.bytes);
        }
    }
}

impl<R: Read, F: FnMut(u64)> Read for CountingReader<'_, R, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
        let n = self.inner.read(buf)?;
        self.bytes += n as u64;
        if self.bytes - self.last_reported >= PROGRESS_BYTES {
            self.last_reported = self.bytes;
            (self.on_progress)(self.bytes);
        }
        Ok(n)
    }
}

fn copy_cancellable(
    src: &mut impl Read,
    dst: &mut impl Write,
    buf: &mut [u8],
    cancel: &AtomicBool,
) -> Result<u64, Errno> {
    let mut total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(Errno::ECANCELED);
        }
        let n = match src.read(buf) {
            Ok(0) => return Ok(total),
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(tar_err(e, cancel)),
        };
        dst.write_all(&buf[..n]).map_err(|e| tar_err(e, cancel))?;
        total += n as u64;
    }
}

fn encode_rdev(major: u64, minor: u64) -> u64 {
    ((major & !0xfff) << 32) | ((major & 0xfff) << 8) | ((minor & !0xff) << 12) | (minor & 0xff)
}

fn tar_err(e: io::Error, cancel: &AtomicBool) -> Errno {
    stream_io_err("rootfs import", e, cancel)
}

/// Maps host I/O errors from streaming tar/gzip import or export into store `Errno`, preserving
/// cancellation and `ENOSPC` while logging unexpected failures.
pub(super) fn stream_io_err(context: &str, e: io::Error, cancel: &AtomicBool) -> Errno {
    if cancel.load(Ordering::Relaxed) {
        return Errno::ECANCELED;
    }
    if let Some(code) = e.raw_os_error() {
        if code == libc::ENOSPC {
            return Errno::ENOSPC;
        }
        if code == libc::ECANCELED {
            return Errno::ECANCELED;
        }
    }
    if e.kind() == io::ErrorKind::StorageFull {
        return Errno::ENOSPC;
    }
    crate::debug::log(format_args!("{context}: {e}"));
    Errno::EIO
}

/// An extended attribute `(name, value)` extracted from a PAX header.
type Xattr = (Vec<u8>, Vec<u8>);

/// Extracts `SCHILY.xattr.<name>` PAX extended attributes from a tar entry.
fn extract_xattrs(
    entry: &mut tar::Entry<'_, impl Read>,
    cancel: &AtomicBool,
) -> Result<Vec<Xattr>, Errno> {
    let Some(exts) = entry.pax_extensions().map_err(|e| tar_err(e, cancel))? else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for ext in exts {
        let ext = ext.map_err(|e| tar_err(e, cancel))?;
        if let Some(name) = ext.key_bytes().strip_prefix(PAX_XATTR_PREFIX) {
            out.push((name.to_vec(), ext.value_bytes().to_vec()));
        }
    }
    Ok(out)
}

/// Stores supported PAX xattrs on `ino`, skipping unsupported namespaces, invalid capabilities or
/// ACLs, and xattrs disallowed for `file_type`.
fn apply_xattrs(store: &Store, ino: Ino, file_type: u32, xattrs: &[Xattr]) -> Result<(), Errno> {
    for (name, value) in xattrs {
        if let Some(encoded) = filter_xattr(name, value, file_type) {
            store.set_xattr(ino, name, &encoded, false, false)?;
        }
    }
    Ok(())
}

fn filter_xattr<'a>(name: &[u8], value: &'a [u8], file_type: u32) -> Option<Cow<'a, [u8]>> {
    if name.len() > XATTR_NAME_MAX || name.contains(&0) || value.len() > XATTR_SIZE_MAX {
        return None;
    }
    if let Some(rest) = name.strip_prefix(b"security.") {
        if rest.is_empty() || (name == XATTR_NAME_CAPS && !FileCaps::valid_xattr(value)) {
            return None;
        }
        return Some(Cow::Borrowed(value));
    }
    if name
        .strip_prefix(b"trusted.")
        .is_some_and(|r| !r.is_empty())
    {
        return Some(Cow::Borrowed(value));
    }
    if name.strip_prefix(b"user.").is_some_and(|r| !r.is_empty()) {
        return matches!(file_type, mode::S_IFREG | mode::S_IFDIR).then_some(Cow::Borrowed(value));
    }
    if name == ACL_ACCESS || name == ACL_DEFAULT {
        if file_type == mode::S_IFLNK || (name == ACL_DEFAULT && file_type != mode::S_IFDIR) {
            return None;
        }
        let entries = acl::acl_entries(value).ok()?;
        acl::acl_valid(&entries).ok()?;
        if name == ACL_ACCESS && !acl::extended(&entries) {
            return None;
        }
        return Some(Cow::Owned(acl::acl_encode(&entries)));
    }
    None
}

/// Splits a path into components, dropping empty components, `.` and the leading `/`; EINVAL on
/// `..`.
fn components(path: &[u8]) -> Result<Vec<&[u8]>, Errno> {
    let mut out = Vec::new();
    for c in path.split(|&b| b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => return Err(Errno::EINVAL),
            c => out.push(c),
        }
    }
    Ok(out)
}

/// Finds (creating it if needed) the directory for a path, without following symlinks.
fn ensure_dir(store: &Store, comps: &[&[u8]], report: &mut ImportReport) -> Result<Ino, Errno> {
    let mut dir = ROOT;
    for c in comps {
        dir = match store.lookup(dir, c)? {
            Some(ino) => {
                if store.kind(ino)? != mode::S_IFDIR {
                    return Err(Errno::ENOTDIR);
                }
                ino
            }
            None => {
                report.dirs += 1;
                store.mkdir(dir, c, 0o755, 0, 0)?
            }
        };
    }
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tar_gz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut builder = tar::Builder::new(Vec::new());
        build(&mut builder);
        let raw = builder.into_inner().unwrap();
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        gz.finish().unwrap()
    }

    fn header(kind: tar::EntryType, mode: u32, size: u64) -> tar::Header {
        let mut h = tar::Header::new_gnu();
        h.set_entry_type(kind);
        h.set_mode(mode);
        h.set_size(size);
        h.set_mtime(1_700_000_000);
        h.set_uid(0);
        h.set_gid(0);
        h
    }

    #[test]
    fn imports_files_links_and_modes() {
        let data = tar_gz(|b| {
            b.append_data(
                &mut header(tar::EntryType::Directory, 0o755, 0),
                "./bin/",
                &[][..],
            )
            .unwrap();
            b.append_data(
                &mut header(tar::EntryType::Regular, 0o4755, 5),
                "./bin/busybox",
                &b"hello"[..],
            )
            .unwrap();
            let mut l = header(tar::EntryType::Symlink, 0o777, 0);
            b.append_link(&mut l, "./bin/ls", "/bin/busybox").unwrap();
            let mut h = header(tar::EntryType::Link, 0o755, 0);
            b.append_link(&mut h, "./sbin/bb", "./bin/busybox").unwrap();
        });
        let dir = std::env::temp_dir().join(format!("appine-import-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::create(&dir).unwrap();
        let report = import_tar_gz(&store, &data[..]).unwrap();
        assert_eq!((report.files, report.symlinks, report.hardlinks), (1, 1, 1));

        let bin = store.lookup(ROOT, b"bin").unwrap().unwrap();
        let busybox = store.lookup(bin, b"busybox").unwrap().unwrap();
        let st = store.stat(busybox).unwrap();
        assert_eq!((st.mode, st.size, st.nlink), (mode::S_IFREG | 0o4755, 5, 2));
        assert_eq!(st.mtime_ns, 1_700_000_000 * 1_000_000_000);
        // The directory's mtime is the one from the tar, not the time entries were created in it
        assert_eq!(
            store.stat(bin).unwrap().mtime_ns,
            1_700_000_000 * 1_000_000_000
        );
        let ls = store.lookup(bin, b"ls").unwrap().unwrap();
        assert_eq!(store.readlink(ls).unwrap(), b"/bin/busybox");
        let sbin = store.lookup(ROOT, b"sbin").unwrap().unwrap();
        assert_eq!(store.lookup(sbin, b"bb").unwrap(), Some(busybox));

        // Reopen cold: both the regular file and its hardlink must have persisted host stats.
        store.commit().unwrap();
        drop(store);
        let store = Store::open(&dir, &[]).unwrap();
        let cold = store.stat(busybox).unwrap();
        assert_eq!(
            (cold.size, cold.nlink, cold.mtime_ns),
            (5, 2, 1_700_000_000 * 1_000_000_000)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_parent_components() {
        assert_eq!(components(b"./a/../b"), Err(Errno::EINVAL));
        assert_eq!(components(b"/a//b/.").unwrap(), vec![&b"a"[..], &b"b"[..]]);
    }

    #[test]
    fn imports_pax_xattrs_and_file_capabilities() {
        use crate::cred::Cred;

        // v2 security.capability: effective + CAP_NET_RAW (bit 13) in permitted set.
        let mut cap_v2 = [0u8; 20];
        cap_v2[..4].copy_from_slice(&0x0200_0001u32.to_le_bytes());
        cap_v2[4..8].copy_from_slice(&(1u32 << 13).to_le_bytes());

        // v3 security.capability with rootid 100000 and CAP_NET_BIND_SERVICE (bit 10).
        let mut cap_v3 = [0u8; 24];
        cap_v3[..4].copy_from_slice(&0x0300_0001u32.to_le_bytes());
        cap_v3[4..8].copy_from_slice(&(1u32 << 10).to_le_bytes());
        cap_v3[20..24].copy_from_slice(&100_000u32.to_le_bytes());

        // Valid extended POSIX ACL (owner rwx, named user 1000 r-x, group r-x, mask r-x, other r-x).
        let ext_acl = acl::acl_encode(&[
            (0x01, 7, u32::MAX),
            (0x02, 5, 1000),
            (0x04, 5, u32::MAX),
            (0x10, 5, u32::MAX),
            (0x20, 5, u32::MAX),
        ]);

        let add = |b: &mut tar::Builder<Vec<u8>>,
                   kind: tar::EntryType,
                   path: &str,
                   body: &[u8],
                   xattrs: &[(&str, &[u8])]| {
            b.append_pax_extensions(xattrs.iter().copied()).unwrap();
            b.append_data(&mut header(kind, 0o755, body.len() as u64), path, body)
                .unwrap();
        };

        let data = tar_gz(|b| {
            add(
                b,
                tar::EntryType::Directory,
                "./",
                b"",
                &[("SCHILY.xattr.user.root", b"yes")],
            );
            add(
                b,
                tar::EntryType::Directory,
                "./etc/",
                b"",
                &[
                    ("SCHILY.xattr.user.dir", b"etc-val"),
                    ("SCHILY.xattr.trusted.tag", b"dir-tag"),
                    ("SCHILY.xattr.system.posix_acl_default", &ext_acl),
                ],
            );
            add(
                b,
                tar::EntryType::Regular,
                "./bin/ping",
                b"ELF\0",
                &[
                    ("SCHILY.xattr.security.capability", &cap_v2),
                    (
                        "SCHILY.xattr.security.selinux",
                        b"system_u:object_r:ping_t:s0\0",
                    ),
                    ("SCHILY.xattr.user.comment", b"ping binary"),
                    ("SCHILY.xattr.system.posix_acl_access", &ext_acl),
                    ("SCHILY.xattr.unknown.ignored", b"skip"),
                ],
            );
            add(
                b,
                tar::EntryType::Regular,
                "./bin/capv3",
                b"ok",
                &[("SCHILY.xattr.security.capability", &cap_v3)],
            );
            add(
                b,
                tar::EntryType::Regular,
                "./bin/badcap",
                b"no",
                &[("SCHILY.xattr.security.capability", b"bad!")],
            );

            b.append_pax_extensions([
                ("SCHILY.xattr.user.on_link", &b"disallowed"[..]),
                ("SCHILY.xattr.trusted.on_link", &b"allowed"[..]),
                ("SCHILY.xattr.system.posix_acl_access", &ext_acl[..]),
            ])
            .unwrap();
            let mut l = header(tar::EntryType::Symlink, 0o777, 0);
            b.append_link(&mut l, "./bin/link", "/bin/ping").unwrap();
        });

        let dir = std::env::temp_dir().join(format!("appine-import-xattr-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::create(&dir).unwrap();
        import_tar_gz(&store, &data[..]).unwrap();

        // Root and directory xattrs + default ACL
        assert_eq!(store.get_xattr(ROOT, b"user.root").unwrap(), b"yes");
        let etc = store.lookup(ROOT, b"etc").unwrap().unwrap();
        assert_eq!(store.get_xattr(etc, b"user.dir").unwrap(), b"etc-val");
        assert_eq!(store.get_xattr(etc, b"trusted.tag").unwrap(), b"dir-tag");
        assert_eq!(store.get_xattr(etc, ACL_DEFAULT).unwrap(), ext_acl);

        // Regular file with v2 capabilities, security/user xattrs, and extended access ACL
        let bin = store.lookup(ROOT, b"bin").unwrap().unwrap();
        let ping = store.lookup(bin, b"ping").unwrap().unwrap();
        assert!(store.has_file_caps(ping).unwrap());
        let stored_cap = store.get_xattr(ping, XATTR_NAME_CAPS).unwrap();
        assert_eq!(stored_cap, cap_v2);
        let parsed = FileCaps::parse(&stored_cap, &Cred::root())
            .unwrap()
            .unwrap();
        assert!(parsed.effective);
        assert_eq!(parsed.permitted, 1u64 << 13);
        assert_eq!(
            store.get_xattr(ping, b"security.selinux").unwrap(),
            b"system_u:object_r:ping_t:s0\0"
        );
        assert_eq!(
            store.get_xattr(ping, b"user.comment").unwrap(),
            b"ping binary"
        );
        assert_eq!(store.get_xattr(ping, ACL_ACCESS).unwrap(), ext_acl);
        assert_eq!(
            store.get_xattr(ping, b"unknown.ignored"),
            Err(Errno::ENODATA)
        );
        assert!(store.attrs(ping).unwrap().access_acl.is_some());

        // v3 capabilities stored verbatim; invalid capability blob skipped
        let capv3_ino = store.lookup(bin, b"capv3").unwrap().unwrap();
        assert!(store.has_file_caps(capv3_ino).unwrap());
        assert_eq!(store.get_xattr(capv3_ino, XATTR_NAME_CAPS).unwrap(), cap_v3);
        let badcap = store.lookup(bin, b"badcap").unwrap().unwrap();
        assert!(!store.has_file_caps(badcap).unwrap());
        assert_eq!(
            store.get_xattr(badcap, XATTR_NAME_CAPS),
            Err(Errno::ENODATA)
        );

        // Symlink: trusted.* preserved, user.* and POSIX ACL skipped
        let link = store.lookup(bin, b"link").unwrap().unwrap();
        assert_eq!(
            store.get_xattr(link, b"trusted.on_link").unwrap(),
            b"allowed"
        );
        assert_eq!(store.get_xattr(link, b"user.on_link"), Err(Errno::ENODATA));
        assert_eq!(store.get_xattr(link, ACL_ACCESS), Err(Errno::ENODATA));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejects_directory_over_non_directory_collision() {
        let data = tar_gz(|b| {
            b.append_data(
                &mut header(tar::EntryType::Regular, 0o644, 4),
                "./conflict",
                &b"data"[..],
            )
            .unwrap();
            b.append_data(
                &mut header(tar::EntryType::Directory, 0o755, 0),
                "./conflict/",
                &[][..],
            )
            .unwrap();
        });
        let dir =
            std::env::temp_dir().join(format!("appine-import-collision-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::create(&dir).unwrap();
        assert_eq!(import_tar_gz(&store, &data[..]), Err(Errno::ENOTDIR));
        // Transaction rolled back cleanly: no entries under root and no leaked objects.
        assert!(store.readdir(ROOT).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.join("objects")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cancels_import_mid_stream_and_rolls_back() {
        let mut state = 0x1234_5678_9abc_def0u64;
        let payload: Vec<u8> = (0..512 * 1024)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 32) as u8
            })
            .collect();
        let data = tar_gz(|b| {
            b.append_data(
                &mut header(tar::EntryType::Regular, 0o644, payload.len() as u64),
                "./big.bin",
                &payload[..],
            )
            .unwrap();
            b.append_data(
                &mut header(tar::EntryType::Regular, 0o644, 5),
                "./second.bin",
                &b"after"[..],
            )
            .unwrap();
        });
        let dir = std::env::temp_dir().join(format!("appine-import-cancel-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = Store::create(&dir).unwrap();

        struct CancelAfterFirstRead<'a> {
            inner: &'a [u8],
            cancel: &'a AtomicBool,
            reads: usize,
        }
        impl Read for CancelAfterFirstRead<'_> {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                self.reads += 1;
                if self.reads >= 2 {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                let take = buf.len().min(4096).min(self.inner.len());
                buf[..take].copy_from_slice(&self.inner[..take]);
                self.inner = &self.inner[take..];
                Ok(take)
            }
        }

        let cancel = AtomicBool::new(false);
        let reader = CancelAfterFirstRead {
            inner: &data,
            cancel: &cancel,
            reads: 0,
        };
        assert_eq!(
            import_tar_gz_cancellable(&store, reader, &cancel, |_| {}),
            Err(Errno::ECANCELED)
        );
        assert!(store.readdir(ROOT).unwrap().is_empty());
        assert_eq!(std::fs::read_dir(dir.join("objects")).unwrap().count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
