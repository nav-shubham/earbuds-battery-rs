//! HeyMelody / Oppo (OPOv1) protocol constants, framing, and battery parsing.
//!
//! Ported directly from the reference Python implementation (`earbud_battery.py`).

use serde::Serialize;

/// Oppo / HeyMelody / OnePlus RFCOMM Service UUID (lowercase).
pub const OPPO_RFCOMM_UUID: &str = "00001107-d102-11e1-9b23-00025b00a5a5";

/// Oppo / HeyMelody / OnePlus RFCOMM Service UUID (Windows braced uppercase).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub const OPPO_RFCOMM_UUID_WIN: &str = "{00001107-D102-11E1-9B23-00025B00A5A5}";

/// OPOv1 HELLO handshake packet.
pub const PACKET_HELLO: &[u8] = &[0xAA, 0x07, 0x00, 0x00, 0x00, 0x01, 0x23, 0x00, 0x00, 0x12];

/// OPOv1 REGISTER authentication packet.
pub const PACKET_REGISTER: &[u8] = &[
    0xAA, 0x0C, 0x00, 0x00, 0x00, 0x85, 0x41, 0x05, 0x00, 0x00, 0xB5, 0x50, 0xA0, 0x69,
];

/// OPOv1 Battery Query packet (category 0x06).
pub const PACKET_BATTERY_QUERY: &[u8] = &[0xAA, 0x07, 0x00, 0x00, 0x06, 0x01, 0x25, 0x00, 0x00];

/// Battery state for an individual TWS component (left, right, or case).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ComponentBattery {
    pub percent: u8,
    pub charging: bool,
}

/// Parsed components from an OPOv1 category `0x06` battery response frame.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ParsedBattery {
    pub left: Option<ComponentBattery>,
    pub right: Option<ComponentBattery>,
    pub case: Option<ComponentBattery>,
}

impl ParsedBattery {
    pub fn is_empty(&self) -> bool {
        self.left.is_none() && self.right.is_none() && self.case.is_none()
    }
}

/// Extract complete OPOv1 frames from a mutable byte buffer.
///
/// Frame layout:
///   `[0]`    Start byte (`0xAA`)
///   `[1..2]` Body length (little-endian `u16`; total frame length = `2 + body_len`)
///   `[3..]`  Header/category/subcommand/seq/payload bytes
///
/// Partial frames remain in `buf` for the next read.
pub fn split_opo_frames(buf: &mut Vec<u8>) -> Vec<Vec<u8>> {
    let mut frames = Vec::new();
    loop {
        let Some(start) = buf.iter().position(|&b| b == 0xAA) else {
            buf.clear();
            break;
        };
        if start > 0 {
            buf.drain(..start);
        }
        if buf.len() < 4 {
            break;
        }
        let body_len = u16::from_le_bytes([buf[1], buf[2]]) as usize;
        let frame_len = 2 + body_len;
        if !(7..=4096).contains(&frame_len) {
            buf.drain(..1);
            continue;
        }
        if buf.len() < frame_len {
            break;
        }
        frames.push(buf.drain(..frame_len).collect());
    }
    frames
}

/// Return `true` if `frame` is a valid OPOv1 HELLO response.
#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
pub fn is_hello_reply(frame: &[u8]) -> bool {
    frame.len() >= 7 && frame[0] == 0xAA && frame[4] == 0x00 && frame[5] == 0x81 && frame[6] == 0x23
}

/// Search for and parse an OPOv1 category `0x06` (Battery) response packet.
///
/// Payload format:
///   `[0..3]` Header (`[0] == 0xAA`)
///   `[4]`    Category = `0x06`
///   `[5]`    Subcommand = `0x81` (Response)
///   `[6]`    Sequence ID
///   `[10]`   Number of component descriptors
///   Pairs of `[Component ID, Battery Byte]`:
///     - `0x01`: Left Earbud
///     - `0x02`: Right Earbud
///     - `0x03`: Charging Case
///     - Battery byte: bit 7 (`0x80`) = charging flag; bits 0-6 = percentage (`0..=100`).
///
/// Values whose decoded percentage exceeds `100` (e.g. `0xFF` sentinel) are
/// ignored so the component remains `None` (`unavailable`).
pub fn parse_opo_battery_payload(data: &[u8]) -> ParsedBattery {
    if data.len() < 11 {
        return ParsedBattery::default();
    }

    for start in 0..=(data.len() - 11) {
        if data[start] != 0xAA || data[start + 4] != 0x06 {
            continue;
        }

        let mut parsed = ParsedBattery::default();
        let mut idx = start + 11;
        while idx + 1 < data.len() {
            let comp_id = data[idx];
            let val = data[idx + 1];
            idx += 2;

            let charging = (val & 0x80) != 0;
            let percent = if val > 100 { val & 0x7F } else { val };

            // Reject invalid percentages (such as 0xFF -> 127) rather than
            // clamping or reporting a bogus number.
            if percent > 100 {
                continue;
            }

            let reading = ComponentBattery { percent, charging };
            match comp_id {
                0x01 => parsed.left = Some(reading),
                0x02 => parsed.right = Some(reading),
                0x03 => parsed.case = Some(reading),
                _ => {}
            }
        }

        if !parsed.is_empty() {
            return parsed;
        }
    }

    ParsedBattery::default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hello_reply_validation() {
        let valid = [0xAA, 0x07, 0x00, 0x00, 0x00, 0x81, 0x23, 0x00, 0x00];
        assert!(is_hello_reply(&valid));

        let wrong_category = [0xAA, 0x07, 0x00, 0x00, 0x06, 0x81, 0x23, 0x00, 0x00];
        assert!(!is_hello_reply(&wrong_category));

        let wrong_subcmd = [0xAA, 0x07, 0x00, 0x00, 0x00, 0x01, 0x23, 0x00, 0x00];
        assert!(!is_hello_reply(&wrong_subcmd));

        let wrong_seq = [0xAA, 0x07, 0x00, 0x00, 0x00, 0x81, 0x25, 0x00, 0x00];
        assert!(!is_hello_reply(&wrong_seq));

        assert!(!is_hello_reply(&[0xAA, 0x07, 0x00, 0x00, 0x00, 0x81]));
    }

    #[test]
    fn split_frames_single_and_concatenated() {
        // body_len = 7 => total frame_len = 9
        let frame1 = vec![0xAA, 0x07, 0x00, 0x00, 0x00, 0x81, 0x23, 0x00, 0x00];
        // body_len = 15 => total frame_len = 17
        let frame2 = vec![
            0xAA, 0x0F, 0x00, 0x00, 0x06, 0x81, 0x25, 0x00, 0x00, 0x00, 0x03, 0x01, 0x64, 0x02,
            0x32, 0x03, 0x5A,
        ];

        let mut buf = Vec::new();
        buf.extend_from_slice(&[0x00, 0x11, 0x22]); // leading noise
        buf.extend_from_slice(&frame1);
        buf.extend_from_slice(&frame2);
        buf.extend_from_slice(&frame1[..5]); // trailing partial frame

        let frames = split_opo_frames(&mut buf);
        assert_eq!(frames.len(), 2);
        assert_eq!(frames[0], frame1);
        assert_eq!(frames[1], frame2);
        assert_eq!(buf, frame1[..5]);
    }

    #[test]
    fn split_frames_skips_invalid_length_and_clears_garbage() {
        let mut no_start = vec![0x01, 0x02, 0x03, 0x04];
        assert!(split_opo_frames(&mut no_start).is_empty());
        assert!(no_start.is_empty());

        // First 0xAA has body_len = 0 => frame_len = 2 (< 7), must be skipped.
        let valid = vec![0xAA, 0x07, 0x00, 0x00, 0x00, 0x81, 0x23, 0x00, 0x00];
        let mut buf = vec![0xAA, 0x00, 0x00, 0x00];
        buf.extend_from_slice(&valid);
        let frames = split_opo_frames(&mut buf);
        assert_eq!(frames, vec![valid]);
        assert!(buf.is_empty());
    }

    #[test]
    fn split_frames_handles_fragmented_header() {
        let mut buf = vec![0xAA, 0x07];
        assert!(split_opo_frames(&mut buf).is_empty());
        assert_eq!(buf, vec![0xAA, 0x07]);
    }

    #[test]
    fn parse_all_three_components() {
        // Matches README example: left 100%, right 50%, case 90% (none charging)
        let frame = [
            0xAA, 0x0F, 0x00, 0x00, 0x06, 0x81, 0x25, 0x00, 0x00, 0x00, 0x03, 0x01, 100, 0x02, 50,
            0x03, 90,
        ];
        let parsed = parse_opo_battery_payload(&frame);
        assert_eq!(
            parsed,
            ParsedBattery {
                left: Some(ComponentBattery {
                    percent: 100,
                    charging: false
                }),
                right: Some(ComponentBattery {
                    percent: 50,
                    charging: false
                }),
                case: Some(ComponentBattery {
                    percent: 90,
                    charging: false
                }),
            }
        );
    }

    #[test]
    fn parse_charging_bit_and_boundaries() {
        let frame = [
            0xAA,
            0x0F,
            0x00,
            0x00,
            0x06,
            0x81,
            0x01,
            0x00,
            0x00,
            0x00,
            0x03,
            0x01,
            0x80 | 100,
            0x02,
            0x80,
            0x03,
            0,
        ];
        let parsed = parse_opo_battery_payload(&frame);
        assert_eq!(
            parsed.left,
            Some(ComponentBattery {
                percent: 100,
                charging: true
            })
        );
        assert_eq!(
            parsed.right,
            Some(ComponentBattery {
                percent: 0,
                charging: true
            })
        );
        assert_eq!(
            parsed.case,
            Some(ComponentBattery {
                percent: 0,
                charging: false
            })
        );
    }

    #[test]
    fn parse_missing_case_and_invalid_sentinel() {
        // Only left & right, with case byte = 0xFF (unavailable sentinel)
        let frame = [
            0xAA, 0x0F, 0x00, 0x00, 0x06, 0x81, 0x25, 0x00, 0x00, 0x00, 0x03, 0x01, 85, 0x02, 80,
            0x03, 0xFF,
        ];
        let parsed = parse_opo_battery_payload(&frame);
        assert_eq!(
            parsed.left,
            Some(ComponentBattery {
                percent: 85,
                charging: false
            })
        );
        assert_eq!(
            parsed.right,
            Some(ComponentBattery {
                percent: 80,
                charging: false
            })
        );
        assert_eq!(parsed.case, None);
    }

    #[test]
    fn parse_skips_non_battery_prefix_and_unknown_component() {
        let mut data = vec![0xAA, 0x07, 0x00, 0x00, 0x00, 0x81, 0x23, 0x00, 0x00];
        data.extend_from_slice(&[
            0xAA, 0x0D, 0x00, 0x00, 0x06, 0x81, 0x25, 0x00, 0x00, 0x00, 0x02, 0x09, 42, 0x02, 70,
        ]);
        let parsed = parse_opo_battery_payload(&data);
        assert_eq!(parsed.left, None);
        assert_eq!(
            parsed.right,
            Some(ComponentBattery {
                percent: 70,
                charging: false
            })
        );
        assert_eq!(parsed.case, None);
    }

    #[test]
    fn parse_empty_and_short_buffers() {
        assert!(parse_opo_battery_payload(&[]).is_empty());
        assert!(parse_opo_battery_payload(&[0xAA; 10]).is_empty());
        // Header matches category 0x06, but no component pairs follow.
        assert!(
            parse_opo_battery_payload(&[
                0xAA, 0x09, 0x00, 0x00, 0x06, 0x81, 0x25, 0x00, 0x00, 0x00, 0x00
            ])
            .is_empty()
        );
    }

    #[test]
    fn packet_constants_match_reference_hex() {
        assert_eq!(
            PACKET_HELLO,
            &[0xAA, 0x07, 0x00, 0x00, 0x00, 0x01, 0x23, 0x00, 0x00, 0x12]
        );
        assert_eq!(
            PACKET_REGISTER,
            &[
                0xAA, 0x0C, 0x00, 0x00, 0x00, 0x85, 0x41, 0x05, 0x00, 0x00, 0xB5, 0x50, 0xA0, 0x69
            ]
        );
        assert_eq!(
            PACKET_BATTERY_QUERY,
            &[0xAA, 0x07, 0x00, 0x00, 0x06, 0x01, 0x25, 0x00, 0x00]
        );
    }

    #[test]
    fn parses_real_oneplus_nord_buds_sample_frames() {
        // Captured live from OnePlus Nord Buds (8C:64:A2:46:B0:9F) on RFCOMM channel 15.
        let mut hello_buf = vec![
            0xAA, 0x0D, 0x00, 0x00, 0x00, 0x81, 0x23, 0x05, 0x00, 0x00, 0xFF, 0x04, 0x40, 0x81,
            0x04,
        ];
        let hello_frames = split_opo_frames(&mut hello_buf);
        assert_eq!(hello_frames.len(), 1);
        assert!(hello_buf.is_empty());
        assert!(is_hello_reply(&hello_frames[0]));

        let mut bat_buf = vec![
            0xAA, 0x0F, 0x00, 0x00, 0x06, 0x81, 0x25, 0x08, 0x00, 0x00, 0x03, 0x01, 0x64, 0x02,
            0x01, 0x03, 0x50,
        ];
        let bat_frames = split_opo_frames(&mut bat_buf);
        assert_eq!(bat_frames.len(), 1);
        assert!(bat_buf.is_empty());
        assert_eq!(
            parse_opo_battery_payload(&bat_frames[0]),
            ParsedBattery {
                left: Some(ComponentBattery {
                    percent: 100,
                    charging: false,
                }),
                right: Some(ComponentBattery {
                    percent: 1,
                    charging: false,
                }),
                case: Some(ComponentBattery {
                    percent: 80,
                    charging: false,
                }),
            }
        );
    }
}
