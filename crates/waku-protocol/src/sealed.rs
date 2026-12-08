//! The sealed connection: a WebSocket socket whose every frame after the
//! handshake is an encrypted record.
//!
//! Both ends use this type, so the frame rules live in one place:
//!
//! - Before the handshake returns, nothing but the two hello frames may cross
//!   the wire.
//! - After it, every frame is `Message::Binary` holding one record. A text frame
//!   is a protocol violation and ends the connection rather than being skipped:
//!   a silent skip turns a downgrade attempt into a hang, which is the hardest
//!   failure to diagnose.
//!
//! **Counter order and wire order.** The counter is assigned and the frame is
//! written inside one call, under the caller's connection lock. If two callers
//! could take counters 5 and 6 and then write in the other order, the receiver
//! would see 6 then 5 and reject the connection as reordered — a bug that only
//! appears under concurrency and is invisible to a single-threaded test.
//!
//! **No record larger than the peer reads.** Every endpoint refuses to read a
//! record over [`MAX_WIRE_MESSAGE_BYTES`] and cannot recover the stream once it
//! has refused one, so a sender that wrote such a record would end the
//! connection with a message the peer never saw. [`SealedConnection::send`]
//! refuses it first and leaves the socket untouched, which makes it a failure
//! of that one message rather than of the connection.

use std::fmt;
use std::io::{Read, Write};

use crate::MAX_WIRE_MESSAGE_BYTES;
use crate::record::RECORD_OVERHEAD;
use crate::record::handshake as wire;
use crate::record::{Direction, Opener, Sealer, SessionKeys};
use anyhow::{Context as _, Result, bail};
use tungstenite::Message;

/// Which end of the connection this is. It decides which key seals and which
/// opens; the two are mirror images.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Side {
    Client,
    Daemon,
}

/// One end of a sealed connection, after the handshake.
pub struct SealedConnection<S> {
    socket: tungstenite::WebSocket<S>,
    sealer: Sealer,
    opener: Opener,
    keys: SessionKeys,
    side: Side,
}

impl<S: Read + Write> SealedConnection<S> {
    /// Take over an already-upgraded WebSocket as the **client**.
    ///
    /// Sends `client_hello`, reads `server_hello`, and verifies it. When
    /// `expected_ed25519` is set the daemon's signing key must match it, which
    /// is what stops a relay from substituting its own keys on a later
    /// connection.
    pub fn connect_as_client(
        mut socket: tungstenite::WebSocket<S>,
        client_static: x25519_dalek::StaticSecret,
        expected_ed25519: Option<&ed25519_dalek::VerifyingKey>,
    ) -> Result<Self> {
        let (handshake, client_hello) = wire::ClientHandshake::start(client_static);
        socket.send(Message::Binary(client_hello.into()))?;
        let server_hello = match read_binary_frame(&mut socket, "server hello") {
            Ok(hello) => hello,
            Err(FrameError::Plaintext) => {
                bail!(
                    "the daemon answered with a text frame; it does not speak the sealed protocol"
                )
            }
            Err(FrameError::Other(error)) => return Err(error),
        };
        let keys = handshake.finish(&server_hello, expected_ed25519)?;
        Ok(Self::from_keys(socket, keys, Side::Client))
    }

    /// Take over an already-upgraded WebSocket as the **daemon**.
    ///
    /// Reads `client_hello` and answers `server_hello`. Nothing else is read
    /// before this returns, so a client cannot slip a business message into the
    /// gap between the upgrade and the first record.
    ///
    /// A plaintext first frame is returned as [`AcceptError::Plaintext`] **along
    /// with the socket**, because the daemon owes that client one explanation
    /// frame before closing.
    pub fn accept_as_daemon(
        mut socket: tungstenite::WebSocket<S>,
        daemon_x25519: &x25519_dalek::StaticSecret,
        daemon_signing: &ed25519_dalek::SigningKey,
    ) -> Result<Self, Box<AcceptError<S>>> {
        let client_hello = match read_binary_frame(&mut socket, "client hello") {
            Ok(hello) => hello,
            Err(FrameError::Plaintext) => {
                return Err(Box::new(AcceptError::Plaintext(Box::new(socket))));
            }
            Err(FrameError::Other(error)) => {
                return Err(Box::new(AcceptError::Other(error)));
            }
        };
        let (server_hello, keys) = wire::accept(daemon_x25519, daemon_signing, &client_hello)
            .map_err(|error| Box::new(AcceptError::Other(error)))?;
        socket
            .send(Message::Binary(server_hello.into()))
            .map_err(|error| Box::new(AcceptError::Other(error.into())))?;
        Ok(Self::from_keys(socket, keys, Side::Daemon))
    }

    fn from_keys(socket: tungstenite::WebSocket<S>, keys: SessionKeys, side: Side) -> Self {
        let (sealer, opener) = match side {
            Side::Client => keys.client_side(),
            Side::Daemon => keys.daemon_side(),
        };
        Self {
            socket,
            sealer,
            opener,
            keys,
            side,
        }
    }

    /// Seal one message into a record and write it.
    ///
    /// **The counter is taken and the frame written here, with nothing between
    /// them.** A caller that must not interleave these with another caller's
    /// does so by owning this value behind a single lock; the guarantee the
    /// receiver enforces (strictly increasing counters) only holds if the
    /// counter order and the wire order are the same order.
    ///
    /// A record the peer would refuse to read is not written at all: the call
    /// fails with [`RecordTooLarge`] and the connection is left as it was.
    pub fn send(&mut self, plaintext: &[u8]) -> Result<()> {
        // Before sealing, not after. Sealing would spend a counter on a record
        // that never crosses the wire, and the opener on the other side accepts
        // only `last + 1`: the next message would then arrive looking out of
        // order and end the connection this refusal exists to protect.
        if let Some(too_large) = record_too_large(plaintext.len()) {
            return Err(too_large.into());
        }
        let record = self.sealer.seal(plaintext)?;
        self.socket
            .send(Message::Binary(record.into()))
            .context("could not write a record")?;
        Ok(())
    }

    /// Read one message. `Ok(None)` means "nothing yet or the peer is gone";
    /// the caller decides which from the socket's own state.
    pub fn read(&mut self) -> Result<Option<Vec<u8>>> {
        loop {
            let message = match self.socket.read() {
                Ok(message) => message,
                Err(tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed) => {
                    return Ok(None);
                }
                Err(tungstenite::Error::Io(error))
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) =>
                {
                    // A read timeout is not a disconnect: the caller polls.
                    return Ok(None);
                }
                Err(error) => return Err(error).context("could not read a record"),
            };
            match message {
                Message::Binary(record) => return self.opener.open(&record).map(Some),
                // A text frame here means the peer speaks the pre-encryption
                // protocol, or a middlebox stripped a record. Both end the
                // connection: continuing would mean guessing what it meant.
                Message::Text(_) => bail!(
                    "expected record, got text frame (the peer is not speaking the sealed protocol)"
                ),
                Message::Ping(payload) => self.socket.send(Message::Pong(payload))?,
                Message::Pong(_) => {}
                Message::Close(frame) => {
                    let _ = self.socket.close(frame);
                    return Ok(None);
                }
                Message::Frame(_) => {}
            }
        }
    }

    /// The keys this connection runs on.
    pub fn keys(&self) -> &SessionKeys {
        &self.keys
    }

    pub fn side(&self) -> Side {
        self.side
    }

    /// A fingerprint of the outgoing session key, for tests that must show two
    /// connections did not reuse one.
    ///
    /// **Not the key.** Sealing a fixed plaintext at a known counter yields
    /// bytes that are equal exactly when the key is equal, so two fingerprints
    /// compare without any raw key ever becoming reachable. `SessionKeys`
    /// exposes no key accessor for the same reason: a value that cannot be read
    /// cannot be logged by accident.
    ///
    /// This consumes one counter on a throwaway sealer, so calling it does not
    /// disturb the connection's own counter.
    pub fn outgoing_key_fingerprint(&self) -> [u8; 32] {
        let mut probe = self.sealer_for_fingerprint();
        let record = probe
            .seal(&[0_u8; 32])
            .expect("sealing a 32-byte probe cannot fail");
        let mut out = [0_u8; 32];
        // `counter (8) || ciphertext (32) || tag (16)`: the ciphertext is the
        // key-dependent part, and a fixed plaintext makes it a function of the
        // key alone.
        out.copy_from_slice(&record[8..40]);
        out
    }

    fn sealer_for_fingerprint(&self) -> Sealer {
        let direction = match self.side {
            Side::Client => Direction::ClientToServer,
            Side::Daemon => Direction::ServerToClient,
        };
        self.keys.sealer(direction)
    }

    /// The short authentication string for this connection.
    ///
    /// Both ends of a completed handshake produce the same digits. A user
    /// compares them once, which is what catches a relay that ran one handshake
    /// per side — such a relay produces two different strings and no amount of
    /// correct-looking traffic hides it.
    ///
    /// The pairing fingerprint checks *who* the daemon is; this checks *which
    /// connection* is in progress. Both are needed, and neither substitutes for
    /// the other.
    pub fn authentication_string(&self) -> String {
        self.keys.authentication_string()
    }

    /// The underlying socket, for setting timeouts and config.
    pub fn socket_mut(&mut self) -> &mut tungstenite::WebSocket<S> {
        &mut self.socket
    }
}

/// The largest plaintext one record may carry.
///
/// The wire limit is measured on the record, so the counter and the
/// authentication tag come out of it.
pub const MAX_RECORD_PLAINTEXT_BYTES: usize = MAX_WIRE_MESSAGE_BYTES - RECORD_OVERHEAD;

/// A message that was not sent because its record is larger than any endpoint
/// reads.
///
/// Returned before anything reaches the socket, so it describes one message
/// and not the connection: the caller fails that message and goes on sending
/// over the same connection.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct RecordTooLarge {
    /// The size the record would have had on the wire.
    pub record_bytes: usize,
    /// The largest record every endpoint reads.
    pub max_bytes: usize,
}

impl fmt::Display for RecordTooLarge {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "the record would be {} bytes on the wire, over the {}-byte limit",
            self.record_bytes, self.max_bytes
        )
    }
}

impl std::error::Error for RecordTooLarge {}

/// Whether a plaintext of `plaintext_bytes` seals into a record no endpoint
/// reads.
fn record_too_large(plaintext_bytes: usize) -> Option<RecordTooLarge> {
    // Saturating: a length near `usize::MAX` must still be refused, not wrap
    // around into a size that looks small enough to send.
    let record_bytes = plaintext_bytes.saturating_add(RECORD_OVERHEAD);
    (record_bytes > MAX_WIRE_MESSAGE_BYTES).then_some(RecordTooLarge {
        record_bytes,
        max_bytes: MAX_WIRE_MESSAGE_BYTES,
    })
}

/// Whether a failed [`SealedConnection::send`] refused the record for its
/// size, as opposed to finding the socket broken.
///
/// The two ask for different things of the caller. A broken socket ends the
/// connection; a refused record leaves it intact, and only the one message
/// that did not fit has failed.
pub fn is_record_too_large(error: &anyhow::Error) -> bool {
    error
        .chain()
        .any(|cause| cause.downcast_ref::<RecordTooLarge>().is_some())
}

/// Why a daemon could not accept a connection.
///
/// The plaintext case carries the socket back so the daemon can explain itself;
/// every other case is a plain error. That socket is large (it owns a TLS and
/// TCP stream), so the whole enum is boxed by [`SealedConnection::accept_as_daemon`]
/// rather than paid for on every `Ok` path.
pub enum AcceptError<S> {
    /// The peer's first frame was text, so it speaks the pre-encryption
    /// protocol. The socket is returned unmodified.
    Plaintext(Box<tungstenite::WebSocket<S>>),
    Other(anyhow::Error),
}

/// What went wrong reading a handshake frame.
enum FrameError {
    /// A text frame where a binary hello was required.
    Plaintext,
    Other(anyhow::Error),
}

/// Read one binary frame, refusing anything else.
fn read_binary_frame<S: Read + Write>(
    socket: &mut tungstenite::WebSocket<S>,
    what: &str,
) -> Result<Vec<u8>, FrameError> {
    loop {
        let message = socket
            .read()
            .map_err(|error| FrameError::Other(error.into()))?;
        match message {
            Message::Binary(payload) => return Ok(payload.into()),
            Message::Ping(payload) => {
                socket
                    .send(Message::Pong(payload))
                    .map_err(|error| FrameError::Other(error.into()))?;
            }
            Message::Text(_) => return Err(FrameError::Plaintext),
            Message::Pong(_) | Message::Frame(_) => {}
            Message::Close(_) => {
                return Err(FrameError::Other(anyhow::anyhow!(
                    "peer closed during the {what} exchange"
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::sync::{Arc, Mutex};
    use tungstenite::protocol::Role;

    /// One end of an in-memory byte pipe: what either end writes, the other
    /// reads. Reading an empty pipe reports `WouldBlock`, the same way a socket
    /// with a read timeout does.
    #[derive(Clone)]
    struct PipeEnd {
        buffers: Arc<Mutex<[Vec<u8>; 2]>>,
        side: usize,
    }

    fn pipe() -> (PipeEnd, PipeEnd) {
        let buffers = Arc::new(Mutex::new([Vec::new(), Vec::new()]));
        (
            PipeEnd {
                buffers: buffers.clone(),
                side: 0,
            },
            PipeEnd { buffers, side: 1 },
        )
    }

    impl io::Read for PipeEnd {
        fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
            let mut buffers = self.buffers.lock().unwrap();
            let mine = &mut buffers[self.side];
            if mine.is_empty() {
                return Err(io::Error::new(io::ErrorKind::WouldBlock, "nothing to read"));
            }
            let length = out.len().min(mine.len());
            out[..length].copy_from_slice(&mine[..length]);
            mine.drain(..length);
            Ok(length)
        }
    }

    impl io::Write for PipeEnd {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.buffers.lock().unwrap()[1 - self.side].extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// A client and a daemon that share keys and a pipe, as if a handshake had
    /// just completed between them. No WebSocket handshake crosses the pipe:
    /// both ends are built past it, which is the state the handshake leaves.
    fn connected_pair() -> (SealedConnection<PipeEnd>, SealedConnection<PipeEnd>) {
        let derive = || SessionKeys::derive(b"sealed connection tests", &[0x5a_u8; 32]);
        let (client_stream, daemon_stream) = pipe();
        let client = SealedConnection::from_keys(
            tungstenite::WebSocket::from_raw_socket(client_stream, Role::Client, None),
            derive(),
            Side::Client,
        );
        let daemon = SealedConnection::from_keys(
            tungstenite::WebSocket::from_raw_socket(daemon_stream, Role::Server, None),
            derive(),
            Side::Daemon,
        );
        (client, daemon)
    }

    /// The wire limit is spent on the record, so the last byte of headroom is
    /// the tag's and the counter's, not the plaintext's.
    #[test]
    fn the_wire_limit_is_measured_on_the_record_not_the_plaintext() {
        assert_eq!(record_too_large(MAX_RECORD_PLAINTEXT_BYTES), None);
        assert_eq!(
            record_too_large(MAX_RECORD_PLAINTEXT_BYTES + 1),
            Some(RecordTooLarge {
                record_bytes: MAX_WIRE_MESSAGE_BYTES + 1,
                max_bytes: MAX_WIRE_MESSAGE_BYTES,
            })
        );
        // Adding the overhead must not wrap a huge length into a small one.
        assert_eq!(
            record_too_large(usize::MAX).map(|refused| refused.record_bytes),
            Some(usize::MAX)
        );
    }

    /// An oversized message is refused as that message and nothing else: the
    /// daemon never sees it, the counter it would have taken is still free,
    /// and the next record opens as though nothing had been queued.
    #[test]
    fn an_oversized_record_is_refused_and_the_connection_goes_on() {
        let (mut client, mut daemon) = connected_pair();
        let oversized = vec![0_u8; MAX_RECORD_PLAINTEXT_BYTES + 1];

        let error = client
            .send(&oversized)
            .expect_err("a record over the wire limit must not be sent");
        drop(oversized);
        assert!(is_record_too_large(&error), "{error:#}");
        assert_eq!(
            error.downcast_ref::<RecordTooLarge>(),
            Some(&RecordTooLarge {
                record_bytes: MAX_WIRE_MESSAGE_BYTES + 1,
                max_bytes: MAX_WIRE_MESSAGE_BYTES,
            })
        );

        // The opener accepts only `last + 1`. Had the refused message spent a
        // counter, this record would arrive as 2 and end the connection.
        client
            .send(b"still connected")
            .expect("the socket is intact");
        assert_eq!(
            daemon.read().expect("the record opens").as_deref(),
            Some(&b"still connected"[..])
        );
        assert_eq!(client.sealer.counter(), 1);
    }

    /// A failure that is not about size is not mistaken for one: the caller
    /// must still treat it as a broken connection.
    #[test]
    fn a_broken_socket_is_not_reported_as_an_oversized_record() {
        let error = anyhow::Error::new(io::Error::new(io::ErrorKind::BrokenPipe, "gone"))
            .context("could not write a record");
        assert!(!is_record_too_large(&error));
    }
}
