//! Bluetooth Earbuds Battery Monitor CLI (Rust port of `earbud_battery.py`).

mod backend;
mod display;
mod model;
mod protocol;

use clap::Parser;
use model::{
    BatteryError, BatteryProtocol, BatteryReport, BluetoothDevice, is_battery_data_valid,
    select_target_device,
};
use protocol::{
    PACKET_BATTERY_QUERY, PACKET_HELLO, PACKET_REGISTER, ParsedBattery, parse_opo_battery_payload,
    split_opo_frames,
};
use std::io::{self, Write};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Parser)]
#[command(
    name = "earbud",
    about = "Query battery percentages for Bluetooth earbuds (Left, Right, Case).",
    version
)]
struct Args {
    /// Target specific Bluetooth MAC address (e.g., 8C:64:A2:46:B0:9F).
    #[arg(short = 'a', long = "address")]
    address: Option<String>,

    /// RFCOMM channel number (Linux only; overrides cache/sdptool/probing).
    #[arg(short = 'c', long = "channel", value_parser = clap::value_parser!(u8).range(1..=30))]
    channel: Option<u8>,

    /// Continuously monitor and refresh battery percentage.
    #[arg(short = 'w', long = "watch")]
    watch: bool,

    /// Refresh interval in seconds for --watch mode.
    #[arg(short = 'i', long = "interval", default_value_t = 5)]
    interval: u64,

    /// Maximum retry attempts if connection or battery query fails.
    #[arg(short = 'r', long = "retries", default_value_t = 10)]
    retries: usize,

    /// Delay in seconds between retry attempts.
    #[arg(long = "retry-delay", default_value_t = 1.0)]
    retry_delay: f64,

    /// Output raw JSON format.
    #[arg(short = 'j', long = "json")]
    json: bool,

    /// List all paired Bluetooth devices and exit.
    #[arg(short = 'l', long = "list")]
    list: bool,
}

fn query_heymelody_battery(
    address: &str,
    channel: Option<u8>,
) -> Result<Option<ParsedBattery>, BatteryError> {
    let mut conn = backend::open_rfcomm(address, channel)?;

    // 1. HELLO handshake (skip if Linux backend already verified it on this socket).
    if !conn.hello_done() {
        conn.send(PACKET_HELLO)?;
        thread::sleep(Duration::from_millis(400));
    }

    // 2. REGISTER authentication.
    conn.send(PACKET_REGISTER)?;
    thread::sleep(Duration::from_millis(400));

    // 3. BATTERY QUERY.
    conn.send(PACKET_BATTERY_QUERY)?;

    // Buffer incoming stream and split complete frames by protocol length field.
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 1024];
    let deadline = Instant::now() + Duration::from_secs(8);
    for _ in 0..10 {
        if Instant::now() >= deadline {
            break;
        }
        let n = conn.recv(&mut chunk, Duration::from_millis(800))?;
        if n > 0 {
            buffer.extend_from_slice(&chunk[..n]);
            for frame in split_opo_frames(&mut buffer) {
                let parsed = parse_opo_battery_payload(&frame);
                if !parsed.is_empty() {
                    return Ok(Some(parsed));
                }
            }
        }
        thread::sleep(Duration::from_millis(200));
    }

    Ok(None)
}

fn fetch_device_battery(
    device: &BluetoothDevice,
    channel: Option<u8>,
) -> (BatteryReport, Option<BatteryError>) {
    let mut report = BatteryReport::empty_for(device);
    let mut rfcomm_err = None;

    match query_heymelody_battery(&device.mac, channel) {
        Ok(Some(parsed)) => {
            report.protocol = BatteryProtocol::HeyMelody;
            report.left = parsed.left;
            report.right = parsed.right;
            report.case = parsed.case;
        }
        Ok(None) => {
            rfcomm_err = Some(BatteryError::Timeout(format!(
                "No battery response received from {}.",
                device.name
            )));
        }
        Err(e) => {
            rfcomm_err = Some(e);
        }
    }

    // Query OS Bluetooth battery fallback.
    report.system_battery = backend::system_battery(&device.mac);

    (report, rfcomm_err)
}

fn log_retry(json: bool, msg: &str) {
    if json {
        let _ = writeln!(io::stderr(), "{msg}");
        let _ = io::stderr().flush();
    } else {
        let _ = writeln!(io::stdout(), "{msg}");
        let _ = io::stdout().flush();
    }
}

fn print_error_json(err: &BatteryError, last_data: Option<&BatteryReport>) {
    if let Some(data) = last_data {
        println!("{}", serde_json::to_string_pretty(data).unwrap());
    } else {
        let payload = serde_json::json!({ "error": err.to_string() });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap());
    }
}

fn clear_screen_if_windows() {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("cmd")
            .args(["/C", "cls"])
            .status();
    }
}

fn run_list() -> Result<(), BatteryError> {
    let devices = backend::list_paired_devices()?;
    print!("{}", display::format_device_list(&devices));
    Ok(())
}

fn run_single(args: &Args) -> ExitCode {
    let max_retries = args.retries.max(1);
    let retry_delay = Duration::from_secs_f64(args.retry_delay.max(0.1));

    let mut last_data: Option<BatteryReport> = None;
    let mut last_err = BatteryError::Backend("No battery readings returned.".to_string());

    for attempt in 1..=max_retries {
        if max_retries > 1 {
            log_retry(
                args.json,
                &format!("[*] Querying battery status (attempt {attempt}/{max_retries})..."),
            );
        }

        let devices = match backend::list_paired_devices() {
            Ok(d) => d,
            Err(e) => {
                let fatal = e.is_fatal_for_retry();
                last_err = e;
                if fatal {
                    break;
                }
                if attempt < max_retries {
                    log_retry(
                        args.json,
                        &format!(
                            "    [-] {last_err} Retrying in {:.1}s...",
                            retry_delay.as_secs_f64()
                        ),
                    );
                    thread::sleep(retry_delay);
                }
                continue;
            }
        };

        if devices.is_empty() {
            last_err = BatteryError::NotPaired("No paired Bluetooth audio devices found.".into());
            if attempt < max_retries {
                log_retry(
                    args.json,
                    &format!(
                        "    [-] {last_err} Retrying in {:.1}s...",
                        retry_delay.as_secs_f64()
                    ),
                );
                thread::sleep(retry_delay);
            }
            continue;
        }

        let Some(target_dev) = select_target_device(&devices, args.address.as_deref()) else {
            last_err = if let Some(addr) = args.address.as_deref() {
                BatteryError::NotPaired(format!(
                    "Device with MAC address '{addr}' not found in paired devices."
                ))
            } else {
                BatteryError::NotPaired("No suitable paired Bluetooth device found.".into())
            };
            if attempt < max_retries {
                log_retry(
                    args.json,
                    &format!(
                        "    [-] {last_err} Retrying in {:.1}s...",
                        retry_delay.as_secs_f64()
                    ),
                );
                thread::sleep(retry_delay);
            }
            continue;
        };

        let (data, rfcomm_err) = fetch_device_battery(target_dev, args.channel);
        let is_final = attempt == max_retries;
        let valid = is_battery_data_valid(&data, is_final);
        last_data = Some(data);

        if valid {
            let report = last_data.as_ref().unwrap();
            if args.json {
                println!("{}", serde_json::to_string_pretty(report).unwrap());
            } else {
                print!(
                    "{}",
                    display::format_battery_report(report, backend::PLATFORM_NAME)
                );
            }
            return ExitCode::SUCCESS;
        }

        last_err = if let Some(err) = rfcomm_err {
            if !target_dev.connected
                && !matches!(
                    err,
                    BatteryError::PermissionDenied(_) | BatteryError::BluetoothOff(_)
                )
            {
                BatteryError::NotConnected(format!(
                    "{} ({}) is paired but not connected.",
                    target_dev.name, target_dev.mac
                ))
            } else {
                err
            }
        } else {
            BatteryError::Backend(format!(
                "No battery readings returned by {}.",
                target_dev.name
            ))
        };

        if last_err.is_fatal_for_retry() {
            break;
        }

        if attempt < max_retries {
            log_retry(
                args.json,
                &format!(
                    "    [-] {last_err} Retrying in {:.1}s...",
                    retry_delay.as_secs_f64()
                ),
            );
            thread::sleep(retry_delay);
        }
    }

    if args.json {
        print_error_json(&last_err, last_data.as_ref());
    } else {
        if let Some(ref data) = last_data {
            print!(
                "{}",
                display::format_battery_report(data, backend::PLATFORM_NAME)
            );
        }
        println!("[!] Failed to retrieve battery information after {max_retries} attempts.");
        println!("    Reason: {last_err}");
        println!("    Tips:");
        println!("    1. {}", last_err.tip());
        if cfg!(target_os = "windows") {
            println!(
                "    2. Check that the earbuds are connected in Windows Settings -> Bluetooth."
            );
        } else {
            println!("    2. Check that the earbuds are connected in Settings -> Bluetooth.");
        }
    }
    ExitCode::FAILURE
}

fn run_watch(args: &Args) -> ExitCode {
    let running = Arc::new(AtomicBool::new(true));
    let r = Arc::clone(&running);
    let _ = ctrlc::set_handler(move || {
        r.store(false, Ordering::SeqCst);
    });

    let max_retries = args.retries.max(1);
    let retry_delay = Duration::from_secs_f64(args.retry_delay.max(0.1));
    let interval = Duration::from_secs(args.interval.max(1));

    let mut target_dev: Option<BluetoothDevice> = None;
    let mut last_err: Option<BatteryError> = None;

    for attempt in 1..=max_retries {
        if !running.load(Ordering::SeqCst) {
            println!("\nMonitoring stopped.");
            return ExitCode::SUCCESS;
        }
        match backend::list_paired_devices() {
            Ok(devices) => {
                if let Some(dev) = select_target_device(&devices, args.address.as_deref()) {
                    target_dev = Some(dev.clone());
                    break;
                }
                last_err = Some(if let Some(addr) = args.address.as_deref() {
                    BatteryError::NotPaired(format!(
                        "Device with MAC address '{addr}' not found in paired devices."
                    ))
                } else {
                    BatteryError::NotPaired("No paired Bluetooth audio devices found.".into())
                });
            }
            Err(e) => {
                let fatal = e.is_fatal_for_retry();
                last_err = Some(e);
                if fatal {
                    break;
                }
            }
        }
        if !args.json {
            println!("[*] Locating Bluetooth device (attempt {attempt}/{max_retries})...");
        }
        thread::sleep(retry_delay);
    }

    let Some(target) = target_dev else {
        let err = last_err.unwrap_or_else(|| {
            BatteryError::NotPaired("Could not find target Bluetooth device.".into())
        });
        eprintln!("[!] {err}");
        eprintln!("    Tip: {}", err.tip());
        return ExitCode::FAILURE;
    };

    if !args.json {
        println!(
            "[*] Starting live monitor for {} (Press Ctrl+C to stop)...",
            target.name
        );
    }

    while running.load(Ordering::SeqCst) {
        let (data, _) = fetch_device_battery(&target, args.channel);
        if args.json {
            println!("{}", serde_json::to_string(&data).unwrap());
        } else {
            clear_screen_if_windows();
            print!(
                "{}",
                display::format_battery_report(&data, backend::PLATFORM_NAME)
            );
            println!(
                "Refreshing every {}s. Press Ctrl+C to exit.",
                interval.as_secs()
            );
        }

        let wake = Instant::now() + interval;
        while running.load(Ordering::SeqCst) && Instant::now() < wake {
            thread::sleep(Duration::from_millis(100));
        }
    }

    println!("\nMonitoring stopped.");
    ExitCode::SUCCESS
}

fn main() -> ExitCode {
    let args = Args::parse();

    if args.list {
        return match run_list() {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("[!] {e}");
                eprintln!("    Tip: {}", e.tip());
                ExitCode::FAILURE
            }
        };
    }

    if args.watch {
        run_watch(&args)
    } else {
        run_single(&args)
    }
}
