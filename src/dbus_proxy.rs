//! Scoped D-Bus proxy that exposes only the host Secret Service.
//!
//! A sandboxed process connects to an in-sandbox Unix socket and speaks normal
//! D-Bus authentication and framing. The proxy handles `Hello`, `AddMatch`, and
//! `RemoveMatch` itself, then forwards only `org.freedesktop.secrets` traffic
//! to a fresh host session-bus connection. Every message body is treated as
//! opaque bytes and is never logged or included in errors.
//!
//! Security invariants:
//!
//! - Only destination `org.freedesktop.secrets` under
//!   `/org/freedesktop/secrets` is forwarded. Other calls get an
//!   `org.freedesktop.DBus.Error.AccessDenied` reply naming only the
//!   destination, interface, and member.
//! - Only Secret Service interfaces plus `org.freedesktop.DBus.Properties`,
//!   `org.freedesktop.DBus.Introspectable`, and `org.freedesktop.DBus.Peer`
//!   are forwarded. Signals relay only for Secret Service paths and interfaces.
//! - Message arguments, secrets, and credential payloads never appear in
//!   tracing, `Debug`, or error text.

use std::collections::HashMap;
use std::fmt;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use crate::error::{Error, Result};

const HOST_AUTH_GUID: &str = "0123456789abcdef0123456789abcdef";
const MAX_MESSAGE_BYTES: usize = 64 * 1024 * 1024;

const MSG_METHOD_CALL: u8 = 1;
const MSG_METHOD_RETURN: u8 = 2;
const MSG_ERROR: u8 = 3;
const MSG_SIGNAL: u8 = 4;

const FIELD_PATH: u8 = 1;
const FIELD_INTERFACE: u8 = 2;
const FIELD_MEMBER: u8 = 3;
const FIELD_ERROR_NAME: u8 = 4;
const FIELD_REPLY_SERIAL: u8 = 5;
const FIELD_DESTINATION: u8 = 6;
const FIELD_SENDER: u8 = 7;
const FIELD_SIGNATURE: u8 = 8;

const DBUS_DRIVER: &str = "org.freedesktop.DBus";
const SECRETS_DEST: &str = "org.freedesktop.secrets";
const SECRETS_PATH: &str = "/org/freedesktop/secrets";
const ACCESS_DENIED: &str = "org.freedesktop.DBus.Error.AccessDenied";
const SOCKET_MODE: u32 = 0o600;

/// Owner of a running proxy: bound socket path and stop handle.
#[derive(Debug)]
pub struct DbusProxyHandle {
    socket_path: PathBuf,
    shutdown: CancellationToken,
    join: Option<JoinHandle<()>>,
}

impl DbusProxyHandle {
    /// The in-sandbox Unix socket clients connect to.
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    /// Stops accepting connections, closes active ones, and removes the socket.
    pub async fn shutdown(mut self) -> Result<()> {
        self.cancel();
        let join = self.join.take().expect("dbus proxy handle owns one task");
        match join.await {
            Ok(()) => Ok(()),
            Err(source) => Err(Error::other(format!("dbus proxy task failed: {source}"))),
        }
    }

    /// Stops the proxy synchronously without waiting for the task to unwind.
    ///
    /// Socket removal is idempotent so cancellation and drop can overlap; the
    /// task observes the token and stops accepting or serving connections.
    pub(crate) fn cancel(&self) {
        self.shutdown.cancel();
        remove_socket(&self.socket_path);
    }
}

impl Drop for DbusProxyHandle {
    fn drop(&mut self) {
        self.cancel();
        if let Some(join) = self.join.take() {
            join.abort();
        }
    }
}

fn remove_socket(path: &Path) {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(source) if source.kind() == std::io::ErrorKind::NotFound => {}
        Err(source) => {
            tracing::warn!(%source, socket = %path.display(), "failed to remove dbus proxy socket");
        }
    }
}

/// Validates a `DBUS_SESSION_BUS_ADDRESS`-style host address for forwarding.
///
/// Returns the resolved Unix socket path after checking that the address uses
/// a supported unix:path form, that the path exists and is a Unix socket, and
/// that connecting to it succeeds. Errors never include the raw address.
pub(crate) fn validate_host_bus_address(address: &str) -> std::result::Result<PathBuf, String> {
    let path = parse_unix_bus_address(address)?;
    if !path.is_absolute() {
        return Err(format!(
            "host bus socket path must be absolute: {}",
            path.display()
        ));
    }
    if path.file_name().is_none() {
        return Err("host bus socket path has no file name".to_string());
    }
    let metadata = std::fs::metadata(&path).map_err(|source| {
        format!(
            "host bus socket does not exist or is unreadable: {} ({source})",
            path.display()
        )
    })?;
    use std::os::unix::fs::FileTypeExt;
    if !metadata.file_type().is_socket() {
        return Err(format!(
            "host bus path is not a Unix socket: {}",
            path.display()
        ));
    }
    std::os::unix::net::UnixStream::connect(&path).map_err(|source| {
        format!(
            "host bus socket is not reachable: {} ({source})",
            path.display()
        )
    })?;
    Ok(path)
}

/// Factory for the scoped D-Bus proxy.
pub struct DbusProxy;

impl DbusProxy {
    /// Starts the proxy for a `DBUS_SESSION_BUS_ADDRESS`-style host address.
    ///
    /// Must be called inside a tokio runtime. A stale socket at `socket_path`
    /// is replaced; a live one is an error.
    pub fn start(host_bus_address: &str, socket_path: impl AsRef<Path>) -> Result<DbusProxyHandle> {
        let host_path = parse_unix_bus_address(host_bus_address).map_err(Error::other)?;
        let socket_path = socket_path.as_ref().to_path_buf();
        prepare_socket_path(&socket_path)?;
        let listener = UnixListener::bind(&socket_path).map_err(|source| {
            Error::other(format!(
                "failed to bind dbus proxy socket {}: {source}",
                socket_path.display()
            ))
        })?;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(SOCKET_MODE))
            .map_err(|source| {
                Error::other(format!(
                    "failed to set dbus proxy socket mode on {}: {source}",
                    socket_path.display()
                ))
            })?;
        let shutdown = CancellationToken::new();
        let token = shutdown.clone();
        let join = tokio::spawn(async move {
            serve_accept_loop(listener, host_path, token).await;
        });
        Ok(DbusProxyHandle {
            socket_path,
            shutdown,
            join: Some(join),
        })
    }
}

// ---------------------------------------------------------------------------
// Wire format
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

impl Endian {
    fn from_byte(byte: u8) -> io::Result<Self> {
        match byte {
            b'l' => Ok(Self::Little),
            b'B' => Ok(Self::Big),
            _ => Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid D-Bus endian byte",
            )),
        }
    }

    fn byte(self) -> u8 {
        match self {
            Self::Little => b'l',
            Self::Big => b'B',
        }
    }

    fn read_u32(self, bytes: &[u8]) -> u32 {
        let array = [bytes[0], bytes[1], bytes[2], bytes[3]];
        match self {
            Self::Little => u32::from_le_bytes(array),
            Self::Big => u32::from_be_bytes(array),
        }
    }

    fn write_u32(self, value: u32) -> [u8; 4] {
        match self {
            Self::Little => value.to_le_bytes(),
            Self::Big => value.to_be_bytes(),
        }
    }
}

fn align_to(offset: usize, align: usize) -> usize {
    (offset + align - 1) & !(align - 1)
}

fn alignment_for(sig: u8) -> usize {
    match sig {
        b'y' | b'g' | b'b' => 1,
        b'n' | b'q' => 2,
        b'i' | b'u' | b'h' | b's' | b'o' | b'a' => 4,
        b'x' | b't' | b'd' | b'(' | b'{' => 8,
        _ => 1,
    }
}

#[derive(Clone)]
struct Field {
    code: u8,
    sig: u8,
    value: Vec<u8>,
}

struct Message {
    endian: Endian,
    msg_type: u8,
    flags: u8,
    version: u8,
    serial: u32,
    fields: Vec<Field>,
    body: Vec<u8>,
}

impl fmt::Debug for Message {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Message")
            .field("endian", &self.endian)
            .field("msg_type", &self.msg_type)
            .field("serial", &self.serial)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl Message {
    fn new(endian: Endian, msg_type: u8, serial: u32) -> Self {
        Self {
            endian,
            msg_type,
            flags: 0,
            version: 1,
            serial,
            fields: Vec::new(),
            body: Vec::new(),
        }
    }

    fn field(&self, code: u8) -> Option<&Field> {
        self.fields.iter().find(|field| field.code == code)
    }

    fn field_str(&self, code: u8) -> Option<String> {
        let field = self.field(code)?;
        if !matches!(field.sig, b's' | b'o') {
            return None;
        }
        decode_string_bytes(self.endian, &field.value)
    }

    fn field_u32(&self, code: u8) -> Option<u32> {
        let field = self.field(code)?;
        if field.sig != b'u' || field.value.len() < 4 {
            return None;
        }
        Some(self.endian.read_u32(&field.value[..4]))
    }

    fn set_field_str(&mut self, code: u8, value: &str) {
        let mut raw = Vec::with_capacity(4 + value.len() + 1);
        raw.extend_from_slice(&self.endian.write_u32(value.len() as u32));
        raw.extend_from_slice(value.as_bytes());
        raw.push(0);
        let sig = match code {
            FIELD_PATH => b'o',
            FIELD_SIGNATURE => b'g',
            _ => b's',
        };
        self.set_field(Field {
            code,
            sig,
            value: raw,
        });
    }

    fn set_field_u32(&mut self, code: u8, value: u32) {
        self.set_field(Field {
            code,
            sig: b'u',
            value: self.endian.write_u32(value).to_vec(),
        });
    }

    fn set_signature(&mut self, signature: &str) {
        let mut raw = Vec::with_capacity(1 + signature.len() + 1);
        raw.push(signature.len() as u8);
        raw.extend_from_slice(signature.as_bytes());
        raw.push(0);
        self.set_field(Field {
            code: FIELD_SIGNATURE,
            sig: b'g',
            value: raw,
        });
    }

    fn set_field(&mut self, field: Field) {
        if let Some(existing) = self.fields.iter_mut().find(|item| item.code == field.code) {
            *existing = field;
        } else {
            self.fields.push(field);
        }
    }

    fn remove_field(&mut self, code: u8) {
        self.fields.retain(|field| field.code != code);
    }

    fn encode(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + self.body.len());
        out.push(self.endian.byte());
        out.push(self.msg_type);
        out.push(self.flags);
        out.push(self.version);
        out.extend_from_slice(&self.endian.write_u32(self.body.len() as u32));
        out.extend_from_slice(&self.endian.write_u32(self.serial));
        let array_len_offset = out.len();
        out.extend_from_slice(&[0, 0, 0, 0]);
        for field in &self.fields {
            let aligned = align_to(out.len(), 8);
            out.resize(aligned, 0);
            out.push(field.code);
            out.push(1);
            out.push(field.sig);
            out.push(0);
            let aligned = align_to(out.len(), alignment_for(field.sig));
            out.resize(aligned, 0);
            out.extend_from_slice(&field.value);
        }
        let array_len = (out.len() - (array_len_offset + 4)) as u32;
        let encoded_len = self.endian.write_u32(array_len);
        out[array_len_offset..array_len_offset + 4].copy_from_slice(&encoded_len);
        let header_end = align_to(out.len(), 8);
        out.resize(header_end, 0);
        out.extend_from_slice(&self.body);
        out
    }
}

fn decode_string_bytes(endian: Endian, value: &[u8]) -> Option<String> {
    if value.len() < 5 {
        return None;
    }
    let len = endian.read_u32(&value[..4]) as usize;
    if value.len() < 4 + len + 1 {
        return None;
    }
    String::from_utf8(value[4..4 + len].to_vec()).ok()
}

fn encode_body_string(endian: Endian, value: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + value.len() + 1);
    out.extend_from_slice(&endian.write_u32(value.len() as u32));
    out.extend_from_slice(value.as_bytes());
    out.push(0);
    out
}

fn header_value_len(endian: Endian, sig: u8, data: &[u8]) -> io::Result<usize> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "invalid D-Bus header field");
    Ok(match sig {
        b'y' | b'b' => 1,
        b'n' | b'q' => 2,
        b'i' | b'u' | b'h' => 4,
        b'x' | b't' | b'd' => 8,
        b's' | b'o' => {
            if data.len() < 4 {
                return Err(invalid());
            }
            let len = endian.read_u32(&data[..4]) as usize;
            let total = 4usize
                .checked_add(len)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(invalid)?;
            if data.len() < total {
                return Err(invalid());
            }
            total
        }
        b'g' => {
            if data.is_empty() {
                return Err(invalid());
            }
            let len = data[0] as usize;
            let total = 1usize
                .checked_add(len)
                .and_then(|n| n.checked_add(1))
                .ok_or_else(invalid)?;
            if data.len() < total {
                return Err(invalid());
            }
            total
        }
        _ => return Err(invalid()),
    })
}

fn parse_fields(endian: Endian, bytes: &[u8]) -> io::Result<Vec<Field>> {
    let invalid = || io::Error::new(io::ErrorKind::InvalidData, "malformed D-Bus header fields");
    let mut fields = Vec::new();
    let end = 16 + bytes.len();
    let mut cursor = 16usize;
    while cursor < end {
        cursor = align_to(cursor, 8);
        if cursor >= end {
            break;
        }
        let base = cursor - 16;
        if base >= bytes.len() {
            return Err(invalid());
        }
        let code = bytes[base];
        cursor += 1;
        let base = cursor - 16;
        if base >= bytes.len() {
            return Err(invalid());
        }
        let sig_len = bytes[base] as usize;
        cursor += 1;
        let base = cursor - 16;
        if base + sig_len > bytes.len() {
            return Err(invalid());
        }
        let sig_bytes = &bytes[base..base + sig_len];
        cursor += sig_len;
        let base = cursor - 16;
        if base >= bytes.len() || bytes[base] != 0 {
            return Err(invalid());
        }
        cursor += 1;
        if sig_bytes.len() != 1 {
            return Err(invalid());
        }
        let sig = sig_bytes[0];
        cursor = align_to(cursor, alignment_for(sig));
        let base = cursor - 16;
        if base > bytes.len() {
            return Err(invalid());
        }
        let value_len = header_value_len(endian, sig, &bytes[base..])?;
        let value = bytes[base..base + value_len].to_vec();
        cursor += value_len;
        if cursor > end {
            return Err(invalid());
        }
        fields.push(Field { code, sig, value });
    }
    Ok(fields)
}

async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<Message>> {
    let mut first = [0u8; 1];
    if reader.read(&mut first).await? == 0 {
        return Ok(None);
    }
    let mut rest = [0u8; 15];
    reader.read_exact(&mut rest).await?;
    let mut fixed = [0u8; 16];
    fixed[0] = first[0];
    fixed[1..].copy_from_slice(&rest);
    let endian = Endian::from_byte(fixed[0])?;
    let msg_type = fixed[1];
    let flags = fixed[2];
    let version = fixed[3];
    let body_len = endian.read_u32(&fixed[4..8]) as usize;
    let serial = endian.read_u32(&fixed[8..12]);
    let array_len = endian.read_u32(&fixed[12..16]) as usize;
    if array_len > MAX_MESSAGE_BYTES || body_len > MAX_MESSAGE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "D-Bus message exceeds size limit",
        ));
    }
    let mut field_bytes = vec![0u8; array_len];
    reader.read_exact(&mut field_bytes).await?;
    let fields = parse_fields(endian, &field_bytes)?;
    let fields_end = 16 + array_len;
    let body_offset = align_to(fields_end, 8);
    let pad = body_offset - fields_end;
    let mut tail = vec![0u8; pad + body_len];
    if !tail.is_empty() {
        reader.read_exact(&mut tail).await?;
    }
    let body = tail.split_off(pad);
    Ok(Some(Message {
        endian,
        msg_type,
        flags,
        version,
        serial,
        fields,
        body,
    }))
}

async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, message: &Message) -> io::Result<()> {
    let encoded = message.encode();
    writer.write_all(&encoded).await?;
    writer.flush().await
}

// ---------------------------------------------------------------------------
// Auth
// ---------------------------------------------------------------------------

async fn read_auth_line<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> io::Result<Option<String>> {
    let mut bytes = Vec::new();
    let read = reader.read_until(b'\n', &mut bytes).await?;
    if read == 0 {
        return Ok(None);
    }
    if bytes.len() > 4096 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "D-Bus auth line too long",
        ));
    }
    while bytes.last() == Some(&b'\n') || bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "invalid D-Bus auth line"))?;
    Ok(Some(text.trim_start_matches('\0').to_string()))
}

async fn write_auth_line<W: AsyncWrite + Unpin>(writer: &mut W, line: &str) -> io::Result<()> {
    writer.write_all(line.as_bytes()).await?;
    writer.write_all(b"\r\n").await?;
    writer.flush().await
}

fn current_uid() -> u32 {
    // SAFETY: geteuid has no preconditions and never fails.
    unsafe { libc::geteuid() }
}

fn hex_decode(value: &str) -> Option<Vec<u8>> {
    let bytes = value.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let mut index = 0;
    while index < bytes.len() {
        let high = hex_value(bytes[index])?;
        let low = hex_value(bytes[index + 1])?;
        out.push((high << 4) | low);
        index += 2;
    }
    Some(out)
}

fn external_identity_matches(token: Option<&str>, peer_uid: u32) -> bool {
    let Some(token) = token else {
        return true;
    };
    hex_decode(token)
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| text.parse::<u32>().ok())
        .is_some_and(|identity_uid| identity_uid == peer_uid)
}

async fn accept_client_auth<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    reader: &mut tokio::io::BufReader<R>,
    writer: &mut W,
    peer_uid: u32,
) -> io::Result<()> {
    let mut authenticated = false;
    loop {
        let Some(line) = read_auth_line(reader).await? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "client closed during auth",
            ));
        };
        let mut parts = line.split_whitespace();
        match parts.next().unwrap_or("") {
            "AUTH" => {
                let mechanism = parts.next();
                let token = parts.next();
                let extra = parts.next();
                let accepted = mechanism == Some("EXTERNAL")
                    && extra.is_none()
                    && peer_uid == current_uid()
                    && external_identity_matches(token, peer_uid);
                if accepted {
                    authenticated = true;
                    write_auth_line(writer, &format!("OK {HOST_AUTH_GUID}")).await?;
                } else {
                    authenticated = false;
                    write_auth_line(writer, "REJECTED EXTERNAL").await?;
                }
            }
            "NEGOTIATE_UNIX_FD" => {
                write_auth_line(writer, "ERROR").await?;
            }
            "CANCEL" => {
                authenticated = false;
                write_auth_line(writer, "REJECTED EXTERNAL").await?;
            }
            "BEGIN" => {
                if authenticated {
                    return Ok(());
                }
                write_auth_line(writer, "ERROR").await?;
            }
            "ERROR" => {}
            _ => write_auth_line(writer, "ERROR").await?,
        }
    }
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02x}");
    }
    out
}

type HostReader = BufReader<OwnedReadHalf>;
type HostWriter = OwnedWriteHalf;

async fn connect_host(path: &Path) -> io::Result<(HostReader, HostWriter)> {
    let stream = UnixStream::connect(path).await?;
    let (read_half, mut writer) = stream.into_split();
    let mut reader = BufReader::new(read_half);
    let uid_hex = hex_encode(current_uid().to_string().as_bytes());
    writer.write_all(b"\0").await?;
    write_auth_line(&mut writer, &format!("AUTH EXTERNAL {uid_hex}")).await?;
    loop {
        let Some(line) = read_auth_line(&mut reader).await? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "host bus closed during auth",
            ));
        };
        if line.starts_with("OK") {
            break;
        }
        if line.starts_with("REJECTED") || line.starts_with("ERROR") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "host bus rejected proxy authentication",
            ));
        }
    }
    writer.write_all(b"BEGIN\r\n").await?;
    writer.flush().await?;
    Ok((reader, writer))
}

async fn read_reply_to(reader: &mut HostReader, reply_serial: u32) -> io::Result<Message> {
    loop {
        let Some(message) = read_message(reader).await? else {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "host bus closed while waiting for reply",
            ));
        };
        if message.field_u32(FIELD_REPLY_SERIAL) == Some(reply_serial) {
            return Ok(message);
        }
    }
}

async fn host_hello(
    reader: &mut HostReader,
    writer: &mut HostWriter,
) -> io::Result<Option<String>> {
    let mut hello = Message::new(Endian::Little, MSG_METHOD_CALL, 1);
    hello.set_field_str(FIELD_PATH, "/org/freedesktop/DBus");
    hello.set_field_str(FIELD_INTERFACE, DBUS_DRIVER);
    hello.set_field_str(FIELD_MEMBER, "Hello");
    hello.set_field_str(FIELD_DESTINATION, DBUS_DRIVER);
    write_message(writer, &hello).await?;
    let hello_reply = read_reply_to(reader, 1).await?;
    if hello_reply.msg_type != MSG_METHOD_RETURN {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "host bus rejected Hello",
        ));
    }

    let mut get_owner = Message::new(Endian::Little, MSG_METHOD_CALL, 2);
    get_owner.set_field_str(FIELD_PATH, "/org/freedesktop/DBus");
    get_owner.set_field_str(FIELD_INTERFACE, DBUS_DRIVER);
    get_owner.set_field_str(FIELD_MEMBER, "GetNameOwner");
    get_owner.set_field_str(FIELD_DESTINATION, DBUS_DRIVER);
    get_owner.set_signature("s");
    get_owner.body = encode_body_string(Endian::Little, SECRETS_DEST);
    write_message(writer, &get_owner).await?;
    let owner_reply = read_reply_to(reader, 2).await?;
    let secrets_owner = if owner_reply.msg_type == MSG_METHOD_RETURN {
        decode_string_bytes(owner_reply.endian, &owner_reply.body).filter(|owner| !owner.is_empty())
    } else {
        None
    };

    // Broadcast signals are only delivered by the daemon to connections with a
    // matching rule, so subscribe the host connection to Secret Service paths
    // and sender identity.
    let mut add_match = Message::new(Endian::Little, MSG_METHOD_CALL, 3);
    add_match.set_field_str(FIELD_PATH, "/org/freedesktop/DBus");
    add_match.set_field_str(FIELD_INTERFACE, DBUS_DRIVER);
    add_match.set_field_str(FIELD_MEMBER, "AddMatch");
    add_match.set_field_str(FIELD_DESTINATION, DBUS_DRIVER);
    add_match.set_signature("s");
    add_match.body = encode_body_string(
        Endian::Little,
        "type='signal',sender='org.freedesktop.secrets',path_namespace='/org/freedesktop/secrets'",
    );
    write_message(writer, &add_match).await?;
    let match_reply = read_reply_to(reader, 3).await?;
    if match_reply.msg_type != MSG_METHOD_RETURN {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "host bus rejected AddMatch",
        ));
    }
    Ok(secrets_owner)
}

// ---------------------------------------------------------------------------
// Address parsing
// ---------------------------------------------------------------------------

fn parse_unix_bus_address(address: &str) -> std::result::Result<PathBuf, String> {
    if address.trim().is_empty() {
        return Err("empty D-Bus address".to_string());
    }
    let mut saw_unsupported = false;
    for entry in address.split(';') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        let Some((transport, options)) = entry.split_once(':') else {
            return Err("malformed D-Bus address (missing transport)".to_string());
        };
        if transport != "unix" {
            saw_unsupported = true;
            continue;
        }
        let mut path = None;
        let mut saw_abstract = false;
        for option in options.split(',') {
            if option.is_empty() {
                continue;
            }
            let Some((key, value)) = option.split_once('=') else {
                return Err("malformed D-Bus address option".to_string());
            };
            match key {
                "path" => {
                    let decoded = percent_decode(value)?;
                    path = Some(decoded);
                }
                "abstract" => saw_abstract = true,
                _ => {}
            }
        }
        if let Some(path) = path {
            if path.is_empty() {
                return Err("empty unix socket path in D-Bus address".to_string());
            }
            return Ok(PathBuf::from(path));
        }
        if saw_abstract {
            return Err(
                "unsupported D-Bus address: abstract unix sockets are not supported".to_string(),
            );
        }
    }
    if saw_unsupported {
        Err("unsupported D-Bus address transport (only unix:path= is supported)".to_string())
    } else {
        Err("D-Bus address has no unix:path option".to_string())
    }
}

fn percent_decode(value: &str) -> std::result::Result<String, String> {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if index + 2 >= bytes.len() {
                return Err("malformed percent-encoding in D-Bus address".to_string());
            }
            let high = hex_value(bytes[index + 1])
                .ok_or_else(|| "malformed percent-encoding in D-Bus address".to_string())?;
            let low = hex_value(bytes[index + 2])
                .ok_or_else(|| "malformed percent-encoding in D-Bus address".to_string())?;
            out.push((high << 4) | low);
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in D-Bus address".to_string())
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Server loop
// ---------------------------------------------------------------------------

fn prepare_socket_path(path: &Path) -> Result<()> {
    if path.exists() {
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            return Err(Error::other(format!(
                "dbus proxy socket is already in use: {}",
                path.display()
            )));
        }
        std::fs::remove_file(path)?;
    }
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)?;
        }
    }
    Ok(())
}

async fn serve_accept_loop(
    listener: UnixListener,
    host_path: PathBuf,
    shutdown: CancellationToken,
) {
    let mut connections = JoinSet::new();
    let mut next_client_id: u64 = 1;
    loop {
        tokio::select! {
            _ = shutdown.cancelled() => break,
            Some(_) = connections.join_next(), if !connections.is_empty() => {}
            accepted = listener.accept() => match accepted {
                Ok((stream, _addr)) => {
                    let client_name = format!(":1.{}", next_client_id);
                    next_client_id += 1;
                    let host_path = host_path.clone();
                    let shutdown = shutdown.clone();
                    connections.spawn(async move {
                        serve_connection(stream, host_path, client_name, shutdown).await;
                    });
                }
                Err(source) => {
                    tracing::warn!(%source, "dbus proxy accept failed");
                    break;
                }
            },
        }
    }
    shutdown.cancel();
    connections.abort_all();
    while connections.join_next().await.is_some() {}
    drop(listener);
}

fn method_reply(
    endian: Endian,
    serial: u32,
    reply_serial: u32,
    destination: &str,
    sender: &str,
) -> Message {
    let mut reply = Message::new(endian, MSG_METHOD_RETURN, serial);
    reply.set_field_u32(FIELD_REPLY_SERIAL, reply_serial);
    reply.set_field_str(FIELD_DESTINATION, destination);
    reply.set_field_str(FIELD_SENDER, sender);
    reply
}

fn hello_reply(request: &Message, client_name: &str, serial: u32) -> Message {
    let mut reply = method_reply(
        request.endian,
        serial,
        request.serial,
        client_name,
        DBUS_DRIVER,
    );
    reply.set_signature("s");
    reply.body = encode_body_string(request.endian, client_name);
    reply
}

fn name_acquired_signal(endian: Endian, client_name: &str, serial: u32) -> Message {
    let mut signal = Message::new(endian, MSG_SIGNAL, serial);
    signal.set_field_str(FIELD_PATH, "/org/freedesktop/DBus");
    signal.set_field_str(FIELD_INTERFACE, DBUS_DRIVER);
    signal.set_field_str(FIELD_MEMBER, "NameAcquired");
    signal.set_field_str(FIELD_DESTINATION, client_name);
    signal.set_field_str(FIELD_SENDER, DBUS_DRIVER);
    signal.set_signature("s");
    signal.body = encode_body_string(endian, client_name);
    signal
}

fn is_allowed_secret_call(message: &Message) -> bool {
    let Some(destination) = message.field_str(FIELD_DESTINATION) else {
        return false;
    };
    if destination != SECRETS_DEST {
        return false;
    }
    let Some(path) = message.field_str(FIELD_PATH) else {
        return false;
    };
    if path != SECRETS_PATH && !path.starts_with("/org/freedesktop/secrets/") {
        return false;
    }
    let Some(interface) = message.field_str(FIELD_INTERFACE) else {
        return false;
    };
    let Some(member) = message.field_str(FIELD_MEMBER) else {
        return false;
    };
    if member.is_empty() {
        return false;
    }
    if interface.starts_with("org.freedesktop.Secret.") {
        return true;
    }
    match interface.as_str() {
        "org.freedesktop.DBus.Properties" => matches!(member.as_str(), "Get" | "Set" | "GetAll"),
        "org.freedesktop.DBus.Introspectable" => member == "Introspect",
        "org.freedesktop.DBus.Peer" => matches!(member.as_str(), "Ping" | "GetMachineId"),
        _ => false,
    }
}

fn is_allowed_secret_signal(message: &Message, secrets_owner: Option<&str>) -> bool {
    let Some(secrets_owner) = secrets_owner else {
        return false;
    };
    if message.field_str(FIELD_SENDER).as_deref() != Some(secrets_owner) {
        return false;
    }
    let Some(path) = message.field_str(FIELD_PATH) else {
        return false;
    };
    if path != SECRETS_PATH && !path.starts_with("/org/freedesktop/secrets/") {
        return false;
    }
    let Some(interface) = message.field_str(FIELD_INTERFACE) else {
        return false;
    };
    if interface.starts_with("org.freedesktop.Secret.") {
        return true;
    }
    interface == "org.freedesktop.DBus.Properties"
        && message.field_str(FIELD_MEMBER).as_deref() == Some("PropertiesChanged")
}

fn access_denied_reply(request: &Message, serial: u32, client_name: &str) -> Message {
    let destination = request
        .field_str(FIELD_DESTINATION)
        .unwrap_or_else(|| "(none)".to_string());
    let interface = request
        .field_str(FIELD_INTERFACE)
        .unwrap_or_else(|| "(none)".to_string());
    let member = request
        .field_str(FIELD_MEMBER)
        .unwrap_or_else(|| "(none)".to_string());
    let reason = format!(
        "keyring proxy denied destination={destination} interface={interface} member={member}"
    );
    let mut reply = Message::new(request.endian, MSG_ERROR, serial);
    reply.set_field_str(FIELD_ERROR_NAME, ACCESS_DENIED);
    reply.set_field_u32(FIELD_REPLY_SERIAL, request.serial);
    reply.set_field_str(FIELD_DESTINATION, client_name);
    reply.set_field_str(FIELD_SENDER, DBUS_DRIVER);
    reply.set_signature("s");
    reply.body = encode_body_string(request.endian, &reason);
    reply
}

#[derive(Debug)]
struct ProxyState {
    outbound_serial: u32,
    next_host_serial: u32,
    pending: HashMap<u32, u32>,
    hello_done: bool,
}

impl ProxyState {
    fn new() -> Self {
        Self {
            outbound_serial: 1,
            next_host_serial: 4,
            pending: HashMap::new(),
            hello_done: false,
        }
    }

    fn next_outbound_serial(&mut self) -> u32 {
        let serial = self.outbound_serial;
        self.outbound_serial = self.outbound_serial.wrapping_add(1).max(1);
        serial
    }

    fn next_host_serial(&mut self) -> u32 {
        let serial = self.next_host_serial;
        self.next_host_serial = self.next_host_serial.wrapping_add(1).max(1);
        serial
    }
}

async fn write_client_messages(
    mut writer: OwnedWriteHalf,
    mut messages: mpsc::UnboundedReceiver<Message>,
) -> io::Result<()> {
    while let Some(message) = messages.recv().await {
        write_message(&mut writer, &message).await?;
    }
    Ok(())
}

fn queue_client_message(
    sender: &mpsc::UnboundedSender<Message>,
    message: Message,
) -> io::Result<()> {
    sender.send(message).map_err(|_| {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            "client writer task is no longer running",
        )
    })
}

async fn client_to_host(
    mut client_reader: BufReader<OwnedReadHalf>,
    mut host_writer: OwnedWriteHalf,
    client_tx: mpsc::UnboundedSender<Message>,
    state: Arc<Mutex<ProxyState>>,
    client_name: String,
) -> io::Result<()> {
    loop {
        let Some(mut message) = read_message(&mut client_reader).await? else {
            return Ok(());
        };
        if message.msg_type != MSG_METHOD_CALL {
            let reply_serial = {
                let mut state = state.lock().unwrap();
                state.next_outbound_serial()
            };
            let reply = access_denied_reply(&message, reply_serial, &client_name);
            queue_client_message(&client_tx, reply)?;
            continue;
        }
        let destination = message.field_str(FIELD_DESTINATION);
        let interface = message.field_str(FIELD_INTERFACE);
        let member = message.field_str(FIELD_MEMBER);
        let is_driver = destination.as_deref() == Some(DBUS_DRIVER)
            || (destination.is_none() && interface.as_deref() == Some(DBUS_DRIVER));
        if is_driver
            && interface.as_deref() == Some(DBUS_DRIVER)
            && member.as_deref() == Some("Hello")
        {
            let replies = {
                let mut state = state.lock().unwrap();
                if state.hello_done {
                    None
                } else {
                    state.hello_done = true;
                    let hello_serial = state.next_outbound_serial();
                    let reply = hello_reply(&message, &client_name, hello_serial);
                    let signal_serial = state.next_outbound_serial();
                    let signal = name_acquired_signal(message.endian, &client_name, signal_serial);
                    Some((reply, signal))
                }
            };
            if let Some((reply, signal)) = replies {
                queue_client_message(&client_tx, reply)?;
                queue_client_message(&client_tx, signal)?;
                continue;
            }
        }
        if is_driver
            && interface.as_deref() == Some(DBUS_DRIVER)
            && matches!(member.as_deref(), Some("AddMatch" | "RemoveMatch"))
        {
            let reply_serial = {
                let mut state = state.lock().unwrap();
                state.next_outbound_serial()
            };
            let reply = method_reply(
                message.endian,
                reply_serial,
                message.serial,
                &client_name,
                DBUS_DRIVER,
            );
            queue_client_message(&client_tx, reply)?;
            continue;
        }
        if !is_allowed_secret_call(&message) {
            let reply_serial = {
                let mut state = state.lock().unwrap();
                state.next_outbound_serial()
            };
            let reply = access_denied_reply(&message, reply_serial, &client_name);
            queue_client_message(&client_tx, reply)?;
            continue;
        }
        let host_serial = {
            let mut state = state.lock().unwrap();
            let host_serial = state.next_host_serial();
            state.pending.insert(host_serial, message.serial);
            host_serial
        };
        message.serial = host_serial;
        message.remove_field(FIELD_SENDER);
        write_message(&mut host_writer, &message).await?;
    }
}

async fn host_to_client(
    mut host_reader: HostReader,
    client_tx: mpsc::UnboundedSender<Message>,
    state: Arc<Mutex<ProxyState>>,
    client_name: String,
    secrets_owner: Option<String>,
) -> io::Result<()> {
    loop {
        let Some(mut message) = read_message(&mut host_reader).await? else {
            return Ok(());
        };
        if message.msg_type == MSG_SIGNAL {
            if is_allowed_secret_signal(&message, secrets_owner.as_deref()) {
                if message.field(FIELD_DESTINATION).is_some() {
                    message.set_field_str(FIELD_DESTINATION, &client_name);
                }
                queue_client_message(&client_tx, message)?;
            }
            continue;
        }
        if !matches!(message.msg_type, MSG_METHOD_RETURN | MSG_ERROR) {
            continue;
        }
        let Some(reply_serial) = message.field_u32(FIELD_REPLY_SERIAL) else {
            continue;
        };
        let client_serial = {
            let mut state = state.lock().unwrap();
            state.pending.remove(&reply_serial)
        };
        let Some(client_serial) = client_serial else {
            continue;
        };
        message.set_field_u32(FIELD_REPLY_SERIAL, client_serial);
        message.set_field_str(FIELD_DESTINATION, &client_name);
        queue_client_message(&client_tx, message)?;
    }
}

async fn serve_connection(
    stream: UnixStream,
    host_path: PathBuf,
    client_name: String,
    shutdown: CancellationToken,
) {
    let peer_uid = match stream.peer_cred() {
        Ok(credentials) => credentials.uid(),
        Err(source) => {
            tracing::warn!(%source, "dbus proxy could not read client peer credentials");
            return;
        }
    };
    let (read_half, mut client_writer) = stream.into_split();
    if peer_uid != current_uid() {
        let _ = write_auth_line(&mut client_writer, "REJECTED EXTERNAL").await;
        return;
    }
    let mut client_reader = BufReader::new(read_half);
    if accept_client_auth(&mut client_reader, &mut client_writer, peer_uid)
        .await
        .is_err()
    {
        return;
    }
    let (mut host_reader, mut host_writer) = match connect_host(&host_path).await {
        Ok(pair) => pair,
        Err(_) => {
            tracing::warn!("dbus proxy could not connect to host bus");
            return;
        }
    };
    let secrets_owner = match host_hello(&mut host_reader, &mut host_writer).await {
        Ok(owner) => owner,
        Err(_) => {
            tracing::warn!("dbus proxy host Hello failed");
            return;
        }
    };

    let state = Arc::new(Mutex::new(ProxyState::new()));
    let (client_tx, client_rx) = mpsc::unbounded_channel();
    let mut tasks = JoinSet::new();
    tasks.spawn(write_client_messages(client_writer, client_rx));
    tasks.spawn(client_to_host(
        client_reader,
        host_writer,
        client_tx.clone(),
        Arc::clone(&state),
        client_name.clone(),
    ));
    tasks.spawn(host_to_client(
        host_reader,
        client_tx,
        state,
        client_name,
        secrets_owner,
    ));

    tokio::select! {
        _ = shutdown.cancelled() => {}
        _ = tasks.join_next(), if !tasks.is_empty() => {}
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::AsyncBufReadExt;
    use tokio::net::UnixStream;
    use tokio::sync::mpsc;

    const TEST_SECRETS_OWNER: &str = ":1.4242";
    const TEST_SPOOF_SENDER: &str = ":1.9999";

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum TE {
        Little,
        Big,
    }

    impl TE {
        fn byte(self) -> u8 {
            match self {
                Self::Little => b'l',
                Self::Big => b'B',
            }
        }
        fn u32(self, value: u32) -> [u8; 4] {
            match self {
                Self::Little => value.to_le_bytes(),
                Self::Big => value.to_be_bytes(),
            }
        }
        fn read_u32(self, bytes: &[u8]) -> u32 {
            let arr = [bytes[0], bytes[1], bytes[2], bytes[3]];
            match self {
                Self::Little => u32::from_le_bytes(arr),
                Self::Big => u32::from_be_bytes(arr),
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    enum TField {
        Str(u8, String),
        U32(u8, u32),
        Sig(u8, String),
    }

    impl TField {
        fn code(&self) -> u8 {
            match self {
                Self::Str(code, _) | Self::U32(code, _) | Self::Sig(code, _) => *code,
            }
        }
    }

    #[derive(Clone, Debug)]
    struct TMsg {
        endian: TE,
        kind: u8,
        flags: u8,
        serial: u32,
        fields: Vec<TField>,
        body: Vec<u8>,
    }

    impl TMsg {
        fn new(endian: TE, kind: u8, serial: u32) -> Self {
            Self {
                endian,
                kind,
                flags: 0,
                serial,
                fields: Vec::new(),
                body: Vec::new(),
            }
        }
        #[allow(clippy::too_many_arguments)]
        fn method_call(
            endian: TE,
            serial: u32,
            dest: &str,
            path: &str,
            interface: &str,
            member: &str,
            signature: &str,
            body: Vec<u8>,
        ) -> Self {
            let mut msg = Self::new(endian, 1, serial);
            msg.fields.push(TField::Str(1, path.to_string()));
            msg.fields.push(TField::Str(2, interface.to_string()));
            msg.fields.push(TField::Str(3, member.to_string()));
            msg.fields.push(TField::Str(6, dest.to_string()));
            if !signature.is_empty() {
                msg.fields.push(TField::Sig(8, signature.to_string()));
            }
            msg.body = body;
            msg
        }
        fn reply(endian: TE, serial: u32, reply_serial: u32, dest: &str, sender: &str) -> Self {
            let mut msg = Self::new(endian, 2, serial);
            msg.fields.push(TField::U32(5, reply_serial));
            msg.fields.push(TField::Str(6, dest.to_string()));
            msg.fields.push(TField::Str(7, sender.to_string()));
            msg
        }
        fn get_str(&self, code: u8) -> Option<&str> {
            self.fields.iter().find_map(|field| match field {
                TField::Str(c, s) if *c == code => Some(s.as_str()),
                _ => None,
            })
        }
        fn get_u32(&self, code: u8) -> Option<u32> {
            self.fields.iter().find_map(|field| match field {
                TField::U32(c, v) if *c == code => Some(*v),
                _ => None,
            })
        }
    }

    fn t_encode_string(endian: TE, s: &str) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&endian.u32(s.len() as u32));
        out.extend_from_slice(s.as_bytes());
        out.push(0);
        out
    }

    fn t_decode_string(endian: TE, body: &[u8]) -> String {
        assert!(body.len() >= 5);
        let len = endian.read_u32(&body[..4]) as usize;
        assert!(body.len() > 4 + len);
        String::from_utf8(body[4..4 + len].to_vec()).unwrap()
    }

    fn t_align(offset: usize, align: usize) -> usize {
        (offset + align - 1) & !(align - 1)
    }

    fn t_encode(msg: &TMsg) -> Vec<u8> {
        let mut out = vec![msg.endian.byte(), msg.kind, msg.flags, 1];
        out.extend_from_slice(&msg.endian.u32(msg.body.len() as u32));
        out.extend_from_slice(&msg.endian.u32(msg.serial));
        let len_pos = out.len();
        out.extend_from_slice(&[0; 4]);
        for field in &msg.fields {
            let aligned = t_align(out.len(), 8);
            out.resize(aligned, 0);
            out.push(field.code());
            match field {
                TField::Str(_, s) => {
                    out.push(1);
                    out.push(b's');
                    out.push(0);
                    let aligned = t_align(out.len(), 4);
                    out.resize(aligned, 0);
                    out.extend_from_slice(&msg.endian.u32(s.len() as u32));
                    out.extend_from_slice(s.as_bytes());
                    out.push(0);
                }
                TField::U32(_, v) => {
                    out.push(1);
                    out.push(b'u');
                    out.push(0);
                    let aligned = t_align(out.len(), 4);
                    out.resize(aligned, 0);
                    out.extend_from_slice(&msg.endian.u32(*v));
                }
                TField::Sig(_, s) => {
                    out.push(1);
                    out.push(b'g');
                    out.push(0);
                    out.push(s.len() as u8);
                    out.extend_from_slice(s.as_bytes());
                    out.push(0);
                }
            }
        }
        let len = (out.len() - (len_pos + 4)) as u32;
        out[len_pos..len_pos + 4].copy_from_slice(&msg.endian.u32(len));
        let header_end = t_align(out.len(), 8);
        out.resize(header_end, 0);
        out.extend_from_slice(&msg.body);
        out
    }

    async fn t_try_read_msg<R: AsyncRead + Unpin>(reader: &mut R) -> io::Result<Option<TMsg>> {
        let mut fixed = [0u8; 16];
        let mut got = 0;
        while got < fixed.len() {
            let n = reader.read(&mut fixed[got..]).await?;
            if n == 0 {
                if got == 0 {
                    return Ok(None);
                }
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "truncated test D-Bus header",
                ));
            }
            got += n;
        }
        let endian = match fixed[0] {
            b'l' => TE::Little,
            b'B' => TE::Big,
            _ => panic!("bad endian in test reader"),
        };
        let kind = fixed[1];
        let flags = fixed[2];
        let body_len = endian.read_u32(&fixed[4..8]) as usize;
        let serial = endian.read_u32(&fixed[8..12]);
        let array_len = endian.read_u32(&fixed[12..16]) as usize;
        let mut field_bytes = vec![0; array_len];
        reader.read_exact(&mut field_bytes).await?;
        let mut fields = Vec::new();
        let end = 16 + array_len;
        let mut cursor = 16;
        while cursor < end {
            cursor = t_align(cursor, 8);
            if cursor >= end {
                break;
            }
            let code = field_bytes[cursor - 16];
            cursor += 1;
            let sig_len = field_bytes[cursor - 16] as usize;
            cursor += 1;
            let sig = String::from_utf8(field_bytes[cursor - 16..cursor - 16 + sig_len].to_vec())
                .unwrap();
            cursor += sig_len;
            assert_eq!(field_bytes[cursor - 16], 0);
            cursor += 1;
            let align = match sig.as_str() {
                "g" | "y" | "b" => 1,
                "n" | "q" => 2,
                _ => 4,
            };
            cursor = t_align(cursor, align);
            match sig.as_str() {
                "s" | "o" => {
                    let len = endian.read_u32(&field_bytes[cursor - 16..cursor - 12]) as usize;
                    let start = cursor - 16 + 4;
                    let s = String::from_utf8(field_bytes[start..start + len].to_vec()).unwrap();
                    cursor += 4 + len + 1;
                    fields.push(TField::Str(code, s));
                }
                "u" => {
                    let v = endian.read_u32(&field_bytes[cursor - 16..cursor - 12]);
                    cursor += 4;
                    fields.push(TField::U32(code, v));
                }
                "g" => {
                    let len = field_bytes[cursor - 16] as usize;
                    let start = cursor - 16 + 1;
                    let s = String::from_utf8(field_bytes[start..start + len].to_vec()).unwrap();
                    cursor += 1 + len + 1;
                    fields.push(TField::Sig(code, s));
                }
                other => panic!("unsupported test field sig {other}"),
            }
        }
        let header_end = t_align(16 + array_len, 8);
        let pad = header_end - (16 + array_len);
        let mut tail = vec![0; pad + body_len];
        if !tail.is_empty() {
            reader.read_exact(&mut tail).await?;
        }
        let body = tail.split_off(pad);
        Ok(Some(TMsg {
            endian,
            kind,
            flags,
            serial,
            fields,
            body,
        }))
    }

    async fn t_read_msg<R: AsyncRead + Unpin>(reader: &mut R) -> Option<TMsg> {
        t_try_read_msg(reader).await.unwrap()
    }

    async fn t_write_msg<W: AsyncWrite + Unpin>(writer: &mut W, msg: &TMsg) {
        writer.write_all(&t_encode(msg)).await.unwrap();
        writer.flush().await.unwrap();
    }

    async fn t_write_locked(writer: &Arc<tokio::sync::Mutex<OwnedWriteHalf>>, msg: &TMsg) {
        let mut guard = writer.lock().await;
        t_write_msg(&mut *guard, msg).await;
    }

    fn t_secret_signal(endian: TE, serial: u32, sender: &str, body_path: &str) -> TMsg {
        let mut signal = TMsg::new(endian, MSG_SIGNAL, serial);
        signal.fields.push(TField::Str(1, SECRETS_PATH.to_string()));
        signal
            .fields
            .push(TField::Str(2, "org.freedesktop.Secret.Service".to_string()));
        signal
            .fields
            .push(TField::Str(3, "CollectionCreated".to_string()));
        signal.fields.push(TField::Str(7, sender.to_string()));
        signal.fields.push(TField::Sig(8, "o".to_string()));
        signal.body = t_encode_string(endian, body_path);
        signal
    }

    async fn t_read_line<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> String {
        let mut line = String::new();
        reader.read_line(&mut line).await.unwrap();
        line
    }

    #[derive(Clone, Debug)]
    struct ReceivedCall {
        destination: Option<String>,
        path: Option<String>,
        interface: Option<String>,
        member: Option<String>,
        body: Vec<u8>,
    }

    struct FakeBus {
        _dir: tempfile::TempDir,
        host_socket: PathBuf,
        proxy_socket: PathBuf,
        received: mpsc::UnboundedReceiver<ReceivedCall>,
        add_matches: mpsc::UnboundedReceiver<String>,
        closed: mpsc::UnboundedReceiver<()>,
        signal_tx: tokio::sync::broadcast::Sender<TMsg>,
        join: JoinHandle<()>,
    }

    impl FakeBus {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let host_socket = dir.path().join("host.sock");
            let proxy_socket = dir.path().join("sandbox").join("bus.sock");
            let listener = tokio::net::UnixListener::bind(&host_socket).unwrap();
            let (tx, received) = mpsc::unbounded_channel();
            let (add_match_tx, add_matches) = mpsc::unbounded_channel();
            let (closed_tx, closed) = mpsc::unbounded_channel();
            let (signal_tx, _) = tokio::sync::broadcast::channel(16);
            let store = Arc::new(std::sync::Mutex::new(None));
            let job_store = Arc::clone(&store);
            let job_signal_tx = signal_tx.clone();
            let join = tokio::spawn(async move {
                let mut next_name = 500u64;
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let unique = format!(":1.{}", next_name);
                    next_name += 1;
                    let tx = tx.clone();
                    let add_match_tx = add_match_tx.clone();
                    let signal_rx = job_signal_tx.subscribe();
                    let closed_tx = closed_tx.clone();
                    let store = Arc::clone(&job_store);
                    tokio::spawn(async move {
                        fake_connection(stream, unique, tx, add_match_tx, signal_rx, store).await;
                        let _ = closed_tx.send(());
                    });
                }
            });
            Self {
                _dir: dir,
                host_socket,
                proxy_socket,
                received,
                add_matches,
                closed,
                signal_tx,
                join,
            }
        }

        async fn next_add_match(&mut self) -> String {
            tokio::time::timeout(Duration::from_secs(5), self.add_matches.recv())
                .await
                .expect("timed out waiting for host AddMatch")
                .expect("host AddMatch channel closed")
        }

        fn broadcast_signal(&self, signal: TMsg) {
            let _ = self.signal_tx.send(signal);
        }

        fn host_address(&self) -> String {
            format!("unix:path={}", self.host_socket.display())
        }

        async fn next_call(&mut self) -> ReceivedCall {
            tokio::time::timeout(Duration::from_secs(5), self.received.recv())
                .await
                .expect("timed out waiting for host call")
                .expect("host call channel closed")
        }

        async fn expect_host_connection_closed(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), self.closed.recv())
                .await
                .expect("timed out waiting for host connection close")
                .expect("host close channel closed");
        }
    }

    impl Drop for FakeBus {
        fn drop(&mut self) {
            self.join.abort();
        }
    }

    async fn fake_connection(
        stream: UnixStream,
        unique_name: String,
        tx: mpsc::UnboundedSender<ReceivedCall>,
        add_match_tx: mpsc::UnboundedSender<String>,
        mut signal_rx: tokio::sync::broadcast::Receiver<TMsg>,
        store: Arc<std::sync::Mutex<Option<Vec<u8>>>>,
    ) {
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);
        let first = t_read_line(&mut reader).await;
        assert!(
            first.trim_start_matches('\0').starts_with("AUTH EXTERNAL"),
            "unexpected proxy auth line"
        );
        writer.write_all(b"OK test-guid\r\n").await.unwrap();
        writer.flush().await.unwrap();
        loop {
            let line = t_read_line(&mut reader).await;
            if line == "BEGIN\r\n" {
                break;
            }
            if line.starts_with("NEGOTIATE_UNIX_FD") {
                writer.write_all(b"ERROR\r\n").await.unwrap();
            }
        }
        let writer = Arc::new(tokio::sync::Mutex::new(writer));
        let control = {
            let writer = Arc::clone(&writer);
            tokio::spawn(async move {
                while let Ok(signal) = signal_rx.recv().await {
                    let bytes = t_encode(&signal);
                    let mut guard = writer.lock().await;
                    if guard.write_all(&bytes).await.is_ok() {
                        let _ = guard.flush().await;
                    }
                }
            })
        };
        while let Ok(Some(msg)) = t_try_read_msg(&mut reader).await {
            if msg.kind == MSG_METHOD_CALL {
                let destination = msg.get_str(6).map(ToOwned::to_owned);
                let path = msg.get_str(1).map(ToOwned::to_owned);
                let interface = msg.get_str(2).map(ToOwned::to_owned);
                let member = msg.get_str(3).map(ToOwned::to_owned);
                if destination.as_deref() == Some(DBUS_DRIVER) && member.as_deref() == Some("Hello")
                {
                    tx.send(ReceivedCall {
                        destination: destination.clone(),
                        path: path.clone(),
                        interface: interface.clone(),
                        member: member.clone(),
                        body: msg.body.clone(),
                    })
                    .unwrap();
                    let mut reply =
                        TMsg::reply(msg.endian, 1, msg.serial, &unique_name, DBUS_DRIVER);
                    reply.fields.push(TField::Sig(8, "s".to_string()));
                    reply.body = t_encode_string(msg.endian, &unique_name);
                    t_write_locked(&writer, &reply).await;
                    continue;
                }
                if destination.as_deref() == Some(DBUS_DRIVER)
                    && interface.as_deref() == Some(DBUS_DRIVER)
                    && member.as_deref() == Some("GetNameOwner")
                {
                    let mut reply =
                        TMsg::reply(msg.endian, 2, msg.serial, &unique_name, DBUS_DRIVER);
                    reply.fields.push(TField::Sig(8, "s".to_string()));
                    reply.body = t_encode_string(msg.endian, TEST_SECRETS_OWNER);
                    t_write_locked(&writer, &reply).await;
                    continue;
                }
                let is_secret = destination.as_deref() == Some(SECRETS_DEST)
                    && path.as_deref().is_some_and(|p| {
                        p == SECRETS_PATH || p.starts_with("/org/freedesktop/secrets/")
                    });
                if destination.as_deref() == Some(DBUS_DRIVER)
                    && matches!(member.as_deref(), Some("AddMatch" | "RemoveMatch"))
                {
                    if member.as_deref() == Some("AddMatch") {
                        add_match_tx
                            .send(t_decode_string(msg.endian, &msg.body))
                            .unwrap();
                    }
                    let reply = TMsg::reply(msg.endian, 3, msg.serial, &unique_name, DBUS_DRIVER);
                    t_write_locked(&writer, &reply).await;
                    continue;
                }
                tx.send(ReceivedCall {
                    destination,
                    path,
                    interface,
                    member: member.clone(),
                    body: msg.body.clone(),
                })
                .unwrap();
                if !is_secret {
                    let mut err = TMsg::new(msg.endian, MSG_ERROR, msg.serial);
                    err.fields.push(TField::Str(
                        4,
                        "org.freedesktop.DBus.Error.UnknownObject".to_string(),
                    ));
                    err.fields.push(TField::U32(5, msg.serial));
                    err.fields.push(TField::Str(6, unique_name.clone()));
                    t_write_locked(&writer, &err).await;
                    continue;
                }
                match member.as_deref() {
                    Some("CreateItem") => {
                        *store.lock().unwrap() = Some(msg.body.clone());
                        let mut reply =
                            TMsg::reply(msg.endian, 2, msg.serial, &unique_name, SECRETS_DEST);
                        reply.fields.push(TField::Sig(8, "s".to_string()));
                        reply.body = t_encode_string(
                            msg.endian,
                            "/org/freedesktop/secrets/collection/login/1",
                        );
                        t_write_locked(&writer, &reply).await;
                    }
                    Some("GetSecret") => {
                        let stored = store.lock().unwrap().clone().unwrap_or_default();
                        let mut reply =
                            TMsg::reply(msg.endian, 2, msg.serial, &unique_name, SECRETS_DEST);
                        reply.fields.push(TField::Sig(8, "s".to_string()));
                        reply.body = stored;
                        t_write_locked(&writer, &reply).await;
                    }
                    Some("TriggerSignal") => {
                        let mut unrelated = TMsg::new(msg.endian, MSG_SIGNAL, 3);
                        unrelated
                            .fields
                            .push(TField::Str(1, "/org/freedesktop/Notifications".to_string()));
                        unrelated
                            .fields
                            .push(TField::Str(2, "org.freedesktop.Notifications".to_string()));
                        unrelated
                            .fields
                            .push(TField::Str(3, "NotificationClosed".to_string()));
                        unrelated
                            .fields
                            .push(TField::Str(7, "org.freedesktop.Notifications".to_string()));
                        t_write_locked(&writer, &unrelated).await;

                        let spoofed_signal = t_secret_signal(
                            msg.endian,
                            39,
                            TEST_SPOOF_SENDER,
                            "/org/freedesktop/secrets/collection/spoofed",
                        );
                        t_write_locked(&writer, &spoofed_signal).await;

                        let secret_signal = t_secret_signal(
                            msg.endian,
                            4,
                            TEST_SECRETS_OWNER,
                            "/org/freedesktop/secrets/collection/new",
                        );
                        t_write_locked(&writer, &secret_signal).await;

                        let mut reply =
                            TMsg::reply(msg.endian, 2, msg.serial, &unique_name, SECRETS_DEST);
                        reply.fields.push(TField::Sig(8, "s".to_string()));
                        reply.body = t_encode_string(msg.endian, "ok");
                        t_write_locked(&writer, &reply).await;
                    }
                    Some("CloseHostConnection") => {
                        break;
                    }
                    _ => {
                        let reply =
                            TMsg::reply(msg.endian, 2, msg.serial, &unique_name, SECRETS_DEST);
                        t_write_locked(&writer, &reply).await;
                    }
                }
            }
        }
        control.abort();
        drop(writer);
    }

    struct TestClient {
        reader: BufReader<OwnedReadHalf>,
        writer: OwnedWriteHalf,
        endian: TE,
        unique_name: String,
        next_serial: u32,
    }

    impl TestClient {
        async fn connect_and_hello(proxy_socket: &Path) -> Self {
            let stream = UnixStream::connect(proxy_socket).await.unwrap();
            let (read_half, mut writer) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let uid = unsafe { libc::geteuid() };
            let uid_hex = hex_encode(uid.to_string().as_bytes());
            writer
                .write_all(format!("\0AUTH EXTERNAL {uid_hex}\r\n").as_bytes())
                .await
                .unwrap();
            writer.flush().await.unwrap();
            let ok = t_read_line(&mut reader).await;
            assert!(ok.starts_with("OK "), "auth failed: {ok:?}");
            writer.write_all(b"BEGIN\r\n").await.unwrap();
            writer.flush().await.unwrap();

            let hello = TMsg::method_call(
                TE::Little,
                1,
                DBUS_DRIVER,
                "/org/freedesktop/DBus",
                DBUS_DRIVER,
                "Hello",
                "",
                Vec::new(),
            );
            t_write_msg(&mut writer, &hello).await;
            let unique_name = loop {
                let msg = t_read_msg(&mut reader)
                    .await
                    .expect("closed before Hello reply");
                if msg.kind == 2 && msg.get_u32(5) == Some(1) {
                    break t_decode_string(msg.endian, &msg.body);
                }
                if msg.kind == 4 {
                    continue;
                }
                panic!("unexpected message before Hello reply: {msg:?}");
            };
            let acquired = tokio::time::timeout(Duration::from_secs(5), t_read_msg(&mut reader))
                .await
                .expect("timed out waiting for NameAcquired")
                .expect("closed before NameAcquired");
            assert_eq!(acquired.kind, MSG_SIGNAL);
            assert_eq!(acquired.get_str(3), Some("NameAcquired"));
            Self {
                reader,
                writer,
                endian: TE::Little,
                unique_name,
                next_serial: 2,
            }
        }

        async fn send(&mut self, msg: &TMsg) {
            t_write_msg(&mut self.writer, msg).await;
            self.next_serial = self.next_serial.max(msg.serial + 1);
        }

        async fn call(
            &mut self,
            dest: &str,
            path: &str,
            interface: &str,
            member: &str,
            body: Vec<u8>,
        ) -> TMsg {
            let serial = self.next_serial;
            self.next_serial += 1;
            let msg =
                TMsg::method_call(self.endian, serial, dest, path, interface, member, "", body);
            self.send(&msg).await;
            self.read_reply(serial).await
        }

        async fn read_msg(&mut self) -> TMsg {
            tokio::time::timeout(Duration::from_secs(5), t_read_msg(&mut self.reader))
                .await
                .expect("timed out waiting for proxy")
                .expect("proxy closed connection")
        }

        async fn read_reply(&mut self, reply_serial: u32) -> TMsg {
            loop {
                let msg = self.read_msg().await;
                if matches!(msg.kind, 2 | 3) && msg.get_u32(5) == Some(reply_serial) {
                    return msg;
                }
            }
        }

        async fn expect_closed(&mut self) {
            let next =
                tokio::time::timeout(Duration::from_secs(5), t_try_read_msg(&mut self.reader))
                    .await
                    .expect("timed out waiting for close");
            assert!(
                matches!(next, Ok(None) | Err(_)),
                "expected closed connection, got {next:?}"
            );
        }
    }

    #[tokio::test]
    async fn authenticates_client_and_answers_hello_with_local_unique_name() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let client = TestClient::connect_and_hello(proxy.socket_path()).await;
        assert!(client.unique_name.starts_with(":1."));

        // The proxy must have authenticated to and Hello'd the host per client.
        let hello = bus.next_call().await;
        assert_eq!(hello.destination.as_deref(), Some(DBUS_DRIVER));
        assert_eq!(hello.member.as_deref(), Some("Hello"));
        assert_eq!(hello.interface.as_deref(), Some(DBUS_DRIVER));

        let socket_path = proxy.socket_path().to_path_buf();
        proxy.shutdown().await.unwrap();
        assert!(!socket_path.exists());
    }

    #[tokio::test]
    async fn forwards_store_and_lookup_secret_round_trip() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let secret_payload = b"\x04opaque-secret-payload\x00with bytes".to_vec();
        let create = client
            .call(
                SECRETS_DEST,
                SECRETS_PATH,
                "org.freedesktop.Secret.Service",
                "CreateItem",
                secret_payload.clone(),
            )
            .await;
        assert_eq!(create.kind, 2);
        assert_eq!(
            t_decode_string(create.endian, &create.body),
            "/org/freedesktop/secrets/collection/login/1"
        );
        let store_call = bus.next_call().await;
        assert_eq!(store_call.destination.as_deref(), Some(SECRETS_DEST));
        assert_eq!(
            store_call.interface.as_deref(),
            Some("org.freedesktop.Secret.Service")
        );
        assert_eq!(store_call.member.as_deref(), Some("CreateItem"));
        assert_eq!(store_call.body, secret_payload);

        let lookup = client
            .call(
                SECRETS_DEST,
                "/org/freedesktop/secrets/collection/login",
                "org.freedesktop.Secret.Item",
                "GetSecret",
                Vec::new(),
            )
            .await;
        assert_eq!(lookup.kind, 2);
        assert_eq!(lookup.body, secret_payload);
        let lookup_call = bus.next_call().await;
        assert_eq!(lookup_call.member.as_deref(), Some("GetSecret"));
        assert_eq!(
            lookup_call.path.as_deref(),
            Some("/org/freedesktop/secrets/collection/login")
        );

        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_out_of_scope_calls_with_dbus_error_and_no_secret_leak() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let secret = "TOP_SECRET_MUST_NOT_LEAK";
        let cases = [
            (
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "org.freedesktop.Notifications",
                "Notify",
            ),
            (
                SECRETS_DEST,
                SECRETS_PATH,
                "org.freedesktop.Notifications",
                "Notify",
            ),
            (
                SECRETS_DEST,
                SECRETS_PATH,
                "org.freedesktop.DBus.Properties",
                "Notify",
            ),
            (
                SECRETS_DEST,
                "/org/freedesktop/Notifications",
                "org.freedesktop.Secret.Service",
                "OpenSession",
            ),
            (
                DBUS_DRIVER,
                "/org/freedesktop/DBus",
                DBUS_DRIVER,
                "ListNames",
            ),
        ];
        for (dest, path, interface, member) in cases {
            let mut body = Vec::new();
            body.extend_from_slice(secret.as_bytes());
            let reply = client.call(dest, path, interface, member, body).await;
            assert_eq!(reply.kind, MSG_ERROR, "case {dest} {interface} {member}");
            assert_eq!(reply.get_str(4), Some(ACCESS_DENIED));
            let reason = t_decode_string(reply.endian, &reply.body);
            assert!(
                reason.contains(dest),
                "reason should name destination: {reason}"
            );
            assert!(
                reason.contains(interface),
                "reason should name interface: {reason}"
            );
            assert!(
                reason.contains(member),
                "reason should name member: {reason}"
            );
            assert!(!reason.contains(secret), "secret leaked in error: {reason}");
            assert!(!reply
                .body
                .windows(secret.len())
                .any(|w| w == secret.as_bytes()));
        }
        // Refused calls must never reach the host bus.
        assert!(
            tokio::time::timeout(Duration::from_millis(150), bus.received.recv())
                .await
                .is_err(),
            "out-of-scope call was forwarded to host"
        );

        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn answers_add_match_and_remove_match_locally() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let rule = b"type='signal',interface='org.freedesktop.Secret.Service'".to_vec();
        for member in ["AddMatch", "RemoveMatch"] {
            let serial = client.next_serial;
            client.next_serial += 1;
            let msg = TMsg::method_call(
                TE::Little,
                serial,
                DBUS_DRIVER,
                "/org/freedesktop/DBus",
                DBUS_DRIVER,
                member,
                "",
                rule.clone(),
            );
            client.send(&msg).await;
            let reply = client.read_reply(serial).await;
            assert_eq!(
                reply.kind, MSG_METHOD_RETURN,
                "{member} should succeed locally"
            );
            assert_eq!(reply.get_str(6), Some(client.unique_name.as_str()));
            assert!(reply.body.is_empty());
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), bus.received.recv())
                .await
                .is_err(),
            "bus plumbing must not be forwarded to host"
        );
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn relays_only_scoped_secret_service_signals() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let serial = client.next_serial;
        client.next_serial += 1;
        let trigger = TMsg::method_call(
            TE::Little,
            serial,
            SECRETS_DEST,
            SECRETS_PATH,
            "org.freedesktop.Secret.Service",
            "TriggerSignal",
            "",
            Vec::new(),
        );
        client.send(&trigger).await;

        let signal = client.read_msg().await;
        assert_eq!(signal.kind, 4, "expected forwarded Secret Service signal");
        assert_eq!(signal.get_str(1), Some(SECRETS_PATH));
        assert_eq!(signal.get_str(2), Some("org.freedesktop.Secret.Service"));
        assert_eq!(signal.get_str(3), Some("CollectionCreated"));
        assert_eq!(
            t_decode_string(signal.endian, &signal.body),
            "/org/freedesktop/secrets/collection/new"
        );
        let reply = client.read_msg().await;
        assert_eq!(reply.kind, 2);
        assert_eq!(reply.get_u32(5), Some(serial));
        assert_eq!(t_decode_string(reply.endian, &reply.body), "ok");

        let call = bus.next_call().await;
        assert_eq!(call.member.as_deref(), Some("TriggerSignal"));
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn closes_host_connection_when_client_disconnects() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        drop(client);
        bus.expect_host_connection_closed().await;

        // The proxy remains usable for the next client.
        let second = TestClient::connect_and_hello(proxy.socket_path()).await;
        assert!(second.unique_name.starts_with(":1."));
        let hello2 = bus.next_call().await;
        assert_eq!(hello2.member.as_deref(), Some("Hello"));
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn closes_client_connection_when_host_disconnects() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let serial = client.next_serial;
        client.next_serial += 1;
        let close = TMsg::method_call(
            TE::Little,
            serial,
            SECRETS_DEST,
            SECRETS_PATH,
            "org.freedesktop.Secret.Service",
            "CloseHostConnection",
            "",
            Vec::new(),
        );
        client.send(&close).await;
        client.expect_closed().await;

        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn shutdown_closes_active_clients_and_removes_socket() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let socket_path = proxy.socket_path().to_path_buf();
        proxy.shutdown().await.unwrap();
        assert!(!socket_path.exists());
        client.expect_closed().await;
        bus.expect_host_connection_closed().await;
    }

    #[tokio::test]
    async fn accepts_bare_external_auth_and_refuses_unix_fd_negotiation() {
        let bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let stream = UnixStream::connect(proxy.socket_path()).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        writer.write_all(b"\0AUTH EXTERNAL\r\n").await.unwrap();
        writer.flush().await.unwrap();
        let ok = t_read_line(&mut reader).await;
        assert!(
            ok.starts_with("OK "),
            "bare EXTERNAL auth should succeed: {ok:?}"
        );

        writer.write_all(b"NEGOTIATE_UNIX_FD\r\n").await.unwrap();
        writer.flush().await.unwrap();
        let negotiate = t_read_line(&mut reader).await;
        assert_eq!(negotiate, "ERROR\r\n");

        writer.write_all(b"BEGIN\r\n").await.unwrap();
        writer.flush().await.unwrap();
        let hello = TMsg::method_call(
            TE::Little,
            1,
            DBUS_DRIVER,
            "/org/freedesktop/DBus",
            DBUS_DRIVER,
            "Hello",
            "",
            Vec::new(),
        );
        t_write_msg(&mut writer, &hello).await;
        let mut got_name = false;
        while let Some(msg) = t_read_msg(&mut reader).await {
            if msg.kind == 2 && msg.get_u32(5) == Some(1) {
                assert!(t_decode_string(msg.endian, &msg.body).starts_with(":1."));
                got_name = true;
                break;
            }
        }
        assert!(got_name);
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn accepts_percent_encoded_unix_bus_address_with_options() {
        let mut bus = FakeBus::new();
        let encoded = bus
            .host_socket
            .to_string_lossy()
            .replace('%', "%25")
            .replace('/', "%2F");
        let address = format!("unix:path={encoded},guid=0123456789abcdef");
        let proxy = DbusProxy::start(&address, &bus.proxy_socket).unwrap();
        let _client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejects_unsupported_bus_addresses_clearly() {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("proxy.sock");
        for (address, needle) in [
            ("tcp:host=127.0.0.1,port=1234", "unsupported"),
            ("unix:abstract=/tmp/dbus-test", "abstract"),
            ("unix:path=%ZZ", "percent"),
            ("", "empty"),
        ] {
            let error = DbusProxy::start(address, &socket).expect_err("address should be rejected");
            let text = error.to_string();
            assert!(
                text.to_ascii_lowercase().contains(needle),
                "error {text:?} should mention {needle:?}"
            );
            assert!(!socket.exists());
        }
    }

    #[tokio::test]
    async fn forwards_big_endian_messages_and_replies() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        client.endian = TE::Big;
        let payload = b"\x01\x02big-endian-body".to_vec();
        let reply = client
            .call(
                SECRETS_DEST,
                SECRETS_PATH,
                "org.freedesktop.Secret.Service",
                "CreateItem",
                payload,
            )
            .await;
        assert_eq!(reply.endian, TE::Big);
        assert_eq!(reply.kind, 2);
        assert_eq!(
            t_decode_string(reply.endian, &reply.body),
            "/org/freedesktop/secrets/collection/login/1"
        );
        let call = bus.next_call().await;
        assert_eq!(call.member.as_deref(), Some("CreateItem"));
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn preserves_framing_when_host_signals_interleave_with_client_calls() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let serial = client.next_serial;
        client.next_serial += 1;
        let payload = b"\x04partial-call-payload".to_vec();
        let call = TMsg::method_call(
            TE::Little,
            serial,
            SECRETS_DEST,
            SECRETS_PATH,
            "org.freedesktop.Secret.Service",
            "CreateItem",
            "",
            payload.clone(),
        );
        let encoded = t_encode(&call);
        client.writer.write_all(&encoded[..1]).await.unwrap();
        client.writer.flush().await.unwrap();
        tokio::time::sleep(Duration::from_millis(50)).await;

        let signal = t_secret_signal(
            TE::Little,
            77,
            TEST_SECRETS_OWNER,
            "/org/freedesktop/secrets/collection/interleaved",
        );
        bus.broadcast_signal(signal);
        let relayed = client.read_msg().await;
        assert_eq!(relayed.kind, MSG_SIGNAL);
        assert_eq!(
            t_decode_string(relayed.endian, &relayed.body),
            "/org/freedesktop/secrets/collection/interleaved"
        );

        client.writer.write_all(&encoded[1..]).await.unwrap();
        client.writer.flush().await.unwrap();
        let reply = client.read_reply(serial).await;
        assert_eq!(reply.kind, MSG_METHOD_RETURN);
        assert_eq!(
            t_decode_string(reply.endian, &reply.body),
            "/org/freedesktop/secrets/collection/login/1"
        );

        let call = bus.next_call().await;
        assert_eq!(call.member.as_deref(), Some("CreateItem"));
        assert_eq!(call.body, payload);
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejects_external_auth_with_mismatched_or_malformed_identity() {
        let bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let stream = UnixStream::connect(proxy.socket_path()).await.unwrap();
        let (read_half, mut writer) = stream.into_split();
        let mut reader = BufReader::new(read_half);

        let uid = unsafe { libc::geteuid() };
        let wrong_hex = hex_encode(uid.wrapping_add(1).to_string().as_bytes());
        let good_hex = hex_encode(uid.to_string().as_bytes());

        for attempt in [
            format!("\0AUTH EXTERNAL {wrong_hex}\r\n"),
            "AUTH EXTERNAL zz\r\n".to_string(),
            format!("AUTH EXTERNAL {good_hex} extra\r\n"),
        ] {
            writer.write_all(attempt.as_bytes()).await.unwrap();
            writer.flush().await.unwrap();
            let response = t_read_line(&mut reader).await;
            assert_eq!(response, "REJECTED EXTERNAL\r\n", "attempt {attempt:?}");
        }

        writer
            .write_all(format!("AUTH EXTERNAL {good_hex}\r\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
        let ok = t_read_line(&mut reader).await;
        assert!(ok.starts_with("OK "), "matching identity rejected: {ok:?}");
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn rejects_auth_when_peer_credential_uid_differs_from_proxy_uid() {
        let uid = unsafe { libc::geteuid() };
        let uid_hex = hex_encode(uid.to_string().as_bytes());
        let input = format!("\0AUTH EXTERNAL {uid_hex}\r\nBEGIN\r\n");

        let mut reader = BufReader::new(input.as_bytes());
        let mut output = Vec::new();
        let error = accept_client_auth(&mut reader, &mut output, uid.wrapping_add(1))
            .await
            .expect_err("mismatched peer uid must not authenticate");
        assert_eq!(error.kind(), std::io::ErrorKind::UnexpectedEof);
        let text = String::from_utf8(output).unwrap();
        assert!(text.starts_with("REJECTED EXTERNAL\r\n"), "output {text:?}");

        let mut reader = BufReader::new(input.as_bytes());
        let mut output = Vec::new();
        accept_client_auth(&mut reader, &mut output, uid)
            .await
            .unwrap();
        let text = String::from_utf8(output).unwrap();
        assert!(text.starts_with("OK "), "output {text:?}");
    }

    #[tokio::test]
    async fn drops_spoofed_secret_signals_from_other_senders() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let serial = client.next_serial;
        client.next_serial += 1;
        let trigger = TMsg::method_call(
            TE::Little,
            serial,
            SECRETS_DEST,
            SECRETS_PATH,
            "org.freedesktop.Secret.Service",
            "TriggerSignal",
            "",
            Vec::new(),
        );
        client.send(&trigger).await;

        let signal = client.read_msg().await;
        assert_eq!(signal.kind, MSG_SIGNAL);
        assert_eq!(signal.get_str(7), Some(TEST_SECRETS_OWNER));
        assert_eq!(
            t_decode_string(signal.endian, &signal.body),
            "/org/freedesktop/secrets/collection/new"
        );
        let reply = client.read_msg().await;
        assert_eq!(reply.kind, MSG_METHOD_RETURN);
        assert_eq!(reply.get_u32(5), Some(serial));
        assert_eq!(t_decode_string(reply.endian, &reply.body), "ok");
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn host_add_match_filters_on_secrets_sender() {
        let bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let _client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let mut bus = bus;
        let rule = bus.next_add_match().await;
        assert!(rule.contains("type='signal'"), "rule {rule:?}");
        assert!(
            rule.contains("sender='org.freedesktop.secrets'"),
            "rule {rule:?}"
        );
        assert!(
            rule.contains("path_namespace='/org/freedesktop/secrets'"),
            "rule {rule:?}"
        );
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_client_signals_with_access_denied() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let serial = client.next_serial;
        client.next_serial += 1;
        let mut signal = TMsg::new(TE::Little, MSG_SIGNAL, serial);
        signal.fields.push(TField::Str(1, SECRETS_PATH.to_string()));
        signal
            .fields
            .push(TField::Str(2, "org.freedesktop.Secret.Service".to_string()));
        signal
            .fields
            .push(TField::Str(3, "CollectionCreated".to_string()));
        client.send(&signal).await;

        let reply = client.read_reply(serial).await;
        assert_eq!(reply.kind, MSG_ERROR);
        assert_eq!(reply.get_u32(5), Some(serial));
        assert_eq!(reply.get_str(4), Some(ACCESS_DENIED));
        assert!(
            tokio::time::timeout(Duration::from_millis(150), bus.received.recv())
                .await
                .is_err(),
            "client signal was forwarded to host"
        );
        proxy.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn refuses_property_get_and_set_on_non_secret_destination_or_path() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let mut client = TestClient::connect_and_hello(proxy.socket_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        let cases = [
            (
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "Get",
            ),
            (
                "org.freedesktop.Notifications",
                "/org/freedesktop/Notifications",
                "Set",
            ),
            (SECRETS_DEST, "/org/freedesktop/Notifications", "Get"),
            (SECRETS_DEST, "/org/freedesktop/Notifications", "Set"),
        ];
        for (dest, path, member) in cases {
            let reply = client
                .call(
                    dest,
                    path,
                    "org.freedesktop.DBus.Properties",
                    member,
                    b"\x00\x00\x00\x00".to_vec(),
                )
                .await;
            assert_eq!(reply.kind, MSG_ERROR, "{dest} {path} {member}");
            assert_eq!(reply.get_str(4), Some(ACCESS_DENIED));
            let reason = t_decode_string(reply.endian, &reply.body);
            assert!(reason.contains(dest), "reason {reason:?}");
            assert!(reason.contains(member), "reason {reason:?}");
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(150), bus.received.recv())
                .await
                .is_err(),
            "out-of-scope property call reached host"
        );
        proxy.shutdown().await.unwrap();
    }

    #[test]
    fn validate_host_bus_address_rejects_a_stale_socket_without_leaking_the_address() {
        let dir = tempfile::tempdir().unwrap();
        let stale = dir.path().join("stale-bus");
        {
            let listener = std::os::unix::net::UnixListener::bind(&stale).unwrap();
            drop(listener);
        }
        assert!(stale.exists(), "stale socket file should remain");
        let address = format!("unix:path={}", stale.display());
        let error = validate_host_bus_address(&address).unwrap_err();
        assert!(
            error.to_ascii_lowercase().contains("not reachable")
                || error.to_ascii_lowercase().contains("connection"),
            "error should explain unreachability: {error}"
        );
        assert!(
            !error.contains(&address),
            "error must not leak the raw address: {error}"
        );

        let live = dir.path().join("live-bus");
        let _listener = std::os::unix::net::UnixListener::bind(&live).unwrap();
        assert_eq!(
            validate_host_bus_address(&format!("unix:path={}", live.display())).unwrap(),
            live
        );
    }

    #[tokio::test]
    async fn cancel_is_idempotent_and_drop_removes_socket_and_stops_task() {
        let mut bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let socket_path = proxy.socket_path().to_path_buf();
        let mut client = TestClient::connect_and_hello(socket_path.as_path()).await;
        let hello = bus.next_call().await;
        assert_eq!(hello.member.as_deref(), Some("Hello"));

        proxy.cancel();
        proxy.cancel();
        assert!(!socket_path.exists());
        drop(proxy);
        client.expect_closed().await;
        bus.expect_host_connection_closed().await;

        let bus = FakeBus::new();
        let proxy = DbusProxy::start(&bus.host_address(), &bus.proxy_socket).unwrap();
        let socket_path = proxy.socket_path().to_path_buf();
        assert!(socket_path.exists());
        drop(proxy);
        assert!(!socket_path.exists());
    }

    #[test]
    fn message_debug_redacts_body_and_fields() {
        let mut msg = Message::new(Endian::Little, MSG_METHOD_CALL, 7);
        msg.set_field_str(FIELD_DESTINATION, SECRETS_DEST);
        msg.set_field_str(FIELD_PATH, SECRETS_PATH);
        msg.set_signature("s");
        msg.body = encode_body_string(Endian::Little, "SUPER_SECRET_BODY");
        let debug = format!("{msg:?}");
        assert!(!debug.contains("SUPER_SECRET_BODY"));
        assert!(!debug.contains(SECRETS_DEST));
        assert!(debug.contains("body_len"));
    }
}
