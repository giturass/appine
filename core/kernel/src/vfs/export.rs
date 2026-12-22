//! Streams a rootfs backup as a PAX `.tar.gz` archive and validates imported stores (the
//! `kernel/store-host` map).
//!
//! Export walks reachable persistent `dentries` depth-first from `ROOT` in deterministic
//! `ORDER BY name` order inside a single read snapshot, skipping transient runtime directories'
//! contents and rebuildable package caches while preserving their directory nodes.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fmt;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;

use crate::errno::Errno;
use crate::vfs::browse;
use crate::vfs::import::stream_io_err;
use crate::vfs::store::{Ino, ROOT, Stat, Store, mode};

/// Prefix for PAX extended-attribute records, matching `vfs/import.rs`.
const PAX_XATTR_PREFIX: &[u8] = b"SCHILY.xattr.";
/// Gzip compression level balancing throughput and archive size on mobile CPUs.
const GZIP_LEVEL: u32 = 3;
/// Maximum value representable in an 8-byte ustar octal field (7 digits + NUL).
const USTAR_OCTAL_7_MAX: u64 = 0o777_7777;
/// Maximum value representable in a 12-byte ustar octal field (11 digits + NUL).
const USTAR_OCTAL_11_MAX: u64 = 0o777_7777_7777;
/// Maximum entry interval between export progress callbacks.
const PROGRESS_ENTRIES: u64 = 50;
/// Maximum compressed byte interval between export progress callbacks (256 KiB).
const PROGRESS_BYTES: u64 = 256 * 1024;
/// Maximum depth for `#!` interpreter indirection during validation (matches Linux
/// `BINPRM_MAX_RECURSION`).
const MAX_SHEBANG_DEPTH: usize = 4;

const ELF_MAGIC: &[u8; 4] = b"\x7fELF";
const ELFCLASS64: u8 = 2;
const ELFDATA2LSB: u8 = 1;
const EM_AARCH64: u16 = 183;

/// An extended attribute or PAX `(key, value)` pair.
type PaxPair = (Vec<u8>, Vec<u8>);

/// Summary of a completed backup export.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportReport {
    /// Number of archive entries written (excluding PAX metadata headers).
    pub entries: u64,
    /// Total compressed bytes written to the output stream.
    pub bytes: u64,
}

/// Guest distribution detected in an imported backup store.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupDistro {
    Alpine,
    Debian,
}

impl BackupDistro {
    /// Stable identifier shared with Android (`Rootfs.Distro`).
    pub fn as_str(self) -> &'static str {
        match self {
            BackupDistro::Alpine => "alpine",
            BackupDistro::Debian => "debian",
        }
    }
}

/// Why an imported backup store was rejected before activation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupValidationError {
    /// Neither `/etc/alpine-release` nor `/etc/debian_version` was found.
    UnsupportedDistro,
    /// `/bin/sh` (or its `#!` interpreter) is an ELF for an unsupported architecture.
    WrongArchitecture,
    /// Missing `/etc/passwd` or `/bin/sh`, symlink loop, non-executable shell, or non-ELF target.
    InvalidArchive,
    /// Underlying store or host I/O error.
    Io(Errno),
}

impl fmt::Display for BackupValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            BackupValidationError::UnsupportedDistro => f.write_str("unsupported distribution"),
            BackupValidationError::WrongArchitecture => f.write_str("wrong architecture"),
            BackupValidationError::InvalidArchive => f.write_str("invalid backup archive"),
            BackupValidationError::Io(errno) => write!(f, "validation I/O error: {errno}"),
        }
    }
}

/// Streams a backup of `store` as a PAX `.tar.gz` archive into `writer`.
///
/// `on_progress` receives `(done_entries, total_entries, compressed_bytes_written)`, throttled to
/// at most every 50 entries or 256 KiB written, plus a final callback once compression finishes.
pub fn export_tar_gz(
    store: &Store,
    writer: impl Write,
    cancel: &AtomicBool,
    on_progress: impl FnMut(u64, u64, u64),
) -> Result<ExportReport, Errno> {
    store.snapshot(|store| {
        let total_entries = store.dentry_count()?.saturating_add(1);
        let xattr_inos = store.xattr_inos()?;
        let written = Rc::new(Cell::new(0u64));
        let counting = CountingWriter {
            inner: writer,
            written: Rc::clone(&written),
        };
        let gz = GzEncoder::new(counting, Compression::new(GZIP_LEVEL));
        let mut exporter = Exporter {
            store,
            builder: tar::Builder::new(gz),
            hardlinks: HashMap::new(),
            xattr_inos,
            cancel,
            written_entries: 0,
            progress: ProgressTracker {
                total: total_entries,
                done: 0,
                last_entries: 0,
                last_bytes: 0,
                written: Rc::clone(&written),
                on_progress,
            },
        };

        // Emit the root directory itself first to preserve its mode, owner, mtime, and xattrs.
        if exporter.cancelled() {
            return Err(Errno::ECANCELED);
        }
        let root_stat = store.stat(ROOT)?;
        exporter.append_non_file_entry(ROOT, &root_stat, b"./", tar::EntryType::Directory, None)?;
        exporter.progress.advance_entry();

        let mut path_buf = Vec::with_capacity(256);
        exporter.export_dir(ROOT, &mut path_buf)?;

        if exporter.cancelled() {
            return Err(Errno::ECANCELED);
        }
        let gz = exporter
            .builder
            .into_inner()
            .map_err(|e| export_io_err(e, cancel))?;
        let mut counting = gz.finish().map_err(|e| export_io_err(e, cancel))?;
        counting
            .inner
            .flush()
            .map_err(|e| export_io_err(e, cancel))?;

        let final_bytes = written.get();
        let entries = exporter.written_entries;
        exporter.progress.finish(final_bytes);
        Ok(ExportReport {
            entries,
            bytes: final_bytes,
        })
    })
}

/// Validates an imported store before publication, detecting its supported distribution and
/// verifying `/etc/passwd` and an executable aarch64 `/bin/sh`.
pub fn validate_imported_store(store: &Store) -> Result<BackupDistro, BackupValidationError> {
    store
        .snapshot(|store| {
            let result = validate_in_snapshot(store);
            Ok(result)
        })
        .map_err(BackupValidationError::Io)?
}

fn validate_in_snapshot(store: &Store) -> Result<BackupDistro, BackupValidationError> {
    let distro = if resolves_to_regular(store, b"/etc/alpine-release")? {
        BackupDistro::Alpine
    } else if resolves_to_regular(store, b"/etc/debian_version")? {
        BackupDistro::Debian
    } else {
        return Err(BackupValidationError::UnsupportedDistro);
    };

    if !resolves_to_regular(store, b"/etc/passwd")? {
        return Err(BackupValidationError::InvalidArchive);
    }

    validate_executable_aarch64(store, b"/bin/sh", 0)?;
    Ok(distro)
}

fn resolves_to_regular(store: &Store, path: &[u8]) -> Result<bool, BackupValidationError> {
    match browse::resolve(store, path) {
        Ok(ino) => Ok(store.kind(ino).map_err(BackupValidationError::Io)? == mode::S_IFREG),
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => Ok(false),
        Err(e) => Err(BackupValidationError::Io(e)),
    }
}

fn validate_executable_aarch64(
    store: &Store,
    path: &[u8],
    depth: usize,
) -> Result<(), BackupValidationError> {
    let ino = match browse::resolve(store, path) {
        Ok(ino) => ino,
        Err(Errno::ENOENT | Errno::ENOTDIR | Errno::ELOOP) => {
            return Err(BackupValidationError::InvalidArchive);
        }
        Err(e) => return Err(BackupValidationError::Io(e)),
    };
    let st = store.attrs(ino).map_err(BackupValidationError::Io)?;
    if st.kind() != mode::S_IFREG || (st.mode & 0o111) == 0 {
        return Err(BackupValidationError::InvalidArchive);
    }
    let mut file = store
        .open_object_readonly(ino)
        .map_err(BackupValidationError::Io)?;
    let mut header = [0u8; 256];
    let n = read_prefix(&mut file, &mut header).map_err(BackupValidationError::Io)?;
    let bytes = &header[..n];

    if bytes.starts_with(b"#!") {
        if depth >= MAX_SHEBANG_DEPTH {
            return Err(BackupValidationError::InvalidArchive);
        }
        let interp =
            parse_shebang_interpreter(bytes).ok_or(BackupValidationError::InvalidArchive)?;
        return validate_executable_aarch64(store, interp, depth + 1);
    }

    if !bytes.starts_with(ELF_MAGIC) {
        return Err(BackupValidationError::InvalidArchive);
    }
    if bytes.len() < 20 {
        return Err(BackupValidationError::InvalidArchive);
    }
    let ei_class = bytes[4];
    let ei_data = bytes[5];
    let e_machine = u16::from_le_bytes([bytes[18], bytes[19]]);
    if ei_class != ELFCLASS64 || ei_data != ELFDATA2LSB || e_machine != EM_AARCH64 {
        return Err(BackupValidationError::WrongArchitecture);
    }
    Ok(())
}

fn read_prefix(file: &mut File, buf: &mut [u8]) -> Result<usize, Errno> {
    let mut read_total = 0;
    while read_total < buf.len() {
        match file.read(&mut buf[read_total..]) {
            Ok(0) => break,
            Ok(n) => read_total += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(Errno(e.raw_os_error().unwrap_or(Errno::EIO.0))),
        }
    }
    Ok(read_total)
}

fn parse_shebang_interpreter(header: &[u8]) -> Option<&[u8]> {
    let rest = header.strip_prefix(b"#!")?;
    let line_end = rest
        .iter()
        .position(|&b| b == b'\n' || b == b'\r' || b == 0)
        .unwrap_or(rest.len());
    let line = &rest[..line_end];
    let start = line.iter().position(|&b| b != b' ' && b != b'\t')?;
    let trimmed = &line[start..];
    let end = trimmed
        .iter()
        .position(|&b| b == b' ' || b == b'\t')
        .unwrap_or(trimmed.len());
    let interp = &trimmed[..end];
    if interp.starts_with(b"/") {
        Some(interp)
    } else {
        None
    }
}

struct Exporter<'a, W: Write, F> {
    store: &'a Store,
    builder: tar::Builder<GzEncoder<CountingWriter<W>>>,
    hardlinks: HashMap<Ino, Vec<u8>>,
    xattr_inos: HashSet<Ino>,
    cancel: &'a AtomicBool,
    written_entries: u64,
    progress: ProgressTracker<F>,
}

impl<W: Write, F: FnMut(u64, u64, u64)> Exporter<'_, W, F> {
    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    fn xattrs_for(&self, ino: Ino) -> Result<Vec<PaxPair>, Errno> {
        if !self.xattr_inos.contains(&ino) {
            return Ok(Vec::new());
        }
        collect_xattrs(self.store, ino)
    }

    fn export_dir(&mut self, dir: Ino, parent_path: &mut Vec<u8>) -> Result<(), Errno> {
        for entry in self.store.readdir(dir)?.iter() {
            if self.cancelled() {
                return Err(Errno::ECANCELED);
            }
            let saved_len = parent_path.len();
            if saved_len > 0 {
                parent_path.push(b'/');
            }
            parent_path.extend_from_slice(&entry.name);

            let result = self.export_entry(entry.ino, parent_path);
            parent_path.truncate(saved_len);
            result?;
        }
        Ok(())
    }

    fn export_entry(&mut self, ino: Ino, rel_path: &mut Vec<u8>) -> Result<(), Errno> {
        let kind = self.store.kind(ino)?;

        // Skip /etc/appine/browser regular file (regenerated with a fresh port & token on start)
        // and Unix domain sockets (not representable in standard tar).
        if (rel_path.as_slice() == b"etc/appine/browser" && kind == mode::S_IFREG)
            || kind == mode::S_IFSOCK
        {
            self.progress.advance_entry();
            return Ok(());
        }

        if kind == mode::S_IFDIR {
            let st = self.store.stat(ino)?;
            let mut dir_path = Vec::with_capacity(rel_path.len() + 1);
            dir_path.extend_from_slice(rel_path);
            dir_path.push(b'/');
            self.append_non_file_entry(ino, &st, &dir_path, tar::EntryType::Directory, None)?;
            self.progress.advance_entry();

            return match rel_path.as_slice() {
                b"run" | b"dev/shm" | b"tmp" | b"var/cache/apk" => Ok(()),
                b"var/cache/apt/archives" => {
                    if let Some(partial_ino) = self.store.lookup(ino, b"partial")?
                        && self.store.kind(partial_ino)? == mode::S_IFDIR
                    {
                        let partial_stat = self.store.stat(partial_ino)?;
                        self.append_non_file_entry(
                            partial_ino,
                            &partial_stat,
                            b"var/cache/apt/archives/partial/",
                            tar::EntryType::Directory,
                            None,
                        )?;
                        self.progress.advance_entry();
                    }
                    Ok(())
                }
                _ => self.export_dir(ino, rel_path),
            };
        }

        // Non-directory entries: emit secondary hardlinks as EntryType::Link to the first path.
        let attrs = self.store.attrs(ino)?;
        if attrs.nlink > 1 {
            if let Some(first_path) = self.hardlinks.get(&ino).cloned() {
                self.append_hardlink(&attrs, rel_path, &first_path)?;
                self.progress.advance_entry();
                return Ok(());
            }
            self.hardlinks.insert(ino, rel_path.clone());
        }

        match kind {
            mode::S_IFREG => {
                let file = self.store.open_object_readonly(ino)?;
                let st = self.store.stat_open(ino, &file)?;
                self.append_regular_file(ino, &st, rel_path, file)?;
            }
            mode::S_IFLNK => {
                let target = self.store.readlink(ino)?;
                self.append_non_file_entry(
                    ino,
                    &attrs,
                    rel_path,
                    tar::EntryType::Symlink,
                    Some(&target),
                )?;
            }
            mode::S_IFIFO | mode::S_IFCHR | mode::S_IFBLK => {
                let entry_type = match kind {
                    mode::S_IFIFO => tar::EntryType::Fifo,
                    mode::S_IFCHR => tar::EntryType::Char,
                    _ => tar::EntryType::Block,
                };
                self.append_non_file_entry(ino, &attrs, rel_path, entry_type, None)?;
            }
            _ => {}
        }
        self.progress.advance_entry();
        Ok(())
    }

    fn append_regular_file(
        &mut self,
        ino: Ino,
        st: &Stat,
        path: &[u8],
        file: File,
    ) -> Result<(), Errno> {
        let xattrs = self.xattrs_for(ino)?;
        let header =
            self.build_header_and_pax(st, path, tar::EntryType::Regular, st.size, None, &xattrs)?;
        let mut reader = CancellableFileReader {
            file,
            remaining: st.size,
            cancel: self.cancel,
            progress: &mut self.progress,
        };
        self.builder
            .append(&header, &mut reader)
            .map_err(|e| export_io_err(e, self.cancel))?;
        if reader.remaining != 0 {
            return Err(Errno::EIO);
        }
        self.written_entries += 1;
        Ok(())
    }

    fn append_non_file_entry(
        &mut self,
        ino: Ino,
        st: &Stat,
        path: &[u8],
        entry_type: tar::EntryType,
        link_target: Option<&[u8]>,
    ) -> Result<(), Errno> {
        let xattrs = self.xattrs_for(ino)?;
        let header = self.build_header_and_pax(st, path, entry_type, 0, link_target, &xattrs)?;
        self.builder
            .append(&header, io::empty())
            .map_err(|e| export_io_err(e, self.cancel))?;
        self.written_entries += 1;
        Ok(())
    }

    fn append_hardlink(&mut self, st: &Stat, path: &[u8], target: &[u8]) -> Result<(), Errno> {
        let header =
            self.build_header_and_pax(st, path, tar::EntryType::Link, 0, Some(target), &[])?;
        self.builder
            .append(&header, io::empty())
            .map_err(|e| export_io_err(e, self.cancel))?;
        self.written_entries += 1;
        Ok(())
    }

    fn build_header_and_pax(
        &mut self,
        st: &Stat,
        path: &[u8],
        entry_type: tar::EntryType,
        size: u64,
        link_target: Option<&[u8]>,
        xattrs: &[PaxPair],
    ) -> Result<tar::Header, Errno> {
        let mut header = tar::Header::new_ustar();
        header.set_entry_type(entry_type);
        header.set_mode(st.mode & 0o7777);

        let mut pax: Vec<PaxPair> = Vec::new();

        if !try_set_ustar_path(&mut header, path) {
            pax.push((b"path".to_vec(), path.to_vec()));
            let fallback = fallback_ustar_name(path, entry_type == tar::EntryType::Directory);
            header
                .set_path(&fallback)
                .map_err(|e| export_io_err(e, self.cancel))?;
        }

        if let Some(target) = link_target
            && !try_set_ustar_link(&mut header, target)
        {
            pax.push((b"linkpath".to_vec(), target.to_vec()));
            header
                .set_link_name("pax")
                .map_err(|e| export_io_err(e, self.cancel))?;
        }

        set_ustar_or_pax(&mut pax, b"uid", st.uid as u64, USTAR_OCTAL_7_MAX, |v| {
            header.set_uid(v)
        });
        set_ustar_or_pax(&mut pax, b"gid", st.gid as u64, USTAR_OCTAL_7_MAX, |v| {
            header.set_gid(v)
        });
        set_ustar_or_pax(&mut pax, b"size", size, USTAR_OCTAL_11_MAX, |v| {
            header.set_size(v)
        });
        let mtime_sec = if st.mtime_ns > 0 {
            (st.mtime_ns / 1_000_000_000) as u64
        } else {
            0
        };
        set_ustar_or_pax(&mut pax, b"mtime", mtime_sec, USTAR_OCTAL_11_MAX, |v| {
            header.set_mtime(v)
        });

        if matches!(entry_type, tar::EntryType::Char | tar::EntryType::Block) {
            let (major, minor) = decode_rdev(st.rdev);
            header
                .set_device_major(major)
                .map_err(|e| export_io_err(e, self.cancel))?;
            header
                .set_device_minor(minor)
                .map_err(|e| export_io_err(e, self.cancel))?;
        }

        for (name, val) in xattrs {
            let mut key = Vec::with_capacity(PAX_XATTR_PREFIX.len() + name.len());
            key.extend_from_slice(PAX_XATTR_PREFIX);
            key.extend_from_slice(name);
            pax.push((key, val.clone()));
        }

        if !pax.is_empty() {
            append_pax_header(&mut self.builder, &pax)
                .map_err(|e| export_io_err(e, self.cancel))?;
        }

        header.set_cksum();
        Ok(header)
    }
}

fn set_ustar_or_pax(
    pax: &mut Vec<PaxPair>,
    key: &[u8],
    value: u64,
    ustar_max: u64,
    set_header: impl FnOnce(u64),
) {
    if value > ustar_max {
        pax.push((key.to_vec(), value.to_string().into_bytes()));
        set_header(0);
    } else {
        set_header(value);
    }
}

fn decode_rdev(rdev: u64) -> (u32, u32) {
    let major = (((rdev >> 32) & 0xffff_f000) | ((rdev >> 8) & 0x0000_0fff)) as u32;
    let minor = (((rdev >> 12) & 0xffff_ff00) | (rdev & 0x0000_00ff)) as u32;
    (major, minor)
}

fn collect_xattrs(store: &Store, ino: Ino) -> Result<Vec<PaxPair>, Errno> {
    let names = store.list_xattr(ino)?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        match store.get_xattr(ino, &name) {
            Ok(val) => out.push((name, val)),
            Err(Errno::ENODATA) => {}
            Err(e) => return Err(e),
        }
    }
    Ok(out)
}

fn try_set_ustar_path(header: &mut tar::Header, path: &[u8]) -> bool {
    if path.len() > 99 || !path.is_ascii() {
        return false;
    }
    header.set_path(OsStr::from_bytes(path)).is_ok()
}

fn try_set_ustar_link(header: &mut tar::Header, target: &[u8]) -> bool {
    if target.len() > 99 || !target.is_ascii() {
        return false;
    }
    header.set_link_name(OsStr::from_bytes(target)).is_ok()
}

fn fallback_ustar_name(path: &[u8], is_dir: bool) -> String {
    let mut s = String::new();
    for &b in path {
        if s.len() >= 96 {
            break;
        }
        if b.is_ascii_alphanumeric() || matches!(b, b'/' | b'.' | b'_' | b'-') {
            s.push(b as char);
        } else {
            s.push('_');
        }
    }
    let trimmed = s.trim_start_matches('/').trim_end_matches('/');
    let valid = !trimmed.is_empty()
        && trimmed
            .split('/')
            .all(|c| !c.is_empty() && c != "." && c != "..");
    let mut out = if valid {
        trimmed.to_owned()
    } else {
        "pax".to_owned()
    };
    if is_dir {
        out.push('/');
    }
    out
}

fn append_pax_header<W: Write>(
    builder: &mut tar::Builder<W>,
    records: &[PaxPair],
) -> io::Result<()> {
    let mut data = Vec::new();
    for (key, value) in records {
        let mut len_digits = 1usize;
        let mut max_len = 10usize;
        let rest_len = 3 + key.len() + value.len(); // space + '=' + '\n'
        while rest_len + len_digits >= max_len {
            len_digits += 1;
            max_len *= 10;
        }
        let total_len = rest_len + len_digits;
        write!(&mut data, "{total_len} ")?;
        data.extend_from_slice(key);
        data.push(b'=');
        data.extend_from_slice(value);
        data.push(b'\n');
    }
    if data.is_empty() {
        return Ok(());
    }
    let mut header = tar::Header::new_ustar();
    header.set_path("PaxHeaders.0/entry")?;
    header.set_mode(0o644);
    header.set_size(data.len() as u64);
    header.set_entry_type(tar::EntryType::XHeader);
    header.set_cksum();
    builder.append(&header, data.as_slice())
}

struct CountingWriter<W> {
    inner: W,
    written: Rc<Cell<u64>>,
}

impl<W: Write> Write for CountingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.written
            .set(self.written.get().saturating_add(n as u64));
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

struct ProgressTracker<F> {
    total: u64,
    done: u64,
    last_entries: u64,
    last_bytes: u64,
    written: Rc<Cell<u64>>,
    on_progress: F,
}

impl<F: FnMut(u64, u64, u64)> ProgressTracker<F> {
    fn advance_entry(&mut self) {
        self.done += 1;
        let bytes = self.written.get();
        if self.done - self.last_entries >= PROGRESS_ENTRIES
            || bytes - self.last_bytes >= PROGRESS_BYTES
        {
            self.emit(bytes);
        }
    }

    fn maybe_report_bytes(&mut self) {
        let bytes = self.written.get();
        if bytes - self.last_bytes >= PROGRESS_BYTES {
            self.emit(bytes);
        }
    }

    fn emit(&mut self, bytes: u64) {
        self.last_entries = self.done;
        self.last_bytes = bytes;
        let total = self.total.max(self.done);
        (self.on_progress)(self.done.min(total), total, bytes);
    }

    fn finish(&mut self, final_bytes: u64) {
        let total = self.total.max(self.done);
        (self.on_progress)(total, total, final_bytes);
    }
}

struct CancellableFileReader<'a, F> {
    file: File,
    remaining: u64,
    cancel: &'a AtomicBool,
    progress: &'a mut ProgressTracker<F>,
}

impl<F: FnMut(u64, u64, u64)> Read for CancellableFileReader<'_, F> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.load(Ordering::Relaxed) {
            return Err(io::Error::from_raw_os_error(libc::ECANCELED));
        }
        if self.remaining == 0 {
            return Ok(0);
        }
        let cap = (buf.len() as u64).min(self.remaining).min(64 * 1024) as usize;
        let n = self.file.read(&mut buf[..cap])?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "backing object shorter than stat size",
            ));
        }
        self.remaining -= n as u64;
        self.progress.maybe_report_bytes();
        Ok(n)
    }
}

fn export_io_err(e: io::Error, cancel: &AtomicBool) -> Errno {
    stream_io_err("rootfs export", e, cancel)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cred::XATTR_NAME_CAPS;
    use crate::vfs::acl::{self, ACL_ACCESS, ACL_DEFAULT};
    use crate::vfs::import::import_tar_gz;
    use crate::vfs::store::FileTime;

    fn temp_store_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "appine-export-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn make_elf(class: u8, data: u8, machine: u16) -> Vec<u8> {
        let mut elf = vec![0u8; 64];
        elf[..4].copy_from_slice(ELF_MAGIC);
        elf[4] = class;
        elf[5] = data;
        elf[6] = 1; // EV_CURRENT
        elf[16..18].copy_from_slice(&3u16.to_le_bytes()); // ET_DYN
        elf[18..20].copy_from_slice(&machine.to_le_bytes());
        elf
    }

    fn write_reg(
        store: &Store,
        parent: Ino,
        name: &[u8],
        perm: u32,
        uid: u32,
        gid: u32,
        data: &[u8],
    ) -> Ino {
        let (ino, mut f) = store.create_file(parent, name, perm, uid, gid).unwrap();
        f.write_all(data).unwrap();
        ino
    }

    fn count_tar_entries(archive: &[u8]) -> u64 {
        let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(archive));
        let mut count = 0u64;
        for entry in tar.entries().unwrap() {
            let entry = entry.unwrap();
            assert_ne!(entry.header().entry_type(), tar::EntryType::XHeader);
            count += 1;
        }
        count
    }

    #[test]
    fn round_trips_files_metadata_links_devices_xattrs_and_cow_shared() {
        let src_dir = temp_store_dir("roundtrip-src");
        let dst_dir = temp_store_dir("roundtrip-dst");
        let store = Store::create(&src_dir).unwrap();

        let bin = store.mkdir(ROOT, b"bin", 0o755, 0, 0).unwrap();
        let etc = store.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let empty = store.mkdir(ROOT, b"empty_dir", 0o2750, 1000, 2000).unwrap();
        let tmp = store.mkdir(ROOT, b"tmp", 0o1777, 0, 0).unwrap();
        let dev = store.mkdir(ROOT, b"dev", 0o755, 0, 0).unwrap();

        // Regular file with setuid, custom mtime, hardlink, and CoW shared clone
        let bb = write_reg(&store, bin, b"busybox", 0o4755, 0, 0, b"busybox-payload");
        let mtime_bb = 1_700_000_123i64 * 1_000_000_000;
        store
            .set_times(bb, None, Some(FileTime::At(mtime_bb)))
            .unwrap();
        store.link(bin, b"sh", bb).unwrap();

        let cow_clone = write_reg(&store, bin, b"busybox-clone", 0o755, 1000, 1000, b"");
        store.share(bb, cow_clone).unwrap();
        assert!(store.held(bb).unwrap());
        assert!(store.held(cow_clone).unwrap());

        // Large UID/GID (beyond ustar 7-digit octal max) + long path (> 100 bytes)
        let mut cur = ROOT;
        for part in [
            "deep",
            "aaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "bbbbbbbbbbbbbbbbbbbbbbbbbbbb",
            "cccccccccccccccccccccccccccc",
        ] {
            cur = store.mkdir(cur, part.as_bytes(), 0o755, 0, 0).unwrap();
        }
        let long_file = write_reg(
            &store,
            cur,
            b"dddddddddddddddddddddddddddd.txt",
            0o640,
            3_000_000,
            3_000_001,
            b"deep-data",
        );

        // Symlink (including > 100 byte target)
        let long_target = format!("/{}", "x".repeat(120));
        let sym = store
            .symlink(bin, b"longlink", long_target.as_bytes(), 0, 0)
            .unwrap();

        // FIFO, char device, block device, and socket (socket must be skipped)
        let fifo = store
            .mknod(dev, b"myfifo", mode::S_IFIFO | 0o660, 0, 100, 200)
            .unwrap();
        let chr_rdev = (1u64 << 8) | 3; // /dev/null 1:3
        let chr = store
            .mknod(dev, b"null", mode::S_IFCHR | 0o666, chr_rdev, 0, 0)
            .unwrap();
        let blk_rdev = 7u64 << 8; // /dev/loop0 7:0
        let blk = store
            .mknod(dev, b"loop0", mode::S_IFBLK | 0o660, blk_rdev, 0, 6)
            .unwrap();
        let _sock = store
            .mknod(dev, b"mysock", mode::S_IFSOCK | 0o755, 0, 0, 0)
            .unwrap();

        // PAX xattrs: user.*, trusted.*, security.capability, POSIX access & default ACLs
        let mut cap_v2 = [0u8; 20];
        cap_v2[..4].copy_from_slice(&0x0200_0001u32.to_le_bytes());
        cap_v2[4..8].copy_from_slice(&(1u32 << 13).to_le_bytes());
        let ext_acl = acl::acl_encode(&[
            (0x01, 7, u32::MAX),
            (0x02, 5, 1000),
            (0x04, 5, u32::MAX),
            (0x10, 5, u32::MAX),
            (0x20, 5, u32::MAX),
        ]);
        store
            .set_xattr(bb, XATTR_NAME_CAPS, &cap_v2, false, false)
            .unwrap();
        store
            .set_xattr(bb, b"user.note", b"hello", false, false)
            .unwrap();
        store
            .set_xattr(bb, ACL_ACCESS, &ext_acl, false, false)
            .unwrap();
        store
            .set_xattr(etc, b"trusted.tag", b"tval", false, false)
            .unwrap();
        store
            .set_xattr(etc, ACL_DEFAULT, &ext_acl, false, false)
            .unwrap();

        let _ = (empty, tmp, long_file, sym, fifo, chr, blk);
        store.commit().unwrap();

        let mut archive = Vec::new();
        let cancel = AtomicBool::new(false);
        let mut progress_calls = Vec::new();
        let report = export_tar_gz(&store, &mut archive, &cancel, |done, total, bytes| {
            progress_calls.push((done, total, bytes));
        })
        .unwrap();
        assert!(report.entries > 0);
        assert_eq!(report.entries, count_tar_entries(&archive));
        assert_eq!(report.bytes, archive.len() as u64);
        assert!(!progress_calls.is_empty());
        let last = progress_calls.last().copied().unwrap();
        assert_eq!(last.0, last.1);
        assert_eq!(last.2, archive.len() as u64);

        // Re-import into a fresh store and verify everything survived.
        let dst = Store::create(&dst_dir).unwrap();
        import_tar_gz(&dst, &archive[..]).unwrap();

        let d_bin = dst.lookup(ROOT, b"bin").unwrap().unwrap();
        let d_bb = dst.lookup(d_bin, b"busybox").unwrap().unwrap();
        let d_sh = dst.lookup(d_bin, b"sh").unwrap().unwrap();
        assert_eq!(d_bb, d_sh, "hardlinks must share the same inode");
        let st_bb = dst.stat(d_bb).unwrap();
        assert_eq!(st_bb.mode, mode::S_IFREG | 0o4755);
        assert_eq!(st_bb.nlink, 2);
        assert_eq!(st_bb.mtime_ns, mtime_bb);
        assert_eq!(dst.get_xattr(d_bb, XATTR_NAME_CAPS).unwrap(), cap_v2);
        assert_eq!(dst.get_xattr(d_bb, b"user.note").unwrap(), b"hello");
        assert_eq!(dst.get_xattr(d_bb, ACL_ACCESS).unwrap(), ext_acl);

        // CoW clone serialized as its own regular file with full payload
        let d_clone = dst.lookup(d_bin, b"busybox-clone").unwrap().unwrap();
        assert_ne!(d_clone, d_bb);
        let mut clone_bytes = Vec::new();
        dst.open_object(d_clone, false)
            .unwrap()
            .read_to_end(&mut clone_bytes)
            .unwrap();
        assert_eq!(clone_bytes, b"busybox-payload");

        // Empty directory with setgid + uid/gid
        let d_empty = dst.lookup(ROOT, b"empty_dir").unwrap().unwrap();
        let st_empty = dst.stat(d_empty).unwrap();
        assert_eq!(
            (st_empty.mode, st_empty.uid, st_empty.gid),
            (mode::S_IFDIR | 0o2750, 1000, 2000)
        );

        // /tmp sticky bit
        let d_tmp = dst.lookup(ROOT, b"tmp").unwrap().unwrap();
        assert_eq!(dst.stat(d_tmp).unwrap().mode, mode::S_IFDIR | 0o1777);

        // Long path + large uid/gid
        let d_long = browse::resolve(
            &dst,
            b"/deep/aaaaaaaaaaaaaaaaaaaaaaaaaaaa/bbbbbbbbbbbbbbbbbbbbbbbbbbbb/cccccccccccccccccccccccccccc/dddddddddddddddddddddddddddd.txt",
        )
        .unwrap();
        let st_long = dst.stat(d_long).unwrap();
        assert_eq!(
            (st_long.uid, st_long.gid, st_long.size),
            (3_000_000, 3_000_001, 9)
        );

        // Long symlink target
        let d_sym = dst.lookup(d_bin, b"longlink").unwrap().unwrap();
        assert_eq!(dst.readlink(d_sym).unwrap(), long_target.as_bytes());

        // FIFO, char, block preserved; socket skipped
        let d_dev = dst.lookup(ROOT, b"dev").unwrap().unwrap();
        let d_fifo = dst.lookup(d_dev, b"myfifo").unwrap().unwrap();
        assert_eq!(dst.stat(d_fifo).unwrap().mode, mode::S_IFIFO | 0o660);
        let d_chr = dst.lookup(d_dev, b"null").unwrap().unwrap();
        assert_eq!(
            (dst.stat(d_chr).unwrap().mode, dst.stat(d_chr).unwrap().rdev),
            (mode::S_IFCHR | 0o666, chr_rdev)
        );
        let d_blk = dst.lookup(d_dev, b"loop0").unwrap().unwrap();
        assert_eq!(
            (dst.stat(d_blk).unwrap().mode, dst.stat(d_blk).unwrap().rdev),
            (mode::S_IFBLK | 0o660, blk_rdev)
        );
        assert_eq!(dst.lookup(d_dev, b"mysock").unwrap(), None);

        // Directory xattrs + default ACL
        let d_etc = dst.lookup(ROOT, b"etc").unwrap().unwrap();
        assert_eq!(dst.get_xattr(d_etc, b"trusted.tag").unwrap(), b"tval");
        assert_eq!(dst.get_xattr(d_etc, ACL_DEFAULT).unwrap(), ext_acl);

        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
    }

    #[test]
    fn enforces_exclusion_rules_while_preserving_dirs_and_appine_cache() {
        let src_dir = temp_store_dir("excl-src");
        let dst_dir = temp_store_dir("excl-dst");
        let store = Store::create(&src_dir).unwrap();

        let run = store.mkdir(ROOT, b"run", 0o755, 0, 0).unwrap();
        write_reg(&store, run, b"pidfile", 0o644, 0, 0, b"123");

        let dev = store.mkdir(ROOT, b"dev", 0o755, 0, 0).unwrap();
        let shm = store.mkdir(dev, b"shm", 0o1777, 0, 0).unwrap();
        write_reg(&store, shm, b"seg", 0o600, 0, 0, b"shm");
        store
            .mknod(dev, b"skip.sock", mode::S_IFSOCK | 0o755, 0, 0, 0)
            .unwrap();

        let tmp = store.mkdir(ROOT, b"tmp", 0o1777, 0, 0).unwrap();
        write_reg(&store, tmp, b"scratch", 0o644, 0, 0, b"tmp");

        let etc = store.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let etc_appine = store.mkdir(etc, b"appine", 0o755, 0, 0).unwrap();
        write_reg(
            &store,
            etc_appine,
            b"browser",
            0o644,
            0,
            0,
            b"12345\ntoken\n",
        );
        write_reg(&store, etc_appine, b"keep", 0o644, 0, 0, b"ok");

        let var = store.mkdir(ROOT, b"var", 0o755, 0, 0).unwrap();
        let cache = store.mkdir(var, b"cache", 0o755, 0, 0).unwrap();
        let apk = store.mkdir(cache, b"apk", 0o755, 0, 0).unwrap();
        write_reg(&store, apk, b"APKINDEX.tar.gz", 0o644, 0, 0, b"idx");

        let apt = store.mkdir(cache, b"apt", 0o755, 0, 0).unwrap();
        let archives = store.mkdir(apt, b"archives", 0o755, 0, 0).unwrap();
        write_reg(&store, archives, b"pkg.deb", 0o644, 0, 0, b"deb");
        let partial = store.mkdir(archives, b"partial", 0o700, 0, 0).unwrap();
        write_reg(&store, partial, b"part.deb", 0o644, 0, 0, b"part");

        let appine_cache = store.mkdir(cache, b"appine", 0o755, 0, 0).unwrap();
        write_reg(&store, appine_cache, b"doas.apk", 0o644, 0, 0, b"apkdata");
        store.commit().unwrap();

        let mut archive = Vec::new();
        let cancel = AtomicBool::new(false);
        let mut progress_calls = Vec::new();
        let report = export_tar_gz(&store, &mut archive, &cancel, |done, total, bytes| {
            progress_calls.push((done, total, bytes));
        })
        .unwrap();
        assert_eq!(report.entries, 16);
        assert_eq!(report.entries, count_tar_entries(&archive));
        assert_eq!(report.bytes, archive.len() as u64);
        let last = progress_calls.last().copied().unwrap();
        assert_eq!(last.0, last.1);
        assert_eq!(last.2, archive.len() as u64);

        let dst = Store::create(&dst_dir).unwrap();
        import_tar_gz(&dst, &archive[..]).unwrap();

        // Excluded directories exist with preserved modes and empty contents
        for (path, expected_mode) in [
            (&b"/run"[..], mode::S_IFDIR | 0o755),
            (&b"/dev/shm"[..], mode::S_IFDIR | 0o1777),
            (&b"/tmp"[..], mode::S_IFDIR | 0o1777),
            (&b"/var/cache/apk"[..], mode::S_IFDIR | 0o755),
        ] {
            let ino = browse::resolve(&dst, path).unwrap();
            assert_eq!(dst.stat(ino).unwrap().mode, expected_mode);
            assert!(
                dst.readdir(ino).unwrap().is_empty(),
                "{path:?} should be empty"
            );
        }

        // /var/cache/apt/archives keeps only empty partial/
        let d_archives = browse::resolve(&dst, b"/var/cache/apt/archives").unwrap();
        let children = dst.readdir(d_archives).unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(children[0].name, b"partial");
        assert_eq!(
            dst.stat(children[0].ino).unwrap().mode,
            mode::S_IFDIR | 0o700
        );
        assert!(dst.readdir(children[0].ino).unwrap().is_empty());

        // /etc/appine/browser and S_IFSOCK omitted, sibling kept
        assert_eq!(
            browse::resolve(&dst, b"/etc/appine/browser"),
            Err(Errno::ENOENT)
        );
        assert_eq!(browse::resolve(&dst, b"/dev/skip.sock"), Err(Errno::ENOENT));
        assert!(browse::resolve(&dst, b"/etc/appine/keep").is_ok());

        // /var/cache/appine/doas.apk preserved
        assert!(browse::resolve(&dst, b"/var/cache/appine/doas.apk").is_ok());

        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
    }

    #[test]
    fn cancels_export_mid_stream() {
        let dir = temp_store_dir("cancel");
        let store = Store::create(&dir).unwrap();
        let mut state = 0xdead_beef_cafe_babeu64;
        let payload: Vec<u8> = (0..256 * 1024)
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 32) as u8
            })
            .collect();
        write_reg(&store, ROOT, b"big", 0o644, 0, 0, &payload);
        store.commit().unwrap();

        let cancel = AtomicBool::new(false);
        struct CancelWriter<'a> {
            cancel: &'a AtomicBool,
            written: usize,
        }
        impl Write for CancelWriter<'_> {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                self.written += buf.len();
                if self.written >= 1024 {
                    self.cancel.store(true, Ordering::Relaxed);
                }
                Ok(buf.len())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let writer = CancelWriter {
            cancel: &cancel,
            written: 0,
        };
        assert_eq!(
            export_tar_gz(&store, writer, &cancel, |_, _, _| {}),
            Err(Errno::ECANCELED)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn validates_distros_architectures_and_error_cases() {
        let aarch64_elf = make_elf(ELFCLASS64, ELFDATA2LSB, EM_AARCH64);
        let x86_64_elf = make_elf(ELFCLASS64, ELFDATA2LSB, 62);
        let arm32_elf = make_elf(1, ELFDATA2LSB, 40);

        // 1. Valid Alpine with /bin/sh -> /bin/busybox
        let d1 = temp_store_dir("val-alpine");
        let s1 = Store::create(&d1).unwrap();
        let etc = s1.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let bin = s1.mkdir(ROOT, b"bin", 0o755, 0, 0).unwrap();
        write_reg(&s1, etc, b"alpine-release", 0o644, 0, 0, b"3.24.3\n");
        write_reg(
            &s1,
            etc,
            b"passwd",
            0o644,
            0,
            0,
            b"root:x:0:0:root:/root:/bin/sh\n",
        );
        write_reg(&s1, bin, b"busybox", 0o755, 0, 0, &aarch64_elf);
        s1.symlink(bin, b"sh", b"/bin/busybox", 0, 0).unwrap();
        assert_eq!(validate_imported_store(&s1), Ok(BackupDistro::Alpine));
        let _ = std::fs::remove_dir_all(&d1);

        // 2. Valid usr-merged Debian with shebang /bin/sh -> /usr/bin/dash
        let d2 = temp_store_dir("val-debian");
        let s2 = Store::create(&d2).unwrap();
        let etc = s2.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let usr = s2.mkdir(ROOT, b"usr", 0o755, 0, 0).unwrap();
        let usr_bin = s2.mkdir(usr, b"bin", 0o755, 0, 0).unwrap();
        s2.symlink(ROOT, b"bin", b"usr/bin", 0, 0).unwrap();
        write_reg(&s2, etc, b"debian_version", 0o644, 0, 0, b"13.0\n");
        write_reg(
            &s2,
            etc,
            b"passwd",
            0o644,
            0,
            0,
            b"root:x:0:0:root:/root:/bin/bash\n",
        );
        write_reg(&s2, usr_bin, b"dash", 0o755, 0, 0, &aarch64_elf);
        write_reg(&s2, usr_bin, b"sh", 0o755, 0, 0, b"#!/usr/bin/dash -e\n");
        assert_eq!(validate_imported_store(&s2), Ok(BackupDistro::Debian));
        let _ = std::fs::remove_dir_all(&d2);

        // 3. Wrong architecture (x86_64 and 32-bit ARM)
        let d3 = temp_store_dir("val-arch");
        let s3 = Store::create(&d3).unwrap();
        let etc = s3.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let bin = s3.mkdir(ROOT, b"bin", 0o755, 0, 0).unwrap();
        write_reg(&s3, etc, b"alpine-release", 0o644, 0, 0, b"3.24\n");
        write_reg(
            &s3,
            etc,
            b"passwd",
            0o644,
            0,
            0,
            b"root:x:0:0:root:/root:/bin/sh\n",
        );
        write_reg(&s3, bin, b"sh", 0o755, 0, 0, &x86_64_elf);
        assert_eq!(
            validate_imported_store(&s3),
            Err(BackupValidationError::WrongArchitecture)
        );
        s3.unlink(bin, b"sh").unwrap();
        write_reg(&s3, bin, b"sh", 0o755, 0, 0, &arm32_elf);
        assert_eq!(
            validate_imported_store(&s3),
            Err(BackupValidationError::WrongArchitecture)
        );
        let _ = std::fs::remove_dir_all(&d3);

        // 4. Symlink loop on /bin/sh -> InvalidArchive
        let d4 = temp_store_dir("val-loop");
        let s4 = Store::create(&d4).unwrap();
        let etc = s4.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let bin = s4.mkdir(ROOT, b"bin", 0o755, 0, 0).unwrap();
        write_reg(&s4, etc, b"alpine-release", 0o644, 0, 0, b"3.24\n");
        write_reg(
            &s4,
            etc,
            b"passwd",
            0o644,
            0,
            0,
            b"root:x:0:0:root:/root:/bin/sh\n",
        );
        s4.symlink(bin, b"sh", b"/bin/sh", 0, 0).unwrap();
        assert_eq!(
            validate_imported_store(&s4),
            Err(BackupValidationError::InvalidArchive)
        );
        let _ = std::fs::remove_dir_all(&d4);

        // 5. Unknown distro -> UnsupportedDistro
        let d5 = temp_store_dir("val-unknown");
        let s5 = Store::create(&d5).unwrap();
        let etc = s5.mkdir(ROOT, b"etc", 0o755, 0, 0).unwrap();
        let bin = s5.mkdir(ROOT, b"bin", 0o755, 0, 0).unwrap();
        write_reg(
            &s5,
            etc,
            b"passwd",
            0o644,
            0,
            0,
            b"root:x:0:0:root:/root:/bin/sh\n",
        );
        write_reg(&s5, bin, b"sh", 0o755, 0, 0, &aarch64_elf);
        assert_eq!(
            validate_imported_store(&s5),
            Err(BackupValidationError::UnsupportedDistro)
        );
        let _ = std::fs::remove_dir_all(&d5);
    }

    #[test]
    fn export_xattr_inos_prefetch_preserves_full_xattr_parity() {
        let src_dir = temp_store_dir("xattr-prefetch-src");
        let dst_dir = temp_store_dir("xattr-prefetch-dst");
        let src = Store::create(&src_dir).unwrap();

        // Root directory xattr, dir with ACL, file with multiple xattrs, plain files without
        // xattrs, and hardlink sharing an xattr-bearing inode.
        src.set_xattr(ROOT, b"user.root", b"yes", false, false)
            .unwrap();
        let d_acl = src.mkdir(ROOT, b"d_acl", 0o755, 0, 0).unwrap();
        let d_plain = src.mkdir(ROOT, b"d_plain", 0o755, 0, 0).unwrap();
        let acl_val = crate::vfs::acl::acl_encode(&[
            (0x01, 7, u32::MAX),
            (0x02, 5, 1000),
            (0x04, 5, u32::MAX),
            (0x10, 5, u32::MAX),
            (0x20, 5, u32::MAX),
        ]);
        src.set_xattr(d_acl, b"system.posix_acl_access", &acl_val, false, false)
            .unwrap();
        let f_multi = write_reg(&src, d_acl, b"multi", 0o644, 0, 0, b"payload");
        src.set_xattr(f_multi, b"user.alpha", b"A", false, false)
            .unwrap();
        src.set_xattr(f_multi, b"user.beta", b"B", false, false)
            .unwrap();
        src.link(d_acl, b"multi_link", f_multi).unwrap();
        let _f_plain = write_reg(&src, d_plain, b"plain", 0o644, 0, 0, b"no-xattrs");
        let _s_plain = src.symlink(d_plain, b"sym", b"plain", 0, 0).unwrap();
        src.commit().unwrap();

        let mut archive = Vec::new();
        let cancel = AtomicBool::new(false);
        export_tar_gz(&src, &mut archive, &cancel, |_, _, _| {}).unwrap();

        let dst = Store::create(&dst_dir).unwrap();
        crate::vfs::import::import_tar_gz(&dst, std::io::Cursor::new(&archive)).unwrap();

        assert_eq!(dst.get_xattr(ROOT, b"user.root").unwrap(), b"yes");
        let dst_d_acl = dst.lookup(ROOT, b"d_acl").unwrap().unwrap();
        let dst_d_plain = dst.lookup(ROOT, b"d_plain").unwrap().unwrap();
        assert_eq!(
            dst.list_xattr(dst_d_acl).unwrap(),
            vec![b"system.posix_acl_access".to_vec()]
        );
        assert!(dst.list_xattr(dst_d_plain).unwrap().is_empty());

        let dst_multi = dst.lookup(dst_d_acl, b"multi").unwrap().unwrap();
        let dst_multi_link = dst.lookup(dst_d_acl, b"multi_link").unwrap().unwrap();
        assert_eq!(dst_multi, dst_multi_link);
        assert_eq!(dst.get_xattr(dst_multi, b"user.alpha").unwrap(), b"A");
        assert_eq!(dst.get_xattr(dst_multi, b"user.beta").unwrap(), b"B");

        let dst_plain = dst.lookup(dst_d_plain, b"plain").unwrap().unwrap();
        assert!(dst.list_xattr(dst_plain).unwrap().is_empty());
        assert_eq!(
            dst.xattr_inos().unwrap(),
            HashSet::from([ROOT, dst_d_acl, dst_multi])
        );

        drop((src, dst));
        let _ = std::fs::remove_dir_all(&src_dir);
        let _ = std::fs::remove_dir_all(&dst_dir);
    }
}
