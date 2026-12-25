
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
        let sig =
            String::from_utf8(field_bytes[cursor - 16..cursor - 16 + sig_len].to_vec()).unwrap();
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
            if destination.as_deref() == Some(DBUS_DRIVER) && member.as_deref() == Some("Hello") {
                tx.send(ReceivedCall {
                    destination: destination.clone(),
                    path: path.clone(),
                    interface: interface.clone(),
                    member: member.clone(),
                    body: msg.body.clone(),
                })
                .unwrap();
                let mut reply = TMsg::reply(msg.endian, 1, msg.serial, &unique_name, DBUS_DRIVER);
                reply.fields.push(TField::Sig(8, "s".to_string()));
                reply.body = t_encode_string(msg.endian, &unique_name);
                t_write_locked(&writer, &reply).await;
                continue;
            }
            if destination.as_deref() == Some(DBUS_DRIVER)
                && interface.as_deref() == Some(DBUS_DRIVER)
                && member.as_deref() == Some("GetNameOwner")
            {
                let mut reply = TMsg::reply(msg.endian, 2, msg.serial, &unique_name, DBUS_DRIVER);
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
                    reply.body =
                        t_encode_string(msg.endian, "/org/freedesktop/secrets/collection/login/1");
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
                    let reply = TMsg::reply(msg.endian, 2, msg.serial, &unique_name, SECRETS_DEST);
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
        let msg = TMsg::method_call(self.endian, serial, dest, path, interface, member, "", body);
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
        let next = tokio::time::timeout(Duration::from_secs(5), t_try_read_msg(&mut self.reader))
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
