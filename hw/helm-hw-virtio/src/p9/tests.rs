//! 9P server and virtio-9p device tests (#192).
//!
//! Each test serves a freshly made, uniquely named host directory and removes
//! it afterwards. The escape tests exist because the guest controls every
//! name in every request: without the confinement in `host.rs` a `..` walk, a
//! symlink, or a rename could reach host files outside the share.

use super::wire::{msg, Reader, Writer};
use super::*;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

const EROFS: u32 = libc::EROFS as u32;
const ROOT: u32 = 1;

/// A uniquely named temp directory: `<tmp>/<name>/share` is served, and its
/// sibling `<tmp>/<name>/outside` stands for the rest of the host.
struct Share {
    top: PathBuf,
}

impl Share {
    fn new() -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let top = std::env::temp_dir().join(format!(
            "helm-p9-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&top);
        fs::create_dir_all(top.join("share")).unwrap();
        fs::create_dir_all(top.join("outside")).unwrap();
        fs::write(top.join("outside/secret"), b"host secret").unwrap();
        Self { top }
    }

    fn root(&self) -> PathBuf {
        self.top.join("share")
    }

    fn outside(&self) -> PathBuf {
        self.top.join("outside")
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.top);
    }
}

/// Minimal 9P2000.L client driving a [`P9Server`] directly.
struct Client {
    srv: P9Server,
    tag: u16,
}

enum Reply {
    Ok(u8, Vec<u8>),
    Err(u32),
}

impl Reply {
    fn ok(self) -> Vec<u8> {
        match self {
            Reply::Ok(_, body) => body,
            Reply::Err(e) => panic!("expected success, got Rlerror({e})"),
        }
    }

    fn err(self) -> u32 {
        match self {
            Reply::Ok(ty, _) => panic!("expected Rlerror, got reply type {ty}"),
            Reply::Err(e) => e,
        }
    }
}

impl Client {
    fn new(share: &Share, read_only: bool) -> Self {
        let fs = HostFs::open(&share.root()).unwrap();
        let mut c = Self {
            srv: P9Server::new(fs, read_only),
            tag: 0,
        };
        let mut w = c.req(msg::TVERSION);
        w.u32(65536).string(b"9P2000.L");
        let body = c.send(w).ok();
        let mut r = Reader::new(&body);
        assert_eq!(r.u32().unwrap(), 65536);
        assert_eq!(r.string().unwrap(), "9P2000.L");
        let mut w = c.req(msg::TATTACH);
        w.u32(ROOT).u32(!0).string(b"root").string(b"").u32(0);
        c.send(w).ok();
        c
    }

    fn req(&mut self, ty: u8) -> Writer {
        self.tag = self.tag.wrapping_add(1);
        Writer::new(ty, self.tag)
    }

    fn send(&mut self, w: Writer) -> Reply {
        let tag = self.tag;
        let out = self.srv.handle(&w.finish(), 1 << 20);
        let mut r = Reader::new(&out);
        let size = r.u32().unwrap() as usize;
        assert_eq!(size, out.len(), "reply size field");
        let ty = r.u8().unwrap();
        assert_eq!(r.u16().unwrap(), tag, "reply tag");
        let body = out[7..].to_vec();
        if ty == msg::RLERROR {
            Reply::Err(Reader::new(&body).u32().unwrap())
        } else {
            Reply::Ok(ty, body)
        }
    }

    /// Twalk `fid` → `newfid` through `names`; returns the qid count.
    fn walk(&mut self, fid: u32, newfid: u32, names: &[&str]) -> Result<usize, u32> {
        let mut w = self.req(msg::TWALK);
        w.u32(fid).u32(newfid).u16(names.len() as u16);
        for n in names {
            w.string(n.as_bytes());
        }
        match self.send(w) {
            Reply::Ok(_, body) => Ok(Reader::new(&body).u16().unwrap() as usize),
            Reply::Err(e) => Err(e),
        }
    }

    fn lopen(&mut self, fid: u32, flags: u32) -> Result<(), u32> {
        let mut w = self.req(msg::TLOPEN);
        w.u32(fid).u32(flags);
        match self.send(w) {
            Reply::Ok(..) => Ok(()),
            Reply::Err(e) => Err(e),
        }
    }

    fn read(&mut self, fid: u32, offset: u64, count: u32) -> Vec<u8> {
        let mut w = self.req(msg::TREAD);
        w.u32(fid).u64(offset).u32(count);
        let body = self.send(w).ok();
        let mut r = Reader::new(&body);
        let n = r.u32().unwrap() as usize;
        r.bytes(n).unwrap().to_vec()
    }

    fn write(&mut self, fid: u32, offset: u64, data: &[u8]) -> Result<u32, u32> {
        let mut w = self.req(msg::TWRITE);
        w.u32(fid).u64(offset).u32(data.len() as u32).bytes(data);
        match self.send(w) {
            Reply::Ok(_, body) => Ok(Reader::new(&body).u32().unwrap()),
            Reply::Err(e) => Err(e),
        }
    }

    fn lcreate(&mut self, dfid: u32, name: &str, flags: u32) -> Result<(), u32> {
        let mut w = self.req(msg::TLCREATE);
        w.u32(dfid)
            .string(name.as_bytes())
            .u32(flags)
            .u32(0o644)
            .u32(0);
        match self.send(w) {
            Reply::Ok(..) => Ok(()),
            Reply::Err(e) => Err(e),
        }
    }

    fn mkdir(&mut self, dfid: u32, name: &str) -> Result<(), u32> {
        let mut w = self.req(msg::TMKDIR);
        w.u32(dfid).string(name.as_bytes()).u32(0o755).u32(0);
        match self.send(w) {
            Reply::Ok(..) => Ok(()),
            Reply::Err(e) => Err(e),
        }
    }

    fn unlinkat(&mut self, dfid: u32, name: &str, flags: u32) -> Result<(), u32> {
        let mut w = self.req(msg::TUNLINKAT);
        w.u32(dfid).string(name.as_bytes()).u32(flags);
        match self.send(w) {
            Reply::Ok(..) => Ok(()),
            Reply::Err(e) => Err(e),
        }
    }

    fn renameat(&mut self, ofid: u32, oname: &str, nfid: u32, nname: &str) -> Result<(), u32> {
        let mut w = self.req(msg::TRENAMEAT);
        w.u32(ofid)
            .string(oname.as_bytes())
            .u32(nfid)
            .string(nname.as_bytes());
        match self.send(w) {
            Reply::Ok(..) => Ok(()),
            Reply::Err(e) => Err(e),
        }
    }

    /// Tgetattr → (qid type, mode, size).
    fn getattr(&mut self, fid: u32) -> Result<(u8, u32, u64), u32> {
        let mut w = self.req(msg::TGETATTR);
        w.u32(fid).u64(0x7ff);
        let body = match self.send(w) {
            Reply::Ok(_, b) => b,
            Reply::Err(e) => return Err(e),
        };
        let mut r = Reader::new(&body);
        r.u64().unwrap();
        let qty = r.u8().unwrap();
        r.u32().unwrap();
        r.u64().unwrap();
        let mode = r.u32().unwrap();
        r.u32().unwrap();
        r.u32().unwrap();
        r.u64().unwrap();
        r.u64().unwrap();
        let size = r.u64().unwrap();
        Ok((qty, mode, size))
    }

    /// Every name Treaddir returns for the open directory `fid`.
    fn readdir(&mut self, fid: u32) -> Vec<String> {
        let mut names = Vec::new();
        let mut offset = 0u64;
        loop {
            let mut w = self.req(msg::TREADDIR);
            w.u32(fid).u64(offset).u32(4096);
            let body = self.send(w).ok();
            let mut r = Reader::new(&body);
            let n = r.u32().unwrap() as usize;
            if n == 0 {
                return names;
            }
            let mut e = Reader::new(r.bytes(n).unwrap());
            while let Ok(_qty) = e.u8() {
                e.u32().unwrap();
                e.u64().unwrap();
                offset = e.u64().unwrap();
                e.u8().unwrap();
                names.push(e.string().unwrap());
            }
        }
    }

    fn clunk(&mut self, fid: u32) {
        let mut w = self.req(msg::TCLUNK);
        w.u32(fid);
        self.send(w).ok();
    }
}

const O_RDONLY: u32 = 0;
const O_RDWR: u32 = 2;

// ── round trips ──────────────────────────────────────────────────────────────

#[test]
fn version_negotiates_9p2000l_and_clamps_msize() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    let mut w = c.req(msg::TVERSION);
    w.u32(16 << 20).string(b"9P2000.L");
    let body = c.send(w).ok();
    let mut r = Reader::new(&body);
    assert_eq!(r.u32().unwrap(), server::MAX_MSIZE);
    // A new version drops every fid, including the attached root.
    assert_eq!(c.srv.fid_count(), 0);

    let mut w = c.req(msg::TVERSION);
    w.u32(8192).string(b"9P2000");
    let body = c.send(w).ok();
    let mut r = Reader::new(&body);
    r.u32().unwrap();
    assert_eq!(r.string().unwrap(), "unknown");
}

#[test]
fn walk_open_read_returns_host_file_contents() {
    let share = Share::new();
    fs::create_dir(share.root().join("dir")).unwrap();
    fs::write(share.root().join("dir/hello.txt"), b"hello from the host\n").unwrap();
    let mut c = Client::new(&share, false);
    assert_eq!(c.walk(ROOT, 2, &["dir", "hello.txt"]), Ok(2));
    c.lopen(2, O_RDONLY).unwrap();
    assert_eq!(c.read(2, 0, 4096), b"hello from the host\n");
    assert_eq!(c.read(2, 6, 4), b"from");
    assert_eq!(c.read(2, 100, 10), b"");
    c.clunk(2);
    assert_eq!(c.srv.fid_count(), 1);
}

#[test]
fn walk_stops_at_the_first_missing_name() {
    let share = Share::new();
    fs::create_dir(share.root().join("dir")).unwrap();
    let mut c = Client::new(&share, false);
    // A partial walk returns the qids it got and does not create newfid.
    assert_eq!(c.walk(ROOT, 2, &["dir", "nope"]), Ok(1));
    assert!(c.getattr(2).is_err());
    assert_eq!(c.walk(ROOT, 2, &["nope"]), Err(libc::ENOENT as u32));
}

#[test]
fn create_write_then_read_back_through_the_host() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    c.walk(ROOT, 2, &[]).unwrap();
    c.lcreate(2, "out.txt", O_RDWR).unwrap();
    assert_eq!(c.write(2, 0, b"written by guest"), Ok(16));
    assert_eq!(c.read(2, 8, 100), b"by guest");
    assert_eq!(
        fs::read(share.root().join("out.txt")).unwrap(),
        b"written by guest"
    );
    let (qty, mode, size) = c.getattr(2).unwrap();
    assert_eq!(qty, wire::QT_FILE);
    assert_eq!(mode & libc::S_IFMT, libc::S_IFREG);
    assert_eq!(size, 16);
}

#[test]
fn readdir_lists_every_entry() {
    let share = Share::new();
    for name in ["a", "b", "c"] {
        fs::write(share.root().join(name), name).unwrap();
    }
    fs::create_dir(share.root().join("sub")).unwrap();
    let mut c = Client::new(&share, false);
    c.walk(ROOT, 2, &[]).unwrap();
    c.lopen(2, O_RDONLY).unwrap();
    let mut names = c.readdir(2);
    names.sort();
    assert_eq!(names, [".", "..", "a", "b", "c", "sub"]);
}

#[test]
fn mkdir_unlink_and_rename_change_the_host_directory() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    c.mkdir(ROOT, "d").unwrap();
    assert!(share.root().join("d").is_dir());
    let (qty, _, _) = {
        c.walk(ROOT, 2, &["d"]).unwrap();
        c.getattr(2).unwrap()
    };
    assert_eq!(qty, wire::QT_DIR);

    fs::write(share.root().join("f"), b"x").unwrap();
    c.renameat(ROOT, "f", 2, "g").unwrap();
    assert!(!share.root().join("f").exists());
    assert_eq!(fs::read(share.root().join("d/g")).unwrap(), b"x");

    // A fid that named the renamed file follows it.
    c.walk(2, 3, &["g"]).unwrap();
    c.renameat(2, "g", ROOT, "h").unwrap();
    c.lopen(3, O_RDONLY).unwrap();
    assert_eq!(c.read(3, 0, 10), b"x");

    c.unlinkat(ROOT, "h", 0).unwrap();
    assert!(!share.root().join("h").exists());
    c.clunk(2);
    // Removing a non-empty directory without AT_REMOVEDIR fails; with it, works.
    assert!(c.unlinkat(ROOT, "d", 0).is_err());
    c.unlinkat(ROOT, "d", 0x200).unwrap();
    assert!(!share.root().join("d").exists());
}

#[test]
fn symlink_and_readlink_store_the_target_verbatim() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    let mut w = c.req(msg::TSYMLINK);
    w.u32(ROOT).string(b"ln").string(b"../../etc/passwd").u32(0);
    c.send(w).ok();
    assert_eq!(
        fs::read_link(share.root().join("ln")).unwrap(),
        PathBuf::from("../../etc/passwd")
    );
    c.walk(ROOT, 2, &["ln"]).unwrap();
    let mut w = c.req(msg::TREADLINK);
    w.u32(2);
    let body = c.send(w).ok();
    assert_eq!(Reader::new(&body).string().unwrap(), "../../etc/passwd");
}

#[test]
fn unknown_and_xattr_requests_get_rlerror() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    let mut w = c.req(msg::TXATTRWALK);
    w.u32(ROOT).u32(5).string(b"user.x");
    assert_eq!(c.send(w).err(), libc::EOPNOTSUPP as u32);
    let w = c.req(99);
    assert_eq!(c.send(w).err(), libc::EOPNOTSUPP as u32);
    // A truncated request is a protocol error, not a panic.
    let mut w = c.req(msg::TWALK);
    w.u32(ROOT);
    assert_eq!(c.send(w).err(), libc::EPROTO as u32);
}

#[test]
fn statfs_and_fsync_succeed() {
    let share = Share::new();
    fs::write(share.root().join("f"), b"x").unwrap();
    let mut c = Client::new(&share, false);
    let mut w = c.req(msg::TSTATFS);
    w.u32(ROOT);
    let body = c.send(w).ok();
    let mut r = Reader::new(&body);
    r.u32().unwrap();
    assert!(r.u32().unwrap() > 0, "block size");
    c.walk(ROOT, 2, &["f"]).unwrap();
    c.lopen(2, O_RDWR).unwrap();
    let mut w = c.req(msg::TFSYNC);
    w.u32(2).u32(0);
    c.send(w).ok();
}

// ── confinement: none of these may touch anything outside the share ─────────

#[test]
fn walking_dotdot_from_the_root_stays_at_the_root() {
    let share = Share::new();
    fs::write(share.root().join("inside"), b"in").unwrap();
    let mut c = Client::new(&share, false);
    // `..` from the root is the root (clamped), so `../outside/secret` names
    // `<share>/outside/secret`, which does not exist.
    assert_eq!(c.walk(ROOT, 2, &["..", "..", "outside", "secret"]), Ok(2));
    assert!(c.getattr(2).is_err(), "partial walk must not bind newfid");
    assert_eq!(c.walk(ROOT, 2, &["..", "inside"]), Ok(2));
    c.lopen(2, O_RDONLY).unwrap();
    assert_eq!(c.read(2, 0, 10), b"in");
}

#[test]
fn names_with_a_slash_or_dot_are_refused() {
    let share = Share::new();
    let mut c = Client::new(&share, false);
    assert_eq!(c.walk(ROOT, 2, &["../outside"]), Err(libc::EINVAL as u32));
    assert_eq!(c.walk(ROOT, 2, &["/etc"]), Err(libc::EINVAL as u32));
    assert_eq!(c.mkdir(ROOT, ".."), Err(libc::EINVAL as u32));
    assert_eq!(c.lcreate(ROOT, "a/b", O_RDWR), Err(libc::EINVAL as u32));
}

#[test]
fn a_symlink_to_etc_inside_the_share_is_not_followed() {
    let share = Share::new();
    symlink("/etc", share.root().join("etc")).unwrap();
    let mut c = Client::new(&share, false);
    // The link itself can be walked to (it is a share entry) ...
    assert_eq!(c.walk(ROOT, 2, &["etc"]), Ok(1));
    let (qty, _, _) = c.getattr(2).unwrap();
    assert_eq!(qty, wire::QT_SYMLINK);
    // ... but never through, and never opened.
    assert_eq!(c.walk(ROOT, 3, &["etc", "passwd"]), Ok(1));
    assert!(c.getattr(3).is_err());
    assert!(c.lopen(2, O_RDONLY).is_err());
}

#[test]
fn an_absolute_symlink_to_a_host_file_cannot_be_read_or_written() {
    let share = Share::new();
    let secret = share.outside().join("secret");
    symlink(&secret, share.root().join("leak")).unwrap();
    let mut c = Client::new(&share, false);
    c.walk(ROOT, 2, &["leak"]).unwrap();
    assert!(c.lopen(2, O_RDONLY).is_err());
    assert!(c.lopen(2, O_RDWR).is_err());
    // Creating over the link must not write through it either.
    assert!(c.lcreate(ROOT, "leak", O_RDWR).is_err());
    let mut w = c.req(msg::TSETATTR);
    // valid = MODE | SIZE: chmod and truncate through the link.
    w.u32(2).u32(1 | 8).u32(0o777).u32(0).u32(0).u64(0);
    w.u64(0).u64(0).u64(0).u64(0);
    assert!(matches!(c.send(w), Reply::Err(_)));
    assert_eq!(fs::read(&secret).unwrap(), b"host secret");
    use std::os::unix::fs::PermissionsExt;
    assert_ne!(
        fs::metadata(&secret).unwrap().permissions().mode() & 0o777,
        0o777
    );
}

#[test]
fn a_symlinked_directory_cannot_be_used_as_a_path_step() {
    let share = Share::new();
    symlink(share.outside(), share.root().join("out")).unwrap();
    let mut c = Client::new(&share, false);
    c.walk(ROOT, 2, &["out"]).unwrap();
    // Every directory-relative request through the link fails.
    assert!(c.mkdir(2, "planted").is_err());
    assert!(c.lcreate(2, "planted", O_RDWR).is_err());
    assert!(c.unlinkat(2, "secret", 0).is_err());
    assert!(!share.outside().join("planted").exists());
    assert!(share.outside().join("secret").exists());
}

#[test]
fn rename_cannot_move_a_file_out_of_the_share() {
    let share = Share::new();
    fs::write(share.root().join("f"), b"x").unwrap();
    symlink(share.outside(), share.root().join("out")).unwrap();
    let mut c = Client::new(&share, false);
    // Neither a `..`/slash name nor a symlinked directory fid gets out.
    assert_eq!(
        c.renameat(ROOT, "f", ROOT, "../f"),
        Err(libc::EINVAL as u32)
    );
    assert_eq!(
        c.renameat(ROOT, "../outside/secret", ROOT, "s"),
        Err(libc::EINVAL as u32)
    );
    c.walk(ROOT, 2, &["out"]).unwrap();
    assert!(c.renameat(ROOT, "f", 2, "f").is_err());
    assert!(share.root().join("f").exists());
    assert!(!share.outside().join("f").exists());
    // Renaming the link itself only moves the link.
    c.renameat(ROOT, "out", ROOT, "out2").unwrap();
    assert!(share.outside().join("secret").exists());
}

// ── read-only shares ────────────────────────────────────────────────────────

#[test]
fn a_read_only_share_refuses_every_mutation_with_erofs() {
    let share = Share::new();
    fs::write(share.root().join("f"), b"x").unwrap();
    fs::create_dir(share.root().join("d")).unwrap();
    let mut c = Client::new(&share, true);
    assert_eq!(c.lcreate(ROOT, "new", O_RDWR), Err(EROFS));
    assert_eq!(c.mkdir(ROOT, "new"), Err(EROFS));
    assert_eq!(c.unlinkat(ROOT, "f", 0), Err(EROFS));
    assert_eq!(c.renameat(ROOT, "f", ROOT, "g"), Err(EROFS));
    let mut w = c.req(msg::TSYMLINK);
    w.u32(ROOT).string(b"ln").string(b"f").u32(0);
    assert_eq!(c.send(w).err(), EROFS);
    c.walk(ROOT, 2, &["f"]).unwrap();
    assert_eq!(c.lopen(2, O_RDWR), Err(EROFS));
    assert_eq!(c.lopen(2, 0o1000), Err(EROFS)); // O_TRUNC
    let mut w = c.req(msg::TSETATTR);
    w.u32(2).u32(8).u32(0).u32(0).u32(0).u64(0);
    w.u64(0).u64(0).u64(0).u64(0);
    assert_eq!(c.send(w).err(), EROFS);
    let mut w = c.req(msg::TREMOVE);
    w.u32(2);
    assert_eq!(c.send(w).err(), EROFS);
    assert_eq!(fs::read(share.root().join("f")).unwrap(), b"x");
    assert!(!share.root().join("new").exists());
    assert!(!share.root().join("g").exists());
}

#[test]
fn a_read_only_share_still_serves_reads() {
    let share = Share::new();
    fs::write(share.root().join("f"), b"readable").unwrap();
    let mut c = Client::new(&share, true);
    c.walk(ROOT, 2, &["f"]).unwrap();
    c.lopen(2, O_RDONLY).unwrap();
    assert_eq!(c.read(2, 0, 100), b"readable");
    assert_eq!(c.write(2, 0, b"no"), Err(EROFS));
    // uid/gid-only setattr is not a mutation (it is ignored either way).
    let mut w = c.req(msg::TSETATTR);
    w.u32(2).u32(2 | 4).u32(0).u32(0).u32(0).u64(0);
    w.u64(0).u64(0).u64(0).u64(0);
    c.send(w).ok();
}

// ── virtio device ───────────────────────────────────────────────────────────

/// Guest RAM for the virtqueue test.
struct Ram(Vec<u8>);

impl ByteMem for Ram {
    fn read_bytes(&mut self, addr: u64, buf: &mut [u8]) -> Result<(), helm_core::MemFault> {
        let a = addr as usize;
        buf.copy_from_slice(&self.0[a..a + buf.len()]);
        Ok(())
    }

    fn write_bytes(&mut self, addr: u64, data: &[u8]) -> Result<(), helm_core::MemFault> {
        let a = addr as usize;
        self.0[a..a + data.len()].copy_from_slice(data);
        Ok(())
    }
}

#[test]
fn device_exposes_type_9_and_the_mount_tag_in_config_space() {
    let share = Share::new();
    let dev = Virtio9p::new(&share.root(), "hostshare", false).unwrap();
    assert_eq!(dev.device_type(), 9);
    assert_ne!(dev.device_features() & VIRTIO_9P_F_MOUNT_TAG, 0);
    let mut cfg = Vec::new();
    for off in (0..12).step_by(4) {
        cfg.extend_from_slice(&dev.read_config(off).to_le_bytes());
    }
    assert_eq!(u16::from_le_bytes([cfg[0], cfg[1]]), 9);
    assert_eq!(&cfg[2..11], b"hostshare");
    assert!(Virtio9p::new(&share.root(), "", false).is_err());
    assert!(Virtio9p::new(&share.root(), "has space", false).is_err());
    assert!(Virtio9p::new(&share.root().join("missing"), "t", false).is_err());
}

#[test]
fn a_request_through_the_virtqueue_gets_a_reply() {
    let share = Share::new();
    let mut dev = Virtio9p::new(&share.root(), "t", false).unwrap();
    let mut ram = Ram(vec![0; 0x10000]);
    let (desc, avail, used) = (0x1000u64, 0x2000u64, 0x3000u64);
    let (req_at, rep_at) = (0x4000u64, 0x5000u64);

    // Tversion(msize=8192, "9P2000.L") in a readable buffer, reply buffer
    // split across two writable descriptors.
    let mut w = Writer::new(msg::TVERSION, 0xFFFF);
    w.u32(8192).string(b"9P2000.L");
    let req = w.finish();
    ram.write_bytes(req_at, &req).unwrap();
    let put_desc = |ram: &mut Ram, i: u64, addr: u64, len: u32, flags: u16, next: u16| {
        let at = desc + i * 16;
        ram.write_bytes(at, &addr.to_le_bytes()).unwrap();
        ram.write_bytes(at + 8, &len.to_le_bytes()).unwrap();
        ram.write_bytes(at + 12, &flags.to_le_bytes()).unwrap();
        ram.write_bytes(at + 14, &next.to_le_bytes()).unwrap();
    };
    const NEXT: u16 = 1;
    const WRITE: u16 = 2;
    put_desc(&mut ram, 0, req_at, req.len() as u32, NEXT, 1);
    put_desc(&mut ram, 1, rep_at, 8, NEXT | WRITE, 2);
    put_desc(&mut ram, 2, rep_at + 8, 64, WRITE, 0);
    // avail: flags=0, idx=1, ring[0]=0
    ram.write_bytes(avail, &[0, 0, 1, 0, 0, 0]).unwrap();

    let mut queues = vec![VirtQueue::new(8, desc, avail, used)];
    dev.queue_notify(0, None);
    let ev = dev.process_pending(&mut ram, &mut queues);
    assert!(!ev.failed);

    // used: idx == 1, elem { id 0, len = reply length }
    let mut used_hdr = [0u8; 12];
    ram.read_bytes(used, &mut used_hdr).unwrap();
    assert_eq!(u16::from_le_bytes([used_hdr[2], used_hdr[3]]), 1);
    let id = u32::from_le_bytes(used_hdr[4..8].try_into().unwrap());
    let len = u32::from_le_bytes(used_hdr[8..12].try_into().unwrap());
    assert_eq!(id, 0);
    let mut reply = vec![0u8; len as usize];
    ram.read_bytes(rep_at, &mut reply).unwrap();
    assert_eq!(u32::from_le_bytes(reply[..4].try_into().unwrap()), len);
    assert_eq!(reply[4], msg::TVERSION + 1);
    let mut r = Reader::new(&reply[7..]);
    assert_eq!(r.u32().unwrap(), 8192);
    assert_eq!(r.string().unwrap(), "9P2000.L");
}
