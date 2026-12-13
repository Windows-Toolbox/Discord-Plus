//! Discord Plus – extensions for Discord that run in the background.
//!
//! So far one function, the call status: it shows "In a call" in Discord as soon as you are on a call or in a
//! voice chat. Discord shows server voice chats only to people with access to the server, private calls to nobody.
//! So this program sets an activity of its own (Rich Presence, "Playing …") – everybody sees it who otherwise sees
//! what you play.
//!
//! How it works: every few seconds the program asks the Discord app which voice channel you are in
//! (GET_SELECTED_VOICE_CHANNEL) – that includes private and group calls. When something changes, it sets the
//! activity anew (SET_ACTIVITY) or clears it. For that it has to be signed in once: "Connect" on its page makes
//! Discord ask in the app. The program never asks by itself – so nothing pops up in the middle of a game.
//!
//! The files:
//!   main.rs      settings, the page, and the worker that keeps the connection to Discord
//!   discord.rs   talks to the Discord app (named pipe) and to discord.com (login)
//!   activity.rs  what is shown in Discord, from the voice channel and the settings – also for the preview
//!
//! Everything else – the pipe to the Toolbox, loading and saving, the tray menu, single instance – is the kit's job
//! (Toolbox\DESIGN.md 5). New functions become a section of the page and a step of the same worker: one
//! connection to Discord, used by one thread.
#![windows_subsystem = "windows"]

mod activity;
mod discord;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kit::app::{self, Program, Runtime};
use kit::page::Builder;
use kit::proto::{Health, MenuEntry, Status, Tray};
use kit::{file, process, t};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use activity::{BESIDE_NAME, Channel, KINDS, Place};
use discord::{Connection, Error, Grant};

/// Between two questions while Discord runs.
const POLL: Duration = Duration::from_secs(3);
/// Until the next try when Discord does not run or something is missing.
const WAIT: Duration = Duration::from_secs(15);
const PORTAL: &str = "https://discord.com/developers/applications";

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ShowFor {
    #[default]
    Both,
    /// Only calls (direct and group).
    Calls,
    /// Only voice chats on servers.
    Servers,
}

/// The settings. A new setting = one field here + one line in `page`.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Settings {
    /// From the Developer Portal (OAuth2 → Client ID).
    pub client_id: String,
    /// From there too (OAuth2 → Reset Secret) – it stays on this PC.
    pub client_secret: String,
    /// Off = show nothing (the program keeps running). On by default: it is what the program is for.
    pub call_status: bool,
    pub show_for: ShowFor,
    /// Empty = the standard text of the chosen language ("In a call").
    pub text_call: String,
    /// The same for servers ("In a voice chat").
    pub text_server: String,
    /// "… with Anna, Tom" and the profile picture – all your friends then see them.
    pub names: bool,
    /// Server and channel, or the group's name.
    pub place: bool,
    /// "3 people" (not for calls of two).
    pub count: bool,
    /// "12:34 elapsed" – counts from the moment the program notices the call.
    pub duration: bool,
    /// One of `activity::KINDS`.
    pub kind: u8,
    /// What stands next to your name in the member list (`activity::BESIDE_NAME`).
    pub beside_name: u8,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            client_id: String::new(),
            client_secret: String::new(),
            call_status: true,
            show_for: ShowFor::Both,
            text_call: String::new(),
            text_server: String::new(),
            names: false,
            place: false,
            count: true,
            duration: true,
            kind: 0,
            beside_name: 2,
        }
    }
}

impl Settings {
    fn has_credentials(&self) -> bool {
        !self.client_id.trim().is_empty() && !self.client_secret.trim().is_empty()
    }
}

/// The sign-in at Discord (`data\login.json`). Written only by the worker – apart from the settings, so the two
/// never overwrite each other.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Default)]
#[serde(default)]
struct Login {
    /// The client id the token belongs to.
    client_id: String,
    access_token: String,
    refresh_token: String,
    /// Unix time in seconds at which the access token ends.
    expires: u64,
    user: String,
    /// Name of the Discord app.
    app: String,
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn login_file() -> PathBuf {
    app::data_dir().join("login.json")
}

/// Never half a file, even if the PC goes off meanwhile (`file::write`) – that would mean "Connect" again.
fn save_login(file: &Path, login: &Login) {
    let written = file::write(file, serde_json::to_string_pretty(login).unwrap_or_default().as_bytes());
    if let Err(e) = written {
        app::log(&format!("the sign-in could not be saved: {e}"));
    }
}

/// The saved sign-in. No file is none, and one that stays locked by another program counts as none too.
fn load_login(file: &Path) -> Login {
    match file::read(file) {
        Ok(text) => read_login(&text),
        Err(e) => {
            if e.kind() != std::io::ErrorKind::NotFound {
                app::log(&format!("the sign-in could not be read: {e}"));
            }
            Login::default()
        }
    }
}

/// The content of `login.json`; a broken file counts as no sign-in.
fn read_login(text: &str) -> Login {
    serde_json::from_str(text).unwrap_or_default()
}

/// What the worker needs from outside itself: the Discord app, discord.com, the clock, the log and the file with
/// the sign-in. The tests put a pretend one in its place (`discord::pretend`).
trait Outside {
    fn open(&mut self, client_id: &str) -> Result<Connection, Error>;
    fn token(&mut self, client_id: &str, client_secret: &str, grant: Grant) -> Result<discord::Token, Error>;
    fn now(&self) -> u64;
    fn save_login(&mut self, login: &Login);
    fn log(&mut self, text: &str);
}

/// The real outside.
struct Real;

impl Outside for Real {
    fn open(&mut self, client_id: &str) -> Result<Connection, Error> {
        Connection::open(client_id)
    }

    fn token(&mut self, client_id: &str, client_secret: &str, grant: Grant) -> Result<discord::Token, Error> {
        discord::token(client_id, client_secret, grant)
    }

    fn now(&self) -> u64 {
        now()
    }

    fn save_login(&mut self, login: &Login) {
        save_login(&login_file(), login);
    }

    fn log(&mut self, text: &str) {
        app::log(text);
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Phase {
    Starting,
    /// Client id or secret are missing.
    Setup,
    DiscordMissing,
    SignedOut,
    /// The token has to be renewed, but discord.com cannot be reached.
    Offline,
    /// Discord is asking the user to authorize.
    Asking,
    Ready,
    InCall,
    Failed,
}

/// What the worker last found out – for the status line, the tray and the page.
#[derive(Debug, Clone, PartialEq)]
struct Report {
    phase: Phase,
    message: String,
    /// What Discord reports right now ("Private call with Anna") – only while signed in. For testing.
    heard: Option<String>,
    user: String,
    app: String,
}

impl Report {
    fn starting() -> Report {
        Report { phase: Phase::Starting, message: t!("message.starting"), heard: None, user: String::new(), app: String::new() }
    }

    fn health(&self) -> Health {
        match self.phase {
            Phase::InCall | Phase::Ready => Health::Ok,
            Phase::Failed => Health::Bad,
            _ => Health::Warn,
        }
    }
}

/// What the page asks the worker to do – only the worker talks to Discord.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Order {
    Connect,
    SignOut,
}

struct Plus {
    settings: Settings,
    report: Report,
    orders: Vec<Order>,
    /// The worker is at work (the workers are switched on).
    running: bool,
}

impl Program for Plus {
    type Settings = Settings;
    const META: kit::Meta = kit::meta!();

    fn page(&self, p: &mut Builder, s: &Settings) {
        let r = &self.report;
        let signed_in = self.running && !r.user.is_empty() && !matches!(r.phase, Phase::Setup | Phase::SignedOut);
        p.section(t!("page.status"), |p| {
            if self.running {
                p.status(r.message.clone(), r.health());
                if let Some(heard) = &r.heard {
                    p.text(t!("page.heard", text = heard));
                }
            } else {
                p.text(t!("page.stopped"));
            }
        });
        p.section(t!("page.setup"), |p| {
            p.text(t!("page.setup.text"));
            p.buttons(|b| {
                b.button(t!("page.portal"), "portal").button(t!("page.copy_redirect"), "copy_redirect");
            });
            p.entry(t!("page.client_id"), "client_id");
            p.secret(t!("page.client_secret"), "client_secret");
            p.buttons(|b| {
                // Not while Discord asks already: a second click would make it ask a second time.
                if r.phase != Phase::Asking {
                    b.button(t!("page.connect"), "connect");
                }
                if signed_in {
                    b.button(t!("page.sign_out"), "sign_out");
                }
            });
            if signed_in {
                let text = if r.app.is_empty() { t!("page.connected", user = r.user) } else { t!("page.connected_app", user = r.user, app = r.app) };
                p.status(text, Health::Ok);
            } else if !s.has_credentials() {
                p.status(t!("page.not_set_up"), Health::Warn);
            } else if r.phase == Phase::Asking {
                p.status(t!("message.authorize"), Health::Warn);
            } else if self.running {
                p.status(t!("page.not_connected"), Health::Warn);
            } else {
                p.text(t!("page.must_run"));
            }
        });
        p.section(t!("page.call_status"), |p| {
            p.text(t!("page.call_status.text"));
            p.switch(t!("page.show"), "call_status");
            p.choice(t!("page.show_for"), "show_for", &[("both", t!("page.show_for.both")), ("calls", t!("page.show_for.calls")), ("servers", t!("page.show_for.servers"))]);
            p.entry(t!("page.text_call", standard = t!("standard.text_call")), "text_call");
            p.entry(t!("page.text_server", standard = t!("standard.text_server")), "text_server");
            p.switch(t!("page.names"), "names");
            if s.names {
                p.status(t!("page.names.warning"), Health::Warn);
            }
            p.switch(t!("page.place"), "place");
            p.switch(t!("page.count"), "count");
            p.switch(t!("page.duration"), "duration");
            let kinds: Vec<(u8, String)> = KINDS.iter().map(|k| (*k, t!(&format!("kind.{k}")))).collect();
            p.choice(t!("page.kind"), "kind", &kinds);
            p.choice(t!("page.beside_name"), "beside_name", &[(BESIDE_NAME[0], t!("page.beside_name.app")), (BESIDE_NAME[1], t!("page.beside_name.text"))]);
            p.text(t!("page.beside_name.info"));
        });
        p.section(t!("page.preview"), |p| {
            p.text(activity::preview(s, Some(r.app.as_str()).filter(|a| !a.is_empty())));
            p.text(t!("page.preview.text"));
        });
        p.section(t!("page.good_to_know"), |p| p.text(t!("page.notes")));
        p.section(t!("page.advanced"), |p| {
            p.buttons(|b| {
                b.button(t!("page.open_log"), "open_log").button(t!("page.open_settings"), "open_settings").button(t!("page.reset"), "reset");
            });
        });
    }

    fn status(&self, running: bool) -> Status {
        if running { Status { running, state: self.report.health(), text: self.report.message.clone() } } else { Status::default() }
    }

    fn tray(&self) -> Tray {
        let check = if self.settings.call_status { "✓ " } else { "" };
        Tray { line: self.report.message.clone(), menu: vec![MenuEntry { label: format!("{check}{}", t!("menu.call_status")), action: "toggle".into() }], live: vec![] }
    }

    fn applied(&mut self, s: &Settings) {
        self.settings = s.clone();
    }

    fn action(&mut self, name: &str, s: &mut Settings) -> Option<String> {
        match name {
            "portal" => {
                process::open(PORTAL);
            }
            "copy_redirect" => {
                return process::copy_text(discord::REDIRECT_URI).then(|| t!("toast.copied", text = discord::REDIRECT_URI));
            }
            "connect" if !s.has_credentials() => return Some(t!("toast.credentials_missing")),
            // The worker makes the connection; it only works while the program runs.
            "connect" if !self.running => return Some(t!("toast.start_first")),
            // Asked already (a double click, or Discord is asking right now): once is enough.
            "connect" if self.report.phase == Phase::Asking || self.orders.contains(&Order::Connect) => {}
            "connect" => self.orders.push(Order::Connect),
            "sign_out" => self.orders.push(Order::SignOut),
            "toggle" => s.call_status = !s.call_status,
            "open_log" => {
                process::open(&app::data_dir().join("log.txt").to_string_lossy());
            }
            "open_settings" => {
                process::open(&app::data_dir().join("settings.json").to_string_lossy());
            }
            // The credentials stay – otherwise the whole setup would have to be repeated.
            "reset" => {
                *s = Settings { client_id: s.client_id.clone(), client_secret: s.client_secret.clone(), ..Default::default() };
                return Some(t!("toast.reset"));
            }
            _ => {}
        }
        None
    }
}

// ---------- the worker ----------

/// The connection to Discord and everything known through it. Lives on the worker's thread.
struct Session {
    conn: Option<Connection>,
    /// AUTHENTICATE worked on this connection.
    signed_in: bool,
    /// The user's id (from AUTHENTICATE) – not to show oneself as "with …".
    me: Option<String>,
    /// Why the last "Connect" failed (stays until the next one).
    connect_error: Option<String>,
    /// The last renewal of the token found no internet (discord.com could not be reached). Stays until the program
    /// is signed in or discord.com answers – so the log says it once, not at every try.
    offline: bool,
    /// guild id → name (Discord is asked once per server).
    servers: BTreeMap<String, String>,
    /// Channel id and start time of the current call.
    call: Option<(String, u64)>,
    /// The activity last sent to Discord (sent again only when it changes: Discord allows at most 5 changes in
    /// 20 seconds).
    shown: Option<Value>,
    login: Login,
    report: Report,
    outside: Box<dyn Outside>,
}

impl Session {
    fn new() -> Session {
        Session::with(Box::new(Real), load_login(&login_file()))
    }

    fn with(outside: Box<dyn Outside>, login: Login) -> Session {
        Session { conn: None, signed_in: false, me: None, connect_error: None, offline: false, servers: BTreeMap::new(), call: None, shown: None, login, report: Report::starting(), outside }
    }

    fn say(&mut self, phase: Phase, message: String, channel: Option<&Channel>) {
        if phase == Phase::Failed && message != self.report.message {
            self.outside.log(&message);
        }
        let heard = self.signed_in.then(|| activity::channel_text(channel));
        self.report = Report { phase, message, heard, user: self.login.user.clone(), app: self.login.app.clone() };
    }

    /// Makes the connection to Discord if there is none yet (for this client id).
    fn connect(&mut self, s: &Settings) -> Result<&mut Connection, Error> {
        let client_id = s.client_id.trim();
        if self.conn.as_ref().is_some_and(|c| c.client_id != client_id) {
            self.disconnect();
        }
        if self.conn.is_none() {
            self.conn = Some(self.outside.open(client_id)?);
            self.signed_in = false;
            self.shown = None;
        }
        Ok(self.conn.as_mut().expect("just made"))
    }

    /// Closing the connection also clears the activity in Discord.
    fn disconnect(&mut self) {
        self.conn = None;
        self.signed_in = false;
        self.shown = None;
        self.call = None;
    }

    fn save_token(&mut self, s: &Settings, token: discord::Token) {
        self.login.client_id = s.client_id.trim().to_string();
        self.login.access_token = token.access_token;
        if let Some(refresh) = token.refresh_token {
            self.login.refresh_token = refresh;
        }
        self.login.expires = self.outside.now() + token.expires_in;
        self.outside.save_login(&self.login);
    }

    /// A new token through the refresh token (without asking in Discord). `false`: "Connect" is needed again.
    fn refresh(&mut self, s: &Settings) -> bool {
        if self.login.refresh_token.is_empty() {
            return false;
        }
        match self.outside.token(s.client_id.trim(), s.client_secret.trim(), Grant::Refresh(&self.login.refresh_token)) {
            Ok(token) => {
                self.offline = false;
                self.save_token(s, token);
                true
            }
            // Discord's own "no": expired or revoked – connect anew.
            Err(Error::Discord { message, .. }) => {
                self.offline = false;
                self.outside.log(&format!("refreshing the token: {message}"));
                self.login.access_token.clear();
                false
            }
            // No internet: the token is kept and tried again later.
            Err(Error::Gone(message)) => {
                if !self.offline {
                    self.outside.log(&format!("refreshing the token: {message}"));
                }
                self.offline = true;
                false
            }
        }
    }

    fn signed_in_as(&mut self, answer: &Value) {
        self.signed_in = true;
        self.offline = false;
        self.connect_error = None;
        let user = &answer["user"];
        self.me = user["id"].as_str().map(str::to_string);
        let name = user["global_name"].as_str().or(user["username"].as_str()).unwrap_or_default().to_string();
        let app = answer["application"]["name"].as_str().unwrap_or_default().to_string();
        if (&self.login.user, &self.login.app) != (&name, &app) {
            self.login.user = name;
            self.login.app = app;
            self.outside.save_login(&self.login);
        }
    }

    /// Signs in with the saved token – renewed first if it ends within a day or Discord refuses it.
    /// `Ok(false)`: "Connect" is needed.
    fn sign_in(&mut self, s: &Settings) -> Result<bool, Error> {
        if self.login.client_id != s.client_id.trim() || self.login.access_token.is_empty() {
            self.offline = false;
            return Ok(false);
        }
        let known = self.offline;
        if self.login.expires.saturating_sub(self.outside.now()) < 24 * 3600 && !self.refresh(s) && self.login.access_token.is_empty() {
            return Ok(false);
        }
        let token = self.login.access_token.clone();
        match self.connect(s)?.authenticate(&token) {
            Ok(answer) => {
                self.signed_in_as(&answer);
                return Ok(true);
            }
            Err(Error::Discord { message, .. }) => {
                if !known {
                    self.outside.log(&format!("Discord refused the token ({message}) – it is renewed"));
                }
            }
            Err(gone) => return Err(gone),
        }
        if !self.refresh(s) {
            return Ok(false);
        }
        let token = self.login.access_token.clone();
        let answer = self.connect(s)?.authenticate(&token)?;
        self.signed_in_as(&answer);
        Ok(true)
    }

    /// "Connect" on the page: Discord asks in its app – this waits until the user clicks there. `publish` shows
    /// "please click Authorize" on the page in the meantime.
    fn authorize(&mut self, s: &Settings, publish: &dyn Fn(&Report)) {
        if !s.has_credentials() {
            return self.say(Phase::Setup, t!("message.credentials_missing"), None);
        }
        match self.connect(s) {
            Ok(_) => {}
            Err(Error::Gone(_)) => return self.say(Phase::DiscordMissing, t!("message.start_discord"), None),
            Err(Error::Discord { message, .. }) => return self.say(Phase::Failed, t!("message.client_id_refused", error = message), None),
        }
        self.say(Phase::Asking, t!("message.authorize"), None);
        publish(&self.report);
        let signed = (|| {
            let code = self.connect(s)?.authorize()?;
            let token = self.outside.token(s.client_id.trim(), s.client_secret.trim(), Grant::Code(&code))?;
            let access = token.access_token.clone();
            self.save_token(s, token);
            let answer = self.connect(s)?.authenticate(&access)?;
            self.signed_in_as(&answer);
            Ok::<(), Error>(())
        })();
        match signed {
            Ok(()) => {
                let text = format!("connected to Discord as {}", self.login.user);
                self.outside.log(&text);
            }
            Err(e) => {
                if matches!(e, Error::Gone(_)) {
                    self.disconnect();
                }
                self.outside.log(&format!("connecting failed: {e}"));
                self.connect_error = Some(e.to_string());
            }
        }
    }

    fn sign_out(&mut self) {
        self.login = Login { client_id: self.login.client_id.clone(), ..Default::default() };
        self.outside.save_login(&self.login);
        self.disconnect();
    }

    /// One turn of the worker: first what the page asked for, then a step. Returns how long to wait.
    fn round(&mut self, s: &Settings, orders: Vec<Order>, publish: &dyn Fn(&Report)) -> Duration {
        for order in orders {
            match order {
                Order::Connect => self.authorize(s, publish),
                Order::SignOut => self.sign_out(),
            }
        }
        self.step(s)
    }

    /// One round: where is the user right now, and does the display in Discord fit? Returns how long to wait.
    fn step(&mut self, s: &Settings) -> Duration {
        if !s.has_credentials() {
            self.disconnect();
            self.say(Phase::Setup, t!("message.setup"), None);
            return WAIT;
        }
        match self.look(s) {
            Ok(wait) => wait,
            Err(Error::Discord { message, code }) => {
                self.disconnect();
                self.say(Phase::Failed, t!("message.discord_error", error = message, code = code.map_or("–".to_string(), |c| c.to_string())), None);
                WAIT
            }
            Err(Error::Gone(_)) => {
                self.disconnect();
                self.say(Phase::DiscordMissing, t!("message.discord_missing"), None);
                WAIT
            }
        }
    }

    fn look(&mut self, s: &Settings) -> Result<Duration, Error> {
        self.connect(s)?;
        if !self.signed_in && !self.sign_in(s)? {
            let (phase, message) = self.why_signed_out();
            self.say(phase, message, None);
            return Ok(WAIT);
        }
        let answer = self.connect(s)?.voice_channel()?;
        let mut channel = activity::read_channel(&answer, self.me.as_deref());
        if let Some(channel) = channel.as_mut().filter(|c| c.place == Place::Server) {
            if let Some(guild) = channel.guild_id.clone() {
                channel.server = self.server_name(s, &guild);
            }
        }
        self.show(s, channel.as_ref())?;
        Ok(POLL)
    }

    /// Why the program is not signed in, for the status line.
    fn why_signed_out(&self) -> (Phase, String) {
        match &self.connect_error {
            Some(error) => (Phase::Failed, t!("message.connect_failed", error = error)),
            // Not "click Connect": that would need the internet as well, and the token is still good to renew.
            None if self.offline => (Phase::Offline, t!("message.offline")),
            None => (Phase::SignedOut, t!("message.not_connected")),
        }
    }

    fn server_name(&mut self, s: &Settings, guild: &str) -> String {
        if !self.servers.contains_key(guild) {
            // A server Discord does not tell the name of simply has none here; a broken connection shows at the
            // next question.
            let name = self.connect(s).and_then(|c| c.guild(guild)).ok().and_then(|g| g["name"].as_str().map(str::to_string)).unwrap_or_default();
            self.servers.insert(guild.to_string(), name);
        }
        self.servers[guild].clone()
    }

    /// Sets or clears the activity to fit the channel – only when it changes.
    fn show(&mut self, s: &Settings, channel: Option<&Channel>) -> Result<(), Error> {
        match channel {
            None => self.call = None,
            // A new call: the duration counts from now.
            Some(c) if self.call.as_ref().is_none_or(|(id, _)| id != &c.id) => self.call = Some((c.id.clone(), self.outside.now())),
            Some(_) => {}
        }
        let new = activity::activity(channel, s, self.call.as_ref().map_or(0, |(_, start)| *start));
        if new != self.shown {
            self.connect(s)?.set_activity(new.as_ref())?;
            self.shown = new.clone();
        }
        if !s.call_status {
            self.say(Phase::Ready, t!("message.paused"), channel);
        } else if let Some(act) = &new {
            let text = [act["details"].as_str(), act["state"].as_str()].into_iter().flatten().collect::<Vec<_>>().join(" · ");
            self.say(Phase::InCall, t!("message.showing", text = text), channel);
        } else if channel.is_some() {
            self.say(Phase::Ready, t!("message.not_shown"), channel);
        } else {
            self.say(Phase::Ready, t!("message.no_call"), channel);
        }
        Ok(())
    }
}

fn work(rt: Runtime<Plus>) {
    let publish = |report: &Report| {
        rt.with(|p, _| p.report = report.clone());
        rt.changed();
    };
    loop {
        // While the program only serves its page, the worker sleeps here.
        rt.wait_running();
        let mut session = Session::new();
        rt.with(|p, _| {
            p.running = true;
            p.orders.clear();
        });
        publish(&session.report);
        while rt.running() {
            let (settings, orders) = rt.with(|p, s| (s.clone(), std::mem::take(&mut p.orders)));
            let wait = session.round(&settings, orders, &publish);
            publish(&session.report);
            // Ends early when a setting changes, a button is pressed or the program is stopped.
            rt.sleep(wait);
        }
        // Stopped: the connection closes, and with it the activity disappears from Discord.
        session.disconnect();
        rt.with(|p, _| {
            p.running = false;
            p.report = Report::starting();
        });
        rt.changed();
    }
}

fn main() {
    kit::texts!();
    app::init(&Plus::META);
    let plus = Plus { settings: Settings::default(), report: Report::starting(), orders: vec![], running: false };
    app::run(plus, work);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plus(running: bool) -> Plus {
        kit::texts!();
        kit::i18n::set_language("en");
        Plus { settings: Settings::default(), report: Report::starting(), orders: vec![], running }
    }

    fn page(plus: &Plus, s: &Settings) -> String {
        let v = serde_json::to_value(s).unwrap();
        let mut b = Builder::new(&v);
        plus.page(&mut b, s);
        serde_json::to_string(&b.finish()).unwrap()
    }

    /// Every key the page names is a field of the settings (Toolbox\DESIGN.md 13).
    #[test]
    fn page_keys_are_settings() {
        let plus = plus(true);
        kit::page::check_keys::<Settings>(|p| plus.page(p, &Settings::default())).unwrap();
    }

    /// Every text id used in the code exists, in every language.
    #[test]
    fn texts_are_complete() {
        kit::i18n::check_ids(env!("CARGO_MANIFEST_DIR")).unwrap();
        // The ids that are put together while running.
        plus(false);
        for id in KINDS.iter().map(|k| format!("kind.{k}")).chain(["standard.text_call".to_string(), "standard.text_server".to_string()]) {
            assert!(kit::i18n::has(&id), "{id}");
        }
    }

    #[test]
    fn the_page_tells_where_the_setup_stands() {
        let mut p = plus(false);
        let mut s = Settings::default();
        assert!(page(&p, &s).contains("Not set up yet"));
        s.client_id = "1".into();
        s.client_secret = " ".into();
        assert!(page(&p, &s).contains("Not set up yet"), "a secret of blanks is none");
        s.client_secret = "x".into();
        assert!(page(&p, &s).contains("has to be running to connect"));

        p.running = true;
        p.report = Report { phase: Phase::SignedOut, message: "m".into(), heard: None, user: String::new(), app: String::new() };
        let text = page(&p, &s);
        assert!(text.contains("Not connected yet") && !text.contains("sign_out"));
        p.report = Report { phase: Phase::Ready, message: "Connected – you're not in a call".into(), heard: Some("not in a call or voice chat".into()), user: "Max".into(), app: "Phone call".into() };
        let text = page(&p, &s);
        assert!(text.contains("Connected as Max – app “Phone call”") && text.contains("sign_out"));
        assert!(text.contains("Discord reports: not in a call or voice chat"));
        assert!(text.contains("Playing Phone call"), "the preview uses the app's name");
        // The warning about names only while names are shown.
        assert!(!text.contains("All your friends see this"));
        s.names = true;
        assert!(page(&p, &s).contains("All your friends see this"));
    }

    #[test]
    fn status_and_tray() {
        let mut p = plus(true);
        p.report = Report { phase: Phase::InCall, message: "Showing: In a call".into(), heard: None, user: String::new(), app: String::new() };
        assert_eq!(p.status(true), Status { running: true, state: Health::Ok, text: "Showing: In a call".into() });
        assert_eq!(p.status(false), Status::default());
        p.report.phase = Phase::Failed;
        assert_eq!(p.status(true).state, Health::Bad);
        p.report.phase = Phase::DiscordMissing;
        assert_eq!(p.status(true).state, Health::Warn);
        p.settings.call_status = true;
        assert_eq!(p.tray().menu[0], MenuEntry { label: "✓ Show call status".into(), action: "toggle".into() });
        p.settings.call_status = false;
        assert_eq!(p.tray().menu[0].label, "Show call status");
    }

    #[test]
    fn buttons() {
        let mut p = plus(false);
        let mut s = Settings { names: true, text_call: "On the phone".into(), ..Default::default() };
        // Connect needs the credentials and a running program; then the worker gets the order.
        assert!(p.action("connect", &mut s).unwrap().contains("Client ID"));
        s.client_id = "1".into();
        s.client_secret = "x".into();
        assert!(p.action("connect", &mut s).unwrap().contains("Start"));
        p.running = true;
        assert_eq!((p.action("connect", &mut s), p.orders.as_slice()), (None, &[Order::Connect][..]));
        p.action("sign_out", &mut s);
        assert_eq!(p.orders.last(), Some(&Order::SignOut));
        // A second Connect before the worker took the first, or while Discord asks, asks nothing more.
        p.action("connect", &mut s);
        assert_eq!(p.orders.iter().filter(|o| **o == Order::Connect).count(), 1);
        p.orders.clear();
        p.report.phase = Phase::Asking;
        p.action("connect", &mut s);
        assert!(p.orders.is_empty());
        assert!(!page(&p, &s).contains("\"connect\""), "no Connect button while Discord asks");
        p.report.phase = Phase::SignedOut;
        assert!(page(&p, &s).contains("\"connect\""));
        // The tray entry switches the call status.
        p.action("toggle", &mut s);
        assert!(!s.call_status);
        // Reset keeps the credentials.
        assert!(p.action("reset", &mut s).is_some());
        assert_eq!(s, Settings { client_id: "1".into(), client_secret: "x".into(), ..Default::default() });
    }

    /// The worker's steps that need no Discord: without credentials nothing is tried; a sign-in for another client
    /// id is not used.
    #[test]
    fn a_session_without_discord() {
        let mut t = Test::new(Login::default());
        let session = &mut t.session;
        assert_eq!(session.step(&Settings::default()), WAIT);
        assert_eq!(t.world.borrow().opened, 0, "without credentials Discord is not even looked for");
        assert_eq!(session.report.phase, Phase::Setup);
        session.login = Login { client_id: "other".into(), access_token: "a".into(), ..Default::default() };
        let s = Settings { client_id: "mine".into(), client_secret: "x".into(), ..Default::default() };
        assert_eq!(session.sign_in(&s), Ok(false));

        // Why it is not signed in: no internet for the renewal is not "click Connect".
        assert_eq!(session.why_signed_out().0, Phase::SignedOut);
        session.offline = true;
        assert_eq!(session.why_signed_out(), (Phase::Offline, "discord.com cannot be reached – the sign-in is renewed as soon as the internet is back".to_string()));
        session.connect_error = Some("x".into());
        assert_eq!(session.why_signed_out().0, Phase::Failed);
    }

    // ---------- the worker against a pretend Discord (discord::pretend) ----------

    use std::cell::RefCell;
    use std::rc::Rc;

    use discord::pretend::{self, CLIENT_ID, ME, SECRET, Shared, World};
    use serde_json::json;

    /// The time the tests start at (Unix seconds).
    const START: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 3600;
    const WEEK: u64 = 7 * DAY;

    /// What the pretend outside notes down besides Discord.
    #[derive(Default)]
    struct Notes {
        now: u64,
        saved: Vec<Login>,
        logged: Vec<String>,
    }

    struct Pretend {
        world: Shared,
        notes: Rc<RefCell<Notes>>,
    }

    impl Outside for Pretend {
        fn open(&mut self, client_id: &str) -> Result<Connection, Error> {
            pretend::open(&self.world, client_id)
        }
        fn token(&mut self, client_id: &str, client_secret: &str, grant: Grant) -> Result<discord::Token, Error> {
            pretend::token(&self.world, client_id, client_secret, grant)
        }
        fn now(&self) -> u64 {
            self.notes.borrow().now
        }
        fn save_login(&mut self, login: &Login) {
            self.notes.borrow_mut().saved.push(login.clone());
        }
        fn log(&mut self, text: &str) {
            self.notes.borrow_mut().logged.push(text.to_string());
        }
    }

    struct Test {
        world: Shared,
        notes: Rc<RefCell<Notes>>,
        session: Session,
        s: Settings,
    }

    impl Test {
        /// A session that starts with `login` from the file; Discord runs, the internet works.
        fn new(login: Login) -> Test {
            plus(false);
            let world = World::new();
            let notes = Rc::new(RefCell::new(Notes { now: START, ..Default::default() }));
            let session = Session::with(Box::new(Pretend { world: world.clone(), notes: notes.clone() }), login);
            Test { world, notes, session, s: Settings { client_id: CLIENT_ID.into(), client_secret: SECRET.into(), ..Default::default() } }
        }

        /// Signed in once with "Connect" before: the token `a1` is good for a week.
        fn signed_in() -> Test {
            let t = Test::new(Login::default());
            let (access, refresh) = t.world.borrow_mut().issue();
            let login = Login { client_id: CLIENT_ID.into(), access_token: access, refresh_token: refresh, expires: START + WEEK, user: "Max".into(), app: "Phone call".into() };
            Test { session: Session::with(Box::new(Pretend { world: t.world.clone(), notes: t.notes.clone() }), login), ..t }
        }

        fn step(&mut self) -> Duration {
            self.session.step(&self.s)
        }

        /// A round with orders from the page; returns what was published in between.
        fn round(&mut self, orders: &[Order]) -> Vec<Report> {
            let published = RefCell::new(vec![]);
            self.session.round(&self.s, orders.to_vec(), &|r: &Report| published.borrow_mut().push(r.clone()));
            published.into_inner()
        }

        fn phase(&self) -> Phase {
            self.session.report.phase
        }

        fn message(&self) -> &str {
            &self.session.report.message
        }

        fn later(&self, seconds: u64) {
            self.notes.borrow_mut().now += seconds;
        }

        fn commands(&self) -> Vec<String> {
            self.world.borrow().commands().into_iter().map(str::to_string).collect()
        }

        fn activities(&self) -> Vec<Value> {
            self.world.borrow().activities().into_iter().cloned().collect()
        }

        fn forget_commands(&self) {
            self.world.borrow_mut().sent.clear();
        }

        fn in_call_with_anna(&self, channel: &str) {
            self.world.borrow_mut().channel = json!({"id": channel, "type": 1, "name": "", "voice_states": [
                {"user": {"id": ME, "username": "max"}},
                {"user": {"id": "200", "username": "anna", "global_name": "Anna"}}]});
        }

        fn in_no_call(&self) {
            self.world.borrow_mut().channel = Value::Null;
        }
    }

    #[test]
    fn discord_is_not_running() {
        let mut t = Test::signed_in();
        t.world.borrow_mut().running = false;
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::DiscordMissing, "Discord isn't running – waiting for the Discord app"));
        assert_eq!(t.session.report.heard, None);
        // Discord starts: the program signs in with the saved token by itself and looks.
        t.world.borrow_mut().running = true;
        assert_eq!(t.step(), POLL);
        assert_eq!(t.commands(), ["AUTHENTICATE", "GET_SELECTED_VOICE_CHANNEL"]);
        assert_eq!((t.phase(), t.message()), (Phase::Ready, "Connected – you're not in a call"));
        assert_eq!(t.session.report.heard.as_deref(), Some("not in a call or voice chat"));
        assert_eq!((t.session.report.user.as_str(), t.session.report.app.as_str()), ("Max", "Phone call"));
        // Signed in on this connection: the next step only asks.
        t.forget_commands();
        t.step();
        assert_eq!(t.commands(), ["GET_SELECTED_VOICE_CHANNEL"]);
        assert_eq!(t.world.borrow().opened, 2, "one connection, kept");
    }

    #[test]
    fn never_asks_by_itself() {
        let mut t = Test::new(Login::default());
        for _ in 0..3 {
            assert_eq!(t.step(), WAIT);
        }
        assert_eq!((t.phase(), t.message()), (Phase::SignedOut, "Not connected – click “Connect” on the program's page"));
        assert!(t.commands().is_empty(), "no AUTHORIZE without a click on Connect: {:?}", t.commands());
        assert!(t.world.borrow().requests.is_empty());
        assert_eq!(t.session.report.heard, None, "nothing heard while signed out");
    }

    #[test]
    fn the_client_id_is_refused() {
        let mut t = Test::signed_in();
        t.s.client_id = "999".into();
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::Failed, "Discord reports: Invalid Client ID (code 4000)"));
        assert_eq!(t.session.report.health(), Health::Bad);
        // The same error again is logged only once.
        t.step();
        assert_eq!(t.notes.borrow().logged, ["Discord reports: Invalid Client ID (code 4000)"]);
        assert!(t.session.conn.is_none());
    }

    #[test]
    fn connect_shows_and_clears_the_call() {
        let mut t = Test::new(Login::default());
        t.world.borrow_mut().chatty = true;
        t.s.client_id = format!(" {CLIENT_ID} ");
        let published = t.round(&[Order::Connect]);
        // While Discord asks, the page says what to do.
        assert_eq!(published.len(), 1);
        assert_eq!((published[0].phase, published[0].message.as_str()), (Phase::Asking, "Please click “Authorize” in Discord …"));
        // Then the step in the same round already looks.
        assert_eq!(t.commands(), ["AUTHORIZE", "AUTHENTICATE", "GET_SELECTED_VOICE_CHANNEL"]);
        assert_eq!(t.world.borrow().requests, ["code:code1"]);
        assert_eq!(t.phase(), Phase::Ready);
        assert!(t.activities().is_empty(), "nothing to clear yet");
        // The sign-in is saved – for the client id without blanks, the token's end in Unix seconds.
        let saved = t.notes.borrow().saved.last().cloned().unwrap();
        assert_eq!(saved, Login { client_id: CLIENT_ID.into(), access_token: "a1".into(), refresh_token: "r1".into(), expires: START + WEEK, user: "Max".into(), app: "Phone call".into() });
        assert_eq!(t.notes.borrow().logged, ["connected to Discord as Max"]);

        // A call: the activity counts from now, without the user himself among the names.
        t.in_call_with_anna("c1");
        t.step();
        assert_eq!(t.activities().len(), 1);
        assert_eq!(t.activities()[0]["activity"], json!({"type": 0, "status_display_type": 2, "details": "In a call", "timestamps": {"start": START}}));
        assert_eq!((t.phase(), t.message()), (Phase::InCall, "Showing: In a call"));
        assert_eq!(t.session.report.heard.as_deref(), Some("Private call with Anna"));
        // The same call a minute later: nothing sent again (Discord allows only few changes).
        t.later(60);
        t.step();
        t.step();
        assert_eq!(t.activities().len(), 1);
        // A different call: counts anew.
        t.in_call_with_anna("c2");
        t.step();
        assert_eq!(t.activities()[1]["activity"]["timestamps"]["start"], START + 60);
        // Out of the call: cleared once.
        t.in_no_call();
        t.step();
        t.step();
        assert_eq!(t.activities().len(), 3);
        assert_eq!(t.activities()[2], json!({"pid": std::process::id()}), "no activity = cleared");
        assert_eq!((t.phase(), t.message()), (Phase::Ready, "Connected – you're not in a call"));
        assert_eq!(t.world.borrow().opened, 1);
    }

    #[test]
    fn server_names_are_asked_once() {
        let mut t = Test::signed_in();
        t.s.place = true;
        t.world.borrow_mut().guilds.insert("7".into(), "My server".into());
        t.world.borrow_mut().channel = json!({"id": "9", "type": 2, "name": "General", "guild_id": "7", "voice_states": [
            {"user": {"id": ME, "username": "max"}}, {"user": {"id": "200", "username": "anna"}}]});
        t.step();
        t.step();
        assert_eq!(t.commands().iter().filter(|c| *c == "GET_GUILD").count(), 1);
        assert_eq!(t.activities()[0]["activity"]["state"], "My server · General · 2 people");
        assert_eq!(t.session.report.heard.as_deref(), Some("Voice chat My server · General – with anna"));
        // A server Discord tells no name of: just no name, no error – and not asked again either.
        t.world.borrow_mut().channel = json!({"id": "10", "type": 2, "name": "Lobby", "guild_id": "8"});
        t.step();
        t.step();
        assert_eq!(t.commands().iter().filter(|c| *c == "GET_GUILD").count(), 2);
        assert_eq!(t.phase(), Phase::InCall);
        assert_eq!(t.activities().last().unwrap()["activity"]["state"], "Lobby · alone");
    }

    #[test]
    fn settings_change_during_a_call() {
        let mut t = Test::signed_in();
        t.in_call_with_anna("c1");
        t.step();
        t.later(100);
        // Switched off: cleared; the call itself is still followed.
        t.s.call_status = false;
        t.step();
        assert_eq!(t.activities().last().unwrap(), &json!({"pid": std::process::id()}));
        assert_eq!((t.phase(), t.message()), (Phase::Ready, "Paused – shows nothing in Discord"));
        assert_eq!(t.session.report.heard.as_deref(), Some("Private call with Anna"));
        // On again: the duration still counts from the start of the call.
        t.s.call_status = true;
        t.step();
        assert_eq!(t.activities().last().unwrap()["activity"]["timestamps"]["start"], START);
        // Only servers: a call is not shown.
        t.s.show_for = ShowFor::Servers;
        t.step();
        assert_eq!((t.phase(), t.message()), (Phase::Ready, "In a call – not shown due to settings"));
        // A changed text is sent at once.
        t.s.show_for = ShowFor::Both;
        t.s.text_call = "On the phone".into();
        t.step();
        assert_eq!(t.activities().last().unwrap()["activity"]["details"], "On the phone");
        assert_eq!(t.activities().len(), 5, "shown, cleared, shown, cleared, shown");
    }

    #[test]
    fn a_token_that_ends_soon_is_renewed_first() {
        let mut t = Test::signed_in();
        t.session.login.expires = START + DAY - 1;
        t.step();
        assert_eq!(t.world.borrow().requests, ["refresh:r1"]);
        assert_eq!(t.world.borrow().sent[0].1, json!({"access_token": "a2"}), "signed in with the new token");
        let saved = t.notes.borrow().saved.last().cloned().unwrap();
        assert_eq!((saved.access_token.as_str(), saved.refresh_token.as_str(), saved.expires), ("a2", "r2", START + WEEK));
        assert_eq!(t.phase(), Phase::Ready);
        assert!(!t.commands().contains(&"AUTHORIZE".to_string()));

        // More than a day left: not renewed.
        let mut t = Test::signed_in();
        t.session.login.expires = START + DAY + 1;
        t.step();
        assert!(t.world.borrow().requests.is_empty());
        assert_eq!(t.phase(), Phase::Ready);
        // Ended long ago (a PC that was off for weeks): renewed.
        let mut t = Test::signed_in();
        t.session.login.expires = START - 30 * DAY;
        t.step();
        assert_eq!(t.world.borrow().requests, ["refresh:r1"]);
        assert_eq!(t.phase(), Phase::Ready);
    }

    #[test]
    fn a_token_discord_refuses_is_renewed() {
        let mut t = Test::signed_in();
        t.world.borrow_mut().tokens.clear(); // revoked in Discord, though not ended
        t.step();
        assert_eq!(t.commands(), ["AUTHENTICATE", "AUTHENTICATE", "GET_SELECTED_VOICE_CHANNEL"]);
        assert_eq!(t.world.borrow().requests, ["refresh:r1"]);
        assert_eq!(t.phase(), Phase::Ready);
        assert!(t.notes.borrow().logged[0].starts_with("Discord refused the token (Invalid access token)"));
    }

    #[test]
    fn a_refresh_discord_com_refuses_needs_connect() {
        let mut t = Test::signed_in();
        t.world.borrow_mut().revoked = true;
        t.session.login.expires = START + 60;
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::SignedOut, "Not connected – click “Connect” on the program's page"));
        assert_eq!(t.notes.borrow().logged, ["refreshing the token: discord.com refuses the login: Invalid \"code\" in request."]);
        assert!(t.session.login.access_token.is_empty());
        assert!(t.commands().is_empty(), "the refused token is not even tried");
        // From then on nothing is tried until Connect.
        t.step();
        assert_eq!(t.world.borrow().requests.len(), 1);
        // Connect helps.
        t.world.borrow_mut().revoked = false;
        t.round(&[Order::Connect]);
        assert_eq!(t.phase(), Phase::Ready);
    }

    #[test]
    fn no_internet_for_the_renewal() {
        // The token ends soon but still works: it is used, the renewal waits.
        let mut t = Test::signed_in();
        t.world.borrow_mut().internet = false;
        t.session.login.expires = START + 3600;
        t.step();
        assert_eq!(t.phase(), Phase::Ready);
        assert_eq!(t.session.login.access_token, "a1", "kept");
        assert_eq!(t.notes.borrow().logged.len(), 1);

        // The token no longer works: "discord.com cannot be reached", not "click Connect".
        let mut t = Test::signed_in();
        t.world.borrow_mut().internet = false;
        t.world.borrow_mut().tokens.clear();
        t.session.login.expires = START - 1;
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::Offline, "discord.com cannot be reached – the sign-in is renewed as soon as the internet is back"));
        assert_eq!(t.session.login.refresh_token, "r1", "the refresh token is kept for later");
        assert_eq!(t.notes.borrow().logged.iter().filter(|l| l.starts_with("refreshing")).count(), 1, "the two tries of one step are logged once");
        // The internet is back: the next step renews and signs in, without asking.
        t.world.borrow_mut().internet = true;
        t.step();
        assert_eq!(t.phase(), Phase::Ready);
        assert_eq!(t.session.login.access_token, "a2");
        assert!(!t.commands().contains(&"AUTHORIZE".to_string()));
    }

    /// Without internet a step comes every 15 s, for hours: the log says it once, and once more the next time.
    #[test]
    fn no_internet_is_logged_once() {
        let mut t = Test::signed_in();
        t.world.borrow_mut().internet = false;
        t.world.borrow_mut().tokens.clear();
        t.session.login.expires = START - 1;
        t.step();
        let once = t.notes.borrow().logged.clone();
        assert!(once.iter().any(|l| l.starts_with("refreshing the token")) && once.iter().any(|l| l.starts_with("Discord refused the token")), "{once:?}");
        for _ in 0..5 {
            t.step();
            assert_eq!(t.phase(), Phase::Offline);
        }
        assert_eq!(t.notes.borrow().logged, once, "nothing new to say");
        assert_eq!(t.world.borrow().requests.len(), 12, "still tried at every step");
        // Back, signed in – and gone again later: that is news.
        t.world.borrow_mut().internet = true;
        t.step();
        assert_eq!(t.phase(), Phase::Ready);
        t.world.borrow_mut().internet = false;
        t.world.borrow_mut().tokens.clear();
        t.session.disconnect();
        t.session.login.expires = START - 1;
        t.step();
        assert_eq!(t.notes.borrow().logged.iter().filter(|l| l.starts_with("refreshing the token")).count(), 2);
        // Signing out ends it: "click Connect", not "waiting for the internet".
        t.round(&[Order::SignOut]);
        assert_eq!(t.phase(), Phase::SignedOut);
    }

    #[test]
    fn the_connection_breaks_during_a_call() {
        let mut t = Test::signed_in();
        t.in_call_with_anna("c1");
        t.step();
        t.world.borrow_mut().hang_up_on = Some("GET_SELECTED_VOICE_CHANNEL");
        assert_eq!(t.step(), WAIT);
        assert_eq!(t.phase(), Phase::DiscordMissing);
        assert!(t.session.conn.is_none() && t.session.call.is_none() && t.session.shown.is_none());
        // Discord is back (restarted): signed in again with the saved token, the activity sent again.
        t.world.borrow_mut().hang_up_on = None;
        t.later(30);
        t.forget_commands();
        t.step();
        assert_eq!(t.commands(), ["AUTHENTICATE", "GET_SELECTED_VOICE_CHANNEL", "SET_ACTIVITY"]);
        assert_eq!(t.activities()[0]["activity"]["timestamps"]["start"], START + 30, "the call counts anew");
        assert_eq!(t.phase(), Phase::InCall);

        // Discord closes the connection while setting the activity (it quits).
        t.later(5); // the new call's start differs – otherwise its activity would equal the old one, nothing to send
        t.in_call_with_anna("c2");
        t.world.borrow_mut().close_on = Some("SET_ACTIVITY");
        t.step();
        assert_eq!(t.phase(), Phase::DiscordMissing);
        assert_eq!(t.world.borrow().opened, 2);
    }

    #[test]
    fn discord_reports_an_error() {
        let mut t = Test::signed_in();
        t.world.borrow_mut().refuse = Some(("GET_SELECTED_VOICE_CHANNEL", 4006, "Not authenticated or invalid scope"));
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::Failed, "Discord reports: Not authenticated or invalid scope (code 4006)"));
        assert!(t.session.conn.is_none(), "connected anew next time");
        t.world.borrow_mut().refuse = None;
        t.step();
        assert_eq!(t.phase(), Phase::Ready);
        assert_eq!(t.world.borrow().opened, 2);
    }

    #[test]
    fn another_client_id() {
        let mut t = Test::signed_in();
        t.step();
        t.world.borrow_mut().client_ids.push("456".into());
        t.s.client_id = "456".into();
        t.forget_commands();
        t.step();
        assert_eq!(t.world.borrow().opened, 2, "a connection of its own for the new id");
        assert_eq!(t.session.conn.as_ref().unwrap().client_id, "456");
        assert_eq!(t.phase(), Phase::SignedOut, "the sign-in belongs to the old id");
        assert!(t.commands().is_empty());
    }

    #[test]
    fn connect_goes_wrong() {
        // Without credentials.
        let mut t = Test::new(Login::default());
        t.s.client_secret = "  ".into();
        t.session.authorize(&t.s, &|_| {});
        assert_eq!((t.phase(), t.message()), (Phase::Setup, "Client ID and Client Secret are missing (the program's page, setup)"));
        // Discord does not run.
        let mut t = Test::new(Login::default());
        t.world.borrow_mut().running = false;
        t.session.authorize(&t.s, &|_| panic!("nothing to publish"));
        assert_eq!((t.phase(), t.message()), (Phase::DiscordMissing, "Discord isn't running – start the Discord app first"));
        // Discord does not know the client id.
        let mut t = Test::new(Login::default());
        t.s.client_id = "999".into();
        t.session.authorize(&t.s, &|_| {});
        assert_eq!((t.phase(), t.message()), (Phase::Failed, "Discord rejects the Client ID: Invalid Client ID"));

        // The user clicks "Cancel": the reason stays on the page until the next Connect; the connection stays.
        let mut t = Test::new(Login::default());
        t.world.borrow_mut().authorizes = false;
        t.round(&[Order::Connect]);
        assert_eq!(t.phase(), Phase::Failed);
        assert!(t.message().starts_with("Connecting failed: OAuth2 Error: access_denied"), "{}", t.message());
        t.step();
        assert!(t.message().starts_with("Connecting failed"));
        assert_eq!(t.world.borrow().opened, 1);
        t.world.borrow_mut().authorizes = true;
        t.round(&[Order::Connect]);
        assert_eq!(t.phase(), Phase::Ready);
        assert_eq!(t.session.connect_error, None);

        // discord.com refuses the code (a wrong secret): nothing is saved.
        let mut t = Test::new(Login::default());
        t.s.client_secret = "wrong".into();
        t.round(&[Order::Connect]);
        assert!(t.message().contains("invalid_client"), "{}", t.message());
        assert!(t.notes.borrow().saved.is_empty());
        // No internet: the connection to Discord is closed (made anew next time).
        let mut t = Test::new(Login::default());
        t.world.borrow_mut().internet = false;
        t.session.authorize(&t.s, &|_| {});
        assert!(t.session.conn.is_none());
        assert_eq!(t.session.connect_error.as_deref(), Some("discord.com cannot be reached: no internet"));
        // Discord quits while it asks.
        let mut t = Test::new(Login::default());
        t.world.borrow_mut().hang_up_on = Some("AUTHORIZE");
        t.session.authorize(&t.s, &|_| {});
        assert!(t.session.conn.is_none() && t.session.connect_error.is_some());
        assert!(t.notes.borrow().logged[0].starts_with("connecting failed: "));
    }

    #[test]
    fn sign_out_and_credentials_removed() {
        let mut t = Test::signed_in();
        t.in_call_with_anna("c1");
        t.step();
        t.forget_commands();
        t.round(&[Order::SignOut]);
        // The sign-in is forgotten (the client id stays), the connection closed – with it the activity.
        assert_eq!(t.notes.borrow().saved.last().unwrap(), &Login { client_id: CLIENT_ID.into(), ..Default::default() });
        assert_eq!(t.world.borrow().opened, 2);
        assert_eq!(t.phase(), Phase::SignedOut);
        assert!(t.commands().is_empty(), "no AUTHORIZE, no AUTHENTICATE");
        assert_eq!(t.session.report.user, "");

        // Credentials removed while connected: the connection is closed, setup is missing.
        let mut t = Test::signed_in();
        t.step();
        t.s.client_secret.clear();
        assert_eq!(t.step(), WAIT);
        assert_eq!((t.phase(), t.message()), (Phase::Setup, "Setup missing – instructions on the program's page"));
        assert!(t.session.conn.is_none());
    }

    #[test]
    fn health_of_every_phase() {
        let health = |phase| Report { phase, ..Report::starting() }.health();
        assert_eq!([Phase::Ready, Phase::InCall].map(health), [Health::Ok; 2]);
        assert_eq!(health(Phase::Failed), Health::Bad);
        for phase in [Phase::Starting, Phase::Setup, Phase::DiscordMissing, Phase::SignedOut, Phase::Offline, Phase::Asking] {
            assert_eq!(health(phase), Health::Warn, "{phase:?}");
        }
    }

    #[test]
    fn the_settings_file() {
        // The names in the file stay as they are – a renamed field would lose the user's setting.
        let v = serde_json::to_value(Settings::default()).unwrap();
        let keys: Vec<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys.len(), 12);
        for key in ["client_id", "client_secret", "call_status", "show_for", "text_call", "text_server", "names", "place", "count", "duration", "kind", "beside_name"] {
            assert!(keys.contains(&key), "{key}");
        }
        assert_eq!(v["show_for"], "both");
        assert_eq!(serde_json::to_value(ShowFor::Servers).unwrap(), "servers");
        // Missing fields get their default; what is there is kept.
        assert_eq!(serde_json::from_str::<Settings>("{}").unwrap(), Settings::default());
        let s: Settings = serde_json::from_str(r#"{"show_for": "calls", "names": true}"#).unwrap();
        assert_eq!(s, Settings { show_for: ShowFor::Calls, names: true, ..Default::default() });

        // Loaded the way the kit loads it: a value that does not fit falls back alone.
        let file = std::env::temp_dir().join(format!("discord-plus-test-{}.json", std::process::id()));
        std::fs::write(&file, "\u{feff}{\"client_id\": \"1\", \"show_for\": \"everything\", \"kind\": \"three\", \"count\": false, \"newer\": 1}").unwrap();
        let loaded = kit::settings::Settings::<Settings>::load(&file).value;
        std::fs::write(&file, "{ broken").unwrap();
        let broken = kit::settings::Settings::<Settings>::load(&file).value;
        let _ = std::fs::remove_file(&file);
        assert_eq!(loaded, Settings { client_id: "1".into(), count: false, ..Default::default() });
        assert_eq!(broken, Settings::default());
        // Odd numbers that do fit the type are caught later, by `activity` (KINDS, BESIDE_NAME).

        // Credentials of blanks are none.
        assert!(!Settings { client_id: " ".into(), client_secret: "x".into(), ..Default::default() }.has_credentials());
        assert!(Settings { client_id: " 1 ".into(), client_secret: "x".into(), ..Default::default() }.has_credentials());
    }

    /// Saved and read back, the folder made if needed – and a file another program holds for a moment is waited for.
    #[test]
    fn the_login_is_saved_whole() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("discord-plus-login-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("data").join("login.json");
        assert_eq!(load_login(&file), Login::default(), "no file, no sign-in");
        for token in ["first", "second"] {
            let login = Login { client_id: "1".into(), access_token: token.into(), ..Default::default() };
            save_login(&file, &login);
            assert_eq!(load_login(&file), login);
        }
        assert_eq!(std::fs::read_dir(file.parent().unwrap()).unwrap().count(), 1, "nothing left beside it");
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&file).unwrap();
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(400));
            drop(held);
        });
        assert_eq!(load_login(&file).access_token, "second");
        release.join().unwrap();
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn the_login_file() {
        let login = Login { client_id: "1".into(), access_token: "a".into(), refresh_token: "r".into(), expires: 5, user: "Max".into(), app: "App".into() };
        assert_eq!(read_login(&serde_json::to_string_pretty(&login).unwrap()), login);
        assert_eq!(read_login(r#"{"access_token": "a"}"#), Login { access_token: "a".into(), ..Default::default() }, "missing fields are empty");
        for broken in ["", "{", "null", "[]", r#"{"expires": "soon"}"#] {
            assert_eq!(read_login(broken), Login::default(), "{broken:?}");
        }
    }
}
