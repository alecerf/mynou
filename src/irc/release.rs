//! Announcements that name a release and where to download it. A declarative
//! pattern reads the line, and a URL template whose host the configuration
//! fixes builds the download link, completed by an optional secret. The release
//! then joins the feed watch of the indexer the source names, as if that feed
//! had listed it: the same wanted titles, upgrades and profiles decide.
use super::{Source, format::formatting};
use crate::{
    Result,
    engine::Engine,
    integrations::{FeedEntry, Release},
    json::Value,
};
use std::collections::{BTreeMap, BTreeSet};

const MAX_PATTERN: usize = 512;
const MAX_TEMPLATE: usize = 1024;
const MAX_FIELDS: usize = 16;
const MAX_CATEGORIES: usize = 32;
const MAX_TITLE: usize = 512;
/// The longest field or secret a download link takes.
const MAX_VALUE: usize = 256;
/// The template placeholder the secret fills.
const SECRET: &str = "secret";
const PATTERN: &str = "IRC: invalid release pattern ({title} once, text between fields)";
const TEMPLATE: &str = "IRC: invalid download_url (https, fixed host, pattern fields, {secret})";
/// Error before connecting when the download link's secret is not saved.
pub(crate) const CREDENTIAL: &str = "IRC: the download link's secret is unavailable or invalid";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Part {
    Text(String),
    /// A named field, or `None` for text that is skipped.
    Field(Option<String>),
}

/// `announcement_format` of type `release`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Format {
    /// The stable ID of the watched indexer whose feed the releases join.
    pub indexer: String,
    pattern: String,
    parts: Vec<Part>,
    download_url: String,
    secret_env: Option<String>,
    categories: Vec<String>,
}

fn field_name(s: &str) -> bool {
    (1..=32).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
}

/// Text and `{field}` placeholders, `{*}` for text to skip. Two fields always
/// have text between them, so a line matches in one pass.
fn parts(pattern: &str) -> Result<Vec<Part>> {
    let mut parts = Vec::new();
    let mut names = BTreeSet::new();
    let mut rest = pattern;
    while !rest.is_empty() {
        if let Some(tail) = rest.strip_prefix('{') {
            let (name, tail) = tail.split_once('}').ok_or(PATTERN)?;
            if matches!(parts.last(), Some(Part::Field(_))) {
                return Err(PATTERN.into());
            }
            if name == "*" {
                parts.push(Part::Field(None));
            } else if field_name(name) && name != SECRET && names.insert(name) {
                parts.push(Part::Field(Some(name.to_owned())));
            } else {
                return Err(PATTERN.into());
            }
            rest = tail;
        } else {
            let end = rest.find('{').unwrap_or(rest.len());
            if rest[..end].contains('}') {
                return Err(PATTERN.into());
            }
            parts.push(Part::Text(rest[..end].to_owned()));
            rest = &rest[end..];
        }
    }
    if !names.contains("title") || names.len() > MAX_FIELDS {
        return Err(PATTERN.into());
    }
    Ok(parts)
}

/// Each field ends where the text after it first appears, and the pattern's
/// last text ends the line. There is no backtracking: one pass decides.
fn capture<'a>(parts: &'a [Part], line: &'a str) -> Option<BTreeMap<&'a str, &'a str>> {
    let mut rest = line;
    let mut fields = BTreeMap::new();
    for (at, part) in parts.iter().enumerate() {
        match part {
            Part::Text(text) => rest = rest.strip_prefix(text.as_str())?,
            Part::Field(name) => {
                let end = match parts.get(at + 1) {
                    None => rest.len(),
                    Some(Part::Text(next)) if at + 2 == parts.len() => {
                        rest.strip_suffix(next.as_str())?.len()
                    }
                    Some(Part::Text(next)) => rest.find(next.as_str())?,
                    Some(Part::Field(_)) => return None,
                };
                let (value, tail) = rest.split_at(end);
                rest = tail;
                if let Some(name) = name {
                    if value.trim().is_empty() {
                        return None;
                    }
                    fields.insert(name.as_str(), value.trim());
                }
            }
        }
    }
    rest.is_empty().then_some(fields)
}

/// Letters, digits and `-._~`: a value that needs no escaping in a link.
fn plain(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_VALUE
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._~".contains(&b))
}

/// The template with each `{name}` replaced; `None` when a value is missing or
/// would need escaping.
fn render(template: &str, value: &dyn Fn(&str) -> Option<String>) -> Option<String> {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let (name, tail) = rest[start + 1..].split_once('}')?;
        let text = value(name).filter(|text| plain(text))?;
        out.push_str(&text);
        rest = tail;
    }
    out.push_str(rest);
    Some(out)
}

/// A value every placeholder accepts, to check what a template builds.
fn sample(name: &str) -> Option<String> {
    Some(if name == SECRET { "key" } else { "1" }.to_owned())
}

/// An HTTPS link (HTTP only to a loopback IP) whose scheme and host are fixed:
/// placeholders name fields of the pattern, and `{secret}` appears once
/// exactly when a secret is configured.
fn template(url: &str, names: &BTreeSet<&str>, secret: bool) -> Result<()> {
    if url.len() > MAX_TEMPLATE || url.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(TEMPLATE.into());
    }
    let after = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"))
        .ok_or(TEMPLATE)?;
    let host = after.find('/').ok_or(TEMPLATE)?;
    if after[..host].contains(['{', '}']) {
        return Err(TEMPLATE.into());
    }
    let mut secrets = 0;
    let mut rest = &after[host..];
    while let Some(start) = rest.find('{') {
        let (name, tail) = rest[start + 1..].split_once('}').ok_or(TEMPLATE)?;
        if rest[..start].contains('}') || name.contains('{') {
            return Err(TEMPLATE.into());
        }
        if name == SECRET {
            secrets += 1;
        } else if !names.contains(name) {
            return Err(TEMPLATE.into());
        }
        rest = tail;
    }
    if rest.contains('}') || secrets != usize::from(secret) {
        return Err(TEMPLATE.into());
    }
    let example = render(url, &sample).ok_or(TEMPLATE)?;
    let parsed = crate::net::parse_url(&example).map_err(|_| TEMPLATE)?;
    let loopback = parsed
        .host
        .parse::<std::net::IpAddr>()
        .is_ok_and(|ip| ip.is_loopback());
    let plain_http = example.starts_with("http://") && !loopback;
    let checked = crate::integrations::acquisition_url(&example, "").ok();
    if plain_http || checked.as_deref() != Some(example.as_str()) {
        return Err(TEMPLATE.into());
    }
    Ok(())
}

fn label(s: &str) -> bool {
    !s.is_empty() && s.len() <= 64 && s.trim() == s && !s.chars().any(char::is_control)
}

/// `1.21 GiB`, `700 MB`, `512KiB`: binary units count 1024, decimal ones 1000.
fn size(text: &str) -> Option<u64> {
    let split = text.find(|c: char| !(c.is_ascii_digit() || c == '.'))?;
    let (number, unit) = text.split_at(split);
    let scale: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "b" => 1,
        "kb" => 1_000,
        "kib" => 1 << 10,
        "mb" => 1_000_000,
        "mib" => 1 << 20,
        "gb" => 1_000_000_000,
        "gib" => 1 << 30,
        "tb" => 1_000_000_000_000,
        "tib" => 1 << 40,
        _ => return None,
    };
    if number.is_empty()
        || number.starts_with('.')
        || number.ends_with('.')
        || number.matches('.').count() > 1
    {
        return None;
    }
    let bytes = number.parse::<f64>().ok()? * scale as f64;
    if bytes.is_finite() && (1.0..1e15).contains(&bytes) {
        Some(bytes.round() as u64)
    } else {
        None
    }
}

/// A freeleech percentage: only 100 makes a release free.
fn freeleech(text: &str) -> Option<bool> {
    let percent = text.trim_end_matches('%').trim();
    if percent.is_empty() || percent.len() > 3 || !percent.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n = percent.parse::<u32>().ok()?;
    (n <= 100).then_some(n == 100)
}

/// What one announcement says; its link is built only to queue it.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Announced {
    title: String,
    category: Option<String>,
    size: Option<u64>,
    freeleech: Option<bool>,
    fields: BTreeMap<String, String>,
}
impl Announced {
    fn to_json(&self) -> Value {
        let mut v = Value::object();
        v.insert("title", self.title.clone());
        let category = self.category.clone().map_or(Value::Null, Value::from);
        v.insert("category", category);
        let size = self.size.map_or(Value::Null, |n| n.to_string().into());
        v.insert("size_bytes", size);
        let freeleech = self.freeleech.map_or(Value::Null, Value::from);
        v.insert("freeleech", freeleech);
        let fields = self
            .fields
            .iter()
            .map(|(name, value)| (name.clone(), Value::from(value.clone())))
            .collect();
        v.insert("fields", Value::Object(fields));
        v
    }
}

impl Format {
    pub(crate) fn from_json(v: &Value) -> Result<Self> {
        super::only(
            v,
            &[
                "type",
                "indexer",
                "pattern",
                "download_url",
                "secret_env",
                "categories",
            ],
        )?;
        let indexer = super::text(v, "indexer")?;
        let pattern = super::text(v, "pattern")?;
        let download_url = super::text(v, "download_url")?;
        let secret_env = super::variable(v, "secret_env")?;
        if !super::valid_id(&indexer) {
            return Err("IRC: a release format names its indexer by its stable id".into());
        }
        if pattern.len() > MAX_PATTERN
            || pattern.trim() != pattern
            || pattern.chars().any(char::is_control)
        {
            return Err(PATTERN.into());
        }
        let parts = parts(&pattern)?;
        let names: BTreeSet<&str> = parts
            .iter()
            .filter_map(|part| match part {
                Part::Field(Some(name)) => Some(name.as_str()),
                _ => None,
            })
            .collect();
        template(&download_url, &names, secret_env.is_some())?;
        let mut categories = Vec::new();
        if let Some(list) = v.get("categories") {
            let list = list
                .as_array()
                .filter(|a| (1..=MAX_CATEGORIES).contains(&a.len()))
                .ok_or("IRC: release categories are a list of 1 to 32 names")?;
            let mut seen = BTreeSet::new();
            for category in list {
                let category = category
                    .as_str()
                    .filter(|s| label(s))
                    .ok_or("IRC: invalid release category")?;
                if !seen.insert(category.to_ascii_lowercase()) {
                    return Err("IRC: duplicate release category".into());
                }
                categories.push(category.to_owned());
            }
            if !names.contains("category") {
                return Err("IRC: release categories need a {category} field".into());
            }
        }
        Ok(Self {
            indexer,
            pattern,
            parts,
            download_url,
            secret_env,
            categories,
        })
    }
    pub(crate) fn configuration(&self) -> Value {
        let mut v = Value::object();
        v.insert("type", "release");
        v.insert("indexer", self.indexer.clone());
        v.insert("pattern", self.pattern.clone());
        v.insert("download_url", self.download_url.clone());
        if let Some(name) = &self.secret_env {
            v.insert("secret_env", name.clone());
        }
        if !self.categories.is_empty() {
            let list = self.categories.iter().cloned().map(Value::from).collect();
            v.insert("categories", Value::Array(list));
        }
        v
    }
    /// The line without formatting codes; a line that cannot be one is skipped.
    pub(crate) fn payload(&self, line: &str) -> Option<String> {
        let clean = formatting(line).ok()?;
        let clean = clean.trim();
        (!clean.is_empty()).then(|| clean.to_owned())
    }
    /// The announcement a line holds, or `None` when it is not one.
    fn read(&self, line: &str) -> Option<Announced> {
        let fields = capture(&self.parts, line)?;
        let title = *fields.get("title")?;
        let lower = title.to_ascii_lowercase();
        let forbidden = ["://", "magnet:", "passkey=", "token=", "apikey="];
        if title.len() > MAX_TITLE
            || title.chars().any(char::is_control)
            || forbidden.iter().any(|s| lower.contains(s))
        {
            return None;
        }
        Some(Announced {
            title: title.to_owned(),
            category: fields.get("category").copied().map(str::to_owned),
            size: fields.get("size").copied().and_then(size),
            freeleech: fields.get("freeleech").copied().and_then(freeleech),
            fields: fields
                .iter()
                .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
                .collect(),
        })
    }
    /// Whether the announcement's category is followed: all are without a list.
    fn follows(&self, a: &Announced) -> bool {
        if self.categories.is_empty() {
            return true;
        }
        let Some(category) = &a.category else {
            return false;
        };
        let followed = |k: &String| k.eq_ignore_ascii_case(category);
        self.categories.iter().any(followed)
    }
    fn secret(&self) -> Result<Option<String>> {
        let Some(name) = &self.secret_env else {
            return Ok(None);
        };
        match crate::config::secret(name) {
            Ok(value) if plain(&value) => Ok(Some(value)),
            _ => Err(CREDENTIAL.into()),
        }
    }
    /// Fails before connecting when the secret of the download link is missing.
    pub(crate) fn credential(&self) -> Result<()> {
        self.secret().map(|_| ())
    }
    /// The release as a feed entry of the indexer. Its link may hold the
    /// secret, so it goes only where feed links go: never to a report.
    fn entry(&self, a: &Announced) -> Result<FeedEntry> {
        let secret = self.secret()?;
        let value = |name: &str| {
            if name == SECRET {
                secret.clone()
            } else {
                a.fields.get(name).cloned()
            }
        };
        let Some(url) = render(&self.download_url, &value) else {
            return Err("IRC: an announced field cannot go in the download link".into());
        };
        let release = Release {
            title: a.title.clone(),
            url,
            // The uploader seeds what it announces.
            seeders: 1,
            size: a.size,
            freeleech: a.freeleech,
        };
        let entry = FeedEntry {
            id: crate::integrations::entry_identity(None, &release),
            release,
        };
        if !crate::indexers::feed::generation::capturable(&entry) {
            return Err("IRC: the announced release exceeds feed bounds".into());
        }
        Ok(entry)
    }
}

/// Why a source with a release format failed, for its health.
pub(crate) fn failure(source: &Source, error: &str) -> Option<(&'static str, String)> {
    let name = source.announcement_release.as_ref()?.secret_env.as_ref()?;
    (error == CREDENTIAL).then(|| {
        (
            "download_secret_unavailable",
            format!("the secret {name} that completes download links is not saved"),
        )
    })
}

impl Engine {
    /// Hands one announced line to the feed watch of its indexer. Returns a
    /// fixed outcome: `queued`, `duplicate`, `ignored` (a category that is not
    /// followed, downloads off, or an indexer that is not watched),
    /// `unmatched` or `rejected`. Nothing is fetched, stored or logged here.
    pub(crate) fn irc_announce_release(&self, source: &Source, line: &str) -> Result<&'static str> {
        let format = source
            .announcement_release
            .as_ref()
            .ok_or("IRC: this source does not announce releases")?;
        let Some(announced) = format.read(line) else {
            return Ok("unmatched");
        };
        if !format.follows(&announced) || !self.config.downloads_enabled || self.read_only {
            return Ok("ignored");
        }
        let Ok(entry) = format.entry(&announced) else {
            return Ok("rejected");
        };
        self.feed_announce(&format.indexer, entry)
    }
}

/// What a line would give, without its link, network traffic or storage.
pub(crate) fn preview(source: &Source, format: &Format, line: &str) -> Result<Value> {
    let announced = format
        .payload(line)
        .and_then(|line| format.read(&line))
        .ok_or("IRC: text does not match the configured pattern")?;
    let mut v = Value::object();
    v.insert("source_id", source.id.clone());
    v.insert("indexer", format.indexer.clone());
    v.insert("release", announced.to_json());
    v.insert("category_followed", format.follows(&announced));
    v.insert("download_link_ready", format.entry(&announced).is_ok());
    v.insert("acquisition_started", false);
    v.insert("persisted", false);
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINE_PATTERN: &str = concat!(
        "[{*}] [{category}] [{title}] [{*}] [{size}] [{freeleech}%]{*}",
        " par {*} -> https://tracker.example/torrents/{id}"
    );
    const DOWNLOAD: &str = "https://tracker.example/torrent/download/{id}.{secret}";

    fn release_format(categories: &[&str], secret: &str) -> Result<Format> {
        let mut v = Value::object();
        v.insert("type", "release");
        v.insert("indexer", "fixture");
        v.insert("pattern", LINE_PATTERN);
        v.insert("download_url", DOWNLOAD);
        v.insert("secret_env", secret);
        if !categories.is_empty() {
            let list = categories.iter().map(|c| Value::from(*c)).collect();
            v.insert("categories", Value::Array(list));
        }
        Format::from_json(&v)
    }

    #[test]
    fn the_pattern_reads_each_field_up_to_the_text_after_it() {
        let f = release_format(&["Films", "Series"], "MYNOU_TEST_SECRET_A").unwrap();
        let line = "[NEW] [Series] [Some.Show.S01E02.1080p.WEB.H264-GRP] [WEB-DL] [487.27 MiB] [0%] [pre 0h 1m 52s] par someone -> https://tracker.example/torrents/12345";
        let a = f.read(line).unwrap();
        assert_eq!(a.title, "Some.Show.S01E02.1080p.WEB.H264-GRP");
        assert_eq!(a.category.as_deref(), Some("Series"));
        assert_eq!(a.size, Some(510_939_628));
        assert_eq!(a.freeleech, Some(false));
        assert_eq!(a.fields.get("id").map(String::as_str), Some("12345"));
        assert!(f.follows(&a));
        // The skipped group may be absent, and formatting codes go first.
        let short = " \u{2}[EXCLUSiVE]\u{2} [films] [Some.Movie.2024.MULTi.2160p.WEB-GRP] [WEB] [71.16 GiB] [100%] par x -> https://tracker.example/torrents/7";
        let b = f.read(&f.payload(short).unwrap()).unwrap();
        assert_eq!(b.freeleech, Some(true));
        assert_eq!(b.size, Some(76_407_468_196));
        assert!(f.follows(&b));
        let other = "[NEW] [Jeux] [Some.Game-GRP] [ISO] [1 GiB] [0%] par x -> https://tracker.example/torrents/8";
        assert!(!f.follows(&f.read(other).unwrap()));
        for unmatched in [
            "Welcome to the announce channel",
            "[NEW] [Series] [Name] [WEB] [1 GiB] [0%] par x -> https://elsewhere.example/torrents/8",
            "[NEW] [Series] [] [WEB] [1 GiB] [0%] par x -> https://tracker.example/torrents/8",
            "[NEW] [Series] [Name] [WEB] [1 GiB] [0%] par x -> https://tracker.example/torrents/",
            "[NEW] [Series] [https://x.example/a] [WEB] [1 GiB] [0%] par x -> https://tracker.example/torrents/8",
        ] {
            assert!(f.read(unmatched).is_none(), "{unmatched}");
        }
    }

    #[test]
    fn links_keep_their_host_and_take_only_plain_values() {
        let f = release_format(&[], "MYNOU_TEST_SECRET_A").unwrap();
        let line = "[NEW] [Films] [Some.Movie.2024.1080p-GRP] [WEB] [2 GB] [0%] par x -> https://tracker.example/torrents/42";
        let a = f.read(line).unwrap();
        assert_eq!(a.size, Some(2_000_000_000));
        let entry = f.entry(&a).unwrap();
        assert_eq!(
            entry.release.url,
            "https://tracker.example/torrent/download/42.mynou-test-secret-a"
        );
        assert_eq!((entry.release.seeders, entry.release.size), (1, a.size));
        assert_eq!(entry.id.len(), 32);
        // A field that would need escaping never reaches a link.
        let odd = line.replace("/torrents/42", "/torrents/4/../2");
        assert!(f.entry(&f.read(&odd).unwrap()).is_err());
        let names = BTreeSet::from(["id", "title"]);
        for bad in [
            "http://tracker.example/{id}.{secret}",
            "https://{id}.example/{secret}",
            "https://tracker.example/{id}",
            "https://tracker.example/{id}.{secret}.{secret}",
            "https://tracker.example/{unknown}.{secret}",
            "https://tracker.example/{title{id}}.{secret}",
            "https://tracker.example/{id}}.{secret}",
            "ftp://tracker.example/{id}.{secret}",
            "https://tracker.example/a b/{id}.{secret}",
            "https://user@tracker.example/{id}.{secret}",
            "https://tracker.example",
        ] {
            assert!(template(bad, &names, true).is_err(), "{bad}");
        }
        assert!(template("http://127.0.0.1:9/{id}", &names, false).is_ok());
        assert!(template("https://tracker.example/dl/{id}?key={secret}", &names, true).is_ok());
    }

    #[test]
    fn a_missing_secret_explains_itself_before_any_link() {
        let f = release_format(&[], "MYNOU_TEST_RELEASE_ABSENT").unwrap();
        assert_eq!(f.credential(), Err(CREDENTIAL.to_owned()));
        let line = "[NEW] [Films] [Some.Movie.2024.1080p-GRP] [WEB] [2 GB] [0%] par x -> https://tracker.example/torrents/42";
        assert!(f.entry(&f.read(line).unwrap()).is_err());
        let present = release_format(&[], "MYNOU_TEST_SECRET_A").unwrap();
        assert!(present.credential().is_ok());
    }

    #[test]
    fn patterns_need_a_title_and_text_between_fields() {
        for bad in [
            "[{category}] [{name}]",
            "{title}{id}",
            "{title} {title}",
            "{title} {Bad}",
            "{title} {secret}",
            "{title} {id",
            "{title} id}",
        ] {
            assert!(parts(bad).is_err(), "{bad}");
        }
        assert!(parts("{title}").is_ok());
        assert!(release_format(&["Films", "films"], "MYNOU_TEST_SECRET_A").is_err());
        let mut v = release_format(&[], "MYNOU_TEST_SECRET_A")
            .unwrap()
            .configuration();
        assert_eq!(Format::from_json(&v).unwrap().pattern, LINE_PATTERN);
        v.insert(
            "pattern",
            " {title} -> https://tracker.example/torrents/{id}",
        );
        assert!(Format::from_json(&v).is_err());
        v.insert("pattern", "{title} {id}");
        v.insert("categories", Value::Array(vec![Value::from("Films")]));
        assert!(Format::from_json(&v).is_err());
    }

    #[test]
    fn sizes_and_freeleech_read_strictly() {
        assert_eq!(size("1 KiB"), Some(1024));
        assert_eq!(size("1.5kb"), Some(1500));
        assert_eq!(size("3 TiB"), Some(3 << 40));
        for bad in [
            "",
            "GiB",
            "1.2.3 GiB",
            ".5 GiB",
            "5. GiB",
            "5 parsecs",
            "0 B",
            "-1 GiB",
        ] {
            assert_eq!(size(bad), None, "{bad}");
        }
        assert_eq!(freeleech("100"), Some(true));
        assert_eq!(freeleech("50%"), Some(false));
        for bad in ["", "101", "x", "+5", "0100"] {
            assert_eq!(freeleech(bad), None, "{bad}");
        }
    }
}
