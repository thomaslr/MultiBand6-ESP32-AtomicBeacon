// SPDX-License-Identifier: GPL-3.0-only
// Copyright (c) 2026 Robert Longbottom (@thomaslr)
// Commercial licensing available — see LICENSE for details.

//! MultiBand 6 ESP32 Beacon Core Library
//!
//! Provides atomic clock radio protocols (BPC, WWVB, MSF, DCF77, JJY),
//! date/time calendar conversions, and typed configuration schemas.

pub mod config;
pub mod datetime;
pub mod protocols;

/// Parse semver strings such as "v0.1.4" or "0.1.5" into a numeric tuple (major, minor, patch).
pub fn parse_semver(v: &str) -> (u32, u32, u32) {
    let clean = v.trim().trim_start_matches(|c| c == 'v' || c == 'V');
    let mut parts = clean.split('.').filter_map(|s| s.parse::<u32>().ok());
    (
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
        parts.next().unwrap_or(0),
    )
}

/// Compare two semver strings, returning true if `remote` is strictly newer than `local`.
pub fn is_newer_version(remote: &str, local: &str) -> bool {
    parse_semver(remote) > parse_semver(local)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        slots_overlap_in_utc, AppConfig, BroadcastSlot, BroadcastSlotPatch, ConfigPatch,
        StationInput, TransmitRequest, MAX_SCHEDULES,
    };
    use crate::protocols::{TimeMode, TimeStation};

    #[test]
    fn test_semver_parsing_and_comparison() {
        assert_eq!(parse_semver("v0.1.4"), (0, 1, 4));
        assert_eq!(parse_semver("0.1.5"), (0, 1, 5));
        assert_eq!(parse_semver("V1.2.3"), (1, 2, 3));
        assert!(is_newer_version("v0.1.5", "0.1.4"));
        assert!(is_newer_version("v1.0.0", "v0.9.9"));
        assert!(!is_newer_version("v0.1.4", "v0.1.4"));
        assert!(!is_newer_version("v0.1.3", "v0.1.4"));
    }

    #[test]
    fn test_default_wifi_config_and_nvs_serialization() {
        let def = AppConfig::default();
        assert_eq!(def.wifi.tx_power, 78);
        assert!(def.wifi.modem_sleep);
        assert!(def.wifi.force_20mhz);
        assert_eq!(def.schedules.len(), 1);
        assert_eq!(def.primary().broadcast_hour, 0);
        assert_eq!(def.primary().broadcast_minute, 55);
        assert_eq!(def.primary().broadcast_duration_min, 80);
        assert_eq!(def.primary().time_mode, TimeMode::Native);

        // Verify NVS JSON round-trip preserves user overrides
        let mut custom = def.clone();
        custom.wifi.modem_sleep = false;
        custom.wifi.tx_power = 68;
        let json = serde_json::to_string(&custom).unwrap();
        let loaded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, custom);

        // Verify legacy NVS JSON with removed carousel fields deserializes cleanly
        let legacy: AppConfig = serde_json::from_str(
            r#"{"station":"Msf","carousel_enabled":true,"carousel_mask":35,"carousel_duration_min":15}"#,
        )
        .unwrap();
        assert_eq!(legacy.primary().station, TimeStation::Msf);
    }

    #[test]
    fn test_legacy_config_migration_and_multi_schedule_roundtrip() {
        // Legacy partial config with just station migrates to Native primary slot
        let partial: AppConfig = serde_json::from_str(r#"{"station":"Wwvb"}"#).unwrap();
        assert_eq!(partial.schedules.len(), 1);
        assert_eq!(partial.primary().station, TimeStation::Wwvb);
        assert_eq!(partial.primary().time_mode, TimeMode::Native);
        assert_eq!(partial.primary().gmt_offset_min, 0);
        assert_eq!(partial.wifi.tx_power, 78);

        // Legacy config with non-zero offset_hours migrates to CustomGmt
        let legacy_off: AppConfig = serde_json::from_str(
            r#"{"station":"Jjy60","offset_hours":-1,"broadcast_hour":2,"broadcast_minute":15,"broadcast_duration_min":45}"#,
        )
        .unwrap();
        assert_eq!(legacy_off.primary().station, TimeStation::Jjy60);
        assert_eq!(legacy_off.primary().time_mode, TimeMode::CustomGmt);
        assert_eq!(legacy_off.primary().gmt_offset_min, 480); // JST (540) - 60 = UTC+8 (480)
        assert_eq!(legacy_off.primary().broadcast_hour, 2);
        assert_eq!(legacy_off.primary().broadcast_minute, 15);
        assert_eq!(legacy_off.primary().broadcast_duration_min, 45);

        // Multi-schedule round-trip with 6 slots stays compact for NVS (< 2 KB)
        let mut cfg = AppConfig::default();
        cfg.schedules = (1u8..=8)
            .map(|i| BroadcastSlot {
                id: i,
                name: format!("Very Long Slot Name Number {i} Extra Padding"),
                station: TimeStation::from_u8((i - 1) % 6).unwrap(),
                time_mode: if i % 2 == 0 {
                    TimeMode::CustomGmt
                } else {
                    TimeMode::Native
                },
                gmt_offset_min: if i == 2 { 337 } else { 9999 }, // tests 15m snap & clamp
                schedule_enabled: true,
                broadcast_hour: 29,
                broadcast_minute: 77,
                broadcast_duration_min: 999,
            })
            .collect();
        let json = serde_json::to_string(&cfg).unwrap();
        let loaded: AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded.schedules.len(), MAX_SCHEDULES);
        assert!(loaded.schedules[0].name.len() <= config::MAX_SLOT_NAME_LEN);
        assert_eq!(loaded.schedules[1].gmt_offset_min, 330); // snapped down to 15m increment
        assert_eq!(loaded.schedules[2].gmt_offset_min, config::MAX_GMT_OFFSET_MIN);
        assert_eq!(loaded.schedules[0].broadcast_hour, 23);
        assert_eq!(loaded.schedules[0].broadcast_minute, 59);
        assert_eq!(loaded.schedules[0].broadcast_duration_min, config::MAX_DURATION_MIN);

        let rt_json = serde_json::to_string(&loaded).unwrap();
        assert!(
            rt_json.len() < 3072,
            "Serialized 6-slot config unexpectedly large: {} bytes",
            rt_json.len()
        );
    }

    #[test]
    fn test_config_patch_switches_all_stations() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.primary().station, TimeStation::Bpc);

        let expected = [
            (0u8, TimeStation::Bpc),
            (1, TimeStation::Wwvb),
            (2, TimeStation::Msf),
            (3, TimeStation::Dcf77),
            (4, TimeStation::Jjy40),
            (5, TimeStation::Jjy60),
        ];

        for (code, st) in expected {
            cfg.apply_patch(ConfigPatch {
                station: Some(code),
                ..Default::default()
            });
            assert_eq!(cfg.primary().station, st);
        }

        // Out-of-range station index should be ignored
        cfg.apply_patch(ConfigPatch {
            station: Some(6),
            ..Default::default()
        });
        assert_eq!(cfg.primary().station, TimeStation::Jjy60);

        // Multi-schedule patch updates slots and enforces unique non-zero IDs
        cfg.apply_patch(ConfigPatch {
            schedules: Some(vec![
                BroadcastSlotPatch {
                    id: Some(1),
                    name: Some("Primary".to_string()),
                    station: Some(StationInput::Code(3)),
                    time_mode: Some(TimeMode::Native),
                    broadcast_time: Some("02:10".to_string()),
                    broadcast_duration_min: Some(45),
                    ..Default::default()
                },
                BroadcastSlotPatch {
                    id: Some(1), // duplicate ID gets reassigned
                    name: Some("India DCF".to_string()),
                    station: Some(StationInput::Station(TimeStation::Dcf77)),
                    time_mode: Some(TimeMode::CustomGmt),
                    gmt_offset_min: Some(330),
                    broadcast_time: Some("03:30".to_string()),
                    broadcast_duration_min: Some(30),
                    ..Default::default()
                },
            ]),
            ..Default::default()
        });
        assert_eq!(cfg.schedules.len(), 2);
        assert_eq!(cfg.schedules[0].id, 1);
        assert_ne!(cfg.schedules[1].id, 1);
        assert_eq!(cfg.schedules[1].time_mode, TimeMode::CustomGmt);
        assert_eq!(cfg.schedules[1].gmt_offset_min, 330);
    }

    #[test]
    fn test_slots_overlap_in_utc() {
        let bpc = BroadcastSlot {
            id: 1,
            name: "BPC".to_string(),
            station: TimeStation::Bpc, // UTC+8
            time_mode: TimeMode::Native,
            gmt_offset_min: 0,
            schedule_enabled: true,
            broadcast_hour: 1, // 17:00 UTC .. 18:00 UTC
            broadcast_minute: 0,
            broadcast_duration_min: 60,
        };
        let jjy_collide = BroadcastSlot {
            id: 2,
            name: "JJY".to_string(),
            station: TimeStation::Jjy60, // UTC+9
            time_mode: TimeMode::Native,
            gmt_offset_min: 0,
            schedule_enabled: true,
            broadcast_hour: 2, // 17:30 UTC .. 18:00 UTC
            broadcast_minute: 30,
            broadcast_duration_min: 30,
        };
        assert!(slots_overlap_in_utc(&bpc, &jjy_collide));

        let mut jjy_clear = jjy_collide.clone();
        jjy_clear.broadcast_hour = 3; // 18:00 UTC .. 18:30 UTC (adjacent, no overlap)
        jjy_clear.broadcast_minute = 0;
        assert!(!slots_overlap_in_utc(&bpc, &jjy_clear));

        let mut disabled = jjy_collide.clone();
        disabled.schedule_enabled = false;
        assert!(!slots_overlap_in_utc(&bpc, &disabled));

        // Midnight UTC wrap-around overlap: 23:30 UTC (60m) vs 00:15 UTC (30m)
        let wrap_a = BroadcastSlot {
            id: 3,
            name: "WrapA".to_string(),
            station: TimeStation::Msf, // UTC+0
            time_mode: TimeMode::CustomGmt,
            gmt_offset_min: 0,
            schedule_enabled: true,
            broadcast_hour: 23,
            broadcast_minute: 30,
            broadcast_duration_min: 60,
        };
        let wrap_b = BroadcastSlot {
            id: 4,
            name: "WrapB".to_string(),
            station: TimeStation::Msf,
            time_mode: TimeMode::CustomGmt,
            gmt_offset_min: 0,
            schedule_enabled: true,
            broadcast_hour: 0,
            broadcast_minute: 15,
            broadcast_duration_min: 30,
        };
        assert!(slots_overlap_in_utc(&wrap_a, &wrap_b));
    }

    #[test]
    fn test_transmit_request_with_slot_id_and_custom_gmt() {
        let mut base = AppConfig::default();
        base.schedules.push(BroadcastSlot {
            id: 2,
            name: "Spoof IST".to_string(),
            station: TimeStation::Dcf77,
            time_mode: TimeMode::CustomGmt,
            gmt_offset_min: 330,
            schedule_enabled: true,
            broadcast_hour: 3,
            broadcast_minute: 0,
            broadcast_duration_min: 30,
        });

        let by_id: TransmitRequest = serde_json::from_str(r#"{"slot_id":2}"#).unwrap();
        let resolved = base.slot_for_manual_broadcast(Some(&by_id));
        assert_eq!(resolved.id, 2);
        assert_eq!(resolved.station, TimeStation::Dcf77);
        assert_eq!(resolved.time_mode, TimeMode::CustomGmt);
        assert_eq!(resolved.gmt_offset_min, 330);

        // Fallback to primary when slot_id missing or unknown
        let unknown = TransmitRequest {
            slot_id: Some(99),
            ..Default::default()
        };
        let fallback = base.slot_for_manual_broadcast(Some(&unknown));
        assert_eq!(fallback.id, 1);
        assert_eq!(fallback.station, TimeStation::Bpc);

        // Override mode/offset without mutating base config
        let override_req = TransmitRequest {
            slot_id: Some(1),
            station: Some(1),
            time_mode: Some(TimeMode::CustomGmt),
            gmt_offset_min: Some(-300),
            offset_hours: None,
            name: Some("Temp EST".to_string()),
        };
        let over = base.slot_for_manual_broadcast(Some(&override_req));
        assert_eq!(over.station, TimeStation::Wwvb);
        assert_eq!(over.time_mode, TimeMode::CustomGmt);
        assert_eq!(over.gmt_offset_min, -300);
        assert_eq!(over.name, "Temp EST");
        assert_eq!(base.primary().station, TimeStation::Bpc);
        assert_eq!(base.primary().time_mode, TimeMode::Native);
    }
}
