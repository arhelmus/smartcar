//! RFCOMM client + framed codec for AAW handshake messages.
//!
//! Frame layout (matches aa-proxy-rs / aawgd):
//!
//! ```text
//! ┌──────────────┬──────────────┬────────────────┐
//! │ u16 BE  len  │ u16 BE id    │  protobuf body │
//! └──────────────┴──────────────┴────────────────┘
//!  bytes 0..2     2..4           4..4+len
//! ```
//!
//! `len` is the length of the protobuf body only — the 4-byte header is *not*
//! counted. The header constant in `aa-proxy-rs` is `HEADER_LEN = 4`.

use std::fmt::Write as _;

use bluer::rfcomm::Stream;
use bytes::{Buf, BufMut, BytesMut};
use prost::Message as ProstMessage;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tracing::{debug, warn};

use super::error::BtError;
use super::proto::aaw::MessageId;

/// AAW SDP profile UUID — `4de17a00-52cb-11e6-bdf4-0800200c9a66`.
///
/// Source: `aa-proxy-rs/src/bluetooth.rs:42`. Used here both to register
/// the local Profile in `pair::open_adapter` (so cars filtering their pair
/// list by SDP UUID see us) and as the argument to `device.connect_profile(
/// &AAWG_PROFILE_UUID)` (so BlueZ resolves the channel from its on-disk
/// SDP cache and opens the RFCOMM connection without us touching it).
pub const AAWG_PROFILE_UUID: uuid::Uuid = uuid::uuid!("4de17a00-52cb-11e6-bdf4-0800200c9a66");

/// Headset-Profile Audio-Gateway UUID — `0x1112`. This is the *phone* side of
/// HSP (the car is the Headset, `0x1108`; it dials our AG). We register it as
/// an accept-and-drop profile so the car classifies the board as an awake
/// phone. Mirror of aa-proxy-rs's car-side HS registration (bluetooth.rs).
pub const HSP_AG_UUID: uuid::Uuid = uuid::uuid!("00001112-0000-1000-8000-00805f9b34fb");

/// Hands-Free-Profile Audio-Gateway UUID — `0x111f`. The HFP equivalent of
/// [`HSP_AG_UUID`]; registered for the same accept-and-drop "I am a phone"
/// identity reason.
pub const HFP_AG_UUID: uuid::Uuid = uuid::uuid!("0000111f-0000-1000-8000-00805f9b34fb");

/// Header is `[u16 length][u16 message_id]` — 4 bytes total.
const HEADER_LEN: usize = 4;

/// A framed RFCOMM session over an open `bluer::rfcomm::Stream`.
pub struct Framed {
    stream: Stream,
    read_buf: BytesMut,
}

impl Framed {
    /// Wrap an already-open RFCOMM `Stream` with the AAW frame codec.
    ///
    /// The Stream comes from BlueZ's `Profile.NewConnection` callback. The
    /// PRIMARY path is now INBOUND: we present the AAWG RFCOMM as a server
    /// (`role=Server`) and the car opens it on the live post-pair ACL it holds;
    /// our drainer accepts it. (We no longer cold-page the car outbound — that
    /// triggered a re-pair thrash and never opened RFCOMM; see `mod.rs` step 3.)
    /// The AAW byte stream is identical from here on regardless of direction.
    pub fn from_stream(stream: Stream) -> Self {
        Self {
            stream,
            read_buf: BytesMut::with_capacity(1024),
        }
    }

    /// Send one framed AAW message.
    pub async fn send<M: ProstMessage>(&mut self, id: MessageId, msg: &M) -> Result<(), BtError> {
        let mut body = Vec::with_capacity(msg.encoded_len());
        msg.encode(&mut body).map_err(BtError::Encode)?;
        if body.len() > u16::MAX as usize {
            return Err(BtError::Framing(format!(
                "AAW message {id:?} body too large: {} bytes",
                body.len()
            )));
        }

        let mut frame = BytesMut::with_capacity(HEADER_LEN + body.len());
        frame.put_u16(body.len() as u16);
        frame.put_u16(id as u16);
        frame.extend_from_slice(&body);

        // Log the parsed fields AND the raw 4-byte header bytes alongside
        // a short prefix of the body — when something looks off mid-handshake
        // (unknown id, suspicious length, off-by-one) the raw bytes are
        // exactly what's needed and they're cheap to record.
        debug!(
            ?id,
            body_bytes = body.len(),
            header = %fmt_hex(&frame[..HEADER_LEN]),
            body_prefix = %fmt_hex_prefix(&body, 32),
            "rfcomm: tx frame"
        );
        self.stream.write_all(&frame).await.map_err(BtError::Io)?;
        self.stream.flush().await.map_err(BtError::Io)?;
        Ok(())
    }

    /// Receive one framed AAW message. Returns the message id and the
    /// undecoded body bytes — callers decode into the concrete type.
    pub async fn recv(&mut self, timeout: Duration) -> Result<(MessageId, BytesMut), BtError> {
        // Read until we have HEADER_LEN bytes.
        while self.read_buf.len() < HEADER_LEN {
            self.fill(timeout).await?;
        }
        // Snapshot the raw header now, so even an unknown-id error message
        // can include it verbatim.
        let raw_header = [
            self.read_buf[0],
            self.read_buf[1],
            self.read_buf[2],
            self.read_buf[3],
        ];
        let len = u16::from_be_bytes([raw_header[0], raw_header[1]]) as usize;
        let id_raw = u16::from_be_bytes([raw_header[2], raw_header[3]]) as i32;

        while self.read_buf.len() < HEADER_LEN + len {
            self.fill(timeout).await?;
        }

        self.read_buf.advance(HEADER_LEN);
        let body = self.read_buf.split_to(len);

        let id = MessageId::try_from(id_raw).map_err(|_| {
            BtError::Framing(format!(
                "unknown AAW message id {id_raw} (raw header {})",
                fmt_hex(&raw_header)
            ))
        })?;

        debug!(
            ?id,
            body_bytes = body.len(),
            header = %fmt_hex(&raw_header),
            body_prefix = %fmt_hex_prefix(&body, 32),
            "rfcomm: rx frame"
        );
        Ok((id, body))
    }

    async fn fill(&mut self, timeout: Duration) -> Result<(), BtError> {
        let n = tokio::time::timeout(timeout, self.stream.read_buf(&mut self.read_buf))
            .await
            .map_err(|_| BtError::ReadTimeout)?
            .map_err(BtError::Io)?;
        if n == 0 {
            warn!("rfcomm: peer closed during read");
            return Err(BtError::PeerClosed);
        }
        Ok(())
    }

    /// Gracefully shut down the RFCOMM control channel after the bootstrap.
    ///
    /// The AAW handshake is a one-shot credential exchange; once the HU's
    /// Wi-Fi creds are read the channel is done and the real session runs over
    /// Wi-Fi/TCP. We send a FIN and give BlueZ ~150 ms to flush in-flight
    /// frames before the `Stream` drops — mirroring aa-proxy-rs, which shuts
    /// the RFCOMM down then sleeps before disconnecting (bluetooth.rs:914-917).
    /// Errors are non-fatal (logged at debug).
    pub async fn shutdown(mut self) {
        if let Err(e) = self.stream.shutdown().await {
            debug!(error = %e, "rfcomm: shutdown error (ignored)");
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
    }
}

/// Format a byte slice as space-separated hex pairs (`00 11 22 33`).
fn fmt_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        write!(&mut s, "{b:02x}").unwrap();
    }
    s
}

/// Format the first `max` bytes of `bytes` as hex, suffixed with `…` if
/// truncated. Use for body previews — keeps the log line bounded while
/// surfacing enough leading bytes to spot a protobuf type byte or a
/// printable SSID prefix.
fn fmt_hex_prefix(bytes: &[u8], max: usize) -> String {
    if bytes.len() <= max {
        fmt_hex(bytes)
    } else {
        format!("{} … (+{} more)", fmt_hex(&bytes[..max]), bytes.len() - max)
    }
}

/// Minimal HFP **Audio-Gateway** service-level-connection (SLC) responder.
///
/// A hands-free car (the HF) connects to our registered AG RFCOMM and runs the
/// SLC AT handshake. A real phone answers it; our previous accept-and-drop stub
/// did not, so the car never saw a "connected phone" and (hypothesis) never
/// went on to open AAWG. Here we answer just enough of the handshake
/// (`BRSF`/`CIND`/`CMER`/`CHLD`) and then HOLD the link open so the car
/// considers a phone present. We advertise NO optional AG features (`+BRSF: 0`)
/// to keep the handshake trivial — no codec/3-way/HF-indicator negotiation.
///
/// AT commands are CR-terminated; responses are `\r\n<payload>\r\n`. Everything
/// we don't specifically handle gets a bare `OK` (permissive on purpose).
pub async fn run_hfp_ag_slc(mut stream: Stream) {
    let mut buf = [0u8; 512];
    let mut acc = String::new();
    loop {
        let n = match stream.read(&mut buf).await {
            Ok(0) => {
                debug!("hfp-ag: HF closed the control channel");
                return;
            }
            Ok(n) => n,
            Err(e) => {
                debug!(error = %e, "hfp-ag: read error");
                return;
            }
        };
        acc.push_str(&String::from_utf8_lossy(&buf[..n]));
        while let Some(pos) = acc.find('\r') {
            let line: String = acc.drain(..=pos).collect();
            let cmd = line.trim_matches(|c: char| c == '\r' || c == '\n' || c == ' ');
            if cmd.is_empty() {
                continue;
            }
            let reply = hfp_ag_reply(cmd);
            debug!(cmd, "hfp-ag: HF command; replying SLC");
            if let Err(e) = stream.write_all(reply.as_bytes()).await {
                debug!(error = %e, "hfp-ag: write error");
                return;
            }
            let _ = stream.flush().await;
        }
    }
}

/// Build the AG reply for one HF AT command (see [`run_hfp_ag_slc`]).
fn hfp_ag_reply(cmd: &str) -> String {
    const OK: &str = "\r\nOK\r\n";
    if cmd.starts_with("AT+BRSF=") {
        // AG features bitmap = 0 → no optional features → simplest SLC.
        format!("\r\n+BRSF: 0\r\n{OK}")
    } else if cmd.starts_with("AT+CIND=?") {
        // Indicator definitions the HF expects before it reads values.
        format!(
            "\r\n+CIND: (\"service\",(0,1)),(\"call\",(0,1)),(\"callsetup\",(0,3)),\
             (\"callheld\",(0,2)),(\"signal\",(0,5)),(\"roam\",(0,1)),(\"battchg\",(0,5))\r\n{OK}"
        )
    } else if cmd.starts_with("AT+CIND?") {
        // Current values: in-service, no call, full signal, full battery.
        format!("\r\n+CIND: 1,0,0,0,5,0,5\r\n{OK}")
    } else if cmd.starts_with("AT+CHLD=?") {
        format!("\r\n+CHLD: (0,1,2,3)\r\n{OK}")
    } else if cmd.starts_with("AT+CGMI") {
        format!("\r\nsmartcar\r\n{OK}")
    } else {
        // AT+CMER, AT+CMEE, AT+BAC, AT+BIND*, AT+VGS, AT+VGM, AT+XAPL, … → OK.
        OK.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::{fmt_hex, fmt_hex_prefix};

    #[test]
    fn hex_format() {
        assert_eq!(fmt_hex(&[]), "");
        assert_eq!(fmt_hex(&[0]), "00");
        assert_eq!(fmt_hex(&[0xde, 0xad, 0xbe, 0xef]), "de ad be ef");
    }

    #[test]
    fn hex_prefix_truncates() {
        let buf = [0x01_u8; 40];
        let out = fmt_hex_prefix(&buf, 8);
        assert!(out.starts_with("01 01 01 01 01 01 01 01 … "));
        assert!(out.ends_with("(+32 more)"));
    }

    #[test]
    fn hex_prefix_no_truncation() {
        let buf = [0x42, 0x43];
        assert_eq!(fmt_hex_prefix(&buf, 8), "42 43");
    }
}
