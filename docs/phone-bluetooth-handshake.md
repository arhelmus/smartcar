# Phone-side Bluetooth handshake (connecting to a wireless Android Auto car)

How the **phone ("the projection source")** should be implemented to bring
itself onto a real car's wireless Android Auto session: establish a Bluetooth
bond → open the car's AA Wireless RFCOMM channel → receive Wi-Fi credentials +
the car's TCP endpoint → join the car's Wi-Fi → open a TCP connection to the
car, which hands off to the normal AA (TLS + channels) stack.

**How this was derived.** This is the **mirror** of
[`car-bluetooth-handshake.md`](./car-bluetooth-handshake.md). That doc
reverse-engineered the *car* role from `aa-proxy-rs`
(`server/third_party/aa-proxy-rs`), which impersonates a head unit to a *real
Android phone* and successfully gets it connected. Because `aa-proxy-rs` is a
working car emulator, **what it does as the car tells us exactly what a real
phone does on the other end** — we obtain the phone side by inverting every
role. Every claim below is grounded in an `aa-proxy-rs` car-side fact, cited as
evidence for the mirror.

**Scope.** Focused on *connection establishment*: the Bluetooth bond, the
RFCOMM channel, the Wi-Fi join, and the TCP connect. The protobuf messages
carried over RFCOMM are **out of scope** — only the two facts they deliver
(Wi-Fi credentials and the car's `IP:port`) matter here.

---

## 0. The mirror principle

`aa-proxy-rs` proves a single rule: **the car is the server / host on every
layer of the bootstrap, and the phone is the client / joiner on every layer.**
Implement the phone as the active initiator throughout.

| Layer | Car (HU) does … | Evidence in `aa-proxy-rs` | ⇒ Phone (this code) must … |
|---|---|---|---|
| BR/EDR pairing | discoverable + pairable, **accepts** the bond | `bluetooth.rs:96-102` | establish a bond (accept car-initiated Just Works, and/or initiate it) |
| Device identity | advertises HSP **HS** (headset) → "I am a car" | `bluetooth.rs:653-734` | present as a **phone**: HFP/HSP **AG** + phone Class-of-Device |
| AA Wireless RFCOMM | **server**, waits and `accept()`s | `bluetooth.rs:108-109`, `:496-507` | be the **client**: SDP-resolve the car's channel and **dial in** |
| Wi-Fi | **hosts** the AP (hostapd) | `main.rs:574-601`, `bluetooth.rs:610` | **join** as a station (STA) and **DHCP** |
| AA transport TCP | **listens** on its `IP:port` | `proxy.rs:566-578`, `main.rs:101-131` | **connect out** to that `IP:port` |

If you remember nothing else: **the phone dials the car, joins the car's Wi-Fi,
and connects to the car's TCP server.** It never waits as a server, never hosts
an AP, never listens for the car. (Implementing any of those backwards is the
most common way the bring-up silently fails to connect.)

```
   PHONE (this implementation)                       REAL CAR HU (wireless gateway)
   ┌──────────────────────────────┐                 ┌────────────────────────────────┐
   │ 1. BR/EDR bond               │ ───────────────►│ discoverable + pairable        │
   │ 2. look like a phone (AG/CoD)│   HFP-AG, CoD   │ advertises HFP-HS + AA Wireless │
   │ 3. dial AA Wireless RFCOMM   │ ── SDP→ch.N ───►│ AA Wireless = RFCOMM **server** │
   │ 4. read Wi-Fi creds + IP:port│ ◄── over RFCOMM ┤ sends creds + its IP:port       │
   │ 5. join Wi-Fi as a STATION   │ ── associate ──►│ **hosts** AP (hostapd) @10.0.0.1│
   │ 6. TCP connect OUTWARD        │ ── → :5288 ────►│ TCP **server** (AA transport)   │
   └──────────────────────────────┘                 └────────────────────────────────┘
                 │
                 └─► output = a connected TCP socket; hand it to the normal AA stack (TLS + channels)
```

The Bluetooth link is **only a bootstrap**. Its whole job is to deliver the
Wi-Fi credentials and the `IP:port`. Once the phone has those and is on Wi-Fi,
the RFCOMM control stream can be dropped; the real session is Wi-Fi/TCP.

---

## 1. Identity — look like a phone

A car offers the wireless-AA flow only to a peer it believes is a *phone*. The
car half makes itself look like a car by registering a Headset (HSP **HS**)
profile (`bluetooth.rs:653-734`) and by nudging the phone's Audio Gateway
(`device.connect_profile(HSP_AG /* 0x1112 */)`, `bluetooth.rs:558-566`). Invert
both:

- **Present the phone (Audio Gateway) side.** Expose an HFP/HSP **AG** profile
  so the car sees the standard car↔phone hands-free relationship. This is the
  counterpart the car's HSP-HS expects to talk to.
- **Set a phone Class-of-Device.** Advertise the adapter as a handset (major
  device class *Phone*) so the car classifies the board as a phone and surfaces
  the "add Android Auto phone" path rather than ignoring it.

Without a phone-like identity the bond may form but the car never offers the AA
Wireless service, and step 3 has nothing to connect to.

---

## 2. Pairing (the BR/EDR bond)

A BR/EDR bond must exist before any AA Wireless RFCOMM. The car side is
`pairable` + `discoverable` and simply **accepts** the bond with no PIN — its AA
Wireless profile sets `require_authentication = false` /
`require_authorization = false` (`bluetooth.rs:96-102`, `:110-111`), i.e. Secure
Simple Pairing / "Just Works".

Because the bond is symmetric, support **both initiation directions** and you
will work with the widest range of cars:

- **Car-initiated (recommended for a headless board).** Be `discoverable` +
  `pairable` and run a **Just Works pairing agent** (NoInputNoOutput — the user
  confirms on the *car's* screen, not the board's). The operator does the whole
  pairing from the car's "add phone" UI.
- **Phone-initiated.** Optionally initiate the bond to a known car address
  (scan → pair) for fully unattended reconnection.

Once bonded, BlueZ caches the bond; subsequent sessions skip pairing entirely
(mirrors the car's `quick_reconnect`, `bluetooth.rs:758-843`).

---

## 3. Open the AA Wireless RFCOMM channel — the critical inversion

This is the step most likely to be implemented backwards.

**The car is the RFCOMM server.** `aa-proxy-rs` registers AA Wireless with
`role = Server` on channel 8 and then *waits* and `accept()`s the incoming
connection (`bluetooth.rs:108-109`, `:496-507`). Therefore **the phone is the
RFCOMM client and must dial the car.** Do **not** register a server and sit
waiting for the car to connect to you.

Two concrete consequences for the implementation:

1. **Do not hardcode the channel.** Channel `8` is `aa-proxy-rs`'s own choice
   as a server; a real car advertises its AA Wireless service on whatever RFCOMM
   channel its SDP record says. **Resolve the channel from the car's SDP record
   for the AA Wireless service UUID** (`4de17a00-52cb-11e6-bdf4-0800200c9a66`),
   then connect to that channel.

2. **Use BlueZ's profile-connect path; it does SDP for you.** The clean
   inversion of the car's `register_profile(Server) + handle.next()` is, on the
   phone: register the AA Wireless profile (same UUID), then call
   `Device.ConnectProfile(AA_WIRELESS_UUID)` against the bonded car. BlueZ looks
   up the channel in the peer's SDP cache, opens the RFCOMM link, and delivers
   the resulting stream to your profile's `NewConnection` callback. No manual
   channel handling required.

**Sequencing.** Bond first, let the standard profiles (HFP) come up so the car
sees an active phone, *then* dial AA Wireless. (On the car side that "phone is
present and awake" condition is what its HSP-AG nudge manufactures,
`bluetooth.rs:558-566`; from the phone side you satisfy it naturally by being a
connected HFP-AG before dialing.)

> Robustness note (beyond the `aa-proxy-rs` reference): a few production head
> units have been observed to also dial the phone's AA Wireless service
> *inbound* rather than only accepting. Registering the profile (per point 2
> above) means BlueZ can deliver such an inbound stream to the same callback, so
> accepting-in-addition-to-dialing makes the bring-up direction-agnostic at no
> extra cost. The **primary, reference-derived path is still the outbound dial.**

---

## 4. Receive Wi-Fi credentials + endpoint over RFCOMM *(mechanics only)*

Over the open RFCOMM stream the phone now does the reverse of the car's
`send_params` (`bluetooth.rs:582-621`): it **reads what the car sends** and
**sends the acknowledgements the car reads**. The frame format and protobuf
schemas are **out of scope** here — what the phone must extract for the next two
steps is exactly two things:

- **The car's Wi-Fi credentials:** SSID, passphrase, BSSID, security mode
  (WPA2-Personal in the reference), and AP type (DYNAMIC ⇒ use DHCP)
  (`bluetooth.rs:601-610`). → feeds step 5.
- **The car's AA TCP endpoint:** its `IP:port` (the car's AP-side IP, e.g.
  `10.0.0.1`, and port `5288` in the reference) (`main.rs:101-131`,
  `config.rs:26`). → feeds step 6.

Send the acks the car expects and treat the final connection-status exchange as
the go-ahead. After this, the RFCOMM control stream has done its job.

---

## 5. Join the car's Wi-Fi (as a station)

The car **hosts** the access point (`generate_hostapd_conf`, `main.rs:574-601`);
the phone **joins it as a station** using the credentials from step 4. The
phone does *not* run an AP.

What must happen, kept generic (use whatever Linux Wi-Fi tooling the board
ships — a supplicant + DHCP client):

- Bring `wlan` up in **station mode** (release any prior association, e.g. to
  home Wi-Fi, if the radio is shared).
- **Associate** to the car's SSID with the PSK. Target the **BSSID** when the
  car supplied one (disambiguates when an SSID is shared and speeds
  association), and enable hidden-SSID scanning — some cars don't beacon the
  SSID.
- Because the car advertises **AP type DYNAMIC**, obtain the address by
  **DHCP**; do not self-assign. End state: the board has an IPv4 on the car's
  subnet, and the car is reachable at the `IP` it sent in step 4.

---

## 6. Connect the AA transport TCP (the phone is the client)

The car **listens** for the AA transport on its `IP:port` (MD listener on
`5288`, `proxy.rs:566-578`). The phone **connects outward** to that exact
`IP:port` from step 4 — the phone is the TCP **client**.

That connected socket is the **entire output** of the Bluetooth/Wi-Fi
bootstrap. From here the Android Auto wire protocol — the TLS handshake, version
negotiation, and all the channels — runs over this TCP socket, byte-for-byte
identical to a cabled/dev session. So the bootstrap hands a plain connected
`TcpStream` to the existing AA stack and is done; nothing AA-specific belongs in
the Bluetooth code.

---

## 7. After connect / what to keep alive

The car drops *its* Bluetooth link after the bootstrap so the phone can use the
real HU for calls (`bluetooth.rs:912-931`). The phone side is **not** a symmetric
mirror here — it should:

- **Drop the AA Wireless RFCOMM control stream** once the credentials are read
  (it was only a bootstrap channel).
- **Keep the BR/EDR bond** (and HFP, for calls) — do not unpair. The cached bond
  is what makes the next session fast: on reconnect, re-dial AA Wireless on the
  existing bond instead of re-pairing (the phone-side equivalent of the car's
  `quick_reconnect`, `bluetooth.rs:758-843`).

---

## End-to-end sequence (phone point of view)

1. Present as a phone: HFP/HSP **AG** profile up, phone Class-of-Device set.
2. Ensure a BR/EDR **bond** with the car exists (accept car-initiated Just
   Works, or initiate to a known car); BlueZ caches it.
3. **Dial** the car's AA Wireless service: `ConnectProfile(AA_WIRELESS_UUID)`;
   BlueZ SDP-resolves the channel and opens RFCOMM (phone = client).
4. Over RFCOMM, **read** the car's Wi-Fi creds and its `IP:port`; send the acks.
5. **Join** the car's Wi-Fi as a station (associate to SSID/PSK, target BSSID,
   **DHCP** an address).
6. **TCP-connect** outward to the car's `IP:port`; hand the socket to the AA
   (TLS + channels) stack.
7. Drop the RFCOMM control stream; **keep the bond** for fast reconnect.

---

## Implementation checklist

- [x] Adapter powered; **Class-of-Device = Phone** (set in `/etc/bluetooth/main.conf`
      by the `bluetooth` ansible role; asserted at runtime in `pair::open_adapter`);
      HFP/HSP **AG** exposed (`register_ag_dropper` for `0x1112` + `0x111f`,
      accept-and-drop). *Whether accept-and-drop suffices vs a real AT responder is
      the open Phase-4 spike question — see `docs/phone-bt-fix-plan.md`.*
- [ ] `discoverable` + `pairable` + **Just Works agent** (accept car-initiated
      pairing); optionally also initiate pairing to a known car.
- [ ] Register the **AA Wireless profile** (UUID `4de17a00-…`) so BlueZ can both
      dial out and deliver any inbound stream to one callback.
- [ ] After bond (+ HFP up), **`ConnectProfile(AA_WIRELESS_UUID)`** to the car —
      **client**, channel resolved via **SDP** (never hardcoded).
- [ ] Over RFCOMM, extract **{SSID, passphrase, BSSID, security}** and
      **{IP, port}**; ack; then stop using RFCOMM.
- [ ] Wi-Fi **station**: associate (BSSID-targeted, hidden-SSID-tolerant) +
      **DHCP**; never run an AP.
- [ ] **TCP client** → car's `IP:port`; pass the `TcpStream` to the AA stack.
- [ ] Keep the BR/EDR **bond**; drop only the RFCOMM control stream.

---

## Source map (evidence for the mirror)

All paths under `server/third_party/aa-proxy-rs/src/`. Each row is the car-side
fact; the phone behavior is its inverse (see §0).

| Mirrored behavior | Car-side fact | Location |
|---|---|---|
| Phone presents as a phone (AG) | car presents HSP **HS**, nudges phone's AG | `bluetooth.rs:653-734`, `:558-566` |
| Phone accepts/forms bond, no PIN | car `pairable`+`discoverable`, profile no-auth | `bluetooth.rs:96-102`, `:110-111` |
| **Phone is RFCOMM client (dials)** | car AA Wireless = `Role::Server`, `accept()`s | `bluetooth.rs:108-109`, `:496-507` |
| AA Wireless service UUID | shared service identifier | `bluetooth.rs:42` |
| Phone reads creds + endpoint | car *sends* them (`send_params`) | `bluetooth.rs:582-621` |
| Phone joins AP as STA, DHCP | car **hosts** hostapd AP; AP type DYNAMIC | `main.rs:574-601`, `bluetooth.rs:610` |
| Phone TCP-connects to car | car **listens** (MD `5288`), advertises `IP:port` | `proxy.rs:566-578`, `main.rs:101-131` |
| Keep bond for fast reconnect | car `quick_reconnect` keeps link alive | `bluetooth.rs:758-843` |
