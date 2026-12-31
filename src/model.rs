//! Shared domain types, device selection, validation, and error definitions.

use crate::protocol::{ComponentBattery, OPPO_RFCOMM_UUID};
use serde::Serialize;
use thiserror::Error;

/// Errors surfaced to the user with actionable context.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BatteryError {
    #[error("Bluetooth is turned off: {0}")]
    BluetoothOff(String),

    #[error("Earbuds not paired: {0}")]
    NotPaired(String),

    #[error("Earbuds not connected: {0}")]
    NotConnected(String),

    #[error("Timed out: {0}")]
    Timeout(String),

    #[error("Permission denied: {0}")]
    PermissionDenied(String),

    #[error("{0}")]
    Backend(String),
}

impl BatteryError {
    /// Priority used when merging errors during retries so the most specific
    /// root cause isn't swallowed by a generic error.
    pub fn is_fatal_for_retry(&self) -> bool {
        matches!(self, Self::PermissionDenied(_))
    }

    pub fn tip(&self) -> &'static str {
        match self {
            Self::BluetoothOff(_) => "Turn on Bluetooth in system settings and try again.",
            Self::NotPaired(_) => {
                "Pair the earbuds in Bluetooth settings (note: dual-booting Windows/Linux can invalidate pairing keys)."
            }
            Self::NotConnected(_) => {
                "Take the earbuds out of the case or open the lid, and verify they are connected in Bluetooth settings."
            }
            Self::Timeout(_) => {
                "Make sure the earbuds are awake, in range, and not busy with another device."
            }
            Self::PermissionDenied(_) => {
                "Check Bluetooth permissions for your user account (or system Bluetooth privacy settings)."
            }
            Self::Backend(_) => {
                "Ensure the earbuds are connected in Bluetooth settings and the system Bluetooth service is running."
            }
        }
    }
}

/// Discovered paired Bluetooth device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BluetoothDevice {
    pub name: String,
    pub mac: String,
    #[allow(dead_code)]
    pub mac_int: u64,
    pub connected: bool,
    pub paired: bool,
    pub status: String,
    pub uuids: Vec<String>,
}

/// Protocol used to obtain battery data.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum BatteryProtocol {
    HeyMelody,
    Standard,
}

/// Aggregated battery report (JSON layout matches the Python reference).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BatteryReport {
    pub device_name: String,
    pub address: String,
    pub protocol: BatteryProtocol,
    pub left: Option<ComponentBattery>,
    pub right: Option<ComponentBattery>,
    pub case: Option<ComponentBattery>,
    pub system_battery: Option<u8>,
}

impl BatteryReport {
    pub fn empty_for(device: &BluetoothDevice) -> Self {
        Self {
            device_name: device.name.clone(),
            address: device.mac.clone(),
            protocol: BatteryProtocol::Standard,
            left: None,
            right: None,
            case: None,
            system_battery: None,
        }
    }
}

/// Normalize a Bluetooth MAC address to uppercase colon-separated form.
pub fn normalize_mac(raw: &str) -> String {
    raw.trim().to_ascii_uppercase().replace('-', ":")
}

/// Parse a Bluetooth MAC address string into 6 bytes (MSB first).
pub fn parse_mac_bytes(raw: &str) -> Option<[u8; 6]> {
    let cleaned: String = raw
        .chars()
        .filter(|c| *c != ':' && *c != '-' && !c.is_whitespace())
        .collect();
    if cleaned.len() != 12 {
        return None;
    }
    let mut out = [0u8; 6];
    for (i, slot) in out.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&cleaned[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(out)
}

/// Format a 48-bit Bluetooth address as `AA:BB:CC:DD:EE:FF`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub fn format_mac_u64(mac_int: u64) -> String {
    let hex = format!("{mac_int:012X}");
    format!(
        "{}:{}:{}:{}:{}:{}",
        &hex[0..2],
        &hex[2..4],
        &hex[4..6],
        &hex[6..8],
        &hex[8..10],
        &hex[10..12]
    )
}

/// Select the target Bluetooth device matching filter, UUID, or heuristics.
/// Mirrors the Python reference selection order exactly.
pub fn select_target_device<'a>(
    devices: &'a [BluetoothDevice],
    address_filter: Option<&str>,
) -> Option<&'a BluetoothDevice> {
    if devices.is_empty() {
        return None;
    }

    if let Some(filter) = address_filter {
        let search_mac = normalize_mac(filter);
        return devices.iter().find(|d| d.mac == search_mac);
    }

    // Prefer a connected, paired device advertising the HeyMelody/OPO UUID.
    if let Some(dev) = devices.iter().find(|d| {
        d.connected
            && d.paired
            && d.uuids
                .iter()
                .any(|u| u.eq_ignore_ascii_case(OPPO_RFCOMM_UUID))
    }) {
        return Some(dev);
    }

    let keywords = [
        "buds", "head", "oneplus", "nord", "oppo", "realme", "enco", "ear", "airpods",
    ];

    // 1. Connected device with matching keyword
    if let Some(dev) = devices.iter().find(|d| {
        d.status == "OK" && {
            let lower = d.name.to_ascii_lowercase();
            keywords.iter().any(|k| lower.contains(k))
        }
    }) {
        return Some(dev);
    }

    // 2. Any connected device
    if let Some(dev) = devices.iter().find(|d| d.status == "OK") {
        return Some(dev);
    }

    // 3. Any device with matching keyword
    if let Some(dev) = devices.iter().find(|d| {
        let lower = d.name.to_ascii_lowercase();
        keywords.iter().any(|k| lower.contains(k))
    }) {
        return Some(dev);
    }

    // 4. First available
    devices.first()
}

/// Check if the battery report contains valid readings.
/// Mirrors the Python TWS-aware validation logic.
pub fn is_battery_data_valid(data: &BatteryReport, is_final_attempt: bool) -> bool {
    match data.protocol {
        BatteryProtocol::HeyMelody => {
            if data.left.is_some() || data.right.is_some() || data.case.is_some() {
                return true;
            }
            data.system_battery.is_some()
        }
        BatteryProtocol::Standard => {
            let lower = data.device_name.to_ascii_lowercase();
            let is_tws_target = ["buds", "nord", "oppo", "realme", "enco", "oneplus"]
                .iter()
                .any(|k| lower.contains(k));
            if is_tws_target && !is_final_attempt {
                return false;
            }
            data.system_battery.is_some()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, mac: &str, connected: bool, uuids: &[&str]) -> BluetoothDevice {
        BluetoothDevice {
            name: name.to_string(),
            mac: normalize_mac(mac),
            mac_int: 0,
            connected,
            paired: true,
            status: if connected {
                "OK".to_string()
            } else {
                "Disconnected".to_string()
            },
            uuids: uuids.iter().map(|u| u.to_ascii_lowercase()).collect(),
        }
    }

    #[test]
    fn mac_helpers_round_trip() {
        assert_eq!(normalize_mac("8c-64-a2-46-b0-9f"), "8C:64:A2:46:B0:9F");
        assert_eq!(
            parse_mac_bytes("8c-64-a2-46-b0-9f"),
            Some([0x8C, 0x64, 0xA2, 0x46, 0xB0, 0x9F])
        );
        assert_eq!(format_mac_u64(0x8C64A246B09F), "8C:64:A2:46:B0:9F");
        assert_eq!(parse_mac_bytes("bad"), None);
    }

    #[test]
    fn select_prefers_uuid_then_connected_keyword() {
        let devices = vec![
            dev("Speaker", "11:22:33:44:55:66", true, &[]),
            dev(
                "OnePlus Nord Buds",
                "8C:64:A2:46:B0:9F",
                false,
                &[OPPO_RFCOMM_UUID],
            ),
            dev("My Buds", "AA:BB:CC:DD:EE:FF", true, &[OPPO_RFCOMM_UUID]),
        ];
        assert_eq!(
            select_target_device(&devices, None).map(|d| d.mac.as_str()),
            Some("AA:BB:CC:DD:EE:FF")
        );
        assert_eq!(
            select_target_device(&devices, Some("8c-64-a2-46-b0-9f")).map(|d| d.mac.as_str()),
            Some("8C:64:A2:46:B0:9F")
        );
        assert_eq!(
            select_target_device(&devices, Some("00:00:00:00:00:00")),
            None
        );
    }

    #[test]
    fn validation_waits_for_heymelody_on_tws_before_final_attempt() {
        let report = BatteryReport {
            device_name: "OnePlus Nord Buds".to_string(),
            address: "8C:64:A2:46:B0:9F".to_string(),
            protocol: BatteryProtocol::Standard,
            left: None,
            right: None,
            case: None,
            system_battery: Some(80),
        };
        assert!(!is_battery_data_valid(&report, false));
        assert!(is_battery_data_valid(&report, true));
    }
}
