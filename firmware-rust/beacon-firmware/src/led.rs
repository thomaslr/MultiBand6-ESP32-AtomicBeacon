// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! Onboard Status LED Controller with Nightstand Breathing Wave, Wi-Fi Heartbeat, and Physical Button ACK Patterns.
//!
//! ESP32-C3 SuperMini Status LED is located on GPIO 8 (Active LOW).
//! Patterns:
//! - Standby (Wi-Fi Connected): 10.0s cardiac "thump-thump" double-pulse heartbeat (100ms ON, 120ms OFF, 100ms ON at 50% brightness every 10 seconds; frozen HIGH otherwise)
//! - Standby (Wi-Fi Lost / Disconnected): 2.0s link-loss indicator (single 120ms pulse at 50% brightness every 2 seconds)
//! - Standby (AP Setup Mode): Steady 50/50 beacon blink (400ms ON / 400ms OFF at 50% brightness)
//! - Hold Confirmation (SolidOn): Crisp solid LED ON while waiting for button release before AP mode reboot/transition
//! - Button Start ACK: 3 rapid crisp blips (100ms ON / 100ms OFF x 3 = 600ms) then transitions to Breathing
//! - Button Stop ACK: 2 deliberate blinks (200ms ON / 150ms OFF x 2 = 700ms) then Standby
//! - Button Error ACK: 5 fast strobes (50ms ON / 50ms OFF x 5 = 500ms) then Standby
//! - Breathing Wave: 4.0s gentle sine wave during active RF transmission (capped at ~30% peak brightness)

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use esp_idf_svc::sys::{
    ledc_channel_config, ledc_channel_config_t, ledc_channel_t_LEDC_CHANNEL_1,
    ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_set_duty, ledc_stop, ledc_timer_bit_t_LEDC_TIMER_8_BIT,
    ledc_timer_config, ledc_timer_config_t, ledc_timer_t_LEDC_TIMER_1, ledc_update_duty,
};
use crate::pins::PIN_STATUS_LED;

const LED_BREATHE_PERIOD_MS: u32 = 4000;
const LED_MAX_BRIGHTNESS: f32 = 75.0;        // ~30% peak brightness for nightstand comfort
const LED_ACK_BRIGHTNESS: u32 = 180;         // Crisp, unmistakable brightness for button acknowledgments
const LED_HALF_BRIGHTNESS: u32 = 128;        // 50% brightness (128 / 256) for Wi-Fi heartbeat & link-lost pulses
const LED_WIFI_CONNECTED_PERIOD_MS: u32 = 10_000; // Heartbeat every 10 seconds when Wi-Fi is connected
const LED_WIFI_LOST_PERIOD_MS: u32 = 2_000;       // Single pulse every 2 seconds when Wi-Fi is lost
const LED_AP_SETUP_PERIOD_MS: u32 = 800;          // Steady 50/50 beacon blink: 400ms ON / 400ms OFF in SoftAP Setup Mode
const LED_PULSE_DURATION_MS: u32 = 120;           // Crisp 120ms pulse width

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum WifiLedMode {
    Connected,
    Disconnected,
    ApSetup,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum LedPattern {
    Standby,
    Breathing,
    SolidOn,
    ButtonStartAck(u32), // start_ms
    ButtonStopAck(u32),  // start_ms
    ButtonErrorAck(u32), // start_ms
}

pub struct StatusLed {
    pattern: Mutex<LedPattern>,
    was_transmitting: AtomicBool,
}

impl StatusLed {
    pub fn init() -> Self {
        unsafe {
            let timer_cfg = ledc_timer_config_t {
                speed_mode: ledc_mode_t_LEDC_LOW_SPEED_MODE,
                duty_resolution: ledc_timer_bit_t_LEDC_TIMER_8_BIT,
                timer_num: ledc_timer_t_LEDC_TIMER_1,
                freq_hz: 1000,
                clk_cfg: 0,
                deconfigure: false,
            };
            ledc_timer_config(&timer_cfg);

            let ch_cfg = ledc_channel_config_t {
                gpio_num: PIN_STATUS_LED,
                speed_mode: ledc_mode_t_LEDC_LOW_SPEED_MODE,
                channel: ledc_channel_t_LEDC_CHANNEL_1,
                intr_type: 0,
                timer_sel: ledc_timer_t_LEDC_TIMER_1,
                duty: 256, // 100% duty (pin held HIGH = Active-LOW LED completely OFF)
                hpoint: 0,
                sleep_mode: 0,
                flags: Default::default(),
            };
            ledc_channel_config(&ch_cfg);
            // Freeze channel at logic 1 to guarantee 0V across LED (zero glow / zero leakage)
            ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
        }
        StatusLed {
            pattern: Mutex::new(LedPattern::Standby),
            was_transmitting: AtomicBool::new(false),
        }
    }

    /// Triggers the 3-blip start acknowledgment (~600ms) when the physical sync button is pressed.
    pub fn trigger_button_start(&self, now_ms: u32) {
        if let Ok(mut pat) = self.pattern.lock() {
            *pat = LedPattern::ButtonStartAck(now_ms);
        }
    }

    /// Triggers the 2-blink stop acknowledgment (~700ms) when the sync button cancels a broadcast.
    pub fn trigger_button_stop(&self, now_ms: u32) {
        if let Ok(mut pat) = self.pattern.lock() {
            *pat = LedPattern::ButtonStopAck(now_ms);
        }
    }

    /// Triggers the 5-strobe error acknowledgment (~500ms) if the button is pressed without valid RTC time.
    pub fn trigger_button_error(&self, now_ms: u32) {
        if let Ok(mut pat) = self.pattern.lock() {
            *pat = LedPattern::ButtonErrorAck(now_ms);
        }
    }

    /// Holds the LED solid ON as confirmation feedback (e.g., 5s button hold recognized).
    pub fn set_solid_on(&self) {
        if let Ok(mut pat) = self.pattern.lock() {
            *pat = LedPattern::SolidOn;
        }
        unsafe {
            let duty = 256u32.saturating_sub(LED_ACK_BRIGHTNESS);
            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
        }
    }

    /// Returns the LED immediately to Standby (off until next Standby pulse).
    pub fn reset_to_standby(&self) {
        if let Ok(mut pat) = self.pattern.lock() {
            *pat = LedPattern::Standby;
        }
        unsafe {
            ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
        }
    }

    /// Updates status LED output based on active pattern, transmission status, and Wi-Fi link status.
    pub fn update(&self, is_transmitting: bool, wifi_mode: WifiLedMode, now_ms: u32) {
        let mut pat = match self.pattern.lock() {
            Ok(p) => *p,
            Err(_) => return,
        };

        unsafe {
            match pat {
                LedPattern::ButtonStartAck(start_ms) => {
                    let elapsed = now_ms.saturating_sub(start_ms);
                    if elapsed < 600 {
                        // 3 rapid pulses: 100ms ON / 100ms OFF x 3
                        let is_on = matches!(elapsed, 0..=99 | 200..=299 | 400..=499);
                        let duty = if is_on {
                            256u32.saturating_sub(LED_ACK_BRIGHTNESS)
                        } else {
                            256
                        };
                        ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
                        ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
                    } else {
                        // Transition to Breathing wave once the 3 blips complete
                        pat = LedPattern::Breathing;
                        if let Ok(mut p) = self.pattern.lock() {
                            *p = LedPattern::Breathing;
                        }
                    }
                }
                LedPattern::ButtonStopAck(start_ms) => {
                    let elapsed = now_ms.saturating_sub(start_ms);
                    if elapsed < 700 {
                        // 2 deliberate blinks: 200ms ON, 150ms OFF, 200ms ON, 150ms OFF
                        let is_on = matches!(elapsed, 0..=199 | 350..=549);
                        let duty = if is_on {
                            256u32.saturating_sub(LED_ACK_BRIGHTNESS)
                        } else {
                            256
                        };
                        ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
                        ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
                    } else {
                        // Transition to Standby once stop blinks complete
                        if let Ok(mut p) = self.pattern.lock() {
                            *p = LedPattern::Standby;
                        }
                        ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
                    }
                    return;
                }
                LedPattern::ButtonErrorAck(start_ms) => {
                    let elapsed = now_ms.saturating_sub(start_ms);
                    if elapsed < 500 {
                        // 5 fast strobe bursts: 50ms ON / 50ms OFF x 5
                        let is_on = (elapsed % 100) < 50;
                        let duty = if is_on {
                            256u32.saturating_sub(LED_ACK_BRIGHTNESS)
                        } else {
                            256
                        };
                        ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
                        ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
                    } else {
                        // Transition to Standby once strobe finishes
                        if let Ok(mut p) = self.pattern.lock() {
                            *p = LedPattern::Standby;
                        }
                        ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
                    }
                    return;
                }
                LedPattern::Standby => {
                    if is_transmitting {
                        // Automated or Web sync: starts breathing directly with zero start blips
                        pat = LedPattern::Breathing;
                        if let Ok(mut p) = self.pattern.lock() {
                            *p = LedPattern::Breathing;
                        }
                    } else {
                        // Standby status indicators (50% brightness = 128/256):
                        // - Wi-Fi connected: "thump-thump" double pulse every 10s (0..100ms ON, 100..220ms OFF, 220..320ms ON)
                        // - Wi-Fi lost: single pulse every 2s (0..120ms ON)
                        // - AP setup mode: steady 50/50 beacon blink (400ms ON / 400ms OFF)
                        let is_pulse_on = match wifi_mode {
                            WifiLedMode::Connected => {
                                let phase_ms = now_ms % LED_WIFI_CONNECTED_PERIOD_MS;
                                matches!(phase_ms, 0..=99 | 220..=319)
                            }
                            WifiLedMode::Disconnected => {
                                let phase_ms = now_ms % LED_WIFI_LOST_PERIOD_MS;
                                phase_ms < LED_PULSE_DURATION_MS
                            }
                            WifiLedMode::ApSetup => {
                                let phase_ms = now_ms % LED_AP_SETUP_PERIOD_MS;
                                phase_ms < (LED_AP_SETUP_PERIOD_MS / 2)
                            }
                        };

                        if is_pulse_on {
                            let duty = 256u32.saturating_sub(LED_HALF_BRIGHTNESS);
                            ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
                            ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
                        } else {
                            ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
                        }
                        return;
                    }
                }
                LedPattern::SolidOn => return,
                LedPattern::Breathing => {}
            }

            // Execute Breathing Wave when in Breathing state
            if pat == LedPattern::Breathing {
                if is_transmitting {
                    self.was_transmitting.store(true, Ordering::Relaxed);
                    let phase = ((now_ms % LED_BREATHE_PERIOD_MS) as f32 / LED_BREATHE_PERIOD_MS as f32)
                        * 2.0
                        * core::f32::consts::PI;
                    let factor = (1.0 - phase.cos()) * 0.5;
                    let brightness = (factor * factor * LED_MAX_BRIGHTNESS) as u32;
                    let duty = 256u32.saturating_sub(brightness);
                    ledc_set_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, duty);
                    ledc_update_duty(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1);
                } else if self.was_transmitting.swap(false, Ordering::Relaxed) {
                    if let Ok(mut p) = self.pattern.lock() {
                        *p = LedPattern::Standby;
                    }
                    ledc_stop(ledc_mode_t_LEDC_LOW_SPEED_MODE, ledc_channel_t_LEDC_CHANNEL_1, 1);
                }
            }
        }
    }
}
