//! `persistx` — Zero-dependency synchronous atomic persistence for a single typed value.
//!
//! By default (`default = []`), `persistx` has **zero external dependencies**—built purely on the
//! Rust standard library and direct OS interfaces. It provides:
//! - Atomic byte persistence ([`Persist::load_bytes`], [`Persist::save_bytes`])
//! - A lightweight, self-contained binary codec ([`PersistCodec`], [`Encoder`], [`Decoder`])
//! - Optional `serde` + `postcard` support behind the additive `postcard` Cargo feature
//!   (`Persist::load_postcard`, `Persist::save_postcard`)
//!
//! ## Storage location
//! When constructed with [`Persist::new`], the file path is resolved using the first available of:
//! 1. `XDG_CONFIG_HOME/<folder>/<file>`
//! 2. `HOME/.config/<folder>/<file>`
//! 3. `APPDATA\<folder>\<file>` (Windows)
//! 4. `./<file>` (fallback to current working directory)
//!
//! You can also target an explicit path directly with [`Persist::from_path`].
//!
//! ## Atomicity & integrity
//! `save()` and `save_bytes()` write to a unique temporary file in the same directory, flush,
//! best-effort sync to disk, and atomically rename/replace into place to avoid partial or
//! corrupted files if the process crashes mid-write:
//! - **Unix**: creates the temp file with `0o600` permissions, calls `std::fs::rename`, and
//!   best-effort syncs the parent directory.
//! - **Windows**: calls `MoveFileExW(MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH)` via
//!   `kernel32.dll`.
//!
//! If multiple writers save concurrently, the final rename wins ("last write wins"). If you need
//! cross-process locking, use an external lock.
//!
//! ## Security
//! `persistx` does *not* encrypt data. If confidentiality is required, encrypt the bytes before
//! saving or wrap your value in an encrypted container.
//!
//! ## Example (zero-dependency core)
//! ```no_run
//! use persistx::{CodecError, Decoder, Encoder, Persist, PersistCodec, PersistError};
//!
//! #[derive(Debug, Default, PartialEq, Eq)]
//! struct State {
//!     count: u64,
//! }
//!
//! impl PersistCodec for State {
//!     fn encode(&self, encoder: &mut Encoder) {
//!         encoder.write(&self.count);
//!     }
//!
//!     fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
//!         Ok(Self {
//!             count: decoder.read()?,
//!         })
//!     }
//! }
//!
//! fn main() -> Result<(), PersistError> {
//!     let store = Persist::<State>::new("my_app", "state.bin");
//!     let mut state = store.load()?;
//!     state.count += 1;
//!     store.save(&state)?;
//!     Ok(())
//! }
//! ```

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::hash::{BuildHasher, Hash};
use std::io::Write;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// Errors produced by the built-in binary [`Encoder`] and [`Decoder`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    /// Input ended before the expected value was fully decoded.
    UnexpectedEof,
    /// Unconsumed trailing bytes remained after decoding a root value.
    TrailingBytes(usize),
    /// A string field did not contain valid UTF-8.
    InvalidUtf8,
    /// A tagged value (such as `Option`) had an unrecognized discriminant byte.
    InvalidTag(u8),
    /// A varint exceeded the 64-bit unsigned integer range.
    VarintOverflow,
    /// A length prefix declared more bytes than remain in the input buffer.
    LengthExceedsInput {
        /// Byte or element length declared in the stream.
        declared: usize,
        /// Remaining bytes available in the input slice.
        remaining: usize,
    },
    /// A decoded `u32` was not a valid Unicode scalar value (`char`).
    InvalidChar(u32),
    /// Custom decoding error from a user [`PersistCodec`] implementation.
    Message(String),
}

impl fmt::Display for CodecError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnexpectedEof => f.write_str("unexpected end of input"),
            Self::TrailingBytes(n) => write!(f, "{n} trailing byte(s) after decoded value"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
            Self::InvalidTag(tag) => write!(f, "invalid discriminant tag: {tag:#04x}"),
            Self::VarintOverflow => f.write_str("varint overflowed u64"),
            Self::LengthExceedsInput { declared, remaining } => write!(
                f,
                "declared length ({declared}) exceeds remaining input ({remaining} bytes)"
            ),
            Self::InvalidChar(code) => write!(f, "invalid Unicode scalar value: {code:#x}"),
            Self::Message(msg) => f.write_str(msg),
        }
    }
}

impl Error for CodecError {}

/// Errors produced by persistence operations.
#[derive(Debug)]
pub enum PersistError {
    /// Filesystem I/O error (read, write, directory creation, rename/replace, or permissions).
    Io(std::io::Error),
    /// Built-in binary codec error.
    Codec(CodecError),
    /// Serialization or deserialization error from `postcard` (requires the `postcard` feature).
    #[cfg(feature = "postcard")]
    Postcard(postcard::Error),
}

impl fmt::Display for PersistError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "I/O error: {error}"),
            Self::Codec(error) => write!(f, "codec error: {error}"),
            #[cfg(feature = "postcard")]
            Self::Postcard(error) => write!(f, "postcard error: {error}"),
        }
    }
}

impl Error for PersistError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Codec(error) => Some(error),
            #[cfg(feature = "postcard")]
            Self::Postcard(error) => Some(error),
        }
    }
}

impl From<std::io::Error> for PersistError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<CodecError> for PersistError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

#[cfg(feature = "postcard")]
impl From<postcard::Error> for PersistError {
    fn from(error: postcard::Error) -> Self {
        Self::Postcard(error)
    }
}

/// Compact little-endian binary encoder for [`PersistCodec`].
#[derive(Debug, Clone, Default)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl Encoder {
    /// Create an empty encoder.
    #[must_use]
    pub fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Create an encoder with preallocated byte capacity.
    #[must_use]
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            buf: Vec::with_capacity(capacity),
        }
    }

    /// Consume the encoder and return the encoded byte buffer.
    #[must_use]
    pub fn into_bytes(self) -> Vec<u8> {
        self.buf
    }

    /// Borrow the encoded bytes written so far.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.buf
    }

    /// Write a single `u8`.
    pub fn write_u8(&mut self, value: u8) {
        self.buf.push(value);
    }

    /// Write a `u16` in little-endian byte order.
    pub fn write_u16(&mut self, value: u16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a `u32` in little-endian byte order.
    pub fn write_u32(&mut self, value: u32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a `u64` in little-endian byte order.
    pub fn write_u64(&mut self, value: u64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a `u128` in little-endian byte order.
    pub fn write_u128(&mut self, value: u128) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a single `i8`.
    pub fn write_i8(&mut self, value: i8) {
        self.buf.push(value as u8);
    }

    /// Write an `i16` in little-endian byte order.
    pub fn write_i16(&mut self, value: i16) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write an `i32` in little-endian byte order.
    pub fn write_i32(&mut self, value: i32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write an `i64` in little-endian byte order.
    pub fn write_i64(&mut self, value: i64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write an `i128` in little-endian byte order.
    pub fn write_i128(&mut self, value: i128) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write an `f32` in IEEE 754 little-endian byte order.
    pub fn write_f32(&mut self, value: f32) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write an `f64` in IEEE 754 little-endian byte order.
    pub fn write_f64(&mut self, value: f64) {
        self.buf.extend_from_slice(&value.to_le_bytes());
    }

    /// Write a `bool` (`0x00` for `false`, `0x01` for `true`).
    pub fn write_bool(&mut self, value: bool) {
        self.buf.push(u8::from(value));
    }

    /// Write a `u64` using unsigned LEB128 varint encoding.
    pub fn write_varuint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.buf.push(((value as u8) & 0x7f) | 0x80);
            value >>= 7;
        }
        self.buf.push(value as u8);
    }

    /// Write a container or slice length as a varint.
    pub fn write_len(&mut self, len: usize) {
        self.write_varuint(len as u64);
    }

    /// Write a length-prefixed byte slice.
    pub fn write_bytes(&mut self, bytes: &[u8]) {
        self.write_len(bytes.len());
        self.buf.extend_from_slice(bytes);
    }

    /// Write a length-prefixed UTF-8 string.
    pub fn write_str(&mut self, s: &str) {
        self.write_bytes(s.as_bytes());
    }

    /// Encode any [`PersistCodec`] value into this encoder.
    pub fn write<T: PersistCodec>(&mut self, value: &T) {
        value.encode(self);
    }
}

/// Bounds-checked binary decoder paired with [`Encoder`].
#[derive(Debug, Clone)]
pub struct Decoder<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> Decoder<'a> {
    /// Create a decoder over an input byte slice.
    #[must_use]
    pub fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, pos: 0 }
    }

    /// Number of unread bytes remaining in the input slice.
    #[must_use]
    pub fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.pos)
    }

    /// Verify that all input bytes have been consumed.
    pub fn finish(self) -> Result<(), CodecError> {
        let rem = self.remaining();
        if rem == 0 {
            Ok(())
        } else {
            Err(CodecError::TrailingBytes(rem))
        }
    }

    fn take_exact(&mut self, len: usize) -> Result<&'a [u8], CodecError> {
        let rem = self.remaining();
        if len > rem {
            return Err(CodecError::UnexpectedEof);
        }
        let end = self.pos + len;
        let slice = &self.bytes[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn take_array<const N: usize>(&mut self) -> Result<[u8; N], CodecError> {
        let slice = self.take_exact(N)?;
        let mut arr = [0u8; N];
        arr.copy_from_slice(slice);
        Ok(arr)
    }

    /// Read a single `u8`.
    pub fn read_u8(&mut self) -> Result<u8, CodecError> {
        let [b] = self.take_array::<1>()?;
        Ok(b)
    }

    /// Read a little-endian `u16`.
    pub fn read_u16(&mut self) -> Result<u16, CodecError> {
        Ok(u16::from_le_bytes(self.take_array::<2>()?))
    }

    /// Read a little-endian `u32`.
    pub fn read_u32(&mut self) -> Result<u32, CodecError> {
        Ok(u32::from_le_bytes(self.take_array::<4>()?))
    }

    /// Read a little-endian `u64`.
    pub fn read_u64(&mut self) -> Result<u64, CodecError> {
        Ok(u64::from_le_bytes(self.take_array::<8>()?))
    }

    /// Read a little-endian `u128`.
    pub fn read_u128(&mut self) -> Result<u128, CodecError> {
        Ok(u128::from_le_bytes(self.take_array::<16>()?))
    }

    /// Read a single `i8`.
    pub fn read_i8(&mut self) -> Result<i8, CodecError> {
        Ok(self.read_u8()? as i8)
    }

    /// Read a little-endian `i16`.
    pub fn read_i16(&mut self) -> Result<i16, CodecError> {
        Ok(i16::from_le_bytes(self.take_array::<2>()?))
    }

    /// Read a little-endian `i32`.
    pub fn read_i32(&mut self) -> Result<i32, CodecError> {
        Ok(i32::from_le_bytes(self.take_array::<4>()?))
    }

    /// Read a little-endian `i64`.
    pub fn read_i64(&mut self) -> Result<i64, CodecError> {
        Ok(i64::from_le_bytes(self.take_array::<8>()?))
    }

    /// Read a little-endian `i128`.
    pub fn read_i128(&mut self) -> Result<i128, CodecError> {
        Ok(i128::from_le_bytes(self.take_array::<16>()?))
    }

    /// Read an IEEE 754 little-endian `f32`.
    pub fn read_f32(&mut self) -> Result<f32, CodecError> {
        Ok(f32::from_le_bytes(self.take_array::<4>()?))
    }

    /// Read an IEEE 754 little-endian `f64`.
    pub fn read_f64(&mut self) -> Result<f64, CodecError> {
        Ok(f64::from_le_bytes(self.take_array::<8>()?))
    }

    /// Read a `bool` (`0x00` = `false`, `0x01` = `true`).
    pub fn read_bool(&mut self) -> Result<bool, CodecError> {
        match self.read_u8()? {
            0 => Ok(false),
            1 => Ok(true),
            other => Err(CodecError::InvalidTag(other)),
        }
    }

    /// Read an unsigned LEB128 varint as `u64`.
    pub fn read_varuint(&mut self) -> Result<u64, CodecError> {
        let mut out = 0u64;
        let mut shift = 0u32;

        for step in 0..10 {
            let byte = self.read_u8()?;
            // The 10th byte (shift == 63) can only contribute bit 0.
            if step == 9 && (byte & 0xfe) != 0 {
                return Err(CodecError::VarintOverflow);
            }
            out |= u64::from(byte & 0x7f) << shift;
            if (byte & 0x80) == 0 {
                return Ok(out);
            }
            shift += 7;
        }

        Err(CodecError::VarintOverflow)
    }

    /// Read a varint-encoded container or slice length.
    pub fn read_len(&mut self) -> Result<usize, CodecError> {
        let raw = self.read_varuint()?;
        usize::try_from(raw).map_err(|_| CodecError::VarintOverflow)
    }

    /// Read a length-prefixed byte slice.
    pub fn read_bytes(&mut self) -> Result<&'a [u8], CodecError> {
        let len = self.read_len()?;
        let rem = self.remaining();
        if len > rem {
            return Err(CodecError::LengthExceedsInput {
                declared: len,
                remaining: rem,
            });
        }
        self.take_exact(len)
    }

    /// Read a length-prefixed UTF-8 string slice.
    pub fn read_str(&mut self) -> Result<&'a str, CodecError> {
        let bytes = self.read_bytes()?;
        std::str::from_utf8(bytes).map_err(|_| CodecError::InvalidUtf8)
    }

    /// Decode any [`PersistCodec`] value from this decoder.
    pub fn read<T: PersistCodec>(&mut self) -> Result<T, CodecError> {
        T::decode(self)
    }
}

/// Zero-dependency binary serialization trait for [`Persist::load`] and [`Persist::save`].
pub trait PersistCodec: Sized {
    /// Encode `self` into `encoder`.
    fn encode(&self, encoder: &mut Encoder);

    /// Decode `Self` from `decoder`.
    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError>;
}

const PREALLOC_CAP: usize = 4096;

impl PersistCodec for () {
    fn encode(&self, _encoder: &mut Encoder) {}

    fn decode(_decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(())
    }
}

impl PersistCodec for bool {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_bool(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_bool()
    }
}

impl PersistCodec for u8 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u8(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_u8()
    }
}

impl PersistCodec for u16 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u16(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_u16()
    }
}

impl PersistCodec for u32 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u32(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_u32()
    }
}

impl PersistCodec for u64 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u64(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_u64()
    }
}

impl PersistCodec for u128 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u128(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_u128()
    }
}

impl PersistCodec for usize {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_len(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_len()
    }
}

impl PersistCodec for i8 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i8(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_i8()
    }
}

impl PersistCodec for i16 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i16(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_i16()
    }
}

impl PersistCodec for i32 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i32(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_i32()
    }
}

impl PersistCodec for i64 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i64(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_i64()
    }
}

impl PersistCodec for i128 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i128(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_i128()
    }
}

impl PersistCodec for isize {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_i64(*self as i64);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        let raw = decoder.read_i64()?;
        isize::try_from(raw).map_err(|_| CodecError::VarintOverflow)
    }
}

impl PersistCodec for f32 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_f32(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_f32()
    }
}

impl PersistCodec for f64 {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_f64(*self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        decoder.read_f64()
    }
}

impl PersistCodec for char {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_u32(*self as u32);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        let code = decoder.read_u32()?;
        char::from_u32(code).ok_or(CodecError::InvalidChar(code))
    }
}

impl PersistCodec for String {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_str(self);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok(decoder.read_str()?.to_owned())
    }
}

impl<T: PersistCodec> PersistCodec for Option<T> {
    fn encode(&self, encoder: &mut Encoder) {
        match self {
            None => encoder.write_u8(0),
            Some(value) => {
                encoder.write_u8(1);
                value.encode(encoder);
            }
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        match decoder.read_u8()? {
            0 => Ok(None),
            1 => Ok(Some(T::decode(decoder)?)),
            other => Err(CodecError::InvalidTag(other)),
        }
    }
}

impl<T: PersistCodec> PersistCodec for Vec<T> {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_len(self.len());
        for item in self {
            item.encode(encoder);
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        let len = decoder.read_len()?;
        let mut out = Vec::with_capacity(len.min(PREALLOC_CAP));
        for _ in 0..len {
            out.push(T::decode(decoder)?);
        }
        Ok(out)
    }
}

impl<K: PersistCodec + Ord, V: PersistCodec> PersistCodec for BTreeMap<K, V> {
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_len(self.len());
        for (k, v) in self {
            k.encode(encoder);
            v.encode(encoder);
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        let len = decoder.read_len()?;
        let mut out = BTreeMap::new();
        for _ in 0..len {
            let k = K::decode(decoder)?;
            let v = V::decode(decoder)?;
            out.insert(k, v);
        }
        Ok(out)
    }
}

impl<K, V, S> PersistCodec for HashMap<K, V, S>
where
    K: PersistCodec + Eq + Hash,
    V: PersistCodec,
    S: BuildHasher + Default,
{
    fn encode(&self, encoder: &mut Encoder) {
        encoder.write_len(self.len());
        for (k, v) in self {
            k.encode(encoder);
            v.encode(encoder);
        }
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        let len = decoder.read_len()?;
        let mut out = HashMap::with_capacity_and_hasher(len.min(PREALLOC_CAP), S::default());
        for _ in 0..len {
            let k = K::decode(decoder)?;
            let v = V::decode(decoder)?;
            out.insert(k, v);
        }
        Ok(out)
    }
}

impl<A: PersistCodec, B: PersistCodec> PersistCodec for (A, B) {
    fn encode(&self, encoder: &mut Encoder) {
        self.0.encode(encoder);
        self.1.encode(encoder);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok((A::decode(decoder)?, B::decode(decoder)?))
    }
}

impl<A: PersistCodec, B: PersistCodec, C: PersistCodec> PersistCodec for (A, B, C) {
    fn encode(&self, encoder: &mut Encoder) {
        self.0.encode(encoder);
        self.1.encode(encoder);
        self.2.encode(encoder);
    }

    fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
        Ok((
            A::decode(decoder)?,
            B::decode(decoder)?,
            C::decode(decoder)?,
        ))
    }
}

#[derive(Debug, Clone)]
enum StorageTarget {
    Config { folder: String, file: String },
    Explicit(PathBuf),
}

/// A typed synchronous persistence handle for a single value `T`.
///
/// A `Persist<T>` describes where the value is stored on disk. It does **not** hold `T` in memory.
#[derive(Debug, Clone)]
pub struct Persist<T> {
    target: StorageTarget,
    _ty: PhantomData<fn() -> T>,
}

impl<T> Persist<T> {
    /// Create a new persistence handle targeting `<config_dir>/<folder>/<file>`.
    ///
    /// The config directory is resolved dynamically by [`Persist::path`].
    #[must_use]
    pub fn new(folder: &str, file: &str) -> Self {
        Self {
            target: StorageTarget::Config {
                folder: folder.to_string(),
                file: file.to_string(),
            },
            _ty: PhantomData,
        }
    }

    /// Create a persistence handle targeting an explicit filesystem path.
    #[must_use]
    pub fn from_path(path: impl Into<PathBuf>) -> Self {
        Self {
            target: StorageTarget::Explicit(path.into()),
            _ty: PhantomData,
        }
    }

    /// Resolve the persistence file path.
    ///
    /// For [`Persist::new`], resolution order (first match wins):
    /// 1. `XDG_CONFIG_HOME/<folder>/<file>`
    /// 2. `HOME/.config/<folder>/<file>`
    /// 3. `APPDATA\<folder>\<file>` (Windows)
    /// 4. `./<file>` (fallback to current working directory)
    ///
    /// This function does not create directories; directory creation happens in [`Persist::save_bytes`].
    #[must_use]
    pub fn path(&self) -> PathBuf {
        match &self.target {
            StorageTarget::Explicit(path) => path.clone(),
            StorageTarget::Config { folder, file } => {
                if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
                    return PathBuf::from(dir).join(folder).join(file);
                }

                if let Some(home) = std::env::var_os("HOME") {
                    return PathBuf::from(home).join(".config").join(folder).join(file);
                }

                if let Some(appdata) = std::env::var_os("APPDATA") {
                    return PathBuf::from(appdata).join(folder).join(file);
                }

                PathBuf::from(file)
            }
        }
    }

    /// Check whether the persistence file currently exists.
    ///
    /// This checks filesystem metadata only; it does not validate that the contents are decodable.
    #[must_use]
    pub fn exists(&self) -> bool {
        fs::metadata(self.path()).is_ok()
    }

    /// Read raw bytes from disk, returning `Ok(None)` if the file does not exist.
    pub fn load_bytes(&self) -> Result<Option<Vec<u8>>, PersistError> {
        let path = self.path();
        match fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(PersistError::Io(e)),
        }
    }

    /// Read raw bytes from disk, failing with [`PersistError::Io`] if the file does not exist.
    pub fn load_bytes_required(&self) -> Result<Vec<u8>, PersistError> {
        let path = self.path();
        Ok(fs::read(&path)?)
    }

    /// Atomically write raw `bytes` to disk using a temporary file and rename/replace.
    pub fn save_bytes(&self, bytes: &[u8]) -> Result<(), PersistError> {
        let path = self.path();

        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let tmp_path = tmp_path_for(&path);
        let mut guard = TempFileGuard::new(tmp_path.clone());

        let mut options = OpenOptions::new();
        options.write(true).create_new(true);

        // Set restrictive permissions atomically at creation time on Unix.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }

        let mut file = options.open(&tmp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        // Best-effort durability flush before rename.
        let _ = file.sync_all();
        drop(file);

        #[cfg(windows)]
        {
            windows_atomic_replace(&tmp_path, &path)?;
            guard.disarm();
        }

        #[cfg(not(windows))]
        {
            fs::rename(&tmp_path, &path)?;
            guard.disarm();

            // Best-effort durability: sync the parent directory so the rename survives power loss.
            #[cfg(unix)]
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
                && let Ok(dir) = fs::File::open(parent)
            {
                let _ = dir.sync_all();
            }
        }

        Ok(())
    }
}

impl<T: PersistCodec> Persist<T> {
    /// Load and decode `T` from disk using [`PersistCodec`], failing if the file is missing.
    pub fn load_required(&self) -> Result<T, PersistError> {
        let bytes = self.load_bytes_required()?;
        let mut decoder = Decoder::new(&bytes);
        let value = T::decode(&mut decoder)?;
        decoder.finish()?;
        Ok(value)
    }

    /// Encode `value` with [`PersistCodec`] and atomically save it to disk.
    pub fn save(&self, value: &T) -> Result<(), PersistError> {
        let mut encoder = Encoder::new();
        value.encode(&mut encoder);
        self.save_bytes(encoder.as_bytes())
    }
}

impl<T: PersistCodec + Default> Persist<T> {
    /// Load and decode `T` from disk using [`PersistCodec`], returning `T::default()` if missing.
    pub fn load(&self) -> Result<T, PersistError> {
        match self.load_bytes()? {
            None => Ok(T::default()),
            Some(bytes) => {
                let mut decoder = Decoder::new(&bytes);
                let value = T::decode(&mut decoder)?;
                decoder.finish()?;
                Ok(value)
            }
        }
    }
}

#[cfg(feature = "postcard")]
impl<T: serde::Serialize> Persist<T> {
    /// Serialize `value` with `postcard` and atomically save it to disk.
    ///
    /// Requires the `postcard` feature.
    ///
    /// ```no_run
    /// use persistx::{Persist, PersistError};
    /// use serde::{Deserialize, Serialize};
    ///
    /// #[derive(Default, Serialize, Deserialize)]
    /// struct State {
    ///     count: u64,
    /// }
    ///
    /// fn main() -> Result<(), PersistError> {
    ///     let store = Persist::<State>::new("my_app", "state.pcard");
    ///     let mut state = store.load_postcard()?;
    ///     state.count += 1;
    ///     store.save_postcard(&state)?;
    ///     Ok(())
    /// }
    /// ```
    pub fn save_postcard(&self, value: &T) -> Result<(), PersistError> {
        let bytes = postcard::to_allocvec(value)?;
        self.save_bytes(&bytes)
    }
}

#[cfg(feature = "postcard")]
impl<T: serde::de::DeserializeOwned> Persist<T> {
    /// Load and deserialize `T` from disk using `postcard`, failing if the file is missing.
    ///
    /// Requires the `postcard` feature.
    pub fn load_postcard_required(&self) -> Result<T, PersistError> {
        let bytes = self.load_bytes_required()?;
        Ok(postcard::from_bytes::<T>(&bytes)?)
    }
}

#[cfg(feature = "postcard")]
impl<T: serde::de::DeserializeOwned + Default> Persist<T> {
    /// Load and deserialize `T` from disk using `postcard`, returning `T::default()` if missing.
    ///
    /// Requires the `postcard` feature.
    pub fn load_postcard(&self) -> Result<T, PersistError> {
        match self.load_bytes()? {
            None => Ok(T::default()),
            Some(bytes) => Ok(postcard::from_bytes::<T>(&bytes)?),
        }
    }
}

/// Removes an orphaned temporary file if `save_bytes` exits early due to an error.
struct TempFileGuard {
    path: PathBuf,
    active: bool,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, active: true }
    }

    fn disarm(&mut self) {
        self.active = false;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if self.active {
            let _ = fs::remove_file(&self.path);
        }
    }
}

static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Build a unique temp path next to the destination file (`<file>.tmp.<pid>.<nanos>.<seq>`).
fn tmp_path_for(dest: &Path) -> PathBuf {
    let base = dest
        .file_name()
        .map(|x| x.to_string_lossy().to_string())
        .unwrap_or_else(|| "persist".to_string());

    let pid = std::process::id();
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);

    let tmp_name = format!("{base}.tmp.{pid}.{nanos}.{seq}");

    match dest.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
        _ => PathBuf::from(tmp_name),
    }
}

#[cfg(windows)]
mod win32_fs {
    pub(super) const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
    pub(super) const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        pub(super) fn MoveFileExW(
            lp_existing_file_name: *const u16,
            lp_new_file_name: *const u16,
            dw_flags: u32,
        ) -> i32;
    }
}

/// Atomically replace `dst` with `src` on Windows using `MoveFileExW` via `kernel32.dll`.
///
/// Uses `MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`.
#[cfg(windows)]
fn windows_atomic_replace(src: &Path, dst: &Path) -> Result<(), PersistError> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    fn to_wide_nul(path: &Path) -> std::io::Result<Vec<u16>> {
        let mut wide = Vec::new();
        for unit in OsStr::new(path).encode_wide() {
            if unit == 0 {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "path contains interior NUL byte",
                ));
            }
            wide.push(unit);
        }
        wide.push(0);
        Ok(wide)
    }

    let src_w = to_wide_nul(src)?;
    let dst_w = to_wide_nul(dst)?;

    // SAFETY: `src_w` and `dst_w` are valid NUL-terminated UTF-16 strings that outlive the call.
    let ok = unsafe {
        win32_fs::MoveFileExW(
            src_w.as_ptr(),
            dst_w.as_ptr(),
            win32_fs::MOVEFILE_REPLACE_EXISTING | win32_fs::MOVEFILE_WRITE_THROUGH,
        )
    };

    if ok == 0 {
        return Err(PersistError::Io(std::io::Error::last_os_error()));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDirGuard {
        path: PathBuf,
    }

    impl TestDirGuard {
        fn new(name: &str) -> Self {
            let pid = std::process::id();
            let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!("persistx_test_{name}_{pid}_{seq}"));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).unwrap();
            Self { path }
        }
    }

    impl Drop for TestDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Debug, Default, Clone, PartialEq)]
    struct SampleState {
        flag: bool,
        count: u64,
        delta: i32,
        ratio: f64,
        label: String,
        tags: Vec<String>,
        note: Option<String>,
        scores: BTreeMap<String, u32>,
    }

    impl PersistCodec for SampleState {
        fn encode(&self, encoder: &mut Encoder) {
            encoder.write(&self.flag);
            encoder.write(&self.count);
            encoder.write(&self.delta);
            encoder.write(&self.ratio);
            encoder.write(&self.label);
            encoder.write(&self.tags);
            encoder.write(&self.note);
            encoder.write(&self.scores);
        }

        fn decode(decoder: &mut Decoder<'_>) -> Result<Self, CodecError> {
            Ok(Self {
                flag: decoder.read()?,
                count: decoder.read()?,
                delta: decoder.read()?,
                ratio: decoder.read()?,
                label: decoder.read()?,
                tags: decoder.read()?,
                note: decoder.read()?,
                scores: decoder.read()?,
            })
        }
    }

    #[test]
    fn error_types_implement_standard_traits() {
        fn assert_std_error<T: Error + Send + Sync + 'static>() {}
        assert_std_error::<CodecError>();
        assert_std_error::<PersistError>();

        let io_err = PersistError::from(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "missing",
        ));
        assert!(io_err.source().is_some());
        assert!(io_err.to_string().contains("I/O error"));

        let codec_err = PersistError::from(CodecError::UnexpectedEof);
        assert!(codec_err.source().is_some());
        assert!(codec_err.to_string().contains("codec error"));
    }

    #[test]
    fn codec_round_trip_primitives_and_containers() {
        let mut enc = Encoder::new();
        enc.write(&());
        enc.write(&true);
        enc.write(&u8::MAX);
        enc.write(&u16::MAX);
        enc.write(&u32::MAX);
        enc.write(&u64::MAX);
        enc.write(&u128::MAX);
        enc.write(&42_usize);
        enc.write(&i8::MIN);
        enc.write(&i16::MIN);
        enc.write(&i32::MIN);
        enc.write(&i64::MIN);
        enc.write(&i128::MIN);
        enc.write(&(-17_isize));
        enc.write(&1.5_f32);
        enc.write(&(-2.25_f64));
        enc.write(&'🦀');
        enc.write(&"hello".to_string());
        enc.write(&Some(99_u32));
        enc.write(&Option::<u32>::None);
        enc.write(&vec![1_u8, 2, 3]);
        enc.write(&(10_u16, "pair".to_string()));
        enc.write(&(1_u8, 2_u16, 3_u32));

        let mut hmap = HashMap::new();
        hmap.insert("k".to_string(), 7_u32);
        enc.write(&hmap);

        let mut dec = Decoder::new(enc.as_bytes());
        assert_eq!(dec.read::<()>().unwrap(), ());
        assert!(dec.read::<bool>().unwrap());
        assert_eq!(dec.read::<u8>().unwrap(), u8::MAX);
        assert_eq!(dec.read::<u16>().unwrap(), u16::MAX);
        assert_eq!(dec.read::<u32>().unwrap(), u32::MAX);
        assert_eq!(dec.read::<u64>().unwrap(), u64::MAX);
        assert_eq!(dec.read::<u128>().unwrap(), u128::MAX);
        assert_eq!(dec.read::<usize>().unwrap(), 42);
        assert_eq!(dec.read::<i8>().unwrap(), i8::MIN);
        assert_eq!(dec.read::<i16>().unwrap(), i16::MIN);
        assert_eq!(dec.read::<i32>().unwrap(), i32::MIN);
        assert_eq!(dec.read::<i64>().unwrap(), i64::MIN);
        assert_eq!(dec.read::<i128>().unwrap(), i128::MIN);
        assert_eq!(dec.read::<isize>().unwrap(), -17);
        assert_eq!(dec.read::<f32>().unwrap(), 1.5);
        assert_eq!(dec.read::<f64>().unwrap(), -2.25);
        assert_eq!(dec.read::<char>().unwrap(), '🦀');
        assert_eq!(dec.read::<String>().unwrap(), "hello");
        assert_eq!(dec.read::<Option<u32>>().unwrap(), Some(99));
        assert_eq!(dec.read::<Option<u32>>().unwrap(), None);
        assert_eq!(dec.read::<Vec<u8>>().unwrap(), vec![1, 2, 3]);
        assert_eq!(
            dec.read::<(u16, String)>().unwrap(),
            (10, "pair".to_string())
        );
        assert_eq!(dec.read::<(u8, u16, u32)>().unwrap(), (1, 2, 3));
        assert_eq!(dec.read::<HashMap<String, u32>>().unwrap(), hmap);
        dec.finish().unwrap();
    }

    #[test]
    fn codec_rejects_malformed_inputs() {
        let mut eof_dec = Decoder::new(&[1, 2]);
        assert_eq!(eof_dec.read::<u32>(), Err(CodecError::UnexpectedEof));

        let mut trailing_dec = Decoder::new(&[1, 2]);
        assert_eq!(trailing_dec.read::<u8>().unwrap(), 1);
        assert_eq!(trailing_dec.finish(), Err(CodecError::TrailingBytes(1)));

        let mut tag_dec = Decoder::new(&[2]);
        assert_eq!(tag_dec.read::<bool>(), Err(CodecError::InvalidTag(2)));

        let mut utf8_dec = Decoder::new(&[2, 0xff, 0xfe]);
        assert_eq!(utf8_dec.read::<String>(), Err(CodecError::InvalidUtf8));

        let overflow_varint = [0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0x02];
        let mut varint_dec = Decoder::new(&overflow_varint);
        assert_eq!(varint_dec.read_varuint(), Err(CodecError::VarintOverflow));

        let mut len_dec = Decoder::new(&[10, 1, 2]);
        assert_eq!(
            len_dec.read_bytes(),
            Err(CodecError::LengthExceedsInput {
                declared: 10,
                remaining: 2
            })
        );

        // Huge Vec length prefix must fail with UnexpectedEof rather than OOM.
        let mut huge_vec = Encoder::new();
        huge_vec.write_len(usize::MAX);
        let mut huge_dec = Decoder::new(huge_vec.as_bytes());
        assert_eq!(huge_dec.read::<Vec<u8>>(), Err(CodecError::UnexpectedEof));
    }

    #[test]
    fn persist_sync_round_trip_and_atomic_replace() {
        let dir = TestDirGuard::new("sync_rt");
        let target = dir.path.join("nested").join("state.bin");
        let store = Persist::<SampleState>::from_path(&target);

        assert!(!store.exists());
        assert_eq!(store.load().unwrap(), SampleState::default());
        assert!(matches!(
            store.load_required(),
            Err(PersistError::Io(e)) if e.kind() == std::io::ErrorKind::NotFound
        ));

        let mut scores = BTreeMap::new();
        scores.insert("alpha".to_string(), 10);
        let first = SampleState {
            flag: true,
            count: 42,
            delta: -5,
            ratio: 3.5,
            label: "first".to_string(),
            tags: vec!["a".to_string(), "b".to_string()],
            note: Some("ok".to_string()),
            scores,
        };

        store.save(&first).unwrap();
        assert!(store.exists());
        assert_eq!(store.load().unwrap(), first);
        assert_eq!(store.load_required().unwrap(), first);

        let second = SampleState {
            count: 99,
            label: "second".to_string(),
            ..Default::default()
        };
        store.save(&second).unwrap();
        assert_eq!(store.load_required().unwrap(), second);

        // Ensure no temp files were left behind.
        let entries: Vec<_> = fs::read_dir(target.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert_eq!(entries, vec!["state.bin".to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn persist_bytes_round_trip() {
        let dir = TestDirGuard::new("bytes");
        let target = dir.path.join("raw.bin");
        let store = Persist::<()>::from_path(&target);

        assert_eq!(store.load_bytes().unwrap(), None);
        store.save_bytes(b"hello world").unwrap();
        assert_eq!(store.load_bytes().unwrap(), Some(b"hello world".to_vec()));
        assert_eq!(store.load_bytes_required().unwrap(), b"hello world".to_vec());
    }

    #[cfg(feature = "postcard")]
    #[test]
    fn persist_postcard_round_trip_and_error() {
        use serde::{Deserialize, Serialize};

        #[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
        struct SerdeState {
            name: String,
            count: u64,
        }

        let dir = TestDirGuard::new("postcard");
        let target = dir.path.join("state.pcard");
        let store = Persist::<SerdeState>::from_path(&target);

        assert_eq!(store.load_postcard().unwrap(), SerdeState::default());

        let state = SerdeState {
            name: "demo".to_string(),
            count: 7,
        };
        store.save_postcard(&state).unwrap();
        assert_eq!(store.load_postcard().unwrap(), state);
        assert_eq!(store.load_postcard_required().unwrap(), state);

        // Corrupt the payload and verify PersistError::Postcard is returned.
        store.save_bytes(&[0xff, 0xff, 0xff]).unwrap();
        assert!(matches!(
            store.load_postcard(),
            Err(PersistError::Postcard(_))
        ));
    }
}
