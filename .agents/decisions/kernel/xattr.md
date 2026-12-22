# Extended attributes (kernel/xattr) Decisions

> Snapshot of current consensus. Evolution: `git log --grep="MODULE: kernel/xattr"`
>
> Last distilled: 2026-12-21 (HEAD = 9dbca8b9)
>
> Extended-attribute decisions made before kernel/xattr was split from kernel/vfs keep their `kernel/vfs` tags and live in `.agents/decisions/kernel/vfs.md`: D38 and D50.

## Active

### D1: kernel/xattr is split out of kernel/vfs
- **What**: kernel/xattr owns `syscall/xattr.rs`: name prefixes and permissions, POSIX ACLs and `security.capability`'s checks and conversions (independently source-verified in `.agents/maps/kernel/xattr.md` in `5980ca1d`), while where values live is kernel/store's, as the file's doc comment now says.
- **Why**: `syscall/xattr.rs` is self-contained and called only from the dispatcher, and the vfs map was still 49.2 KB after pipes left.
- **Tradeoffs**: Overlay and FUSE xattrs are described in their own maps, and the `2026-12-12` full refresh grew `kernel/xattr.md` to 12,440 B to document ACL/capability validation order accurately.
- **Watch out**: Earlier open map items on unenforced ACLs and synthetic `ENODATA` were resolved by D2–D3, and the zero-length `security.capability` bug confirmed in `5980ca1d` was fixed in D5.
- **Source**: 5f327de, 5980ca1d

### D2: ACL, mode and timestamp changes form one visible metadata update

- **What**: Commit ACL and mode together, enforce named entries, preserve legacy class permissions from the inode, and notify successful FUSE xattr mutations.
- **Why**: A stored ACL must agree with permission checks and reflected timestamps.
- **Tradeoffs**: Updating held or copied-up files can require store metadata work.
- **Watch out**: Retain named entries while migrating legacy permissions.
- **Source**: ab694aab, 231480cb, aeaffd4b, 68b70897

### D3: Synthetic xattr queries follow filesystem class and permission order

- **What**: Reject system names as unsupported, check access, then distinguish missing kernfs attributes from unsupported procfs, devpts, nsfs and mqueue operations via fs_of.
- **Why**: Different synthetic filesystems expose different xattr interfaces.
- **Tradeoffs**: The result depends on both namespace and filesystem kind.
- **Watch out**: Keep classification tied to the common filesystem identity.
- **Source**: e6495409, bdcaddad

### D4: Empty POSIX ACL writes request removal

- **What**: An empty value or a version-2 header with no entries removes the ACL on store, overlay and FUSE files, while nonempty FUSE ACLs use `FUSE_SETXATTR` with zero flags.
- **Why**: Linux 6.12 treats both encodings as removal, so a missing ACL on a lower-only overlay inode can return `ENODATA` before copy-up.
- **Tradeoffs**: The handler checks the backing filesystem because direct store preserves mode, tmpfs and overlay can clear setgid, and tmpfs can advance ctime even for a missing ACL.
- **Watch out**: If removing an access ACL must clear setgid on a lower-only inode, copy it up even when the ACL is absent.
- **Source**: 0483e1a0

### D5: `security.capability` `setxattr` enforces `CAP_SETFCAP` in `permission()` and validates before overlay copy-up

- **What**: Enforce `cred.capable_wrt(st, cap::SETFCAP)` for `XATTR_NAME_CAPS` inside `permission()`, check `EROFS`, `readable_ino`, `inode_flags::PROTECTED` (`EPERM`), `FileCaps::valid_xattr` for non-empty values (`EINVAL`), `permission()`, and `FileCaps::xattr_to_store` before overlay `copy_up` in `setxattr`, and reuse `readable_ino` in `writable_ino`.
- **Why**: Exempting `XATTR_NAME_CAPS` in `permission()` while gating `CAP_SETFCAP` on `size > 0` previously let unprivileged callers write empty `security.capability` values (triggering overlay copy-up and leaving an `EINVAL` attribute).
- **Tradeoffs**: Checks `inode_flags::PROTECTED` explicitly before `valid_xattr` and `permission()` in `setxattr` to preserve Linux 6.12's `PROTECTED` (`EPERM`) -> `valid_xattr` (`EINVAL`) -> `CAP_SETFCAP` (`EPERM`) error order.
- **Watch out**: FUSE `security.capability` still forwards raw bytes without `cap_convert_nscap` (retained as known debt in `xattr.md`).
- **Source**: efe5bddb

## Superseded

- ~~Storing named ACL entries without enforcing them (kernel/vfs D50)~~ → replaced by **D2** in 68b70897 (2026-11-24)
