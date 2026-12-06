//! Transfer policy settings are strict, bounded and absent in older configurations.
use mynou::config;
use mynou::json::{self, Value};
use mynou::torrent::{ClientIdentity, TransferPolicy};
use std::path::Path;

const FIELDS: &[&str] = &[
    "download_limit_bps",
    "upload_limit_bps",
    "seed_ratio_milli",
    "seed_time_secs",
];

fn document(text: &str) -> Value {
    json::parse(text).unwrap()
}

fn configured(field: &str, setting: Value) -> Value {
    let mut value = config::default_json();
    value.get_mut("downloads").unwrap().insert(field, setting);
    value
}

fn kept_free(value: &Value) -> Result<u64, String> {
    config::from_json(value, Path::new("."))
        .map(|configuration| configuration.downloads.min_free_bytes)
}

#[test]
fn free_space_kept_defaults_to_a_hundred_megabytes_and_is_bounded() {
    let value = config::default_json();
    let downloads = value.get("downloads").unwrap();
    let default = downloads.get("min_free_bytes").unwrap().as_u64();
    assert_eq!(default, Some(100_000_000));
    let mut legacy = config::default_json();
    let Value::Object(fields) = legacy.get_mut("downloads").unwrap() else {
        panic!("downloads object");
    };
    fields.remove("min_free_bytes");
    assert_eq!(kept_free(&legacy), Ok(100_000_000));
    let none = configured("min_free_bytes", 0_u32.into());
    assert_eq!(kept_free(&none), Ok(0));
    let petabytes = configured("min_free_bytes", Value::Number(2e15));
    assert!(kept_free(&petabytes).is_err());
    let text = configured("min_free_bytes", "10".into());
    assert!(kept_free(&text).is_err());
}

fn policy(value: &Value) -> TransferPolicy {
    config::from_json(value, Path::new("."))
        .unwrap()
        .download_policy
}

#[test]
fn default_configuration_exposes_unlimited_transfer_policy() {
    let value = config::default_json();
    let configuration = config::from_json(&value, Path::new(".")).unwrap();
    assert_eq!(configuration.download_policy, TransferPolicy::default());
    let downloads = value.get("downloads").unwrap();
    for name in ["download_limit_bps", "upload_limit_bps"] {
        assert_eq!(downloads.get(name).unwrap().as_u64(), Some(0));
    }
    for name in ["seed_ratio_milli", "seed_time_secs"] {
        assert_eq!(downloads.get(name), Some(&Value::Null));
    }
    assert!(configuration.downloads.seed);
    assert_eq!(configuration.downloads.max_active, 2);
    assert_eq!(configuration.downloads.listen_port, 6881);
}

#[test]
fn legacy_download_configuration_keeps_original_defaults() {
    let mut value = config::default_json();
    let Value::Object(downloads) = value.get_mut("downloads").unwrap() else {
        panic!("downloads object");
    };
    for name in FIELDS {
        downloads.remove(*name);
    }
    let configuration = config::from_json(&value, Path::new(".")).unwrap();
    assert_eq!(configuration.download_policy, TransferPolicy::default());
    assert!(configuration.downloads_enabled);
    assert!(configuration.downloads.seed);
    assert!(configuration.downloads.dht);
    assert!(configuration.downloads.pex);
    assert_eq!(configuration.downloads.max_active, 2);
}

#[test]
fn bandwidth_limits_accept_zero_and_both_positive_endpoints() {
    for name in ["download_limit_bps", "upload_limit_bps"] {
        for limit in [0_u32, 1, 1_073_741_824] {
            let policy = policy(&configured(name, limit.into()));
            let actual = if name == "download_limit_bps" {
                policy.download_limit_bps
            } else {
                policy.upload_limit_bps
            };
            assert_eq!(actual, u64::from(limit));
        }
    }
}

#[test]
fn bandwidth_limits_reject_non_integer_types_and_values_over_bound() {
    for name in ["download_limit_bps", "upload_limit_bps"] {
        for setting in [
            "null",
            "false",
            "[]",
            "{}",
            r#""1""#,
            "-1",
            "0.5",
            "1073741825",
            "9007199254740991",
        ] {
            assert!(
                config::from_json(&configured(name, document(setting)), Path::new(".")).is_err(),
                "invalid {name} accepted: {setting}"
            );
        }
    }
}

#[test]
fn nullable_seeding_goals_accept_supported_bounds() {
    for (name, maximum) in [
        ("seed_ratio_milli", 1_000_000_u32),
        ("seed_time_secs", 315_360_000),
    ] {
        for limit in [1_u32, maximum] {
            let policy = policy(&configured(name, limit.into()));
            let actual = if name == "seed_ratio_milli" {
                policy.seed_ratio_milli.map(u64::from)
            } else {
                policy.seed_time_secs
            };
            assert_eq!(actual, Some(u64::from(limit)));
        }
        let policy = policy(&configured(name, Value::Null));
        let actual = if name == "seed_ratio_milli" {
            policy.seed_ratio_milli.map(u64::from)
        } else {
            policy.seed_time_secs
        };
        assert_eq!(actual, None);
    }
}

#[test]
fn seeding_goals_reject_zero_non_integer_types_and_values_over_bound() {
    for (name, over_bound) in [
        ("seed_ratio_milli", "1000001"),
        ("seed_time_secs", "315360001"),
    ] {
        for setting in [
            "0",
            "-1",
            "1.5",
            "true",
            "[]",
            "{}",
            r#""1000""#,
            over_bound,
        ] {
            assert!(
                config::from_json(&configured(name, document(setting)), Path::new(".")).is_err(),
                "invalid {name} accepted: {setting}"
            );
        }
    }
}

#[test]
fn configured_policy_survives_json_roundtrip_without_changing_native_settings() {
    let mut value = config::default_json();
    let downloads = value.get_mut("downloads").unwrap();
    downloads.insert("download_limit_bps", 2_000_000_u32);
    downloads.insert("upload_limit_bps", 250_000_u32);
    downloads.insert("seed_ratio_milli", 1500_u32);
    downloads.insert("seed_time_secs", 7200_u32);
    downloads.insert("seed", false);
    downloads.insert("max_active", 5_u32);
    let parsed = json::parse(&json::stringify(&value)).unwrap();
    let configuration = config::from_json(&parsed, Path::new(".")).unwrap();
    assert_eq!(
        configuration.download_policy,
        TransferPolicy {
            download_limit_bps: 2_000_000,
            upload_limit_bps: 250_000,
            seed_ratio_milli: Some(1500),
            seed_time_secs: Some(7200),
        }
    );
    assert!(!configuration.downloads.seed);
    assert_eq!(configuration.downloads.max_active, 5);
}

#[test]
fn policy_settings_remain_strict_even_when_downloads_are_disabled() {
    let mut value = configured("seed_ratio_milli", 0_u32.into());
    value.get_mut("downloads").unwrap().insert("enabled", false);
    assert!(config::from_json(&value, Path::new(".")).is_err());
    let mut value = configured("upload_limit_bps", 1_073_741_825_u32.into());
    value.get_mut("downloads").unwrap().insert("seed", false);
    assert!(config::from_json(&value, Path::new(".")).is_err());
}

#[test]
fn unknown_transfer_fields_and_top_level_policies_are_ignored() {
    for name in [
        "download_limit",
        "upload_limits_bps",
        "seed_ratio",
        "transfer_policy",
    ] {
        let cfg = config::from_json(&configured(name, 1_u32.into()), Path::new(".")).unwrap();
        assert_eq!(cfg.download_policy, TransferPolicy::default());
    }
    let mut value = config::default_json();
    value.insert("download_policy", TransferPolicy::default().to_json());
    assert!(config::from_json(&value, Path::new(".")).is_ok());
}

fn folders(value: &Value) -> Result<config::CrossSeedFolders, String> {
    config::from_json(value, Path::new(".")).map(|loaded| loaded.cross_seed_folders)
}

#[test]
fn cross_seed_folders_are_off_by_default_and_stay_out_of_the_library() {
    assert_eq!(
        folders(&config::default_json()),
        Ok(config::CrossSeedFolders::default())
    );
    let placed = folders(&configured("cross_seed_folder", "links/".into())).unwrap();
    assert_eq!(placed.folder.as_deref(), Some("links"));
    let hash = "a".repeat(40);
    for wrong in ["", "/links", "..", "links/../other", hash.as_str()] {
        let value = configured("cross_seed_folder", wrong.into());
        assert!(folders(&value).is_err(), "{wrong}");
    }
    let scanned = json::parse(r#"["kept", "kept/", "older"]"#).unwrap();
    let listed = folders(&configured("cross_seed_scan_folders", scanned)).unwrap();
    assert_eq!(listed.scan, ["kept", "older"]);
    assert_eq!(listed.scan_interval_secs, None);
    // Neither may hold or lie in a library folder.
    for field in ["cross_seed_folder", "cross_seed_scan_folders"] {
        let folder = if field == "cross_seed_folder" {
            Value::from("media")
        } else {
            json::parse(r#"["media/movies/one"]"#).unwrap()
        };
        let mut value = configured(field, folder);
        let library = value.get_mut("library").unwrap();
        library.insert("movies_root", "downloads/media/movies");
        assert!(folders(&value).is_err(), "{field}");
    }
    let many = Value::Array((0..17).map(|n| Value::from(format!("f{n}"))).collect());
    assert!(folders(&configured("cross_seed_scan_folders", many)).is_err());
    let daily = configured("cross_seed_scan_interval_secs", 86_400_u32.into());
    assert_eq!(folders(&daily).unwrap().scan_interval_secs, Some(86_400));
    for wrong in [
        Value::from(60_u32),
        Value::from(2_592_001_u32),
        Value::from("1"),
    ] {
        let value = configured("cross_seed_scan_interval_secs", wrong);
        assert!(folders(&value).is_err());
    }
}

fn identities(value: &Value) -> Result<Vec<ClientIdentity>, String> {
    config::from_json(value, Path::new(".")).map(|loaded| loaded.client_identities)
}

/// `downloads.client_identities` with one entry for `trackers`, the user
/// agent `ExampleClient/1.0` and `fields`.
fn identity_list(trackers: &str, fields: &str) -> Value {
    let agent = r#""user_agent": "ExampleClient/1.0""#;
    let list = format!(r#"[{{"trackers": [{trackers}], {agent}, {fields}}}]"#);
    document(&list)
}

#[test]
fn client_identities_are_none_by_default_and_checked_strictly() {
    let value = config::default_json();
    let listed = value.get("downloads").unwrap().get("client_identities");
    assert_eq!(listed, Some(&Value::Array(Vec::new())));
    assert_eq!(identities(&value), Ok(Vec::new()));
    // Settings saved before client identities existed have none.
    let mut legacy = config::default_json();
    let Value::Object(fields) = legacy.get_mut("downloads").unwrap() else {
        panic!("downloads object");
    };
    fields.remove("client_identities");
    assert_eq!(identities(&legacy), Ok(Vec::new()));
    let prefix = r#""peer_id_prefix": "-XX1234-""#;
    let list = identity_list(r#""Tracker.Example""#, prefix);
    let listed = identities(&configured("client_identities", list)).unwrap();
    let expected = ClientIdentity {
        trackers: vec!["tracker.example".into()],
        user_agent: "ExampleClient/1.0".into(),
        peer_id_prefix: "-XX1234-".into(),
        client_name: None,
    };
    assert_eq!(listed, [expected]);
    let host = r#""tracker.example""#;
    for wrong in [
        Value::from("tracker.example"),
        identity_list(host, r#""client_name": null"#),
        identity_list(r#""https://tracker.example/announce""#, prefix),
        identity_list(host, r#""peer_id_prefix": "-XX1234567890-""#),
        identity_list(host, r#""peer_id_prefix": "-XX 1234-""#),
    ] {
        let value = configured("client_identities", wrong);
        let error = identities(&value).unwrap_err();
        assert!(error.contains("downloads.client_identities"), "{error}");
    }
}
