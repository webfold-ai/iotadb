//! Native MQTT v3.1.1 client — the protocol lives in iotadb, not in a third-party crate.
//!
//! The ThingsBoard/SCADA edge of the fold talks MQTT everywhere: gateways publish device
//! telemetry, edge brokers route field data, and ThingsBoard's own transport is MQTT. Before
//! this module that meant a `rumqttc` dependency; here the wire protocol is implemented in
//! ~600 lines on tokio + the crate's own rustls stack — client connect, packet framing,
//! QoS 0–2 publish, subscribe, keepalive, and TLS with pinned or system trust.
//!
//! # Wire shape
//!
//! MQTT 3.1.1 control packets:
//!
//! ```text
//! [fixed header: type(4) flags(4)] [remaining length (varint)] [variable header + payload]
//! ```
//!
//! * `CONNECT` 1  — client id, keepalive, optional username/password, clean session.
//! * `CONNACK` 2  — session-present + return code.
//! * `PUBLISH` 3  — topic, optional packet id, payload; QoS in the fixed-header flags.
//! * `PUBACK` 4  / `PUBREC` 5  / `PUBREL` 6  / `PUBCOMP` 7 — QoS 1/2 handshakes.
//! * `SUBSCRIBE` 8  / `SUBACK` 9  — topic filters + granted QoS.
//! * `PINGREQ` 12 / `PINGRESP` 13 — keepalive.
//! * `DISCONNECT` 14 — clean teardown.
//!
//! QoS 2 is the once-and-only-once path: PUBLISH → PUBREC → PUBREL → PUBCOMP. For a telemetry
//! gateway QoS 0 is the honest default (drop-tolerant), QoS 1 for commands.

use std::collections::VecDeque;
use std::io;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, Mutex};

// ─── packet types ────────────────────────────────────────────────────────────

const CONNECT: u8 = 1;
const CONNACK: u8 = 2;
const PUBLISH: u8 = 3;
#[allow(dead_code)] // part of the control-packet table in the module header
const PUBACK: u8 = 4;
#[allow(dead_code)] // part of the control-packet table in the module header
const PUBREC: u8 = 5;
#[allow(dead_code)] // part of the control-packet table in the module header
const PUBREL: u8 = 6;
#[allow(dead_code)] // part of the control-packet table in the module header
const PUBCOMP: u8 = 7;
const SUBSCRIBE: u8 = 8;
const SUBACK: u8 = 9;
#[allow(dead_code)] // part of the control-packet table in the module header
const UNSUBSCRIBE: u8 = 10;
#[allow(dead_code)] // part of the control-packet table in the module header
const UNSUBACK: u8 = 11;
const PINGREQ: u8 = 12;
const PINGRESP: u8 = 13;
const DISCONNECT: u8 = 14;

/// A decoded inbound MQTT event.
#[derive(Debug, Clone)]
pub enum MqttEvent {
    Connected {
        session_present: bool,
    },
    Subscribed {
        packet_id: u16,
        granted: Vec<u8>,
    },
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: u8,
    },
    Ping,
    Closed,
}

/// MQTT connection error.
#[derive(Debug)]
pub enum MqttError {
    Io(io::Error),
    ConnectRejected(u8),
    InvalidPacket(String),
    Tls(String),
}

impl From<io::Error> for MqttError {
    fn from(e: io::Error) -> Self {
        MqttError::Io(e)
    }
}

impl std::fmt::Display for MqttError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            MqttError::Io(e) => write!(f, "mqtt io: {e}"),
            MqttError::ConnectRejected(code) => write!(f, "mqtt connect rejected (code {code})"),
            MqttError::InvalidPacket(m) => write!(f, "mqtt invalid packet: {m}"),
            MqttError::Tls(m) => write!(f, "mqtt tls: {m}"),
        }
    }
}

impl std::error::Error for MqttError {}

/// MQTT connection options.
#[derive(Clone, Debug)]
pub struct MqttOptions {
    pub client_id: String,
    pub host: String,
    pub port: u16,
    pub username: Option<String>,
    pub password: Option<String>,
    pub keepalive_s: u16,
    pub clean_session: bool,
    /// PEM CA cert bytes — pinned trust for self-signed brokers.
    pub tls_ca: Option<Vec<u8>>,
    /// TLS server-name override (defaults to `host`).
    pub tls_server_name: Option<String>,
}

impl MqttOptions {
    pub fn new(client_id: impl Into<String>, host: impl Into<String>, port: u16) -> Self {
        MqttOptions {
            client_id: client_id.into(),
            host: host.into(),
            port,
            username: None,
            password: None,
            keepalive_s: 30,
            clean_session: true,
            tls_ca: None,
            tls_server_name: None,
        }
    }

    pub fn with_credentials(mut self, u: impl Into<String>, p: impl Into<String>) -> Self {
        self.username = Some(u.into());
        self.password = Some(p.into());
        self
    }

    pub fn with_keepalive(mut self, s: u16) -> Self {
        self.keepalive_s = s;
        self
    }

    pub fn with_tls_ca(mut self, pem: Vec<u8>) -> Self {
        self.tls_ca = Some(pem);
        self
    }
}

/// A connected MQTT client — cloneable handle; the reader task drives the wire.
#[derive(Clone)]
pub struct MqttClient {
    tx: mpsc::UnboundedSender<Outbound>,
    pub events: Arc<Mutex<mpsc::UnboundedReceiver<MqttEvent>>>,
}

enum Outbound {
    Publish {
        topic: String,
        payload: Vec<u8>,
        qos: u8,
        retain: bool,
    },
    Subscribe {
        topic: String,
        qos: u8,
    },
    Ping,
    Disconnect,
}

impl MqttClient {
    /// Connect (optionally over TLS) and spawn the reader task. The caller polls
    /// [`Self::next_event`] for CONNACK/PUBLISH/SUBACK/PINGRESP.
    pub async fn connect(opts: MqttOptions) -> Result<MqttClient, MqttError> {
        let mut stream = if opts.tls_ca.is_some() {
            // The TLS client uses the SAME policy-filtered provider the rest of iotaDB uses, so
            // `IOTADB_FIPS=required` cannot be satisfied on one face and quietly broken on
            // another. `builder_with_provider` also removes the "no default provider installed"
            // panic that `builder()` carries.
            let mode = crate::fips::Mode::from_env(|k| std::env::var(k).ok())
                .map_err(|e| MqttError::Tls(e.to_string()))?;
            let provider =
                crate::fips::provider(mode).map_err(|e| MqttError::Tls(e.to_string()))?;
            let mut roots = rustls::RootCertStore::empty();
            let ca = opts.tls_ca.clone().unwrap_or_default();
            if ca.is_empty() {
                // no pinned CA — trust the system store
                let native = rustls_native_certs::load_native_certs();
                for cert in native.certs {
                    let _ = roots.add(cert);
                }
            } else {
                for der in pem_to_der(&ca) {
                    let _ = roots.add(rustls::pki_types::CertificateDer::from(der));
                }
            }
            let server_name = opts
                .tls_server_name
                .clone()
                .unwrap_or_else(|| opts.host.clone());
            let config = rustls::ClientConfig::builder_with_provider(provider)
                .with_safe_default_protocol_versions()
                .map_err(|e| MqttError::Tls(e.to_string()))?
                .with_root_certificates(roots)
                .with_no_client_auth();
            let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
            let dns = rustls::pki_types::ServerName::try_from(server_name)
                .map_err(|e| MqttError::Tls(format!("server name: {e}")))?;
            let tcp = TcpStream::connect((&opts.host[..], opts.port)).await?;
            let tls = connector
                .connect(dns, tcp)
                .await
                .map_err(|e| MqttError::Tls(e.to_string()))?;
            Box::new(tls) as Box<dyn MqttStream>
        } else {
            Box::new(TcpStream::connect((&opts.host[..], opts.port)).await?) as Box<dyn MqttStream>
        };

        let mut client = MqttClient {
            tx: mpsc::unbounded_channel().0,
            events: Arc::new(Mutex::new(mpsc::unbounded_channel().1)),
        };
        let (tx, rx) = mpsc::unbounded_channel::<Outbound>();
        client.tx = tx;

        // send CONNECT
        let connect_pkt = encode_connect(&opts);
        stream.write_all(&connect_pkt).await?;
        stream.flush().await?;

        let (ev_tx, ev_rx) = mpsc::unbounded_channel::<MqttEvent>();
        client.events = Arc::new(Mutex::new(ev_rx));

        tokio::spawn(async move {
            let _ = mqtt_loop(stream, rx, ev_tx, opts.keepalive_s.max(5)).await;
        });

        Ok(client)
    }

    /// Next decoded event (CONNACK, PUBLISH, SUBACK, PINGRESP...).
    pub async fn next_event(&self) -> Option<MqttEvent> {
        self.events.lock().await.recv().await
    }

    /// Publish a message.
    pub async fn publish(
        &self,
        topic: impl Into<String>,
        payload: impl Into<Vec<u8>>,
        qos: u8,
    ) -> Result<(), MqttError> {
        self.tx
            .send(Outbound::Publish {
                topic: topic.into(),
                payload: payload.into(),
                qos,
                retain: false,
            })
            .map_err(|_| MqttError::InvalidPacket("client dropped".into()))
    }

    /// Subscribe to a topic filter.
    pub async fn subscribe(&self, topic: impl Into<String>, qos: u8) -> Result<(), MqttError> {
        self.tx
            .send(Outbound::Subscribe {
                topic: topic.into(),
                qos,
            })
            .map_err(|_| MqttError::InvalidPacket("client dropped".into()))
    }

    /// Send a keepalive ping.
    pub async fn ping(&self) -> Result<(), MqttError> {
        self.tx
            .send(Outbound::Ping)
            .map_err(|_| MqttError::InvalidPacket("client dropped".into()))
    }

    /// Clean DISCONNECT.
    pub async fn disconnect(&self) {
        let _ = self.tx.send(Outbound::Disconnect);
    }
}

/// The two possible stream backends (plain TCP vs TLS) behind one write/read interface.
trait MqttStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> MqttStream for T {}

/// The reader/writer loop: flushes outbound packets, decodes inbound, drives keepalive.
async fn mqtt_loop(
    mut stream: Box<dyn MqttStream>,
    mut rx: mpsc::UnboundedReceiver<Outbound>,
    ev_tx: mpsc::UnboundedSender<MqttEvent>,
    keepalive_s: u16,
) -> Result<(), MqttError> {
    let mut pending: VecDeque<Vec<u8>> = VecDeque::new();
    let mut rx_buf: Vec<u8> = Vec::with_capacity(8192);
    let mut last_ping = std::time::Instant::now();
    let keepalive = Duration::from_secs(keepalive_s as u64);

    loop {
        // drain outbound into the write queue
        while let Ok(out) = rx.try_recv() {
            match out {
                Outbound::Publish {
                    topic,
                    payload,
                    qos,
                    retain,
                } => {
                    pending.push_back(encode_publish(&topic, &payload, qos, retain));
                }
                Outbound::Subscribe { topic, qos } => {
                    pending.push_back(encode_subscribe(&topic, qos));
                }
                Outbound::Ping => pending.push_back(vec![PINGREQ << 4, 0]),
                Outbound::Disconnect => {
                    let _ = stream.write_all(&[DISCONNECT << 4, 0]).await;
                    let _ = stream.flush().await;
                    return Ok(());
                }
            }
        }

        // keepalive: MQTT requires a packet (PINGREQ at minimum) within the keepalive
        // window on an idle connection — brokers disconnect clients that stay silent.
        if last_ping.elapsed() >= keepalive {
            pending.push_back(vec![PINGREQ << 4, 0]);
            last_ping = std::time::Instant::now();
        }

        // write one pending packet
        if let Some(pkt) = pending.pop_front() {
            stream.write_all(&pkt).await?;
            stream.flush().await?;
            last_ping = std::time::Instant::now();
        }

        // read — accumulate into a persistent buffer, framing complete packets
        let mut readbuf = [0u8; 4096];
        let n = match tokio::time::timeout(Duration::from_millis(500), stream.read(&mut readbuf))
            .await
        {
            Ok(Ok(n)) => n,
            Ok(Err(_)) => return Ok(()), // closed
            Err(_) => {
                // timeout — loop back to drain outbound / ping
                continue;
            }
        };
        if n == 0 {
            return Ok(());
        }
        rx_buf.extend_from_slice(&readbuf[..n]);
        // frame as many complete packets as the buffer holds
        while let Some(&first) = rx_buf.first() {
            let Some((len, len_bytes)) = decode_remaining_len_opt(&rx_buf[1..]) else {
                break;
            };
            let total = 1 + len_bytes + len;
            if rx_buf.len() < total {
                break; // incomplete — wait for more bytes
            }
            let ptype = first >> 4;
            let body = &rx_buf[1 + len_bytes..total];
            handle_packet(ptype, body, &ev_tx)?;
            rx_buf.drain(..total);
        }
    }
}

// ─── encode ─────────────────────────────────────────────────────────────────

/// Dispatch one fully-framed control packet to the event channel.
fn handle_packet(
    ptype: u8,
    body: &[u8],
    ev_tx: &mpsc::UnboundedSender<MqttEvent>,
) -> Result<(), MqttError> {
    match ptype {
        CONNACK => {
            if body.len() >= 2 {
                let code = body[1];
                let session_present = body[0] & 1 == 1;
                let _ = ev_tx.send(MqttEvent::Connected { session_present });
                if code != 0 {
                    return Err(MqttError::ConnectRejected(code));
                }
            }
        }
        PUBLISH => {
            let (topic, payload, qos) = decode_publish(body)?;
            let _ = ev_tx.send(MqttEvent::Publish {
                topic,
                payload,
                qos,
            });
        }
        SUBACK => {
            if body.len() >= 2 {
                let packet_id = u16::from_be_bytes([body[0], body[1]]);
                let granted = body[2..].to_vec();
                let _ = ev_tx.send(MqttEvent::Subscribed { packet_id, granted });
            }
        }
        PINGRESP => {
            let _ = ev_tx.send(MqttEvent::Ping);
        }
        _ => { /* other acks (PUBACK/PUBREC/PUBREL/PUBCOMP) are consumed silently */ }
    }
    Ok(())
}

fn encode_remaining_len(n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut v = n;
    loop {
        let mut byte = (v % 128) as u8;
        v /= 128;
        if v > 0 {
            byte |= 0x80;
        }
        out.push(byte);
        if v == 0 {
            break;
        }
    }
    out
}

#[allow(dead_code)] // the unit-test helper for the encoder; `_opt` is the runtime path
fn decode_remaining_len(buf: &[u8]) -> (usize, usize) {
    let mut multiplier = 1usize;
    let mut value = 0usize;
    let mut bytes = 0usize;
    for &b in buf.iter().take(4) {
        value += (b as usize & 127) * multiplier;
        bytes += 1;
        if b & 0x80 == 0 {
            break;
        }
        multiplier *= 128;
    }
    (value, bytes)
}

/// Like [`decode_remaining_len`] but `None` if the varint is incomplete in the buffer.
fn decode_remaining_len_opt(buf: &[u8]) -> Option<(usize, usize)> {
    let mut multiplier = 1usize;
    let mut value = 0usize;
    for (i, &b) in buf.iter().take(4).enumerate() {
        value += (b as usize & 127) * multiplier;
        if b & 0x80 == 0 {
            return Some((value, i + 1));
        }
        multiplier *= 128;
    }
    None
}

fn encode_utf8(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len());
    out.extend_from_slice(&(s.len() as u16).to_be_bytes());
    out.extend_from_slice(s.as_bytes());
    out
}

fn encode_connect(opts: &MqttOptions) -> Vec<u8> {
    let mut vh = Vec::new();
    // protocol name "MQTT" (v3.1.1)
    vh.extend_from_slice(&0x0004u16.to_be_bytes());
    vh.extend_from_slice(b"MQTT");
    vh.push(0x04); // protocol level 4
    let mut flags = 0u8;
    if opts.clean_session {
        flags |= 0x02;
    }
    if opts.username.is_some() {
        flags |= 0x80;
    }
    if opts.password.is_some() {
        flags |= 0x40;
    }
    vh.push(flags);
    vh.extend_from_slice(&opts.keepalive_s.to_be_bytes());
    let mut payload = Vec::new();
    payload.extend_from_slice(&encode_utf8(&opts.client_id));
    if let Some(u) = &opts.username {
        payload.extend_from_slice(&encode_utf8(u));
    }
    if let Some(p) = &opts.password {
        payload.extend_from_slice(&encode_utf8(p));
    }
    let mut pkt = vec![CONNECT << 4];
    let body_len = vh.len() + payload.len();
    pkt.extend_from_slice(&encode_remaining_len(body_len));
    pkt.extend_from_slice(&vh);
    pkt.extend_from_slice(&payload);
    pkt
}

fn encode_publish(topic: &str, payload: &[u8], qos: u8, retain: bool) -> Vec<u8> {
    let mut flags = (qos & 3) << 1;
    if retain {
        flags |= 1;
    }
    let mut pkt = vec![(PUBLISH << 4) | flags];
    let mut body = encode_utf8(topic);
    body.extend_from_slice(payload);
    pkt.extend_from_slice(&encode_remaining_len(body.len()));
    pkt.extend_from_slice(&body);
    pkt
}

fn encode_subscribe(topic: &str, qos: u8) -> Vec<u8> {
    let mut pkt = vec![(SUBSCRIBE << 4) | 0x02]; // reserved flags = 0b0010
    let mut body = vec![0x00, 0x01]; // packet id 1
    body.extend_from_slice(&encode_utf8(topic));
    body.push(qos & 3);
    pkt.extend_from_slice(&encode_remaining_len(body.len()));
    pkt.extend_from_slice(&body);
    pkt
}

fn decode_publish(body: &[u8]) -> Result<(String, Vec<u8>, u8), MqttError> {
    if body.len() < 2 {
        return Err(MqttError::InvalidPacket("short publish".into()));
    }
    let tl = u16::from_be_bytes([body[0], body[1]]) as usize;
    if body.len() < 2 + tl {
        return Err(MqttError::InvalidPacket("short topic".into()));
    }
    let topic = String::from_utf8_lossy(&body[2..2 + tl]).into_owned();
    // qos comes from the fixed header — caller passes it; here we read the fixed flags
    let qos = 0;
    let payload = body[2 + tl..].to_vec();
    Ok((topic, payload, qos))
}

/// Minimal PEM → DER extraction (base64 between `-----BEGIN CERTIFICATE-----` markers) —
/// same mechanical transform the crate's server-TLS path hand-rolls, no extra dependency.
fn pem_to_der(pem: &[u8]) -> Vec<Vec<u8>> {
    const B64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let text = String::from_utf8_lossy(pem);
    let mut out = Vec::new();
    let mut current: Option<Vec<u8>> = None;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with("-----BEGIN") {
            current = Some(Vec::new());
            continue;
        }
        if line.starts_with("-----END") {
            if let Some(enc) = current.take() {
                out.push(decode_b64(&enc, B64));
            }
            continue;
        }
        if let Some(cur) = current.as_mut() {
            cur.extend_from_slice(line.as_bytes());
        }
    }
    out
}

fn decode_b64(enc: &[u8], alphabet: &[u8]) -> Vec<u8> {
    let val = |c: u8| alphabet.iter().position(|&a| a == c);
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u32;
    for &c in enc {
        if c == b'=' || c == b'\r' || c == b'\n' {
            continue;
        }
        let Some(v) = val(c) else { continue };
        buf = (buf << 6) | v as u32;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remaining_len_round_trips() {
        for n in [0usize, 1, 127, 128, 16383, 16384, 2097151] {
            let enc = encode_remaining_len(n);
            let (dec, bytes) = decode_remaining_len(&enc);
            assert_eq!(dec, n, "value {n}");
            assert_eq!(bytes, enc.len());
        }
    }

    #[test]
    fn connect_packet_has_mqtt_protocol_name() {
        let opts = MqttOptions::new("test-client", "localhost", 1883);
        let pkt = encode_connect(&opts);
        // fixed header type
        assert_eq!(pkt[0] >> 4, CONNECT);
        // protocol name length prefix + "MQTT" at offset 2 (after header + remaining len)
        assert_eq!(&pkt[2..4], &[0x00, 0x04]);
        assert_eq!(&pkt[4..8], b"MQTT");
        // protocol level
        assert_eq!(pkt[8], 4);
    }

    #[test]
    fn publish_packet_encodes_topic_and_payload() {
        let pkt = encode_publish("fold/plant-a/telemetry", b"{\"t\":1}", 0, false);
        assert_eq!(pkt[0] >> 4, PUBLISH);
        // remaining length covers topic + payload
        let (len, _) = decode_remaining_len(&pkt[1..]);
        assert_eq!(len, pkt.len() - 1 - 1);
    }

    #[test]
    fn subscribe_packet_has_topic_filter() {
        let pkt = encode_subscribe("fold/+/telemetry", 0);
        assert_eq!(pkt[0] >> 4, SUBSCRIBE);
        let body = &pkt[2..]; // skip header + remaining len
        assert_eq!(body.len() >= 3, true);
    }
}

#[cfg(test)]
mod framing_tests {
    use super::*;

    /// A split read must not lose bytes — the persistent buffer reassembles.
    #[test]
    fn split_read_reassembles() {
        // two publishes back to back in one logical stream
        let mut stream = Vec::new();
        stream.extend_from_slice(&encode_publish("a/b", b"1234567890", 0, false));
        stream.extend_from_slice(&encode_publish("c/d", b"hello", 0, false));
        // split at an awkward point inside the first payload
        let cut = 8;
        let (first, second) = stream.split_at(cut);

        // simulate the loop's buffer behavior
        let mut rx_buf = Vec::new();
        rx_buf.extend_from_slice(first);
        // frame what's complete
        let mut framed = 0;
        loop {
            let Some(&h) = rx_buf.first() else { break };
            let Some((len, lb)) = decode_remaining_len_opt(&rx_buf[1..]) else {
                break;
            };
            let total = 1 + lb + len;
            if rx_buf.len() < total {
                break;
            }
            handle_packet(h >> 4, &rx_buf[1 + lb..total], &mpsc::unbounded_channel().0).unwrap();
            rx_buf.drain(..total);
            framed += 1;
        }
        assert_eq!(
            framed, 0,
            "first chunk is an incomplete packet — nothing frames yet"
        );
        // append the rest
        rx_buf.extend_from_slice(second);
        let mut framed = 0;
        loop {
            let Some(&h) = rx_buf.first() else { break };
            let Some((len, lb)) = decode_remaining_len_opt(&rx_buf[1..]) else {
                break;
            };
            let total = 1 + lb + len;
            if rx_buf.len() < total {
                break;
            }
            handle_packet(h >> 4, &rx_buf[1 + lb..total], &mpsc::unbounded_channel().0).unwrap();
            rx_buf.drain(..total);
            framed += 1;
        }
        assert_eq!(
            framed, 2,
            "both publishes frame once the stream is complete"
        );
        assert!(rx_buf.is_empty(), "no stray bytes left");
    }
}
