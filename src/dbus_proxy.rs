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

use crate::ctl::longpath::{bind_socket, connect_socket, socket_is_live};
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
        let std_listener = bind_socket(&socket_path).map_err(|source| {
            Error::other(format!(
                "failed to bind dbus proxy socket {}: {source}",
                socket_path.display()
            ))
        })?;
        std_listener.set_nonblocking(true)?;
        let listener = UnixListener::from_std(std_listener).map_err(|source| {
            Error::other(format!(
                "failed to adopt dbus proxy socket {}: {source}",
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
    let std_stream = connect_socket(path)?;
    std_stream.set_nonblocking(true)?;
    let stream = UnixStream::from_std(std_stream)?;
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

fn prepare_socket_path(path: &Path) -> Result<()> {
    if path.exists() {
        // Probe via the helper so a live proxy bound through the long-path
        // route is detected the same way.
        if socket_is_live(path) {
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
mod tests;
