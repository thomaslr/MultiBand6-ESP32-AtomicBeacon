// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! MultiBand 6 Worldwide Radio Atomic Clock Simulator Firmware
//!
//! ESP32-C3 SuperMini / Custom Carrier Board

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use esp_idf_svc::eventloop::EspSystemEventLoop;
use esp_idf_svc::hal::peripherals::Peripherals;
use esp_idf_svc::mdns::EspMdns;
use esp_idf_svc::nvs::EspDefaultNvsPartition;
use esp_idf_svc::sys::esp_wifi_sta_get_rssi;
use log::{info, warn};

mod carrier;
mod led;
mod ota;
mod pins;
mod secrets;
mod sntp;
mod storage;
mod web;
mod wifi;

use carrier::CarrierManager;
use led::{StatusLed, WifiLedMode};
use ota::mark_running_app_valid;
use storage::NvsConfigStorage;
use web::{create_setup_server, create_web_server, AppState};
use wifi::{start_wifi, WifiState};

const AP_HOLD_DURATION_MS: u32 = 5_000;
const SHORT_PRESS_MAX_MS: u32 = 1_500;

/// Wait until both physical buttons (SW1 GPIO 3 and BOOT GPIO 9) are released continuously.
/// Critical on ESP32-C3: GPIO 9 is a ROM strapping pin, so calling esp_restart() while LOW
/// would boot into USB Download Mode instead of firmware.
fn wait_for_buttons_released() {
    let mut consecutive_high: u8 = 0;
    while consecutive_high < 5 {
        let lvl3 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_SYNC_BUTTON) };
        let lvl9 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_BOOT_BUTTON) };
        if lvl3 == 1 && lvl9 == 1 {
            consecutive_high += 1;
        } else {
            consecutive_high = 0;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Detect whether the non-strapping external sync button (SW1 on GPIO 3) is held at cold boot.
fn check_sw1_boot_ap(status_led: &StatusLed) -> bool {
    for _ in 0..5 {
        if unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_SYNC_BUTTON) } != 0 {
            return false;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    warn!("[Boot] External sync button (GPIO 3) held at boot — forcing AP Setup Mode.");
    status_led.set_solid_on();
    wait_for_buttons_released();
    status_led.reset_to_standby();
    true
}

fn main() -> anyhow::Result<()> {
    // Bind esp-idf-svc logger
    esp_idf_svc::log::EspLogger::initialize_default();
    info!("==================================================");
    info!("  TimeStation ESP32-C3 MultiBand 6 Simulator Booting");
    info!("  Dual-OTA Partition Table & Rollback Protected");
    info!("==================================================");
    web::log_diagnostic("ESP32-C3 MultiBand 6 Simulator booting (Dual-OTA protected)");

    // 1. Confirm boot health and cancel bootloader rollback
    mark_running_app_valid();

    // 2. Hardware initialization
    let peripherals = Peripherals::take()?;
    let sys_loop = EspSystemEventLoop::take()?;
    let nvs_default = EspDefaultNvsPartition::take()?;

    let status_led = StatusLed::init();

    // Bedside sync button (SW1 / J3: GPIO 3, Active LOW) & Onboard BOOT button (GPIO 9, Active LOW)
    // Configure both pins with internal pull-up and digital input enabled.
    // Resetting and configuring via esp-idf gpio_config ensures RTCIO functions on GPIO 3
    // are properly disabled (rtc_gpio_deinit) so digital input levels are reliably sensed.
    unsafe {
        esp_idf_svc::sys::gpio_reset_pin(pins::PIN_SYNC_BUTTON);
        esp_idf_svc::sys::gpio_reset_pin(pins::PIN_BOOT_BUTTON);
        let io_conf = esp_idf_svc::sys::gpio_config_t {
            pin_bit_mask: (1u64 << pins::PIN_SYNC_BUTTON) | (1u64 << pins::PIN_BOOT_BUTTON),
            mode: esp_idf_svc::sys::gpio_mode_t_GPIO_MODE_INPUT,
            pull_up_en: esp_idf_svc::sys::gpio_pullup_t_GPIO_PULLUP_ENABLE,
            pull_down_en: esp_idf_svc::sys::gpio_pulldown_t_GPIO_PULLDOWN_DISABLE,
            intr_type: esp_idf_svc::sys::gpio_int_type_t_GPIO_INTR_DISABLE,
        };
        esp_idf_svc::sys::gpio_config(&io_conf);

        // Explicitly enforce direction and pullup mode at HAL level
        esp_idf_svc::sys::gpio_set_direction(pins::PIN_SYNC_BUTTON, esp_idf_svc::sys::gpio_mode_t_GPIO_MODE_INPUT);
        esp_idf_svc::sys::gpio_set_pull_mode(pins::PIN_SYNC_BUTTON, esp_idf_svc::sys::gpio_pull_mode_t_GPIO_PULLUP_ONLY);
        esp_idf_svc::sys::gpio_set_direction(pins::PIN_BOOT_BUTTON, esp_idf_svc::sys::gpio_mode_t_GPIO_MODE_INPUT);
        esp_idf_svc::sys::gpio_set_pull_mode(pins::PIN_BOOT_BUTTON, esp_idf_svc::sys::gpio_pull_mode_t_GPIO_PULLUP_ONLY);
    }

    // 3. Storage initialization
    let storage = NvsConfigStorage::new(nvs_default.clone())
        .map_err(|e| anyhow::anyhow!("NVS init error: {:?}", e))?;
    let config = storage.load_config();

    // Load or seed saved Wi-Fi credentials
    let mut saved_creds = storage.load_wifi();
    if saved_creds.is_none() && !secrets::WIFI_SSID.is_empty() {
        info!("[Setup] Seeding Wi-Fi credentials from secrets.rs");
        let _ = storage.save_wifi(secrets::WIFI_SSID, secrets::WIFI_PASSWORD);
        saved_creds = storage.load_wifi();
    }

    // 4. Carrier Manager initialization
    let carrier = CarrierManager::new(&config);

    // 5. Wi-Fi Startup (Station or SoftAP Provisioning Mode)
    let has_saved_wifi = saved_creds.is_some();
    let force_ap_flag = storage.take_force_ap();
    let sw1_boot_ap = check_sw1_boot_ap(&status_led);
    let force_ap = force_ap_flag || sw1_boot_ap;
    let wifi_state = start_wifi(
        peripherals.modem,
        sys_loop,
        Some(nvs_default),
        saved_creds,
        &config.system.hostname,
        &config.wifi,
        force_ap,
        &status_led,
    )
    .map_err(|e| anyhow::anyhow!("Wi-Fi startup error: {:?}", e))?;

    match wifi_state {
        WifiState::StationConnected { ip_address, wifi_handle } => {
            info!("[Main] Wi-Fi connected! Station IP: {}", ip_address);
            web::log_diagnostic(&format!("Wi-Fi connected. Station IP: {}", ip_address));

            // Start mDNS Responder (timestation.local)
            let _mdns = match EspMdns::take() {
                Ok(mut mdns) => {
                    let host = &config.system.hostname;
                    if let Err(e) = mdns.set_hostname(host) {
                        warn!("[mDNS] Failed to set hostname: {:?}", e);
                    }
                    let _ = mdns.set_instance_name(&format!("TimeStation ({})", host));
                    let _ = mdns.add_service(None, "_http", "_tcp", 80, &[("board", "esp32c3")]);
                    info!("[mDNS] Responder active at http://{}.local", host);
                    Some(mdns)
                }
                Err(e) => {
                    warn!("[mDNS] Failed to start responder: {:?}", e);
                    None
                }
            };

            // Start Persistent NTP Time Sync
            let sntp = match sntp::SntpManager::init(&config.system.ntp_server) {
                Ok(mgr) => {
                    info!("[SNTP] Attempting initial atomic time sync on boot...");
                    let _ = mgr.sync(Duration::from_secs(8));
                    Some(mgr)
                }
                Err(e) => {
                    warn!("[SNTP] Failed to initialize SNTP: {:?}", e);
                    None
                }
            };

            // Shared application state for Web Server
            let app_state = Arc::new(Mutex::new(AppState {
                config: config.clone(),
                storage,
                carrier: CarrierManager { state: Arc::clone(&carrier.state) },
                ip_address: ip_address.clone(),
                wifi_ssid: wifi_handle.get_configuration().ok().and_then(|c| match c {
                    esp_idf_svc::wifi::Configuration::Client(client) => Some(client.ssid.to_string()),
                    _ => None,
                }).unwrap_or_default(),
                wifi_rssi: 0,
                scanned_ssids: Vec::new(),
                sntp: sntp.clone(),
                ota_update: crate::ota::OtaUpdateState::default(),
            }));

            // Launch Main Web Server
            let _server = create_web_server(Arc::clone(&app_state))?;

            // Prevent network and servers from dropping
            core::mem::forget(wifi_handle);
            if let Some(mdns) = _mdns {
                core::mem::forget(mdns);
            }
            core::mem::forget(_server);

            // Station operational loop
            let mut btn_stable_pressed = false;
            let mut btn_consecutive_low: u8 = 0;
            let mut btn_consecutive_high: u8 = 0;
            let mut btn_press_start_ms: u32 = 0;
            let mut last_button_action_ms = 0u32;
            let mut last_schedule_day_by_slot: HashMap<u8, i32> = HashMap::new();
            let mut last_presync_day_by_slot: HashMap<u8, i32> = HashMap::new();
            let mut last_sched_check_sec = 0u32;
            let mut last_midnight_sync_day = -1i32;
            let mut last_midnight_ota_day = -1i32;
            let mut boot_ota_checked = false;
            let boot_time_ms = unsafe { (esp_idf_svc::sys::esp_timer_get_time() / 1000) as u32 };
            let mut last_bg_retry_ms = 0u32;
            let mut last_rssi_check_ms = 0u32;
            let mut wifi_disconnect_streak: u8 = 0;
            let mut wifi_connected = true;
            let mut last_is_tx = false;
            let mut last_raw_low = false;

            loop {
                let now_ms = unsafe { (esp_idf_svc::sys::esp_timer_get_time() / 1000) as u32 };
                let is_tx = carrier.state.is_transmitting.load(Ordering::Relaxed);
                let now_sec = unsafe { esp_idf_svc::sys::time(core::ptr::null_mut()) as u32 };
                let is_synced = now_sec > 1_700_000_000;

                // Track transmission state transitions to suspend/resume SNTP service
                if is_tx != last_is_tx {
                    if is_tx {
                        // Suspend background NTP sync during RF broadcast window to eliminate 2.4 GHz bursts
                        if let Some(ref mgr) = sntp {
                            mgr.suspend();
                        }
                    } else {
                        // Resume background NTP sync service when broadcast completes
                        if let Some(ref mgr) = sntp {
                            mgr.resume();
                        }
                    }
                    last_is_tx = is_tx;
                }

                // Update RSSI & Wi-Fi link state every 1s, and auto-reconnect if returning from a Wi-Fi dead zone
                if now_ms.saturating_sub(last_rssi_check_ms) >= 1000 {
                    last_rssi_check_ms = now_ms;
                    let mut rssi = 0i32;
                    if unsafe { esp_wifi_sta_get_rssi(&mut rssi) } == 0 {
                        wifi_connected = true;
                        if wifi_disconnect_streak > 0 {
                            info!("[Wi-Fi] Station re-associated with AP (RSSI: {} dBm).", rssi);
                            web::log_diagnostic(&format!("Wi-Fi link restored (RSSI: {} dBm).", rssi));
                            wifi_disconnect_streak = 0;
                        }
                        if let Ok(mut app) = app_state.lock() {
                            app.wifi_rssi = rssi;
                        }
                    } else {
                        wifi_connected = false;
                        if !is_tx {
                            wifi_disconnect_streak = wifi_disconnect_streak.saturating_add(1);
                            if wifi_disconnect_streak >= 10 && wifi_disconnect_streak % 10 == 0 {
                                warn!(
                                    "[Wi-Fi] Station link lost ({}s). Triggering automatic background reconnect...",
                                    wifi_disconnect_streak
                                );
                                web::log_diagnostic("Wi-Fi link lost (dead zone): Attempting automatic reconnect...");
                                unsafe {
                                    let _ = esp_idf_svc::sys::esp_wifi_connect();
                                }
                            }
                        }
                    }
                }

                // Update LED status (10s heartbeat when Wi-Fi connected, 2s pulse when Wi-Fi lost, breathing when transmitting)
                let led_mode = if wifi_connected {
                    WifiLedMode::Connected
                } else {
                    WifiLedMode::Disconnected
                };
                status_led.update(is_tx, led_mode, now_ms);

                // Background SNTP retry if boot sync failed or hasn't settled yet (every 15s)
                if !is_synced && !is_tx && now_ms.saturating_sub(last_bg_retry_ms) >= 15_000 {
                    last_bg_retry_ms = now_ms;
                    if let Some(ref mgr) = sntp {
                        info!("[SNTP] RTC not yet synchronized. Requesting background NTP poll...");
                        mgr.request_sync();
                    }
                }

                // Initial OTA update check quickly after boot (~15s or when RTC synchronized)
                if !boot_ota_checked && !is_tx && (is_synced || now_ms.saturating_sub(boot_time_ms) >= 15_000) {
                    boot_ota_checked = true;
                    info!("[Main] Performing initial post-boot OTA update check...");
                    crate::web::trigger_ota_check_background(Arc::clone(&app_state));
                }

                // Check transmission duration timeout
                if is_tx {
                    let tx_start = carrier.state.transmit_start_sec.load(Ordering::Relaxed);
                    let tx_dur = carrier.state.transmit_duration_sec.load(Ordering::Relaxed);
                    if tx_dur > 0 && (now_sec.saturating_sub(tx_start)) >= tx_dur {
                        info!("[Main] Scheduled/test broadcast window complete.");
                        web::log_diagnostic("Broadcast window completed. Entering standby.");
                        let cfg_snapshot = app_state
                            .lock()
                            .map(|a| a.config.clone())
                            .unwrap_or_else(|_| config.clone());
                        carrier.stop(cfg_snapshot.wifi.modem_sleep);
                        carrier.sync_config(&cfg_snapshot);
                    }
                }

                // Time synchronization & multi-schedule triggers (evaluated once per second when clock is valid)
                if is_synced && now_sec != last_sched_check_sec {
                    last_sched_check_sec = now_sec;
                    let current_cfg = {
                        app_state.lock().map(|a| a.config.clone()).unwrap_or_else(|_| config.clone())
                    };
                    let mut is_tx_now = is_tx;

                    // Maintenance NTP sync & daily OTA check follow the primary slot's timezone when idle
                    if !is_tx_now {
                        let primary_offset_sec = current_cfg.primary().effective_utc_offset_sec();
                        let local_epoch = (now_sec as i64) + (primary_offset_sec as i64);
                        let mut tm_val = unsafe { core::mem::zeroed() };
                        unsafe {
                            esp_idf_svc::sys::gmtime_r(&(local_epoch as esp_idf_svc::sys::time_t), &mut tm_val);
                        }

                        // Midnight local time periodic maintenance sync
                        if tm_val.tm_hour == 0
                            && tm_val.tm_min == 0
                            && tm_val.tm_yday != last_midnight_sync_day
                        {
                            last_midnight_sync_day = tm_val.tm_yday;
                            info!("[Schedule] Midnight primary slot local time: triggering NTP maintenance sync.");
                            if let Some(ref mgr) = sntp {
                                mgr.request_sync();
                            }
                        }

                        // Daily firmware update check: 5 minutes after midnight (00:05 primary slot local time)
                        if tm_val.tm_hour == 0
                            && tm_val.tm_min == 5
                            && tm_val.tm_yday != last_midnight_ota_day
                        {
                            last_midnight_ota_day = tm_val.tm_yday;
                            info!("[Schedule] Post-midnight scheduled check for firmware updates...");
                            crate::web::trigger_ota_check_background(Arc::clone(&app_state));
                        }
                    }

                    // Multi-schedule broadcast logic (each slot evaluated in its own broadcast timezone)
                    for slot in &current_cfg.schedules {
                        if !slot.schedule_enabled {
                            continue;
                        }
                        let slot_label = if slot.name.trim().is_empty() {
                            format!("Slot {}", slot.id)
                        } else {
                            slot.name.clone()
                        };
                        let slot_local_epoch = (now_sec as i64) + (slot.effective_utc_offset_sec() as i64);
                        let mut slot_tm = unsafe { core::mem::zeroed() };
                        unsafe {
                            esp_idf_svc::sys::gmtime_r(&(slot_local_epoch as esp_idf_svc::sys::time_t), &mut slot_tm);
                        }

                        // Pre-broadcast NTP sync: 2 minutes prior to broadcast start (only when idle)
                        let (pre_hour, pre_min) = if slot.broadcast_minute >= 2 {
                            (slot.broadcast_hour as i32, (slot.broadcast_minute - 2) as i32)
                        } else {
                            (((slot.broadcast_hour as i32) + 23) % 24, (slot.broadcast_minute + 58) as i32)
                        };

                        if !is_tx_now
                            && slot_tm.tm_hour == pre_hour
                            && slot_tm.tm_min == pre_min
                            && last_presync_day_by_slot.get(&slot.id).copied() != Some(slot_tm.tm_yday)
                        {
                            last_presync_day_by_slot.insert(slot.id, slot_tm.tm_yday);
                            info!(
                                "[Schedule] Pre-broadcast NTP sync for '{}' ({}) at {:02}:{:02} (2m before {:02}:{:02})...",
                                slot_label, slot.station.station_name(), slot_tm.tm_hour, slot_tm.tm_min,
                                slot.broadcast_hour, slot.broadcast_minute
                            );
                            if let Some(ref mgr) = sntp {
                                mgr.request_sync();
                                let _ = mgr.sync(Duration::from_secs(6));
                            }
                        }

                        // Scheduled broadcast trigger
                        if slot_tm.tm_hour == slot.broadcast_hour as i32
                            && slot_tm.tm_min == slot.broadcast_minute as i32
                            && last_schedule_day_by_slot.get(&slot.id).copied() != Some(slot_tm.tm_yday)
                        {
                            // Mark handled immediately whether started or skipped so colliding slots never fire late mid-minute.
                            last_schedule_day_by_slot.insert(slot.id, slot_tm.tm_yday);
                            if !is_tx_now {
                                let mode_label = carrier::format_time_mode(slot.time_mode, slot.gmt_offset_min);
                                info!(
                                    "[Schedule] Triggering '{}' ({}, {}) at {:02}:{:02} ({} min)...",
                                    slot_label, slot.station.station_name(), mode_label,
                                    slot_tm.tm_hour, slot_tm.tm_min, slot.broadcast_duration_min
                                );
                                web::log_diagnostic(&format!(
                                    "Scheduled broadcast started: '{}' ({}, {}, {}m)",
                                    slot_label, slot.station.station_name(), mode_label, slot.broadcast_duration_min
                                ));
                                carrier.start_slot(slot, None, "schedule");
                                is_tx_now = true;
                            } else {
                                warn!(
                                    "[Schedule] Skipped scheduled slot '{}' ({}): another broadcast is already active.",
                                    slot_label, slot.station.station_name()
                                );
                                web::log_diagnostic(&format!(
                                    "Skipped scheduled slot '{}' ({}): another broadcast is already active.",
                                    slot_label, slot.station.station_name()
                                ));
                            }
                        }
                    }
                }

                // Manual Bedside Sync Button (SW1 / J3 on GPIO 3 or Onboard BOOT on GPIO 9, Active LOW)
                // Filter mechanical contact bounce: require 2 consecutive samples (~20ms) of stable level
                let lvl3 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_SYNC_BUTTON) };
                let lvl9 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_BOOT_BUTTON) };
                let raw_btn_low = lvl3 == 0 || lvl9 == 0;

                if raw_btn_low != last_raw_low {
                    last_raw_low = raw_btn_low;
                    web::log_diagnostic(&format!(
                        "Physical sync pin level transition: pressed={}, GPIO3={}, GPIO9={}",
                        raw_btn_low, lvl3, lvl9
                    ));
                }

                if raw_btn_low {
                    btn_consecutive_low = btn_consecutive_low.saturating_add(1);
                    btn_consecutive_high = 0;
                } else {
                    btn_consecutive_high = btn_consecutive_high.saturating_add(1);
                    btn_consecutive_low = 0;
                }

                // Debounced press edge (~20ms steady LOW)
                if btn_consecutive_low >= 2 && !btn_stable_pressed {
                    btn_stable_pressed = true;
                    btn_press_start_ms = now_ms;
                } else if btn_stable_pressed {
                    // Long press (5s hold): set one-shot NVS flag and reboot into AP Setup Mode
                    if now_ms.saturating_sub(btn_press_start_ms) >= AP_HOLD_DURATION_MS {
                        warn!("[Button] Physical button held for 5s: Entering AP Setup Mode...");
                        web::log_diagnostic("Physical button held 5s: Rebooting into AP Setup Mode.");
                        if is_tx {
                            carrier.stop(false);
                        }
                        status_led.set_solid_on();
                        if let Ok(app) = app_state.lock() {
                            let _ = app.storage.set_force_ap(true);
                        }
                        wait_for_buttons_released();
                        std::thread::sleep(Duration::from_millis(100));
                        unsafe { esp_idf_svc::sys::esp_restart(); }
                    }
                }

                if btn_consecutive_high >= 2 && btn_stable_pressed {
                    // Debounced release (~20ms steady HIGH)
                    btn_stable_pressed = false;
                    let hold_ms = now_ms.saturating_sub(btn_press_start_ms);

                    // Short press (<1.5s): toggle manual 15m broadcast, with 500ms cooldown
                    if hold_ms < SHORT_PRESS_MAX_MS
                        && now_ms.saturating_sub(last_button_action_ms) >= 500
                    {
                        last_button_action_ms = now_ms;
                        if is_tx {
                            info!("[Button] Physical sync button pressed: Stopping transmission.");
                            web::log_diagnostic("Physical sync button pressed: Stopping broadcast.");
                            status_led.trigger_button_stop(now_ms);
                            let cfg_snapshot = app_state
                                .lock()
                                .map(|a| a.config.clone())
                                .unwrap_or_else(|_| config.clone());
                            carrier.stop(cfg_snapshot.wifi.modem_sleep);
                            carrier.sync_config(&cfg_snapshot);
                        } else {
                            info!("[Button] Physical sync button pressed: Starting transmission for 15 mins.");
                            web::log_diagnostic("Physical sync button pressed: Starting 15m broadcast.");
                            if let Some(ref mgr) = sntp {
                                if !mgr.is_synced() {
                                    info!("[Button] RTC not yet synchronized; waiting up to 3s for NTP reference...");
                                    let _ = mgr.sync(Duration::from_secs(3));
                                }
                            }
                            let now_sec_check = unsafe { esp_idf_svc::sys::time(core::ptr::null_mut()) as u32 };
                            if now_sec_check > 1_700_000_000 {
                                status_led.trigger_button_start(now_ms);
                                let cur_cfg = app_state.lock().map(|a| a.config.clone()).unwrap_or_else(|_| config.clone());
                                carrier.start_slot(cur_cfg.primary(), Some(15 * 60), "button");
                            } else {
                                warn!("[Button] Physical sync button pressed, but RTC clock not synchronized to NTP!");
                                web::log_diagnostic("Sync button pressed: Clock not synchronized. Broadcast blocked.");
                                status_led.trigger_button_error(now_ms);
                            }
                        }
                    }
                }

                std::thread::sleep(Duration::from_millis(10));
            }
        }
        WifiState::ProvisioningMode { ap_ssid, scanned_ssids, wifi_handle, forced_by_button } => {
            warn!("[Main] Running in SoftAP Provisioning Mode: '{}' (forced_by_button={})", ap_ssid, forced_by_button);
            let shared_storage = Arc::new(Mutex::new(storage));
            let shared_scanned = Arc::new(Mutex::new(scanned_ssids));

            let _server = create_setup_server(shared_storage, shared_scanned)?;
            core::mem::forget(wifi_handle);
            core::mem::forget(_server);

            // Recovery timer if saved credentials exist (SoftAP with saved creds is only entered via
            // explicit 5s button hold; auto-reboots back to saved Wi-Fi after 15m if nothing is submitted)
            let start_time = std::time::Instant::now();
            let mut btn_stable_pressed = false;
            let mut btn_consecutive_low: u8 = 0;
            let mut btn_consecutive_high: u8 = 0;
            let mut btn_press_start_ms: u32 = 0;
            let mut last_button_action_ms = 0u32;
            let mut last_raw_low = false;

            loop {
                let now_ms = unsafe { (esp_idf_svc::sys::esp_timer_get_time() / 1000) as u32 };
                let is_tx = carrier.state.is_transmitting.load(Ordering::Relaxed);
                let now_sec = unsafe { esp_idf_svc::sys::time(core::ptr::null_mut()) as u32 };
                let is_synced = now_sec > 1_700_000_000;

                // In SoftAP Provisioning Mode, flash steady 50/50 beacon blink (400ms ON / 400ms OFF)
                status_led.update(is_tx, WifiLedMode::ApSetup, now_ms);

                // Check transmission duration timeout
                if is_tx {
                    let tx_start = carrier.state.transmit_start_sec.load(Ordering::Relaxed);
                    let tx_dur = carrier.state.transmit_duration_sec.load(Ordering::Relaxed);
                    if tx_dur > 0 && (now_sec.saturating_sub(tx_start)) >= tx_dur {
                        info!("[Main] Broadcast window complete.");
                        carrier.stop(false);
                    }
                }

                // Check physical button in SoftAP mode (GPIO 3 or GPIO 9, Active LOW)
                let lvl3 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_SYNC_BUTTON) };
                let lvl9 = unsafe { esp_idf_svc::sys::gpio_get_level(pins::PIN_BOOT_BUTTON) };
                let raw_btn_low = lvl3 == 0 || lvl9 == 0;

                if raw_btn_low != last_raw_low {
                    last_raw_low = raw_btn_low;
                    info!("[Button SoftAP] Pin transition: pressed={}, GPIO3={}, GPIO9={}", raw_btn_low, lvl3, lvl9);
                }

                if raw_btn_low {
                    btn_consecutive_low = btn_consecutive_low.saturating_add(1);
                    btn_consecutive_high = 0;
                } else {
                    btn_consecutive_high = btn_consecutive_high.saturating_add(1);
                    btn_consecutive_low = 0;
                }

                if btn_consecutive_low >= 2 && !btn_stable_pressed {
                    btn_stable_pressed = true;
                    btn_press_start_ms = now_ms;
                } else if btn_stable_pressed {
                    if has_saved_wifi && now_ms.saturating_sub(btn_press_start_ms) >= AP_HOLD_DURATION_MS {
                        warn!("[Button] Physical button held for 5s in AP mode: Rebooting to reconnect to saved Wi-Fi...");
                        if is_tx {
                            carrier.stop(false);
                        }
                        status_led.set_solid_on();
                        wait_for_buttons_released();
                        std::thread::sleep(Duration::from_millis(100));
                        unsafe { esp_idf_svc::sys::esp_restart(); }
                    }
                }

                if btn_consecutive_high >= 2 && btn_stable_pressed {
                    btn_stable_pressed = false;
                    let hold_ms = now_ms.saturating_sub(btn_press_start_ms);
                    if hold_ms < SHORT_PRESS_MAX_MS
                        && now_ms.saturating_sub(last_button_action_ms) >= 500
                    {
                        last_button_action_ms = now_ms;
                        if is_tx {
                            info!("[Button] Sync button pressed: Stopping transmission.");
                            status_led.trigger_button_stop(now_ms);
                            carrier.stop(false);
                        } else if is_synced {
                            info!("[Button] Sync button pressed in SoftAP: Starting transmission for 15 mins.");
                            status_led.trigger_button_start(now_ms);
                            carrier.start_slot(config.primary(), Some(15 * 60), "button");
                        } else {
                            warn!("[Button] Sync button pressed, but RTC clock is not yet synchronized (Wi-Fi setup required).");
                            status_led.trigger_button_error(now_ms);
                        }
                    }
                }

                let recovery_timeout_secs = if forced_by_button { 900 } else { 300 };
                if has_saved_wifi && start_time.elapsed() >= Duration::from_secs(recovery_timeout_secs) {
                    warn!(
                        "[Main] {} minutes elapsed in SoftAP with saved credentials. Rebooting to reconnect...",
                        recovery_timeout_secs / 60
                    );
                    unsafe { esp_idf_svc::sys::esp_restart(); }
                }

                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}
