//! 9P2000.L wire format: little-endian integers, `u16`-length strings, qids.
//!
//! Every message is `size[4] type[1] tag[2] body`. [`Reader`] decodes a
//! request body without ever panicking on guest-controlled input: a short or
//! malformed message yields [`WireError`], which the server answers with
//! `Rlerror(EPROTO)` / `EINVAL`. [`Writer`] builds a reply and patches `size`
//! when finished.

/// Message type numbers used by Linux `v9fs` with `version=9p2000.L`.
pub mod msg {
    /// Error reply carrying a Linux errno.
    pub const RLERROR: u8 = 7;
    /// File-system statistics.
    pub const TSTATFS: u8 = 8;
    /// Open a walked fid.
    pub const TLOPEN: u8 = 12;
    /// Create and open a regular file.
    pub const TLCREATE: u8 = 14;
    /// Create a symbolic link.
    pub const TSYMLINK: u8 = 16;
    /// Create a device node or FIFO.
    pub const TMKNOD: u8 = 18;
    /// Rename a fid (legacy form of `Trenameat`).
    pub const TRENAME: u8 = 20;
    /// Read a symbolic link's target.
    pub const TREADLINK: u8 = 22;
    /// Get attributes.
    pub const TGETATTR: u8 = 24;
    /// Set attributes.
    pub const TSETATTR: u8 = 26;
    /// Walk to an extended attribute.
    pub const TXATTRWALK: u8 = 30;
    /// Create an extended attribute.
    pub const TXATTRCREATE: u8 = 32;
    /// Read directory entries.
    pub const TREADDIR: u8 = 40;
    /// Flush file data to stable storage.
    pub const TFSYNC: u8 = 50;
    /// Acquire or release a POSIX lock.
    pub const TLOCK: u8 = 52;
    /// Test for a POSIX lock.
    pub const TGETLOCK: u8 = 54;
    /// Create a hard link.
    pub const TLINK: u8 = 70;
    /// Create a directory.
    pub const TMKDIR: u8 = 72;
    /// Rename relative to two directory fids.
    pub const TRENAMEAT: u8 = 74;
    /// Remove relative to a directory fid.
    pub const TUNLINKAT: u8 = 76;
    /// Negotiate protocol version and message size.
    pub const TVERSION: u8 = 100;
    /// Authenticate (unsupported: no authentication is needed).
    pub const TAUTH: u8 = 102;
    /// Attach to the share root.
    pub const TATTACH: u8 = 104;
    /// Abort an outstanding request.
    pub const TFLUSH: u8 = 108;
    /// Walk a path from a fid.
    pub const TWALK: u8 = 110;
    /// Read from an open fid.
    pub const TREAD: u8 = 116;
    /// Write to an open fid.
    pub const TWRITE: u8 = 118;
    /// Forget a fid.
    pub const TCLUNK: u8 = 120;
    /// Remove the file a fid names, then forget the fid.
    pub const TREMOVE: u8 = 122;
}

/// Size of the `size[4] type[1] tag[2]` header.
pub const HEADER_LEN: usize = 7;
/// Size of an encoded qid.
pub const QID_LEN: usize = 13;

/// Qid type: directory.
pub const QT_DIR: u8 = 0x80;
/// Qid type: symbolic link.
pub const QT_SYMLINK: u8 = 0x02;
/// Qid type: plain file.
pub const QT_FILE: u8 = 0x00;

/// A 9P qid: the server's unique identity for a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Qid {
    /// [`QT_DIR`], [`QT_SYMLINK`] or [`QT_FILE`].
    pub ty: u8,
    /// Version; always 0 here (no server-side caching contract).
    pub version: u32,
    /// Unique path: the host inode number.
    pub path: u64,
}

/// A malformed or truncated request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WireError;

/// Cursor over a request body.
pub struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    /// Read from `buf`, starting at its first byte.
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        let end = self.pos.checked_add(n).ok_or(WireError)?;
        let s = self.buf.get(self.pos..end).ok_or(WireError)?;
        self.pos = end;
        Ok(s)
    }

    /// One byte.
    pub fn u8(&mut self) -> Result<u8, WireError> {
        Ok(self.take(1)?[0])
    }

    /// Little-endian `u16`.
    pub fn u16(&mut self) -> Result<u16, WireError> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    /// Little-endian `u32`.
    pub fn u32(&mut self) -> Result<u32, WireError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// Little-endian `u64`.
    pub fn u64(&mut self) -> Result<u64, WireError> {
        let b = self.take(8)?;
        let mut a = [0u8; 8];
        a.copy_from_slice(b);
        Ok(u64::from_le_bytes(a))
    }

    /// A `len[2] bytes` string, which must be UTF-8 free of NUL bytes.
    pub fn string(&mut self) -> Result<String, WireError> {
        let len = self.u16()? as usize;
        let bytes = self.take(len)?;
        if bytes.contains(&0) {
            return Err(WireError);
        }
        String::from_utf8(bytes.to_vec()).map_err(|_| WireError)
    }

    /// `n` raw bytes.
    pub fn bytes(&mut self, n: usize) -> Result<&'a [u8], WireError> {
        self.take(n)
    }
}

/// Reply builder. [`Writer::finish`] patches the leading `size` field.
pub struct Writer {
    buf: Vec<u8>,
}

impl Writer {
    /// Start a reply of message type `ty` for request `tag`.
    pub fn new(ty: u8, tag: u16) -> Self {
        let mut buf = Vec::with_capacity(64);
        buf.extend_from_slice(&[0, 0, 0, 0, ty]);
        buf.extend_from_slice(&tag.to_le_bytes());
        Self { buf }
    }

    /// Append one byte.
    pub fn u8(&mut self, v: u8) -> &mut Self {
        self.buf.push(v);
        self
    }

    /// Append a little-endian `u16`.
    pub fn u16(&mut self, v: u16) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Append a little-endian `u32`.
    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Append a little-endian `u64`.
    pub fn u64(&mut self, v: u64) -> &mut Self {
        self.buf.extend_from_slice(&v.to_le_bytes());
        self
    }

    /// Append a `len[2] bytes` string (truncated to `u16::MAX` bytes).
    pub fn string(&mut self, s: &[u8]) -> &mut Self {
        let len = s.len().min(u16::MAX as usize);
        self.u16(len as u16);
        self.buf.extend_from_slice(&s[..len]);
        self
    }

    /// Append raw bytes.
    pub fn bytes(&mut self, b: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(b);
        self
    }

    /// Append a qid.
    pub fn qid(&mut self, q: Qid) -> &mut Self {
        self.u8(q.ty).u32(q.version).u64(q.path)
    }

    /// Bytes written so far, header included.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether only the header has been written (never true in practice).
    pub fn is_empty(&self) -> bool {
        self.buf.len() <= HEADER_LEN
    }

    /// Patch `size` and return the encoded message.
    pub fn finish(mut self) -> Vec<u8> {
        let len = self.buf.len() as u32;
        self.buf[..4].copy_from_slice(&len.to_le_bytes());
        self.buf
    }
}

/// Encode `Rlerror(ecode)` for request `tag`.
pub fn rlerror(tag: u16, ecode: u32) -> Vec<u8> {
    let mut w = Writer::new(msg::RLERROR, tag);
    w.u32(ecode);
    w.finish()
}
