//! The client identity a transfer shows its trackers and peers: Mynou's own,
//! or one the settings give for chosen trackers.
//!
//! Some private trackers accept only the clients they list. For the trackers
//! that `downloads.client_identities` names, Mynou presents the identity set
//! there instead of its own. A transfer has one identity: when any of its
//! trackers matches an entry, all of its announces, HTTP and UDP, and all of
//! its peer connections use that entry's.
use crate::{Result, json::Value};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex},
};

/// Mynou's own name: the HTTP `User-Agent` of its announces and the `v` of
/// its extension handshakes.
pub(crate) const MYNOU: &str = concat!("Mynou/", env!("CARGO_PKG_VERSION"));
/// The start of Mynou's own peer ID.
const MYNOU_PREFIX: &[u8; 8] = b"-MY0600-";
/// Entries of `downloads.client_identities`, and host names in each.
const MAX_IDENTITIES: usize = 16;
const MAX_TRACKERS: usize = 64;
/// The longest user agent or client name, in bytes.
const MAX_NAME: usize = 128;
/// The longest peer ID prefix, in bytes: the rest comes from Mynou's own
/// random part.
const MAX_PREFIX: usize = 12;
/// What the rest of an entry's peer ID is made of, as common clients do.
const ALPHANUMERIC: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const HOST: &str = "must be a host name such as tracker.example, without scheme, port or path";
const USER_AGENT: &str =
    "user_agent takes 1 to 128 printable ASCII characters, such as ExampleClient/1.0";
const PREFIX: &str =
    "peer_id_prefix takes 1 to 12 printable ASCII characters without spaces, such as -XX1234-";
const CLIENT_NAME: &str =
    "client_name takes 1 to 128 printable ASCII characters, or null for the user agent";

/// One entry of `downloads.client_identities`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClientIdentity {
    /// Tracker host names in lower case. A tracker matches one when its host
    /// is that name or ends with a dot and that name.
    pub trackers: Vec<String>,
    /// The HTTP `User-Agent` of announces.
    pub user_agent: String,
    /// The start of the peer ID; the rest stays the same across restarts.
    pub peer_id_prefix: String,
    /// The `v` of extension handshakes; the user agent when `None`.
    pub client_name: Option<String>,
}

impl ClientIdentity {
    /// The entries of `downloads.client_identities`: none when the field is
    /// absent or null.
    pub fn list_from_json(value: Option<&Value>) -> Result<Vec<Self>> {
        let Some(value) = value.filter(|value| **value != Value::Null) else {
            return Ok(Vec::new());
        };
        let entries = value
            .as_array()
            .ok_or("Configuration: downloads.client_identities must be an array")?;
        let list = entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                Self::from_json(entry).map_err(|error| {
                    format!("Configuration: downloads.client_identities[{index}]: {error}")
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Self::validate_all(&list).map_err(|error| format!("Configuration: {error}"))?;
        Ok(list)
    }

    fn from_json(value: &Value) -> Result<Self> {
        value.as_object().ok_or("expected an object")?;
        let names = value
            .get("trackers")
            .and_then(Value::as_array)
            .ok_or("trackers must be a list of host names")?;
        let mut trackers = Vec::with_capacity(names.len());
        for (index, name) in names.iter().enumerate() {
            // The host as typed, in lower case and without a final dot.
            let name = name
                .as_str()
                .map(|name| name.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|name| host_name(name))
                .ok_or_else(|| format!("trackers[{index}] {HOST}"))?;
            if !trackers.contains(&name) {
                trackers.push(name);
            }
        }
        let text = |key: &str| match value.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(text)) => Ok(Some(text.trim().to_owned())),
            Some(_) => Err(format!("{key} must be a string")),
        };
        let identity = Self {
            trackers,
            user_agent: text("user_agent")?.ok_or(USER_AGENT)?,
            peer_id_prefix: match value.get("peer_id_prefix") {
                // Exactly as typed: a peer ID's bytes are all significant.
                Some(Value::String(prefix)) => prefix.clone(),
                _ => return Err(PREFIX.into()),
            },
            client_name: text("client_name")?,
        };
        identity.validate()?;
        Ok(identity)
    }

    /// Checks an entry as the settings are checked.
    pub fn validate(&self) -> Result<()> {
        if self.trackers.is_empty() || self.trackers.len() > MAX_TRACKERS {
            return Err(format!("trackers takes 1 to {MAX_TRACKERS} host names"));
        }
        if let Some(index) = self.trackers.iter().position(|name| !host_name(name)) {
            return Err(format!("trackers[{index}] {HOST}"));
        }
        if !printable(&self.user_agent) {
            return Err(USER_AGENT.into());
        }
        let prefix = self.peer_id_prefix.as_bytes();
        if prefix.is_empty()
            || prefix.len() > MAX_PREFIX
            || !prefix.iter().all(u8::is_ascii_graphic)
        {
            return Err(PREFIX.into());
        }
        let name = self.client_name.as_deref();
        if name.is_some_and(|name| !printable(name)) {
            return Err(CLIENT_NAME.into());
        }
        Ok(())
    }

    /// Checks a whole list, as `downloads.client_identities` holds it.
    pub fn validate_all(list: &[Self]) -> Result<()> {
        if list.len() > MAX_IDENTITIES {
            return Err(format!(
                "downloads.client_identities holds at most {MAX_IDENTITIES} entries"
            ));
        }
        for (index, identity) in list.iter().enumerate() {
            identity
                .validate()
                .map_err(|error| format!("downloads.client_identities[{index}]: {error}"))?;
        }
        Ok(())
    }
}

/// A host name in lower case: dot-separated labels of letters, digits and
/// inner hyphens. IPv4 addresses are written the same way.
fn host_name(name: &str) -> bool {
    let label = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-')
    };
    name.len() <= 253 && name.split('.').all(label)
}

/// From 1 to 128 printable ASCII characters, spaces included.
fn printable(text: &str) -> bool {
    let shown = |byte: u8| byte == b' ' || byte.is_ascii_graphic();
    !text.trim().is_empty() && text.len() <= MAX_NAME && text.bytes().all(shown)
}

/// The host of an announce URL in lower case. `None` for an IPv6 address,
/// which no entry names, or a URL without a host.
fn announce_host(url: &str) -> Option<String> {
    let (_, rest) = url.split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let host = authority.rsplit('@').next()?;
    if host.starts_with('[') {
        return None;
    }
    let host = host.split(':').next()?.trim_end_matches('.');
    (!host.is_empty()).then(|| host.to_ascii_lowercase())
}

/// Whether `host` is `name` or one of its subdomains.
fn matches(host: &str, name: &str) -> bool {
    host.strip_suffix(name)
        .is_some_and(|rest| rest.is_empty() || rest.ends_with('.'))
}

/// What one transfer shows its trackers and peers.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Identity {
    pub peer_id: [u8; 20],
    /// The HTTP `User-Agent` of announces; `None` keeps Mynou's own.
    pub user_agent: Option<String>,
    /// The `v` of extension handshakes.
    pub client_name: String,
    /// The entry of `downloads.client_identities` it comes from; `None` for
    /// Mynou's own.
    pub entry: Option<usize>,
}

/// Mynou's own identity and the settings' entries, made once per client.
pub(crate) struct Identities {
    own: Arc<Identity>,
    /// Each entry's host names and identity, in the settings' order.
    entries: Vec<(Vec<String>, Arc<Identity>)>,
    /// Transfers already reported for matching several entries.
    warned: Mutex<BTreeSet<String>>,
}

impl Identities {
    /// `random` is the part of the peer ID kept across restarts. Each entry's
    /// peer ID is its prefix and letters and digits drawn from `random`: it
    /// stays the same across restarts, and does not show Mynou's own.
    pub fn new(settings: &[ClientIdentity], random: &[u8; 12]) -> Self {
        let mut peer_id = [0; 20];
        peer_id[..MYNOU_PREFIX.len()].copy_from_slice(MYNOU_PREFIX);
        peer_id[MYNOU_PREFIX.len()..].copy_from_slice(random);
        let own = Arc::new(Identity {
            peer_id,
            user_agent: None,
            client_name: MYNOU.to_owned(),
            entry: None,
        });
        let drawn = crate::crypto::hmac_sha256(random, b"Mynou client identity");
        let entries = settings
            .iter()
            .enumerate()
            .map(|(index, setting)| {
                let prefix = setting.peer_id_prefix.as_bytes();
                let prefix = &prefix[..prefix.len().min(MAX_PREFIX)];
                let mut peer_id = [0; 20];
                peer_id[..prefix.len()].copy_from_slice(prefix);
                for (byte, value) in peer_id[prefix.len()..].iter_mut().zip(drawn) {
                    *byte = ALPHANUMERIC[usize::from(value) % ALPHANUMERIC.len()];
                }
                let identity = Identity {
                    peer_id,
                    user_agent: Some(setting.user_agent.clone()),
                    client_name: setting
                        .client_name
                        .clone()
                        .unwrap_or_else(|| setting.user_agent.clone()),
                    entry: Some(index),
                };
                (setting.trackers.clone(), Arc::new(identity))
            })
            .collect();
        Self {
            own,
            entries,
            warned: Mutex::new(BTreeSet::new()),
        }
    }

    /// Mynou's own identity, which every transfer has without an entry.
    #[cfg(test)]
    pub fn own(&self) -> &Arc<Identity> {
        &self.own
    }

    /// The identity of transfer `id`, whose trackers are `urls`: that of the
    /// first entry naming the host of any of them, else Mynou's own. A
    /// transfer that several entries match is reported once.
    pub fn of<'a>(&self, id: &str, urls: impl IntoIterator<Item = &'a str>) -> Arc<Identity> {
        if self.entries.is_empty() {
            return self.own.clone();
        }
        let hosts: Vec<String> = urls.into_iter().filter_map(announce_host).collect();
        let mut matching = self
            .entries
            .iter()
            .filter(|(names, _)| {
                hosts
                    .iter()
                    .any(|host| names.iter().any(|name| matches(host, name)))
            })
            .map(|(_, identity)| identity);
        let Some(first) = matching.next() else {
            return self.own.clone();
        };
        if let Some(second) = matching.next()
            && self
                .warned
                .lock()
                .is_ok_and(|mut warned| warned.insert(id.to_owned()))
        {
            let number = |identity: &Identity| identity.entry.map_or(0, |entry| entry + 1);
            crate::warn!(
                "Transfer {id}: its trackers match client identities {} and {} of Settings, Downloads; it uses {}, the first",
                number(first),
                number(second),
                number(first)
            );
        }
        first.clone()
    }

    /// What the transfer details say of an identity: null for Mynou's own,
    /// else the entry's position in the settings, from 0, and its host
    /// names. Never what the identity sends.
    pub fn report(&self, identity: &Identity) -> Value {
        let Some(index) = identity.entry else {
            return Value::Null;
        };
        let mut trackers = Vec::new();
        if let Some((names, _)) = self.entries.get(index) {
            trackers.extend(names.iter().map(|name| Value::from(name.as_str())));
        }
        let mut value = Value::object();
        value.insert("index", Value::Number(index as f64));
        value.insert("trackers", Value::Array(trackers));
        value
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(trackers: &[&str], prefix: &str) -> ClientIdentity {
        ClientIdentity {
            trackers: trackers.iter().map(|name| (*name).to_owned()).collect(),
            user_agent: "ExampleClient/1.0".into(),
            peer_id_prefix: prefix.into(),
            client_name: None,
        }
    }

    #[test]
    fn a_host_matches_its_name_and_the_names_subdomains_only() {
        assert!(matches("tracker.example", "tracker.example"));
        assert!(matches("tracker.example", "example"));
        assert!(matches("a.b.tracker.example", "tracker.example"));
        assert!(!matches("othertracker.example", "tracker.example"));
        assert!(!matches("tracker.example", "a.tracker.example"));
        assert!(!matches("tracker.example.org", "tracker.example"));
        let host = announce_host;
        let url = "https://user:pass@Tracker.Example.:8443/a/announce?id=x";
        assert_eq!(host(url).as_deref(), Some("tracker.example"));
        let url = "udp://tracker.example:6969";
        assert_eq!(host(url).as_deref(), Some("tracker.example"));
        let url = "http://127.0.0.1/announce";
        assert_eq!(host(url).as_deref(), Some("127.0.0.1"));
        assert_eq!(host("http://[::1]:80/announce"), None);
        assert_eq!(host("tracker.example/announce"), None);
        assert_eq!(host("http:///announce"), None);
    }

    #[test]
    fn a_transfer_takes_the_first_matching_entry_or_mynous_own() {
        let settings = [
            entry(&["example.org"], "-XX1234-"),
            entry(&["tracker.example.org", "tracker.example"], "-YY1234-"),
        ];
        let identities = Identities::new(&settings, &[7; 12]);
        let of = |urls: &[&str]| identities.of("ab", urls.iter().copied());
        let own = of(&["http://other.example/announce"]);
        assert_eq!(own.entry, None);
        assert!(own.peer_id.starts_with(b"-MY0600-"));
        assert_eq!(own.peer_id[8..], [7; 12]);
        assert_eq!(own.client_name, MYNOU);
        assert_eq!(own.user_agent, None);
        assert!(Arc::ptr_eq(&of(&[]), identities.own()));
        // Any tracker of the transfer decides, for all of them.
        let second = of(&["http://other.example/a", "udp://tracker.example:80"]);
        assert_eq!(second.entry, Some(1));
        assert!(second.peer_id.starts_with(b"-YY1234-"));
        // Both entries match: the first in the list wins, every time.
        let both = ["https://tracker.example.org/announce"];
        for _ in 0..3 {
            let first = of(&both);
            assert_eq!(first.entry, Some(0));
            assert!(first.peer_id.starts_with(b"-XX1234-"));
            assert_eq!(first.user_agent.as_deref(), Some("ExampleClient/1.0"));
            assert_eq!(first.client_name, "ExampleClient/1.0");
        }
        // Reported once.
        assert_eq!(identities.warned.lock().unwrap().len(), 1);
        let report = identities.report(&of(&both));
        assert_eq!(report.get("index").and_then(Value::as_u64), Some(0));
        let names = report.get("trackers").and_then(Value::as_array);
        assert_eq!(names, Some(&[Value::from("example.org")][..]));
        assert_eq!(identities.report(&own), Value::Null);
    }

    #[test]
    fn an_entrys_peer_id_keeps_its_prefix_and_letters_and_digits() {
        let random = [200; 12];
        let settings = [
            entry(&["tracker.example"], "-XX1234-"),
            entry(&["a.example"], "Q"),
        ];
        let identities = Identities::new(&settings, &random);
        let again = Identities::new(&settings, &random);
        for (index, prefix) in [(0, &b"-XX1234-"[..]), (1, &b"Q"[..])] {
            let id = identities.entries[index].1.peer_id;
            assert!(id.starts_with(prefix));
            assert!(id[prefix.len()..].iter().all(u8::is_ascii_alphanumeric));
            // The same random part, the same peer ID.
            assert_eq!(again.entries[index].1.peer_id, id);
            // Mynou's own random bytes do not show.
            assert_ne!(id[8..], random);
        }
        let other = Identities::new(&settings, &[201; 12]);
        assert_ne!(other.entries[0].1.peer_id, identities.entries[0].1.peer_id);
    }

    fn parse(text: &str) -> Result<Vec<ClientIdentity>> {
        ClientIdentity::list_from_json(Some(&crate::json::parse(text).unwrap()))
    }

    /// The list of one entry with these JSON fields besides its trackers.
    fn one(trackers: &str, fields: &str) -> String {
        format!(r#"[{{"trackers": {trackers}, {fields}}}]"#)
    }

    /// The trackers of an entry, as JSON.
    const HOSTS: &str = r#"["a.example"]"#;

    /// Fields of a valid entry besides its trackers.
    const VALID: &str = r#""user_agent": "ExampleClient/1.0", "peer_id_prefix": "-XX1234-""#;

    fn refused(text: &str, reason: &str) {
        let error = parse(text).unwrap_err();
        assert!(error.starts_with("Configuration: "), "{error}");
        assert!(error.contains(reason), "{text}: {error}");
    }

    #[test]
    fn settings_are_read_in_lower_case_without_repeats() {
        assert_eq!(ClientIdentity::list_from_json(None), Ok(Vec::new()));
        assert_eq!(parse("null"), Ok(Vec::new()));
        assert_eq!(parse("[]"), Ok(Vec::new()));
        let trackers = r#"[" Tracker.Example. ", "tracker.example", "192.0.2.1"]"#;
        let named = format!(r#"{VALID}, "client_name": "Example Client 1.0""#);
        let parsed = parse(&one(trackers, &named)).unwrap();
        let expected = ClientIdentity {
            trackers: vec!["tracker.example".into(), "192.0.2.1".into()],
            user_agent: "ExampleClient/1.0".into(),
            peer_id_prefix: "-XX1234-".into(),
            client_name: Some("Example Client 1.0".into()),
        };
        assert_eq!(parsed, [expected]);
        // A null client name is the user agent's.
        let unnamed = format!(r#"{VALID}, "client_name": null"#);
        let parsed = parse(&one(HOSTS, &unnamed)).unwrap();
        assert_eq!(parsed[0].client_name, None);
    }

    #[test]
    fn settings_are_checked_strictly() {
        refused("{}", "must be an array");
        refused("[1]", "expected an object");
        refused(&format!("[{{{VALID}}}]"), "trackers must be a list");
        refused(&one("[]", VALID), "1 to 64 host names");
        for wrong in [
            "1",
            r#""""#,
            r#""https://tracker.example""#,
            r#""tracker.example:80""#,
            r#""tracker.example/a""#,
            r#""*.example""#,
            r#""-a.example""#,
            r#""a..example""#,
            r#""tracker_1.example""#,
        ] {
            refused(&one(&format!("[{wrong}]"), VALID), "trackers[0] must be");
        }
        let long = format!(r#"["a.example", "{}.example"]"#, "a".repeat(64));
        refused(&one(&long, VALID), "trackers[1] must be");
        let prefix = r#""peer_id_prefix": "-XX1234-""#;
        for agent in [
            String::new(),
            r#", "user_agent": " ""#.into(),
            format!(r#", "user_agent": "{}""#, "a".repeat(129)),
            ", \"user_agent\": \"Example\u{e9}\"".into(),
            r#", "user_agent": "A\r\nB: c""#.into(),
        ] {
            let fields = format!("{prefix}{agent}");
            refused(&one(HOSTS, &fields), "user_agent takes");
        }
        let fields = format!(r#""user_agent": 1, {prefix}"#);
        refused(&one(HOSTS, &fields), "user_agent must be a string");
        let agent = r#""user_agent": "ExampleClient/1.0""#;
        for wrong in ["", r#", "peer_id_prefix": """#, r#", "peer_id_prefix": 1"#] {
            let fields = format!("{agent}{wrong}");
            refused(&one(HOSTS, &fields), "peer_id_prefix takes");
        }
        for wrong in ["-XX 234-", "-XX1234567890-", "-XX\u{e9}-"] {
            let fields = format!(r#"{agent}, "peer_id_prefix": "{wrong}""#);
            refused(&one(HOSTS, &fields), "peer_id_prefix takes");
        }
        let fields = format!(r#"{VALID}, "client_name": """#);
        refused(&one(HOSTS, &fields), "client_name takes");
        let fields = format!(r#"{VALID}, "client_name": 2"#);
        refused(&one(HOSTS, &fields), "client_name must be a string");
        let list = one(HOSTS, VALID);
        let item = &list[1..list.len() - 1];
        let many = format!("[{}]", [item; 17].join(","));
        refused(&many, "at most 16 entries");
        let sixteen = format!("[{}]", [item; 16].join(","));
        assert_eq!(parse(&sixteen).unwrap().len(), 16);
        // A value given in code is checked as the settings are.
        let mut long = entry(&["a.example"], "-XX1234-");
        assert_eq!(long.validate(), Ok(()));
        long.peer_id_prefix = "x".repeat(13);
        assert!(ClientIdentity::validate_all(&[long]).is_err());
    }
}
