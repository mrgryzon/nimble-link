// SPDX-License-Identifier: GPL-3.0-or-later
//! A scripted QUIC client, over UDP or TCP (03 §3.9), for malicious-peer and prober tests.
//!
//! It speaks the real handshake (mutually pinned raw public keys, ALPN `nibble/1`) with any
//! [`Identity`] and then lets a test write arbitrary bytes, so the victim's close and reset
//! codes can be checked. Everything is async: run it on a tokio runtime of the test, not on
//! the cores' runtimes.

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::BytesMut;
use nibble_crypto::{Identity, PublicKey, session_client_config};
use nibble_proto::ControlReader;
use nibble_proto::message::WireMessage;
use nibble_proto::v1::{Envelope, Hello, envelope};
use nibble_transport::config::{handshake_transport_config, tcp_transport_config};
use nibble_transport::tcp::{Carrier, TcpMux};
use nibble_transport::{Timeouts, Via};
use quinn::crypto::rustls::QuicClientConfig;
use quinn::{Connection, ConnectionError, Endpoint, RecvStream, SendStream};
use tokio::time::timeout;

/// A QUIC client endpoint with one identity.
#[derive(Debug)]
pub struct Raw {
    /// The endpoint.
    pub ep: Endpoint,
    /// The identity it presents.
    pub id: Arc<Identity>,
    /// Set for TCP; the TCP connections last as long as the client.
    tcp: Option<(Arc<TcpMux>, Mutex<Vec<Carrier>>)>,
}

impl Raw {
    /// A client bound to 127.0.0.1, port 0. Must be called inside a tokio runtime.
    pub fn new(id: Identity) -> Raw {
        let ep = Endpoint::client("127.0.0.1:0".parse().unwrap()).expect("client endpoint");
        Raw {
            ep,
            id: Arc::new(id),
            tcp: None,
        }
    }

    /// A client over UDP or TCP. Must be called inside a tokio runtime.
    pub fn over(via: Via, id: Identity) -> Raw {
        if via == Via::Udp {
            return Self::new(id);
        }
        let mux = TcpMux::new();
        Raw {
            ep: mux.endpoint(None).expect("client endpoint"),
            id: Arc::new(id),
            tcp: Some((mux, Mutex::default())),
        }
    }

    /// Connect on ALPN `nibble/1`, expecting `server`'s key.
    pub async fn session(
        &self,
        server: &PublicKey,
        addr: SocketAddr,
    ) -> Result<Connection, ConnectionError> {
        let tls = session_client_config(&self.id, server).expect("client config");
        let quic = QuicClientConfig::try_from(Arc::new(tls)).expect("quic config");
        let mut cfg = quinn::ClientConfig::new(Arc::new(quic));
        let Some((mux, carriers)) = &self.tcp else {
            cfg.transport_config(Arc::new(handshake_transport_config(&Timeouts::default())));
            return self
                .ep
                .connect_with(cfg, addr, "nibble.invalid")
                .expect("connect_with")
                .await;
        };
        cfg.transport_config(Arc::new(tcp_transport_config(&Timeouts::default())));
        let guard = mux.connect(addr, None, None).await.expect("TCP connect");
        let conn = self
            .ep
            .connect_with(cfg, guard.link().key(), "nibble.invalid")
            .expect("connect_with")
            .await?;
        let carrier = Carrier::new(guard, &conn);
        carriers.lock().expect("not poisoned").push(carrier);
        Ok(conn)
    }
}

/// A `Hello` envelope of protocol minor `minor` (the client's own capabilities are the default).
pub fn hello(minor: u32) -> Envelope {
    Envelope {
        msg_id: 1,
        body: Some(envelope::Body::Hello(Hello {
            proto_minor: minor,
            display_name: "raw".into(),
            caps: nibble_transport::default_caps(),
            ..Default::default()
        })),
    }
}

/// Write one framed envelope.
pub async fn write_env(send: &mut SendStream, env: &Envelope) {
    let mut buf = BytesMut::new();
    env.encode_frame(&mut buf).expect("encode");
    send.write_all(&buf).await.expect("write");
}

/// A client that completed the `Hello` exchange as dialer.
#[derive(Debug)]
pub struct RawSession {
    /// The connection.
    pub conn: Connection,
    /// The control stream, send side.
    pub send: SendStream,
    recv: RecvStream,
    rd: ControlReader,
    pending: BytesMut,
    next_id: u64,
}

impl RawSession {
    /// Connect, send `Hello`, read the server's `Hello`, and raise our stream limits like a real
    /// peer would after both Hellos (03 §3.2).
    pub async fn open(raw: &Raw, server: &PublicKey, addr: SocketAddr) -> RawSession {
        Self::open_with(raw, server, addr, &hello(0)).await
    }

    /// [`RawSession::open`] with another `Hello`.
    pub async fn open_with(
        raw: &Raw,
        server: &PublicKey,
        addr: SocketAddr,
        hello: &Envelope,
    ) -> RawSession {
        let conn = raw.session(server, addr).await.expect("connect");
        let (mut send, recv) = conn.open_bi().await.expect("control stream");
        write_env(&mut send, hello).await;
        let mut s = RawSession {
            conn,
            send,
            recv,
            rd: ControlReader::new(),
            pending: BytesMut::new(),
            next_id: 2,
        };
        let first = s.read().await.expect("server hello");
        assert!(matches!(first.body, Some(envelope::Body::Hello(_))));
        s.conn.set_max_concurrent_uni_streams(16u32.into());
        s.conn.set_max_concurrent_bi_streams(4u32.into());
        s.conn.set_receive_window((8u32 << 20).into());
        s
    }

    /// Send a message with the next `msg_id`.
    pub async fn send_body(&mut self, body: envelope::Body) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        write_env(
            &mut self.send,
            &Envelope {
                msg_id: id,
                body: Some(body),
            },
        )
        .await;
        id
    }

    /// The next envelope on the control stream (`None`: it ended or failed).
    pub async fn read(&mut self) -> Option<Envelope> {
        loop {
            if let Ok(Some(e)) = self.rd.read_buf(&mut self.pending) {
                return Some(e);
            }
            let mut buf = [0u8; 4096];
            match self.recv.read(&mut buf).await {
                Ok(Some(n)) => self.pending.extend_from_slice(&buf[..n]),
                _ => return None,
            }
        }
    }
}

/// The application close code of a connection that ends (5 s limit), `None` for anything else.
pub async fn close_code(conn: &Connection) -> Option<u64> {
    match timeout(Duration::from_secs(5), conn.closed()).await {
        Ok(ConnectionError::ApplicationClosed(c)) => Some(c.error_code.into_inner()),
        Ok(ConnectionError::ConnectionClosed(c)) => Some(u64::from(c.error_code)),
        _ => None,
    }
}

/// The identity a stopped peer stored in `data_dir` (so a test can script that device).
pub fn stored_identity(data_dir: &std::path::Path) -> Identity {
    use nibble_core::{FileSecretStore, SecretStore};
    let secrets = FileSecretStore::in_data_dir(data_dir).expect("secret store");
    let seed = secrets
        .load(nibble_core::store::keys::IDENTITY)
        .expect("load")
        .expect("identity exists");
    Identity::from_secret_bytes(&seed).expect("identity")
}
