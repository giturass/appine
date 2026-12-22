//! Wayland binary wire protocol codec.
//!
//! Each Wayland message starts with an 8-byte header:
//! - `object_id: u32` (host endianness; ARM64/x86_64 little-endian)
//! - `size_and_opcode: u32` (`size = word >> 16`, `opcode = word & 0xffff`)
//!
//! `size` includes the 8-byte header and must be a multiple of 4. Arguments are 32-bit aligned;
//! `string` and `array` payloads are padded with zero bytes to the next 4-byte boundary.
//! File descriptors travel out-of-band in `SCM_RIGHTS` order (`HostFd` queue).

use std::collections::VecDeque;
use std::fmt;

use appine_kernel::display::HostFd;

/// Size of the fixed Wayland message header in bytes.
pub const HEADER_SIZE: usize = 8;

/// Maximum wire message size accepted from a client (matches libwayland's 4096-byte ring limit
/// with generous headroom for long titles/strings while rejecting abusive payloads).
pub const MAX_MESSAGE_SIZE: usize = 65_532;

/// Wayland signed 24.8 fixed-point value (`wl_fixed_t`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Fixed(pub i32);

impl Fixed {
    pub const ZERO: Self = Self(0);

    pub fn from_i32(v: i32) -> Self {
        Self(v.saturating_mul(256))
    }

    pub fn from_f64(v: f64) -> Self {
        let scaled = (v * 256.0).round();
        let clamped = scaled.clamp(i32::MIN as f64, i32::MAX as f64);
        Self(clamped as i32)
    }

    pub fn to_f64(self) -> f64 {
        self.0 as f64 / 256.0
    }

    pub fn to_i32_trunc(self) -> i32 {
        self.0 / 256
    }

    pub fn raw(self) -> i32 {
        self.0
    }
}

/// Wire framing or argument decoding error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WireError {
    MalformedHeader { size: usize },
    InvalidAlignment { size: usize },
    UnexpectedEof,
    TrailingBytes { remaining: usize },
    MissingFd,
    InvalidString,
    ZeroNewId,
}

impl fmt::Display for WireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MalformedHeader { size } => write!(f, "invalid message size {size}"),
            Self::InvalidAlignment { size } => write!(f, "unaligned message size {size}"),
            Self::UnexpectedEof => write!(f, "unexpected end of message payload"),
            Self::TrailingBytes { remaining } => {
                write!(f, "message had {remaining} trailing bytes")
            }
            Self::MissingFd => write!(f, "missing ancillary file descriptor"),
            Self::InvalidString => write!(f, "invalid UTF-8 or non-NUL-terminated string"),
            Self::ZeroNewId => write!(f, "new_id argument must be non-zero"),
        }
    }
}

/// Decoded header of a complete Wayland wire message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MessageHeader {
    pub object_id: u32,
    pub opcode: u16,
    pub size: usize,
}

/// Peeks the header of the next message in a byte stream, returning `Ok(None)` if fewer than
/// `HEADER_SIZE` bytes or fewer than `size` bytes are currently buffered.
pub fn peek_message(buf: &[u8]) -> Result<Option<MessageHeader>, WireError> {
    if buf.len() < HEADER_SIZE {
        return Ok(None);
    }
    let object_id = u32::from_ne_bytes(buf[0..4].try_into().unwrap());
    let word = u32::from_ne_bytes(buf[4..8].try_into().unwrap());
    let size = (word >> 16) as usize;
    let opcode = (word & 0xffff) as u16;

    if !(HEADER_SIZE..=MAX_MESSAGE_SIZE).contains(&size) {
        return Err(WireError::MalformedHeader { size });
    }
    if !size.is_multiple_of(4) {
        return Err(WireError::InvalidAlignment { size });
    }
    if buf.len() < size {
        return Ok(None);
    }
    Ok(Some(MessageHeader {
        object_id,
        opcode,
        size,
    }))
}

/// Decoder for arguments following a Wayland message header.
pub struct WireDecoder<'a> {
    payload: &'a [u8],
    offset: usize,
    fds: &'a mut VecDeque<HostFd>,
}

impl<'a> WireDecoder<'a> {
    pub fn new(payload: &'a [u8], fds: &'a mut VecDeque<HostFd>) -> Self {
        Self {
            payload,
            offset: 0,
            fds,
        }
    }

    pub fn remaining(&self) -> usize {
        self.payload.len().saturating_sub(self.offset)
    }

    pub fn u32(&mut self) -> Result<u32, WireError> {
        if self.remaining() < 4 {
            return Err(WireError::UnexpectedEof);
        }
        let v = u32::from_ne_bytes(
            self.payload[self.offset..self.offset + 4]
                .try_into()
                .unwrap(),
        );
        self.offset += 4;
        Ok(v)
    }

    pub fn i32(&mut self) -> Result<i32, WireError> {
        self.u32().map(|v| v as i32)
    }

    pub fn fixed(&mut self) -> Result<Fixed, WireError> {
        self.i32().map(Fixed)
    }

    pub fn object(&mut self) -> Result<u32, WireError> {
        self.u32()
    }

    pub fn new_id(&mut self) -> Result<u32, WireError> {
        let id = self.u32()?;
        if id == 0 {
            return Err(WireError::ZeroNewId);
        }
        Ok(id)
    }

    /// Reads a Wayland string. Length 0 decodes to `Ok(None)` (null string).
    pub fn opt_string(&mut self) -> Result<Option<String>, WireError> {
        let len = self.u32()? as usize;
        if len == 0 {
            return Ok(None);
        }
        let padded = align4(len);
        if self.remaining() < padded {
            return Err(WireError::UnexpectedEof);
        }
        let raw = &self.payload[self.offset..self.offset + len];
        self.offset += padded;
        if *raw.last().unwrap() != 0 {
            return Err(WireError::InvalidString);
        }
        let text = std::str::from_utf8(&raw[..len - 1]).map_err(|_| WireError::InvalidString)?;
        Ok(Some(text.to_owned()))
    }

    /// Reads a non-null Wayland string.
    pub fn string(&mut self) -> Result<String, WireError> {
        self.opt_string()?.ok_or(WireError::InvalidString)
    }

    /// Reads a Wayland byte array.
    pub fn array(&mut self) -> Result<&'a [u8], WireError> {
        let len = self.u32()? as usize;
        let padded = align4(len);
        if self.remaining() < padded {
            return Err(WireError::UnexpectedEof);
        }
        let data = &self.payload[self.offset..self.offset + len];
        self.offset += padded;
        Ok(data)
    }

    /// Pops the next ancillary `HostFd` associated with this client stream.
    pub fn fd(&mut self) -> Result<HostFd, WireError> {
        self.fds.pop_front().ok_or(WireError::MissingFd)
    }

    /// Ensures no unparsed bytes remain in the message payload.
    pub fn finish(self) -> Result<(), WireError> {
        let rem = self.remaining();
        if rem != 0 {
            return Err(WireError::TrailingBytes { remaining: rem });
        }
        Ok(())
    }
}

/// Builder for a single outgoing Wayland message (bytes + ancillary fds).
pub struct WireEncoder {
    buf: Vec<u8>,
    fds: Vec<HostFd>,
    opcode: u16,
}

impl WireEncoder {
    pub fn new(object_id: u32, opcode: u16) -> Self {
        let mut buf = Vec::with_capacity(32);
        buf.extend_from_slice(&object_id.to_ne_bytes());
        buf.extend_from_slice(&0u32.to_ne_bytes());
        Self {
            buf,
            fds: Vec::new(),
            opcode,
        }
    }

    pub fn u32(&mut self, v: u32) -> &mut Self {
        self.buf.extend_from_slice(&v.to_ne_bytes());
        self
    }

    pub fn i32(&mut self, v: i32) -> &mut Self {
        self.u32(v as u32)
    }

    pub fn fixed(&mut self, v: Fixed) -> &mut Self {
        self.i32(v.raw())
    }

    pub fn string(&mut self, s: &str) -> &mut Self {
        let len = s.len() + 1;
        self.u32(len as u32);
        self.buf.extend_from_slice(s.as_bytes());
        self.buf.push(0);
        let pad = align4(len) - len;
        self.buf.resize(self.buf.len() + pad, 0);
        self
    }

    pub fn opt_string(&mut self, s: Option<&str>) -> &mut Self {
        match s {
            Some(text) => self.string(text),
            None => self.u32(0),
        }
    }

    pub fn array(&mut self, data: &[u8]) -> &mut Self {
        let len = data.len();
        self.u32(len as u32);
        self.buf.extend_from_slice(data);
        let pad = align4(len) - len;
        self.buf.resize(self.buf.len() + pad, 0);
        self
    }

    pub fn u32_array(&mut self, items: &[u32]) -> &mut Self {
        let byte_len = items.len() * 4;
        self.u32(byte_len as u32);
        for &item in items {
            self.u32(item);
        }
        self
    }

    pub fn fd(&mut self, fd: HostFd) -> &mut Self {
        self.fds.push(fd);
        self
    }

    pub fn finish(mut self) -> (Vec<u8>, Vec<HostFd>) {
        debug_assert!(self.buf.len() >= HEADER_SIZE);
        debug_assert!(self.buf.len() <= u16::MAX as usize);
        debug_assert_eq!(self.buf.len() % 4, 0);
        let size = self.buf.len() as u32;
        let word = (size << 16) | (self.opcode as u32);
        self.buf[4..8].copy_from_slice(&word.to_ne_bytes());
        (self.buf, self.fds)
    }
}

#[inline]
pub const fn align4(len: usize) -> usize {
    (len + 3) & !3
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encode_decode_roundtrip() {
        let mut enc = WireEncoder::new(42, 7);
        enc.u32(100)
            .i32(-5)
            .fixed(Fixed::from_f64(12.5))
            .string("hello")
            .opt_string(None)
            .u32_array(&[1, 4]);
        let (bytes, fds) = enc.finish();
        assert!(fds.is_empty());

        let hdr = peek_message(&bytes).unwrap().unwrap();
        assert_eq!(hdr.object_id, 42);
        assert_eq!(hdr.opcode, 7);
        assert_eq!(hdr.size, bytes.len());

        let mut q = VecDeque::new();
        let mut dec = WireDecoder::new(&bytes[HEADER_SIZE..hdr.size], &mut q);
        assert_eq!(dec.u32().unwrap(), 100);
        assert_eq!(dec.i32().unwrap(), -5);
        assert_eq!(dec.fixed().unwrap(), Fixed::from_f64(12.5));
        assert_eq!(dec.string().unwrap(), "hello");
        assert_eq!(dec.opt_string().unwrap(), None);
        let arr = dec.array().unwrap();
        assert_eq!(arr.len(), 8);
        assert_eq!(u32::from_ne_bytes(arr[0..4].try_into().unwrap()), 1);
        assert_eq!(u32::from_ne_bytes(arr[4..8].try_into().unwrap()), 4);
        dec.finish().unwrap();
    }

    #[test]
    fn reject_malformed_headers() {
        // Size < 8
        let mut bad = [0u8; 8];
        bad[4..8].copy_from_slice(&(4u32 << 16).to_ne_bytes());
        assert!(matches!(
            peek_message(&bad),
            Err(WireError::MalformedHeader { size: 4 })
        ));

        // Unaligned size 10
        bad[4..8].copy_from_slice(&(10u32 << 16).to_ne_bytes());
        assert!(matches!(
            peek_message(&bad),
            Err(WireError::InvalidAlignment { size: 10 })
        ));
    }
}
