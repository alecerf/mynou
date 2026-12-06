//! Incremental bounded IRC framing; unknown commands and tags grant no authority.
use super::diagnosis::Refusal;
use crate::Result;
pub const MAX_LINE: usize = 8192;
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Message {
    pub prefix: Option<String>,
    pub command: String,
    pub params: Vec<String>,
}
impl Message {
    pub fn parse(line: &str) -> Result<Self> {
        if line.is_empty() || line.len() > MAX_LINE - 2 || line.contains(['\r', '\n', '\0']) {
            return Err("IRC: invalid protocol line".into());
        }
        let mut rest = line;
        if let Some(tags) = rest.strip_prefix('@') {
            let (tags, tail) = tags.split_once(' ').ok_or("IRC: invalid message tags")?;
            if tags.chars().any(char::is_control) {
                return Err("IRC: invalid message tag controls".into());
            }
            let mut keys = std::collections::BTreeSet::new();
            for tag in tags.split(';') {
                let key = tag.split('=').next().unwrap_or("");
                if keys.len() >= 32
                    || key.is_empty()
                    || key.len() > 128
                    || !key
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-./+".contains(&b))
                    || !keys.insert(key)
                {
                    return Err("IRC: invalid or duplicate message tags".into());
                }
            }
            rest = tail.trim_start_matches(' ');
        }
        let prefix = if let Some(p) = rest.strip_prefix(':') {
            let (p, tail) = p.split_once(' ').ok_or("IRC: invalid sender prefix")?;
            if p.is_empty() || p.len() > 128 || !p.is_ascii() || p.chars().any(char::is_control) {
                return Err("IRC: invalid sender prefix".into());
            }
            rest = tail.trim_start_matches(' ');
            Some(p.into())
        } else {
            None
        };
        let (command, tail) = rest.split_once(' ').unwrap_or((rest, ""));
        if command.is_empty()
            || command.len() > 16
            || !command.bytes().all(|b| b.is_ascii_uppercase())
                && !(command.len() == 3 && command.bytes().all(|b| b.is_ascii_digit()))
        {
            return Err("IRC: invalid command".into());
        }
        let mut params: Vec<String> = Vec::new();
        rest = tail.trim_start_matches(' ');
        while !rest.is_empty() {
            if params.len() == 15 {
                return Err("IRC: too many command parameters".into());
            }
            if let Some(trailing) = rest.strip_prefix(':') {
                params.push(trailing.into());
                break;
            }
            let (p, tail) = rest.split_once(' ').unwrap_or((rest, ""));
            params.push(p.into());
            rest = tail.trim_start_matches(' ');
        }
        if params.iter().enumerate().any(|(i, p)| {
            p.chars().any(|c| {
                c.is_control()
                    && !(i == 1
                        && params.len() == 2
                        && matches!(command, "NOTICE" | "PRIVMSG")
                        && super::format::style(c))
            })
        }) {
            return Err("IRC: invalid command controls".into());
        }
        Ok(Self {
            prefix,
            command: command.into(),
            params,
        })
    }
}
#[derive(Default)]
pub struct Decoder {
    pending: Vec<u8>,
    failed: bool,
}
impl Decoder {
    pub fn has_partial(&self) -> bool {
        !self.pending.is_empty()
    }
    pub fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Message>> {
        if self.failed {
            return Err("IRC: decoder requires a new connection".into());
        }
        let result = (|| {
            if bytes.len() > 4096 {
                return Err("IRC: input chunk exceeds bounds".into());
            }
            let mut messages = Vec::new();
            for &b in bytes {
                if self.pending.len() == MAX_LINE {
                    return Err("IRC: protocol line exceeds bounds".into());
                }
                self.pending.push(b);
                if b == b'\n' {
                    if messages.len() == 128 || !self.pending.ends_with(b"\r\n") {
                        return Err("IRC: invalid line framing or message batch".into());
                    }
                    let line = std::str::from_utf8(&self.pending[..self.pending.len() - 2])
                        .map_err(|_| "IRC: protocol line is not UTF-8")?;
                    messages.push(Message::parse(line)?);
                    self.pending.clear();
                }
            }
            Ok(messages)
        })();
        if result.is_err() {
            self.failed = true;
            self.pending.clear();
        }
        result
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum Event {
    Ignore,
    Reply(String),
    Authenticate,
    Identify,
    /// Send the invite command, then wait for the bot's INVITE or the timeout.
    Invite,
    /// The channel refused the join as invite-only: ask again after this many seconds.
    Retry(u64),
    Join,
    Joined,
    Announcement(String),
    /// A channel message from the sender's nickname under another user or
    /// host: nothing is read from it, but its prefix shows a moved announcer.
    Stranger(String),
    /// An error reply the client does not act on, sanitised, for the log.
    ServerReply(String),
    /// What the invite bot told this client before the join, sanitised.
    BotReply(String),
}
pub struct Protocol {
    source: super::Source,
    registered: bool,
    joined: bool,
    authentication: super::sasl::Negotiation,
    identification: super::nickserv::Negotiation,
    invitation: super::invite::Negotiation,
    /// The values of the source's secrets, kept out of every server text.
    secrets: Vec<String>,
    /// The latest refusal, and whether it ended the connection.
    refusal: Option<Refusal>,
    refused: bool,
    /// The latest error reply from the server, sanitised.
    reply: Option<String>,
}
impl Protocol {
    pub fn new(source: super::Source) -> Self {
        let authentication = super::sasl::Negotiation::new(source.sasl.is_some());
        let identification = super::nickserv::Negotiation::new(source.nickserv.clone());
        let invitation = super::invite::Negotiation::new(&source);
        let secrets = source.secret_values();
        Self {
            source,
            registered: false,
            joined: false,
            authentication,
            identification,
            invitation,
            secrets,
            refusal: None,
            refused: false,
            reply: None,
        }
    }
    /// Whether the server accepted the registration.
    pub(crate) fn registered(&self) -> bool {
        self.registered
    }
    /// Whether the channel was joined on this connection.
    pub(crate) fn joined(&self) -> bool {
        self.joined
    }
    /// The refusal that ended the connection.
    pub(crate) fn refused(&self) -> Option<&Refusal> {
        self.refusal.as_ref().filter(|_| self.refused)
    }
    /// The latest refusal, even one the client answered by asking again.
    pub(crate) fn refusal(&self) -> Option<&Refusal> {
        self.refusal.as_ref()
    }
    /// The latest error reply from the server, sanitised.
    pub(crate) fn reply(&self) -> Option<&str> {
        self.reply.as_deref()
    }
    /// Invite commands sent on this connection.
    pub(crate) fn invite_requests(&self) -> u32 {
        self.invitation.requests()
    }
    /// Whether the bot's INVITE, not the end of the wait, opened the latest join.
    pub(crate) fn invited(&self) -> bool {
        self.invitation.invited()
    }
    /// What the invite command achieved, when the source has one.
    pub(crate) fn invite_summary(&self) -> Option<String> {
        let invite = self.source.invite.as_ref()?;
        Some(self.invitation.summary(&invite.nick))
    }
    /// What the client waits for from the server, or nothing once joined.
    pub(crate) fn waiting_for(&self) -> Option<String> {
        if self.joined {
            None
        } else if !self.registered && self.authentication.pending() {
            Some("SASL authentication".into())
        } else if !self.registered {
            Some("registration".into())
        } else if !self.identification.ready() {
            Some("NickServ identification".into())
        } else if self.invitation.waiting() {
            Some("an INVITE".into())
        } else {
            Some(format!("the join of {}", self.source.channel))
        }
    }
    /// Keeps a refusal, and gives its reason when it ends the connection.
    fn refuse(&mut self, refusal: Refusal, fatal: bool) -> String {
        let reason = refusal.reason();
        self.reply = Some(refusal.reply.clone());
        self.refusal = Some(refusal);
        self.refused = fatal;
        reason
    }
    /// A refusal from a reply, in plain words when its numeric is known.
    fn refusal_of(&self, m: &Message) -> Refusal {
        let plain = match m.command.as_str() {
            "ERROR" => "the server closed the link",
            "473" if self.invitation.invited() => {
                "invite-only channel refused the join despite an INVITE"
            }
            command => super::diagnosis::plain(command).unwrap_or("refused"),
        };
        Refusal::new(m, plain, &self.secrets)
    }
    /// An error numeric for this client that nothing else answers. 422 only
    /// says that the server has no message of the day.
    fn unanswered(&self, m: &Message) -> bool {
        m.command.len() == 3
            && m.command.bytes().all(|b| b.is_ascii_digit())
            && matches!(m.command.as_bytes()[0], b'4' | b'5')
            && m.command != "422"
            && m.prefix.as_ref().is_none_or(|p| !p.contains(['!', '@']))
            && m.params
                .first()
                .is_some_and(|p| p == "*" || p.eq_ignore_ascii_case(&self.source.nickname))
    }
    /// A user message to this client from the invite bot, before the join.
    fn from_invite_bot(&self, m: &Message) -> bool {
        let Some(invite) = &self.source.invite else {
            return false;
        };
        let sender = m.prefix.as_deref().and_then(|p| p.split_once('!'));
        let by_bot = sender.is_some_and(|(nick, _)| nick.eq_ignore_ascii_case(&invite.nick));
        by_bot
            && !self.joined
            && m.params.len() == 2
            && m.params[0].eq_ignore_ascii_case(&self.source.nickname)
    }
    /// Whether a reply names the configured channel after its target.
    fn for_channel(&self, m: &Message) -> bool {
        m.params
            .get(1)
            .is_some_and(|p| p.eq_ignore_ascii_case(&self.source.channel))
    }
    /// The wait for an invitation, or the delay before asking again, is over.
    pub fn elapsed(&mut self) -> Event {
        if self.joined {
            return Event::Ignore;
        }
        self.invitation.elapsed()
    }
    pub fn receive(&mut self, m: &Message) -> Result<Event> {
        let result = self.receive_inner(m);
        if result.is_err() {
            self.identification.fail();
        }
        result
    }
    fn receive_inner(&mut self, m: &Message) -> Result<Event> {
        if let Some(event) = self.identification.receive(m, &self.source.nickname)? {
            return Ok(self.invitation.identified(event));
        }
        if let Some(event) = self.authentication.receive(m, &self.source.nickname)? {
            return Ok(event);
        }
        match m.command.as_str() {
            "PING" if (1..=2).contains(&m.params.len()) => Ok(Event::Reply(format!(
                "PONG :{}",
                m.params.last().ok_or("IRC: missing ping token")?
            ))),
            "001"
                if !self.registered
                    && m.prefix.as_ref().is_some_and(|p| !p.contains(['!', '@']))
                    && m.params
                        .first()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&self.source.nickname)) =>
            {
                self.registered = true;
                let event = self.identification.begin()?;
                Ok(self.invitation.identified(event))
            }
            "366"
                if self.registered
                    && self.identification.ready()
                    && m.prefix.as_ref().is_some_and(|p| !p.contains(['!', '@']))
                    && m.params.len() >= 2
                    && m.params[0].eq_ignore_ascii_case(&self.source.nickname)
                    && m.params[1].eq_ignore_ascii_case(&self.source.channel) =>
            {
                self.joined = true;
                Ok(Event::Joined)
            }
            "JOIN"
                if self.registered
                    && self.identification.ready()
                    && m.params
                        .first()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&self.source.channel))
                    && self.own_sender(m) =>
            {
                self.joined = true;
                Ok(Event::Joined)
            }
            "INVITE"
                if self.registered
                    && self.identification.ready()
                    && !self.joined
                    && super::invite::invitation(
                        m,
                        &self.source.nickname,
                        &self.source.channel,
                    ) =>
            {
                Ok(self.invitation.invited_by_bot())
            }
            "473"
                if !self.joined
                    && m.prefix.as_ref().is_some_and(|p| !p.contains(['!', '@']))
                    && m.params.len() >= 2
                    && m.params[0].eq_ignore_ascii_case(&self.source.nickname)
                    && m.params[1].eq_ignore_ascii_case(&self.source.channel) =>
            {
                let refusal = self.refusal_of(m);
                match self.invitation.refused() {
                    Ok(Some(event)) => {
                        self.refuse(refusal, false);
                        Ok(event)
                    }
                    Ok(None) => Err(self.refuse(refusal, true)),
                    Err(error) => {
                        self.refuse(refusal, true);
                        Err(error)
                    }
                }
            }
            "KICK"
                if m.params.len() >= 2
                    && m.params[0].eq_ignore_ascii_case(&self.source.channel)
                    && m.params[1].eq_ignore_ascii_case(&self.source.nickname) =>
            {
                Err("IRC: channel membership ended".into())
            }
            "PART"
                if self.own_sender(m)
                    && m.params
                        .first()
                        .is_some_and(|p| p.eq_ignore_ascii_case(&self.source.channel)) =>
            {
                Err("IRC: channel membership ended".into())
            }
            "ERROR" | "432" | "433" | "436" | "437" | "451" | "463" | "464" | "465" => {
                let refusal = self.refusal_of(m);
                Err(self.refuse(refusal, true))
            }
            "471" | "473" | "474" | "475" => {
                let refusal = self.refusal_of(m);
                Err(self.refuse(refusal, true))
            }
            // Numerics that other replies share refuse only the configured channel.
            "403" | "405" | "477" | "489" if self.for_channel(m) => {
                let refusal = self.refusal_of(m);
                Err(self.refuse(refusal, true))
            }
            "NOTICE" | "PRIVMSG"
                if self.joined
                    && m.params.len() == 2
                    && m.params[0].eq_ignore_ascii_case(&self.source.channel)
                    && m.prefix.as_deref().is_some_and(|p| self.source.sent_by(p)) =>
            {
                Ok(self
                    .source
                    .wire_payload(&m.params[1])?
                    .map_or(Event::Ignore, Event::Announcement))
            }
            "NOTICE" | "PRIVMSG"
                if self.joined
                    && m.params.len() == 2
                    && m.params[0].eq_ignore_ascii_case(&self.source.channel)
                    && m.prefix.as_deref().is_some_and(|p| self.namesake(p)) =>
            {
                Ok(Event::Stranger(m.prefix.clone().unwrap_or_default()))
            }
            "NOTICE" | "PRIVMSG" if self.from_invite_bot(m) => {
                let reply = super::diagnosis::sanitize(&m.params[1], &self.secrets);
                Ok(Event::BotReply(reply))
            }
            _ if self.unanswered(m) => {
                let reply = super::diagnosis::reply(m, &self.secrets);
                self.reply = Some(reply.clone());
                Ok(Event::ServerReply(reply))
            }
            _ => Ok(Event::Ignore),
        }
    }
    /// Another user or host behind the nickname of a configured announcer.
    fn namesake(&self, prefix: &str) -> bool {
        let nick = |p: &str| p.split('!').next().map(str::to_ascii_lowercase);
        !self.source.sent_by(prefix) && self.source.senders().any(|s| nick(s) == nick(prefix))
    }
    fn own_sender(&self, m: &Message) -> bool {
        m.prefix
            .as_deref()
            .and_then(|p| p.split('!').next())
            .is_some_and(|p| p.eq_ignore_ascii_case(&self.source.nickname))
    }
}
