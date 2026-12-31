# earbuds-battery-rs

Fast, single-binary Rust rewrite of [`earbuds_battery`](https://github.com/nav-shubham/earbuds_battery) for reading Bluetooth earbuds battery percentages on **Windows** and **Linux**:

- **Left Earbud %** (with charging indicator)
- **Right Earbud %** (with charging indicator)
- **Charging Case %** (with charging indicator)
- **Overall System Battery %** (BlueZ / Windows PnP fallback)

Uses the exact HeyMelody / Oppo (OPOv1) protocol over RFCOMM (UUID `00001107-d102-11e1-9b23-00025b00a5a5`). When a component cannot be read (case closed, bud not reporting, disconnected), it explicitly displays `unavailable` (and `null` in JSON) rather than stale or made-up numbers.

## CLI Options

Matches the Python version:

```text
earbud [OPTIONS]

  -a, --address <ADDRESS>          Target specific Bluetooth MAC address (e.g., 8C:64:A2:46:B0:9F)
  -c, --channel <CHANNEL>          RFCOMM channel number (Linux only; overrides cache/sdptool/probing)
  -w, --watch                      Continuously monitor and refresh battery percentage
  -i, --interval <INTERVAL>        Refresh interval in seconds for --watch mode [default: 5]
  -r, --retries <RETRIES>          Maximum retry attempts if connection or battery query fails [default: 10]
      --retry-delay <RETRY_DELAY>  Delay in seconds between retry attempts [default: 1.0]
  -j, --json                       Output raw JSON format
  -l, --list                       List all paired Bluetooth devices and exit
  -h, --help                       Print help
  -V, --version                    Print version
```

## Examples

```sh
earbud
earbud --list
earbud --json
earbud --watch --interval 5
earbud --address 8C:64:A2:46:B0:9F
earbud --retries 5 --retry-delay 0.5
earbud --channel 15   # Linux only
```

## Architecture

- `src/protocol.rs` — OPOv1 packet constants, frame splitter, HELLO check, battery payload parser, and unit tests
- `src/model.rs` — Shared types, device selection heuristics, validation, and error variants
- `src/display.rs` — Terminal bar/report formatting (`unavailable` when missing)
- `src/backend/linux.rs` — BlueZ (`busctl`), channel cache (`~/.cache/earbud-battery/channels.json`), optional `sdptool`, and RFCOMM sockets via `libc`
- `src/backend/windows.rs` — WinRT Bluetooth / RFCOMM / Radio APIs via `windows` crate with PowerShell fallbacks

## Error Handling

Clear error messages and recovery tips are provided for:
- Bluetooth adapter powered off or missing
- Earbuds not paired (or target MAC not found)
- Earbuds paired but not connected
- Connection / read / command timeouts
- Missing permissions (D-Bus / RFCOMM / WinRT access denied)

## Building & CI

GitHub Actions (`.github/workflows/ci.yml`) runs formatting, `clippy -D warnings`, tests, and release builds on both `ubuntu-22.04` (`earbud-linux-x86_64`) and `windows-latest` (`earbud-windows-x86_64.exe`).

```sh
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

## Dual-Boot Note

If you dual-boot Windows and Linux, pairing the earbuds on one OS can break the pairing on the other because both OSes share the same adapter MAC address while generating different link keys. After switching OSes, re-pair the earbuds or sync the Bluetooth link keys.
