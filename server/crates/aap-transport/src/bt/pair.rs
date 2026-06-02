//! BlueZ adapter + paired-device helpers.
//!
//! AAW pairing flow is **car-initiated**: the user opens Android Auto
//! Wireless setup on the head unit, the HU scans BR/EDR, the operator picks
//! `smartcar` on the car's UI, the HU sends the pair request, and BlueZ
//! accepts it via the Just Works agent registered here. The board never
//! initiates pairing (`bluetoothctl pair`), and the operator never has to
//! type a BD_ADDR anywhere.
//!
//! After pairing, BlueZ caches the bond. Subsequent boots find the paired
//! peer automatically by scanning the adapter's paired-device list for one
//! that exposes the AAWG SDP profile UUID.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bluer::{
    agent::{Agent, AgentHandle},
    rfcomm::{Profile, ProfileHandle, Stream as RfcommStream},
    Adapter, AdapterEvent, Device, DeviceEvent, DeviceProperty, Session,
};
use futures::{FutureExt, StreamExt};
use tokio::sync::{mpsc, Notify};
use tokio::task::JoinHandle;
use tokio::time::sleep;
use tracing::{debug, info, warn};

use super::error::BtError;
use super::rfcomm::{AAWG_PROFILE_UUID, HFP_AG_UUID, HSP_AG_UUID};

/// Process-wide one-shot for the "still waiting" info log so a
/// systemd-restart-on-failure loop doesn't flood the journal with one
/// duplicate "waiting for AAW peer" per restart cycle.
static WAITING_LOGGED: AtomicBool = AtomicBool::new(false);

/// Adapter alias advertised on BR/EDR (and used as the BLE local name if/when
/// we add LE advertising). Cars see this in their AA Wireless pair list.
const ADVERTISED_NAME: &str = "smartcar";

/// Phone Class-of-Device the `bluetooth` ansible role sets in
/// /etc/bluetooth/main.conf (major class Phone / minor Smartphone). BlueZ's
/// Class is not D-Bus-writable, so we can only assert it at runtime.
const PHONE_COD: u32 = 0x006c_020c;

/// How long [`drive_aawg_dial`] waits, after the car's ACL comes up, for the
/// car to open its OWN RFCOMM session (signalled when our HFP/HSP-AG accepts
/// the car's control stream) before dialing AAWG anyway. Dialing only once the
/// car's RFCOMM session exists lets `connect_profile` reuse it instead of
/// racing the car to open a second PSM-3 L2CAP channel — the race the BMW loses
/// by refusing ours with "no resources" (`br-connection-refused`). The fallback
/// covers head units that never run HFP, so we still dial. The BMW MGU connects
/// HFP ~1.5 s after the ACL, so this is generous.
const AG_WAIT_FALLBACK: Duration = Duration::from_secs(8);

/// Acquire the BlueZ session + default adapter, retrying briefly. On a fresh or
/// power-cycled boot smartcar-server can start before bluetoothd has published
/// the adapter object, surfacing as "the target object was either not present
/// or removed". Rather than crash (and burn a systemd restart), retry ~5 s.
async fn open_session_and_adapter() -> Result<(Session, Adapter), BtError> {
    let mut last: Option<bluer::Error> = None;
    for attempt in 1..=10u32 {
        match Session::new().await {
            Ok(session) => match session.default_adapter().await {
                Ok(adapter) => return Ok((session, adapter)),
                Err(e) => {
                    debug!(attempt, error = %e, "bt: default_adapter not ready; retrying");
                    last = Some(e);
                }
            },
            Err(e) => {
                debug!(attempt, error = %e, "bt: BlueZ session not ready; retrying");
                last = Some(e);
            }
        }
        sleep(Duration::from_millis(500)).await;
    }
    Err(BtError::Bluez(last.expect("retry loop ran at least once")))
}

/// Bundle returned by [`open_adapter`]. Caller keeps it alive for as long as
/// the board should be advertising / acceptive — drop all fields to
/// unregister.
pub struct AdapterBundle {
    /// Kept alive so the BlueZ D-Bus connection stays open for the lifetime
    /// of the bundle. Dropping the Session closes everything else with it.
    pub _session: Session,
    pub adapter: Adapter,
    /// Just Works pairing agent. Keeps incoming pair requests auto-accepted
    /// for as long as it's alive.
    pub _agent: AgentHandle,
    /// Background task that turns the registered AAWG `Profile`'s incoming
    /// connection-request stream into a plain `mpsc<Stream>` channel.
    /// Both inbound (car-initiated) and outbound (via
    /// `device.connect_profile()`) RFCOMM connections route through here,
    /// so [`BtTransport::connect`] doesn't need to distinguish which
    /// direction the link came up — first stream to arrive wins.
    pub _aawg_drainer: JoinHandle<()>,
    /// Drain tasks for the accept-and-drop HFP/HSP Audio-Gateway identity
    /// profiles (see [`open_adapter`]). Held only to keep those profiles
    /// registered for the adapter's lifetime; dropping unregisters them.
    pub _ag_drainers: Vec<JoinHandle<()>>,
    /// AAWG RFCOMM streams established through the registered Profile.
    /// Recv on this once we've triggered `device.connect_profile(AAWG_UUID)`
    /// (or while waiting for the HU to initiate inbound). Buffered at 4
    /// so a quick second connect attempt doesn't drop the first stream.
    pub aawg_streams: mpsc::Receiver<RfcommStream>,
    /// Notified the moment one of our HFP/HSP-AG profiles accepts the car's
    /// control stream — i.e. the car has established its OWN RFCOMM session on
    /// the live ACL. [`drive_aawg_dial`] waits on this before dialing AAWG so
    /// `connect_profile` reuses that session rather than colliding with the
    /// car's RFCOMM setup. Cloned to the AG responders, which fire it.
    pub ag_connected: Arc<Notify>,
}

/// Power the default adapter, make it discoverable + pairable, register a
/// Just Works agent, and register the AAWG `Profile` so cars filtering
/// their pair list by SDP UUID actually see us.
///
/// Why the AAWG profile: cars (BMW iDrive, Audi MMI, etc.) commonly do an
/// SDP search during their "Add Android Auto phone" scan and skip any
/// device that doesn't list `4de17a00-…`. The on-disk evidence was the
/// board's `bluetoothctl show` UUID list containing GATT/GAP/SIM Access/
/// PnP/AVRCP/DeviceInfo but no AAWG — iPhones (which list every device)
/// saw the board, cars (which filter) did not.
///
/// The registered Profile is the local handler BlueZ delivers AAWG RFCOMM
/// connections to. Both directions land here: inbound (HU initiates) and
/// outbound (we initiate via `device.connect_profile(AAWG_UUID)`). The
/// drainer task accepts each `ConnectRequest`, extracts the underlying
/// `Stream`, and forwards it through `aawg_streams` so callers don't
/// have to drive the bluer `ConnectRequest` API directly.
pub async fn open_adapter() -> Result<AdapterBundle, BtError> {
    // BlueZ may not have published the adapter D-Bus object yet if we started
    // right after bluetoothd (the "target object was either not present or
    // removed" race seen on fresh / power-cycled boots). Retry briefly so we
    // don't crash and burn a systemd restart cycle waiting for the daemon.
    let (session, adapter) = open_session_and_adapter().await?;

    if !adapter.is_powered().await? {
        info!("bt: adapter not powered, powering on");
        adapter.set_powered(true).await?;
    }

    // BlueZ advertises the *alias*, not the adapter's kernel name. Without
    // an explicit alias the car sees the hostname (e.g. `orangepizero2w`)
    // instead of `smartcar`. set_alias persists to /var/lib/bluetooth so
    // subsequent boots come up with the right name even before this point.
    adapter.set_alias(ADVERTISED_NAME.into()).await?;

    // Car initiates pairing. We have to be findable and acceptive:
    //   discoverable=on  — so the car's BT scan sees our advertisement.
    //   pairable=on      — so BlueZ doesn't refuse incoming pair requests.
    // DiscoverableTimeout/PairableTimeout in /etc/bluetooth/main.conf are
    // both 0, meaning "no timeout" — once we turn them on they stay on
    // for the life of the adapter session.
    adapter.set_pairable(true).await?;
    adapter.set_discoverable(true).await?;

    // Assert the phone Class-of-Device (set in /etc/bluetooth/main.conf by the
    // `bluetooth` ansible role). BlueZ's Class is not D-Bus-writable, so this
    // is read-only — but a car ignores peers that aren't classed as a phone,
    // so a mismatch is worth shouting about.
    match adapter.class().await {
        Ok(cod) => {
            let cod_hex = format!("{cod:#08x}");
            if cod == PHONE_COD {
                info!(class = %cod_hex, "bt: Class-of-Device is phone");
            } else {
                warn!(
                    class = %cod_hex,
                    "bt: Class-of-Device is NOT phone (expected 0x6c020c) — the car may \
                     ignore the board; check /etc/bluetooth/main.conf Class= and restart \
                     bluetooth.service"
                );
            }
        }
        Err(e) => warn!(error = %e, "bt: could not read adapter Class-of-Device"),
    }

    // Just Works pairing agent (NoInputNoOutput: the operator confirms on the
    // car's screen, not the board's). The callbacks simply auto-accept; they do
    // NOT dial AAWG. The AAWG dial is driven from the main bootstrap flow
    // (`drive_aawg_dial`) on the car's live ACL, which is both the correct
    // direction (phone = RFCOMM client) and thrash-safe (no cold page).
    let agent = Agent {
        request_default: true,
        request_confirmation: Some(Box::new(|_req| async move { Ok(()) }.boxed())),
        request_authorization: Some(Box::new(|_req| async move { Ok(()) }.boxed())),
        authorize_service: Some(Box::new(|_req| async move { Ok(()) }.boxed())),
        ..Default::default()
    };
    let agent_handle = session
        .register_agent(agent)
        .await
        .map_err(|e| BtError::Agent(e.to_string()))?;

    // AAWG profile. Two roles in one registration:
    //   1. SDP advertisement — BlueZ adds `4de17a00-…` to our local SDP
    //      record so cars filtering their pair list by AAWG see us.
    //   2. Local handler — BlueZ delivers every AAWG RFCOMM connection
    //      (incoming OR our own outbound via `device.connect_profile()`)
    //      to this Profile's `NewConnection` callback, which we expose
    //      as the `ProfileHandle` stream below.
    //
    // No `role` / `channel` fields — and this matters:
    //   - `role` is LEFT UNSET so BlueZ enables BOTH directions on this UUID.
    //     The phone is the AAWG RFCOMM *client* (it dials the car — see
    //     `drive_aawg_dial` and docs/phone-bluetooth-handshake.md §3), so the
    //     profile MUST be able to initiate: a Server-only registration makes
    //     `device.connect_profile(AAWG)` fail before it ever reaches L2CAP,
    //     which is exactly the deadlock we hit (car waits for us to dial, we
    //     waited inbound, AAWG never opened). Leaving role unset also keeps the
    //     server side up, so a car that dials inbound lands on the same
    //     `NewConnection` callback — direction-agnostic at no extra cost.
    //   - `channel` is left auto-picked. BlueZ's default profile manager
    //     already binds channel 8 (SIM Access / OBEX) on this image, so
    //     requesting 8 fails with `rfcomm_bind: Address already in use`. Our
    //     local channel is transparent — for the outbound dial the *car-side*
    //     channel is what matters and BlueZ resolves it from the car's SDP
    //     record at `connect_profile` time.
    let profile = Profile {
        uuid: AAWG_PROFILE_UUID,
        name: Some("AA Wireless".into()),
        require_authentication: Some(false),
        require_authorization: Some(false),
        ..Default::default()
    };
    let mut profile_handle: ProfileHandle = session
        .register_profile(profile)
        .await
        .map_err(|e| BtError::Agent(format!("register_profile(AAWG): {e}")))?;

    // Drainer: accept every `ConnectRequest`, send the resulting `Stream`
    // to the bounded mpsc. Buffered at 4 so a quick second connect
    // attempt (e.g. HU retries inbound while we're processing the first
    // stream) doesn't drop the original. Sender drops on task end →
    // receiver sees EOF.
    let (tx, rx) = mpsc::channel::<RfcommStream>(4);
    let aawg_drainer = tokio::spawn(async move {
        while let Some(req) = profile_handle.next().await {
            let peer = req.device();
            match req.accept() {
                Ok(stream) => {
                    info!(
                        addr = %peer,
                        peer = ?stream.peer_addr(),
                        "bt: AAWG RFCOMM connection established"
                    );
                    if tx.send(stream).await.is_err() {
                        debug!(
                            "bt: AAWG stream consumer dropped — no one waiting; \
                             dropping inbound stream"
                        );
                    }
                }
                Err(e) => warn!(
                    addr = %peer,
                    error = %e,
                    "bt: accepting AAWG RFCOMM ConnectRequest failed"
                ),
            }
        }
    });

    // Present a phone (Audio-Gateway) identity so the car classifies the board
    // as an awake phone eligible for wireless AA — the mirror of aa-proxy-rs's
    // car-side HSP-HS registration. ACCEPT-AND-DROP and strictly NON-FATAL: a
    // registration failure (BlueZ's built-in headset plugin may own 0x1112, or
    // a default channel may collide) must never take down the working AAWG
    // path above, so we log and continue.
    // Signalled when the car connects to one of our AG profiles (its RFCOMM
    // session is then up). `drive_aawg_dial` waits on this before dialing AAWG.
    let ag_connected = Arc::new(Notify::new());
    let mut ag_drainers = Vec::new();
    if let Some(h) =
        register_ag_responder(&session, HSP_AG_UUID, "HSP AG", ag_connected.clone()).await
    {
        ag_drainers.push(h);
    }
    if let Some(h) =
        register_ag_responder(&session, HFP_AG_UUID, "HFP AG", ag_connected.clone()).await
    {
        ag_drainers.push(h);
    }

    info!(
        addr = %adapter.address().await?,
        alias = %adapter.alias().await?,
        aawg = %AAWG_PROFILE_UUID,
        ag_profiles = ag_drainers.len(),
        "bt: adapter ready, discoverable + Just Works agent + AAWG + AG identity profiles registered"
    );
    Ok(AdapterBundle {
        _session: session,
        adapter,
        _agent: agent_handle,
        _aawg_drainer: aawg_drainer,
        _ag_drainers: ag_drainers,
        aawg_streams: rx,
        ag_connected,
    })
}

/// Drive the AAWG dial: the phone is the RFCOMM **client** and must open the
/// car's AA-Wireless channel itself (the car hosts the AAWG server and
/// advertises its channel in SDP — see docs/phone-bluetooth-handshake.md §3).
///
/// Runs as a background task for the whole RFCOMM-wait window. Two guards make
/// the dial land on the **first** attempt instead of "canceled → refused →
/// success" (the pattern a real BMW MGU capture showed):
///
///   1. **Live ACL only.** We never cold-page. Paging an idle BMW draws an HCI
///      Page Timeout (0x04) and, in the bond-commit window, a Link-Key-Negative
///      re-pair thrash. We only dial while `is_connected()` is true — i.e. on
///      the ACL the car itself brought up when the operator opened AA.
///   2. **Wait for the car's own RFCOMM session first.** The car opens an
///      RFCOMM/PSM-3 L2CAP session for HFP the instant it reconnects. If we dial
///      AAWG at that same instant `connect_profile` tries to open a *second*
///      PSM-3 session and the car refuses it ("no resources" →
///      `br-connection-refused`). So once the ACL is live we wait for
///      `ag_connected` — fired when our HFP/HSP-AG accepts the car's control
///      stream, i.e. the car's RFCOMM session is up — and only then dial, so
///      `connect_profile` rides that existing session. `AG_WAIT_FALLBACK` bounds
///      the wait for head units that never run HFP. This also sidesteps the
///      car's brief initial probe-ACL (no HFP there → no signal → no wasted
///      dial during a link the car is about to drop).
///
/// On success BlueZ hands the stream to our AAWG profile's `NewConnection`
/// callback → `aawg_streams`, where `connect()` is waiting. Loops with backoff
/// until the caller aborts the task (a stream arrived, or the overall timeout).
pub async fn drive_aawg_dial(device: Device, ag_connected: Arc<Notify>) {
    let addr = device.address();
    let mut attempt: u32 = 0;
    // Have we already waited for the car's RFCOMM session on the *current* ACL?
    // Reset whenever the ACL drops so a fresh ACL re-arms the wait.
    let mut armed = false;
    loop {
        match device.is_connected().await {
            Ok(false) => {
                // No live ACL yet. Do NOT cold-page — wait for the car to page us
                // (it does when the operator opens Android Auto on the head unit).
                armed = false;
                debug!(%addr, "bt: no live ACL yet — waiting for the car to connect before dialing AAWG");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            Err(e) => {
                warn!(%addr, error = %e, "bt: is_connected() check failed; retrying");
                sleep(Duration::from_secs(1)).await;
                continue;
            }
            Ok(true) => {}
        }

        // ACL is live. Before the first dial on this ACL, wait for the car's own
        // RFCOMM session to come up (avoids the PSM-3 collision; see fn docs).
        if !armed {
            tokio::select! {
                _ = ag_connected.notified() => {
                    info!(%addr, "bt: car RFCOMM session up (AG control stream accepted) — dialing AAWG on it");
                }
                _ = sleep(AG_WAIT_FALLBACK) => {
                    info!(%addr, "bt: no HFP/HSP connect within fallback — dialing AAWG anyway");
                }
            }
            armed = true;
            // The car may have torn the ACL down while we waited (its brief probe
            // link). Re-check before dialing so we don't dial into a dead link.
            if !matches!(device.is_connected().await, Ok(true)) {
                armed = false;
                continue;
            }
        }

        attempt += 1;
        info!(%addr, attempt, "bt: dialing the car's AAWG (ConnectProfile) on the live link");
        match device.connect_profile(&AAWG_PROFILE_UUID).await {
            Ok(()) => {
                info!(%addr, attempt, "bt: AAWG ConnectProfile returned Ok — stream should arrive on the AAWG profile");
                // Success path: the stream is en route to `aawg_streams` and
                // `connect()` will abort us. If the car refused at RFCOMM (no
                // stream materialises) keep the loop alive on a slow cadence so a
                // later ACL gets another attempt.
                sleep(Duration::from_secs(5)).await;
            }
            Err(e) => {
                warn!(%addr, attempt, error = %e, "bt: AAWG ConnectProfile failed; will retry on the live ACL");
                sleep(Duration::from_secs(2)).await;
            }
        }
    }
}

/// Register an HFP/HSP Audio-Gateway profile and ANSWER the car's SLC AT
/// handshake (see [`super::rfcomm::run_hfp_ag_slc`]) so the car classifies us as
/// a connected phone — the "wake" step a real phone provides, and which our
/// previous accept-and-drop stub did not. Each incoming control stream gets its
/// own SLC-responder task and is held open.
///
/// Returns `None` (after logging) if registration fails; callers MUST treat
/// that as non-fatal so the AAWG path keeps working.
async fn register_ag_responder(
    session: &Session,
    uuid: uuid::Uuid,
    label: &str,
    ag_connected: Arc<Notify>,
) -> Option<JoinHandle<()>> {
    let profile = Profile {
        uuid,
        name: Some(label.to_string()),
        require_authentication: Some(false),
        require_authorization: Some(false),
        ..Default::default()
    };
    match session.register_profile(profile).await {
        Ok(mut handle) => {
            info!(%uuid, profile = label, "bt: AG identity profile registered (SLC responder)");
            let label = label.to_string();
            Some(tokio::spawn(async move {
                while let Some(req) = handle.next().await {
                    let peer = req.device();
                    match req.accept() {
                        Ok(stream) => {
                            debug!(addr = %peer, profile = %label, "bt: AG control stream accepted; starting SLC responder");
                            // The car's RFCOMM session is now up. Signal
                            // `drive_aawg_dial` so it dials AAWG onto this same
                            // session (no second-PSM-3 collision). Keep the car
                            // happy as a hands-free phone meanwhile.
                            ag_connected.notify_one();
                            tokio::spawn(super::rfcomm::run_hfp_ag_slc(stream));
                        }
                        Err(e) => warn!(
                            addr = %peer,
                            profile = %label,
                            error = %e,
                            "bt: AG control stream accept failed (ignored)"
                        ),
                    }
                }
            }))
        }
        Err(e) => {
            warn!(
                %uuid,
                profile = label,
                error = %e,
                "bt: AG identity profile registration failed — continuing without it"
            );
            None
        }
    }
}

/// Wait for an AAW-capable paired device to appear on the adapter.
///
/// **Event-driven**, not polled. Subscribes to BlueZ's adapter event stream
/// before doing anything else so we cannot miss a `Paired: true` transition
/// that arrives between the time we last looked and the time we look again.
///
/// Why this matters: real car HUs (Audi MMI 4379 observed) tear down their
/// BR/EDR ACL within ~ms of Just-Works pair completion if the phone
/// doesn't immediately dial AAWG. A 5 s polling loop guaranteed we'd land
/// on the wrong side of that teardown and see `br-connection-page-timeout`
/// on the eventual `connect_profile` call. Subscribing to the event stream
/// gives us a sub-millisecond reaction window — same timing the real AA
/// app on Android effectively has.
///
/// Algorithm:
///   1. Subscribe to `Adapter::events()` (covers `DeviceAdded` /
///      `DeviceRemoved` / adapter property changes).
///   2. Check the current paired-device list once — handles the
///      "already-bonded from a previous boot" case so we return immediately.
///   3. For each currently-known device AND each `DeviceAdded` event,
///      spawn a task that watches that single device's `events()` stream
///      for `Paired(true)` and `Uuids` containing `AAWG_PROFILE_UUID`. When
///      both are true, send the device through a oneshot.
///   4. Race the oneshot against the deadline timer.
///
/// Returns `BtError::NoAawPairedDevice` after `timeout` if no match
/// arrives. Systemd `Restart=on-failure` then bounces the unit.
pub async fn wait_for_aaw_device(adapter: &Adapter, timeout: Duration) -> Result<Device, BtError> {
    let start = Instant::now();
    // F4: capacity 4 (not 1) so two devices matching near-simultaneously
    // (e.g. both Audi + BMW already paired) don't have the second-sender
    // delayed or — worse, in pathological timing — dropped.
    let (found_tx, mut found_rx) = mpsc::channel::<Device>(4);

    // Subscribe FIRST. If a DeviceAdded / pair transition happens between
    // here and the "check current state" snapshot below, we still catch it
    // via this stream.
    let mut events = adapter.events().await.map_err(BtError::Bluez)?;

    // F5: track every spawned watcher so we can abort them on return.
    // Otherwise non-matching watchers leak forever, holding D-Bus
    // subscriptions and clones of `found_tx`.
    let mut watchers: Vec<JoinHandle<()>> = Vec::new();

    // Snapshot current devices and start watching each.
    for addr in adapter.device_addresses().await? {
        let device = adapter.device(addr)?;
        watchers.push(spawn_aaw_device_watcher(device, found_tx.clone()));
    }

    // F7: one-shot across the whole process, not once per `wait_for_aaw_device`
    // call. Systemd Restart=on-failure was producing a duplicate line per
    // restart cycle (up to dozens per pair-wait window).
    if !WAITING_LOGGED.swap(true, Ordering::Relaxed) {
        info!(
            "bt: waiting for AAW-capable paired device — open the car's Android \
             Auto Wireless setup and select `smartcar` to pair"
        );
    }

    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    // Run the select loop in a sub-scope so that on every return path we
    // still get to abort the spawned watchers at function exit.
    let result: Result<Device, BtError> = loop {
        tokio::select! {
            // Fast path: a watcher reported a hit.
            Some(device) = found_rx.recv() => {
                // Gate-return state snapshot — the decisive "did the gate fire"
                // marker when root-causing a real-car connect attempt.
                info!(
                    addr = %device.address(),
                    elapsed_ms = start.elapsed().as_millis() as u64,
                    paired = ?device.is_paired().await,
                    services_resolved = ?device.is_services_resolved().await,
                    uuids = ?device.uuids().await,
                    "bt: paired AAW peer ready to dial"
                );
                break Ok(device);
            }

            // New device appeared on the adapter — start a watcher for it.
            // Includes any device the adapter saw during inquiry, even
            // not-yet-paired ones (they'll flip Paired=true later via
            // PropertyChanged and the watcher will catch it).
            Some(event) = events.next() => {
                match event {
                    AdapterEvent::DeviceAdded(addr) => {
                        debug!(%addr, "bt: DeviceAdded event");
                        if let Ok(device) = adapter.device(addr) {
                            watchers.push(spawn_aaw_device_watcher(device, found_tx.clone()));
                        }
                    }
                    AdapterEvent::DeviceRemoved(addr) => {
                        debug!(%addr, "bt: DeviceRemoved event");
                    }
                    AdapterEvent::PropertyChanged(prop) => {
                        debug!(?prop, "bt: adapter property changed");
                    }
                }
            }

            _ = &mut deadline => {
                break Err(BtError::NoAawPairedDevice);
            }
        }
    };

    // F5: abort every spawned watcher. They each hold a `found_tx` clone
    // and a D-Bus subscription on their device's events stream; without
    // explicit abort they'd run until that subscription closed (in
    // practice: until process exit or the next matching property event).
    for handle in watchers {
        handle.abort();
    }
    result
}

/// Per-device watcher: subscribes to the device's property-change stream
/// FIRST, then classifies current state, then reacts the moment the device
/// becomes usable.
///
/// Gate policy (see [`classify_device`]): `Confirmed` (paired + AAWG in the
/// live UUIDs) sends immediately; `PairedNoAaw` (bonded but AAWG not yet in the
/// live property) arms a bounded grace and then proceeds on the bond alone,
/// because the dial resolves the channel from BlueZ's on-disk SDP cache, not
/// this property. Sends the matching `Device` through `tx` exactly once, then
/// ends. Run inside `tokio::spawn`; the caller aborts non-matching watchers so
/// they don't leak.
fn spawn_aaw_device_watcher(device: Device, tx: mpsc::Sender<Device>) -> JoinHandle<()> {
    tokio::spawn(async move {
        let addr = device.address();

        // F1: SUBSCRIBE FIRST so we cannot miss a Paired/Uuids transition that
        // arrives between our snapshot read and our event-stream attach.
        let mut events = match device.events().await {
            Ok(s) => s,
            Err(e) => {
                // F2: warn (not debug) so the journal surfaces this even at the
                // default `info` filter — a silently-dying watcher looks like a
                // hang.
                warn!(
                    %addr,
                    error = %e,
                    "bt: device events() subscription failed — losing AAW \
                     detection for this device; re-pair to recover"
                );
                return;
            }
        };

        // Snapshot AFTER subscription. Any transition in between still lands in
        // the `events` stream below.
        // Confirmed (AAWG in live UUIDs) or PairedNoAaw (bonded; the dial
        // resolves the channel from BlueZ's on-disk SDP cache, not this live
        // property) both mean "proceed". Only NotPaired keeps waiting.
        match classify_device(&device).await {
            AawGate::Confirmed | AawGate::PairedNoAaw => {
                let _ = tx.send(device).await;
                return;
            }
            AawGate::NotPaired => {}
        }

        while let Some(event) = events.next().await {
            let DeviceEvent::PropertyChanged(prop) = event;
            // Recheck on the transitions that can flip us usable. Some HU
            // firmwares fire Connected/Trusted instead of Paired post-pair.
            match prop {
                DeviceProperty::Paired(true)
                | DeviceProperty::Connected(true)
                | DeviceProperty::Trusted(true)
                | DeviceProperty::Uuids(_)
                | DeviceProperty::ServicesResolved(true) => {
                    debug!(%addr, ?prop, "bt: device property → AAW recheck");
                    match classify_device(&device).await {
                        AawGate::Confirmed | AawGate::PairedNoAaw => {
                            let _ = tx.send(device).await;
                            return;
                        }
                        AawGate::NotPaired => {}
                    }
                }
                _ => {}
            }
        }
    })
}

/// Result of classifying a device for the AAW dial gate.
enum AawGate {
    /// Not bonded — keep waiting.
    NotPaired,
    /// Bonded AND the AAWG UUID is already in the live SDP/UUIDs property.
    Confirmed,
    /// Bonded but AAWG not (yet) in the live UUIDs property. Proceeding is
    /// still correct: the dial (`connect_profile`) resolves the channel from
    /// BlueZ's on-disk SDP cache, which the `UUIDs` D-Bus property does not
    /// gate.
    PairedNoAaw,
}

/// Classify a device for the proceed-gate.
///
/// DELIBERATE relaxation vs the old boolean gate: a `uuids()` read error now
/// yields `PairedNoAaw` (proceed on the bond), not "keep waiting" — because the
/// dial never reads this property. BlueZ errors are logged at warn so transient
/// flakiness is distinguishable from "not AAW".
async fn classify_device(device: &Device) -> AawGate {
    match device.is_paired().await {
        Ok(false) => AawGate::NotPaired,
        Err(e) => {
            warn!(
                addr = %device.address(),
                error = %e,
                "bt: is_paired() failed during AAW check; treating as not paired"
            );
            AawGate::NotPaired
        }
        Ok(true) => match device.uuids().await {
            Ok(Some(uuids)) if uuids.contains(&AAWG_PROFILE_UUID) => AawGate::Confirmed,
            Ok(_) => AawGate::PairedNoAaw,
            Err(e) => {
                warn!(
                    addr = %device.address(),
                    error = %e,
                    "bt: uuids() failed during AAW check; proceeding on bond"
                );
                AawGate::PairedNoAaw
            }
        },
    }
}
