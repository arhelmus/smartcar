//! AAW WiFi-credentials handshake — phone-side.
//!
//! Direction is **reversed** vs. aa-proxy-rs (which impersonates the head
//! unit): we send what aa-proxy-rs reads and read what aa-proxy-rs sends.
//!
//! Order, confirmed against aa-proxy-rs/src/bluetooth.rs:
//!
//! 1. HU → phone: `WIFI_START_REQUEST { ip_address, port }`        — HU's AA listener address
//! 2. phone → HU: `WIFI_INFO_REQUEST {}`                            — empty; "give me your WiFi creds"
//! 3. HU → phone: `WIFI_INFO_RESPONSE { ssid, key, bssid, sec, ap_type }` — credentials
//! 4. phone → HU: `WIFI_START_RESPONSE { status = SUCCESS }`        — ack
//! 5. phone → HU: `WIFI_CONNECTION_STATUS { status = SUCCESS }`     — final status
//!
//! Some HUs additionally send `WIFI_VERSION_REQUEST` (id 4) at any point in
//! the exchange — typically before step 1, but BMW iDrive has been seen to
//! interleave it. [`recv_handshake_msg`] absorbs it transparently and
//! replies with a canned `WifiVersionResponse`, so the state machine in
//! [`run_phone_side`] only sees real AAW step messages.

use std::time::Duration;

use bytes::BytesMut;
use prost::Message as ProstMessage;
use tracing::{info, warn};

use super::error::BtError;
use super::proto::aaw::{
    MessageId, Status, WifiConnectionStatus, WifiInfoRequest, WifiInfoResponse, WifiStartRequest,
    WifiStartResponse, WifiVersionRequest, WifiVersionResponse,
};
use super::rfcomm::Framed;
use super::wpa::WifiCreds;

/// Per-step RFCOMM read timeout. Long enough for slow HU firmware (BMW iDrive
/// has been observed to stall 1–3 s between steps), short enough to bail if
/// the HU has wandered off.
const STEP_TIMEOUT: Duration = Duration::from_secs(15);

/// Output of a successful handshake: where to TCP-connect once we're on the
/// HU's WiFi, plus the credentials to give wpa_supplicant.
pub struct HandshakeOutcome {
    /// HU's listening address (`host:port`) on the WiFi network it will
    /// create. Kept as a string and resolved at `TcpStream::connect` time —
    /// a literal IP (10.0.0.1) is the common case; a hostname also works.
    pub hu_tcp_target: String,
    /// Credentials for the HU's WiFi AP (we are the STA).
    pub creds: WifiCreds,
}

/// Read a frame from the HU, transparently handling `WifiVersionRequest`.
///
/// If the next message is a `WifiVersionRequest`, we reply with a canned
/// `WifiVersionResponse` and keep reading until a non-version message
/// arrives. Field meanings for the version exchange aren't documented;
/// aa-proxy-rs replies with four small integers and an empty string —
/// mirror that.
async fn recv_handshake_msg(
    framed: &mut Framed,
    timeout: Duration,
) -> Result<(MessageId, BytesMut), BtError> {
    loop {
        let (id, body) = framed.recv(timeout).await?;
        if id == MessageId::WifiVersionRequest {
            let _ = WifiVersionRequest::decode(body.as_ref())?;
            info!("aaw: WifiVersionRequest — replying with canned WifiVersionResponse");
            let resp = WifiVersionResponse {
                unknown_value_a: 1,
                unknown_value_b: 2,
                unknown_value_c: None,
                unknown_value_d: 0,
            };
            framed.send(MessageId::WifiVersionResponse, &resp).await?;
            continue;
        }
        return Ok((id, body));
    }
}

/// Run the phone-side AAW handshake on an open RFCOMM stream and return what
/// to do with the result.
pub async fn run_phone_side(framed: &mut Framed) -> Result<HandshakeOutcome, BtError> {
    // ── Step 1 ───────────────────────────────────────────────────────────────
    let start_req: WifiStartRequest = loop {
        let (id, body) = recv_handshake_msg(framed, STEP_TIMEOUT).await?;
        match id {
            MessageId::WifiStartRequest => {
                let req = WifiStartRequest::decode(body.as_ref())?;
                info!(ip = %req.ip_address, port = req.port, "aaw: WifiStartRequest from HU");
                break req;
            }
            other => {
                warn!(?other, "aaw: unexpected message during step 1; ignoring");
            }
        }
    };

    // ── Step 2 ───────────────────────────────────────────────────────────────
    framed
        .send(MessageId::WifiInfoRequest, &WifiInfoRequest {})
        .await?;

    // ── Step 3 ───────────────────────────────────────────────────────────────
    let info_resp: WifiInfoResponse = loop {
        let (id, body) = recv_handshake_msg(framed, STEP_TIMEOUT).await?;
        match id {
            MessageId::WifiInfoResponse => break WifiInfoResponse::decode(body.as_ref())?,
            other => warn!(?other, "aaw: unexpected message during step 3; ignoring"),
        }
    };
    info!(
        ssid = %info_resp.ssid,
        bssid = %info_resp.bssid,
        security = ?info_resp.security_mode(),
        "aaw: HU WifiInfoResponse"
    );

    // ── Step 4 ───────────────────────────────────────────────────────────────
    let start_resp = WifiStartResponse {
        ip_address: None,
        port: None,
        status: Status::Success as i32,
    };
    framed
        .send(MessageId::WifiStartResponse, &start_resp)
        .await?;

    // ── Step 5 ───────────────────────────────────────────────────────────────
    let conn_status = WifiConnectionStatus {
        status: Status::Success as i32,
        error_message: None,
    };
    framed
        .send(MessageId::WifiConnectionStatus, &conn_status)
        .await?;

    // Compose outcome.
    let hu_tcp_target = format!("{}:{}", start_req.ip_address, start_req.port);

    let creds = WifiCreds {
        ssid: info_resp.ssid.clone(),
        psk: info_resp.password.clone(),
        bssid: info_resp.bssid.clone(),
        security: info_resp.security_mode(),
    };

    Ok(HandshakeOutcome {
        hu_tcp_target,
        creds,
    })
}
