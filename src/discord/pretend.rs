//! For the tests only: a pretend Discord app and a pretend discord.com. The app speaks the frames of the real one
//! over a pipe in memory (written here once more, not with `frame`/`read_frame`, so a mistake there shows), knows
//! which client ids and tokens are good, and notes down every command it gets. discord.com hands out tokens for
//! codes and refresh tokens; its answers go through the real `read_token`.
//!
//! Nothing here touches the real Discord or the internet.

use std::cell::RefCell;
use std::collections::{BTreeMap, VecDeque};
use std::io::{self, Read, Write};
use std::rc::Rc;

use serde_json::{Value, json};

use super::{CLOSE, Connection, Error, FRAME, Grant, HANDSHAKE, PING, PONG, Token, read_token};

/// The user's own id in the pretend Discord.
pub const ME: &str = "100";
pub const CLIENT_ID: &str = "123";
pub const SECRET: &str = "secret";

pub type Shared = Rc<RefCell<World>>;

pub struct World {
    // ----- the Discord app -----
    pub running: bool,
    /// The client ids Discord knows.
    pub client_ids: Vec<String>,
    /// The access tokens Discord accepts.
    pub tokens: Vec<String>,
    /// The answer to GET_SELECTED_VOICE_CHANNEL (`Null`: in no call).
    pub channel: Value,
    pub guilds: BTreeMap<String, String>,
    /// What the user does when Discord asks: `true` = Authorize.
    pub authorizes: bool,
    /// After this command the connection breaks – no answer comes.
    pub hang_up_on: Option<&'static str>,
    /// After this command Discord closes the connection (CLOSE frame).
    pub close_on: Option<&'static str>,
    /// This command is answered with an ERROR event (code, message).
    pub refuse: Option<(&'static str, i64, &'static str)>,
    /// Before every answer an event nobody subscribed to and a ping.
    pub chatty: bool,
    /// Every command, in order: (cmd, args).
    pub sent: Vec<(String, Value)>,
    pub pongs: usize,
    /// How often a connection was opened (also failed tries).
    pub opened: usize,
    // ----- discord.com -----
    pub internet: bool,
    pub codes: Vec<String>,
    pub refresh_tokens: Vec<String>,
    /// discord.com refuses every refresh token (revoked).
    pub revoked: bool,
    pub expires_in: u64,
    /// Every token request: "code:…" or "refresh:…".
    pub requests: Vec<String>,
    issued: u32,
}

impl World {
    /// Discord runs, knows the client id, the user is in no call, the internet works.
    pub fn new() -> Shared {
        Rc::new(RefCell::new(World {
            running: true,
            client_ids: vec![CLIENT_ID.into()],
            tokens: vec![],
            channel: Value::Null,
            guilds: BTreeMap::new(),
            authorizes: true,
            hang_up_on: None,
            close_on: None,
            refuse: None,
            chatty: false,
            sent: vec![],
            pongs: 0,
            opened: 0,
            internet: true,
            codes: vec![],
            refresh_tokens: vec![],
            revoked: false,
            expires_in: 7 * 24 * 3600,
            requests: vec![],
            issued: 0,
        }))
    }

    /// The names of the commands sent so far.
    pub fn commands(&self) -> Vec<&str> {
        self.sent.iter().map(|(cmd, _)| cmd.as_str()).collect()
    }

    /// The `args` of every SET_ACTIVITY so far.
    pub fn activities(&self) -> Vec<&Value> {
        self.sent.iter().filter(|(cmd, _)| cmd == "SET_ACTIVITY").map(|(_, args)| args).collect()
    }

    /// A token as discord.com hands it out – Discord accepts it from then on.
    pub fn issue(&mut self) -> (String, String) {
        self.issued += 1;
        let (access, refresh) = (format!("a{}", self.issued), format!("r{}", self.issued));
        self.tokens.push(access.clone());
        self.refresh_tokens.push(refresh.clone());
        (access, refresh)
    }
}

/// Opens a connection to the pretend Discord, as `Connection::open` does to the real one.
pub fn open(world: &Shared, client_id: &str) -> Result<Connection, Error> {
    world.borrow_mut().opened += 1;
    if !world.borrow().running {
        return Err(Error::Gone("Discord is not running (no discord-ipc pipe)".into()));
    }
    Connection::start(Box::new(Pipe { world: world.clone(), written: vec![], answers: VecDeque::new(), ended: false, signed_in: false }), client_id)
}

/// A token request to the pretend discord.com, as `discord::token` makes it to the real one.
pub fn token(world: &Shared, client_id: &str, client_secret: &str, grant: Grant) -> Result<Token, Error> {
    let mut w = world.borrow_mut();
    let used = match grant {
        Grant::Code(code) => format!("code:{code}"),
        Grant::Refresh(token) => format!("refresh:{token}"),
    };
    w.requests.push(used);
    if !w.internet {
        return Err(Error::Gone("discord.com cannot be reached: no internet".into()));
    }
    let (status, body) = if client_id != CLIENT_ID || client_secret != SECRET {
        (401, json!({"error": "invalid_client"}))
    } else {
        let good = match grant {
            Grant::Code(code) => w.codes.iter().position(|c| c == code).map(|i| w.codes.remove(i)).is_some(),
            Grant::Refresh(token) => !w.revoked && w.refresh_tokens.iter().position(|t| t == token).map(|i| w.refresh_tokens.remove(i)).is_some(),
        };
        if good {
            let (access, refresh) = w.issue();
            (200, json!({"access_token": access, "refresh_token": refresh, "expires_in": w.expires_in, "token_type": "Bearer", "scope": "rpc identify"}))
        } else {
            (400, json!({"error": "invalid_grant", "error_description": "Invalid \"code\" in request."}))
        }
    };
    read_token(status, &body.to_string())
}

/// One end of the pipe; the other end is the pretend Discord app.
struct Pipe {
    world: Shared,
    /// Written by the program and not yet a whole frame.
    written: Vec<u8>,
    answers: VecDeque<u8>,
    /// The connection broke or was closed: nothing more is answered.
    ended: bool,
    /// AUTHENTICATE worked on this connection.
    signed_in: bool,
}

fn bytes(op: u32, data: &Value) -> Vec<u8> {
    let body = data.to_string().into_bytes();
    [op.to_le_bytes(), (body.len() as u32).to_le_bytes()].concat().into_iter().chain(body).collect()
}

impl Pipe {
    fn answer(&mut self, op: u32, data: Value) {
        self.answers.extend(bytes(op, &data));
    }

    fn got(&mut self, op: u32, data: Value) {
        match op {
            HANDSHAKE => {
                let known = self.world.borrow().client_ids.iter().any(|id| data["client_id"] == id.as_str());
                if known && data["v"] == 1 {
                    self.answer(FRAME, json!({"cmd": "DISPATCH", "evt": "READY", "data": {"v": 1, "user": {"id": ME}}}));
                } else {
                    self.answer(CLOSE, json!({"code": 4000, "message": "Invalid Client ID"}));
                    self.ended = true;
                }
            }
            PONG => self.world.borrow_mut().pongs += 1,
            FRAME => self.command(data),
            _ => {}
        }
    }

    fn command(&mut self, data: Value) {
        let cmd = data["cmd"].as_str().unwrap_or_default().to_string();
        let nonce = data["nonce"].clone();
        let args = data["args"].clone();
        let mut w = self.world.borrow_mut();
        w.sent.push((cmd.clone(), args.clone()));
        if w.hang_up_on == Some(cmd.as_str()) {
            drop(w);
            self.ended = true;
            return;
        }
        if w.close_on == Some(cmd.as_str()) {
            drop(w);
            self.answer(CLOSE, json!({"code": 1000, "message": "Discord is shutting down"}));
            self.ended = true;
            return;
        }
        let error = |code: i64, message: &str| json!({"cmd": cmd, "evt": "ERROR", "nonce": nonce, "data": {"code": code, "message": message}});
        let fine = |data: Value| json!({"cmd": cmd, "evt": null, "nonce": nonce, "data": data});
        let answer = match (cmd.as_str(), w.refuse) {
            (c, Some((refused, code, message))) if c == refused => error(code, message),
            ("AUTHORIZE", _) if w.authorizes => {
                let code = format!("code{}", w.codes.len() + 1);
                w.codes.push(code.clone());
                fine(json!({"code": code}))
            }
            ("AUTHORIZE", _) => error(5000, "OAuth2 Error: access_denied: The resource owner or authorization server denied the request"),
            ("AUTHENTICATE", _) if w.tokens.iter().any(|t| args["access_token"] == t.as_str()) => {
                self.signed_in = true;
                fine(json!({"user": {"id": ME, "username": "max", "global_name": "Max"}, "application": {"name": "Phone call"}, "scopes": ["rpc", "identify"], "expires": "2030-01-01T00:00:00.000Z"}))
            }
            ("AUTHENTICATE", _) => error(4009, "Invalid access token"),
            (_, _) if !self.signed_in && cmd != "SET_ACTIVITY" => error(4006, "Not authenticated or invalid scope"),
            ("GET_SELECTED_VOICE_CHANNEL", _) => fine(w.channel.clone()),
            ("GET_GUILD", _) => match w.guilds.get(args["guild_id"].as_str().unwrap_or_default()) {
                Some(name) => fine(json!({"id": args["guild_id"], "name": name})),
                None => error(4003, "Invalid guild"),
            },
            ("SET_ACTIVITY", _) => fine(args["activity"].clone()),
            _ => error(4000, "Unknown command"),
        };
        let chatty = w.chatty;
        drop(w);
        if chatty {
            self.answer(FRAME, json!({"cmd": "DISPATCH", "evt": "VOICE_STATE_UPDATE", "data": {}}));
            self.answer(FRAME, json!({"cmd": cmd, "evt": null, "nonce": "someone-else", "data": {"code": "not yours"}}));
            self.answer(PING, json!({"ping": 7}));
        }
        self.answer(FRAME, answer);
    }
}

impl Write for Pipe {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.ended {
            return Err(io::Error::new(io::ErrorKind::BrokenPipe, "The pipe is being closed."));
        }
        self.written.extend_from_slice(buf);
        while self.written.len() >= 8 {
            let op = u32::from_le_bytes(self.written[0..4].try_into().unwrap());
            let len = u32::from_le_bytes(self.written[4..8].try_into().unwrap()) as usize;
            if self.written.len() < 8 + len {
                break;
            }
            let body: Vec<u8> = self.written.drain(..8 + len).skip(8).collect();
            let data = serde_json::from_slice(&body).expect("the program sends JSON");
            self.got(op, data);
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for Pipe {
    /// Nothing more to read = the end of the pipe (a broken connection reads that way too).
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = buf.len().min(self.answers.len());
        for (to, from) in buf.iter_mut().zip(self.answers.drain(..n)) {
            *to = from;
        }
        Ok(n)
    }
}
