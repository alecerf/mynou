//! Why an IRC server refused the client, against local synthetic peers: each
//! refusal's numeric and words in the health and the log, failed reads told
//! apart, the invite step followed, refusals backed off, and no secret shown.
use crate::home_support;
use crate::irc_support;
use crate::library_support;
use irc_support::*;
use library_support::Directory;
use mynou::{
    config,
    engine::Engine,
    irc::protocol::{Event, Message, Protocol},
    json::{self, Value},
};
use std::{
    fs,
    net::{TcpListener, TcpStream},
    process::{Child, Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

const INVITE: &str = ":Bot!bot@fixture INVITE mynou :#announces";
const NICK_IN_USE: &str = ":server 433 * mynou :Nickname is already in use";
const INVITE_ONLY: &str = ":server 473 mynou #announces :Cannot join channel (+i)";
const BANNED: &str = ":server 474 mynou #announces :Cannot join channel (+b)";
const AWAY: &str = ":server 401 mynou Bot :No such nick/channel";
const THROTTLED: &str = "ERROR :Closing Link: mynou[127.0.0.1] (Throttled: Reconnecting too fast)";
const CROWDED: &str = "ERROR :Closing Link: mynou[127.0.0.1] (Too many host connections)";
fn secret(name: &str) -> String {
    std::env::var(name).unwrap()
}
fn source(v: &mut Value) -> &mut Value {
    let Value::Array(s) = v.get_mut("irc").unwrap().get_mut("sources").unwrap() else {
        panic!()
    };
    &mut s[0]
}
/// A source that asks `Bot` for an invitation with the first test secret,
/// and joins with the second as its channel key.
fn invited(url: &str, timeout_secs: u32) -> Value {
    let mut v = value(url);
    let mut invite = Value::object();
    invite.insert("nick", "Bot");
    invite.insert("message", "invite {secret}");
    invite.insert("secret_env", "MYNOU_TEST_SECRET_A");
    invite.insert("timeout_secs", timeout_secs);
    source(&mut v).insert("invite", invite);
    source(&mut v).insert("join_key_env", "MYNOU_TEST_SECRET_B");
    v
}
fn protocol(v: &Value) -> Protocol {
    let dir = Directory::new();
    Protocol::new(config::from_json(v, &dir.0).unwrap().irc.sources[0].clone())
}
fn event(p: &mut Protocol, line: &str) -> Event {
    p.receive(&Message::parse(line).unwrap()).unwrap()
}
fn error(p: &mut Protocol, line: &str) -> String {
    p.receive(&Message::parse(line).unwrap()).unwrap_err()
}
fn health(e: &Engine) -> Value {
    e.irc_sources()
        .unwrap()
        .get("sources")
        .unwrap()
        .as_array()
        .unwrap()[0]
        .get("health")
        .unwrap()
        .clone()
}
fn field(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(other) => json::stringify(other),
    }
}
/// Fails without printing the secrets.
fn secretless(what: &str, text: &str) {
    for name in ["MYNOU_TEST_SECRET_A", "MYNOU_TEST_SECRET_B"] {
        assert!(!text.contains(&secret(name)), "{what} exposed {name}");
    }
    assert!(
        !text.contains("invite mynou-"),
        "{what} exposed the command"
    );
}
fn greeted(stream: &mut TcpStream) {
    assert_eq!(line(stream), "NICK mynou");
    assert_eq!(line(stream), "USER mynou 0 * :Mynou");
}
fn registered(stream: &mut TcpStream) {
    greeted(stream);
    send(stream, ":server 001 mynou :Welcome");
}
/// The invite command, compared without printing the secret on failure.
fn asked(stream: &mut TcpStream) {
    assert!(line(stream) == format!("PRIVMSG Bot :invite {}", secret("MYNOU_TEST_SECRET_A")));
}
/// The join with its key, compared without printing the key on failure.
fn joined(stream: &mut TcpStream) {
    assert!(line(stream) == format!("JOIN #announces {}", secret("MYNOU_TEST_SECRET_B")));
}
/// Like `accept`, with room for a busy machine: only the client's delays
/// before connecting again are checked, from below.
fn accepted(listener: &TcpListener) -> TcpStream {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        match listener.accept() {
            Ok((s, _)) => {
                s.set_nonblocking(false).unwrap();
                s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
                return s;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                assert!(Instant::now() < deadline);
                thread::sleep(Duration::from_millis(5));
            }
            Err(e) => panic!("Local IRC listener failed: {e}"),
        }
    }
}

#[test]
fn each_refusal_names_its_numeric_and_the_servers_words() {
    let v = value("irc://127.0.0.1:1");
    for (wire, joining, reason) in [
        (
            ":server 432 * mynou :Erroneous Nickname",
            false,
            "432 nickname refused: Erroneous Nickname",
        ),
        (
            NICK_IN_USE,
            false,
            "433 nickname in use: Nickname is already in use",
        ),
        (
            ":server 436 mynou :Nickname collision KILL",
            false,
            "436 nickname collision: Nickname collision KILL",
        ),
        (
            ":server 437 * mynou :Nick is temporarily unavailable",
            false,
            "437 nickname or channel temporarily unavailable: Nick is temporarily unavailable",
        ),
        (
            ":server 451 * :You have not registered",
            false,
            "451 not registered: You have not registered",
        ),
        (
            ":server 463 * :Your host isn't among the privileged",
            false,
            "463 host not allowed: Your host isn't among the privileged",
        ),
        (
            ":server 464 * :Password incorrect",
            false,
            "464 server password incorrect: Password incorrect",
        ),
        (
            ":server 465 * :You are banned from this server",
            false,
            "465 banned from server: You are banned from this server",
        ),
        (
            ":server 403 mynou #announces :No such channel",
            true,
            "403 no such channel: No such channel",
        ),
        (
            ":server 405 mynou #announces :You have joined too many channels",
            true,
            "405 too many channels joined: You have joined too many channels",
        ),
        (
            ":server 471 mynou #announces :Cannot join channel (+l)",
            true,
            "471 channel full: Cannot join channel (+l)",
        ),
        (
            BANNED,
            true,
            "474 banned from channel: Cannot join channel (+b)",
        ),
        (
            ":server 475 mynou #announces :Cannot join channel (+k)",
            true,
            "475 bad channel key: Cannot join channel (+k)",
        ),
        (
            ":server 477 mynou #announces :Cannot join channel (+R)",
            true,
            "477 channel requires a registered nickname: Cannot join channel (+R)",
        ),
        (
            ":server 489 mynou #announces :Cannot join channel (+z)",
            true,
            "489 channel requires TLS: Cannot join channel (+z)",
        ),
        (
            THROTTLED,
            false,
            "ERROR: Closing Link: mynou[127.0.0.1] (Throttled: Reconnecting too fast)",
        ),
        ("ERROR", true, "ERROR: the server closed the link"),
    ] {
        let mut p = protocol(&v);
        if joining {
            assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Join);
        }
        assert_eq!(error(&mut p, wire), reason, "{wire}");
    }
    // With an invite command, a refusal outside the join it asked for.
    let mut p = protocol(&invited("irc://127.0.0.1:1", 10));
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Invite);
    assert_eq!(
        error(&mut p, INVITE_ONLY),
        "473 invite-only channel and no invite received: Cannot join channel (+i)"
    );
    // Other channels, and errors that refuse nothing, are only reported.
    let mut p = protocol(&v);
    event(&mut p, ":server 001 mynou :Welcome");
    for (wire, reply) in [
        (
            ":server 477 mynou #other :Cannot join channel (+R)",
            "477 #other :Cannot join channel (+R)",
        ),
        (AWAY, "401 Bot :No such nick/channel"),
    ] {
        assert_eq!(event(&mut p, wire), Event::ServerReply(reply.into()));
    }
    for wire in [
        ":server 422 mynou :MOTD File is missing",
        ":user!u@h 401 mynou Bot :Forged",
        ":server 401 other Bot :Someone else",
    ] {
        assert_eq!(event(&mut p, wire), Event::Ignore, "{wire}");
    }
}

#[test]
fn server_text_is_printable_bounded_and_never_holds_a_secret() {
    let v = invited("irc://127.0.0.1:1", 10);
    let a = secret("MYNOU_TEST_SECRET_A");
    let b = secret("MYNOU_TEST_SECRET_B");
    let mut p = protocol(&v);
    let tail = "x".repeat(300);
    let wire = format!("ERROR :Closing Link: {a} {b} \u{202e}reversed {tail}");
    let reason = error(&mut p, &wire);
    secretless("the reason", &reason);
    assert!(reason.starts_with("ERROR: Closing Link: [redacted] [redacted] reversed x"));
    assert!(!reason.contains('\u{202e}'));
    assert_eq!(reason.chars().count(), "ERROR: ".len() + 201);
    assert!(reason.ends_with('…'));
    // What the invite bot answers before the join, formatting removed.
    let mut p = protocol(&v);
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Invite);
    let notice = format!(":Bot!bot@fixture NOTICE mynou :\u{2}Unknown key\u{2} {a}");
    let reply = Event::BotReply("Unknown key [redacted]".into());
    assert_eq!(event(&mut p, &notice), reply);
    // Only the bot, and only to this client.
    for wire in [
        ":Other!o@fixture NOTICE mynou :Not the bot",
        ":Bot!bot@fixture NOTICE #announces :Not to this client",
    ] {
        assert_eq!(event(&mut p, wire), Event::Ignore, "{wire}");
    }
    let refused = error(&mut p, &format!("{BANNED} {b}"));
    assert_eq!(
        refused,
        "474 banned from channel: Cannot join channel (+b) [redacted]"
    );
}

#[test]
fn a_nickname_the_server_changes_is_followed() {
    // A service renames this client once the invite bot has its request.
    let mut p = protocol(&invited("irc://127.0.0.1:1", 10));
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Invite);
    let renamed = "the server changed this client's nickname from mynou to owner";
    assert_eq!(
        event(&mut p, ":mynou!u@h NICK :owner"),
        Event::Note(renamed.into())
    );
    // Another user's change, or this one again, is not news.
    assert_eq!(event(&mut p, ":other!u@h NICK :mynou"), Event::Ignore);
    assert_eq!(event(&mut p, ":owner!u@h NICK :OWNER"), Event::Ignore);
    // The invitation, the join and its answer name the new nickname.
    let invite = ":Bot!bot@fixture INVITE owner :#announces";
    assert_eq!(event(&mut p, invite), Event::Join);
    assert_eq!(event(&mut p, ":owner!u@h JOIN :#announces"), Event::Joined);
    // A server that renames the client before welcoming it.
    let mut p = protocol(&value("irc://127.0.0.1:1"));
    let guest = "the server changed this client's nickname from mynou to guest";
    assert_eq!(
        event(&mut p, ":mynou!u@h NICK :guest"),
        Event::Note(guest.into())
    );
    assert_eq!(event(&mut p, ":server 001 guest :Welcome"), Event::Join);
    assert_eq!(
        event(&mut p, ":server 366 guest #announces :End"),
        Event::Joined
    );
}

#[test]
fn a_shortened_nickname_is_followed_and_unknown_join_answers_are_reported() {
    let v = value("irc://127.0.0.1:1");
    // A server with a shorter NICKLEN keeps the start of the nickname.
    let mut p = protocol(&v);
    assert_eq!(event(&mut p, ":server 001 myno :Welcome"), Event::Join);
    let isupport = ":server 005 myno CHANTYPES=# NICKLEN=4 :are supported by this server";
    let became = "the server allows nicknames of at most 4 characters (NICKLEN) and mynou \
                  became myno: an invite bot may not recognise this client";
    assert_eq!(event(&mut p, isupport), Event::Note(became.into()));
    assert_eq!(event(&mut p, isupport), Event::Ignore);
    assert_eq!(event(&mut p, ":myno!u@h JOIN :#announces"), Event::Joined);
    // One that announces it without shortening, and one with room enough.
    let mut p = protocol(&v);
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Join);
    let has = "the server allows nicknames of at most 4 characters (NICKLEN) and mynou \
               has 5: an invite bot may not recognise this client";
    let short = ":server 005 mynou NICKLEN=4 :are supported by this server";
    assert_eq!(event(&mut p, short), Event::Note(has.into()));
    let mut p = protocol(&v);
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Join);
    let roomy = ":server 005 mynou NICKLEN=30 :are supported by this server";
    assert_eq!(event(&mut p, roomy), Event::Ignore);
    // Neither another nickname nor a longer one is this client.
    for wire in [":server 001 other :Hi", ":server 001 mynoux :Hi"] {
        assert_eq!(event(&mut protocol(&v), wire), Event::Ignore, "{wire}");
    }

    // While JOIN waits, what may answer it is reported, not acted on.
    let mut p = protocol(&v);
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Join);
    for (wire, heard) in [
        (":other!u@h JOIN :#announces", "other JOIN #announces"),
        (
            ":server NOTICE mynou :*** Joins are slow here",
            "server NOTICE mynou :*** Joins are slow here",
        ),
        (
            ":server 353 mynou = #announces :other",
            "server 353 mynou = #announces other",
        ),
    ] {
        assert_eq!(event(&mut p, wire), Event::Heard(heard.into()), "{wire}");
    }
    for wire in [
        ":server 372 mynou :- Message of the day",
        ":user!u@h NOTICE mynou :From a user",
        ":server NOTICE other :To someone else",
        ":announce!bot@fixture PRIVMSG #announces :MYNOU {}",
        ":user!u@h 353 mynou = #announces :Forged",
    ] {
        assert_eq!(event(&mut p, wire), Event::Ignore, "{wire}");
    }
    assert_eq!(event(&mut p, ":mynou!u@h JOIN :#announces"), Event::Joined);
    let other = ":other!u@h JOIN :#announces";
    assert_eq!(event(&mut p, other), Event::Ignore);
    // Nothing is reported before JOIN is sent, while the invite bot is asked.
    let mut p = protocol(&invited("irc://127.0.0.1:1", 10));
    assert_eq!(event(&mut p, ":server 001 mynou :Welcome"), Event::Invite);
    let early = ":server NOTICE mynou :*** Too early";
    assert_eq!(event(&mut p, early), Event::Ignore);
}

#[test]
fn refusals_reach_the_health_with_the_servers_reply() {
    let dir = Directory::new();
    let (listener, url) = listener();
    let cfg = config::from_json(&invited(&url, 1), &dir.0).unwrap();
    let (done, refused) = mpsc::channel();
    let (next, go) = mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let b = secret("MYNOU_TEST_SECRET_B");
        let mut stream = accepted(&listener);
        greeted(&mut stream);
        send(&mut stream, NICK_IN_USE);
        closed(&mut stream);
        done.send(()).unwrap();
        go.recv().unwrap();
        let mut stream = accepted(&listener);
        registered(&mut stream);
        asked(&mut stream);
        send(&mut stream, INVITE);
        joined(&mut stream);
        send(&mut stream, &format!("{BANNED} {b}"));
        closed(&mut stream);
        done.send(()).unwrap();
        go.recv().unwrap();
        let mut stream = accepted(&listener);
        greeted(&mut stream);
        send(&mut stream, CROWDED);
        closed(&mut stream);
        done.send(()).unwrap();
    });
    let e = Engine::open(cfg).unwrap();
    let workers = e.start();
    let check = |reason: &str, reply: &str| {
        refused.recv_timeout(Duration::from_secs(30)).unwrap();
        wait(|| field(&health(&e), "reason") == reason);
        let h = health(&e);
        assert_eq!(field(&h, "phase"), "backoff");
        assert_eq!(field(&h, "last_error"), "server_refused");
        assert_eq!(field(&h, "server_reply"), reply);
        let sources = e.irc_sources().unwrap();
        no_credentials(&sources);
        secretless("IRC sources", &json::stringify(&sources));
        let _ = next.send(());
    };
    check(
        "433 nickname in use: Nickname is already in use",
        "433 mynou :Nickname is already in use",
    );
    let banned = "474 banned from channel: Cannot join channel (+b) [redacted]";
    check(
        &format!("{banned} (1 invite request sent to Bot, 1 INVITE received)"),
        "474 #announces :Cannot join channel (+b) [redacted]",
    );
    check(
        "ERROR: Closing Link: mynou[127.0.0.1] (Too many host connections)",
        "ERROR :Closing Link: mynou[127.0.0.1] (Too many host connections)",
    );
    assert!(rows(&e).is_empty());
    drop(workers);
    peer.join().unwrap();
}

#[test]
fn refusals_back_off_and_a_throttle_stays_away_for_minutes() {
    let dir = Directory::new();
    let (listener, url) = listener();
    let mut v = value(&url);
    source(&mut v).insert("reconnect_max_secs", 2_u32);
    let cfg = config::from_json(&v, &dir.0).unwrap();
    let peer = thread::spawn(move || {
        let mut gaps = Vec::new();
        let mut refused: Option<Instant> = None;
        for reply in [NICK_IN_USE, NICK_IN_USE, THROTTLED] {
            let mut stream = accepted(&listener);
            gaps.extend(refused.map(|at| at.elapsed()));
            greeted(&mut stream);
            send(&mut stream, reply);
            closed(&mut stream);
            refused = Some(Instant::now());
        }
        // Nothing comes back soon after the throttle.
        let quiet = Instant::now() + Duration::from_secs(3);
        while Instant::now() < quiet {
            assert!(listener.accept().is_err(), "connected again too soon");
            thread::sleep(Duration::from_millis(50));
        }
        gaps
    });
    let e = Engine::open(cfg).unwrap();
    let workers = e.start();
    // The 30 s floor after a failure is bounded by the source's longest
    // delay, here 2 s: never the shortest, 1 s. A throttle waits 5 minutes,
    // beyond that bound. The waits only bound a busy machine: the delays
    // are read from the health, and only their lower bounds are timed.
    for delay in ["2", "300"] {
        wait_for(Duration::from_secs(30), || {
            let h = health(&e);
            field(&h, "retry_in_secs") == delay && field(&h, "last_error") == "server_refused"
        });
    }
    let gaps = peer.join().unwrap();
    assert_eq!(gaps.len(), 2);
    for gap in gaps {
        assert!(gap >= Duration::from_millis(1_900), "{gap:?}");
    }
    drop(workers);
}

#[test]
fn timeouts_and_closes_say_what_the_client_was_waiting_for() {
    let dir = Directory::new();
    let (listener, url) = listener();
    let cfg = config::from_json(&invited(&url, 1), &dir.0).unwrap();
    let peer = thread::spawn(move || {
        // Closed before any reply.
        let mut stream = accepted(&listener);
        greeted(&mut stream);
        drop(stream);
        // The bot is away, and the join is never answered.
        let mut stream = accepted(&listener);
        stream
            .set_read_timeout(Some(Duration::from_secs(45)))
            .unwrap();
        registered(&mut stream);
        asked(&mut stream);
        send(&mut stream, AWAY);
        joined(&mut stream);
        closed(&mut stream);
    });
    let e = Engine::open(cfg).unwrap();
    let workers = e.start();
    let closed = "the server closed the connection while waiting for registration";
    wait_for(Duration::from_secs(30), || {
        field(&health(&e), "reason") == closed
    });
    let h = health(&e);
    assert_eq!(field(&h, "last_error"), "connection_closed");
    assert_eq!(field(&h, "server_reply"), "");
    // The server has 30 s to answer JOIN. The reason follows the code in the
    // health: wait for both.
    wait_for(Duration::from_secs(45), || {
        let h = health(&e);
        field(&h, "last_error") == "timed_out" && !field(&h, "reason").is_empty()
    });
    let h = health(&e);
    let reason = field(&h, "reason");
    let waited = "timed out while waiting for an answer to JOIN #announces, sent 3";
    assert!(reason.starts_with(waited), "{reason}");
    let quiet = " s earlier: nothing received for 3";
    assert!(reason.contains(quiet), "{reason}");
    let summary = " s (1 invite request sent to Bot, no INVITE received)";
    assert!(reason.ends_with(summary), "{reason}");
    assert_eq!(field(&h, "server_reply"), "401 Bot :No such nick/channel");
    secretless("IRC sources", &json::stringify(&e.irc_sources().unwrap()));
    drop(workers);
    peer.join().unwrap();
}

struct ChildGuard(Child);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
/// Everything the process logged so far.
fn logged(dir: &std::path::Path) -> String {
    let mut text = String::new();
    for path in [dir.join("logs").join("mynou.log"), dir.join("process.log")] {
        text += &fs::read_to_string(path).unwrap_or_default();
    }
    text
}
#[test]
fn the_log_says_why_and_follows_the_invite_without_a_secret() {
    let dir = Directory::new();
    let (listener, url) = listener();
    home_support::save_settings(&dir.0, &invited(&url, 1));
    let log = fs::File::create(dir.0.join("process.log")).unwrap();
    let child = ChildGuard(
        Command::new(env!("CARGO_BIN_EXE_mynou"))
            .args(["serve", "--dir", dir.0.to_str().unwrap()])
            .stdout(Stdio::from(log.try_clone().unwrap()))
            .stderr(Stdio::from(log))
            .spawn()
            .unwrap(),
    );
    let a = secret("MYNOU_TEST_SECRET_A");
    let b = secret("MYNOU_TEST_SECRET_B");
    // A refusal before registration.
    let mut stream = accepted(&listener);
    greeted(&mut stream);
    send(&mut stream, NICK_IN_USE);
    closed(&mut stream);
    // The bot answers but does not invite; the join is refused.
    let mut stream = accepted(&listener);
    registered(&mut stream);
    asked(&mut stream);
    let notice = format!(":Bot!bot@fixture NOTICE mynou :Unknown key {a}");
    send(&mut stream, &notice);
    joined(&mut stream);
    send(&mut stream, ":server NOTICE mynou :*** Joins are slow here");
    send(&mut stream, &format!("{BANNED} {b}"));
    closed(&mut stream);
    // The bot invites, the channel still refuses, then the server ends it.
    let mut stream = accepted(&listener);
    registered(&mut stream);
    asked(&mut stream);
    send(&mut stream, INVITE);
    joined(&mut stream);
    send(&mut stream, INVITE_ONLY);
    asked(&mut stream);
    send(&mut stream, &format!("{THROTTLED} {a}"));
    closed(&mut stream);
    wait_for(Duration::from_secs(30), || {
        logged(&dir.0).contains("Reconnecting too fast")
    });
    drop(child);
    let text = logged(&dir.0);
    secretless("the log", &text);
    let invite = "invite request 1 sent to Bot; waiting up to 1 s for an INVITE";
    let banned = "474 banned from channel: Cannot join channel (+b) [redacted]";
    let once = "1 invite request sent to Bot, no INVITE received";
    let refused = "473 invite-only channel refused the join despite an INVITE";
    let throttled = "ERROR: Closing Link: mynou[127.0.0.1] (Throttled: Reconnecting too fast)";
    let twice = "2 invite requests sent to Bot, 1 INVITE received";
    for expected in [
        "433 nickname in use: Nickname is already in use; again in 1 s".to_owned(),
        invite.to_owned(),
        "Bot replied: Unknown key [redacted]".to_owned(),
        "no INVITE to #announces from Bot within 1 s; joining anyway".to_owned(),
        "JOIN #announces sent; waiting up to 30 s for the server".to_owned(),
        "while waiting for the join, received server NOTICE mynou :*** Joins are slow here"
            .to_owned(),
        format!("{banned} ({once}); again in 1 s"),
        "INVITE to #announces received; joining".to_owned(),
        format!("{refused}: Cannot join channel (+i); asking for an invitation again in 1 s"),
        invite.replace("request 1", "request 2"),
        // A throttle keeps the client away for 5 minutes.
        format!("{throttled} [redacted] ({twice}); again in 300 s"),
    ] {
        let expected = format!("IRC local: {expected}");
        assert!(text.contains(&expected), "missing {expected:?} in\n{text}");
    }
}
