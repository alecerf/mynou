//! Why a server refused this client, or why a connection ended, in plain
//! words for the log and the source's health. The server's own words are
//! kept, made printable, bounded and stripped of every secret the source
//! uses or Mynou knows.
use super::protocol::Message;
use std::io::ErrorKind;

/// The most characters of server text a report keeps.
pub(crate) const TEXT_LIMIT: usize = 200;

/// Words of a refusal that ask a client to stay away for a while: a
/// throttle, too many connections, a flood or a ban.
const STAY_AWAY: &[&str] = &[
    "throttl",
    "too fast",
    "too many",
    "too soon",
    "flood",
    "try again later",
    "wait",
    "banned",
    "akill",
    "k-line",
    "kline",
    "g-line",
    "gline",
    "z-line",
    "zline",
    "d-line",
    "dline",
];

/// The plain reason of a numeric that refuses the registration or the join.
pub(crate) fn plain(command: &str) -> Option<&'static str> {
    Some(match command {
        "403" => "no such channel",
        "405" => "too many channels joined",
        "432" => "nickname refused",
        "433" => "nickname in use",
        "436" => "nickname collision",
        "437" => "nickname or channel temporarily unavailable",
        "451" => "not registered",
        "463" => "host not allowed",
        "464" => "server password incorrect",
        "465" => "banned from server",
        "471" => "channel full",
        "473" => "invite-only channel and no invite received",
        "474" => "banned from channel",
        "475" => "bad channel key",
        "477" => "channel requires a registered nickname",
        "489" => "channel requires TLS",
        _ => return None,
    })
}

/// Whether a character shows as itself: no control, and no invisible
/// formatting or direction override that could disguise the text.
fn printable(c: char) -> bool {
    !c.is_control()
        && !matches!(
            c,
            '\u{ad}'
                | '\u{61c}'
                | '\u{180e}'
                | '\u{200b}'..='\u{200f}'
                | '\u{2028}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{feff}'
                | '\u{fff9}'..='\u{fffb}'
        )
}

/// Server text fit for the log and the health: IRC formatting and controls
/// removed, the `secrets` of the source and every secret Mynou knows hidden,
/// spaces folded, at most [`TEXT_LIMIT`] characters.
pub(crate) fn sanitize(text: &str, secrets: &[String]) -> String {
    let mut text = super::format::formatting(text).unwrap_or_else(|_| text.to_owned());
    let mut secrets: Vec<&str> = secrets
        .iter()
        .map(String::as_str)
        .filter(|s| !s.is_empty())
        .collect();
    // A secret that contains another one goes first.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    for secret in secrets {
        text = text.replace(secret, crate::logs::REDACTED);
    }
    let text: String = text
        .chars()
        .map(|c| if printable(c) { c } else { ' ' })
        .collect();
    let text = crate::logs::redact(&text);
    let folded = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut bounded = String::with_capacity(folded.len().min(TEXT_LIMIT * 4));
    for (count, c) in folded.chars().enumerate() {
        if count == TEXT_LIMIT {
            bounded.push('…');
            break;
        }
        bounded.push(c);
    }
    bounded
}

/// A server reply without its sender and, for a numeric, its target (this
/// client): `474 #announces :Cannot join channel (+b)`, sanitised.
pub(crate) fn reply(m: &Message, secrets: &[String]) -> String {
    let params = if m.command == "ERROR" {
        &m.params[..]
    } else {
        m.params.get(1..).unwrap_or_default()
    };
    sanitize(&line(&m.command, params), secrets)
}

/// A message with its sender's nickname, or its server, and every
/// parameter: `mynou JOIN #announces`, sanitised. The user and host of the
/// sender stay out.
pub(crate) fn heard(m: &Message, secrets: &[String]) -> String {
    let sender = m.prefix.as_deref().and_then(|p| p.split(['!', '@']).next());
    let text = line(&m.command, &m.params);
    sanitize(&format!("{} {text}", sender.unwrap_or_default()), secrets)
}

/// A command and its parameters as IRC writes them.
fn line(command: &str, params: &[String]) -> String {
    let mut text = command.to_owned();
    for (i, p) in params.iter().enumerate() {
        text.push(' ');
        if i + 1 == params.len() && (p.is_empty() || p.contains(' ') || p.starts_with(':')) {
            text.push(':');
        }
        text.push_str(p);
    }
    text
}

/// A server's refusal of the registration or the join, or its ERROR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Refusal {
    /// The numeric, such as `433`, or `ERROR`.
    pub command: String,
    /// The reason in plain words, such as `nickname in use`.
    pub plain: &'static str,
    /// The server's own words, sanitised.
    pub text: String,
    /// The whole reply, sanitised: see [`reply`].
    pub reply: String,
}
impl Refusal {
    pub(crate) fn new(m: &Message, plain: &'static str, secrets: &[String]) -> Self {
        // A numeric's first parameter is its target, this client.
        let text = match m.params.as_slice() {
            [_, .., last] => last.as_str(),
            [only] if m.command == "ERROR" || only.contains(' ') => only.as_str(),
            _ => "",
        };
        Self {
            command: m.command.clone(),
            plain,
            text: sanitize(text, secrets),
            reply: reply(m, secrets),
        }
    }
    /// `433 nickname in use: Nickname is already in use`, or `ERROR: <text>`.
    pub(crate) fn reason(&self) -> String {
        match (self.command.as_str(), self.text.is_empty()) {
            ("ERROR", true) => format!("ERROR: {}", self.plain),
            ("ERROR", false) => format!("ERROR: {}", self.text),
            (_, true) => format!("{} {}", self.command, self.plain),
            (_, false) => format!("{} {}: {}", self.command, self.plain, self.text),
        }
    }
    /// Whether the server asks to stay away for a while: connecting again at
    /// once would only repeat the refusal, or make it last longer.
    pub(crate) fn stay_away(&self) -> bool {
        let text = self.text.to_lowercase();
        self.command == "465" || STAY_AWAY.iter().any(|w| text.contains(w))
    }
}

/// What the last read under TLS found on the connection.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Seen {
    #[default]
    Nothing,
    Data,
    /// The server closed the connection.
    End,
    /// No byte came before the read's deadline.
    Silence,
    /// The system reported a failure, such as a reset.
    Broken(ErrorKind),
}

/// A read that failed, and what the client knows around it.
pub(crate) struct Failure<'a> {
    /// What the connection under TLS found last.
    pub seen: Seen,
    /// The read's deadline passed, or the system said it timed out.
    pub expired: bool,
    pub tls: bool,
    /// ` while waiting for registration`, or nothing once joined.
    pub during: &'a str,
    /// Whole seconds since anything came from the server.
    pub quiet: u64,
}
impl Failure<'_> {
    /// The health code and reason: a timeout, the server closing or
    /// resetting the connection, or the TLS error `message` the read gave.
    pub(crate) fn describe(&self, message: &str) -> (&'static str, String) {
        let during = self.during;
        match self.seen {
            Seen::End => (
                "connection_closed",
                format!("the server closed the connection{during}"),
            ),
            Seen::Broken(kind) => (
                "connection_closed",
                format!(
                    "the connection broke{during}: {}",
                    std::io::Error::from(kind)
                ),
            ),
            Seen::Silence => self.timed_out(),
            _ if self.expired => self.timed_out(),
            _ if self.tls => (
                "tls_failed",
                format!("TLS error{during}: {}", sanitize(message, &[])),
            ),
            _ => (
                "connection_or_protocol_failed",
                format!("read failed{during}: {}", sanitize(message, &[])),
            ),
        }
    }
    fn timed_out(&self) -> (&'static str, String) {
        (
            "timed_out",
            format!(
                "timed out{}: nothing received for {} s",
                self.during, self.quiet
            ),
        )
    }
}

/// Whether an I/O error is a read or write timeout.
pub(crate) fn timeout(error: &std::io::Error) -> bool {
    matches!(error.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn message(line: &str) -> Message {
        Message::parse(line).unwrap()
    }
    #[test]
    fn server_text_is_printable_bounded_and_keeps_no_secret() {
        let secrets = ["k3y".to_owned(), "pw".to_owned(), String::new()];
        assert_eq!(
            sanitize("Bad key k3y  for\u{202e}  user pw", &secrets),
            "Bad key [redacted] for user [redacted]"
        );
        // IRC formatting goes, the words stay.
        let formatted = "\u{2}Invalid\u{2} \u{3}04,01key\u{f}";
        assert_eq!(sanitize(formatted, &[]), "Invalid key");
        // What looks like a secret goes too, whatever the source configured.
        let hidden = sanitize("PASS hunter2 then IDENTIFY account hunter2", &[]);
        assert!(!hidden.contains("hunter2"), "{hidden}");
        let bounded = sanitize(&"x".repeat(TEXT_LIMIT + 50), &[]);
        assert_eq!(bounded.chars().count(), TEXT_LIMIT + 1);
        assert!(bounded.ends_with('…'));
        let exact = sanitize(&"x".repeat(TEXT_LIMIT), &[]);
        assert_eq!(exact.chars().count(), TEXT_LIMIT);
        // The secret is hidden before the text is cut, never half shown.
        let edge = format!("{}secret", "x".repeat(TEXT_LIMIT - 3));
        assert!(!sanitize(&edge, &["secret".into()]).contains("sec"));
    }
    #[test]
    fn a_refusal_keeps_its_numeric_and_the_servers_words() {
        let banned = message(":server 474 mynou #announces :Cannot join channel (+b)");
        let r = Refusal::new(&banned, "banned from channel", &[]);
        let reason = "474 banned from channel: Cannot join channel (+b)";
        assert_eq!(r.reason(), reason);
        assert_eq!(r.reply, "474 #announces :Cannot join channel (+b)");
        assert!(!r.stay_away());
        let throttled = "Closing Link: 192.0.2.1 (Throttled: Reconnecting too fast)";
        let error = message(&format!("ERROR :{throttled}"));
        let r = Refusal::new(&error, "the server closed the link", &[]);
        assert_eq!(r.reason(), format!("ERROR: {throttled}"));
        assert_eq!(r.reply, format!("ERROR :{throttled}"));
        assert!(r.stay_away());
        let r = Refusal::new(&message("ERROR"), "the server closed the link", &[]);
        assert_eq!(r.reason(), "ERROR: the server closed the link");
        let r = Refusal::new(&message(":server 433 mynou"), "nickname in use", &[]);
        assert_eq!(r.reason(), "433 nickname in use");
        for (line, stay_away) in [
            (":server 465 mynou :You are banned", true),
            ("ERROR :Closing Link: (Too many host connections)", true),
            ("ERROR :Closing Link: mynou (K-Lined)", true),
            (":server 474 mynou #announces :You are banned", true),
            (":server 433 * mynou :Nickname is already in use", false),
            ("ERROR :Closing Link: mynou (Ping timeout)", false),
        ] {
            let m = message(line);
            let r = Refusal::new(&m, plain(&m.command).unwrap_or("closed"), &[]);
            assert_eq!(r.stay_away(), stay_away, "{line}");
        }
    }
    #[test]
    fn a_failed_read_says_whether_it_timed_out_closed_broke_or_failed_in_tls() {
        let describe = |seen, expired, tls, message: &str| {
            let failure = Failure {
                seen,
                expired,
                tls,
                during: " while waiting for registration",
                quiet: 10,
            };
            failure.describe(message)
        };
        // A TLS layer reports a closed connection as an incomplete record:
        // what the connection under it found says why.
        let incomplete = "TLS record is missing, incomplete or deadline exceeded";
        let (code, reason) = describe(Seen::End, false, true, incomplete);
        assert_eq!(code, "connection_closed");
        let closed = "the server closed the connection while waiting for registration";
        assert_eq!(reason, closed);
        let reset = Seen::Broken(ErrorKind::ConnectionReset);
        let (code, reason) = describe(reset, false, true, incomplete);
        assert_eq!(code, "connection_closed");
        let broke = "the connection broke while waiting for registration: connection reset";
        assert_eq!(reason, broke);
        let silent = "timed out while waiting for registration: nothing received for 10 s";
        for (seen, expired) in [
            (Seen::Silence, false),
            (Seen::Data, true),
            (Seen::Nothing, true),
        ] {
            let (code, reason) = describe(seen, expired, true, incomplete);
            assert_eq!((code, reason.as_str()), ("timed_out", silent));
        }
        let (code, reason) = describe(Seen::Data, false, true, "TLS alert from server");
        assert_eq!(code, "tls_failed");
        let alert = "TLS error while waiting for registration: TLS alert from server";
        assert_eq!(reason, alert);
        let (code, reason) = describe(Seen::Data, false, false, "x");
        assert_eq!(code, "connection_or_protocol_failed");
        assert_eq!(reason, "read failed while waiting for registration: x");
        let joined = Failure {
            seen: Seen::Silence,
            expired: true,
            tls: true,
            during: "",
            quiet: 180,
        };
        let (_, reason) = joined.describe(incomplete);
        assert_eq!(reason, "timed out: nothing received for 180 s");
    }
}
