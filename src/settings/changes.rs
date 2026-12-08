//! Which part of Mynou a saved settings document changes, and whether the
//! running engine takes the change as it runs.
//!
//! Everything named here applies live: the engine reads it from its current
//! settings at each use, or the part it concerns takes it as it runs (the
//! native client, the indexer policies, the workers that check a setting at
//! each pass). Anything else, including a setting this list does not know,
//! needs a new engine generation. The listen address applies at the next
//! start either way.
use crate::json::Value;

/// Top-level settings the engine reads at each use or each pass.
const LIVE: [&str; 10] = [
    "poll_interval_ms",
    "lease_duration_secs",
    "max_attempts",
    "minimum_seeders",
    "selection",
    "monitoring",
    "wanted",
    "series_packs",
    "updates",
    "access",
];

/// Download settings the running native client takes (see
/// `torrent::Client::reconfigure`), or that are read at each use.
const LIVE_DOWNLOADS: [&str; 10] = [
    "max_active",
    "max_seeding",
    "max_peers",
    "download_limit_bps",
    "upload_limit_bps",
    "seed_ratio_milli",
    "seed_time_secs",
    "min_free_bytes",
    "check_limit_bps",
    "cross_seed_missing_bytes",
];

/// Fields of an indexer read at each search, or, for `enabled`, applied to
/// its policy as the policy control does. The others make up its identity,
/// its feed or its session.
const LIVE_INDEXER: [&str; 7] = [
    "enabled",
    "priority",
    "minimum_seeders",
    "prefer_freeleech",
    "seed_ratio_milli",
    "seed_time_secs",
    "site_url",
];

/// What people call the settings that need a new engine.
const LABELS: [(&str, &str); 17] = [
    ("library.movies_root", "Movies folder"),
    ("library.series_root", "Series folder"),
    ("downloads.data_dir", "Download folder"),
    ("downloads.state_dir", "Transfer state folder"),
    ("downloads.enabled", "Downloads"),
    ("downloads.listen_port", "BitTorrent port"),
    ("downloads.seed", "Seeding"),
    ("downloads.dht", "DHT"),
    ("downloads.pex", "Peer exchange"),
    ("downloads.cross_seed_folder", "Cross-seed folder"),
    // A transfer that runs would show its trackers and peers two identities.
    ("downloads.client_identities", "Client identities"),
    ("workers", "Request workers"),
    ("vpn", "What goes through the VPN"),
    ("plex", "Plex"),
    ("catalog", "TMDB"),
    ("requesters", "Requesters"),
    ("irc", "IRC announces"),
];

/// Why `new` needs a new engine generation where `old` runs, one entry per
/// setting; empty when every change applies live.
pub(crate) fn restart_reasons(old: &Value, new: &Value) -> Vec<String> {
    let mut reasons = Vec::new();
    for key in changed(Some(old), Some(new)) {
        if key == "listen" || LIVE.contains(&key.as_str()) {
            continue;
        }
        if key.is_empty() {
            reasons.push("The settings document".into());
            continue;
        }
        let (before, after) = (old.get(&key), new.get(&key));
        match key.as_str() {
            "downloads" if both_objects(before, after) => {
                for field in changed(before, after) {
                    if !LIVE_DOWNLOADS.contains(&field.as_str()) {
                        reasons.push(reason(&format!("downloads.{field}")));
                    }
                }
            }
            "indexers" => indexers(before, after, &mut reasons),
            _ => reasons.push(reason(&key)),
        }
    }
    reasons
}

fn both_objects(before: Option<&Value>, after: Option<&Value>) -> bool {
    before.and_then(Value::as_object).is_some() && after.and_then(Value::as_object).is_some()
}

/// The fields that differ between two objects; a value that is not an
/// object differs as a whole, under an empty name.
fn changed(before: Option<&Value>, after: Option<&Value>) -> Vec<String> {
    if before == after {
        return Vec::new();
    }
    let (Some(before), Some(after)) = (
        before.and_then(Value::as_object),
        after.and_then(Value::as_object),
    ) else {
        return vec![String::new()];
    };
    let keys: std::collections::BTreeSet<&String> = before.keys().chain(after.keys()).collect();
    keys.into_iter()
        .filter(|key| before.get(key.as_str()) != after.get(key.as_str()))
        .cloned()
        .collect()
}

/// The settings that differ, by their place in the document, for the log.
pub(crate) fn changed_settings(old: &Value, new: &Value) -> Vec<String> {
    let mut paths = Vec::new();
    for key in changed(Some(old), Some(new)) {
        let (before, after) = (old.get(&key), new.get(&key));
        if both_objects(before, after) {
            paths.extend(
                changed(before, after)
                    .into_iter()
                    .map(|field| format!("{key}.{field}")),
            );
        } else {
            paths.push(key);
        }
    }
    paths
}

/// Indexers apply live only while the list keeps its entries in place.
fn indexers(before: Option<&Value>, after: Option<&Value>, reasons: &mut Vec<String>) {
    let empty: &[Value] = &[];
    let before = before.map_or(Some(empty), Value::as_array);
    let after = after.map_or(Some(empty), Value::as_array);
    let (Some(before), Some(after)) = (before, after) else {
        reasons.push(reason("indexers"));
        return;
    };
    if before.len() != after.len() {
        reasons.push("Indexers added or removed (indexers)".into());
        return;
    }
    for (index, (old, new)) in before.iter().zip(after).enumerate() {
        let name = new.get("name").and_then(Value::as_str).map_or_else(
            || (index + 1).to_string(),
            |name| crate::integrations::report_text(name, 64),
        );
        for field in changed(Some(old), Some(new)) {
            if !LIVE_INDEXER.contains(&field.as_str()) {
                let path = format!(
                    "indexers[{index}]{}",
                    if field.is_empty() {
                        String::new()
                    } else {
                        format!(".{field}")
                    }
                );
                reasons.push(format!("Indexer {name} ({path})"));
            }
        }
    }
}

/// A setting as people know it, with its place in the document.
fn reason(path: &str) -> String {
    match LABELS.iter().find(|(known, _)| *known == path) {
        Some((_, label)) => format!("{label} ({path})"),
        None => path.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json;

    fn document(edit: &str) -> Value {
        let mut document = crate::config::default_json();
        let edit = json::parse(edit).unwrap();
        for (key, value) in edit.as_object().unwrap() {
            match (document.get_mut(key), value) {
                (Some(Value::Object(section)), Value::Object(fields)) => {
                    for (field, value) in fields {
                        section.insert(field.clone(), value.clone());
                    }
                }
                _ => document.insert(key.clone(), value.clone()),
            }
        }
        document
    }

    fn reasons(edit: &str) -> Vec<String> {
        restart_reasons(&document("{}"), &document(edit))
    }

    #[test]
    fn common_changes_apply_live() {
        for edit in [
            r#"{"downloads":{"max_active":4,"max_seeding":3,"max_peers":20}}"#,
            r#"{"downloads":{"download_limit_bps":1000,"upload_limit_bps":2000}}"#,
            r#"{"downloads":{"seed_ratio_milli":1500,"seed_time_secs":3600}}"#,
            r#"{"downloads":{"min_free_bytes":1,"check_limit_bps":5}}"#,
            r#"{"monitoring":{"enabled":true,"search":false}}"#,
            r#"{"wanted":{"interval_secs":60}}"#,
            r#"{"series_packs":{"enabled":true},"updates":{"automatic":false}}"#,
            r#"{"poll_interval_ms":100,"max_attempts":3,"minimum_seeders":2}"#,
            // Profiles, with how they read MULTi and the languages they prefer.
            r#"{"selection":{"profiles":{"hd":{"multi_languages":["fr"],"preferred_languages":["vff"]}},"movie_profile":"hd","episode_profile":"hd"}}"#,
            // The listen address waits for the next start.
            r#"{"listen":"127.0.0.1:9999"}"#,
        ] {
            assert_eq!(reasons(edit), Vec::<String>::new(), "{edit}");
        }
    }

    #[test]
    fn other_changes_name_what_needs_a_new_engine() {
        assert_eq!(
            reasons(r#"{"downloads":{"data_dir":"elsewhere","max_active":4}}"#),
            ["Download folder (downloads.data_dir)"]
        );
        assert_eq!(
            reasons(r#"{"downloads":{"seed":false,"dht":false}}"#),
            ["DHT (downloads.dht)", "Seeding (downloads.seed)"]
        );
        assert_eq!(
            reasons(r#"{"downloads":{"client_identities":[{}]}}"#),
            ["Client identities (downloads.client_identities)"]
        );
        assert_eq!(reasons(r#"{"workers":4}"#), ["Request workers (workers)"]);
        assert_eq!(reasons(r#"{"plex":{"enabled":true}}"#), ["Plex (plex)"]);
        // Unknown settings are never taken as live.
        assert_eq!(reasons(r#"{"later":1}"#), ["later"]);
        assert_eq!(
            restart_reasons(&document("{}"), &Value::Null),
            ["The settings document"]
        );
    }

    #[test]
    fn indexers_apply_live_only_in_place_and_for_their_policy() {
        let one = |host: &str, policy: &str| {
            document(&format!(
                r#"{{"indexers":[{{"name":"Example","url":"https://{host}/api",{policy}}}]}}"#
            ))
        };
        let before = one("indexer.invalid", r#""enabled":true,"priority":1"#);
        let live = one(
            "indexer.invalid",
            r#""enabled":false,"priority":5,"minimum_seeders":3"#,
        );
        assert_eq!(restart_reasons(&before, &live), Vec::<String>::new());
        let moved = one("other.invalid", r#""enabled":true,"priority":1"#);
        assert_eq!(
            restart_reasons(&before, &moved),
            ["Indexer Example (indexers[0].url)"]
        );
        assert_eq!(
            restart_reasons(&before, &document("{}")),
            ["Indexers added or removed (indexers)"]
        );
    }

    #[test]
    fn the_log_names_each_changed_setting() {
        assert_eq!(
            changed_settings(
                &document("{}"),
                &document(r#"{"downloads":{"max_active":4},"workers":3}"#)
            ),
            ["downloads.max_active", "workers"]
        );
    }
}
