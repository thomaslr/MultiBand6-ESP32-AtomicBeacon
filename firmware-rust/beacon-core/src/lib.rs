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
        let def = config::AppConfig::default();
        assert_eq!(def.wifi.tx_power, 78);
        assert!(def.wifi.modem_sleep);
        assert!(def.wifi.force_20mhz);
        assert_eq!(def.broadcast_hour, 0);
        assert_eq!(def.broadcast_minute, 55);
        assert_eq!(def.broadcast_duration_min, 80);

        // Verify NVS JSON round-trip preserves user overrides
        let mut custom = def.clone();
        custom.wifi.modem_sleep = false;
        custom.wifi.tx_power = 68;
        let json = serde_json::to_string(&custom).unwrap();
        let loaded: config::AppConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(loaded, custom);

        // Verify partial/older NVS JSON missing wifi fields falls back to new defaults
        let partial: config::AppConfig = serde_json::from_str(r#"{"station":"Wwvb"}"#).unwrap();
        assert_eq!(partial.station, protocols::TimeStation::Wwvb);
        assert_eq!(partial.wifi.tx_power, 78);
        assert!(partial.wifi.modem_sleep);
        assert!(partial.wifi.force_20mhz);

        // Verify legacy NVS JSON with removed carousel fields deserializes cleanly
        let legacy: config::AppConfig = serde_json::from_str(
            r#"{"station":"Msf","carousel_enabled":true,"carousel_mask":35,"carousel_duration_min":15}"#,
        )
        .unwrap();
        assert_eq!(legacy.station, protocols::TimeStation::Msf);
    }

    #[test]
    fn test_config_patch_switches_all_stations() {
        let mut cfg = config::AppConfig::default();
        assert_eq!(cfg.station, protocols::TimeStation::Bpc);

        let expected = [
            (0u8, protocols::TimeStation::Bpc),
            (1, protocols::TimeStation::Wwvb),
            (2, protocols::TimeStation::Msf),
            (3, protocols::TimeStation::Dcf77),
            (4, protocols::TimeStation::Jjy40),
            (5, protocols::TimeStation::Jjy60),
        ];

        for (code, st) in expected {
            cfg.apply_patch(config::ConfigPatch {
                station: Some(code),
                ..Default::default()
            });
            assert_eq!(cfg.station, st);
        }

        // Out-of-range station index should be ignored
        cfg.apply_patch(config::ConfigPatch {
            station: Some(6),
            ..Default::default()
        });
        assert_eq!(cfg.station, protocols::TimeStation::Jjy60);
    }

    #[test]
    fn test_transmit_request_and_manual_broadcast_config() {
        let empty: config::TransmitRequest = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, config::TransmitRequest::default());

        let station_only: config::TransmitRequest =
            serde_json::from_str(r#"{"station":1}"#).unwrap();
        assert_eq!(station_only.station, Some(1));
        assert_eq!(station_only.offset_hours, None);

        let with_offset: config::TransmitRequest =
            serde_json::from_str(r#"{"station":1,"offset_hours":-7}"#).unwrap();
        assert_eq!(with_offset.station, Some(1));
        assert_eq!(with_offset.offset_hours, Some(-7));

        let mut base = config::AppConfig::default();
        base.offset_hours = 2;

        // None keeps saved station & offset
        let no_override = base.for_manual_broadcast(None);
        assert_eq!(no_override.station, protocols::TimeStation::Bpc);
        assert_eq!(no_override.offset_hours, 2);

        // Valid overrides apply without mutating base
        let wwvb = base.for_manual_broadcast(Some(&with_offset));
        assert_eq!(wwvb.station, protocols::TimeStation::Wwvb);
        assert_eq!(wwvb.offset_hours, -7);
        assert_eq!(base.station, protocols::TimeStation::Bpc);
        assert_eq!(base.offset_hours, 2);

        // Invalid station / out-of-range offset are ignored
        let invalid = config::TransmitRequest {
            station: Some(99),
            offset_hours: Some(25),
        };
        let fallback = base.for_manual_broadcast(Some(&invalid));
        assert_eq!(fallback.station, protocols::TimeStation::Bpc);
        assert_eq!(fallback.offset_hours, 2);
    }
}

