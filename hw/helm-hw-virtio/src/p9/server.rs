//! 9P2000.L request handling: fid table and message dispatch.
//!
//! The server is synchronous: [`P9Server::handle`] takes one complete request
//! and returns one complete reply, so nothing is ever in flight (which makes
//! `Tflush` trivially correct) and no thread is needed.
//!
//! Every guest-supplied name passes [`check_name`] before it reaches
//! [`HostFs`]; `..` is applied to the fid's component list, never sent to the
//! host. See [`super::host`] for the confinement argument.

use std::collections::BTreeMap;
use std::fs::File;
use std::io;
use std::os::unix::fs::FileExt;

use super::host::{self, HostFs, Stat};
use super::wire::{
    self, msg, Qid, Reader, WireError, Writer, HEADER_LEN, QT_DIR, QT_FILE, QT_SYMLINK,
};

/// Largest message size the server negotiates.
pub const MAX_MSIZE: u32 = 512 * 1024;
/// Largest number of live fids per device.
pub const MAX_FIDS: usize = 16 * 1024;
/// Largest number of fids holding an open host file at once.
pub const MAX_OPEN: usize = 1024;
/// Largest number of names in one `Twalk` (`MAXWELEM`).
const MAX_WALK: usize = 16;
/// Header of `Rread`: `size type tag count`.
const RREAD_HDR: usize = HEADER_LEN + 4;

// 9P2000.L constants (Linux `include/net/9p/9p.h`).
const P9_GETATTR_BASIC: u64 = 0x0000_07ff;
const P9_DOTL_ACCMODE: u32 = 0o3;
const P9_DOTL_WRONLY: u32 = 0o1;
const P9_DOTL_RDWR: u32 = 0o2;
const P9_DOTL_EXCL: u32 = 0o200;
const P9_DOTL_TRUNC: u32 = 0o1000;
const P9_DOTL_APPEND: u32 = 0o2000;
const P9_DOTL_AT_REMOVEDIR: u32 = 0x200;
const P9_ATTR_MODE: u32 = 1 << 0;
const P9_ATTR_UID: u32 = 1 << 1;
const P9_ATTR_GID: u32 = 1 << 2;
const P9_ATTR_SIZE: u32 = 1 << 3;
const P9_ATTR_ATIME: u32 = 1 << 4;
const P9_ATTR_MTIME: u32 = 1 << 5;
const P9_ATTR_ATIME_SET: u32 = 1 << 7;
const P9_ATTR_MTIME_SET: u32 = 1 << 8;
const P9_LOCK_SUCCESS: u8 = 0;
const P9_LOCK_TYPE_UNLCK: u8 = 2;

type R = Result<Vec<u8>, u32>;

fn errno(e: io::Error) -> u32 {
    e.raw_os_error().unwrap_or(libc::EIO) as u32
}

impl From<WireError> for u32 {
    fn from(_: WireError) -> u32 {
        libc::EPROTO as u32
    }
}

/// Admit a guest-supplied directory-entry name: non-empty, not `.` or `..`,
/// no `/`, at most 255 bytes (NUL is already refused by the decoder).
pub fn check_name(name: &str) -> Result<(), u32> {
    if name.is_empty() || name == "." || name == ".." || name.contains('/') {
        return Err(libc::EINVAL as u32);
    }
    if name.len() > 255 {
        return Err(libc::ENAMETOOLONG as u32);
    }
    Ok(())
}

fn qid_of(st: &Stat) -> Qid {
    let ty = if host::is_dir(st) {
        QT_DIR
    } else if host::is_symlink(st) {
        QT_SYMLINK
    } else {
        QT_FILE
    };
    Qid {
        ty,
        version: 0,
        path: st.st_ino,
    }
}

struct Fid {
    /// Path below the share root, one validated name per element.
    comps: Vec<String>,
    qid: Qid,
    /// Host file, once `Tlopen`/`Tlcreate` opened the fid.
    file: Option<File>,
}

/// A 9P2000.L file server over one host directory.
///
/// # Checkpointing (design rule 3)
///
/// The fid table holds open host file descriptors and paths into a live host
/// directory. None of it can be serialized into a checkpoint and restored
/// meaningfully, so the device is **not checkpointable**: a restored guest
/// must remount the share. The table is cleared on device reset and on
/// `Tversion`, which is what a remount sends.
///
/// # Determinism (design rule 8)
///
/// File contents, directory order, inode numbers and timestamps come from the
/// host directory. Like a disk image, they are an input to the run: the same
/// share contents give the same guest-visible results, but the server does not
/// hide host timestamps or other host processes changing the share mid-run.
pub struct P9Server {
    fs: HostFs,
    read_only: bool,
    msize: u32,
    fids: BTreeMap<u32, Fid>,
    open_files: usize,
}

impl P9Server {
    /// Serve the directory `fs`; `read_only` refuses every mutating request
    /// with `EROFS`.
    pub fn new(fs: HostFs, read_only: bool) -> Self {
        Self {
            fs,
            read_only,
            msize: MAX_MSIZE,
            fids: BTreeMap::new(),
            open_files: 0,
        }
    }

    /// Forget every fid (device reset).
    pub fn reset(&mut self) {
        self.fids.clear();
        self.open_files = 0;
        self.msize = MAX_MSIZE;
    }

    /// The negotiated message size.
    pub fn msize(&self) -> u32 {
        self.msize
    }

    /// Number of live fids (tests and diagnostics).
    pub fn fid_count(&self) -> usize {
        self.fids.len()
    }

    /// Handle one request; the reply is at most `max_reply` bytes.
    pub fn handle(&mut self, req: &[u8], max_reply: usize) -> Vec<u8> {
        let mut r = Reader::new(req);
        let (Ok(size), Ok(ty), Ok(tag)) = (r.u32(), r.u8(), r.u16()) else {
            // Not even a header: there is no tag to answer with.
            return wire::rlerror(0xFFFF, libc::EPROTO as u32);
        };
        let size = size as usize;
        if size < HEADER_LEN || size > req.len() {
            return wire::rlerror(tag, libc::EPROTO as u32);
        }
        let body = &req[HEADER_LEN..size];
        let limit = max_reply.min(self.msize as usize);
        let reply = match self.dispatch(ty, tag, body, limit) {
            Ok(reply) => reply,
            Err(e) => wire::rlerror(tag, e),
        };
        if reply.len() > max_reply {
            return wire::rlerror(tag, libc::ENOBUFS as u32);
        }
        reply
    }

    fn dispatch(&mut self, ty: u8, tag: u16, body: &[u8], limit: usize) -> R {
        let mut r = Reader::new(body);
        let rt = ty.wrapping_add(1);
        match ty {
            msg::TVERSION => self.version(&mut r, tag),
            msg::TAUTH => Err(libc::EOPNOTSUPP as u32),
            msg::TATTACH => self.attach(&mut r, tag),
            msg::TFLUSH => {
                r.u16()?;
                Ok(Writer::new(rt, tag).finish())
            }
            msg::TWALK => self.walk(&mut r, tag),
            msg::TCLUNK => {
                let fid = r.u32()?;
                self.remove_fid(fid)?;
                Ok(Writer::new(rt, tag).finish())
            }
            msg::TREMOVE => self.remove(&mut r, tag),
            msg::TGETATTR => self.getattr(&mut r, tag),
            msg::TSETATTR => self.setattr(&mut r, tag),
            msg::TLOPEN => self.lopen(&mut r, tag),
            msg::TLCREATE => self.lcreate(&mut r, tag),
            msg::TREAD => self.read(&mut r, tag, limit),
            msg::TWRITE => self.write(&mut r, tag),
            msg::TREADDIR => self.readdir(&mut r, tag, limit),
            msg::TMKDIR => self.mkdir(&mut r, tag),
            msg::TSYMLINK => self.symlink(&mut r, tag),
            msg::TMKNOD => {
                self.require_rw()?;
                // Device nodes and FIFOs on the host are not offered.
                Err(libc::EPERM as u32)
            }
            msg::TLINK => self.link(&mut r, tag),
            msg::TREADLINK => self.readlink(&mut r, tag),
            msg::TRENAME => self.rename(&mut r, tag),
            msg::TRENAMEAT => self.renameat(&mut r, tag),
            msg::TUNLINKAT => self.unlinkat(&mut r, tag),
            msg::TSTATFS => self.statfs(&mut r, tag),
            msg::TFSYNC => self.fsync(&mut r, tag),
            msg::TLOCK => {
                r.u32()?;
                let mut w = Writer::new(rt, tag);
                w.u8(P9_LOCK_SUCCESS);
                Ok(w.finish())
            }
            msg::TGETLOCK => self.getlock(&mut r, tag),
            msg::TXATTRWALK | msg::TXATTRCREATE => Err(libc::EOPNOTSUPP as u32),
            _ => Err(libc::EOPNOTSUPP as u32),
        }
    }

    // ── fid helpers ────────────────────────────────────────────────────────

    fn fid(&self, fid: u32) -> Result<&Fid, u32> {
        self.fids.get(&fid).ok_or(libc::EBADF as u32)
    }

    fn insert_fid(&mut self, fid: u32, f: Fid) -> Result<(), u32> {
        if !self.fids.contains_key(&fid) && self.fids.len() >= MAX_FIDS {
            return Err(libc::ENFILE as u32);
        }
        if let Some(old) = self.fids.insert(fid, f) {
            if old.file.is_some() {
                self.open_files -= 1;
            }
        }
        Ok(())
    }

    fn remove_fid(&mut self, fid: u32) -> Result<Fid, u32> {
        let f = self.fids.remove(&fid).ok_or(libc::EBADF as u32)?;
        if f.file.is_some() {
            self.open_files -= 1;
        }
        Ok(f)
    }

    fn set_open(&mut self, fid: u32, file: File) -> Result<(), u32> {
        let f = self.fids.get_mut(&fid).ok_or(libc::EBADF as u32)?;
        if f.file.replace(file).is_none() {
            self.open_files += 1;
        }
        Ok(())
    }

    fn require_rw(&self) -> Result<(), u32> {
        if self.read_only {
            Err(libc::EROFS as u32)
        } else {
            Ok(())
        }
    }

    fn reserve_open(&self) -> Result<(), u32> {
        if self.open_files >= MAX_OPEN {
            Err(libc::EMFILE as u32)
        } else {
            Ok(())
        }
    }

    /// Rewrite the path of every fid inside `old` to sit inside `new`, so a
    /// rename keeps open fids pointing at the object they named.
    fn rebase_fids(&mut self, old: &[String], new: &[String]) {
        for f in self.fids.values_mut() {
            if f.comps.len() >= old.len() && f.comps[..old.len()] == *old {
                let mut c = new.to_vec();
                c.extend_from_slice(&f.comps[old.len()..]);
                f.comps = c;
            }
        }
    }

    fn host_flags(&self, flags: u32) -> Result<libc::c_int, u32> {
        let acc = flags & P9_DOTL_ACCMODE;
        let writes = acc == P9_DOTL_WRONLY || acc == P9_DOTL_RDWR || flags & P9_DOTL_TRUNC != 0;
        if writes {
            self.require_rw()?;
        }
        let mut f = match acc {
            P9_DOTL_WRONLY => libc::O_WRONLY,
            P9_DOTL_RDWR => libc::O_RDWR,
            _ => libc::O_RDONLY,
        };
        if flags & P9_DOTL_TRUNC != 0 {
            f |= libc::O_TRUNC;
        }
        if flags & P9_DOTL_APPEND != 0 {
            f |= libc::O_APPEND;
        }
        Ok(f)
    }

    // ── handlers ───────────────────────────────────────────────────────────

    fn version(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let msize = r.u32()?;
        let version = r.string()?;
        // A new version starts a new session: every fid is forgotten.
        self.fids.clear();
        self.open_files = 0;
        self.msize = msize.clamp(4096, MAX_MSIZE);
        let reply_version: &[u8] = if version.starts_with("9P2000.L") {
            b"9P2000.L"
        } else {
            b"unknown"
        };
        let mut w = Writer::new(msg::TVERSION + 1, tag);
        w.u32(self.msize).string(reply_version);
        Ok(w.finish())
    }

    fn attach(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let _afid = r.u32()?;
        let _uname = r.string()?;
        let _aname = r.string()?;
        let qid = qid_of(&self.fs.stat(&[]).map_err(errno)?);
        self.insert_fid(
            fid,
            Fid {
                comps: Vec::new(),
                qid,
                file: None,
            },
        )?;
        let mut w = Writer::new(msg::TATTACH + 1, tag);
        w.qid(qid);
        Ok(w.finish())
    }

    fn walk(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let newfid = r.u32()?;
        let n = r.u16()? as usize;
        if n > MAX_WALK {
            return Err(libc::EINVAL as u32);
        }
        let mut names = Vec::with_capacity(n);
        for _ in 0..n {
            names.push(r.string()?);
        }
        let start = self.fid(fid)?;
        let mut comps = start.comps.clone();
        let mut qid = start.qid;
        if newfid != fid && self.fids.contains_key(&newfid) {
            return Err(libc::EBADF as u32);
        }
        let mut qids = Vec::with_capacity(n);
        for (i, name) in names.iter().enumerate() {
            let step = if name == ".." {
                // Logical parent, clamped at the share root: the host never
                // sees `..`.
                comps.pop();
                self.fs.stat(&comps)
            } else {
                match check_name(name) {
                    Ok(()) => {
                        let st = self.fs.stat_in(&comps, name);
                        if st.is_ok() {
                            comps.push(name.clone());
                        }
                        st
                    }
                    Err(e) => Err(io::Error::from_raw_os_error(e as i32)),
                }
            };
            match step {
                Ok(st) => {
                    qid = qid_of(&st);
                    qids.push(qid);
                }
                Err(e) if i == 0 => return Err(errno(e)),
                Err(_) => break,
            }
        }
        if qids.len() == n {
            self.insert_fid(
                newfid,
                Fid {
                    comps,
                    qid,
                    file: None,
                },
            )?;
        }
        let mut w = Writer::new(msg::TWALK + 1, tag);
        w.u16(qids.len() as u16);
        for q in qids {
            w.qid(q);
        }
        Ok(w.finish())
    }

    fn remove(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        // Tremove clunks the fid whether or not the removal succeeds.
        let f = self.remove_fid(fid)?;
        self.require_rw()?;
        let (name, dir) = f.comps.split_last().ok_or(libc::EBUSY as u32)?;
        let flags = if f.qid.ty == QT_DIR {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        self.fs.unlink(dir, name, flags).map_err(errno)?;
        Ok(Writer::new(msg::TREMOVE + 1, tag).finish())
    }

    fn getattr(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let _mask = r.u64()?;
        let st = self.fs.stat(&self.fid(fid)?.comps).map_err(errno)?;
        let mut w = Writer::new(msg::TGETATTR + 1, tag);
        w.u64(P9_GETATTR_BASIC)
            .qid(qid_of(&st))
            .u32(st.st_mode)
            .u32(st.st_uid)
            .u32(st.st_gid)
            .u64(st.st_nlink as u64)
            .u64(st.st_rdev)
            .u64(st.st_size as u64)
            .u64(st.st_blksize as u64)
            .u64(st.st_blocks as u64)
            .u64(st.st_atime as u64)
            .u64(st.st_atime_nsec as u64)
            .u64(st.st_mtime as u64)
            .u64(st.st_mtime_nsec as u64)
            .u64(st.st_ctime as u64)
            .u64(st.st_ctime_nsec as u64)
            .u64(0) // btime
            .u64(0)
            .u64(0) // gen
            .u64(0); // data_version
        Ok(w.finish())
    }

    fn setattr(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let valid = r.u32()?;
        let mode = r.u32()?;
        let _uid = r.u32()?;
        let _gid = r.u32()?;
        let size = r.u64()?;
        let (asec, ansec) = (r.u64()? as i64, r.u64()? as i64);
        let (msec, mnsec) = (r.u64()? as i64, r.u64()? as i64);
        let comps = self.fid(fid)?.comps.clone();
        let changes = valid & !(P9_ATTR_UID | P9_ATTR_GID);
        if changes != 0 {
            self.require_rw()?;
        }
        if valid & P9_ATTR_MODE != 0 {
            self.fs.chmod(&comps, mode).map_err(errno)?;
        }
        // Ownership is the host user's (QEMU security_model=none without
        // privilege): uid/gid changes are accepted and ignored, so `cp -a` or
        // `tar` as guest root do not fail.
        if valid & P9_ATTR_SIZE != 0 {
            self.fs.truncate(&comps, size).map_err(errno)?;
        }
        let pick = |set: u32, given: u32, s: i64, ns: i64| -> host::TimeSpec {
            if valid & set == 0 {
                None
            } else if valid & given != 0 {
                Some(Some((s, ns)))
            } else {
                Some(None)
            }
        };
        let at = pick(P9_ATTR_ATIME, P9_ATTR_ATIME_SET, asec, ansec);
        let mt = pick(P9_ATTR_MTIME, P9_ATTR_MTIME_SET, msec, mnsec);
        if at.is_some() || mt.is_some() {
            self.fs.set_times(&comps, at, mt).map_err(errno)?;
        }
        Ok(Writer::new(msg::TSETATTR + 1, tag).finish())
    }

    fn iounit(&self) -> u32 {
        self.msize - RREAD_HDR as u32
    }

    fn lopen(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let flags = r.u32()?;
        let f = self.fid(fid)?;
        if f.file.is_some() {
            return Err(libc::EINVAL as u32);
        }
        let (comps, qid) = (f.comps.clone(), f.qid);
        self.reserve_open()?;
        let host_flags = match qid.ty {
            QT_DIR => {
                if flags & P9_DOTL_ACCMODE != 0 {
                    return Err(libc::EISDIR as u32);
                }
                libc::O_RDONLY | libc::O_DIRECTORY
            }
            QT_SYMLINK => return Err(libc::ELOOP as u32),
            _ => self.host_flags(flags)?,
        };
        let file = self.fs.open_file(&comps, host_flags).map_err(errno)?;
        self.set_open(fid, file)?;
        let mut w = Writer::new(msg::TLOPEN + 1, tag);
        w.qid(qid).u32(self.iounit());
        Ok(w.finish())
    }

    fn lcreate(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let name = r.string()?;
        let flags = r.u32()?;
        let mode = r.u32()?;
        let _gid = r.u32()?;
        self.require_rw()?;
        check_name(&name)?;
        let f = self.fid(fid)?;
        if f.qid.ty != QT_DIR || f.file.is_some() {
            return Err(libc::ENOTDIR as u32);
        }
        let dir = f.comps.clone();
        self.reserve_open()?;
        let mut host_flags = self.host_flags(flags)?;
        if flags & P9_DOTL_EXCL != 0 {
            host_flags |= libc::O_EXCL;
        }
        let file = self
            .fs
            .create_file(&dir, &name, host_flags, mode)
            .map_err(errno)?;
        let st = self.fs.stat_in(&dir, &name).map_err(errno)?;
        let qid = qid_of(&st);
        let entry = self.fids.get_mut(&fid).ok_or(libc::EBADF as u32)?;
        entry.comps.push(name);
        entry.qid = qid;
        self.set_open(fid, file)?;
        let mut w = Writer::new(msg::TLCREATE + 1, tag);
        w.qid(qid).u32(self.iounit());
        Ok(w.finish())
    }

    fn read(&mut self, r: &mut Reader<'_>, tag: u16, limit: usize) -> R {
        let fid = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()? as usize;
        let f = self.fid(fid)?;
        if f.qid.ty == QT_DIR {
            return Err(libc::EISDIR as u32);
        }
        let file = f.file.as_ref().ok_or(libc::EBADF as u32)?;
        let max = count.min(limit.saturating_sub(RREAD_HDR));
        let mut buf = vec![0u8; max];
        let mut got = 0usize;
        while got < max {
            match file.read_at(&mut buf[got..], offset + got as u64) {
                Ok(0) => break,
                Ok(n) => got += n,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(errno(e)),
            }
        }
        let mut w = Writer::new(msg::TREAD + 1, tag);
        w.u32(got as u32).bytes(&buf[..got]);
        Ok(w.finish())
    }

    fn write(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()? as usize;
        let data = r.bytes(count)?;
        self.require_rw()?;
        let file = self.fid(fid)?.file.as_ref().ok_or(libc::EBADF as u32)?;
        file.write_all_at(data, offset).map_err(errno)?;
        let mut w = Writer::new(msg::TWRITE + 1, tag);
        w.u32(count as u32);
        Ok(w.finish())
    }

    fn readdir(&mut self, r: &mut Reader<'_>, tag: u16, limit: usize) -> R {
        let fid = r.u32()?;
        let offset = r.u64()?;
        let count = r.u32()? as usize;
        let f = self.fid(fid)?;
        if f.qid.ty != QT_DIR {
            return Err(libc::ENOTDIR as u32);
        }
        let file = f.file.as_ref().ok_or(libc::EBADF as u32)?;
        let max = count.min(limit.saturating_sub(RREAD_HDR));
        let entries = host::read_dir(file, offset, max).map_err(errno)?;
        let mut data = Vec::with_capacity(max);
        for e in entries {
            let rec = wire::QID_LEN + 8 + 1 + 2 + e.name.len();
            if data.len() + rec > max {
                break;
            }
            let ty = match e.d_type {
                libc::DT_DIR => QT_DIR,
                libc::DT_LNK => QT_SYMLINK,
                _ => QT_FILE,
            };
            data.push(ty);
            data.extend_from_slice(&0u32.to_le_bytes());
            data.extend_from_slice(&e.ino.to_le_bytes());
            data.extend_from_slice(&e.next_offset.to_le_bytes());
            data.push(e.d_type);
            data.extend_from_slice(&(e.name.len() as u16).to_le_bytes());
            data.extend_from_slice(&e.name);
        }
        let mut w = Writer::new(msg::TREADDIR + 1, tag);
        w.u32(data.len() as u32).bytes(&data);
        Ok(w.finish())
    }

    fn mkdir(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let dfid = r.u32()?;
        let name = r.string()?;
        let mode = r.u32()?;
        let _gid = r.u32()?;
        self.require_rw()?;
        check_name(&name)?;
        let dir = self.fid(dfid)?.comps.clone();
        self.fs.mkdir(&dir, &name, mode).map_err(errno)?;
        let st = self.fs.stat_in(&dir, &name).map_err(errno)?;
        let mut w = Writer::new(msg::TMKDIR + 1, tag);
        w.qid(qid_of(&st));
        Ok(w.finish())
    }

    fn symlink(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let dfid = r.u32()?;
        let name = r.string()?;
        let target = r.string()?;
        let _gid = r.u32()?;
        self.require_rw()?;
        check_name(&name)?;
        let dir = self.fid(dfid)?.comps.clone();
        self.fs.symlink(&dir, &name, &target).map_err(errno)?;
        let st = self.fs.stat_in(&dir, &name).map_err(errno)?;
        let mut w = Writer::new(msg::TSYMLINK + 1, tag);
        w.qid(qid_of(&st));
        Ok(w.finish())
    }

    fn link(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let dfid = r.u32()?;
        let fid = r.u32()?;
        let name = r.string()?;
        self.require_rw()?;
        check_name(&name)?;
        let dir = self.fid(dfid)?.comps.clone();
        let src = self.fid(fid)?.comps.clone();
        self.fs.link(&src, &dir, &name).map_err(errno)?;
        Ok(Writer::new(msg::TLINK + 1, tag).finish())
    }

    fn readlink(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let target = self.fs.readlink(&self.fid(fid)?.comps).map_err(errno)?;
        let mut w = Writer::new(msg::TREADLINK + 1, tag);
        w.string(&target);
        Ok(w.finish())
    }

    fn rename(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let dfid = r.u32()?;
        let name = r.string()?;
        self.require_rw()?;
        check_name(&name)?;
        let old = self.fid(fid)?.comps.clone();
        let (oname, odir) = old.split_last().ok_or(libc::EBUSY as u32)?;
        let ndir = self.fid(dfid)?.comps.clone();
        self.fs.rename(odir, oname, &ndir, &name).map_err(errno)?;
        let mut new = ndir;
        new.push(name);
        self.rebase_fids(&old, &new);
        Ok(Writer::new(msg::TRENAME + 1, tag).finish())
    }

    fn renameat(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let ofid = r.u32()?;
        let oname = r.string()?;
        let nfid = r.u32()?;
        let nname = r.string()?;
        self.require_rw()?;
        check_name(&oname)?;
        check_name(&nname)?;
        let odir = self.fid(ofid)?.comps.clone();
        let ndir = self.fid(nfid)?.comps.clone();
        self.fs
            .rename(&odir, &oname, &ndir, &nname)
            .map_err(errno)?;
        let mut old = odir;
        old.push(oname);
        let mut new = ndir;
        new.push(nname);
        self.rebase_fids(&old, &new);
        Ok(Writer::new(msg::TRENAMEAT + 1, tag).finish())
    }

    fn unlinkat(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let dfid = r.u32()?;
        let name = r.string()?;
        let flags = r.u32()?;
        self.require_rw()?;
        check_name(&name)?;
        let dir = self.fid(dfid)?.comps.clone();
        let host = if flags & P9_DOTL_AT_REMOVEDIR != 0 {
            libc::AT_REMOVEDIR
        } else {
            0
        };
        self.fs.unlink(&dir, &name, host).map_err(errno)?;
        Ok(Writer::new(msg::TUNLINKAT + 1, tag).finish())
    }

    fn statfs(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let s = self.fs.statfs(&self.fid(fid)?.comps).map_err(errno)?;
        let fsid: [i32; 2] = {
            // SAFETY: `fsid_t` is two `int`s on Linux; this only reinterprets
            // plain data of the same size.
            #[allow(unsafe_code)]
            unsafe {
                std::mem::transmute::<libc::fsid_t, [i32; 2]>(s.f_fsid)
            }
        };
        let fsid64 = (fsid[0] as u32 as u64) | ((fsid[1] as u32 as u64) << 32);
        let mut w = Writer::new(msg::TSTATFS + 1, tag);
        w.u32(s.f_type as u32)
            .u32(s.f_bsize as u32)
            .u64(s.f_blocks)
            .u64(s.f_bfree)
            .u64(s.f_bavail)
            .u64(s.f_files)
            .u64(s.f_ffree)
            .u64(fsid64)
            .u32(s.f_namelen as u32);
        Ok(w.finish())
    }

    fn fsync(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let datasync = r.u32()?;
        if let Some(file) = self.fid(fid)?.file.as_ref() {
            if datasync != 0 {
                file.sync_data().map_err(errno)?;
            } else {
                file.sync_all().map_err(errno)?;
            }
        }
        Ok(Writer::new(msg::TFSYNC + 1, tag).finish())
    }

    fn getlock(&mut self, r: &mut Reader<'_>, tag: u16) -> R {
        let fid = r.u32()?;
        let _ty = r.u8()?;
        let start = r.u64()?;
        let length = r.u64()?;
        let proc_id = r.u32()?;
        let client = r.string()?;
        self.fid(fid)?;
        // Locks are advisory and per-guest; nothing else holds one.
        let mut w = Writer::new(msg::TGETLOCK + 1, tag);
        w.u8(P9_LOCK_TYPE_UNLCK)
            .u64(start)
            .u64(length)
            .u32(proc_id)
            .string(client.as_bytes());
        Ok(w.finish())
    }
}
