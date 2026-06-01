# Car-side Bluetooth handshake (wireless Android Auto bring-up)

How a **head unit ("the car")** brings a phone onto a wireless Android Auto
session: Bluetooth pairing → RFCOMM channel → Wi-Fi credential handoff → the
phone joins the car's Wi-Fi → a TCP connection that the car then forwards to
the real head unit.

**Source of truth.** This documents the *car / head-unit* role exactly as
implemented by `aa-proxy-rs` (vendored at `server/third_party/aa-proxy-rs`).
`aa-proxy-rs` runs on a Pi-class board and **impersonates a head unit to the
phone**: it does the whole Bluetooth + Wi-Fi bring-up the phone expects from a
car, accepts the phone's TCP connection, and then proxies that byte stream to
the *actual* car over a USB AOAP gadget. Everything below is the
"accepts-the-phone" half — the part that looks like a car.

**Scope.** Focused on *connection establishment*: pairing, the RFCOMM channel
exchange, the Wi-Fi join, and the TCP port forwarding. The protobuf messages
exchanged over RFCOMM are deliberately **out of scope** here — they are only
the vehicle that carries the Wi-Fi credentials, and are covered elsewhere.

---

## 0. Roles, topology, identifiers

Two actors, plus the real car downstream:

- **MD** — *mobile device*, i.e. the phone running Android Auto.
- **HU** — *head unit*. `aa-proxy-rs` **is** the HU as far as the phone can
  tell; the real car sits behind it over USB.

```
        Bluetooth BR/EDR                     Wi-Fi                         USB AOAP
   ┌──────────┐   pair + RFCOMM ch.8   ┌────────────────────────┐                      ┌──────────────┐
   │  PHONE   │ ─────────────────────► │      aa-proxy-rs        │ ──── gadget ───────► │ REAL CAR HU  │
   │  (MD)    │ ◄── Wi-Fi creds +      │  (impersonates the car) │  /dev/usb_accessory  │              │
   │          │     HU's IP:port ───── │                         │ ◄─────────────────── │              │
   │          │ ── join AP, then       │  hostapd AP @ 10.0.0.1  │                      │              │
   │          │    TCP → 10.0.0.1:5288 │  TCP server :5288       │                      │              │
   └──────────┘ ─────────────────────► └────────────────────────┘                      └──────────────┘
                                          └──── byte-for-byte AA proxy (TLS + channels) ────┘
```

The Bluetooth link is **only a bootstrap channel**: its single job is to hand
the phone the Wi-Fi credentials and the TCP endpoint, after which it is torn
down. The real Android Auto session runs over Wi-Fi/TCP.

Key constants (defaults):

| Thing | Value | Defined in |
|---|---|---|
| AA Wireless service UUID | `4de17a00-52cb-11e6-bdf4-0800200c9a66` | `bluetooth.rs:42` |
| AA Wireless RFCOMM channel | `8` (server role) | `bluetooth.rs:108-109` |
| Fake Headset profile (HSP HS) | `0x1108` | `bluetooth.rs:44` |
| Phone's Audio Gateway (HSP AG) | `0x1112` | `bluetooth.rs:45` |
| Wi-Fi AP address | `10.0.0.1` | `config.rs:25` (`DEFAULT_WLAN_ADDR`) |
| Wi-Fi SSID / passphrase | `aa-proxy` / `aa-proxy` | `config.rs:815-816`, `IDENTITY_NAME` |
| Wi-Fi security advertised | WPA2-Personal, AP type **DYNAMIC** (phone DHCPs) | `bluetooth.rs:609-610` |
| Phone TCP server port (MD) | `5288` (`TCP_SERVER_PORT`) | `config.rs:26` |
| DHU emulator TCP port | `5277` (`TCP_DHU_PORT`) | `config.rs:27` |
| Downstream to real car | `/dev/usb_accessory` (USB AOAP gadget) | `proxy.rs:728-734` |

---

## 1. Advertise — make the board look like a car (BR/EDR)

`bluetooth::init()` (`bluetooth.rs:71-125`) prepares the adapter:

1. Open the default BlueZ adapter, set an **alias** (`btalias`, or
   `aa-proxy-<last-6-of-cpu-serial>`) — this is the name the phone shows in its
   Bluetooth list (`bluetooth.rs:80-95`).
2. `set_powered(true)`, `set_pairable(true)` (`bluetooth.rs:96-97`).
3. When advertising is enabled (the normal car role): `set_discoverable(true)`
   with `set_discoverable_timeout(0)` — **no timeout**, stays discoverable for
   the whole session (`bluetooth.rs:99-102`).
4. Register the **AA Wireless RFCOMM profile** (`bluetooth.rs:104-115`):
   - UUID = the AA Wireless service UUID,
   - `channel = 8`,
   - `role = Server` — the HU *accepts* the phone; it does not dial out on this
     profile,
   - `require_authentication = false`, `require_authorization = false`.

   Registering the profile publishes a matching **SDP service record**, so a
   phone doing an SDP search finds "AA Wireless on RFCOMM channel 8" on this
   device.

> BLE side note: `start_ble()` (`bluetooth.rs:285-390`) also brings up a GATT
> server + LE advertisement. That path is for the **companion mobile app /
> firmware updates**, not for the car connection — the phone↔car AA bootstrap
> is entirely **classic BR/EDR**. Ignore BLE when reasoning about the car path.

---

## 2. Pairing (the BR/EDR bond)

The board is `pairable = true` and `discoverable = true`, so the **phone
initiates the bond** and BlueZ completes it. Because the AA Wireless profile
sets `require_authentication = false` / `require_authorization = false`, no PIN
or per-connection authorization is demanded (Secure Simple Pairing / "Just
Works", handled by BlueZ). `aa-proxy-rs`'s `bluetooth.rs` itself does not run a
pairing agent — it relies on the system BlueZ pairing configuration.

**Why a phone is willing to do wireless AA at all — the HSP trick.** A phone
only offers wireless Android Auto to a device that *looks like a car*, i.e. one
that also exposes a hands-free / headset profile. So during the handshake the
HU registers a **fake Headset profile (HSP HS, `0x1108`)**
(`bluetooth.rs:653-734`):

- It registers the profile on its own BlueZ session, then in a background task
  **accepts every incoming HSP control stream and immediately drops it**
  (`bluetooth.rs:695-711`).
- It deliberately does *not* implement the HSP/HFP AT-command state machine.
  The in-code rationale: keeping the HSP control stream open without a real AT
  responder makes Android route calls to this device and then hang waiting for
  headset responses. Accept-and-drop keeps the phone happy enough to advertise
  wireless AA without breaking call routing (`bluetooth.rs:697-710`).

**Auto-reconnect nudge (known devices).** For devices it already knows
(saved/known-good list, or addresses passed on the command line),
`get_aa_profile_connection()` proactively pokes the phone instead of waiting
passively (`bluetooth.rs:392-580`):

- For each paired candidate it calls
  `device.connect_profile(HSP_AG_UUID /* 0x1112 */)` — connecting to the
  *phone's* Audio Gateway role nudges the phone into re-establishing the AA
  Wireless link without any user interaction (`bluetooth.rs:558-566`).
- Retries with exponential backoff (1 s → 15 s, unbounded)
  (`bluetooth.rs:435-455`), trying each device once per round so device #N
  isn't starved behind earlier failures (`bluetooth.rs:542-578`).
- In `dongle_mode` it instead forces a plain `device.connect()` to peers whose
  name starts with `AndroidAuto-` (`bluetooth.rs:456-491`).

First boot (nothing known yet) just waits passively for the phone to connect in.

---

## 3. The AA Wireless RFCOMM channel exchange

The phone, now bonded, does an **SDP lookup**, finds the AA Wireless service on
**RFCOMM channel 8**, and opens an RFCOMM connection to it. The HU side simply
**accepts** (`bluetooth.rs:496-507`):

```rust
let req = timeout(bt_timeout, self.handle_aa.next()).await?...;   // inbound connect request
let addr   = req.device();
let stream = req.accept()?;                                       // RFCOMM stream to the phone
```

So on the `aa-proxy-rs` car side the direction is fixed: **the phone is the
RFCOMM client, the HU is the server.** The accepted `stream` is the bootstrap
control link used in the next step and nothing else.

---

## 4. Wi-Fi credential handoff over RFCOMM *(mechanics only)*

Over the accepted RFCOMM stream the HU and phone exchange a short series of
length-prefixed frames (`send_params()`, `bluetooth.rs:582-621`). **The frame
format and message schemas are out of scope for this doc** — what matters for
connection establishment is *what information crosses the link*:

- **HU → phone:** the IP address and TCP port of the HU's AA server. The IP is
  the AP interface's own IPv4 (`10.0.0.1` by default), the port is `5288`
  (`init_wifi_config()`, `main.rs:101-131`).
- **HU → phone:** the Wi-Fi credentials — **SSID**, **passphrase**, **BSSID**
  (the AP interface's MAC), security mode **WPA2-Personal**, AP type
  **DYNAMIC** (so the phone uses DHCP rather than self-assigning)
  (`bluetooth.rs:601-610`).
- **phone → HU:** acknowledgements, ending with a final connection-status frame
  the HU checks for success (`bluetooth.rs:614-618`).

On success the HU fires a one-shot `tcp_start.notify_one()`
(`bluetooth.rs:756`) — this is the internal signal that wakes the TCP server in
§6 to start expecting the phone.

---

## 5. Wi-Fi — the car hosts the AP, the phone joins

The HU runs the Wi-Fi **access point**; the phone is the station that joins it.

- `aa-proxy-rs` generates the hostapd config from a template
  (`/etc/hostapd.conf.in` → `/var/run/hostapd.conf`,
  `generate_hostapd_conf()`, `main.rs:574-601`), filling SSID, passphrase,
  hw-mode/band, channel and country. hostapd itself is run by the system using
  that config. Band selection is 5 GHz where supported, else 2.4 GHz
  (`config.rs:800-814`).
- The AP lives on the configured wireless interface at the IP from §4
  (`10.0.0.1` by default), with the SSID/passphrase that were just handed to
  the phone (`aa-proxy` / `aa-proxy` by default).
- Given those credentials over Bluetooth, the phone disconnects/keeps BT as
  needed, **associates to the AP as a station, and gets an address by DHCP** on
  the AP subnet (AP type DYNAMIC ⇒ DHCP; the AP side must therefore run a DHCP
  server for that subnet).

At this point the phone is on the same L2/L3 network as the HU and knows the
HU's `IP:port`.

---

## 6. TCP connection + port forwarding to the real car

This is the "port forwarding" half — `proxy.rs::io_loop()`.

1. **Listeners.** On startup the proxy binds two TCP listeners on `0.0.0.0`
   (`proxy.rs:566-578`):
   - **MD = `5288`** — where the phone connects (matches the port handed over
     in §4),
   - **DHU = `5277`** — for a Desktop Head Unit emulator (a separate dev path,
     not the phone).
2. **Wait for the bootstrap signal.** `io_loop` blocks on
   `tcp_start.notified()` — the same notify fired at the end of the RFCOMM
   handshake (§4) — before it starts accepting on the MD listener
   (`proxy.rs:678-685`).
3. **Accept the phone.** Once signalled it accepts the phone's TCP connection
   on the MD listener (`tcp_wait_for_connection`, `proxy.rs:686-698`), and
   resolves the phone's **MAC from its IP via `/proc/net/arp`**
   (`mac_from_ipv4`, `proxy.rs:356-363`, `:696`) — kept so the AP can later
   disassociate that specific client.
4. **Open the downstream to the real car.** By default the HU side is the
   **USB AOAP gadget** at `/dev/usb_accessory` (`proxy.rs:725-744`); the real
   car, seeing a USB accessory appear, treats the board as a plugged-in phone.
   (In `--dhu` mode the downstream is instead the DHU TCP socket on `5277`,
   `proxy.rs:706-724`.)
5. **Proxy bytes both ways.** The proxy then copies bytes bidirectionally
   between the **MD endpoint** (phone over TCP) and the **HU endpoint** (USB
   accessory) (`proxy.rs:767+`, the `IoDevice` read/write halves; io_uring copy
   when the `io-uring` feature is on). From here on the **Android Auto wire
   protocol — TLS handshake, version negotiation, all the channels — runs
   end-to-end** over this bridge, byte-for-byte identical to a cabled session.
   The phone believes it reached a head unit at `10.0.0.1:5288`; the real car
   believes a phone is plugged into its USB port.

---

## 7. Bluetooth teardown

Once the Wi-Fi/TCP path is up, Bluetooth has done its job. The default path
(`bluetooth.rs:912-931`):

1. Gracefully `shutdown()` the RFCOMM stream, brief sleep to let frames flush.
2. `device.disconnect()` the phone — the in-code reason is so the phone falls
   back to the **real** head unit for phone calls over Bluetooth.
3. Unregister the fake HSP profile (`unregister_hsp`, `bluetooth.rs:623-632`).
4. Optionally power the adapter off (`bt_poweroff`).

Variants:

- **`quick_reconnect`** (`bluetooth.rs:758-843`): keep the RFCOMM stream and
  HSP registration alive in a background task. On a restart signal it re-runs
  the credential handoff (`send_params`) on the *same* stream and re-notifies
  `tcp_start`, so a reconnect skips pairing/SDP/discovery entirely. The bond and
  RFCOMM link only drop on an explicit `Stop`.
- **`bt_sco_keep_bluetooth_alive`** (`bluetooth.rs:844-911`): keeps the link up
  so the separate SCO call-audio bridge can keep routing calls to the board;
  not part of the AA bring-up itself.

---

## End-to-end sequence (car-side point of view)

1. Adapter powered, aliased, pairable, discoverable (no timeout); AA Wireless
   profile registered as RFCOMM server on channel 8 → SDP record published.
2. Phone bonds over BR/EDR (Just Works); fake HSP makes the phone offer
   wireless AA. For known phones the HU nudges via `connect_profile(HSP_AG)`.
3. Phone SDP-discovers AA Wireless on channel 8 and opens RFCOMM; HU `accept()`s.
4. Over RFCOMM the HU hands the phone its `IP:port` (`10.0.0.1:5288`) and the
   Wi-Fi creds (SSID/passphrase/BSSID, WPA2, DYNAMIC); phone acks → HU fires
   `tcp_start`.
5. HU hosts the hostapd AP at `10.0.0.1`; phone joins as a station and DHCPs.
6. Phone opens TCP to `10.0.0.1:5288`; HU accepts on the MD listener, learns the
   phone's MAC, opens `/dev/usb_accessory` to the real car, and bidirectionally
   proxies the byte stream. AA (TLS + channels) now runs end-to-end.
7. HU tears down the bootstrap Bluetooth link (or keeps it alive under
   `quick_reconnect`).

---

## Source map

All paths under `server/third_party/aa-proxy-rs/src/`.

| Step | Function / item | Location |
|---|---|---|
| Adapter + AA Wireless profile (ch.8, server) | `bluetooth::init` | `bluetooth.rs:71-125` |
| UUID / channel / HSP constants | consts | `bluetooth.rs:42-46` |
| BLE advertisement (companion app, not car) | `Bluetooth::start_ble` | `bluetooth.rs:285-390` |
| Fake HSP register / accept-and-drop | inside `aa_handshake` | `bluetooth.rs:653-734` |
| Known-device nudge via `connect_profile(HSP_AG)` | `get_aa_profile_connection` / `try_connect_bluetooth_addresses` | `bluetooth.rs:392-580` |
| Accept inbound AA Wireless RFCOMM | `get_aa_profile_connection` | `bluetooth.rs:496-507` |
| Credential handoff (schemas out of scope) | `send_params` | `bluetooth.rs:582-621` |
| Signal TCP side | `tcp_start.notify_one()` | `bluetooth.rs:756` |
| BT teardown / quick_reconnect | `aa_handshake` tail | `bluetooth.rs:758-936` |
| Wi-Fi config (IP/port/SSID/BSSID) | `init_wifi_config` | `main.rs:101-131` |
| hostapd config generation | `generate_hostapd_conf` | `main.rs:574-601` |
| Handshake invocation in the main loop | `aa_handshake(...)` call | `main.rs:487-524` |
| TCP listeners (MD 5288 / DHU 5277) | `io_loop` | `proxy.rs:566-578` |
| Wait on `tcp_start`, accept phone, MAC lookup | `io_loop` | `proxy.rs:660-698` |
| Open `/dev/usb_accessory` to real car | `io_loop` | `proxy.rs:725-744` |
| Bidirectional proxy MD ⇄ HU | `io_loop` | `proxy.rs:767+` |
