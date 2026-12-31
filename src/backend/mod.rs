//! Platform-specific Bluetooth backend dispatch.

use crate::model::{BatteryError, BluetoothDevice};
use std::time::Duration;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub const PLATFORM_NAME: &str = "Linux";
#[cfg(target_os = "windows")]
pub const PLATFORM_NAME: &str = "Windows";
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
pub const PLATFORM_NAME: &str = "Unsupported";

/// Active RFCOMM connection abstraction implemented by each OS backend.
pub trait RfcommConn {
    fn hello_done(&self) -> bool;
    fn send(&mut self, data: &[u8]) -> Result<(), BatteryError>;
    fn recv(&mut self, buf: &mut [u8], timeout: Duration) -> Result<usize, BatteryError>;
}

/// Enumerate paired Bluetooth devices from the OS Bluetooth stack.
pub fn list_paired_devices() -> Result<Vec<BluetoothDevice>, BatteryError> {
    #[cfg(target_os = "linux")]
    {
        linux::list_paired_devices()
    }
    #[cfg(target_os = "windows")]
    {
        windows::list_paired_devices()
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        Err(BatteryError::Backend(format!(
            "Unsupported platform: {}",
            std::env::consts::OS
        )))
    }
}

/// Open an RFCOMM connection to the earbud's HeyMelody/OPO service.
pub fn open_rfcomm(
    address: &str,
    channel: Option<u8>,
) -> Result<Box<dyn RfcommConn>, BatteryError> {
    #[cfg(target_os = "linux")]
    {
        linux::open_rfcomm(address, channel).map(|c| Box::new(c) as Box<dyn RfcommConn>)
    }
    #[cfg(target_os = "windows")]
    {
        let _ = channel;
        windows::open_rfcomm(address).map(|c| Box::new(c) as Box<dyn RfcommConn>)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = (address, channel);
        Err(BatteryError::Backend(format!(
            "Unsupported platform: {}",
            std::env::consts::OS
        )))
    }
}

/// Retrieve OS-reported overall Bluetooth battery percentage (if available).
pub fn system_battery(address: &str) -> Option<u8> {
    #[cfg(target_os = "linux")]
    {
        linux::system_battery(address)
    }
    #[cfg(target_os = "windows")]
    {
        windows::system_battery(address)
    }
    #[cfg(not(any(target_os = "linux", target_os = "windows")))]
    {
        let _ = address;
        None
    }
}
