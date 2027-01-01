//! Strict length-prefixed binary wire protocol for transferring Windows
//! `AppContainer` launch configurations over an inherited pipe (never temp files).
//!
//! Format:
//! - Magic: `b"CAC1"` (4 bytes)
//! - Payload length: `u32` little-endian (capped at `MAX_FRAME_BYTES`)
//! - Payload:
//!   - `version`: `u8` (`PROTOCOL_VERSION == 1`)
//!   - `online`: `u8` (`0` = false, `1` = true)
//!   - `profile_name`: length-prefixed UTF-8 string
//!   - `executable`: length-prefixed UTF-8 string
//!   - `cwd`: length-prefixed UTF-8 string
//!   - `args`: length-prefixed list of strings
//!   - `env`: length-prefixed list of `(key, value)` string pairs
//!   - `read_roots`: length-prefixed list of strings
//!   - `list_roots`: length-prefixed list of strings
//!   - `writable_roots`: length-prefixed list of strings
//!   - `deny_write_roots`: length-prefixed list of strings
//!   - `listeners`: length-prefixed list of strings

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::io::{self, Read, Write};

/// 4-byte wire magic header (`CADRE AppContainer v1`).
pub const WIRE_MAGIC: [u8; 4] = *b"CAC1";

/// Supported binary payload version.
pub const PROTOCOL_VERSION: u8 = 1;

/// Maximum accepted payload size (16 MiB) to guard against corrupt/malicious frames.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// Maximum number of items in any single list/map field.
pub const MAX_COLLECTION_ITEMS: usize = 65_536;

/// `AppContainer` launch configuration transferred over an inherited pipe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppContainerConfig {
    pub profile_name: String,
    pub executable: String,
    pub cwd: String,
    pub online: bool,
    pub args: Vec<String>,
    pub env: BTreeMap<String, String>,
    pub read_roots: Vec<String>,
    pub list_roots: Vec<String>,
    pub writable_roots: Vec<String>,
    pub deny_write_roots: Vec<String>,
    pub listeners: Vec<String>,
}

/// Errors returned while encoding or decoding an [`AppContainerConfig`] frame.
#[derive(Debug)]
pub enum ProtocolError {
    Io(io::Error),
    InvalidMagic([u8; 4]),
    FrameTooLarge(usize),
    UnsupportedVersion(u8),
    InvalidBool(u8),
    CollectionTooLarge(usize),
    InvalidUtf8(std::string::FromUtf8Error),
    UnexpectedEof,
    TrailingBytes(usize),
    LengthOverflow,
}

impl fmt::Display for ProtocolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => write!(f, "protocol I/O error: {err}"),
            Self::InvalidMagic(magic) => write!(f, "invalid AppContainer frame magic: {magic:?}"),
            Self::FrameTooLarge(len) => {
                write!(
                    f,
                    "AppContainer frame size {len} exceeds maximum {MAX_FRAME_BYTES}"
                )
            }
            Self::UnsupportedVersion(v) => {
                write!(f, "unsupported AppContainer protocol version {v}")
            }
            Self::InvalidBool(b) => write!(f, "invalid boolean byte {b} in AppContainer frame"),
            Self::CollectionTooLarge(count) => {
                write!(
                    f,
                    "collection length {count} exceeds maximum {MAX_COLLECTION_ITEMS}"
                )
            }
            Self::InvalidUtf8(err) => {
                write!(f, "invalid UTF-8 string in AppContainer frame: {err}")
            }
            Self::UnexpectedEof => write!(f, "unexpected end of AppContainer frame"),
            Self::TrailingBytes(n) => {
                write!(f, "unexpected {n} trailing byte(s) in AppContainer frame")
            }
            Self::LengthOverflow => write!(f, "AppContainer frame length exceeds u32::MAX"),
        }
    }
}

impl Error for ProtocolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::InvalidUtf8(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ProtocolError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn push_u32(out: &mut Vec<u8>, value: usize) -> Result<(), ProtocolError> {
    let v = u32::try_from(value).map_err(|_| ProtocolError::LengthOverflow)?;
    out.extend_from_slice(&v.to_le_bytes());
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn push_str(out: &mut Vec<u8>, value: &str) -> Result<(), ProtocolError> {
    push_u32(out, value.len())?;
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

#[cfg_attr(not(test), allow(dead_code))]
fn push_str_list(out: &mut Vec<u8>, values: &[String]) -> Result<(), ProtocolError> {
    if values.len() > MAX_COLLECTION_ITEMS {
        return Err(ProtocolError::CollectionTooLarge(values.len()));
    }
    push_u32(out, values.len())?;
    for item in values {
        push_str(out, item)?;
    }
    Ok(())
}

/// Encode an [`AppContainerConfig`] into a length-prefixed binary frame.
#[cfg_attr(not(test), allow(dead_code))]
pub fn encode_frame(config: &AppContainerConfig) -> Result<Vec<u8>, ProtocolError> {
    let mut payload = Vec::with_capacity(512);
    payload.push(PROTOCOL_VERSION);
    payload.push(u8::from(config.online));
    push_str(&mut payload, &config.profile_name)?;
    push_str(&mut payload, &config.executable)?;
    push_str(&mut payload, &config.cwd)?;
    push_str_list(&mut payload, &config.args)?;

    if config.env.len() > MAX_COLLECTION_ITEMS {
        return Err(ProtocolError::CollectionTooLarge(config.env.len()));
    }
    push_u32(&mut payload, config.env.len())?;
    for (k, v) in &config.env {
        push_str(&mut payload, k)?;
        push_str(&mut payload, v)?;
    }

    push_str_list(&mut payload, &config.read_roots)?;
    push_str_list(&mut payload, &config.list_roots)?;
    push_str_list(&mut payload, &config.writable_roots)?;
    push_str_list(&mut payload, &config.deny_write_roots)?;
    push_str_list(&mut payload, &config.listeners)?;

    if payload.len() > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload.len()));
    }

    let mut frame = Vec::with_capacity(8 + payload.len());
    frame.extend_from_slice(&WIRE_MAGIC);
    push_u32(&mut frame, payload.len())?;
    frame.extend_from_slice(&payload);
    Ok(frame)
}

/// Write an encoded [`AppContainerConfig`] frame to `writer`.
#[cfg_attr(not(test), allow(dead_code))]
pub fn write_frame<W: Write>(
    writer: &mut W,
    config: &AppContainerConfig,
) -> Result<(), ProtocolError> {
    let frame = encode_frame(config)?;
    writer.write_all(&frame)?;
    writer.flush()?;
    Ok(())
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn read_bytes(&mut self, len: usize) -> Result<&'a [u8], ProtocolError> {
        let end = self
            .pos
            .checked_add(len)
            .ok_or(ProtocolError::UnexpectedEof)?;
        if end > self.buf.len() {
            return Err(ProtocolError::UnexpectedEof);
        }
        let slice = &self.buf[self.pos..end];
        self.pos = end;
        Ok(slice)
    }

    fn read_u8(&mut self) -> Result<u8, ProtocolError> {
        Ok(self.read_bytes(1)?[0])
    }

    fn read_u32(&mut self) -> Result<usize, ProtocolError> {
        let bytes = self.read_bytes(4)?;
        let arr: [u8; 4] = [bytes[0], bytes[1], bytes[2], bytes[3]];
        usize::try_from(u32::from_le_bytes(arr)).map_err(|_| ProtocolError::LengthOverflow)
    }

    fn read_string(&mut self) -> Result<String, ProtocolError> {
        let len = self.read_u32()?;
        let bytes = self.read_bytes(len)?;
        String::from_utf8(bytes.to_vec()).map_err(ProtocolError::InvalidUtf8)
    }

    fn read_string_list(&mut self) -> Result<Vec<String>, ProtocolError> {
        let count = self.read_u32()?;
        if count > MAX_COLLECTION_ITEMS {
            return Err(ProtocolError::CollectionTooLarge(count));
        }
        let mut out = Vec::with_capacity(count.min(256));
        for _ in 0..count {
            out.push(self.read_string()?);
        }
        Ok(out)
    }
}

/// Decode an [`AppContainerConfig`] from an in-memory binary frame.
#[cfg_attr(not(test), allow(dead_code))]
pub fn decode_frame(frame: &[u8]) -> Result<AppContainerConfig, ProtocolError> {
    if frame.len() < 8 {
        return Err(ProtocolError::UnexpectedEof);
    }
    let magic: [u8; 4] = [frame[0], frame[1], frame[2], frame[3]];
    if magic != WIRE_MAGIC {
        return Err(ProtocolError::InvalidMagic(magic));
    }
    let payload_len = usize::try_from(u32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]))
        .map_err(|_| ProtocolError::LengthOverflow)?;
    if payload_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload_len));
    }
    let expected_total = 8usize
        .checked_add(payload_len)
        .ok_or(ProtocolError::LengthOverflow)?;
    if frame.len() < expected_total {
        return Err(ProtocolError::UnexpectedEof);
    }
    if frame.len() > expected_total {
        return Err(ProtocolError::TrailingBytes(frame.len() - expected_total));
    }
    decode_payload(&frame[8..expected_total])
}

#[cfg_attr(not(any(windows, test)), allow(dead_code))]
fn decode_payload(payload: &[u8]) -> Result<AppContainerConfig, ProtocolError> {
    let mut cursor = Cursor::new(payload);
    let version = cursor.read_u8()?;
    if version != PROTOCOL_VERSION {
        return Err(ProtocolError::UnsupportedVersion(version));
    }
    let online = match cursor.read_u8()? {
        0 => false,
        1 => true,
        other => return Err(ProtocolError::InvalidBool(other)),
    };
    let profile_name = cursor.read_string()?;
    let executable = cursor.read_string()?;
    let cwd = cursor.read_string()?;
    let args = cursor.read_string_list()?;

    let env_count = cursor.read_u32()?;
    if env_count > MAX_COLLECTION_ITEMS {
        return Err(ProtocolError::CollectionTooLarge(env_count));
    }
    let mut env = BTreeMap::new();
    for _ in 0..env_count {
        let k = cursor.read_string()?;
        let v = cursor.read_string()?;
        env.insert(k, v);
    }

    let read_roots = cursor.read_string_list()?;
    let list_roots = cursor.read_string_list()?;
    let writable_roots = cursor.read_string_list()?;
    let deny_write_roots = cursor.read_string_list()?;
    let listeners = cursor.read_string_list()?;

    if cursor.remaining() != 0 {
        return Err(ProtocolError::TrailingBytes(cursor.remaining()));
    }

    Ok(AppContainerConfig {
        profile_name,
        executable,
        cwd,
        online,
        args,
        env,
        read_roots,
        list_roots,
        writable_roots,
        deny_write_roots,
        listeners,
    })
}

/// Read and decode a single length-prefixed [`AppContainerConfig`] frame from `reader`.
#[cfg_attr(not(any(windows, test)), allow(dead_code))]
pub fn read_frame<R: Read>(reader: &mut R) -> Result<AppContainerConfig, ProtocolError> {
    let mut header = [0u8; 8];
    reader.read_exact(&mut header).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            ProtocolError::UnexpectedEof
        } else {
            ProtocolError::Io(err)
        }
    })?;
    let magic = [header[0], header[1], header[2], header[3]];
    if magic != WIRE_MAGIC {
        return Err(ProtocolError::InvalidMagic(magic));
    }
    let payload_len = usize::try_from(u32::from_le_bytes([
        header[4], header[5], header[6], header[7],
    ]))
    .map_err(|_| ProtocolError::LengthOverflow)?;
    if payload_len > MAX_FRAME_BYTES {
        return Err(ProtocolError::FrameTooLarge(payload_len));
    }
    let mut payload = vec![0u8; payload_len];
    reader.read_exact(&mut payload).map_err(|err| {
        if err.kind() == io::ErrorKind::UnexpectedEof {
            ProtocolError::UnexpectedEof
        } else {
            ProtocolError::Io(err)
        }
    })?;
    decode_payload(&payload)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> AppContainerConfig {
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), "C:\\temp\\scratch\\home".to_owned());
        env.insert(
            "API_KEY".to_owned(),
            "secret=value+with/chars 🚀".to_owned(),
        );
        env.insert("EMPTY".to_owned(), String::new());
        AppContainerConfig {
            profile_name: "cadre.sandbox.00000000000000000000000000000001".to_owned(),
            executable: "C:\\Program Files\\nodejs\\node.exe".to_owned(),
            cwd: "C:\\work\\repo".to_owned(),
            online: true,
            args: vec![
                "--prompt".to_owned(),
                "hello world \"quoted\" \\path\\".to_owned(),
                String::new(),
            ],
            env,
            read_roots: vec!["C:\\tools\\sdk".to_owned()],
            list_roots: vec!["C:\\Program Files\\nodejs".to_owned()],
            writable_roots: vec!["C:\\work\\repo".to_owned(), "C:\\temp\\scratch".to_owned()],
            deny_write_roots: vec!["C:\\work\\repo\\.git".to_owned()],
            listeners: vec!["mcp".to_owned(), "health".to_owned()],
        }
    }

    #[test]
    fn roundtrip_encode_decode_and_stream_io() {
        let cfg = sample_config();
        let frame = encode_frame(&cfg).expect("encode should succeed");
        assert_eq!(&frame[..4], &WIRE_MAGIC);

        let decoded = decode_frame(&frame).expect("decode should succeed");
        assert_eq!(decoded, cfg);

        let mut pipe = Vec::new();
        write_frame(&mut pipe, &cfg).expect("write_frame should succeed");
        assert_eq!(pipe, frame);

        let mut reader = &pipe[..];
        let streamed = read_frame(&mut reader).expect("read_frame should succeed");
        assert_eq!(streamed, cfg);
        assert_eq!(reader, &[] as &[u8]);
    }

    #[test]
    fn rejects_invalid_magic_and_version_and_bool() {
        let cfg = sample_config();
        let mut bad_magic = encode_frame(&cfg).unwrap();
        bad_magic[0] = b'X';
        assert!(matches!(
            decode_frame(&bad_magic),
            Err(ProtocolError::InvalidMagic(_))
        ));

        let mut bad_ver = encode_frame(&cfg).unwrap();
        bad_ver[8] = 99;
        assert!(matches!(
            decode_frame(&bad_ver),
            Err(ProtocolError::UnsupportedVersion(99))
        ));

        let mut bad_bool = encode_frame(&cfg).unwrap();
        bad_bool[9] = 2;
        assert!(matches!(
            decode_frame(&bad_bool),
            Err(ProtocolError::InvalidBool(2))
        ));
    }

    #[test]
    fn rejects_truncated_trailing_oversized_and_invalid_utf8_frames() {
        let cfg = sample_config();
        let frame = encode_frame(&cfg).unwrap();

        assert!(matches!(
            decode_frame(&frame[..4]),
            Err(ProtocolError::UnexpectedEof)
        ));
        assert!(matches!(
            decode_frame(&frame[..frame.len() - 1]),
            Err(ProtocolError::UnexpectedEof)
        ));

        let mut with_trailing = frame.clone();
        with_trailing.push(0xAA);
        assert!(matches!(
            decode_frame(&with_trailing),
            Err(ProtocolError::TrailingBytes(1))
        ));

        // Trailing bytes inside declared payload length
        let mut inner_trailing = frame.clone();
        inner_trailing.push(0x00);
        let new_len = u32::try_from(inner_trailing.len() - 8).unwrap();
        inner_trailing[4..8].copy_from_slice(&new_len.to_le_bytes());
        assert!(matches!(
            decode_frame(&inner_trailing),
            Err(ProtocolError::TrailingBytes(1))
        ));

        // Oversized header
        let mut huge = [0u8; 8];
        huge[..4].copy_from_slice(&WIRE_MAGIC);
        huge[4..8].copy_from_slice(&(u32::try_from(MAX_FRAME_BYTES + 1).unwrap()).to_le_bytes());
        assert!(matches!(
            read_frame(&mut &huge[..]),
            Err(ProtocolError::FrameTooLarge(_))
        ));

        // Invalid UTF-8 in profile_name
        let mut bad_utf8 = encode_frame(&cfg).unwrap();
        // Payload layout: [0]=ver, [1]=online, [2..6]=profile_len, [6..]=profile bytes
        bad_utf8[8 + 6] = 0xFF;
        bad_utf8[8 + 7] = 0xFE;
        assert!(matches!(
            decode_frame(&bad_utf8),
            Err(ProtocolError::InvalidUtf8(_))
        ));
    }
}
