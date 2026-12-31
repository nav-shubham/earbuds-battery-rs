//! Windows Bluetooth backend using WinRT APIs (`windows` crate) with PowerShell fallbacks.

use crate::backend::RfcommConn;
use crate::model::{BatteryError, BluetoothDevice, format_mac_u64, normalize_mac, parse_mac_bytes};
use crate::protocol::OPPO_RFCOMM_UUID_WIN;
use serde_json::Value;
use std::process::Command;
use std::thread;
use std::time::{Duration, Instant};
use windows::Devices::Bluetooth::Rfcomm::RfcommDeviceService;
use windows::Devices::Bluetooth::{
    BluetoothConnectionStatus, BluetoothDevice as WinBluetoothDevice, BluetoothError,
};
use windows::Devices::Enumeration::DeviceInformation;
use windows::Devices::Radios::{Radio, RadioKind, RadioState};
use windows::Networking::Sockets::StreamSocket;
use windows::Storage::Streams::{DataReader, DataWriter, InputStreamOptions};
use windows::core::Error as WinError;
use windows_future::{AsyncStatus, IAsyncAction, IAsyncOperation};

const WINDOWS_BATTERY_PKEY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

// Common Win32 / WinRT HRESULT codes.
const E_ACCESSDENIED: i32 = 0x8007_0005_u32 as i32;
const ERROR_SEM_TIMEOUT: i32 = 0x8007_0079_u32 as i32;
const ERROR_DEVICE_NOT_CONNECTED: i32 = 0x8007_048F_u32 as i32;
const ERROR_TIMEOUT: i32 = 0x8007_05B4_u32 as i32;
const WSAECONNREFUSED: i32 = 0x8007_274D_u32 as i32;
const WSAEHOSTDOWN: i32 = 0x8007_2750_u32 as i32;
const WSAETIMEDOUT: i32 = 0x8007_274C_u32 as i32;

fn map_win_error(err: WinError, context: &str) -> BatteryError {
    let code = err.code().0;
    let msg = err.message();
    match code {
        E_ACCESSDENIED => BatteryError::PermissionDenied(format!("{context}: {msg}")),
        ERROR_SEM_TIMEOUT | ERROR_TIMEOUT | WSAETIMEDOUT => {
            BatteryError::Timeout(format!("{context}: {msg}"))
        }
        ERROR_DEVICE_NOT_CONNECTED | WSAECONNREFUSED | WSAEHOSTDOWN => {
            BatteryError::NotConnected(format!("{context}: {msg}"))
        }
        _ => BatteryError::Backend(format!("{context} (0x{:08X}): {msg}", code as u32)),
    }
}

fn map_bt_error(err: BluetoothError, address: &str) -> BatteryError {
    match err {
        BluetoothError::RadioNotAvailable
        | BluetoothError::DisabledByPolicy
        | BluetoothError::DisabledByUser => {
            BatteryError::BluetoothOff("Bluetooth radio is disabled or unavailable.".to_string())
        }
        BluetoothError::DeviceNotConnected => {
            BatteryError::NotConnected(format!("Device {address} is not connected."))
        }
        BluetoothError::ConsentRequired => BatteryError::PermissionDenied(
            "Windows denied Bluetooth consent for this application.".to_string(),
        ),
        BluetoothError::NotSupported => BatteryError::Backend(format!(
            "Device {address} does not support the required RFCOMM service."
        )),
        BluetoothError::ResourceInUse => BatteryError::Backend(format!(
            "Bluetooth resource for {address} is currently in use."
        )),
        _ => BatteryError::Backend(format!(
            "Bluetooth RFCOMM service query failed for {address} (code {}).",
            err.0
        )),
    }
}

fn check_bluetooth_radio_on() -> Result<(), BatteryError> {
    let radios = match Radio::GetRadiosAsync() {
        Ok(op) => match op.join() {
            Ok(r) => r,
            Err(e) => {
                if e.code().0 == E_ACCESSDENIED {
                    return Err(BatteryError::PermissionDenied(format!(
                        "Cannot inspect Bluetooth radio state: {}",
                        e.message()
                    )));
                }
                return Ok(());
            }
        },
        Err(_) => return Ok(()),
    };

    let mut bt_total = 0u32;
    let mut bt_on = 0u32;
    let count = radios.Size().unwrap_or(0);
    for i in 0..count {
        let Ok(radio) = radios.GetAt(i) else {
            continue;
        };
        if radio.Kind().ok() == Some(RadioKind::Bluetooth) {
            bt_total += 1;
            if radio.State().ok() == Some(RadioState::On) {
                bt_on += 1;
            }
        }
    }

    if bt_total > 0 && bt_on == 0 {
        return Err(BatteryError::BluetoothOff(
            "Windows Bluetooth radio is turned off.".to_string(),
        ));
    }
    Ok(())
}

fn await_action_timeout(
    action: &IAsyncAction,
    timeout: Duration,
    context: &str,
) -> Result<(), BatteryError> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = action.Status().map_err(|e| map_win_error(e, context))?;
        match status {
            AsyncStatus::Started => {
                if Instant::now() >= deadline {
                    let _ = action.Cancel();
                    return Err(BatteryError::Timeout(format!(
                        "{context} timed out after {:.1}s.",
                        timeout.as_secs_f64()
                    )));
                }
                thread::sleep(Duration::from_millis(20));
            }
            AsyncStatus::Completed => {
                return action.GetResults().map_err(|e| map_win_error(e, context));
            }
            AsyncStatus::Canceled => {
                return Err(BatteryError::Timeout(format!("{context} was canceled.")));
            }
            AsyncStatus::Error => {
                return action.GetResults().map_err(|e| map_win_error(e, context));
            }
            _ => {
                return Err(BatteryError::Backend(format!(
                    "{context}: unexpected async state."
                )));
            }
        }
    }
}

fn await_op_timeout<T: windows::core::RuntimeType>(
    op: &IAsyncOperation<T>,
    timeout: Duration,
    context: &str,
) -> Result<T, BatteryError> {
    let deadline = Instant::now() + timeout;
    loop {
        let status = op.Status().map_err(|e| map_win_error(e, context))?;
        match status {
            AsyncStatus::Started => {
                if Instant::now() >= deadline {
                    let _ = op.Cancel();
                    return Err(BatteryError::Timeout(format!(
                        "{context} timed out after {:.1}s.",
                        timeout.as_secs_f64()
                    )));
                }
                thread::sleep(Duration::from_millis(20));
            }
            AsyncStatus::Completed => {
                return op.GetResults().map_err(|e| map_win_error(e, context));
            }
            AsyncStatus::Canceled => {
                return Err(BatteryError::Timeout(format!("{context} was canceled.")));
            }
            AsyncStatus::Error => {
                return op.GetResults().map_err(|e| map_win_error(e, context));
            }
            _ => {
                return Err(BatteryError::Backend(format!(
                    "{context}: unexpected async state."
                )));
            }
        }
    }
}

pub struct WinRfcommConnection {
    socket: StreamSocket,
    writer: DataWriter,
    reader: DataReader,
}

impl Drop for WinRfcommConnection {
    fn drop(&mut self) {
        let _ = self.socket.Close();
    }
}

impl RfcommConn for WinRfcommConnection {
    fn hello_done(&self) -> bool {
        false
    }

    fn send(&mut self, data: &[u8]) -> Result<(), BatteryError> {
        self.writer
            .WriteBytes(data)
            .map_err(|e| map_win_error(e, "RFCOMM WriteBytes failed"))?;
        let op = self
            .writer
            .StoreAsync()
            .map_err(|e| map_win_error(e, "RFCOMM StoreAsync failed"))?;
        await_op_timeout(&op, CONNECT_TIMEOUT, "RFCOMM send")?;
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, BatteryError> {
        let count = buf.len().min(u32::MAX as usize) as u32;
        let op = self
            .reader
            .LoadAsync(count)
            .map_err(|e| map_win_error(e, "RFCOMM LoadAsync failed"))?;
        let loaded = match await_op_timeout(&op, timeout, "RFCOMM recv") {
            Ok(n) => n as usize,
            Err(BatteryError::Timeout(_)) => return Ok(0),
            Err(e) => return Err(e),
        };
        let to_read = loaded.min(buf.len());
        for slot in buf.iter_mut().take(to_read) {
            *slot = self
                .reader
                .ReadByte()
                .map_err(|e| map_win_error(e, "RFCOMM ReadByte failed"))?;
        }
        Ok(to_read)
    }
}

fn list_paired_devices_winrt() -> Result<Vec<BluetoothDevice>, BatteryError> {
    let selector = WinBluetoothDevice::GetDeviceSelector()
        .map_err(|e| map_win_error(e, "GetDeviceSelector failed"))?;
    let infos = DeviceInformation::FindAllAsyncAqsFilter(&selector)
        .map_err(|e| map_win_error(e, "FindAllAsyncAqsFilter failed"))?
        .join()
        .map_err(|e| map_win_error(e, "Enumerating Bluetooth devices failed"))?;

    let mut devices = Vec::new();
    let count = infos.Size().unwrap_or(0);
    for i in 0..count {
        let Ok(info) = infos.GetAt(i) else {
            continue;
        };
        let Ok(id) = info.Id() else {
            continue;
        };
        let Ok(bdev_op) = WinBluetoothDevice::FromIdAsync(&id) else {
            continue;
        };
        let Ok(bdev) = bdev_op.join() else {
            continue;
        };
        let Ok(mac_int) = bdev.BluetoothAddress() else {
            continue;
        };
        if mac_int == 0 {
            continue;
        }
        let mac = format_mac_u64(mac_int);
        let name = bdev
            .Name()
            .ok()
            .map(|h| String::from_utf16_lossy(&h))
            .filter(|s| !s.is_empty())
            .or_else(|| info.Name().ok().map(|h| String::from_utf16_lossy(&h)))
            .unwrap_or_else(|| "Unknown Bluetooth Device".to_string());
        let connected = bdev.ConnectionStatus().ok() == Some(BluetoothConnectionStatus::Connected);

        devices.push(BluetoothDevice {
            name,
            mac,
            mac_int,
            connected,
            paired: true,
            status: if connected {
                "OK".to_string()
            } else {
                "Disconnected".to_string()
            },
            uuids: Vec::new(),
        });
    }

    Ok(devices)
}

fn list_paired_devices_powershell() -> Result<Vec<BluetoothDevice>, BatteryError> {
    let ps_cmd = "Get-PnpDevice -Class Bluetooth | Where-Object { $_.InstanceId -like \"BTHENUM\\DEV_*\" } | Select-Object FriendlyName, InstanceId, Status | ConvertTo-Json";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", ps_cmd])
        .output()
        .map_err(|e| BatteryError::Backend(format!("PowerShell fallback failed: {e}")))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(BatteryError::Backend(format!(
            "PowerShell Bluetooth query failed: {}",
            stderr.trim()
        )));
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    if stdout.trim().is_empty() {
        return Ok(Vec::new());
    }

    let parsed: Value = serde_json::from_str(&stdout).map_err(|e| {
        BatteryError::Backend(format!("Failed to parse PowerShell device JSON: {e}"))
    })?;
    let items: Vec<Value> = match parsed {
        Value::Array(arr) => arr,
        Value::Object(_) => vec![parsed],
        _ => Vec::new(),
    };

    let mut devices = Vec::new();
    for item in items {
        let name = item
            .get("FriendlyName")
            .and_then(Value::as_str)
            .unwrap_or("Unknown Bluetooth Device")
            .to_string();
        let inst = item.get("InstanceId").and_then(Value::as_str).unwrap_or("");
        let Some(after_dev) = inst.split("DEV_").nth(1) else {
            continue;
        };
        let mac_raw = after_dev.split('\\').next().unwrap_or("");
        if mac_raw.len() != 12 {
            continue;
        }
        let Ok(mac_int) = u64::from_str_radix(mac_raw, 16) else {
            continue;
        };
        let status = item
            .get("Status")
            .and_then(Value::as_str)
            .unwrap_or("Unknown")
            .to_string();
        let connected = status == "OK";
        devices.push(BluetoothDevice {
            name,
            mac: format_mac_u64(mac_int),
            mac_int,
            connected,
            paired: true,
            status,
            uuids: Vec::new(),
        });
    }
    Ok(devices)
}

pub fn list_paired_devices() -> Result<Vec<BluetoothDevice>, BatteryError> {
    check_bluetooth_radio_on()?;
    match list_paired_devices_winrt() {
        Ok(devices) if !devices.is_empty() => Ok(devices),
        Ok(_) => list_paired_devices_powershell(),
        Err(e) if e.is_fatal_for_retry() => Err(e),
        Err(_) => list_paired_devices_powershell(),
    }
}

pub fn open_rfcomm(address: &str) -> Result<WinRfcommConnection, BatteryError> {
    check_bluetooth_radio_on()?;
    let mac = normalize_mac(address);
    let mac_bytes = parse_mac_bytes(&mac).ok_or_else(|| {
        BatteryError::Backend(format!("Invalid Bluetooth MAC address: {address}"))
    })?;
    let mut mac_int = 0u64;
    for b in mac_bytes {
        mac_int = (mac_int << 8) | u64::from(b);
    }

    let device = WinBluetoothDevice::FromBluetoothAddressAsync(mac_int)
        .map_err(|e| map_win_error(e, "FromBluetoothAddressAsync failed"))?
        .join()
        .map_err(|e| map_win_error(e, "Opening Bluetooth device failed"))?;

    let rfcomm_result = device
        .GetRfcommServicesAsync()
        .map_err(|e| map_win_error(e, "GetRfcommServicesAsync failed"))?
        .join()
        .map_err(|e| map_win_error(e, "Querying RFCOMM services failed"))?;

    let bt_err = rfcomm_result.Error().unwrap_or(BluetoothError::OtherError);
    if bt_err != BluetoothError::Success {
        return Err(map_bt_error(bt_err, &mac));
    }

    let services = rfcomm_result
        .Services()
        .map_err(|e| map_win_error(e, "Reading RFCOMM services list failed"))?;

    let mut target_service: Option<RfcommDeviceService> = None;
    let count = services.Size().unwrap_or(0);
    for i in 0..count {
        let Ok(svc) = services.GetAt(i) else {
            continue;
        };
        let Ok(svc_id) = svc.ServiceId() else {
            continue;
        };
        let Ok(id_str) = svc_id.AsString() else {
            continue;
        };
        if String::from_utf16_lossy(&id_str).eq_ignore_ascii_case(OPPO_RFCOMM_UUID_WIN) {
            target_service = Some(svc);
            break;
        }
    }

    let service = target_service.ok_or_else(|| {
        BatteryError::Backend(format!(
            "HeyMelody/OPO RFCOMM service ({OPPO_RFCOMM_UUID_WIN}) not found on {mac}."
        ))
    })?;

    let host_name = service
        .ConnectionHostName()
        .map_err(|e| map_win_error(e, "ConnectionHostName failed"))?;
    let service_name = service
        .ConnectionServiceName()
        .map_err(|e| map_win_error(e, "ConnectionServiceName failed"))?;

    let socket = StreamSocket::new().map_err(|e| map_win_error(e, "StreamSocket::new failed"))?;
    let connect_action = socket
        .ConnectAsync(&host_name, &service_name)
        .map_err(|e| map_win_error(e, "StreamSocket::ConnectAsync failed"))?;
    await_action_timeout(&connect_action, CONNECT_TIMEOUT, "RFCOMM connect")?;

    let output_stream = socket
        .OutputStream()
        .map_err(|e| map_win_error(e, "OutputStream failed"))?;
    let input_stream = socket
        .InputStream()
        .map_err(|e| map_win_error(e, "InputStream failed"))?;
    let writer = DataWriter::CreateDataWriter(&output_stream)
        .map_err(|e| map_win_error(e, "CreateDataWriter failed"))?;
    let reader = DataReader::CreateDataReader(&input_stream)
        .map_err(|e| map_win_error(e, "CreateDataReader failed"))?;
    reader
        .SetInputStreamOptions(InputStreamOptions::Partial)
        .map_err(|e| map_win_error(e, "SetInputStreamOptions failed"))?;

    Ok(WinRfcommConnection {
        socket,
        writer,
        reader,
    })
}

pub fn system_battery(address: &str) -> Option<u8> {
    let mac_clean = normalize_mac(address).replace(':', "");
    let ps_cmd = format!(
        "Get-PnpDevice -InstanceId \"BTHENUM\\*\" | Where-Object {{ $_.InstanceId -like \"*{mac_clean}*\" }} | ForEach-Object {{ Get-PnpDeviceProperty -InstanceId $_.InstanceId -KeyName \"{WINDOWS_BATTERY_PKEY}\" -ErrorAction SilentlyContinue }} | Where-Object {{ $_.Data -ne $null }} | Select-Object -ExpandProperty Data -First 1"
    );
    let output = Command::new("powershell")
        .args(["-NoProfile", "-Command", &ps_cmd])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let pct: u8 = text.trim().parse().ok()?;
    (pct <= 100).then_some(pct)
}
