//! Bluetooth (AAW) bootstrap that ends in a `TcpTransport`.
//!
//! Same shape as the USB transport at `src/usb/`: a `connect()` constructor
//! that performs all the system-level bring-up (discoverable + Just Works
//! agent → wait for car-initiated pair → RFCOMM → WiFi handshake → join
//! HU's hotspot → TCP connect) and yields a real [`Transport`]
//! implementation. From the rest of the stack's point of view the result is
//! indistinguishable from `TcpTransport::new(stream)` — once on the HU's
//! WiFi the AA wire protocol is plain TCP+TLS, byte-for-byte identical to
//! the openauto dev transport.
//!
//! # Operator flow
//!
//! Pairing is **car-initiated**: open the car's AA Wireless setup, pick
//! `smartcar`, accept Just Works. No `--bt-target`, no `bluetoothctl pair`,
//! no env var. After the first pairing the bond is cached in BlueZ and
//! subsequent boots auto-resume.
//!
//! # System requirements (board side)
//!
//! - BlueZ ≥ 5.55 with the `Class=0x6c020c` (phone) tuning from the ansible
//!   `bluetooth` role.
//! - wpa_supplicant + nl80211 driver for the wlan0 interface.
//! - systemd-networkd configured to DHCP wlan0 (the `network` role ships
//!   `/etc/systemd/network/40-wlan0.network`).
//! - `iw`, `ip` userspace tools on PATH.
//!
//! Provisioned by `python3 scripts/board_provision.py` and documented in
//! `docs/board-setup.md`.

mod error;
mod handshake;
mod pair;
mod proto;
mod rfcomm;
mod wpa;

use std::time::{Duration, Instant};

use tokio::net::TcpStream;
use tracing::{info, warn};

pub use error::BtError;

use crate::TcpTransport;

/// Configuration for [`BtTransport::connect`].
#[derive(Debug, Clone)]
pub struct BtConfig {
    /// How long to keep the adapter discoverable + Just Works agent
    /// registered while waiting for the operator to pair the car. Default
    /// 10 minutes per attempt — generous enough for an operator to drive
    /// up, open AA setup, and tap `smartcar`. When this elapses the unit
    /// exits and systemd restarts us (no `StartLimitBurst` on the bt
    /// branch of the unit template), so practically the board advertises
    /// for as long as it's powered.
    pub pair_wait_timeout: Duration,
    /// How long to wait for the AAWG RFCOMM channel to come up. The phone is the
    /// RFCOMM client: `drive_aawg_dial` dials the car's AAWG on its live ACL
    /// (never a cold page), and we also accept an inbound dial on the same
    /// profile — whichever stream arrives first wins. Default 180 s — generous
    /// enough to span several of the car's page / SDP-browse / disconnect cycles
    /// while the operator works through the car's Android Auto UI.
    pub rfcomm_connect_timeout: Duration,
    /// Timeout for joining the HU's WiFi network. Default 25 s.
    pub wifi_join_timeout: Duration,
    /// Timeout for the DHCP lease on wlan0. Default 60 s — DHCP is slow on this
    /// hardware: the Allwinner combo chip shares its radio between BT and WiFi,
    /// and the car tears the BR/EDR link down right as we start DHCP, so early
    /// DISCOVERs get dropped and networkd backs off (real BMW MGU18 capture:
    /// carrier at +0 s, lease at +16 s). The old 15 s budget expired ~1 s before
    /// the lease landed, erroring the whole bootstrap. The success path returns
    /// the instant the lease arrives, so a generous ceiling only helps.
    pub dhcp_timeout: Duration,
    /// Timeout for the outbound TCP connect to the HU. Default 10 s.
    pub tcp_connect_timeout: Duration,
}

impl Default for BtConfig {
    fn default() -> Self {
        Self {
            pair_wait_timeout: Duration::from_secs(600),
            rfcomm_connect_timeout: Duration::from_secs(180),
            wifi_join_timeout: Duration::from_secs(25),
            dhcp_timeout: Duration::from_secs(60),
            tcp_connect_timeout: Duration::from_secs(10),
        }
    }
}

/// Thin wrapper around the BT bootstrap that returns the eventual
/// `TcpTransport`. Kept as a struct (rather than a free function) so a
/// future version can hold the `bluer::Session` and tear it down on Drop.
pub struct BtTransport;

impl BtTransport {
    /// Run the full AAW bootstrap.
    ///
    /// Returns a ready-to-use `TcpTransport` connected to the head unit
    /// over the WiFi network the HU just brought up.
    pub async fn connect(cfg: BtConfig) -> Result<TcpTransport, BtError> {
        info!("bt: starting AAW bootstrap");

        // 1. BlueZ adapter: alias=smartcar, discoverable, Just Works agent
        // registered, AAWG profile in SDP. `bundle.aawg_streams` is the
        // mpsc receiver where the Profile's `NewConnection` callback
        // delivers any AAWG RFCOMM stream — inbound or outbound. The
        // whole bundle stays alive for the lifetime of `connect`.
        // BlueZ can return org.bluez.Error.Busy (or the adapter object may be
        // briefly absent) when we start right after bluetoothd on a fresh /
        // power-cycled boot. Retry rather than crash and burn a systemd restart
        // cycle — each failed attempt drops its partial Session, cleanly
        // unregistering anything it set up.
        let mut bundle = {
            let mut last: Option<BtError> = None;
            let mut ready = None;
            for attempt in 1..=8u32 {
                match pair::open_adapter().await {
                    Ok(b) => {
                        ready = Some(b);
                        break;
                    }
                    Err(e) => {
                        warn!(attempt, error = %e, "bt: open_adapter failed (BlueZ busy/not-ready?); retrying");
                        last = Some(e);
                        tokio::time::sleep(Duration::from_millis(750)).await;
                    }
                }
            }
            ready.ok_or_else(|| last.expect("retry loop ran at least once"))?
        };
        let adapter = &bundle.adapter;

        // 2. Wait for a paired AAW peer to appear. On first boot the
        // operator opens AA Wireless on the car and selects `smartcar`;
        // BlueZ accepts Just Works via the agent, the bond is cached, and
        // this function returns. On subsequent boots the bond is already
        // there and this returns immediately.
        let device = pair::wait_for_aaw_device(adapter, cfg.pair_wait_timeout).await?;
        let car_addr = device.address();

        // Trust the bonded peer. Hands-free car kits (BMW/Audi) won't reliably
        // accept connections from — or initiate them to — an untrusted device,
        // and our pairing path never set this. Real-car evidence: the BMW left
        // us `Trusted: no` and never dialed us inbound. Best-effort; a failure
        // here must not abort the bootstrap.
        if let Err(e) = device.set_trusted(true).await {
            warn!(%car_addr, error = %e, "bt: set_trusted(true) failed; continuing");
        } else {
            info!(%car_addr, "bt: marked car as trusted");
        }

        // We register our OWN HSP/HFP Audio-Gateway profiles as SLC responders
        // in `open_adapter` (so the car classifies us as an awake phone), but we
        // deliberately do NOT call `device.connect()` here — that's BlueZ's
        // "ConnectAllProfiles" entry point, which would make US the client
        // dialing every UUID the car advertises (HFP, A2DP-sink, AVRCP, PBAP,
        // MAP, …) and driving profiles we don't speak. Arriving as a phone and
        // asking for profiles we don't drive made the Audi infotainment reboot
        // mid-handshake (`a2dp-sink profile connect failed … Protocol not
        // available`). We only want AAWG, so we target just that UUID.

        // 3. AAWG RFCOMM. Per docs/phone-bluetooth-handshake.md §3 the phone is
        // the RFCOMM CLIENT: it dials the car's AA-Wireless channel. The car
        // hosts the AAWG server and advertises its channel in SDP — confirmed by
        // HCI capture, where the car's own SDP response carries `4de17a00`. The
        // previous "inbound-only" stance deadlocked: the car waits for the phone
        // to dial, the phone waited for the car, so AAWG never opened (HFP came
        // up, then a flat 180 s timeout).
        //
        // So we DRIVE the dial (`drive_aawg_dial`) on the car's live ACL — never
        // a cold page (that draws a Page Timeout and a re-pair thrash on a BMW).
        // We ALSO keep our own AAWG Profile registered, so a car that dials
        // inbound lands on the same `NewConnection` callback. Both outbound
        // (BlueZ delivers our own `connect_profile` result to the profile) and
        // inbound streams arrive on `aawg_streams`; first one wins.
        let race_start = Instant::now();
        info!(
            %car_addr,
            "bt: dialing the car's AAWG on its live ACL (phone = RFCOMM client) + accepting inbound"
        );
        // The dialer waits for the car's own RFCOMM session (HFP/HSP-AG accept,
        // signalled via `ag_connected`) before dialing, so `connect_profile`
        // reuses that session instead of colliding with the car's PSM-3 setup.
        let dialer = tokio::spawn(pair::drive_aawg_dial(
            device.clone(),
            bundle.ag_connected.clone(),
        ));
        let stream = match tokio::time::timeout(
            cfg.rfcomm_connect_timeout,
            bundle.aawg_streams.recv(),
        )
        .await
        {
            Ok(Some(s)) => {
                dialer.abort();
                info!(
                    %car_addr,
                    elapsed_ms = race_start.elapsed().as_millis() as u64,
                    "bt: AAWG RFCOMM stream ready"
                );
                s
            }
            Ok(None) => {
                dialer.abort();
                return Err(BtError::Framing(
                    "AAWG Profile channel closed without delivering a Stream".into(),
                ));
            }
            Err(_) => {
                dialer.abort();
                warn!(
                    %car_addr,
                    elapsed_ms = race_start.elapsed().as_millis() as u64,
                    "bt: timed out waiting for AAWG RFCOMM (outbound dial + inbound accept)"
                );
                return Err(BtError::ConnectTimeout);
            }
        };

        let mut framed = rfcomm::Framed::from_stream(stream);

        // 4. Phone-side AAW handshake.
        let outcome = handshake::run_phone_side(&mut framed).await?;
        // The RFCOMM control channel has done its one job (the credential
        // exchange). Shut it down gracefully (FIN + ~150 ms drain) before it
        // drops, rather than a bare close — mirrors aa-proxy-rs. The `&mut`
        // borrow from `run_phone_side` has ended, so we can consume `framed`.
        framed.shutdown().await;

        // 5. Bring up wlan0 STA, join HU's AP, wait for DHCP.
        let _our_ip =
            wpa::join_hu_network(&outcome.creds, cfg.wifi_join_timeout, cfg.dhcp_timeout).await?;

        // 6. TCP connect outward to the HU's AA listener (we are the client).
        info!(hu = %outcome.hu_tcp_target, "bt: TCP connecting to HU");
        let stream = tokio::time::timeout(
            cfg.tcp_connect_timeout,
            TcpStream::connect(outcome.hu_tcp_target.as_str()),
        )
        .await
        .map_err(|_| BtError::TcpConnectTimeout)?
        .map_err(BtError::Io)?;
        // Disable Nagle on the real-car path — the AA control channel sends many
        // small latency-sensitive frames. Best-effort; not fatal.
        if let Err(e) = stream.set_nodelay(true) {
            warn!(error = %e, "bt: set_nodelay(true) failed; proceeding");
        }

        info!("bt: AAW bootstrap complete — handing off to TcpTransport");
        Ok(TcpTransport::new(stream))
    }
}
