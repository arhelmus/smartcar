//! wpa_supplicant driver — join the head unit's hotspot once we've received
//! its credentials over RFCOMM.
//!
//! Why subprocess and not the wpa_supplicant control socket directly: the
//! board uses systemd-managed wpa_supplicant when in dev mode (for its own
//! station mode on home WiFi), and the simplest way to swap that for an AAW
//! session is to stop the system unit, point wpa_supplicant at a tmpfile
//! config, run it backgrounded, and let systemd-networkd run DHCP via
//! `/etc/systemd/network/wlan0.network` (installed by the board bringup
//! script).
//!
//! This module is intentionally small and shells out — it's running on a
//! board we control with stable Debian packages; the gain from a native
//! wpactrl crate is not worth the dependency.

use std::net::Ipv4Addr;
use std::path::Path;
use std::time::Duration;

use tokio::process::Command;
use tokio::time::{sleep, Instant};
use tracing::{info, warn};

use super::error::BtError;
use super::proto::wifiprojection::WifiSecurityMode;

/// Credentials lifted from a head-unit `WifiInfoResponse`.
#[derive(Debug, Clone)]
pub struct WifiCreds {
    pub ssid: String,
    pub psk: String,
    pub bssid: String,
    pub security: WifiSecurityMode,
}

const RUNTIME_CONF: &str = "/run/aaw-wpa.conf";
const WLAN_IF: &str = "wlan0";
/// Transient systemd unit that owns our wpa_supplicant child. Spawned with
/// `systemd-run --unit=…` so a subsequent `systemctl stop` reliably reaps
/// it across smartcar-server restarts — the previous `pkill -f wpa_supplicant`
/// pattern was fragile when the command-line drifted (e.g. dev override
/// adding `-dd`) and could miss daemonized children whose argv was
/// rewritten by the kernel during fork.
const WPA_UNIT: &str = "smartcar-wpa-supplicant.service";

/// Bring up `wlan0` as a station joined to `creds`'s SSID, run DHCP, and
/// return the IPv4 the head unit's DHCP server hands us.
pub async fn join_hu_network(
    creds: &WifiCreds,
    join_timeout: Duration,
    dhcp_timeout: Duration,
) -> Result<Ipv4Addr, BtError> {
    info!(
        ssid = %creds.ssid,
        bssid = %creds.bssid,
        security = ?creds.security,
        "wpa: joining HU network"
    );

    write_conf(creds).await?;

    // Reap any prior wpa_supplicant attached to wlan0:
    //   1. The system unit shipped by `wpasupplicant` (no-op when not active).
    //   2. Our own transient unit from a previous AAW attempt in this boot —
    //      `systemctl stop` of a non-existent unit returns 5 (LoadError);
    //      `.ok()` swallows that case so the call is idempotent.
    //
    // The `--collect` flag on the spawn below means the unit is GC'd after it
    // exits, so on the fresh-boot fast path there's nothing here to stop.
    run(
        "systemctl",
        &["stop", &format!("wpa_supplicant@{WLAN_IF}.service")],
    )
    .await
    .ok();
    run("systemctl", &["stop", WPA_UNIT]).await.ok();

    // Bring the interface DOWN/UP cleanly so wpa_supplicant starts from a known
    // state. `ip link set ... up` is idempotent; the down/up cycle clears any
    // residual association state from a prior session.
    run("ip", &["link", "set", WLAN_IF, "down"]).await?;
    run("ip", &["link", "set", WLAN_IF, "up"]).await?;

    // Spawn wpa_supplicant inside a transient systemd unit so its lifetime is
    // owned by systemd, not us. Rationale:
    //   - `wpa_supplicant -B` daemonizes, so any tokio child handle we hold
    //     is useless for kill-on-restart. systemd's PID tracking via the
    //     transient unit handles forking correctly (Type=forking).
    //   - The unit name is stable, so the reap path above is a single
    //     `systemctl stop <unit>` instead of a fragile `pkill -f`.
    //   - `--collect` removes the unit from systemd's state once it exits,
    //     so re-entering join_hu_network doesn't trip "unit already exists".
    //   - `-D nl80211` is the right driver for the Allwinner H618's combo
    //     radio on recent kernels; passed through unchanged.
    run(
        "systemd-run",
        &[
            "--unit",
            WPA_UNIT,
            "--service-type=forking",
            "--collect",
            "--quiet",
            "--",
            "wpa_supplicant",
            "-B",
            "-D",
            "nl80211",
            "-i",
            WLAN_IF,
            "-c",
            RUNTIME_CONF,
        ],
    )
    .await
    .map_err(|e| BtError::Wpa(format!("spawn wpa_supplicant via systemd-run: {e}")))?;

    // Poll for association.
    wait_for_association(join_timeout).await?;

    // systemd-networkd runs DHCP on wlan0 once carrier comes up (the .network
    // file is shipped by the bringup script). Poll for the IP.
    wait_for_ip(dhcp_timeout).await
}

async fn write_conf(creds: &WifiCreds) -> Result<(), BtError> {
    let body = render_conf(creds)?;

    if Path::new(RUNTIME_CONF).exists() {
        let _ = tokio::fs::remove_file(RUNTIME_CONF).await;
    }
    tokio::fs::write(RUNTIME_CONF, body)
        .await
        .map_err(|e| BtError::Wpa(format!("write {RUNTIME_CONF}: {e}")))?;
    // Restrict — file has the PSK.
    let _ = run("chmod", &["600", RUNTIME_CONF]).await;
    Ok(())
}

/// Render the wpa_supplicant config body for `creds`.
///
/// Pure (no I/O) so the format-string wiring — in particular the `bssid=`
/// splice into the network block — is unit-testable.
///
/// Key management is decided by the **presence of a PSK, NOT the security
/// enum**. The `WifiSecurityMode` we generate from the aasdk `.proto` does not
/// match the values real head units put on the wire: a BMW MGU advertises its
/// WPA2-Personal Wi-Fi-Direct GO (`DIRECT-BMW …`, PSK present) with
/// `security_mode = 8`, which that enum labels `WPA2_ENTERPRISE`. Trusting the
/// enum made this function reject perfectly good WPA2-PSK creds with
/// `unsupported WifiSecurityMode`, failing the whole bring-up *after* a fully
/// successful Bluetooth handshake (real-car HCI capture, BMW MGU18). A
/// non-empty PSK unambiguously means WPA/WPA2-PSK; we only treat the network as
/// open when there is genuinely no PSK.
fn render_conf(creds: &WifiCreds) -> Result<String, BtError> {
    // `bssid_line` supplies its own leading newline + indentation (or ""), so
    // it splices directly after the `ssid="…"` line with no extra separator.
    let bssid = bssid_line(creds);
    let body = if !creds.psk.is_empty() {
        // WPA/WPA2-PSK (covers everything a real HU's PSK network needs,
        // regardless of which WPA*-Personal/Enterprise value the enum claims).
        format!(
            r#"ctrl_interface=DIR=/run/wpa_supplicant GROUP=netdev
update_config=1
ap_scan=1
network={{
    ssid="{ssid}"{bssid}
    psk="{psk}"
    key_mgmt=WPA-PSK
    pairwise=CCMP TKIP
    group=CCMP TKIP
    scan_ssid=1
}}
"#,
            ssid = escape_quotes(&creds.ssid),
            bssid = bssid,
            psk = escape_quotes(&creds.psk),
        )
    } else if matches!(creds.security, WifiSecurityMode::Open) {
        format!(
            r#"ctrl_interface=DIR=/run/wpa_supplicant GROUP=netdev
update_config=1
ap_scan=1
network={{
    ssid="{ssid}"{bssid}
    key_mgmt=NONE
    scan_ssid=1
}}
"#,
            ssid = escape_quotes(&creds.ssid),
            bssid = bssid,
        )
    } else {
        return Err(BtError::Wpa(format!(
            "head unit sent no PSK and non-open security ({:?}); cannot build wpa config",
            creds.security
        )));
    };
    Ok(body)
}

/// Build the optional `bssid=` line (leading newline + 4-space indent) for the
/// network block.
///
/// Returns "" when the HU sent no BSSID; "" plus a warn when it sent a
/// malformed one (we fall back to SSID-only association). A hard `bssid=` lock
/// (not `bssid_hint=`) is correct for AAW's dedicated single-AP topology and
/// disambiguates SSID collisions.
fn bssid_line(creds: &WifiCreds) -> String {
    let b = creds.bssid.trim();
    if b.is_empty() {
        return String::new();
    }
    if is_valid_bssid(b) {
        format!("\n    bssid={b}")
    } else {
        warn!(bssid = %b, "wpa: HU sent a malformed BSSID; associating by SSID only");
        String::new()
    }
}

/// True iff `s` is a syntactically valid, non-wildcard BSSID: six
/// colon-separated 2-hex-digit octets, not all-zero and not broadcast.
fn is_valid_bssid(s: &str) -> bool {
    let octets: Vec<&str> = s.split(':').collect();
    if octets.len() != 6 {
        return false;
    }
    if !octets
        .iter()
        .all(|o| o.len() == 2 && o.bytes().all(|c| c.is_ascii_hexdigit()))
    {
        return false;
    }
    let up = s.to_ascii_uppercase();
    up != "00:00:00:00:00:00" && up != "FF:FF:FF:FF:FF:FF"
}

fn escape_quotes(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

async fn wait_for_association(timeout: Duration) -> Result<(), BtError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let out = Command::new("iw")
            .args(["dev", WLAN_IF, "link"])
            .output()
            .await
            .map_err(|e| BtError::Wpa(format!("iw dev link: {e}")))?;
        let s = String::from_utf8_lossy(&out.stdout);
        if !s.trim_start().starts_with("Not connected") && !s.is_empty() {
            info!("wpa: associated\n{}", s);
            return Ok(());
        }
        sleep(Duration::from_millis(500)).await;
    }
    warn!("wpa: never associated within timeout");
    Err(BtError::WifiTimeout)
}

async fn wait_for_ip(timeout: Duration) -> Result<Ipv4Addr, BtError> {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        let out = Command::new("ip")
            .args([
                "-4", "-o", "addr", "show", "dev", WLAN_IF, "scope", "global",
            ])
            .output()
            .await
            .map_err(|e| BtError::Wpa(format!("ip addr: {e}")))?;
        let s = String::from_utf8_lossy(&out.stdout);
        if let Some(ip) = parse_first_inet(&s) {
            info!(%ip, "wpa: got DHCP lease on wlan0");
            return Ok(ip);
        }
        sleep(Duration::from_millis(500)).await;
    }
    warn!("wpa: associated but no DHCP lease on wlan0 within timeout");
    Err(BtError::WifiTimeout)
}

/// Parse the first IPv4 address from one or more `ip -4 -o addr show` lines.
/// Output is one line per address with `inet <ip>/<prefix>` somewhere in it.
fn parse_first_inet(s: &str) -> Option<Ipv4Addr> {
    for line in s.lines() {
        let mut toks = line.split_whitespace();
        while let Some(tok) = toks.next() {
            if tok == "inet" {
                if let Some(addr_prefix) = toks.next() {
                    if let Some((addr, _)) = addr_prefix.split_once('/') {
                        if let Ok(ip) = addr.parse::<Ipv4Addr>() {
                            return Some(ip);
                        }
                    }
                }
            }
        }
    }
    None
}

async fn run(cmd: &str, args: &[&str]) -> Result<(), BtError> {
    let out = Command::new(cmd)
        .args(args)
        .output()
        .await
        .map_err(|e| BtError::Wpa(format!("spawn {cmd}: {e}")))?;
    if !out.status.success() {
        return Err(BtError::Subprocess {
            cmd: format!("{cmd} {}", args.join(" ")),
            status: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ip_from_one_line() {
        let s = "2: wlan0    inet 192.168.43.245/24 brd 192.168.43.255 scope global dynamic wlan0";
        assert_eq!(parse_first_inet(s), Some(Ipv4Addr::new(192, 168, 43, 245)));
    }

    #[test]
    fn returns_none_when_no_inet() {
        assert_eq!(parse_first_inet(""), None);
        assert_eq!(parse_first_inet("garbage line"), None);
    }

    #[test]
    fn valid_bssid_accepts_and_rejects() {
        assert!(is_valid_bssid("aa:bb:cc:dd:ee:ff"));
        assert!(is_valid_bssid("AA:BB:CC:DD:EE:FF"));
        assert!(is_valid_bssid("00:11:22:33:44:55"));
        assert!(!is_valid_bssid(""));
        assert!(!is_valid_bssid("00:00:00:00:00:00"));
        assert!(!is_valid_bssid("ff:ff:ff:ff:ff:ff"));
        assert!(!is_valid_bssid("aabbccddeeff"));
        assert!(!is_valid_bssid("aa:bb:cc:dd:ee"));
        assert!(!is_valid_bssid("aa:bb:cc:dd:ee:gg"));
        assert!(!is_valid_bssid("a:bb:cc:dd:ee:ff"));
    }

    #[test]
    fn render_conf_splices_bssid_for_psk_and_open() {
        // PSK present (any enum) and open-without-PSK both splice the bssid.
        let psk = WifiCreds {
            ssid: "MyCar".into(),
            psk: "secret".into(),
            bssid: "aa:bb:cc:dd:ee:ff".into(),
            security: WifiSecurityMode::Wpa2Personal,
        };
        let open = WifiCreds {
            psk: String::new(),
            security: WifiSecurityMode::Open,
            ..psk.clone()
        };
        for creds in [&psk, &open] {
            let body = render_conf(creds).unwrap();
            assert!(
                body.contains("\n    bssid=aa:bb:cc:dd:ee:ff"),
                "bssid line missing: {body}"
            );
            assert!(body.contains("scan_ssid=1"));
        }
    }

    #[test]
    fn render_conf_omits_bssid_when_absent_or_bad() {
        for bssid in ["", "not-a-mac"] {
            let creds = WifiCreds {
                ssid: "MyCar".into(),
                psk: "secret".into(),
                bssid: bssid.into(),
                security: WifiSecurityMode::Wpa2Personal,
            };
            let body = render_conf(&creds).unwrap();
            assert!(!body.contains("bssid="), "unexpected bssid for {bssid:?}");
        }
    }

    /// Regression: real head units (BMW MGU18) advertise a WPA2-Personal PSK
    /// network with `security_mode = 8`, which the aasdk enum labels
    /// `WPA2_ENTERPRISE`. A non-empty PSK must still produce a WPA-PSK config —
    /// never an "unsupported security mode" error.
    #[test]
    fn render_conf_uses_wpa_psk_whenever_a_psk_is_present() {
        for sec in [
            WifiSecurityMode::Wpa2Enterprise, // the BMW's on-wire value (8)
            WifiSecurityMode::WpaEnterprise,
            WifiSecurityMode::UnknownSecurityMode,
            WifiSecurityMode::Wpa2Personal,
        ] {
            let creds = WifiCreds {
                ssid: "DIRECT-BMW 67936".into(), // note: SSID contains a space
                psk: "4UKjX5c6X7YK".into(),
                bssid: "B2:00:73:82:D0:E8".into(),
                security: sec,
            };
            let body = render_conf(&creds).unwrap_or_else(|e| panic!("{sec:?}: {e}"));
            assert!(body.contains("key_mgmt=WPA-PSK"), "{sec:?}: {body}");
            assert!(body.contains(r#"psk="4UKjX5c6X7YK""#), "{sec:?}");
            // SSID with a space is quoted, so it survives intact.
            assert!(body.contains(r#"ssid="DIRECT-BMW 67936""#), "{sec:?}");
        }
    }

    #[test]
    fn render_conf_open_without_psk_uses_none() {
        let creds = WifiCreds {
            ssid: "OpenCar".into(),
            psk: String::new(),
            bssid: String::new(),
            security: WifiSecurityMode::Open,
        };
        let body = render_conf(&creds).unwrap();
        assert!(body.contains("key_mgmt=NONE"));
        assert!(!body.contains("psk="));
    }

    /// No PSK and not open ⇒ we genuinely can't build a config.
    #[test]
    fn render_conf_errors_on_no_psk_non_open() {
        let creds = WifiCreds {
            ssid: "Ent".into(),
            psk: String::new(),
            bssid: String::new(),
            security: WifiSecurityMode::Wpa2Enterprise,
        };
        assert!(render_conf(&creds).is_err());
    }
}
