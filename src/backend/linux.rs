//! Linux Bluetooth backend using BlueZ (`busctl`), `sdptool`, and RFCOMM sockets (`libc`).

use crate::backend::RfcommConn;
use crate::model::{BatteryError, BluetoothDevice, normalize_mac, parse_mac_bytes};
use crate::protocol::{OPPO_RFCOMM_UUID, PACKET_HELLO, is_hello_reply, split_opo_frames};
use regex::Regex;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Read};
use std::mem;
use std::os::unix::io::RawFd;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::{Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

const AF_BLUETOOTH: libc::c_int = 31;
const BTPROTO_RFCOMM: libc::c_int = 3;
const RFCOMM_TIMEOUT: Duration = Duration::from_secs(5);
const BUSCTL_TIMEOUT: Duration = Duration::from_secs(10);
const SDPTOOL_TIMEOUT: Duration = Duration::from_secs(15);

#[repr(C)]
#[derive(Clone, Copy)]
struct SockAddrRc {
    rc_family: libc::sa_family_t,
    rc_bdaddr: [u8; 6],
    rc_channel: u8,
}

static LAST_BATTERY_MAP: OnceLock<Mutex<HashMap<String, Option<u8>>>> = OnceLock::new();

fn battery_cache() -> &'static Mutex<HashMap<String, Option<u8>>> {
    LAST_BATTERY_MAP.get_or_init(|| Mutex::new(HashMap::new()))
}

fn channel_cache_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".cache")
            .join("earbud-battery")
            .join("channels.json"),
    )
}

fn prop<'a>(iface: &'a serde_json::Map<String, Value>, key: &str) -> Option<&'a Value> {
    iface.get(key).and_then(|v| v.get("data"))
}

fn run_command_with_timeout(
    mut cmd: Command,
    timeout: Duration,
    tool_name: &str,
) -> Result<(bool, String, String), BatteryError> {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| match e.kind() {
            io::ErrorKind::NotFound => {
                BatteryError::Backend(format!("Required command '{tool_name}' was not found."))
            }
            io::ErrorKind::PermissionDenied => {
                BatteryError::PermissionDenied(format!("Cannot execute '{tool_name}': {e}"))
            }
            _ => BatteryError::Backend(format!("Failed to run '{tool_name}': {e}")),
        })?;

    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut pipe) = stdout_pipe {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });
    let stderr_handle = thread::spawn(move || {
        let mut buf = String::new();
        if let Some(ref mut pipe) = stderr_pipe {
            let _ = pipe.read_to_string(&mut buf);
        }
        buf
    });

    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(BatteryError::Timeout(format!(
                        "'{tool_name}' did not finish within {}s.",
                        timeout.as_secs()
                    )));
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                return Err(BatteryError::Backend(format!(
                    "Failed waiting for '{tool_name}': {e}"
                )));
            }
        }
    };

    let stdout = stdout_handle.join().unwrap_or_default();
    let stderr = stderr_handle.join().unwrap_or_default();
    Ok((status.success(), stdout, stderr))
}

fn get_managed_objects() -> Result<serde_json::Map<String, Value>, BatteryError> {
    let mut cmd = Command::new("busctl");
    cmd.args([
        "--system",
        "--json=short",
        "call",
        "org.bluez",
        "/",
        "org.freedesktop.DBus.ObjectManager",
        "GetManagedObjects",
    ]);

    let (ok, stdout, stderr) = run_command_with_timeout(cmd, BUSCTL_TIMEOUT, "busctl")?;
    if !ok {
        let err_lower = stderr.to_ascii_lowercase();
        if err_lower.contains("accessdenied")
            || err_lower.contains("permission denied")
            || err_lower.contains("not permitted")
        {
            return Err(BatteryError::PermissionDenied(format!(
                "D-Bus denied access to BlueZ: {}",
                stderr.trim()
            )));
        }
        if err_lower.contains("serviceunknown")
            || err_lower.contains("namehasnoowner")
            || err_lower.contains("org.bluez")
        {
            return Err(BatteryError::BluetoothOff(format!(
                "BlueZ service (org.bluez) is unavailable: {}",
                stderr.trim()
            )));
        }
        return Err(BatteryError::Backend(format!(
            "busctl failed querying BlueZ: {}",
            stderr.trim()
        )));
    }

    let payload: Value = serde_json::from_str(&stdout).map_err(|e| {
        BatteryError::Backend(format!("Failed to parse busctl JSON from BlueZ: {e}"))
    })?;
    let map = payload
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|arr| arr.first())
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    Ok(map)
}

pub fn list_paired_devices() -> Result<Vec<BluetoothDevice>, BatteryError> {
    let objects = get_managed_objects()?;
    let mut adapters_total = 0usize;
    let mut adapters_powered = 0usize;
    let mut devices = Vec::new();
    let mut battery_map = HashMap::new();

    for ifaces_val in objects.values() {
        let Some(ifaces) = ifaces_val.as_object() else {
            continue;
        };

        if let Some(adapter) = ifaces.get("org.bluez.Adapter1").and_then(Value::as_object) {
            adapters_total += 1;
            if prop(adapter, "Powered")
                .and_then(Value::as_bool)
                .unwrap_or(false)
            {
                adapters_powered += 1;
            }
        }

        let Some(dev) = ifaces.get("org.bluez.Device1").and_then(Value::as_object) else {
            continue;
        };

        let Some(addr_str) = prop(dev, "Address").and_then(Value::as_str) else {
            continue;
        };
        let mac = normalize_mac(addr_str);

        let pct = ifaces
            .get("org.bluez.Battery1")
            .and_then(Value::as_object)
            .and_then(|bat| prop(bat, "Percentage"))
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|&n| n <= 100);
        battery_map.insert(mac.clone(), pct);

        let paired = prop(dev, "Paired")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if !paired {
            continue;
        }

        let alias = prop(dev, "Alias")
            .and_then(Value::as_str)
            .or_else(|| prop(dev, "Name").and_then(Value::as_str))
            .unwrap_or("Unknown Bluetooth Device");
        let connected = prop(dev, "Connected")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let uuids = prop(dev, "UUIDs")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(|u| u.to_ascii_lowercase())
                    .collect()
            })
            .unwrap_or_default();

        let mac_int = u64::from_str_radix(&mac.replace(':', ""), 16).unwrap_or(0);
        devices.push(BluetoothDevice {
            name: alias.to_string(),
            mac,
            mac_int,
            connected,
            paired,
            status: if connected {
                "OK".to_string()
            } else {
                "Disconnected".to_string()
            },
            uuids,
        });
    }

    if let Ok(mut guard) = battery_cache().lock() {
        *guard = battery_map;
    }

    if adapters_total == 0 {
        return Err(BatteryError::BluetoothOff(
            "No Bluetooth adapter found in BlueZ.".to_string(),
        ));
    }
    if adapters_powered == 0 {
        return Err(BatteryError::BluetoothOff(
            "Bluetooth adapter is powered off.".to_string(),
        ));
    }

    Ok(devices)
}

pub fn system_battery(address: &str) -> Option<u8> {
    let mac = normalize_mac(address);
    if let Ok(guard) = battery_cache().lock()
        && let Some(Some(pct)) = guard.get(&mac)
    {
        return Some(*pct);
    }

    let objects = get_managed_objects().ok()?;
    for ifaces_val in objects.values() {
        let ifaces = ifaces_val.as_object()?;
        let Some(dev) = ifaces.get("org.bluez.Device1").and_then(Value::as_object) else {
            continue;
        };
        let dev_addr = prop(dev, "Address")
            .and_then(Value::as_str)
            .map(normalize_mac)
            .unwrap_or_default();
        if dev_addr != mac {
            continue;
        }
        return ifaces
            .get("org.bluez.Battery1")
            .and_then(Value::as_object)
            .and_then(|bat| prop(bat, "Percentage"))
            .and_then(Value::as_u64)
            .and_then(|n| u8::try_from(n).ok())
            .filter(|&n| n <= 100);
    }
    None
}

// =============================================================================
// CHANNEL CACHE & SDP DISCOVERY
// =============================================================================

fn load_channel_cache() -> HashMap<String, u8> {
    let Some(path) = channel_cache_path() else {
        return HashMap::new();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return HashMap::new();
    };
    let Ok(map) = serde_json::from_str::<HashMap<String, Value>>(&raw) else {
        return HashMap::new();
    };
    map.into_iter()
        .filter_map(|(k, v)| {
            let ch = v.as_u64().and_then(|n| u8::try_from(n).ok())?;
            if (1..=30).contains(&ch) {
                Some((normalize_mac(&k), ch))
            } else {
                None
            }
        })
        .collect()
}

fn save_channel_cache(cache: &HashMap<String, u8>) {
    let Some(path) = channel_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let sorted: std::collections::BTreeMap<&String, &u8> = cache.iter().collect();
    if let Ok(mut json) = serde_json::to_string_pretty(&sorted) {
        json.push('\n');
        let _ = fs::write(path, json);
    }
}

fn cache_channel(mac: &str, channel: u8) {
    let mut cache = load_channel_cache();
    cache.insert(normalize_mac(mac), channel);
    save_channel_cache(&cache);
}

fn discard_cached_channel(mac: &str) {
    let mut cache = load_channel_cache();
    if cache.remove(&normalize_mac(mac)).is_some() {
        save_channel_cache(&cache);
    }
}

fn discover_channel_sdptool(mac: &str) -> Option<u8> {
    let mut cmd = Command::new("sdptool");
    cmd.args(["records", mac]);
    let (ok, stdout, _) = run_command_with_timeout(cmd, SDPTOOL_TIMEOUT, "sdptool").ok()?;
    if !ok {
        return None;
    }

    let block_sep = Regex::new(r"\n\s*\n").ok()?;
    let rfcomm_re = Regex::new(r#"(?i)"RFCOMM"[^\n]*\n\s*Channel:\s*(\d+)"#).ok()?;
    let fallback_re = Regex::new(r"(?i)\bChannel:\s*(\d+)").ok()?;

    for block in block_sep.split(&stdout) {
        if !block.to_ascii_lowercase().contains(OPPO_RFCOMM_UUID) {
            continue;
        }
        let caps = rfcomm_re
            .captures(block)
            .or_else(|| fallback_re.captures(block));
        if let Some(c) = caps
            && let Ok(ch) = c[1].parse::<u8>()
            && (1..=30).contains(&ch)
        {
            return Some(ch);
        }
    }
    None
}

// =============================================================================
// RFCOMM SOCKET CONNECTION (libc)
// =============================================================================

fn map_errno(errno: libc::c_int, context: &str) -> BatteryError {
    let os_err = io::Error::from_raw_os_error(errno);
    match errno {
        libc::EACCES | libc::EPERM => {
            BatteryError::PermissionDenied(format!("{context}: {os_err}"))
        }
        libc::ETIMEDOUT => BatteryError::Timeout(format!("{context}: {os_err}")),
        libc::ENETDOWN => {
            BatteryError::BluetoothOff(format!("{context}: Bluetooth interface is down ({os_err})"))
        }
        libc::EHOSTDOWN
        | libc::ENOTCONN
        | libc::ECONNREFUSED
        | libc::ECONNRESET
        | libc::ENETUNREACH
        | libc::EHOSTUNREACH => BatteryError::NotConnected(format!("{context}: {os_err}")),
        _ => BatteryError::Backend(format!("{context}: {os_err}")),
    }
}

fn poll_fd(fd: RawFd, events: libc::c_short, timeout: Duration) -> Result<bool, BatteryError> {
    let timeout_ms = timeout.as_millis().min(libc::c_int::MAX as u128) as libc::c_int;
    let mut pfd = libc::pollfd {
        fd,
        events,
        revents: 0,
    };
    loop {
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc < 0 {
            let err = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if err == libc::EINTR {
                continue;
            }
            return Err(map_errno(err, "RFCOMM poll failed"));
        }
        return Ok(rc > 0);
    }
}

pub struct LinuxRfcommConnection {
    fd: RawFd,
    hello_done: bool,
}

impl Drop for LinuxRfcommConnection {
    fn drop(&mut self) {
        if self.fd >= 0 {
            unsafe {
                libc::close(self.fd);
            }
            self.fd = -1;
        }
    }
}

impl RfcommConn for LinuxRfcommConnection {
    fn hello_done(&self) -> bool {
        self.hello_done
    }

    fn send(&mut self, data: &[u8]) -> Result<(), BatteryError> {
        let mut written = 0usize;
        let deadline = Instant::now() + RFCOMM_TIMEOUT;
        while written < data.len() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(BatteryError::Timeout("RFCOMM send timed out.".to_string()));
            }
            if !poll_fd(self.fd, libc::POLLOUT, remaining)? {
                return Err(BatteryError::Timeout("RFCOMM send timed out.".to_string()));
            }
            let rc = unsafe {
                libc::send(
                    self.fd,
                    data[written..].as_ptr().cast::<libc::c_void>(),
                    data.len() - written,
                    libc::MSG_NOSIGNAL,
                )
            };
            if rc < 0 {
                let err = io::Error::last_os_error()
                    .raw_os_error()
                    .unwrap_or(libc::EIO);
                if err == libc::EINTR || err == libc::EAGAIN || err == libc::EWOULDBLOCK {
                    continue;
                }
                return Err(map_errno(err, "RFCOMM send failed"));
            }
            if rc == 0 {
                return Err(BatteryError::NotConnected(
                    "RFCOMM connection closed during send.".to_string(),
                ));
            }
            written += rc as usize;
        }
        Ok(())
    }

    fn recv(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, BatteryError> {
        if !poll_fd(self.fd, libc::POLLIN, timeout)? {
            return Ok(0);
        }
        let rc = unsafe {
            libc::recv(
                self.fd,
                buf.as_mut_ptr().cast::<libc::c_void>(),
                buf.len(),
                0,
            )
        };
        if rc < 0 {
            let err = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            if err == libc::EAGAIN || err == libc::EWOULDBLOCK || err == libc::EINTR {
                return Ok(0);
            }
            return Err(map_errno(err, "RFCOMM recv failed"));
        }
        Ok(rc as usize)
    }
}

fn connect_rfcomm_fd(mac_bytes: [u8; 6], channel: u8) -> Result<RawFd, BatteryError> {
    let fd = unsafe { libc::socket(AF_BLUETOOTH, libc::SOCK_STREAM, BTPROTO_RFCOMM) };
    if fd < 0 {
        let err = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        return Err(map_errno(err, "Failed to create Bluetooth RFCOMM socket"));
    }

    // Wrap immediately so any early error closes the descriptor cleanly.
    let guard = LinuxRfcommConnection {
        fd,
        hello_done: false,
    };

    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL, 0) };
    if flags >= 0 {
        unsafe {
            libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK);
        }
    }

    // Linux Bluetooth bdaddr_t is little-endian (reversed from display order).
    let mut bdaddr = mac_bytes;
    bdaddr.reverse();
    let addr = SockAddrRc {
        rc_family: AF_BLUETOOTH as libc::sa_family_t,
        rc_bdaddr: bdaddr,
        rc_channel: channel,
    };

    let rc = unsafe {
        libc::connect(
            fd,
            (&addr as *const SockAddrRc).cast::<libc::sockaddr>(),
            mem::size_of::<SockAddrRc>() as libc::socklen_t,
        )
    };
    if rc < 0 {
        let err = io::Error::last_os_error()
            .raw_os_error()
            .unwrap_or(libc::EIO);
        if err != libc::EINPROGRESS {
            return Err(map_errno(
                err,
                &format!("RFCOMM connect failed on channel {channel}"),
            ));
        }
        if !poll_fd(fd, libc::POLLOUT, RFCOMM_TIMEOUT)? {
            return Err(BatteryError::Timeout(format!(
                "RFCOMM connect timed out on channel {channel}."
            )));
        }
        let mut so_err: libc::c_int = 0;
        let mut opt_len = mem::size_of::<libc::c_int>() as libc::socklen_t;
        let gso = unsafe {
            libc::getsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_ERROR,
                (&mut so_err as *mut libc::c_int).cast::<libc::c_void>(),
                &mut opt_len,
            )
        };
        if gso < 0 {
            let e = io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(libc::EIO);
            return Err(map_errno(e, "RFCOMM getsockopt(SO_ERROR) failed"));
        }
        if so_err != 0 {
            return Err(map_errno(
                so_err,
                &format!("RFCOMM connect failed on channel {channel}"),
            ));
        }
    }

    let raw_fd = guard.fd;
    mem::forget(guard);
    Ok(raw_fd)
}

fn try_connect_and_hello(
    mac_bytes: [u8; 6],
    channel: u8,
    verify_hello: bool,
    hello_timeout: Duration,
) -> Result<LinuxRfcommConnection, BatteryError> {
    let fd = connect_rfcomm_fd(mac_bytes, channel)?;
    let mut conn = LinuxRfcommConnection {
        fd,
        hello_done: false,
    };

    if verify_hello {
        conn.send(PACKET_HELLO)?;
        let deadline = Instant::now() + hello_timeout;
        let mut buf = Vec::new();
        let mut chunk = [0u8; 1024];
        while Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let slice = remaining
                .min(Duration::from_millis(600))
                .max(Duration::from_millis(100));
            let n = conn.recv(&mut chunk, slice)?;
            if n == 0 {
                continue;
            }
            buf.extend_from_slice(&chunk[..n]);
            for frame in split_opo_frames(&mut buf) {
                if is_hello_reply(&frame) {
                    conn.hello_done = true;
                    return Ok(conn);
                }
            }
        }
        return Err(BatteryError::Timeout(format!(
            "No HELLO reply on RFCOMM channel {channel}."
        )));
    }

    Ok(conn)
}

pub fn open_rfcomm(
    address: &str,
    channel: Option<u8>,
) -> Result<LinuxRfcommConnection, BatteryError> {
    let mac = normalize_mac(address);
    let mac_bytes = parse_mac_bytes(&mac).ok_or_else(|| {
        BatteryError::Backend(format!("Invalid Bluetooth MAC address: {address}"))
    })?;

    // 1. Explicit --channel N
    if let Some(ch) = channel {
        let conn = try_connect_and_hello(mac_bytes, ch, false, Duration::from_secs(2))?;
        cache_channel(&mac, ch);
        return Ok(conn);
    }

    let mut tried = HashSet::new();
    let mut last_err: Option<BatteryError> = None;

    let mut record_err = |err: BatteryError| -> Result<(), BatteryError> {
        if matches!(
            err,
            BatteryError::PermissionDenied(_) | BatteryError::BluetoothOff(_)
        ) {
            return Err(err);
        }
        // Fail fast when the peer host itself is unreachable/down instead of
        // probing all 30 RFCOMM channels against the same offline device.
        if let BatteryError::NotConnected(ref msg) = err {
            let lower = msg.to_ascii_lowercase();
            if lower.contains("host is down")
                || lower.contains("no route to host")
                || lower.contains("network is unreachable")
            {
                return Err(err);
            }
        }
        last_err = Some(err);
        Ok(())
    };

    // 2. Cached channel
    if let Some(cached) = load_channel_cache().get(&mac).copied() {
        tried.insert(cached);
        match try_connect_and_hello(mac_bytes, cached, true, Duration::from_millis(2000)) {
            Ok(conn) => return Ok(conn),
            Err(e) => {
                // Keep the cached channel if the peer merely hadn't finished
                // releasing the previous RFCOMM session yet (EBUSY).
                let is_busy = matches!(e, BatteryError::Backend(ref msg) if msg.to_ascii_lowercase().contains("resource busy"));
                if is_busy {
                    return Err(e);
                }
                record_err(e)?;
                discard_cached_channel(&mac);
            }
        }
    }

    // 3. sdptool records <MAC>
    if let Some(sdp_ch) = discover_channel_sdptool(&mac)
        && tried.insert(sdp_ch)
    {
        match try_connect_and_hello(mac_bytes, sdp_ch, true, Duration::from_millis(2000)) {
            Ok(conn) => {
                cache_channel(&mac, sdp_ch);
                return Ok(conn);
            }
            Err(e) => record_err(e)?,
        }
    }

    // 4. Probe channels 1..=30
    for ch in 1..=30u8 {
        if !tried.insert(ch) {
            continue;
        }
        match try_connect_and_hello(mac_bytes, ch, true, Duration::from_millis(1200)) {
            Ok(conn) => {
                cache_channel(&mac, ch);
                return Ok(conn);
            }
            Err(e) => record_err(e)?,
        }
    }

    Err(last_err.unwrap_or_else(|| {
        BatteryError::NotConnected(format!(
            "Could not connect to HeyMelody/OPO RFCOMM service on {mac}."
        ))
    }))
}
