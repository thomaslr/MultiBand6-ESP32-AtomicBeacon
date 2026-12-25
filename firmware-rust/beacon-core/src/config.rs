// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! Configuration models for TimeStation MultiBand 6 Beacon.

use serde::{Deserialize, Serialize};
use crate::protocols::{TimeMode, TimeStation};

pub const MAX_SCHEDULES: usize = 6;
pub const MIN_GMT_OFFSET_MIN: i32 = -12 * 60;
pub const MAX_GMT_OFFSET_MIN: i32 = 14 * 60;
pub const MAX_DURATION_MIN: u32 = 240;
pub const MAX_SLOT_NAME_LEN: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SystemConfig {
    pub hostname: String,
    pub ntp_server: String,
}

impl Default for SystemConfig {
    fn default() -> Self {
        Self {
            hostname: "timestation".to_string(),
            ntp_server: "pool.ntp.org".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct WifiConfig {
    /// Wi-Fi Modem Sleep (false = WIFI_PS_NONE, true = WIFI_PS_MIN_MODEM)
    pub modem_sleep: bool,
    /// Transmit power level in quarter-dBm: 78 (19.5 dBm max), 68 (17 dBm), etc.
    pub tx_power: i8,
    /// Force 20 MHz (HT20) mode to reduce RF noise
    pub force_20mhz: bool,
}

impl Default for WifiConfig {
    fn default() -> Self {
        Self {
            modem_sleep: true,
            tx_power: 78,
            force_20mhz: true,
        }
    }
}

/// An independent broadcast slot with its own tower, time mode, GMT offset, and daily schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct BroadcastSlot {
    pub id: u8,
    pub name: String,
    pub station: TimeStation,
    pub time_mode: TimeMode,
    pub gmt_offset_min: i32,
    pub schedule_enabled: bool,
    pub broadcast_hour: u8,
    pub broadcast_minute: u8,
    pub broadcast_duration_min: u32,
}

impl Default for BroadcastSlot {
    fn default() -> Self {
        Self::default_primary()
    }
}

impl BroadcastSlot {
    pub fn default_primary() -> Self {
        Self {
            id: 1,
            name: "Main Nightly".to_string(),
            station: TimeStation::Bpc,
            time_mode: TimeMode::Native,
            gmt_offset_min: 0,
            schedule_enabled: true,
            broadcast_hour: 0,
            broadcast_minute: 55,
            broadcast_duration_min: 80,
        }
    }

    pub fn effective_utc_offset_sec(&self) -> i32 {
        match self.time_mode {
            TimeMode::Native => self.station.native_utc_offset_sec(),
            TimeMode::CustomGmt => self.gmt_offset_min * 60,
        }
    }

    pub fn effective_utc_offset_min(&self) -> i32 {
        self.effective_utc_offset_sec() / 60
    }

    pub fn sanitize(&mut self, fallback_id: u8) {
        if self.id == 0 {
            self.id = fallback_id.max(1);
        }
        let trimmed = self.name.trim();
        self.name = truncate_utf8(trimmed, MAX_SLOT_NAME_LEN).to_string();
        let clamped = self.gmt_offset_min.clamp(MIN_GMT_OFFSET_MIN, MAX_GMT_OFFSET_MIN);
        self.gmt_offset_min = (clamped / 15) * 15;
        self.broadcast_hour = self.broadcast_hour.min(23);
        self.broadcast_minute = self.broadcast_minute.min(59);
        self.broadcast_duration_min = self.broadcast_duration_min.clamp(1, MAX_DURATION_MIN);
    }

    pub fn utc_start_min_of_day(&self) -> u16 {
        let local_min = (self.broadcast_hour as i32) * 60 + (self.broadcast_minute as i32);
        (local_min - self.effective_utc_offset_min()).rem_euclid(1440) as u16
    }
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn next_free_id(used: &[bool; 256]) -> u8 {
    for id in 1u8..=255 {
        if !used[id as usize] {
            return id;
        }
    }
    1
}

fn normalize_slots(mut slots: Vec<BroadcastSlot>) -> Vec<BroadcastSlot> {
    if slots.is_empty() {
        return vec![BroadcastSlot::default_primary()];
    }
    slots.truncate(MAX_SCHEDULES);
    let mut used = [false; 256];
    for (idx, slot) in slots.iter_mut().enumerate() {
        let fallback_id = (idx as u8).saturating_add(1).max(1);
        slot.sanitize(fallback_id);
        if used[slot.id as usize] {
            slot.id = next_free_id(&used);
        }
        used[slot.id as usize] = true;
    }
    slots
}

/// Returns true if two enabled schedule slots overlap in UTC time on any day (handles midnight wrap).
pub fn slots_overlap_in_utc(a: &BroadcastSlot, b: &BroadcastSlot) -> bool {
    if !a.schedule_enabled || !b.schedule_enabled {
        return false;
    }
    let a_start = a.utc_start_min_of_day() as i32;
    let a_end = a_start + a.broadcast_duration_min as i32;
    let b_start = b.utc_start_min_of_day() as i32;
    let b_dur = b.broadcast_duration_min as i32;

    for shift in [-1440, 0, 1440] {
        let bs = b_start + shift;
        let be = bs + b_dur;
        if a_start < be && bs < a_end {
            return true;
        }
    }
    false
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "AppConfigRaw")]
pub struct AppConfig {
    pub schedules: Vec<BroadcastSlot>,
    pub system: SystemConfig,
    pub wifi: WifiConfig,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct AppConfigRaw {
    schedules: Option<Vec<BroadcastSlot>>,
    system: SystemConfig,
    wifi: WifiConfig,
    // Legacy single-schedule fields for seamless NVS migration
    station: Option<TimeStation>,
    offset_hours: Option<i32>,
    schedule_enabled: Option<bool>,
    broadcast_hour: Option<u8>,
    broadcast_minute: Option<u8>,
    broadcast_duration_min: Option<u32>,
}

impl From<AppConfigRaw> for AppConfig {
    fn from(raw: AppConfigRaw) -> Self {
        let schedules = match raw.schedules {
            Some(list) if !list.is_empty() => normalize_slots(list),
            _ => {
                let mut slot = BroadcastSlot::default_primary();
                if let Some(st) = raw.station {
                    slot.station = st;
                }
                if let Some(enabled) = raw.schedule_enabled {
                    slot.schedule_enabled = enabled;
                }
                if let Some(h) = raw.broadcast_hour {
                    slot.broadcast_hour = h;
                }
                if let Some(m) = raw.broadcast_minute {
                    slot.broadcast_minute = m;
                }
                if let Some(d) = raw.broadcast_duration_min {
                    slot.broadcast_duration_min = d;
                }
                if let Some(off) = raw.offset_hours {
                    if off != 0 {
                        slot.time_mode = TimeMode::CustomGmt;
                        slot.gmt_offset_min = (slot.station.native_utc_offset_sec() / 60) + (off * 60);
                    }
                }
                slot.sanitize(1);
                vec![slot]
            }
        };

        Self {
            schedules,
            system: raw.system,
            wifi: raw.wifi,
        }
    }
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schedules: vec![BroadcastSlot::default_primary()],
            system: SystemConfig::default(),
            wifi: WifiConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub enum StationInput {
    Code(u8),
    Station(TimeStation),
}

impl StationInput {
    pub fn to_station(&self) -> Option<TimeStation> {
        match self {
            StationInput::Code(code) => TimeStation::from_u8(*code),
            StationInput::Station(st) => Some(*st),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BroadcastSlotPatch {
    pub id: Option<u8>,
    pub name: Option<String>,
    pub station: Option<StationInput>,
    pub time_mode: Option<TimeMode>,
    pub gmt_offset_min: Option<i32>,
    pub schedule_enabled: Option<bool>,
    pub broadcast_time: Option<String>,
    pub broadcast_hour: Option<u8>,
    pub broadcast_minute: Option<u8>,
    pub broadcast_duration_min: Option<u32>,
}

/// Partial patch payload from REST API (`POST /api/config`)
#[derive(Debug, Clone, Default, Deserialize)]
pub struct ConfigPatch {
    pub schedules: Option<Vec<BroadcastSlotPatch>>,
    // Legacy single-schedule patch fields targeting `schedules[0]` when `schedules` is omitted
    pub station: Option<u8>,
    pub offset_hours: Option<i32>,
    pub schedule_enabled: Option<bool>,
    pub broadcast_time: Option<String>,
    pub broadcast_duration_min: Option<u32>,
    pub system: Option<SystemPatch>,
    pub wifi: Option<WifiPatch>,
}

/// Optional override payload for manual web broadcast (`POST /api/transmit`)
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
pub struct TransmitRequest {
    pub slot_id: Option<u8>,
    pub station: Option<u8>,
    pub time_mode: Option<TimeMode>,
    pub gmt_offset_min: Option<i32>,
    pub offset_hours: Option<i32>,
    pub name: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct SystemPatch {
    pub hostname: Option<String>,
    pub ntp_server: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct WifiPatch {
    pub modem_sleep: Option<bool>,
    pub tx_power: Option<i8>,
    pub force_20mhz: Option<bool>,
}

fn parse_hh_mm(t_str: &str) -> Option<(u8, u8)> {
    let mut parts = t_str.trim().split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    let h = h_str.parse::<u8>().ok()?;
    let m = m_str.parse::<u8>().ok()?;
    if h < 24 && m < 60 {
        Some((h, m))
    } else {
        None
    }
}

impl AppConfig {
    pub fn primary(&self) -> &BroadcastSlot {
        &self.schedules[0]
    }

    pub fn find_slot(&self, id: u8) -> Option<&BroadcastSlot> {
        self.schedules.iter().find(|s| s.id == id)
    }

    pub fn apply_patch(&mut self, patch: ConfigPatch) {
        if self.schedules.is_empty() {
            self.schedules.push(BroadcastSlot::default_primary());
        }

        if let Some(slot_patches) = patch.schedules {
            if !slot_patches.is_empty() {
                let mut next_slots = Vec::with_capacity(slot_patches.len().min(MAX_SCHEDULES));
                for (idx, sp) in slot_patches.into_iter().take(MAX_SCHEDULES).enumerate() {
                    let mut slot = sp
                        .id
                        .and_then(|id| self.find_slot(id).cloned())
                        .unwrap_or_else(|| BroadcastSlot {
                            id: sp.id.unwrap_or((idx as u8).saturating_add(1)),
                            name: String::new(),
                            station: TimeStation::Bpc,
                            time_mode: TimeMode::Native,
                            gmt_offset_min: 0,
                            schedule_enabled: true,
                            broadcast_hour: 1,
                            broadcast_minute: 0,
                            broadcast_duration_min: 30,
                        });
                    if let Some(id) = sp.id {
                        slot.id = id;
                    }
                    if let Some(name) = sp.name {
                        slot.name = name;
                    }
                    if let Some(st_in) = sp.station {
                        if let Some(st) = st_in.to_station() {
                            slot.station = st;
                        }
                    }
                    if let Some(mode) = sp.time_mode {
                        slot.time_mode = mode;
                    }
                    if let Some(off_min) = sp.gmt_offset_min {
                        slot.gmt_offset_min = off_min;
                    }
                    if let Some(enabled) = sp.schedule_enabled {
                        slot.schedule_enabled = enabled;
                    }
                    if let Some(t_str) = sp.broadcast_time {
                        if let Some((h, m)) = parse_hh_mm(&t_str) {
                            slot.broadcast_hour = h;
                            slot.broadcast_minute = m;
                        }
                    } else {
                        if let Some(h) = sp.broadcast_hour {
                            if h < 24 {
                                slot.broadcast_hour = h;
                            }
                        }
                        if let Some(m) = sp.broadcast_minute {
                            if m < 60 {
                                slot.broadcast_minute = m;
                            }
                        }
                    }
                    if let Some(dur) = sp.broadcast_duration_min {
                        if dur >= 1 {
                            slot.broadcast_duration_min = dur;
                        }
                    }
                    slot.sanitize((idx as u8).saturating_add(1));
                    next_slots.push(slot);
                }
                self.schedules = normalize_slots(next_slots);
            }
        } else {
            // Legacy single-schedule patch targets primary slot
            let primary = &mut self.schedules[0];
            if let Some(st_val) = patch.station {
                if let Some(st) = TimeStation::from_u8(st_val) {
                    primary.station = st;
                }
            }
            if let Some(off) = patch.offset_hours {
                if (-12..=12).contains(&off) {
                    if off == 0 {
                        primary.time_mode = TimeMode::Native;
                        primary.gmt_offset_min = 0;
                    } else {
                        primary.time_mode = TimeMode::CustomGmt;
                        primary.gmt_offset_min = (primary.station.native_utc_offset_sec() / 60) + (off * 60);
                    }
                }
            }
            if let Some(sched) = patch.schedule_enabled {
                primary.schedule_enabled = sched;
            }
            if let Some(t_str) = patch.broadcast_time {
                if let Some((h, m)) = parse_hh_mm(&t_str) {
                    primary.broadcast_hour = h;
                    primary.broadcast_minute = m;
                }
            }
            if let Some(dur) = patch.broadcast_duration_min {
                if dur >= 1 {
                    primary.broadcast_duration_min = dur;
                }
            }
            primary.sanitize(1);
        }

        if let Some(sys) = patch.system {
            if let Some(h) = sys.hostname {
                let trimmed = h.trim();
                if !trimmed.is_empty() {
                    self.system.hostname = trimmed.to_string();
                }
            }
            if let Some(ntp) = sys.ntp_server {
                let trimmed = ntp.trim();
                if !trimmed.is_empty() {
                    self.system.ntp_server = trimmed.to_string();
                }
            }
        }
        if let Some(wifi) = patch.wifi {
            if let Some(ms) = wifi.modem_sleep {
                self.wifi.modem_sleep = ms;
            }
            if let Some(tx) = wifi.tx_power {
                self.wifi.tx_power = tx;
            }
            if let Some(ht20) = wifi.force_20mhz {
                self.wifi.force_20mhz = ht20;
            }
        }
    }

    /// Build a `BroadcastSlot` for a manual web broadcast without mutating `self`.
    pub fn slot_for_manual_broadcast(&self, req: Option<&TransmitRequest>) -> BroadcastSlot {
        let mut slot = req
            .and_then(|r| r.slot_id)
            .and_then(|id| self.find_slot(id))
            .cloned()
            .unwrap_or_else(|| self.primary().clone());

        if let Some(r) = req {
            if let Some(st_val) = r.station {
                if let Some(st) = TimeStation::from_u8(st_val) {
                    slot.station = st;
                }
            }
            if let Some(mode) = r.time_mode {
                slot.time_mode = mode;
            }
            if let Some(off_min) = r.gmt_offset_min {
                if (MIN_GMT_OFFSET_MIN..=MAX_GMT_OFFSET_MIN).contains(&off_min) {
                    slot.gmt_offset_min = off_min;
                }
            } else if let Some(off_h) = r.offset_hours {
                if (-12..=12).contains(&off_h) {
                    if off_h == 0 && r.time_mode.is_none() {
                        slot.time_mode = TimeMode::Native;
                        slot.gmt_offset_min = 0;
                    } else {
                        slot.time_mode = TimeMode::CustomGmt;
                        slot.gmt_offset_min = (slot.station.native_utc_offset_sec() / 60) + (off_h * 60);
                    }
                }
            }
            if let Some(ref name) = r.name {
                slot.name = name.clone();
            }
        }

        slot.sanitize(slot.id.max(1));
        slot
    }
}
