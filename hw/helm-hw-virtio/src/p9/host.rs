//! Host file-system access confined to the share root.
//!
//! # Threat model
//!
//! The guest is untrusted. It controls every byte of every 9P request:
//! names, offsets, counts, flags. It must not be able to read, write,
//! create, remove, rename, link or change the attributes of anything outside
//! the share root on the host, and it must not be able to make the host follow
//! a symbolic link — in or out of the share.
//!
//! # How the confinement works
//!
//! - The share root is opened once (`O_PATH | O_DIRECTORY`) and every later
//!   access is relative to that descriptor; no absolute host path is ever
//!   built from guest input.
//! - A fid is a list of path components below the root. The server
//!   ([`super::server`]) admits a component only if it is non-empty, not `.`
//!   or `..`, and contains no `/` or NUL; `..` in a walk is applied
//!   *logically* (pop one component, clamped at the root), never passed to the
//!   host.
//! - Directories are reached one component at a time with
//!   `openat(dir, name, O_PATH | O_DIRECTORY | O_NOFOLLOW)`, and the final
//!   component is opened, stat'ed or modified with `O_NOFOLLOW` /
//!   `AT_SYMLINK_NOFOLLOW`. A symlink anywhere in a path therefore fails
//!   (`ENOTDIR` / `ELOOP`) instead of being followed, and each step is
//!   descriptor-relative, so a host process swapping a directory for a symlink
//!   between two requests cannot redirect the next one.
//! - `chmod` on the final component goes through `/proc/self/fd/N` of an
//!   `O_PATH | O_NOFOLLOW` descriptor after checking it is not a symlink,
//!   because `fchmodat` has no working no-follow flag on Linux.
//!
//! Out of scope: mount points or hard links that the host user placed inside
//! the share (both are the host's own choice), and resource exhaustion beyond
//! the per-device fid and open-file limits the server enforces.
//!
//! The host is assumed to be Linux: errno values are passed to the (Linux)
//! guest unchanged.

#![allow(unsafe_code)]

use std::ffi::CString;
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::Path;

/// `stat` of one host object, as the server needs it.
pub type Stat = libc::stat;

fn cstr(name: &str) -> io::Result<CString> {
    CString::new(name).map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))
}

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(ret)
    }
}

fn openat_raw(dir: RawFd, name: &str, flags: libc::c_int, mode: u32) -> io::Result<OwnedFd> {
    let c = cstr(name)?;
    // SAFETY: `c` is a valid NUL-terminated string for the call's duration;
    // `dir` is a descriptor this module owns. The returned fd, if any, is
    // fresh and owned by the new `OwnedFd`.
    let fd = check(unsafe {
        libc::openat(
            dir,
            c.as_ptr(),
            flags | libc::O_CLOEXEC,
            mode as libc::c_uint,
        )
    })?;
    // SAFETY: `fd` was just returned by a successful `openat`.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

fn fstat_raw(fd: RawFd) -> io::Result<Stat> {
    // SAFETY: `st` is plain data filled in by the kernel; `fd` is owned.
    let mut st: Stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstat(fd, &raw mut st) })?;
    Ok(st)
}

fn lstat_at(dir: RawFd, name: &str) -> io::Result<Stat> {
    let c = cstr(name)?;
    // SAFETY: as in `fstat_raw`; `c` outlives the call.
    let mut st: Stat = unsafe { std::mem::zeroed() };
    check(unsafe { libc::fstatat(dir, c.as_ptr(), &raw mut st, libc::AT_SYMLINK_NOFOLLOW) })?;
    Ok(st)
}

/// Whether `st` describes a directory.
pub fn is_dir(st: &Stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFDIR
}

/// Whether `st` describes a symbolic link.
pub fn is_symlink(st: &Stat) -> bool {
    st.st_mode & libc::S_IFMT == libc::S_IFLNK
}

/// One host directory entry from `getdents64`.
pub struct DirEntry {
    /// Host inode number.
    pub ino: u64,
    /// Cookie to resume reading after this entry.
    pub next_offset: u64,
    /// `DT_*` type byte.
    pub d_type: u8,
    /// Entry name bytes.
    pub name: Vec<u8>,
}

/// Times to set in [`HostFs::set_times`]: `None` leaves a time unchanged,
/// `Some(None)` sets it to "now", `Some(Some((sec, nsec)))` to that value.
pub type TimeSpec = Option<Option<(i64, i64)>>;

/// The share root and every operation the 9P server performs on the host.
pub struct HostFs {
    root: OwnedFd,
}

impl HostFs {
    /// Open `path` as the share root. It must be an existing directory.
    pub fn open(path: &Path) -> io::Result<Self> {
        let c = CString::new(path.as_os_str().as_encoded_bytes())
            .map_err(|_| io::Error::from_raw_os_error(libc::EINVAL))?;
        // SAFETY: `c` is NUL-terminated and outlives the call.
        let fd = check(unsafe {
            libc::open(
                c.as_ptr(),
                libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
            )
        })?;
        // SAFETY: `fd` was just returned by a successful `open`.
        let root = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { root })
    }

    /// Open the directory named by `comps` (`O_PATH`), one component at a
    /// time, refusing to follow a symlink at any step.
    pub fn open_dir(&self, comps: &[String]) -> io::Result<OwnedFd> {
        let mut cur = openat_raw(
            self.root.as_raw_fd(),
            ".",
            libc::O_PATH | libc::O_DIRECTORY,
            0,
        )?;
        for c in comps {
            cur = openat_raw(
                cur.as_raw_fd(),
                c,
                libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW,
                0,
            )?;
        }
        Ok(cur)
    }

    /// `lstat` of the object named by `comps` (the root when empty).
    pub fn stat(&self, comps: &[String]) -> io::Result<Stat> {
        match comps.split_last() {
            None => fstat_raw(self.root.as_raw_fd()),
            Some((last, dir)) => lstat_at(self.open_dir(dir)?.as_raw_fd(), last),
        }
    }

    /// `lstat` of `name` inside the directory `dir`.
    pub fn stat_in(&self, dir: &[String], name: &str) -> io::Result<Stat> {
        lstat_at(self.open_dir(dir)?.as_raw_fd(), name)
    }

    /// Open the object named by `comps` with host `flags` (an access mode
    /// plus `O_TRUNC`/`O_APPEND`/`O_DIRECTORY`). Never follows a symlink.
    pub fn open_file(&self, comps: &[String], flags: libc::c_int) -> io::Result<File> {
        let fd = match comps.split_last() {
            None => openat_raw(self.root.as_raw_fd(), ".", flags | libc::O_DIRECTORY, 0)?,
            Some((last, dir)) => openat_raw(
                self.open_dir(dir)?.as_raw_fd(),
                last,
                flags | libc::O_NOFOLLOW,
                0,
            )?,
        };
        Ok(File::from(fd))
    }

    /// Create `name` in `dir` exclusively or not (`flags` carries `O_EXCL`),
    /// with permission bits `mode & 0o777`, and open it.
    pub fn create_file(
        &self,
        dir: &[String],
        name: &str,
        flags: libc::c_int,
        mode: u32,
    ) -> io::Result<File> {
        let d = self.open_dir(dir)?;
        let fd = openat_raw(
            d.as_raw_fd(),
            name,
            flags | libc::O_CREAT | libc::O_NOFOLLOW,
            mode & 0o777,
        )?;
        Ok(File::from(fd))
    }

    /// `mkdirat(dir, name, mode & 0o777)`.
    pub fn mkdir(&self, dir: &[String], name: &str, mode: u32) -> io::Result<()> {
        let d = self.open_dir(dir)?;
        let c = cstr(name)?;
        // SAFETY: `c` outlives the call; `d` is an owned directory fd.
        check(unsafe { libc::mkdirat(d.as_raw_fd(), c.as_ptr(), (mode & 0o777) as libc::mode_t) })?;
        Ok(())
    }

    /// `symlinkat(target, dir, name)`. The target text is stored verbatim;
    /// the host never follows it (see the module docs).
    pub fn symlink(&self, dir: &[String], name: &str, target: &str) -> io::Result<()> {
        let d = self.open_dir(dir)?;
        let c = cstr(name)?;
        let t = cstr(target)?;
        // SAFETY: both strings outlive the call; `d` is owned.
        check(unsafe { libc::symlinkat(t.as_ptr(), d.as_raw_fd(), c.as_ptr()) })?;
        Ok(())
    }

    /// Hard-link the object `src` as `name` in `dir`. `linkat` without
    /// `AT_SYMLINK_FOLLOW` links a symlink itself, never its target.
    pub fn link(&self, src: &[String], dir: &[String], name: &str) -> io::Result<()> {
        let (last, src_dir) = src
            .split_last()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EPERM))?;
        let sd = self.open_dir(src_dir)?;
        let dd = self.open_dir(dir)?;
        let s = cstr(last)?;
        let n = cstr(name)?;
        // SAFETY: strings outlive the call; both fds are owned.
        check(unsafe { libc::linkat(sd.as_raw_fd(), s.as_ptr(), dd.as_raw_fd(), n.as_ptr(), 0) })?;
        Ok(())
    }

    /// `unlinkat(dir, name, flags)`; `flags` is 0 or `AT_REMOVEDIR`.
    pub fn unlink(&self, dir: &[String], name: &str, flags: libc::c_int) -> io::Result<()> {
        let d = self.open_dir(dir)?;
        let c = cstr(name)?;
        // SAFETY: `c` outlives the call; `d` is owned.
        check(unsafe { libc::unlinkat(d.as_raw_fd(), c.as_ptr(), flags) })?;
        Ok(())
    }

    /// `renameat(odir, oname, ndir, nname)`; both directories are inside the
    /// share, so the rename cannot move anything out of it.
    pub fn rename(
        &self,
        odir: &[String],
        oname: &str,
        ndir: &[String],
        nname: &str,
    ) -> io::Result<()> {
        let o = self.open_dir(odir)?;
        let n = self.open_dir(ndir)?;
        let oc = cstr(oname)?;
        let nc = cstr(nname)?;
        // SAFETY: strings outlive the call; fds are owned.
        check(unsafe { libc::renameat(o.as_raw_fd(), oc.as_ptr(), n.as_raw_fd(), nc.as_ptr()) })?;
        Ok(())
    }

    /// The target text of the symlink `comps`.
    pub fn readlink(&self, comps: &[String]) -> io::Result<Vec<u8>> {
        let (last, dir) = comps
            .split_last()
            .ok_or_else(|| io::Error::from_raw_os_error(libc::EINVAL))?;
        let d = self.open_dir(dir)?;
        let c = cstr(last)?;
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        // SAFETY: `buf` is writable for its full length; `c` outlives the call.
        let n = unsafe {
            libc::readlinkat(
                d.as_raw_fd(),
                c.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        if n < 0 {
            return Err(io::Error::last_os_error());
        }
        buf.truncate(n as usize);
        Ok(buf)
    }

    /// `fstatfs` of the share (the directory part of `comps`).
    pub fn statfs(&self, comps: &[String]) -> io::Result<libc::statfs> {
        let dir = match self.stat(comps) {
            Ok(st) if is_dir(&st) => comps,
            _ => comps.split_last().map(|(_, d)| d).unwrap_or(comps),
        };
        let d = self.open_dir(dir)?;
        // SAFETY: `sfs` is plain data filled in by the kernel; `d` is owned.
        let mut sfs: libc::statfs = unsafe { std::mem::zeroed() };
        check(unsafe { libc::fstatfs(d.as_raw_fd(), &raw mut sfs) })?;
        Ok(sfs)
    }

    /// Set the permission bits (`mode & 0o7777`, set-id bits stripped) of
    /// `comps` without following a symlink.
    pub fn chmod(&self, comps: &[String], mode: u32) -> io::Result<()> {
        let fd = match comps.split_last() {
            None => openat_raw(self.root.as_raw_fd(), ".", libc::O_PATH, 0)?,
            Some((last, dir)) => openat_raw(
                self.open_dir(dir)?.as_raw_fd(),
                last,
                libc::O_PATH | libc::O_NOFOLLOW,
                0,
            )?,
        };
        let st = fstat_raw(fd.as_raw_fd())?;
        if is_symlink(&st) {
            // Linux cannot chmod a symlink; refusing also keeps the host from
            // following it.
            return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        }
        let proc_path = cstr(&format!("/proc/self/fd/{}", fd.as_raw_fd()))?;
        // SAFETY: `proc_path` outlives the call. `/proc/self/fd/N` names the
        // object `fd` refers to, which was checked above not to be a symlink.
        check(unsafe {
            libc::fchmodat(
                libc::AT_FDCWD,
                proc_path.as_ptr(),
                (mode & 0o777) as libc::mode_t,
                0,
            )
        })?;
        Ok(())
    }

    /// Truncate or extend the regular file `comps` to `size` bytes.
    pub fn truncate(&self, comps: &[String], size: u64) -> io::Result<()> {
        let f = self.open_file(comps, libc::O_WRONLY)?;
        f.set_len(size)
    }

    /// Set access and modification times of `comps` without following a
    /// symlink.
    pub fn set_times(&self, comps: &[String], atime: TimeSpec, mtime: TimeSpec) -> io::Result<()> {
        fn ts(t: TimeSpec) -> libc::timespec {
            match t {
                None => libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_OMIT,
                },
                Some(None) => libc::timespec {
                    tv_sec: 0,
                    tv_nsec: libc::UTIME_NOW,
                },
                Some(Some((s, ns))) => libc::timespec {
                    tv_sec: s as libc::time_t,
                    tv_nsec: ns as libc::c_long,
                },
            }
        }
        let times = [ts(atime), ts(mtime)];
        let (dir, name) = match comps.split_last() {
            None => (
                openat_raw(self.root.as_raw_fd(), ".", libc::O_PATH, 0)?,
                ".",
            ),
            Some((last, dir)) => (self.open_dir(dir)?, last.as_str()),
        };
        let c = cstr(name)?;
        // SAFETY: `times` and `c` outlive the call; `dir` is owned.
        check(unsafe {
            libc::utimensat(
                dir.as_raw_fd(),
                c.as_ptr(),
                times.as_ptr(),
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(())
    }
}

/// Read directory entries from the open directory `dir`, starting at the
/// `getdents64` cookie `offset`, until `limit` bytes of raw dirents.
pub fn read_dir(dir: &File, offset: u64, limit: usize) -> io::Result<Vec<DirEntry>> {
    let fd = dir.as_raw_fd();
    // SAFETY: `fd` is an open directory owned by `dir`.
    if unsafe { libc::lseek(fd, offset as libc::off_t, libc::SEEK_SET) } < 0 {
        return Err(io::Error::last_os_error());
    }
    let mut buf = vec![0u8; limit.clamp(512, 64 * 1024)];
    // SAFETY: `buf` is writable for its full length.
    let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
    if n < 0 {
        return Err(io::Error::last_os_error());
    }
    let n = n as usize;
    let mut out = Vec::new();
    let mut pos = 0usize;
    // struct linux_dirent64 { u64 d_ino; i64 d_off; u16 d_reclen; u8 d_type; char d_name[]; }
    while pos + 19 <= n {
        let rec = &buf[pos..n];
        let ino = u64::from_ne_bytes(rec[0..8].try_into().unwrap_or_default());
        let off = i64::from_ne_bytes(rec[8..16].try_into().unwrap_or_default());
        let reclen = u16::from_ne_bytes([rec[16], rec[17]]) as usize;
        if reclen < 19 || reclen > rec.len() {
            break;
        }
        let d_type = rec[18];
        let name_bytes = &rec[19..reclen];
        let end = name_bytes
            .iter()
            .position(|&b| b == 0)
            .unwrap_or(name_bytes.len());
        out.push(DirEntry {
            ino,
            next_offset: off as u64,
            d_type,
            name: name_bytes[..end].to_vec(),
        });
        pos += reclen;
    }
    Ok(out)
}
