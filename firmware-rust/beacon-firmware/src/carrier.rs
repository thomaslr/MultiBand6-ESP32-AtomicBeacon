// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! RF Carrier Generation & 50ms Pulse Modulator for GPIO 1.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use beacon_core::config::{AppConfig, BroadcastSlot};
use beacon_core::protocols::{
    generate_frame_for_mode, get_tick_level, TimeMode, TimeStation, TIMEPROTO_MAX_LEVEL_BYTES,
    TOTAL_FRAME_TICKS,
};
use esp_idf_svc::sys::{
    esp_timer_create, esp_timer_create_args_t, esp_timer_handle_t, esp_timer_start_periodic,
    esp_timer_stop, ledc_channel_config, ledc_channel_config_t, ledc_channel_t_LEDC_CHANNEL_0,
    ledc_get_freq, ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_set_duty,
    ledc_timer_bit_t_LEDC_TIMER_1_BIT, ledc_timer_config, ledc_timer_config_t,
    ledc_timer_t_LEDC_TIMER_0, ledc_update_duty,
};
use log::info;
use crate::pins::PIN_ANTENNA;

const CARRIER_DUTY_ON: u32 = 1; // 50% duty cycle at 1-bit resolution (1 / 2)
const CARRIER_DUTY_OFF: u32 = 0; // 0% duty cycle (carrier OFF)

pub fn format_utc_offset(offset_min: i32) -> String {
    let sign = if offset_min < 0 { '-' } else { '+' };
    let abs = offset_min.abs();
    format!("UTC{}{:02}:{:02}", sign, abs / 60, abs % 60)
}

pub fn format_time_mode(mode: TimeMode, gmt_offset_min: i32) -> String {
    match mode {
        TimeMode::Native => "Native".to_string(),
        TimeMode::CustomGmt => format!("Custom {}", format_utc_offset(gmt_offset_min)),
    }
}

pub struct CarrierState {
    pub is_transmitting: AtomicBool,
    pub active_slot_id: AtomicU8,
    pub active_slot_name: Mutex<String>,
    pub active_station: Mutex<TimeStation>,
    pub active_time_mode: Mutex<TimeMode>,
    pub active_gmt_offset_min: Mutex<i32>,
    pub carrier_freq_hz: AtomicU32,
    pub tick_buffer: Mutex<[u8; TIMEPROTO_MAX_LEVEL_BYTES]>,
    pub current_tick_idx: AtomicUsize,
    pub transmit_start_sec: AtomicU32,
    pub transmit_duration_sec: AtomicU32,
    pub trigger_source: Mutex<String>,
}

static mut GLOBAL_STATE: Option<Arc<CarrierState>> = None;
static mut TIMER_HANDLE: esp_timer_handle_t = core::ptr::null_mut();

unsafe extern "C" fn on_tick_timer_callback(_arg: *mut core::ffi::c_void) {
    if let Some(ref state) = GLOBAL_STATE {
        if !state.is_transmitting.load(Ordering::Relaxed) {
            return;
        }

        let mut idx = state.current_tick_idx.load(Ordering::Relaxed);

        // Frame boundary check (at 1200 ticks = 60s)
        if idx >= TOTAL_FRAME_TICKS {
            let now_sec = unsafe { esp_idf_svc::sys::time(core::ptr::null_mut()) as u32 };

            // Regenerate frame for upcoming minute epoch (robust against +/- 1s boundary jitter)
            let station = *state.active_station.lock().unwrap();
            let time_mode = *state.active_time_mode.lock().unwrap();
            let gmt_offset_min = *state.active_gmt_offset_min.lock().unwrap();
            let frame_minute_sec = ((now_sec + 1) - ((now_sec + 1) % 60)) as u64;
            let (new_frame, _) =
                generate_frame_for_mode(station, frame_minute_sec, time_mode, gmt_offset_min, 0);

            *state.tick_buffer.lock().unwrap() = new_frame;
            idx = 0;
            state.current_tick_idx.store(0, Ordering::Relaxed);
        }

        let tick_val = {
            let buf = state.tick_buffer.lock().unwrap();
            get_tick_level(&*buf, idx)
        };

        state.current_tick_idx.store(idx + 1, Ordering::Relaxed);

        if tick_val {
            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0, CARRIER_DUTY_ON);
            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0);
        } else {
            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0, CARRIER_DUTY_OFF);
            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0);
        }
    }
}

fn setup_ledc_pwm(freq_hz: u32) {
    unsafe {
        let timer_cfg = ledc_timer_config_t {
            speed_mode: ledc_mode_t_LEDC_LOW_SPEED_MODE,
            duty_resolution: ledc_timer_bit_t_LEDC_TIMER_1_BIT,
            timer_num: ledc_timer_t_LEDC_TIMER_0,
            freq_hz,
            clk_cfg: 0,
            deconfigure: false,
        };
        ledc_timer_config(&timer_cfg);
        let actual_freq = ledc_get_freq(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_timer_t_LEDC_TIMER_0);
        info!("[Carrier] LEDC configured: target {} Hz, actual {} Hz (1-bit)", freq_hz, actual_freq);

        let ch_cfg = ledc_channel_config_t {
            gpio_num: PIN_ANTENNA,
            speed_mode: ledc_mode_t_LEDC_LOW_SPEED_MODE,
            channel: ledc_channel_t_LEDC_CHANNEL_0,
            intr_type: 0,
            timer_sel: ledc_timer_t_LEDC_TIMER_0,
            duty: CARRIER_DUTY_OFF, // Carrier OFF initially
            hpoint: 0,
            sleep_mode: 0,
            flags: Default::default(),
        };
        ledc_channel_config(&ch_cfg);
    }
}

pub struct CarrierManager {
    pub state: Arc<CarrierState>,
}

impl CarrierManager {
    pub fn new(config: &AppConfig) -> Self {
        let primary = config.primary();
        let state = Arc::new(CarrierState {
            is_transmitting: AtomicBool::new(false),
            active_slot_id: AtomicU8::new(primary.id),
            active_slot_name: Mutex::new(primary.name.clone()),
            active_station: Mutex::new(primary.station),
            active_time_mode: Mutex::new(primary.time_mode),
            active_gmt_offset_min: Mutex::new(primary.gmt_offset_min),
            carrier_freq_hz: AtomicU32::new(primary.station.carrier_freq_hz()),
            tick_buffer: Mutex::new([0u8; TIMEPROTO_MAX_LEVEL_BYTES]),
            current_tick_idx: AtomicUsize::new(0),
            transmit_start_sec: AtomicU32::new(0),
            transmit_duration_sec: AtomicU32::new(0),
            trigger_source: Mutex::new("standby".to_string()),
        });

        unsafe {
            GLOBAL_STATE = Some(Arc::clone(&state));
            setup_ledc_pwm(primary.station.carrier_freq_hz());

            let timer_args = esp_timer_create_args_t {
                callback: Some(on_tick_timer_callback),
                arg: core::ptr::null_mut(),
                dispatch_method: esp_idf_svc::sys::esp_timer_dispatch_t_ESP_TIMER_TASK,
                name: b"50ms_tick\0".as_ptr() as *const _,
                skip_unhandled_events: true,
            };
            esp_timer_create(&timer_args, &raw mut TIMER_HANDLE);
        }

        CarrierManager { state }
    }

    pub fn start_slot(&self, slot: &BroadcastSlot, duration_sec: Option<u32>, source: &str) {
        if self.state.is_transmitting.load(Ordering::Relaxed) {
            return;
        }

        *self.state.trigger_source.lock().unwrap() = source.to_string();

        // Lock Wi-Fi modem sleep OFF during broadcast to ensure clean power rail
        unsafe {
            esp_idf_svc::sys::esp_wifi_set_ps(esp_idf_svc::sys::wifi_ps_type_t_WIFI_PS_NONE);
        }

        let station = slot.station;
        let total_duration = duration_sec.unwrap_or(slot.broadcast_duration_min * 60);

        self.state.active_slot_id.store(slot.id, Ordering::Relaxed);
        *self.state.active_slot_name.lock().unwrap() = slot.name.clone();
        *self.state.active_station.lock().unwrap() = station;
        *self.state.active_time_mode.lock().unwrap() = slot.time_mode;
        *self.state.active_gmt_offset_min.lock().unwrap() = slot.gmt_offset_min;
        let freq = station.carrier_freq_hz();
        self.state.carrier_freq_hz.store(freq, Ordering::Relaxed);
        setup_ledc_pwm(freq);

        // Align initial frame and tick index precisely to wall-clock time
        let mut tv = esp_idf_svc::sys::timeval { tv_sec: 0, tv_usec: 0 };
        unsafe {
            esp_idf_svc::sys::gettimeofday(&mut tv, core::ptr::null_mut());
        }
        let delay_us = 50_000 - (tv.tv_usec % 50_000);
        if delay_us > 0 && delay_us < 50_000 {
            let target_us = unsafe { esp_idf_svc::sys::esp_timer_get_time() } + (delay_us as i64);
            while unsafe { esp_idf_svc::sys::esp_timer_get_time() } < target_us {}
        }

        // Re-read exact wall-clock time right at the 50ms boundary
        unsafe {
            esp_idf_svc::sys::gettimeofday(&mut tv, core::ptr::null_mut());
        }
        let clk_sec = tv.tv_sec as u32;
        let sec_in_min = (clk_sec % 60) as usize;
        let tick_in_sec = ((tv.tv_usec / 50_000) as usize).min(19);
        let now_tick_idx = sec_in_min * 20 + tick_in_sec;

        // Base the initial frame on the start of the current minute
        let minute_start_sec = (clk_sec - (clk_sec % 60)) as u64;
        let (frame, _) =
            generate_frame_for_mode(station, minute_start_sec, slot.time_mode, slot.gmt_offset_min, 0);
        let initial_tick_val = get_tick_level(&frame, now_tick_idx);
        *self.state.tick_buffer.lock().unwrap() = frame;
        self.state.transmit_start_sec.store(clk_sec, Ordering::Relaxed);
        self.state.transmit_duration_sec.store(total_duration, Ordering::Relaxed);

        // Immediately assert the current 50ms tick level and schedule next tick in 50ms
        self.state.current_tick_idx.store(now_tick_idx + 1, Ordering::Relaxed);
        self.state.is_transmitting.store(true, Ordering::SeqCst);

        unsafe {
            let duty = if initial_tick_val { CARRIER_DUTY_ON } else { CARRIER_DUTY_OFF };
            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0, duty);
            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0);

            if !TIMER_HANDLE.is_null() {
                esp_timer_start_periodic(TIMER_HANDLE, 50_000); // 50,000 us = 50 ms
            }
        }
        let mode_label = format_time_mode(slot.time_mode, slot.gmt_offset_min);
        info!(
            "[Carrier] Broadcast started: slot='{}' (#{}), {} ({} Hz, {}, total {}s, source={})",
            slot.name, slot.id, station.station_name(), freq, mode_label, total_duration, source
        );
    }

    pub fn stop(&self, modem_sleep_enabled: bool) {
        if !self.state.is_transmitting.load(Ordering::Relaxed) {
            return;
        }
        self.state.is_transmitting.store(false, Ordering::SeqCst);
        *self.state.trigger_source.lock().unwrap() = "standby".to_string();

        unsafe {
            if !TIMER_HANDLE.is_null() {
                esp_timer_stop(TIMER_HANDLE);
            }
            // Shut off carrier completely
            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0, CARRIER_DUTY_OFF);
            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_0);

            // Apply configured Wi-Fi power saving mode when returning to standby
            let ps = if modem_sleep_enabled {
                esp_idf_svc::sys::wifi_ps_type_t_WIFI_PS_MIN_MODEM
            } else {
                esp_idf_svc::sys::wifi_ps_type_t_WIFI_PS_NONE
            };
            esp_idf_svc::sys::esp_wifi_set_ps(ps);
        }
        info!("[Carrier] Broadcast stopped. Carrier OFF.");
    }

    /// Synchronize standby carrier metadata with updated primary slot configuration.
    /// No-op while a broadcast is actively transmitting.
    pub fn sync_config(&self, config: &AppConfig) {
        if self.state.is_transmitting.load(Ordering::Relaxed) {
            return;
        }
        let primary = config.primary();
        self.state.active_slot_id.store(primary.id, Ordering::Relaxed);
        *self.state.active_slot_name.lock().unwrap() = primary.name.clone();
        *self.state.active_station.lock().unwrap() = primary.station;
        *self.state.active_time_mode.lock().unwrap() = primary.time_mode;
        *self.state.active_gmt_offset_min.lock().unwrap() = primary.gmt_offset_min;
        self.state.carrier_freq_hz.store(primary.station.carrier_freq_hz(), Ordering::Relaxed);
    }
}
