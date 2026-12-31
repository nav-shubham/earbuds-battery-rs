//! Terminal report and visual bar formatting.

use crate::model::{BatteryProtocol, BatteryReport, BluetoothDevice};
use std::fmt::Write;

/// Generate a visual battery bar matching the Python reference.
pub fn render_bar(percent: u8, charging: bool, width: usize) -> String {
    let clamped = percent.min(100);
    let filled_len = ((width as f64 * f64::from(clamped)) / 100.0).round_ties_even() as usize;
    let empty_len = width.saturating_sub(filled_len);
    let chg_icon = if charging { " [Charging]" } else { "" };
    format!(
        "[{}{}] {:>3}%{}",
        "#".repeat(filled_len),
        "-".repeat(empty_len),
        clamped,
        chg_icon
    )
}

/// Format a battery report for terminal output.
/// Unavailable values explicitly display `unavailable` rather than stale or fabricated numbers.
pub fn format_battery_report(data: &BatteryReport, platform_name: &str) -> String {
    let mut out = String::new();
    let sep = "=".repeat(65);
    let dash = "-".repeat(65);

    let _ = writeln!(out, "\n{sep}");
    let _ = writeln!(out, "  BLUETOOTH BATTERY MONITOR: {}", data.device_name);
    let _ = writeln!(out, "{sep}");
    let _ = writeln!(out, "  Device Address : {}", data.address);
    let proto_label = match data.protocol {
        BatteryProtocol::HeyMelody => "HeyMelody / OPO (Detailed)".to_string(),
        BatteryProtocol::Standard => format!("Standard {platform_name} Bluetooth"),
    };
    let _ = writeln!(out, "  Protocol       : {proto_label}");
    let _ = writeln!(out, "{dash}");

    match data.protocol {
        BatteryProtocol::HeyMelody => {
            match data.left {
                Some(info) => {
                    let _ = writeln!(
                        out,
                        "  Left Earbud    : {}",
                        render_bar(info.percent, info.charging, 15)
                    );
                }
                None => {
                    let _ = writeln!(out, "  Left Earbud    : unavailable");
                }
            }
            match data.right {
                Some(info) => {
                    let _ = writeln!(
                        out,
                        "  Right Earbud   : {}",
                        render_bar(info.percent, info.charging, 15)
                    );
                }
                None => {
                    let _ = writeln!(out, "  Right Earbud   : unavailable");
                }
            }
            match data.case {
                Some(info) => {
                    let _ = writeln!(
                        out,
                        "  Charging Case  : {}",
                        render_bar(info.percent, info.charging, 15)
                    );
                }
                None => {
                    let _ = writeln!(out, "  Charging Case  : unavailable");
                    let _ = writeln!(
                        out,
                        "                   * Tip: Open case lid or place buds inside to update case."
                    );
                }
            }
            if let Some(sys_bat) = data.system_battery {
                let _ = writeln!(
                    out,
                    "  Active Overall : {sys_bat}% (Reported to {platform_name})"
                );
            }
        }
        BatteryProtocol::Standard => match data.system_battery {
            Some(sys_bat) => {
                let _ = writeln!(out, "  Overall Battery: {}", render_bar(sys_bat, false, 15));
            }
            None => {
                let _ = writeln!(out, "  Battery Level  : unavailable");
            }
        },
    }

    let _ = writeln!(out, "{sep}\n");
    out
}

/// Format the paired Bluetooth device list matching the Python reference.
pub fn format_device_list(devices: &[BluetoothDevice]) -> String {
    let mut out = String::new();
    let dash = "-".repeat(55);
    let _ = writeln!(out, "\nPaired Bluetooth Devices:");
    let _ = writeln!(out, "{dash}");
    for dev in devices {
        let _ = writeln!(
            out,
            "  - {:<28} | MAC: {} [{}]",
            dev.name, dev.mac, dev.status
        );
    }
    let _ = writeln!(out, "{dash}\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::ComponentBattery;

    #[test]
    fn render_bar_formats_percent_and_charging() {
        assert_eq!(render_bar(100, false, 15), "[###############] 100%");
        assert_eq!(render_bar(50, false, 15), "[########-------]  50%");
        assert_eq!(render_bar(0, true, 15), "[---------------]   0% [Charging]");
    }

    #[test]
    fn report_shows_unavailable_for_missing_parts() {
        let report = BatteryReport {
            device_name: "OnePlus Nord Buds".to_string(),
            address: "8C:64:A2:46:B0:9F".to_string(),
            protocol: BatteryProtocol::HeyMelody,
            left: Some(ComponentBattery {
                percent: 90,
                charging: false,
            }),
            right: None,
            case: None,
            system_battery: None,
        };
        let text = format_battery_report(&report, "Linux");
        assert!(text.contains("Left Earbud    : [##############-]  90%"));
        assert!(text.contains("Right Earbud   : unavailable"));
        assert!(text.contains("Charging Case  : unavailable"));
        assert!(text.contains("Open case lid"));
    }

    #[test]
    fn json_matches_python_schema() {
        let report = BatteryReport {
            device_name: "OnePlus Nord Buds".to_string(),
            address: "8C:64:A2:46:B0:9F".to_string(),
            protocol: BatteryProtocol::HeyMelody,
            left: Some(ComponentBattery {
                percent: 100,
                charging: false,
            }),
            right: Some(ComponentBattery {
                percent: 50,
                charging: false,
            }),
            case: Some(ComponentBattery {
                percent: 90,
                charging: false,
            }),
            system_battery: Some(50),
        };
        let val = serde_json::to_value(&report).unwrap();
        assert_eq!(val["device_name"], "OnePlus Nord Buds");
        assert_eq!(val["protocol"], "heymelody");
        assert_eq!(val["left"]["percent"], 100);
        assert_eq!(val["left"]["charging"], false);
        assert_eq!(val["right"]["percent"], 50);
        assert_eq!(val["case"]["percent"], 90);
        assert_eq!(val["system_battery"], 50);
    }
}
