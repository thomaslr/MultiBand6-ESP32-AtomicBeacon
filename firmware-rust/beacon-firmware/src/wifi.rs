// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! Wi-Fi Station and SoftAP Provisioning Management.
//!
//! Features learned from plant-esp32:
//! 1. Station Mode with full-channel RSSI-sorted mesh scan (`CompleteScan(Signal)`), TX-power stepping,
//!    and indefinite progressive backoff (`5s -> 10s -> 20s -> 30s`) with full radio cycling.
//! 2. Max TX power boost (78 = ~19.5 dBm) with automatic 13/11 dBm fallback retries for ESP32-C3 SuperMini PA stability.
//! 3. 20 MHz bandwidth (HT20) lock to reduce RF noise on antenna.
//! 4. 802.11 Modem-Sleep enabled during standby; paused (`WIFI_PS_NONE`) during Wi-Fi connect and active RF broadcast.
//! 5. SoftAP Provisioning: `TimeStation-Setup-XXXX` (192.168.4.1) captive portal on first flash (no saved credentials)
//!    or on explicit 5-second button hold / Web UI reset (never auto-triggered during router outages).
//! 6. Manual AP mode recovery: preserves saved credentials via a one-shot NVS flag and auto-reboots after 15 minutes.

use std::ffi::CString;

use beacon_core::config::WifiConfig;
use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::modem::Modem;
use esp_idf_svc::ipv4;
use esp_idf_svc::netif::{EspNetif, NetifConfiguration, NetifStack};
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::{
    esp_netif_get_handle_from_ifkey, esp_netif_set_hostname, esp_wifi_get_max_tx_power,
    esp_wifi_set_bandwidth, esp_wifi_set_max_tx_power, esp_wifi_set_ps, esp_wifi_sta_get_ap_info,
    wifi_ap_record_t, wifi_bandwidth_t_WIFI_BW_HT20, wifi_bandwidth_t_WIFI_BW_HT40,
    wifi_interface_t_WIFI_IF_STA, wifi_ps_type_t_WIFI_PS_MIN_MODEM, wifi_ps_type_t_WIFI_PS_NONE,
};
use esp_idf_svc::wifi::{
    AccessPointConfiguration, AuthMethod, BlockingWifi, ClientConfiguration, Configuration, EspWifi,
    ScanMethod, ScanSortMethod, WifiDriver, WifiEvent,
};
use log::{info, warn};

use crate::led::{StatusLed, WifiLedMode};
use crate::pins::{PIN_BOOT_BUTTON, PIN_SYNC_BUTTON};
use crate::storage::WifiCredentials;

const AP_HOLD_DURATION_MS: u32 = 5_000;

fn is_any_button_pressed() -> bool {
    unsafe {
        esp_idf_svc::sys::gpio_get_level(PIN_SYNC_BUTTON) == 0
            || esp_idf_svc::sys::gpio_get_level(PIN_BOOT_BUTTON) == 0
    }
}

fn wait_for_buttons_released() {
    let mut consecutive_high: u8 = 0;
    while consecutive_high < 5 {
        if !is_any_button_pressed() {
            consecutive_high += 1;
        } else {
            consecutive_high = 0;
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

fn now_ms() -> u32 {
    unsafe { (esp_idf_svc::sys::esp_timer_get_time() / 1000) as u32 }
}

fn check_ap_hold(status_led: &StatusLed, hold_start_ms: &mut Option<u32>, now: u32) -> bool {
    if is_any_button_pressed() {
        let start = *hold_start_ms.get_or_insert(now);
        if now.saturating_sub(start) >= AP_HOLD_DURATION_MS {
            warn!("[WIFI] Button held 5s during Wi-Fi startup — aborting retries and launching AP Setup Mode.");
            status_led.set_solid_on();
            wait_for_buttons_released();
            status_led.reset_to_standby();
            return true;
        }
    } else {
        *hold_start_ms = None;
    }
    false
}

fn sleep_or_abort_for_ap(
    duration_ms: u32,
    status_led: &StatusLed,
    hold_start_ms: &mut Option<u32>,
) -> bool {
    let start_wait = now_ms();
    while now_ms().saturating_sub(start_wait) < duration_ms {
        let t = now_ms();
        if check_ap_hold(status_led, hold_start_ms, t) {
            return true;
        }
        status_led.update(false, WifiLedMode::Disconnected, t);
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    false
}

/// Cycles TX power across connect retries so both weak-signal rooms (higher TX)
/// and ESP32-C3 SuperMini boards sensitive to PA/LDO droop at max power (13/11 dBm)
/// can associate reliably.
fn tx_power_for_attempt(configured: i8, attempt: u32) -> i8 {
    match attempt.saturating_sub(1) % 3 {
        0 => configured,
        1 => 52, // 13.0 dBm — low-EVM sweet spot for ESP32-C3 SuperMini
        _ => {
            if configured > 44 {
                44 // 11.0 dBm — ultra-clean fallback for picky APs / PA droop
            } else {
                68 // 17.0 dBm — higher-power fallback if user configured <= 11 dBm
            }
        }
    }
}

/// Progressive retry backoff while the STA radio is stopped between attempts,
/// giving slow or mesh routers (e.g. TP-Link Deco X20) quiet time to clear stale sessions.
fn retry_delay_ms_for_attempt(attempt: u32) -> u32 {
    match attempt {
        0 | 1 => 0,
        2 => 5_000,
        3 => 10_000,
        4 => 20_000,
        _ => 30_000,
    }
}

fn configure_sta_radio_for_connect(wifi_cfg: &WifiConfig, attempt_tx_power: i8) {
    unsafe {
        let _ = esp_wifi_set_max_tx_power(attempt_tx_power);
        let bw = if wifi_cfg.force_20mhz {
            wifi_bandwidth_t_WIFI_BW_HT20
        } else {
            wifi_bandwidth_t_WIFI_BW_HT40
        };
        let _ = esp_wifi_set_bandwidth(wifi_interface_t_WIFI_IF_STA, bw);
        let _ = esp_wifi_set_ps(wifi_ps_type_t_WIFI_PS_NONE);
        let mut actual_pwr: i8 = 0;
        if esp_wifi_get_max_tx_power(&mut actual_pwr) == 0 {
            info!(
                "[WIFI] Connect radio configured: TX power {} (~{:.1} dBm), HT20: {}, Modem Sleep: OFF",
                actual_pwr,
                (actual_pwr as f32) / 4.0,
                wifi_cfg.force_20mhz
            );
        }
    }
}

fn log_connected_ap_info(ip_str: &str, attempt: u32, tx_power: i8) {
    let mut ap_info: wifi_ap_record_t = unsafe { core::mem::zeroed() };
    if unsafe { esp_wifi_sta_get_ap_info(&mut ap_info) } == 0 {
        let b = ap_info.bssid;
        let msg = format!(
            "Wi-Fi connected (IP {}, BSSID {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}, ch {}, RSSI {} dBm, attempt #{}, TX {:.1} dBm)",
            ip_str,
            b[0],
            b[1],
            b[2],
            b[3],
            b[4],
            b[5],
            ap_info.primary,
            ap_info.rssi,
            attempt,
            (tx_power as f32) / 4.0
        );
        info!("[WIFI] {}", msg);
        crate::web::log_diagnostic(&msg);
    } else {
        let msg = format!(
            "Wi-Fi connected (IP {}, attempt #{}, TX {:.1} dBm)",
            ip_str,
            attempt,
            (tx_power as f32) / 4.0
        );
        info!("[WIFI] {}", msg);
        crate::web::log_diagnostic(&msg);
    }
}

pub fn apply_wifi_radio_config(cfg: &WifiConfig) {
    unsafe {
        let _ = esp_wifi_set_max_tx_power(cfg.tx_power);
        let bw = if cfg.force_20mhz {
            wifi_bandwidth_t_WIFI_BW_HT20
        } else {
            wifi_bandwidth_t_WIFI_BW_HT40
        };
        let _ = esp_wifi_set_bandwidth(wifi_interface_t_WIFI_IF_STA, bw);
        let ps = if cfg.modem_sleep {
            wifi_ps_type_t_WIFI_PS_MIN_MODEM
        } else {
            wifi_ps_type_t_WIFI_PS_NONE
        };
        let _ = esp_wifi_set_ps(ps);
    }
    info!(
        "[WIFI] Radio config applied: TX power {} (~{:.1} dBm), HT20: {}, Modem Sleep: {}",
        cfg.tx_power, (cfg.tx_power as f32) / 4.0, cfg.force_20mhz, cfg.modem_sleep
    );
}

pub enum WifiState {
    StationConnected {
        ip_address: String,
        wifi_handle: BlockingWifi<EspWifi<'static>>,
    },
    ProvisioningMode {
        ap_ssid: String,
        scanned_ssids: Vec<String>,
        wifi_handle: BlockingWifi<EspWifi<'static>>,
        forced_by_button: bool,
    },
}

pub fn start_wifi(
    modem: Modem<'static>,
    sys_loop: EspSystemEventLoop,
    nvs: Option<EspDefaultNvsPartition>,
    saved_creds: Option<WifiCredentials>,
    hostname: &str,
    wifi_cfg: &WifiConfig,
    force_ap: bool,
    status_led: &StatusLed,
) -> Result<WifiState, esp_idf_svc::sys::EspError> {
    // Log AP disconnect reason codes, BSSID, and RSSI during startup association attempts
    let _disc_sub = sys_loop
        .subscribe::<WifiEvent, _>(|event| {
            if let WifiEvent::StaDisconnected(d) = event {
                let b = d.bssid();
                let msg = format!(
                    "Wi-Fi STA disconnected from {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X} (reason={}, rssi={} dBm)",
                    b[0], b[1], b[2], b[3], b[4], b[5], d.reason(), d.rssi()
                );
                warn!("[WIFI] {}", msg);
                crate::web::log_diagnostic(&msg);
            }
        })
        .ok();

    // Configure SoftAP netif explicitly to 192.168.4.1/24 (esp-idf-svc defaults to 192.168.71.1)
    let mut ap_netif_conf = NetifConfiguration::wifi_default_router();
    ap_netif_conf.ip_configuration = Some(ipv4::Configuration::Router(ipv4::RouterConfiguration {
        subnet: ipv4::Subnet {
            gateway: core::net::Ipv4Addr::new(192, 168, 4, 1),
            mask: ipv4::Mask(24),
        },
        ..Default::default()
    }));
    let wifi_driver = WifiDriver::new(modem, sys_loop.clone(), nvs)?;
    let esp_wifi = EspWifi::wrap_all(
        wifi_driver,
        EspNetif::new(NetifStack::Sta)?,
        EspNetif::new_with_conf(&ap_netif_conf)?,
    )?;
    let mut wifi = BlockingWifi::wrap(esp_wifi, sys_loop)?;
    let mut forced_by_button = force_ap;

    // 1. If saved credentials exist (and AP Setup Mode wasn't explicitly forced),
    //    stay in STA retry mode indefinitely — never auto-fallback to an open SoftAP
    //    during router reboots/outages. Holding the button for 5s overrides into AP Setup Mode.
    if force_ap {
        info!("[WIFI] Force AP Setup Mode requested; skipping saved Wi-Fi connection.");
    } else if let Some(creds) = saved_creds {
        info!(
            "[WIFI] Connecting to saved network '{}' (full-channel RSSI mesh scan, indefinite retry; hold button 5s for AP Setup Mode)...",
            creds.ssid
        );

        let client_config = ClientConfiguration {
            ssid: creds.ssid.as_str().try_into().unwrap_or_default(),
            password: creds.password.as_str().try_into().unwrap_or_default(),
            auth_method: if creds.password.is_empty() {
                AuthMethod::None
            } else {
                AuthMethod::WPA2Personal
            },
            scan_method: ScanMethod::CompleteScan(ScanSortMethod::Signal),
            ..Default::default()
        };

        let mut hold_start_ms: Option<u32> = None;
        let mut attempt: u32 = 0;

        loop {
            attempt = attempt.saturating_add(1);

            if attempt > 1 {
                let backoff_ms = retry_delay_ms_for_attempt(attempt);
                warn!(
                    "[WIFI] Retry #{} for '{}' in {}s (radio stopped during backoff)...",
                    attempt,
                    creds.ssid,
                    backoff_ms / 1000
                );
                let _ = wifi.disconnect();
                let _ = wifi.stop();
                if sleep_or_abort_for_ap(backoff_ms, status_led, &mut hold_start_ms) {
                    forced_by_button = true;
                    break;
                }
            }

            if check_ap_hold(status_led, &mut hold_start_ms, now_ms()) {
                forced_by_button = true;
                break;
            }

            if let Err(e) = wifi.set_configuration(&Configuration::Client(client_config.clone())) {
                warn!("[WIFI] Failed to set STA configuration (attempt #{}): {:?}", attempt, e);
                continue;
            }
            if let Err(e) = wifi.start() {
                warn!("[WIFI] Failed to start STA radio (attempt #{}): {:?}", attempt, e);
                continue;
            }

            let attempt_tx_power = tx_power_for_attempt(wifi_cfg.tx_power, attempt);
            configure_sta_radio_for_connect(wifi_cfg, attempt_tx_power);
            set_sta_hostname(hostname);

            if let Ok(()) = wifi.connect() {
                info!("[WIFI] Associated with AP. Settling 750ms before DHCP negotiation...");
                std::thread::sleep(std::time::Duration::from_millis(750));
                if let Ok(()) = wifi.wait_netif_up() {
                    if let Ok(info) = wifi.wifi().sta_netif().get_ip_info() {
                        let ip_str = info.ip.to_string();
                        if ip_str != "0.0.0.0" {
                            log_connected_ap_info(&ip_str, attempt, attempt_tx_power);
                            apply_wifi_radio_config(wifi_cfg);
                            return Ok(WifiState::StationConnected {
                                ip_address: ip_str,
                                wifi_handle: wifi,
                            });
                        }
                    }
                } else {
                    warn!("[WIFI] Associated but DHCP/netif timed out (attempt #{})", attempt);
                }
            }

            if check_ap_hold(status_led, &mut hold_start_ms, now_ms()) {
                forced_by_button = true;
                break;
            }
        }

        let _ = wifi.stop();
    }

    // 2. Fall back to Provisioning SoftAP Mode
    let mut mac = [0u8; 6];
    unsafe {
        esp_idf_svc::sys::esp_read_mac(
            mac.as_mut_ptr(),
            esp_idf_svc::sys::esp_mac_type_t_ESP_MAC_WIFI_STA,
        );
    }
    let ap_ssid = format!("TimeStation-Setup-{:02X}{:02X}", mac[4], mac[5]);
    info!("[WIFI] Starting Provisioning SoftAP: '{}'", ap_ssid);

    let ap_config = AccessPointConfiguration {
        ssid: ap_ssid.as_str().try_into().unwrap_or_default(),
        channel: 1,
        auth_method: AuthMethod::None,
        max_connections: 4,
        ..Default::default()
    };

    let mixed_config = Configuration::Mixed(ClientConfiguration::default(), ap_config);
    if let Err(e) = wifi.set_configuration(&mixed_config) {
        warn!("[WIFI] Mixed mode configuration failed ({:?}), falling back to AP only", e);
        let ap_only = Configuration::AccessPoint(AccessPointConfiguration {
            ssid: ap_ssid.as_str().try_into().unwrap_or_default(),
            channel: 1,
            auth_method: AuthMethod::None,
            max_connections: 4,
            ..Default::default()
        });
        wifi.set_configuration(&ap_only)?;
    }

    wifi.start()?;
    info!("[WIFI] SoftAP active. Gateway IP: 192.168.4.1");

    info!("[WIFI] Scanning nearby 2.4 GHz networks...");
    let mut scanned_ssids = Vec::new();
    if let Ok(aps) = wifi.scan() {
        for ap in aps {
            let name = ap.ssid.as_str().trim();
            if !name.is_empty() && !scanned_ssids.iter().any(|s: &String| s == name) {
                scanned_ssids.push(name.to_string());
            }
        }
        info!("[WIFI] Discovered {} unique nearby networks", scanned_ssids.len());
    } else {
        warn!("[WIFI] Initial scan returned no results");
    }

    Ok(WifiState::ProvisioningMode {
        ap_ssid,
        scanned_ssids,
        wifi_handle: wifi,
        forced_by_button,
    })
}

fn set_sta_hostname(hostname: &str) {
    if let Ok(c_hostname) = CString::new(hostname) {
        unsafe {
            let ifkey = CString::new("WIFI_STA_DEF").unwrap();
            let netif = esp_netif_get_handle_from_ifkey(ifkey.as_ptr());
            if !netif.is_null() {
                let _ = esp_netif_set_hostname(netif, c_hostname.as_ptr());
            }
        }
    }
}
