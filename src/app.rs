//! UI state and logic. All persistence happens here; the network thread only reports events.
use crabber::t;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use futures::channel::mpsc::UnboundedSender;
use gpui_kit::component::{
    Theme, ThemeMode, WindowExt as _,
    color_picker::{ColorPickerEvent, ColorPickerState},
    input::{InputEvent, InputState, TextareaState},
    resizable::ResizableState,
    slider::{SliderEvent, SliderState},
};
use gpui_kit::*;
use crabber::call::{CallCmd, CallEv, CallState};
use crabber::groupcall::{GroupCmd, GroupEv};
use crabber::audio::MediaDevice;
use crabber::videocall::{FRAMES, Source};
use crabber::store::{self, ChatRow, Msg, Store};
use crabber::e2e::DeviceInfo;
use crabber::xmpp::{self, Account, Bookmark, Cmd, Ev, Occupant, Reply};
use tokio_xmpp::jid::BareJid;
use tokio_xmpp::parsers::presence::Show;

use crate::desktop::{self, DesktopEvent};

const KEYRING_SERVICE: &str = "rust-ejabber";

fn load_password(jid: &str) -> Option<String> {
    match store::portable_dir() {
        Some(dir) => store::read_passwords(&dir).remove(jid),
        None => keyring::Entry::new(KEYRING_SERVICE, jid).ok()?.get_password().ok(),
    }
}

fn save_password(jid: &str, password: &str) {
    match store::portable_dir() {
        Some(dir) => {
            let mut map = store::read_passwords(&dir);
            map.insert(jid.to_string(), password.to_string());
            store::write_passwords(&dir, &map);
        }
        None => {
            if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, jid) {
                let _ = entry.set_password(password);
            }
        }
    }
}

/// Where an account's FAST token (XEP-0484) is kept: next to its password, as secret.
fn fast_key(jid: &str) -> String {
    format!("{jid}#fast")
}

fn encode_fast(t: &tokio_xmpp::FastToken) -> String {
    format!("{}\n{}\n{}", t.mechanism, t.token, t.expiry)
}

fn decode_fast(v: &str) -> Option<tokio_xmpp::FastToken> {
    let mut it = v.splitn(3, '\n');
    Some(tokio_xmpp::FastToken { mechanism: it.next()?.into(), token: it.next()?.into(), expiry: it.next().unwrap_or_default().into() })
}

fn delete_password(jid: &str) {
    match store::portable_dir() {
        Some(dir) => {
            let mut map = store::read_passwords(&dir);
            if map.remove(jid).is_some() {
                store::write_passwords(&dir, &map);
            }
        }
        None => {
            if let Ok(entry) = keyring::Entry::new(KEYRING_SERVICE, jid) {
                let _ = entry.delete_credential();
            }
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
pub enum MediaTab {
    Photos,
    Files,
    Links,
}

pub enum Modal {
    Settings,
    /// Encryption mode and device trust of one chat.
    Encryption { peer: String },
    /// Paste an armored OpenPGP key: our secret key (`jid: None`) or a contact's public key.
    PgpImport { jid: Option<String> },
    /// Photos, files and links of one chat.
    Media { peer: String, tab: MediaTab, items: Vec<Msg>, links: Vec<Msg> },
    AddContact,
    NewGroup,
    JoinGroup,
    Invite { room: String },
    ConfirmDelete { peer: String },
    /// Delete every message of a chat on this device, keeping the chat.
    ConfirmClear { peer: String },
    /// Delete a message for everyone; `moderate`: someone else's, as a group moderator.
    ConfirmRetract { msg: Msg, moderate: bool },
    /// Contact / group card opened from the chat header.
    Profile { peer: String },
    /// Our vCard; the fields fill in once the server sent the current one (`loaded`).
    EditProfile { loaded: bool },
    /// What to share: monitors and windows (Windows has no system picker).
    ScreenPicker { targets: Vec<crabber::screens::ScreenTarget> },
    /// The picture for our new avatar, to crop: `pic` upright, `shown` a smaller copy on screen,
    /// `crop` the square kept (left, top, side in `pic` pixels), `drag` where moving it began
    /// (mouse, crop left and top). `settings`: opened from the settings, which come back after.
    CropAvatar { pic: Arc<::image::DynamicImage>, shown: Arc<RenderImage>, crop: (f32, f32, f32), drag: Option<(Point<Pixels>, f32, f32)>, settings: bool },
}

/// Full-window preview of an attachment.
pub enum Viewer {
    /// `gallery`: all image URLs of the chat, for left/right navigation.
    Image { path: PathBuf, url: String, gallery: Vec<String> },
    Text { name: String, path: PathBuf, text: String },
    /// Played with the system ffmpeg; `size`: frame size (the thumbnail's), `play`: None once it ended.
    /// `alive` ends the frame ticker when the viewer is closed or replaced.
    Video {
        path: PathBuf,
        thumb: PathBuf,
        size: (u32, u32),
        duration: f64,
        has_audio: bool,
        play: Option<crabber::video::Playback>,
        frame: Option<Arc<RenderImage>>,
        _alive: Rc<()>,
    },
}

/// App-wide preferences (stored in app.db).
#[derive(Clone)]
pub struct Settings {
    /// "system" | "light" | "dark"
    pub theme: String,
    /// Color scheme: "default", a style::PRESETS id, "custom", or a system source ("matugen", "dux"; Linux).
    pub scheme: String,
    /// The user's colors for scheme = "custom".
    pub custom: Option<crate::style::SchemeColors>,
    pub notify: bool,
    pub notify_text: bool,
    pub auto_download: bool,
    /// OMEMO Blind Trust Before Verification.
    pub blind_trust: bool,
    /// Interface scale, 1.0 = 100 %.
    pub ui_scale: f32,
    /// Launch at login. Read from the OS (registry / autostart file), not stored in app.db.
    pub autostart: bool,
    /// Autostart opens Crabber in the tray instead of a window.
    pub start_minimized: bool,
    /// "system" | "ru" | "en" | "zh"
    pub lang: String,
    /// Chosen call devices; None = system default (first camera).
    pub mic: Option<MediaDevice>,
    pub speaker: Option<MediaDevice>,
    pub camera: Option<MediaDevice>,
    /// RNNoise noise suppression on the microphone.
    pub denoise: bool,
    /// Call volumes, 1.0 = 100 %.
    pub mic_volume: f32,
    pub speaker_volume: f32,
    /// Screen share: resolution sent, and whether system audio goes with it.
    pub share_quality: crabber::videocall::Quality,
    pub share_audio: bool,
    /// Ringtone of incoming calls and ringback of outgoing ones: indexes into `audio::RINGTONES` / `audio::RINGBACKS`.
    pub ring_in: usize,
    pub ring_out: usize,
    /// How the last call was watched, brought back once the next one shows the peer's picture.
    pub call_view: CallView,
}

/// The call panel layout the user chose: enlarged tile, other tiles hidden, panel over the window
/// or the whole screen.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CallView {
    /// Some(true): the peer's tile enlarged; Some(false): ours.
    pub focus: Option<bool>,
    pub hide_others: bool,
    pub expanded: bool,
    pub fullscreen: bool,
}

impl CallView {
    fn load(s: &Store) -> Self {
        let on = |k: &str| s.get(k).is_some_and(|v| v == "1");
        Self {
            focus: match s.get("call_focus").as_deref() {
                Some("peer") => Some(true),
                Some("self") => Some(false),
                _ => None,
            },
            hide_others: on("call_hide_others"),
            expanded: on("call_expanded"),
            fullscreen: on("call_fullscreen"),
        }
    }
    fn save(&self, s: &Store) {
        let b = |v: bool| if v { "1" } else { "0" };
        s.set("call_focus", match self.focus { Some(true) => "peer", Some(false) => "self", None => "" });
        s.set("call_hide_others", b(self.hide_others));
        s.set("call_expanded", b(self.expanded));
        s.set("call_fullscreen", b(self.fullscreen));
    }
}

impl Settings {
    fn load(s: &Store) -> Self {
        let flag = |k: &str| s.get(k).is_none_or(|v| v == "1");
        Self {
            theme: s.get("theme").unwrap_or_else(|| "system".into()),
            scheme: s.get("scheme").unwrap_or_else(|| "default".into()),
            custom: s.get("custom_colors").and_then(|v| serde_json::from_str(&v).ok()),
            notify: flag("notify"),
            notify_text: flag("notify_text"),
            auto_download: flag("auto_download"),
            blind_trust: flag("blind_trust"),
            ui_scale: s.get("ui_scale").and_then(|v| v.parse().ok()).filter(|v: &f32| (0.5..=2.0).contains(v)).unwrap_or(1.0),
            autostart: desktop::autostart(),
            start_minimized: flag("start_minimized"),
            lang: s.get("lang").unwrap_or_else(|| "system".into()),
            mic: load_device(s, "mic"),
            speaker: load_device(s, "speaker"),
            camera: load_device(s, "camera"),
            denoise: s.get("denoise").is_some_and(|v| v == "1"),
            share_quality: s.get("share_quality").and_then(|v| crabber::videocall::Quality::from_id(&v)).unwrap_or(crabber::videocall::Quality::P1080),
            share_audio: s.get("share_audio").is_some_and(|v| v == "1"),
            mic_volume: volume(s, "mic_volume"),
            speaker_volume: volume(s, "speaker_volume"),
            ring_in: ring(s, "ring_in", &crabber::audio::RINGTONES),
            ring_out: ring(s, "ring_out", &crabber::audio::RINGBACKS),
            call_view: CallView::load(s),
        }
    }
    /// Hands the chosen devices to the audio and video code; open streams pick them up on `CallCmd::Devices`.
    fn apply_devices(&self) {
        let id = |d: &Option<MediaDevice>| d.as_ref().map(|d| d.id.clone());
        crabber::audio::set_devices(id(&self.mic), id(&self.speaker));
        crabber::videocall::set_camera(id(&self.camera));
        crabber::audio::set_denoise(self.denoise);
        crabber::audio::set_volumes(self.mic_volume, self.speaker_volume);
        crabber::videocall::set_screen_quality(self.share_quality);
        crabber::call::set_share_audio(self.share_audio);
        crabber::audio::set_ringtones(self.ring_in, self.ring_out);
    }
    /// Switches the UI texts to the chosen language; "system" follows the OS.
    fn apply_lang(&self) {
        crabber::i18n::set(crabber::i18n::Lang::from_code(&self.lang).unwrap_or_else(crabber::i18n::Lang::system));
    }
    fn save(&self, s: &Store) {
        let b = |v: bool| if v { "1" } else { "0" };
        s.set("theme", &self.theme);
        s.set("scheme", &self.scheme);
        if let Some(c) = &self.custom {
            s.set("custom_colors", &serde_json::to_string(c).unwrap_or_default());
        }
        s.set("notify", b(self.notify));
        s.set("notify_text", b(self.notify_text));
        s.set("auto_download", b(self.auto_download));
        s.set("blind_trust", b(self.blind_trust));
        s.set("ui_scale", &self.ui_scale.to_string());
        s.set("start_minimized", b(self.start_minimized));
        s.set("lang", &self.lang);
        s.set("denoise", b(self.denoise));
        s.set("share_quality", self.share_quality.id());
        s.set("share_audio", b(self.share_audio));
        s.set("mic_volume", &self.mic_volume.to_string());
        s.set("speaker_volume", &self.speaker_volume.to_string());
        s.set("ring_in", crabber::audio::RINGTONES[self.ring_in].0);
        s.set("ring_out", crabber::audio::RINGBACKS[self.ring_out].0);
        self.call_view.save(s);
        for (k, d) in [("mic", &self.mic), ("speaker", &self.speaker), ("camera", &self.camera)] {
            s.set(k, d.as_ref().map_or("", |d| d.id.as_str()));
            s.set(&format!("{k}_name"), d.as_ref().map_or("", |d| d.name.as_str()));
        }
    }
}

/// The call devices offered in settings.
#[derive(Clone, Copy)]
pub enum DeviceKind {
    Mic,
    Speaker,
    Camera,
}

impl DeviceKind {
    pub fn slot(self, s: &mut Settings) -> &mut Option<MediaDevice> {
        match self {
            Self::Mic => &mut s.mic,
            Self::Speaker => &mut s.speaker,
            Self::Camera => &mut s.camera,
        }
    }
    /// What is plugged in now (queried when the menu opens).
    pub fn list(self) -> Vec<MediaDevice> {
        match self {
            Self::Mic => crabber::audio::devices(true),
            Self::Speaker => crabber::audio::devices(false),
            Self::Camera => crabber::videocall::cameras(),
        }
    }
}

fn volume(s: &Store, key: &str) -> f32 {
    s.get(key).and_then(|v| v.parse().ok()).filter(|v: &f32| (0.0..=2.0).contains(v)).unwrap_or(1.0)
}

/// Index of the stored sound id in `list`; the first one when unset or unknown.
fn ring(s: &Store, key: &str, list: &[(&str, &str, crabber::audio::Melody)]) -> usize {
    s.get(key).and_then(|v| list.iter().position(|r| r.0 == v)).unwrap_or(0)
}

fn load_device(s: &Store, key: &str) -> Option<MediaDevice> {
    let id = s.get(key).filter(|v| !v.is_empty())?;
    Some(MediaDevice { id, name: s.get(&format!("{key}_name")).unwrap_or_default() })
}

/// A new account being made from the login screen (XEP-0077).
pub struct Registration {
    submit: UnboundedSender<crabber::register::Submit>,
    jid: String,
    password: String,
    /// Waiting for the server: its form, or its answer to ours.
    pub busy: bool,
    pub form: Option<crabber::register::Form>,
    /// One per `form.fields`.
    pub inputs: Vec<Entity<InputState>>,
    pub captcha: Option<Arc<Image>>,
}

impl Registration {
    pub fn domain(&self) -> &str {
        self.jid.split('@').nth(1).unwrap_or_default()
    }
}

pub struct CallUi {
    pub peer: String,
    pub state: CallState,
    pub muted: bool,
    /// The peer is not played.
    pub deafened: bool,
    /// What the peer reported: mic off, holding the call, ringing.
    pub peer_muted: bool,
    pub peer_held: bool,
    pub peer_ringing: bool,
    pub started: Option<Instant>,
    pub outgoing: bool,
    /// The call carries video (proposed with it or upgraded).
    pub video: bool,
    /// What we send as video.
    pub sending: Option<Source>,
    /// Latest decoded frames: the peer's picture and our preview.
    pub remote: Option<Arc<RenderImage>>,
    pub local: Option<Arc<RenderImage>>,
    /// The peer's picture is up but its frames have stopped for a moment.
    pub remote_stalled: bool,
    /// Who is talking, and when each side was last loud: [us, peer].
    pub speaking: [bool; 2],
    pub loud: [Option<Instant>; 2],
    /// The saved `CallView` was brought back (once, when the peer's picture first showed).
    pub view_restored: bool,
}

impl CallUi {
    pub fn new(peer: String, state: CallState) -> Self {
        let outgoing = state == CallState::Outgoing;
        Self {
            peer,
            state,
            muted: false,
            deafened: false,
            peer_muted: false,
            peer_held: false,
            peer_ringing: false,
            started: None,
            outgoing,
            video: false,
            sending: None,
            remote: None,
            local: None,
            remote_stalled: false,
            speaking: [false; 2],
            loud: [None; 2],
            view_restored: false,
        }
    }
}

/// Our group call in a room (XEP-0272).
pub struct GroupCallUi {
    pub room: String,
    pub muted: bool,
    pub deafened: bool,
    pub started: Instant,
    pub peers: Vec<GroupPeerUi>,
    /// Whether we are talking, and when we last were loud.
    pub speaking: bool,
    pub loud: Option<Instant>,
}

impl GroupCallUi {
    pub fn new(room: String) -> Self {
        Self { room, muted: false, deafened: false, started: Instant::now(), peers: vec![], speaking: false, loud: None }
    }
}

/// A participant we have a session with.
pub struct GroupPeerUi {
    pub nick: String,
    /// Real bare JID: its avatar.
    pub jid: String,
    /// Its audio in `audio::take_source_levels`.
    pub key: u64,
    pub connected: bool,
    pub muted: bool,
    pub speaking: bool,
    pub loud: Option<Instant>,
}

pub struct Session {
    pub me: String,
    pub cmd: UnboundedSender<Cmd>,
    pub store: Store,
    pub dir: PathBuf,
    pub online: bool,
    pub ever_online: bool,
    pub status: SharedString,
    pub show: Option<Show>,
    pub chats: Vec<ChatRow>,
    pub presence: HashSet<String>,
    pub typing: HashMap<String, (String, Instant)>,
    pub occupants: HashMap<String, usize>,
    pub requests: Vec<String>,
    pub avatars: HashMap<String, Arc<Image>>,
    pub selected: Option<String>,
    pub history: Vec<Msg>,
    pub downloads: HashSet<String>,
    /// Downloads that failed (e.g. expired upload); retried on click.
    pub failed: HashSet<String>,
    pub displayed_sent: HashMap<String, String>,
    pub typing_sent: Option<Instant>,
    pub call: Option<CallUi>,
    pub group_call: Option<GroupCallUi>,
    /// Files chosen or dropped but not sent yet.
    pub pending: Vec<PathBuf>,
    /// Upload id -> local source, copied into the cache once uploaded (no re-download).
    pub uploads: HashMap<String, PathBuf>,
    /// Message to highlight after jumping to it from search.
    pub flash: Option<(String, Instant)>,
    /// OMEMO devices per JID, as last reported by the network thread.
    pub e2e_devices: HashMap<String, Vec<DeviceInfo>>,
    /// Our OpenPGP key: (fingerprint, armored public key).
    pub pgp_own: Option<(String, String)>,
    /// Contact -> (fingerprint of the stored key, key id seen in their presence).
    pub pgp_contacts: HashMap<String, (Option<String>, Option<String>)>,
    /// Our message being corrected in the composer (XEP-0308).
    pub editing: Option<String>,
    /// Reactions of the open chat: msg_id -> (sender, emoji).
    pub reactions: HashMap<String, Vec<(String, String)>>,
    /// Message we are answering in the composer (XEP-0461).
    pub replying: Option<Msg>,
    /// XEP-0490 read marker per chat (stanza-id), from any of our devices.
    pub mds: HashMap<String, String>,
    /// XEP-0191 blocked JIDs; `None` until the server answered (or it has no blocking).
    pub blocked: Option<HashSet<String>>,
    /// Room -> nick -> occupant (roles for moderation).
    pub members: HashMap<String, HashMap<String, Occupant>>,
    /// XEP-0054 vCard fields, fetched when a contact card (or our editor) opens.
    pub profiles: HashMap<String, xmpp::Profile>,
    /// XEP-0172 names contacts gave themselves (kept in the database as "nick:<jid>").
    pub nicks: HashMap<String, String>,
    /// Chats pinned to the top of the list, in their order there (kept in the database as "pinned").
    pub pinned: Vec<String>,
}

impl Session {
    pub fn send(&self, cmd: Cmd) {
        let _ = self.cmd.unbounded_send(cmd);
    }
    pub fn chat(&self, peer: &str) -> Option<&ChatRow> {
        self.chats.iter().find(|c| c.peer == peer)
    }
    fn chat_mut(&mut self, peer: &str) -> Option<&mut ChatRow> {
        self.chats.iter_mut().find(|c| c.peer == peer)
    }
    /// The chat with ourselves: notes.
    pub fn is_notes(&self, peer: &str) -> bool {
        let bare = |j: &str| j.split('/').next().unwrap_or(j).to_lowercase();
        bare(peer) == bare(&self.me)
    }
    /// Our name for the chat, else the name the contact gave themselves (XEP-0172), else the JID's user part.
    pub fn display_name(&self, peer: &str) -> String {
        match self.chat(peer) {
            Some(c) if !c.name.is_empty() => c.name.clone(),
            _ if self.is_notes(peer) => t!("chat.notes").to_string(),
            _ => self.nicks.get(peer).cloned().unwrap_or_else(|| peer.split('@').next().unwrap_or(peer).to_string()),
        }
    }
    fn set_nick(&mut self, jid: String, nick: String) {
        self.store.set(&format!("nick:{jid}"), &nick);
        if nick.is_empty() {
            self.nicks.remove(&jid);
        } else {
            self.nicks.insert(jid, nick);
        }
    }
    pub fn localpart(&self) -> String {
        self.me.split('@').next().unwrap_or("me").to_string()
    }
    fn domain(&self) -> String {
        self.me.split('@').nth(1).unwrap_or("localhost").to_string()
    }
    /// Creates the chat row if needed and returns it.
    fn ensure_chat(&mut self, peer: &str, is_room: bool) -> &mut ChatRow {
        if self.chat(peer).is_none() {
            let nick = if is_room { self.localpart() } else { String::new() };
            let row = ChatRow { peer: peer.to_string(), is_room, nick, ..Default::default() };
            self.store.save_chat(&row);
            self.chats.push(row);
        }
        self.chat_mut(peer).unwrap()
    }
    fn save(&self, peer: &str) {
        if let Some(c) = self.chat(peer) {
            self.store.save_chat(c);
        }
    }
    fn draft(&self, peer: &str) -> String {
        self.chat(peer).map(|c| c.draft.clone()).unwrap_or_default()
    }
    fn set_draft(&mut self, peer: &str, text: String) {
        let Some(c) = self.chat_mut(peer).filter(|c| c.draft != text) else { return };
        c.draft = text;
        self.save(peer);
    }
    /// Pinned chats first in their order, then the rest by their last message, newest first.
    fn sort_chats(&mut self) {
        let pinned = &self.pinned;
        self.chats.sort_by_key(|c| (pinned.iter().position(|p| *p == c.peer).unwrap_or(usize::MAX), std::cmp::Reverse(c.last.as_ref().map_or(0, |m| m.ts))));
    }
    fn save_pinned(&self) {
        self.store.set("pinned", &serde_json::to_string(&self.pinned).unwrap_or_default());
    }
    /// How we appear as a sender in this chat: our nick in groups, our JID otherwise.
    pub fn my_sender(&self, peer: &str) -> String {
        match self.chat(peer) {
            Some(c) if c.is_room => c.nick.clone(),
            _ => self.me.clone(),
        }
    }
    fn publish_bookmark(&self, room: &str) {
        if let Some(c) = self.chat(room) {
            self.send(Cmd::Bookmark(Bookmark { room: room.to_string(), name: c.name.clone(), nick: c.nick.clone() }));
        }
    }
    fn load_avatar(&mut self, jid: &str) {
        let path = store::avatar_path(&self.dir, jid);
        if let Ok(bytes) = std::fs::read(path)
            && let Some(format) = image_format(&bytes)
        {
            self.avatars.insert(jid.to_string(), Arc::new(Image::from_bytes(format, bytes)));
        }
    }
}

pub fn image_format(b: &[u8]) -> Option<ImageFormat> {
    Some(match b {
        [0x89, b'P', b'N', b'G', ..] => ImageFormat::Png,
        [0xFF, 0xD8, ..] => ImageFormat::Jpeg,
        [b'G', b'I', b'F', ..] => ImageFormat::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ImageFormat::Webp,
        [b'B', b'M', ..] => ImageFormat::Bmp,
        _ => return None,
    })
}

/// A picture for our avatar, turned upright as its EXIF says, and a copy small enough to show.
fn open_picture(path: &Path) -> Result<(::image::DynamicImage, Arc<RenderImage>), String> {
    use ::image::ImageDecoder as _;
    let mut decoder = ::image::ImageReader::open(path).and_then(|r| r.with_guessed_format()).map_err(|e| e.to_string())?.into_decoder().map_err(|e| e.to_string())?;
    let orientation = decoder.orientation().unwrap_or(::image::metadata::Orientation::NoTransforms);
    let mut pic = ::image::DynamicImage::from_decoder(decoder).map_err(|e| e.to_string())?;
    pic.apply_orientation(orientation);
    let mut shown = if pic.width().max(pic.height()) > 1024 { pic.thumbnail(1024, 1024) } else { pic.clone() }.into_rgba8();
    // GPUI draws BGRA.
    shown.pixels_mut().for_each(|p| p.0.swap(0, 2));
    Ok((pic, Arc::new(RenderImage::new(vec![::image::Frame::new(shown)]))))
}

/// Our avatar's side at most, in pixels: sharp in the 120 px profile card at 2x, a few dozen KB.
const AVATAR_PX: u32 = 256;

/// The `crop` square (left, top, side) of `pic` as our avatar: at most `AVATAR_PX` wide, JPEG
/// unless it is see-through somewhere. Unshrunk, a photo outgrows what servers take in one
/// stanza: past their limit (often 256 KB) they close the stream.
fn avatar_bytes(pic: &::image::DynamicImage, (x, y, side): (f32, f32, f32)) -> Result<(Vec<u8>, &'static str), String> {
    let side = (side.round() as u32).max(1);
    let size = side.min(AVATAR_PX);
    let square = pic.crop_imm(x.round() as u32, y.round() as u32, side, side).resize_exact(size, size, ::image::imageops::FilterType::Lanczos3);
    let mut out = vec![];
    let rgba = square.to_rgba8();
    if rgba.pixels().any(|p| p.0[3] < 255) {
        rgba.write_to(&mut std::io::Cursor::new(&mut out), ::image::ImageFormat::Png).map_err(|e| e.to_string())?;
        return Ok((out, "image/png"));
    }
    ::image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 85).encode_image(&square.to_rgb8()).map_err(|e| e.to_string())?;
    Ok((out, "image/jpeg"))
}

/// Writes a pasted image to a temp file so it can be attached like any other file.
fn save_pasted(img: &Image) -> Option<PathBuf> {
    // BMP (plain PrintScreen) is huge and other clients may not show it: re-encode as PNG.
    let (bytes, ext) = if img.format == ImageFormat::Bmp {
        let mut png = vec![];
        ::image::load_from_memory(&img.bytes).ok()?.write_to(&mut std::io::Cursor::new(&mut png), ::image::ImageFormat::Png).ok()?;
        (png, "png")
    } else {
        (img.bytes.clone(), img.format.extension())
    };
    // shortcut: pasted files stay in the OS temp dir after sending; clean up if that ever matters.
    let path = std::env::temp_dir().join(format!("image-{}.{ext}", chrono::Local::now().format("%Y%m%d-%H%M%S-%3f")));
    std::fs::write(&path, bytes).ok()?;
    Some(path)
}

/// Voice messages we can play (Ogg Opus, what Conversations and we record).
pub fn is_audio(url: &str) -> bool {
    matches!(ext(url).as_str(), "oga" | "ogg" | "opus")
}

pub fn is_video(url: &str) -> bool {
    matches!(ext(url).as_str(), "mp4" | "webm" | "mov" | "mkv" | "avi" | "m4v" | "3gp")
}

/// Cached first frame of a video; keyed by path and size so a reused file name gets a fresh one.
fn thumb_path(video: &Path) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    video.hash(&mut h);
    std::fs::metadata(video).map(|m| m.len()).unwrap_or(0).hash(&mut h);
    let dir = store::data_dir().join("thumbs");
    let _ = std::fs::create_dir_all(&dir);
    dir.join(format!("{:016x}.png", h.finish()))
}

/// Linux file managers put copied files on the clipboard as `text/uri-list`, which GPUI
/// cannot read back as paths; the same clipboard also carries the paths as plain text.
/// When every line of that text names an existing file, it is a file copy, not a message.
fn clipboard_text_paths(text: &str) -> Option<Vec<PathBuf>> {
    let mut paths = Vec::new();
    for line in text.lines().map(str::trim).filter(|l| !l.is_empty()) {
        let path = if let Some(rest) = line.strip_prefix("file://") {
            if !rest.starts_with('/') {
                return None; // a URI with a host: no local file to attach
            }
            PathBuf::from(percent_decode(rest))
        } else {
            PathBuf::from(line)
        };
        if !path.is_file() {
            return None;
        }
        paths.push(path);
    }
    (!paths.is_empty()).then_some(paths)
}

/// Decodes `%XX` escapes of a file:// URL; anything not a valid escape stays as written.
fn percent_decode(s: &str) -> String {
    fn hex(c: u8) -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    }
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let (Some(hi), Some(lo)) = (hex(b[i + 1]), hex(b[i + 2]))
        {
            out.push(hi * 16 + lo);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn is_image(url: &str) -> bool {
    // `#` carries the key of aesgcm:// links in encrypted chats.
    let path = url.split(['?', '#']).next().unwrap_or(url).to_ascii_lowercase();
    [".png", ".jpg", ".jpeg", ".gif", ".webp", ".bmp"].iter().any(|e| path.ends_with(e))
}

pub struct App {
    pub login_jid: Entity<InputState>,
    pub login_pass: Entity<InputState>,
    pub login_host: Entity<InputState>,
    pub insecure: bool,
    pub remember: bool,
    pub login_error: SharedString,
    pub connecting: bool,
    pub registration: Option<Registration>,

    pub sess: Option<Session>,
    pub search: Entity<InputState>,
    pub compose: Entity<TextareaState>,
    pub field1: Entity<InputState>,
    pub field2: Entity<InputState>,
    /// Multi-line field for pasting keys.
    pub field3: Entity<TextareaState>,
    /// Our vCard editor: one line per `xmpp::PROFILE_FIELDS` entry but the last, which is `profile_about`.
    pub profile_inputs: Vec<Entity<InputState>>,
    pub profile_about: Entity<TextareaState>,
    pub modal: Option<Modal>,
    pub messages: ListState,
    pub viewer: Option<Viewer>,
    pub viewer_focus: FocusHandle,
    pub settings: Settings,
    /// Scheme editor pickers: [light, dark] × [accent, panel, chat, bubble_in, bubble_out, text].
    pub color_pickers: Vec<Entity<ColorPickerState>>,
    pub search_results: Vec<(String, Msg)>,
    /// With a chat open: search all chats instead of just this one.
    pub search_all: bool,
    /// Holds focus when nothing else does, so Esc still reaches the app.
    pub root_focus: FocusHandle,
    /// The app icon, for the title bar and the login screen.
    pub logo: Arc<Image>,
    /// Right-click menu: the message and the window position it was opened at.
    pub msg_menu: Option<(Msg, Point<Pixels>)>,
    /// Right-click menu of a chat in the list: the chat and the window position it was opened at.
    pub chat_menu: Option<(String, Point<Pixels>)>,
    /// Full reaction picker: message id, where it opened, the shown emoji group.
    /// Emoji picker: message to react to (`None`: insert into the composer), where it opened, the shown group.
    pub emoji_picker: Option<(Option<String>, Point<Pixels>, emojis::Group)>,
    /// Voice message being recorded, since when.
    pub recording: Option<(crabber::voice::Recorder, Instant)>,
    /// Voice message playing: its URL and the player.
    pub player: Option<(String, crabber::voice::Player)>,
    /// The ringtone just picked in settings, playing once; a new pick cuts it off.
    ring_preview: Option<crabber::audio::Tone>,
    /// Voice message lengths in seconds, read once per file.
    pub audio_len: HashMap<PathBuf, f32>,
    /// Right-click menu over the image viewer.
    pub viewer_menu: Option<Point<Pixels>>,
    /// A 100 ms redraw loop runs (playback progress, recording timer).
    animating: bool,
    /// Last window geometry, to restore it when re-opened from the tray.
    window_bounds: Option<WindowBounds>,
    tray: Option<desktop::Tray>,
    desktop_tx: UnboundedSender<DesktopEvent>,
    /// Picture sizes for the chat bubbles: reading the file header every frame made scrolling stutter.
    pub img_dims: HashMap<PathBuf, (f32, f32)>,
    /// Video -> its thumbnail; None while ffmpeg makes it (or if it failed).
    pub thumbs: HashMap<PathBuf, Option<PathBuf>>,
    pub video_volume: f32,
    pub video_muted: bool,
    pub video_drag: Option<(&'static str, f32)>,
    pub update: Option<crabber::update::Release>,
    pub update_popup: bool,
    pub update_hidden_until: Option<Instant>,
    pub update_progress: Arc<std::sync::atomic::AtomicU32>,
    pub updating: bool,
    pub update_error: Option<String>,
    /// Call panel: chat hidden under it, the split between them, volume sliders, the open device menu.
    pub call_chat_hidden: bool,
    pub call_split: Entity<ResizableState>,
    pub mic_volume: Entity<SliderState>,
    pub speaker_volume: Entity<SliderState>,
    pub call_menu: Option<&'static str>,
    /// The tile shown over the whole call panel (true: the peer's), the other tiles hidden.
    pub call_focus: Option<bool>,
    pub call_hide_others: bool,
    /// The call panel over the whole window; with `call_fullscreen` the window over the whole screen.
    pub call_expanded: bool,
    pub call_fullscreen: bool,
    /// Last mouse movement over the call panel: the controls of an expanded panel hide after a pause.
    pub call_mouse: Instant,
    /// Windows, call in full screen: the title bar slid down while the mouse is at the top edge.
    pub titlebar_peek: bool,
    /// Previews for the share picker, filled in the background (index of `ScreenPicker::targets`).
    pub share_thumbs: HashMap<usize, Arc<RenderImage>>,
    /// Size of the area the tiles share, measured while drawing.
    pub call_stage: Rc<std::cell::Cell<Size<Pixels>>>,
    app_store: Store,
    _subs: Vec<Subscription>,
}

/// Keeps the App entity (and the XMPP session in it) alive while the window is closed to the tray.
struct AppGlobal(Entity<App>);

impl Global for AppGlobal {}

/// Opens the main window, re-creating it with the last geometry after hide-to-tray.
pub fn open_main_window(cx: &mut gpui_kit::App) -> gpui_kit::Result<()> {
    let existing = cx.try_global::<AppGlobal>().map(|g| g.0.clone());
    let bounds = existing
        .as_ref()
        .and_then(|app| app.read_with(cx, |app, _| app.window_bounds))
        .unwrap_or_else(|| WindowBounds::centered(size(px(1100.), px(720.)), cx));
    // Launched by autostart: the first window goes to the tray. On Windows it is created hidden (no flash);
    // on Linux a never-shown window may not come back on activate, so it opens and is closed right away.
    let start_hidden = existing.is_none() && std::env::args().any(|a| a == desktop::MINIMIZED_ARG);
    let created_hidden = start_hidden && cfg!(windows);
    let options = WindowOptions {
        window_bounds: Some(bounds),
        show: !created_hidden,
        focus: !created_hidden,
        // Windows: our own title bar (view.rs `renderTitlebar`) replaces the system caption.
        // Elsewhere the window manager's title bar stays (move/resize/buttons work natively).
        titlebar: Some(TitlebarOptions { title: Some("Crabber".into()), appears_transparent: cfg!(windows), traffic_light_position: None }),
        window_min_size: Some(size(px(720.), px(480.))),
        // Wayland: matches crabber.desktop (icon) and is required for activation requests.
        app_id: Some("crabber".into()),
        ..Default::default()
    };
    gpui_kit::open_window(options, cx, |window, cx| {
        let app = existing.unwrap_or_else(|| {
            let app = cx.new(|cx| App::new(window, cx));
            cx.set_global(AppGlobal(app.clone()));
            app
        });
        app.update(cx, |app, cx| app.bind_window(window, start_hidden, cx));
        app
    })
    .map(|_| ())
}

impl App {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let app_store = Store::open(&store::data_dir().join("app.db")).expect("cannot open settings database");
        let settings = Settings::load(&app_store);
        settings.apply_lang();
        settings.apply_devices();
        let saved_jid = app_store.get("jid").unwrap_or_default();
        let saved_host = app_store.get("host").unwrap_or_default();
        let insecure = app_store.get("insecure").is_some_and(|v| v == "1");

        let login_jid = cx.new(|cx| InputState::new(window, cx).placeholder("user@example.com").default_value(saved_jid.clone()));
        let login_pass = cx.new(|cx| InputState::new(window, cx).placeholder(t!("login.password")).masked(true));
        let login_host = cx.new(|cx| InputState::new(window, cx).placeholder(t!("login.host")).default_value(saved_host));
        let search = cx.new(|cx| InputState::new(window, cx).placeholder(t!("search.placeholder")));
        // Enter sends, Shift+Enter starts a new line (for ``` code blocks).
        let compose = cx.new(|cx| TextareaState::new(window, cx).placeholder(t!("compose.placeholder")).auto_grow(1, 8).submit_on_enter(true));
        let field1 = cx.new(|cx| InputState::new(window, cx));
        let field2 = cx.new(|cx| InputState::new(window, cx));
        let field3 = cx.new(|cx| TextareaState::new(window, cx).placeholder("-----BEGIN PGP ... KEY BLOCK-----").rows(8));
        let profile_inputs = xmpp::PROFILE_FIELDS[..8]
            .iter()
            .map(|(name, _)| cx.new(|cx| InputState::new(window, cx).placeholder(if *name == "BDAY" { "YYYY-MM-DD" } else { "" })))
            .collect();
        let profile_about = cx.new(|cx| TextareaState::new(window, cx).rows(3));

        let messages = ListState::new(0, ListAlignment::Top, px(600.));
        messages.set_follow_mode(FollowMode::Tail);

        let base = settings.custom.unwrap_or(crate::style::DEFAULT_BASE);
        let mut color_pickers = vec![];
        for dark in [false, true] {
            let b = if dark { &base.dark } else { &base.light };
            for v in [b.accent, b.panel, b.chat, b.bubble_in, b.bubble_out, b.text] {
                color_pickers.push(cx.new(|cx| ColorPickerState::new(window, cx).default_value(rgb(v))));
            }
        }

        let percent = |v: f32| SliderState::new().min(0.).max(200.).step(1.).default_value(v * 100.);
        let mic_volume = cx.new(|_| percent(settings.mic_volume));
        let speaker_volume = cx.new(|_| percent(settings.speaker_volume));
        let call_split = cx.new(|_| ResizableState::default());

        let (tray, desktop_tx, mut desktop_events) = desktop::init(&store::data_dir());
        cx.spawn(async move |this, cx| {
            while let Some(ev) = desktop_events.next().await {
                if matches!(ev, DesktopEvent::Quit) {
                    let _ = this.update(cx, |_, cx| cx.quit());
                    break;
                }
                // On Wayland the window is closed while in the tray: re-create it before delivering.
                // Not inside an entity update: open_main_window updates the App entity itself.
                let mut deliver = true;
                let opened = cx.update(|cx| {
                    if !cx.windows().is_empty() {
                        return true;
                    }
                    match open_main_window(cx) {
                        // A fresh window is already the shown state: a Toggle is complete.
                        Ok(()) => deliver = !matches!(ev, DesktopEvent::Toggle),
                        Err(_) => return false,
                    }
                    true
                });
                if !opened {
                    break;
                }
                if deliver && this.update_in(cx, |app, window, cx| app.on_desktop(ev, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();

        // Linux: pick up matugen/dux colors when their cache file is rewritten (wallpaper change).
        // A stat every 15 s: wallpapers change rarely, and the file appears only with the tool.
        #[cfg(target_os = "linux")]
        cx.spawn(async move |this, cx| {
            let mut seen: Option<(PathBuf, std::time::SystemTime)> = None;
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(15)).await;
                let Ok(stamp) = this.read_with(cx, |app, _| crate::style::source_stamp(&app.settings.scheme)) else { break };
                if stamp != seen && stamp.is_some() {
                    seen = stamp;
                    if this.update(cx, |app, cx| {
                            crate::style::apply(cx, &app.settings.scheme, app.settings.custom, app.settings.ui_scale);
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            }
        })
        .detach();

        let mut app = Self {
            login_jid,
            login_pass,
            login_host,
            insecure,
            remember: true,
            login_error: "".into(),
            connecting: false,
            registration: None,
            sess: None,
            search,
            compose,
            field1,
            field2,
            field3,
            profile_inputs,
            profile_about,
            modal: None,
            messages,
            viewer: None,
            viewer_focus: cx.focus_handle(),
            settings,
            color_pickers,
            search_results: vec![],
            search_all: false,
            root_focus: cx.focus_handle(),
            logo: Arc::new(Image::from_bytes(ImageFormat::Png, desktop::ICON_PNG.to_vec())),
            msg_menu: None,
            chat_menu: None,
            emoji_picker: None,
            recording: None,
            player: None,
            ring_preview: None,
            audio_len: HashMap::new(),
            viewer_menu: None,
            animating: false,
            window_bounds: None,
            tray,
            desktop_tx,
            img_dims: HashMap::new(),
            thumbs: HashMap::new(),
            video_volume: 1.,
            video_muted: false,
            video_drag: None,
            update: None,
            update_popup: false,
            update_hidden_until: None,
            update_progress: Arc::default(),
            updating: false,
            update_error: None,
            call_chat_hidden: false,
            call_split,
            mic_volume,
            speaker_volume,
            call_menu: None,
            call_focus: None,
            call_hide_others: false,
            call_expanded: false,
            call_fullscreen: false,
            call_mouse: Instant::now(),
            titlebar_peek: false,
            share_thumbs: HashMap::new(),
            call_stage: Rc::default(),
            app_store,
            _subs: vec![],
        };
        app.apply_theme(window, cx);
        // Older versions registered autostart without the tray flag: rewrite the entry.
        if app.settings.autostart {
            desktop::set_autostart(true, app.settings.start_minimized);
        }
        // Auto-login with a remembered password.
        if !saved_jid.is_empty()
            && let Some(password) = load_password(&saved_jid)
        {
            app.start_session(saved_jid, password, cx);
        }
        #[cfg(windows)]
        app.check_updates(cx);
        app
    }

    #[cfg(windows)]
    fn check_updates(&mut self, cx: &mut Context<Self>) {
        crabber::update::cleanup();
        let portable = store::portable_dir().is_some();
        cx.spawn(async move |this, cx| {
            loop {
                let res = cx.background_executor().spawn(async move { crabber::update::check(portable) }).await;
                let alive = this.update(cx, |app, cx| {
                    if let Ok(Some(rel)) = res
                        && app.update.as_ref().is_none_or(|u| u.version != rel.version)
                    {
                        app.update = Some(rel);
                        app.update_popup = true;
                        app.update_hidden_until = None;
                        app.update_error = None;
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
                cx.background_executor().timer(std::time::Duration::from_secs(3600)).await;
            }
        })
        .detach();
    }

    pub fn install_update(&mut self, cx: &mut Context<Self>) {
        let Some(rel) = self.update.clone() else { return };
        if self.updating {
            return;
        }
        self.updating = true;
        self.update_error = None;
        let portable = store::portable_dir().is_some();
        let progress = self.update_progress.clone();
        progress.store(0, std::sync::atomic::Ordering::Relaxed);
        let task = cx.background_executor().spawn(async move { crabber::update::install(&rel, portable, &progress) });
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(200)).await;
                let go = this.update(cx, |app, cx| {
                    cx.notify();
                    app.updating
                });
                if !matches!(go, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.spawn(async move |this, cx| {
            let res = task.await;
            let _ = this.update(cx, |app, cx| match res {
                Ok(()) => cx.quit(),
                Err(e) => {
                    app.updating = false;
                    app.update_error = Some(e);
                    cx.notify();
                }
            });
        })
        .detach();
        cx.notify();
    }

    pub fn show_update(&mut self, show: bool, cx: &mut Context<Self>) {
        self.update_popup = show;
        cx.notify();
    }

    pub fn hide_update_reminder(&mut self, cx: &mut Context<Self>) {
        let hide = std::time::Duration::from_secs(4 * 3600);
        self.update_hidden_until = Some(Instant::now() + hide);
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(hide).await;
            let _ = this.update(cx, |_, cx| cx.notify());
        })
        .detach();
        cx.notify();
    }

    pub fn update_percent(&self) -> u32 {
        self.update_progress.load(std::sync::atomic::Ordering::Relaxed) / 10
    }

    /// Window-scoped setup, re-run every time the window is (re)created after hide-to-tray.
    fn bind_window(&mut self, window: &mut Window, start_hidden: bool, cx: &mut Context<Self>) {
        desktop::set_window(window);
        let mut subs = vec![
            cx.observe_window_bounds(window, |this, window, _| {
                this.window_bounds = Some(window.window_bounds());
            }),
            cx.subscribe_in(&self.login_pass, window, |this, _, ev: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.login(cx);
                }
            }),
            cx.subscribe_in(&self.compose, window, |this, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { shift: false, .. } => this.send_text(window, cx),
                InputEvent::Change => {
                    this.on_compose_change(cx);
                    cx.notify(); // the send button shows only with text
                }
                _ => {}
            }),
            cx.subscribe_in(&self.search, window, |this, _, ev: &InputEvent, _, cx| {
                if let InputEvent::Change = ev {
                    this.run_search(cx);
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.settings.theme == "system" {
                    Theme::sync_system_appearance(Some(window), cx);
                    crate::style::apply(cx, &this.settings.scheme, this.settings.custom, this.settings.ui_scale);
                }
            }),
            cx.subscribe_in(&self.field2, window, |this, _, ev: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = ev {
                    this.submit_modal(window, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.mark_read(cx);
                }
            }),
        ];
        // Scheme editor pickers: write the chosen color into the custom palette and re-apply it live.
        subs.extend(self.color_pickers.iter().enumerate().map(|(ix, picker)| {
            cx.subscribe_in(picker, window, move |this, _, ev: &ColorPickerEvent, window, cx| {
                if let ColorPickerEvent::Change(Some(color)) = ev {
                    this.set_custom_color(ix, *color, window, cx);
                }
            })
        }));
        // Call volumes apply while dragging and are saved on release.
        for (state, mic) in [(self.mic_volume.clone(), true), (self.speaker_volume.clone(), false)] {
            subs.push(cx.subscribe_in(&state, window, move |this, _, ev: &SliderEvent, _, cx| {
                let (v, save) = match ev {
                    SliderEvent::Change(v) => (v.start(), false),
                    SliderEvent::Release(v) => (v.start(), true),
                };
                this.set_call_volume(mic, v / 100., save);
                cx.notify();
            }));
        }
        self._subs = subs;
        // Closing the window keeps the app in the tray while logged in.
        let weak = cx.weak_entity();
        let has_tray = self.tray.is_some();
        window.on_window_should_close(cx, move |window, cx| {
            let logged_in = weak.read_with(cx, |app, _| app.sess.is_some()).unwrap_or(false);
            if logged_in && has_tray {
                desktop::hide_window(window);
                false
            } else {
                cx.quit();
                true
            }
        });
        self.root_focus.focus(window, cx);
        if start_hidden {
            // Stay in the tray only if it can bring the window back and we log in by ourselves;
            // otherwise the login screen must be seen.
            let keep_hidden = self.tray.is_some() && self.sess.is_some();
            cx.defer_in(window, move |_, window, _| if keep_hidden { desktop::hide_window(window) } else { desktop::show_window(window) });
        }
    }

    pub fn login(&mut self, cx: &mut Context<Self>) {
        if self.connecting || self.sess.is_some() || self.registration.is_some() {
            return;
        }
        let Some((jid, password)) = self.credentials(cx) else { return };
        self.start_session(jid, password, cx);
    }

    /// The XEP-0388 user-agent id of this installation: made once, then kept.
    fn device_id(&self) -> String {
        if let Some(id) = self.app_store.get("device_id") {
            return id;
        }
        let id = uuid::Builder::from_random_bytes(rand::random()).into_uuid().to_string();
        self.app_store.set("device_id", &id);
        id
    }

    /// JID and password from the login form, or `None` with the error shown.
    fn credentials(&mut self, cx: &mut Context<Self>) -> Option<(String, String)> {
        let jid = self.login_jid.read(cx).value().trim().to_string();
        let password = self.login_pass.read(cx).value().to_string();
        let error = if BareJid::from_str(&jid).is_err() || !jid.contains('@') {
            t!("login.bad_jid")
        } else if password.is_empty() {
            t!("login.no_password")
        } else {
            return Some((jid, password));
        };
        self.login_error = error.into();
        cx.notify();
        None
    }

    /// Manual server from the login form: (host, port, the field as typed).
    fn server_address(&self, cx: &Context<Self>) -> (Option<String>, u16, String) {
        let field = self.login_host.read(cx).value().trim().to_string();
        let (host, port) = match field.rsplit_once(':') {
            Some((h, p)) if p.parse::<u16>().is_ok() => (Some(h.to_string()), p.parse().unwrap()),
            _ if !field.is_empty() => (Some(field.clone()), 5222),
            _ => (None, 5222),
        };
        (host, port, field)
    }

    /// "Create account": asks the server of the typed JID for its registration form (XEP-0077).
    pub fn register(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.connecting || self.sess.is_some() || self.registration.is_some() {
            return;
        }
        let Some((jid, password)) = self.credentials(cx) else { return };
        let (host, port, _) = self.server_address(cx);
        let domain = jid.split('@').nth(1).unwrap_or_default().to_string();
        let (submit, mut events) = crabber::register::start(domain, host, port, self.insecure);
        self.registration = Some(Registration { submit, jid, password, busy: true, form: None, inputs: vec![], captcha: None });
        self.login_error = "".into();
        cx.spawn_in(window, async move |this, cx| {
            while let Some(ev) = events.next().await {
                if this.update_in(cx, |app, window, cx| app.on_register(ev, window, cx)).is_err() {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    fn on_register(&mut self, ev: crabber::register::Ev, window: &mut Window, cx: &mut Context<Self>) {
        use crabber::register::Ev;
        let Some(reg) = self.registration.as_mut() else { return };
        match ev {
            // Only the name and password typed already: no second step.
            Ev::Form(form) if form.ready() => {
                let _ = reg.submit.unbounded_send(crabber::register::Submit {
                    username: reg.jid.split('@').next().unwrap_or_default().to_string(),
                    password: reg.password.clone(),
                    values: HashMap::new(),
                });
            }
            Ev::Form(form) => {
                reg.inputs = form.fields.iter().map(|f| cx.new(|cx| InputState::new(window, cx).placeholder(f.label.clone()).masked(f.private))).collect();
                reg.captcha = form.captcha.clone().and_then(|b| image_format(&b).map(|fmt| Arc::new(Image::from_bytes(fmt, b))));
                if let Some(first) = reg.inputs.last() {
                    first.update(cx, |s, cx| s.focus(window, cx));
                }
                reg.form = Some(form);
                reg.busy = false;
            }
            Ev::Done => {
                let reg = self.registration.take().unwrap();
                self.start_session(reg.jid, reg.password, cx);
            }
            Ev::Failed(e) => {
                self.registration = None;
                self.login_error = t!("register.failed", e = e).into();
            }
        }
        cx.notify();
    }

    /// Second step: the answers to the server's form (CAPTCHA and the like).
    pub fn submit_registration(&mut self, cx: &mut Context<Self>) {
        let Some(reg) = self.registration.as_mut().filter(|r| !r.busy) else { return };
        let Some(form) = &reg.form else { return };
        let values = form.fields.iter().zip(&reg.inputs).map(|(f, i)| (f.var.clone(), i.read(cx).value().trim().to_string())).collect();
        let username = reg.jid.split('@').next().unwrap_or_default().to_string();
        let _ = reg.submit.unbounded_send(crabber::register::Submit { username, password: reg.password.clone(), values });
        reg.busy = true;
        cx.notify();
    }

    /// Back to the login form; the server connection closes with the channel.
    pub fn cancel_registration(&mut self, cx: &mut Context<Self>) {
        self.registration = None;
        cx.notify();
    }

    fn start_session(&mut self, jid: String, password: String, cx: &mut Context<Self>) {
        let (host, port, host_field) = self.server_address(cx);
        let dir = store::account_dir(&jid);
        let store = match Store::open(&dir.join("chat.db")) {
            Ok(s) => s,
            Err(e) => {
                self.login_error = t!("login.db_failed", e = e).into();
                cx.notify();
                return;
            }
        };
        self.app_store.set("jid", &jid);
        self.app_store.set("host", &host_field);
        self.app_store.set("insecure", if self.insecure { "1" } else { "0" });
        if self.remember {
            save_password(&jid, &password);
        }

        // Tokens (XEP-0484) only where the password is kept too.
        let device_id = self.remember.then(|| self.device_id());
        let fast = device_id.as_ref().and_then(|_| load_password(&fast_key(&jid))).and_then(|v| decode_fast(&v));
        let (cmd, mut events) = xmpp::connect(Account {
            jid: BareJid::from_str(&jid).unwrap(),
            password,
            host,
            port,
            insecure: self.insecure,
            dir: dir.clone(),
            device_id,
            fast,
        });
        let _ = cmd.unbounded_send(Cmd::E2eBlindTrust(self.settings.blind_trust));
        let chats = store.chats();
        let pinned = store.get("pinned").and_then(|v| serde_json::from_str(&v).ok()).unwrap_or_default();
        let nicks = chats.iter().filter_map(|c| store.get(&format!("nick:{}", c.peer)).filter(|n| !n.is_empty()).map(|n| (c.peer.clone(), n))).collect();
        let mut sess = Session {
            me: jid.clone(),
            cmd,
            store,
            dir,
            online: false,
            ever_online: false,
            status: t!("status.connecting").into(),
            show: None,
            chats,
            presence: HashSet::new(),
            typing: HashMap::new(),
            occupants: HashMap::new(),
            requests: vec![],
            avatars: HashMap::new(),
            selected: None,
            history: vec![],
            downloads: HashSet::new(),
            failed: HashSet::new(),
            displayed_sent: HashMap::new(),
            typing_sent: None,
            call: None,
            group_call: None,
            pending: vec![],
            uploads: HashMap::new(),
            flash: None,
            e2e_devices: HashMap::new(),
            pgp_own: None,
            pgp_contacts: HashMap::new(),
            editing: None,
            reactions: HashMap::new(),
            replying: None,
            mds: HashMap::new(),
            blocked: None,
            members: HashMap::new(),
            profiles: HashMap::new(),
            nicks,
            pinned,
        };
        sess.sort_chats();
        for peer in sess.chats.iter().map(|c| c.peer.clone()).chain([jid]).collect::<Vec<_>>() {
            sess.load_avatar(&peer);
        }
        self.sess = Some(sess);
        self.connecting = true;
        self.login_error = "".into();

        cx.spawn(async move |this, cx| {
            while let Some(first) = events.next().await {
                let mut batch = vec![first];
                while let Ok(ev) = events.try_recv() {
                    batch.push(ev);
                }
                // The window may be closed to the tray (Wayland): events keep processing without it.
                let windowed = this.update(cx, |_, cx| !cx.windows().is_empty());
                let mut batch = Some(batch);
                if matches!(windowed, Ok(true)) {
                    let _ = this.update_in(cx, |app, window, cx| app.on_events(batch.take().unwrap_or_default(), Some(window), cx));
                }
                let ok = match batch {
                    Some(batch) => this.update(cx, |app, cx| app.on_events(batch, None, cx)).is_ok(),
                    None => true,
                };
                if !ok {
                    break;
                }
            }
        })
        .detach();
        // Pulls decoded call video into images; the peer's picture goes away when its frames stop.
        cx.spawn(async move |this, cx| {
            let mut shown: [Option<Arc<RenderImage>>; 2] = [None, None];
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(33)).await;
                let alive = this.update(cx, |app, cx| {
                    let Some(s) = app.sess.as_mut() else { return false };
                    let call = s.call.as_mut();
                    let mut changed = false;
                    let (sending, deafened, mut targets) = match call {
                        Some(c) => (c.sending.is_some(), c.deafened, [Some(&mut c.remote), Some(&mut c.local)]),
                        None => (false, false, [None, None]),
                    };
                    for (i, slot) in [&FRAMES.remote, &FRAMES.local].into_iter().enumerate() {
                        let had = targets[i].as_deref().map(Option::is_some);
                        let (frame, live, (w, h)) = {
                            let mut sl = slot.lock().unwrap();
                            // A short break in the peer's video keeps its last picture (no cue).
                            let live = sl.at.is_some_and(|t| t.elapsed().as_secs() < 5);
                            (sl.frame.take(), live, sl.size)
                        };
                        let keep = targets[i].is_some() && if i == 0 { live } else { sending };
                        let img = frame
                            .filter(|_| keep)
                            .and_then(|b| image::RgbaImage::from_raw(w, h, b))
                            .map(|b| Arc::new(RenderImage::new(vec![image::Frame::new(b)])));
                        if let Some(img) = img {
                            if let Some(t) = targets[i].as_mut() {
                                **t = Some(img.clone());
                            }
                            if let Some(old) = shown[i].replace(img) {
                                cx.drop_image(old, None);
                            }
                            changed = true;
                        } else if !keep && shown[i].is_some() {
                            if let Some(t) = targets[i].as_mut() {
                                **t = None;
                            }
                            if let Some(old) = shown[i].take() {
                                cx.drop_image(old, None);
                            }
                            changed = true;
                        }
                        // A picture (the peer's or ours) came up or went away during the call.
                        if let (Some(had), Some(has)) = (had, targets[i].as_deref().map(Option::is_some))
                            && had != has
                            && !deafened
                        {
                            crabber::audio::cue(has);
                        }
                    }
                    // The peer's frames stopped for a moment: "reconnecting" over its picture.
                    if let Some(c) = s.call.as_mut() {
                        let late = FRAMES.remote.lock().unwrap().at.is_some_and(|t| t.elapsed().as_millis() >= 1500);
                        let stalled = late && c.remote.is_some();
                        changed |= stalled != c.remote_stalled;
                        c.remote_stalled = stalled;
                    }
                    // Who is talking: louder than the threshold, held a moment so words don't flicker.
                    let levels = [crabber::audio::take_level(false), crabber::audio::take_level(true)];
                    if let Some(g) = s.group_call.as_mut() {
                        let sources = crabber::audio::take_source_levels();
                        let mut mark = |level: f32, loud: &mut Option<Instant>, speaking: &mut bool| {
                            if level > 0.02 {
                                *loud = Some(Instant::now());
                            }
                            let now = loud.is_some_and(|t| t.elapsed().as_millis() < 300);
                            changed |= now != *speaking;
                            *speaking = now;
                        };
                        mark(if g.muted { 0.0 } else { levels[0] }, &mut g.loud, &mut g.speaking);
                        for p in g.peers.iter_mut() {
                            mark(sources.get(&p.key).copied().unwrap_or(0.0), &mut p.loud, &mut p.speaking);
                        }
                    }
                    if let Some(c) = s.call.as_mut() {
                        for (i, level) in levels.into_iter().enumerate() {
                            if level > 0.02 {
                                c.loud[i] = Some(Instant::now());
                            }
                            let speaking = c.loud[i].is_some_and(|t| t.elapsed().as_millis() < 300);
                            changed |= speaking != c.speaking[i];
                            c.speaking[i] = speaking;
                        }
                    }
                    if changed {
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        // Ticks the call timer and expires stale "typing..." indicators.
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_secs(1)).await;
                let alive = this.update(cx, |app, cx| {
                    let Some(s) = app.sess.as_mut() else { return false };
                    s.typing.retain(|_, (_, at)| at.elapsed().as_secs() < 30);
                    if s.flash.as_ref().is_some_and(|(_, at)| at.elapsed().as_secs() >= 3) {
                        s.flash = None;
                        cx.notify();
                    }
                    if s.call.is_some() || s.group_call.is_some() || !s.typing.is_empty() || s.flash.is_some() {
                        cx.notify();
                    }
                    true
                });
                if !matches!(alive, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }

    pub fn logout(&mut self, cx: &mut Context<Self>) {
        if let Some(sess) = self.sess.take() {
            delete_password(&sess.me);
            delete_password(&fast_key(&sess.me));
        }
        self.connecting = false;
        self.modal = None;
        self.messages.reset(0);
        cx.notify();
    }

    pub fn apply_theme(&self, window: &mut Window, cx: &mut Context<Self>) {
        match self.settings.theme.as_str() {
            "light" => Theme::change(ThemeMode::Light, Some(window), cx),
            "dark" => Theme::change(ThemeMode::Dark, Some(window), cx),
            _ => Theme::sync_system_appearance(Some(window), cx),
        }
        crate::style::apply(cx, &self.settings.scheme, self.settings.custom, self.settings.ui_scale);
    }

    pub const SCALES: [f32; 7] = [0.8, 0.9, 1.0, 1.1, 1.25, 1.5, 1.75];

    /// Ctrl+= / Ctrl+-: next/previous step of `SCALES`.
    pub fn step_scale(&mut self, up: bool, window: &mut Window, cx: &mut Context<Self>) {
        let cur = self.settings.ui_scale;
        let next = if up {
            Self::SCALES.iter().copied().find(|s| *s > cur + 0.01)
        } else {
            Self::SCALES.iter().rev().copied().find(|s| *s < cur - 0.01)
        };
        if let Some(scale) = next {
            self.update_settings(window, cx, |st| st.ui_scale = scale);
        }
    }

    /// Changes a preference, persists it and re-applies the theme.
    pub fn update_settings(&mut self, window: &mut Window, cx: &mut Context<Self>, f: impl FnOnce(&mut Settings)) {
        let lang = self.settings.lang.clone();
        let devices = (self.settings.mic.clone(), self.settings.speaker.clone(), self.settings.camera.clone(), self.settings.denoise);
        let share = (self.settings.share_quality, self.settings.share_audio);
        let rings = (self.settings.ring_in, self.settings.ring_out);
        f(&mut self.settings);
        self.settings.save(&self.app_store);
        if devices != (self.settings.mic.clone(), self.settings.speaker.clone(), self.settings.camera.clone(), self.settings.denoise)
            || share != (self.settings.share_quality, self.settings.share_audio)
            || rings != (self.settings.ring_in, self.settings.ring_out)
        {
            self.settings.apply_devices();
            if devices != (self.settings.mic.clone(), self.settings.speaker.clone(), self.settings.camera.clone(), self.settings.denoise)
                && let Some(sess) = self.sess.as_ref().filter(|s| s.group_call.is_some())
            {
                sess.send(Cmd::Group(GroupCmd::Devices));
            }
            if let Some(sess) = self.sess.as_ref().filter(|s| s.call.is_some()) {
                if devices != (self.settings.mic.clone(), self.settings.speaker.clone(), self.settings.camera.clone(), self.settings.denoise) {
                    sess.send(Cmd::Call(CallCmd::Devices));
                }
                if share.0 != self.settings.share_quality {
                    sess.send(Cmd::Call(CallCmd::ScreenQuality));
                }
                if share.1 != self.settings.share_audio {
                    sess.send(Cmd::Call(CallCmd::ShareAudio(self.settings.share_audio)));
                }
            }
        }
        if self.settings.lang != lang {
            self.settings.apply_lang();
            // Placeholders are set once at startup; the rest of the UI re-reads texts on render.
            self.login_pass.update(cx, |s, cx| s.set_placeholder(t!("login.password"), window, cx));
            self.login_host.update(cx, |s, cx| s.set_placeholder(t!("login.host"), window, cx));
            self.search.update(cx, |s, cx| s.set_placeholder(t!("search.placeholder"), window, cx));
            self.compose.update(cx, |s, cx| s.set_placeholder(t!("compose.placeholder"), window, cx));
        }
        self.apply_theme(window, cx);
        cx.notify();
    }

    /// Chooses the ringtone (`incoming`) or the ringback and plays it once to hear it.
    pub fn pick_ring(&mut self, incoming: bool, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        self.update_settings(window, cx, |st| *if incoming { &mut st.ring_in } else { &mut st.ring_out } = index);
        self.ring_preview = Some(crabber::audio::preview(incoming, index));
    }

    /// Starts or stops sharing the screen. On Windows the user first picks a monitor or a window;
    /// elsewhere the system decides (the portal picker on Wayland, the system picker on macOS, the
    /// whole desktop on X11).
    pub fn share_screen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        if on && cfg!(windows) {
            return self.pick_screen(window, cx);
        }
        self.call(CallCmd::Video(on.then_some(Source::Screen)), cx);
    }

    /// Another monitor or window: our picker on Windows; elsewhere the system's (a new portal
    /// session on Wayland, the system picker again on macOS).
    pub fn change_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if cfg!(windows) {
            return self.pick_screen(window, cx);
        }
        self.call(CallCmd::Video(Some(Source::Screen)), cx);
    }

    /// The share picker, with previews captured in the background.
    fn pick_screen(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let targets = crabber::screens::list();
        if targets.is_empty() {
            return self.call(CallCmd::Video(Some(Source::Screen)), cx);
        }
        self.share_thumbs.clear();
        self.open_modal(Modal::ScreenPicker { targets: targets.clone() }, window, cx);
        cx.spawn(async move |this, cx| {
            for (ix, t) in targets.into_iter().enumerate() {
                let shot = cx.background_executor().spawn(async move { crabber::screens::thumbnail(&t, 320, 180) }).await;
                let Some((w, h, bgra)) = shot else { continue };
                let Some(buf) = image::RgbaImage::from_raw(w, h, bgra) else { continue };
                let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                let open = this.update(cx, |app, cx| {
                    let open = matches!(app.modal, Some(Modal::ScreenPicker { .. }));
                    if open {
                        app.share_thumbs.insert(ix, img);
                        cx.notify();
                    }
                    open
                });
                if !matches!(open, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn share_target(&mut self, target: crabber::screens::ScreenTarget, cx: &mut Context<Self>) {
        self.modal = None;
        crabber::videocall::set_screen(Some(target));
        self.call(CallCmd::Video(Some(Source::Screen)), cx);
    }

    /// The call panel over the whole window (the window stays a normal window).
    /// With the "Full screen" option on, expanding takes the whole screen.
    pub fn set_call_expanded(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.call_expanded = on;
        self.call_mouse = Instant::now();
        if on && self.settings.call_view.fullscreen && !self.call_fullscreen {
            self.set_call_fullscreen(true, window, cx);
        } else if !on && self.call_fullscreen {
            self.set_call_fullscreen(false, window, cx);
        }
        self.remember_call_view();
        cx.notify();
    }

    /// The expanded panel over the whole screen: the window goes full screen. Leaving it (Esc,
    /// the title bar) keeps the panel expanded and the "Full screen" option as it is.
    pub fn set_call_fullscreen(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.call_fullscreen = on;
        self.call_expanded |= on;
        self.titlebar_peek = false;
        if window.is_fullscreen() != on {
            window.toggle_fullscreen();
        }
        self.remember_call_view();
        cx.notify();
    }

    /// The "Full screen" option: whether expanding the call takes the whole screen. Turning it
    /// on expands the call right away; off, leaves full screen.
    pub fn set_fullscreen_option(&mut self, on: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.settings.call_view.fullscreen = on;
        self.settings.call_view.save(&self.app_store);
        if on {
            self.set_call_expanded(true, window, cx);
        } else if self.call_fullscreen {
            self.set_call_fullscreen(false, window, cx);
        }
        cx.notify();
    }

    /// The title bar's Close where the system one doesn't work (full screen): to the tray when
    /// logged in, else quit, like closing the window.
    pub fn close_window(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.call_fullscreen {
            self.set_call_fullscreen(false, window, cx);
        }
        if self.sess.is_some() && self.tray.is_some() {
            desktop::hide_window(window);
        } else {
            cx.quit();
        }
    }

    /// Enlarges a tile (Some(true): the peer's), or goes back to the grid.
    pub fn set_call_focus(&mut self, focus: Option<bool>, cx: &mut Context<Self>) {
        self.call_focus = focus;
        self.remember_call_view();
        cx.notify();
    }

    pub fn set_call_hide_others(&mut self, hide: bool, cx: &mut Context<Self>) {
        self.call_hide_others = hide;
        self.remember_call_view();
        cx.notify();
    }

    /// Keeps the call layout for the next call.
    fn remember_call_view(&mut self) {
        // Full screen is the user's option, not where the window happens to be.
        let fullscreen = self.settings.call_view.fullscreen;
        let view = CallView { focus: self.call_focus, hide_others: self.call_hide_others, expanded: self.call_expanded, fullscreen };
        if view != self.settings.call_view {
            self.settings.call_view = view;
            view.save(&self.app_store);
        }
    }

    /// Once per call, when the peer's picture first shows: the layout of the last call.
    pub fn restore_call_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(call) = self.sess.as_mut().and_then(|s| s.call.as_mut()) else { return };
        if call.view_restored || call.remote.is_none() {
            return;
        }
        call.view_restored = true;
        let view = self.settings.call_view;
        (self.call_focus, self.call_hide_others) = (view.focus, view.hide_others);
        // Expanding goes full screen by itself when that option is on.
        if view.expanded {
            self.set_call_expanded(true, window, cx);
        }
    }

    pub fn set_call_volume(&mut self, mic: bool, v: f32, save: bool) {
        let slot = if mic { &mut self.settings.mic_volume } else { &mut self.settings.speaker_volume };
        *slot = v.clamp(0., 2.);
        crabber::audio::set_volumes(self.settings.mic_volume, self.settings.speaker_volume);
        if save {
            self.settings.save(&self.app_store);
        }
    }

    /// One of the scheme editor pickers changed (`ix` indexes `color_pickers`).
    pub fn set_custom_color(&mut self, ix: usize, color: Hsla, window: &mut Window, cx: &mut Context<Self>) {
        let r = Rgba::from(color);
        let v = (((r.r * 255.) as u32) << 16) | (((r.g * 255.) as u32) << 8) | (r.b * 255.) as u32;
        let mut cs = self.settings.custom.unwrap_or(crate::style::DEFAULT_BASE);
        let b = if ix >= 6 { &mut cs.dark } else { &mut cs.light };
        match ix % 6 {
            0 => b.accent = v,
            1 => b.panel = v,
            2 => b.chat = v,
            3 => b.bubble_in = v,
            4 => b.bubble_out = v,
            _ => b.text = v,
        }
        self.update_settings(window, cx, |st| st.custom = Some(cs));
    }

    /// Returns the scheme editor to the built-in colors.
    pub fn reset_custom_colors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let defaults = crate::style::DEFAULT_BASE;
        for (ix, v) in [defaults.light, defaults.dark].iter().flat_map(|b| [b.accent, b.panel, b.chat, b.bubble_in, b.bubble_out, b.text].into_iter()).enumerate() {
            self.color_pickers[ix].update(cx, |st, cx| st.set_value(rgb(v), window, cx));
        }
        self.update_settings(window, cx, |st| st.custom = None);
    }

    pub fn run_search(&mut self, cx: &mut Context<Self>) {
        let query = self.search.read(cx).value().trim().to_string();
        let all = self.search_all;
        self.search_results = match self.sess.as_ref() {
            Some(sess) if query.chars().count() >= 2 => {
                let scope = sess.selected.as_deref().filter(|_| !all);
                sess.store.search_in(scope, &query, 100)
            }
            _ => vec![],
        };
        cx.notify();
    }

    pub fn set_search_all(&mut self, all: bool, cx: &mut Context<Self>) {
        self.search_all = all;
        self.run_search(cx);
    }

    /// Esc, innermost first: viewer, dialog, search, open chat. Returns whether it did anything.
    pub fn handle_escape(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        if self.call_fullscreen {
            self.set_call_fullscreen(false, window, cx);
            return true;
        }
        if self.call_expanded {
            self.set_call_expanded(false, window, cx);
            return true;
        }
        if self.update_popup {
            self.show_update(false, cx);
            return true;
        }
        if self.msg_menu.take().is_some() || self.chat_menu.take().is_some() || self.emoji_picker.take().is_some() || self.viewer_menu.take().is_some() {
        } else if self.recording.take().is_some() {
            // Esc throws the recording away.
        } else if self.viewer.take().is_some() {
            // Back to whatever was under the viewer (e.g. the media panel).
        } else if self.modal.is_some() {
            self.close_modal(cx);
        } else if let Some(sess) = self.sess.as_mut().filter(|s| s.editing.is_some()) {
            sess.editing = None;
            self.restore_draft(window, cx);
        } else if let Some(sess) = self.sess.as_mut().filter(|s| s.replying.is_some()) {
            sess.replying = None;
        } else if !self.search.read(cx).value().is_empty() {
            self.search.update(cx, |s, cx| s.set_value("", window, cx));
            self.run_search(cx);
        } else if let Some(sess) = self.sess.as_mut().filter(|s| s.selected.is_some()) {
            sess.selected = None;
            sess.history.clear();
            sess.pending.clear();
            self.messages.reset(0);
            self.search_all = false;
        } else {
            return false;
        }
        self.root_focus.focus(window, cx);
        cx.notify();
        true
    }

    /// Opens a chat scrolled to a message and highlights it.
    pub fn open_message(&mut self, peer: String, msg_id: String, ts: i64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        let limit = (sess.store.count_since(&peer, ts) + 50).max(500);
        self.select_with(peer, limit, window, cx);
        let Some(sess) = self.sess.as_mut() else { return };
        if let Some(ix) = sess.history.iter().position(|m| m.msg_id == msg_id) {
            // Tail-follow would snap back to the newest message.
            self.messages.set_follow_mode(FollowMode::Normal);
            self.messages.scroll_to(ListOffset { item_ix: ix.saturating_sub(2), offset_in_item: px(0.) });
        }
        sess.flash = Some((msg_id, Instant::now()));
        cx.notify();
    }

    pub fn open_media(&mut self, peer: String, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        let mut items = sess.store.attachments(&peer);
        items.reverse();
        let links = sess.store.link_messages(&peer);
        let tab = if items.iter().any(|m| m.url.as_deref().is_some_and(is_image)) { MediaTab::Photos } else { MediaTab::Files };
        self.modal = Some(Modal::Media { peer, tab, items, links });
        cx.notify();
    }

    pub fn open_encryption(&mut self, peer: String, cx: &mut Context<Self>) {
        if let Some(sess) = &self.sess {
            sess.send(Cmd::E2eInfo { jid: peer.clone() });
            sess.send(Cmd::PgpInfo { jid: Some(peer.clone()) });
        }
        self.modal = Some(Modal::Encryption { peer });
        cx.notify();
    }

    pub fn open_settings(&mut self, cx: &mut Context<Self>) {
        if let Some(sess) = &self.sess {
            sess.send(Cmd::E2eInfo { jid: sess.me.clone() });
            sess.send(Cmd::PgpInfo { jid: None });
        }
        self.modal = Some(Modal::Settings);
        cx.notify();
    }

    /// Contact / group card; a contact's vCard is fetched afresh each time.
    pub fn open_profile(&mut self, peer: String, cx: &mut Context<Self>) {
        if let Some(sess) = &self.sess
            && sess.chat(&peer).is_none_or(|c| !c.is_room)
        {
            sess.send(Cmd::GetProfile { jid: peer.clone() });
        }
        self.modal = Some(Modal::Profile { peer });
        cx.notify();
    }

    /// Our vCard editor. It waits for the server's current vCard: another device may have changed it.
    pub fn open_profile_editor(&mut self, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.profiles.remove(&sess.me);
        sess.send(Cmd::GetProfile { jid: sess.me.clone() });
        self.modal = Some(Modal::EditProfile { loaded: false });
        cx.notify();
    }

    fn fill_profile_editor(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::EditProfile { loaded: false }) = self.modal else { return };
        let Some(p) = self.sess.as_ref().and_then(|s| s.profiles.get(&s.me)).cloned() else { return };
        for (input, value) in self.profile_inputs.iter().zip(&p) {
            input.update(cx, |s, cx| s.set_value(value.clone(), window, cx));
        }
        self.profile_about.update(cx, |s, cx| s.set_value(p[8].clone(), window, cx));
        self.modal = Some(Modal::EditProfile { loaded: true });
    }

    pub fn save_profile(&mut self, cx: &mut Context<Self>) {
        let Some(Modal::EditProfile { loaded: true }) = self.modal else { return };
        let mut p = xmpp::Profile::default();
        for (v, input) in p.iter_mut().zip(&self.profile_inputs) {
            *v = input.read(cx).value().trim().to_string();
        }
        p[8] = self.profile_about.read(cx).value().trim().to_string();
        if let Some(sess) = &self.sess {
            // XEP-0172: what others see us as, for contacts who have no name for us yet.
            let nick = if p[1].is_empty() { p[0].clone() } else { p[1].clone() };
            sess.send(Cmd::SetNick(nick));
            sess.send(Cmd::SetProfile(p));
        }
        self.modal = Some(Modal::Settings);
        cx.notify();
    }

    /// "auto" | "omemo2" | "omemo-legacy" | "plain" (| "pgp")
    pub fn set_chat_enc(&mut self, peer: &str, mode: &str, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        if let Some(c) = sess.chat_mut(peer) {
            c.enc = mode.to_string();
        }
        sess.save(peer);
        cx.notify();
    }

    pub fn pgp_cmd(&mut self, cmd: Cmd) {
        if let Some(sess) = &self.sess {
            sess.send(cmd);
        }
    }

    pub fn open_pgp_import(&mut self, jid: Option<String>, window: &mut Window, cx: &mut Context<Self>) {
        self.field3.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.focus(window, cx);
        });
        self.modal = Some(Modal::PgpImport { jid });
        cx.notify();
    }

    pub fn submit_pgp_import(&mut self, cx: &mut Context<Self>) {
        let armored = self.field3.read(cx).value().to_string();
        let Some(Modal::PgpImport { jid }) = self.modal.take() else { return };
        let Some(sess) = &self.sess else { return };
        match jid {
            Some(jid) => {
                sess.send(Cmd::PgpImportContact { jid: jid.clone(), armored });
                self.modal = Some(Modal::Encryption { peer: jid });
            }
            None => {
                sess.send(Cmd::PgpImportSecret { armored });
                self.modal = Some(Modal::Settings);
            }
        }
        cx.notify();
    }

    pub fn set_trust(&mut self, jid: String, device: u32, trusted: bool) {
        if let Some(sess) = &self.sess {
            sess.send(Cmd::E2eTrust { jid, device, trusted });
        }
    }

    pub fn set_media_tab(&mut self, new_tab: MediaTab, cx: &mut Context<Self>) {
        if let Some(Modal::Media { tab, .. }) = self.modal.as_mut() {
            *tab = new_tab;
            cx.notify();
        }
    }

    /// Moves the image viewer to the previous/next picture of the chat.
    pub fn viewer_step(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(Viewer::Image { url, gallery, .. }) = self.viewer.as_ref() else { return };
        let Some(ix) = gallery.iter().position(|u| u == url) else { return };
        let next = ix as isize + delta;
        if next < 0 || next as usize >= gallery.len() {
            return;
        }
        let (url, gallery) = (gallery[next as usize].clone(), gallery.clone());
        let Some(sess) = self.sess.as_ref() else { return };
        let path = sess.store.file_for(&url).unwrap_or_default();
        if !path.is_file() {
            self.request_download(&url);
        }
        self.viewer = Some(Viewer::Image { path, url, gallery });
        cx.notify();
    }

    fn on_events(&mut self, batch: Vec<Ev>, mut window: Option<&mut Window>, cx: &mut Context<Self>) {
        let (notify, notify_text) = (self.settings.notify, self.settings.notify_text);
        let Some(sess) = self.sess.as_mut() else { return };
        sess.store.begin();
        let mut notes = vec![];
        let mut failed_login = None;
        let mut call_log = vec![];
        let active = window.as_ref().is_some_and(|w| w.is_window_active());
        for ev in batch {
            match ev {
                Ev::Online { resumed, .. } => {
                    sess.online = true;
                    sess.ever_online = true;
                    sess.status = t!("status.online_title").into();
                    // A resumed session lost nothing; a new one starts from scratch.
                    if !resumed {
                        sess.presence.clear();
                        sess.members.clear();
                        let rooms = sess
                            .chats
                            .iter()
                            .filter(|c| c.is_room)
                            .map(|c| (c.peer.clone(), c.nick.clone(), sess.store.last_ts(&c.peer), sess.store.last_sid(&c.peer)))
                            .collect();
                        sess.send(Cmd::Sync { mam_after: sess.store.get("mam_last"), rooms });
                        if sess.show.is_some() {
                            sess.send(Cmd::SetShow(sess.show.clone()));
                        }
                    }
                }
                Ev::FastToken(token) => match token {
                    Some(t) => save_password(&fast_key(&sess.me), &encode_fast(&t)),
                    None => delete_password(&fast_key(&sess.me)),
                },
                Ev::LoginFailed(e) if !sess.ever_online => {
                    failed_login = Some(e);
                    break;
                }
                // Presence and rooms stay until we know the session is lost: a resumed one keeps them.
                // Before the first login a network error only keeps us connecting.
                Ev::Disconnected(e) | Ev::LoginFailed(e) => {
                    sess.online = false;
                    sess.status = t!("status.reconnecting", e = e).into();
                }
                Ev::Roster(contacts) => {
                    let jids: HashSet<String> = contacts.iter().map(|c| c.jid.clone()).collect();
                    for c in sess.chats.iter_mut().filter(|c| !c.is_room && c.in_roster && !jids.contains(&c.peer)) {
                        c.in_roster = false;
                        sess.store.save_chat(c);
                    }
                    for c in contacts {
                        apply_contact(sess, c);
                    }
                }
                Ev::RosterItem(c) => apply_contact(sess, c),
                Ev::Presence { jid, online } => {
                    if online {
                        sess.presence.insert(jid);
                    } else {
                        sess.presence.remove(&jid);
                    }
                }
                Ev::Nick { jid, nick } => sess.set_nick(jid, nick),
                Ev::SubscribeRequest { jid, nick } => {
                    if let Some(nick) = nick {
                        sess.set_nick(jid.clone(), nick);
                    }
                    // We asked for their presence already (we added them): approve automatically.
                    let ours = sess.chat(&jid).is_some_and(|c| c.in_roster && (c.subscription == "to" || c.subscription == "none"));
                    if ours {
                        sess.send(Cmd::Approve { jid });
                    } else if !sess.requests.contains(&jid) {
                        sess.requests.push(jid);
                    }
                }
                Ev::Message { peer, groupchat, mut msg, archive_id, live, sid, occupant, quote } => {
                    if let Some(id) = archive_id {
                        sess.store.set("mam_last", &id);
                    }
                    if let Some(r) = msg.reply_to.take() {
                        msg.reply_to = Some(sess.store.resolve(&peer, &r).unwrap_or(r));
                    }
                    let inserted = sess.store.insert_msg(&peer, &msg);
                    // Our own groupchat messages learn their stanza-id from the room's echo.
                    if let Some(sid) = &sid {
                        sess.store.set_sid(&peer, &msg.msg_id, sid);
                    }
                    if let Some(o) = &occupant {
                        sess.store.set_occupant(&peer, &msg.msg_id, &msg.sender, o);
                    }
                    if inserted && let Some(q) = &quote {
                        sess.store.set_reply_quote(&peer, &msg.msg_id, q);
                    }
                    if !inserted {
                        // Duplicate: MUC echo / carbon of something we sent confirms delivery.
                        if msg.outgoing && sess.store.set_status(&peer, &msg.msg_id, 1) {
                            update_history(sess, &peer, |m| {
                                if m.msg_id == msg.msg_id && m.status < 1 {
                                    m.status = 1;
                                }
                            });
                        }
                        continue;
                    }
                    let viewing = sess.selected.as_deref() == Some(&peer) && active;
                    // Already read on another device (XEP-0490)?
                    let read_ts = read_marker_ts(sess, &peer);
                    let seen = read_ts.is_some_and(|t| msg.ts <= t);
                    if notify && live && !msg.outgoing && !viewing && !seen {
                        let title = if groupchat { format!("{} — {}", sess.display_name(&peer), msg.sender) } else { sess.display_name(&peer) };
                        let body = match &msg.url {
                            Some(u) if is_image(u) => t!("media.photo").to_string(),
                            Some(u) if is_audio(u) => t!("media.voice").to_string(),
                            Some(_) => t!("media.file").to_string(),
                            None if notify_text => match me_action(&msg) {
                                Some(action) => format!("* {} {action}", if groupchat { msg.sender.clone() } else { sess.display_name(&peer) }),
                                None => msg.body.clone(),
                            },
                            None => t!("notify.new_message").to_string(),
                        };
                        desktop::notify(&peer, &title, &body, Some(&store::avatar_path(&sess.dir, &peer)));
                    }
                    let marker = sid.is_some() && sess.mds.get(&peer) == sid.as_ref();
                    // The marked message itself arrived: recount, earlier ones were counted as unread.
                    let recount = marker.then(|| sess.store.incoming_after(&peer, msg.ts));
                    let chat = sess.ensure_chat(&peer, groupchat);
                    if let Some(n) = recount {
                        chat.unread = n;
                    } else if !msg.outgoing && !viewing && !seen {
                        chat.unread += 1;
                    }
                    if chat.last.as_ref().is_none_or(|l| l.ts <= msg.ts) {
                        chat.last = Some(msg.clone());
                    }
                    if msg.outgoing && chat.unread > 0 && !groupchat {
                        chat.unread = 0; // we answered from another device
                    }
                    sess.save(&peer);
                    sess.typing.remove(&peer);
                    if sess.selected.as_deref() == Some(&peer) {
                        // Archive pages can be older than what is shown: insert in time order.
                        let pos = sess.history.iter().rposition(|m| m.ts <= msg.ts).map_or(0, |p| p + 1);
                        sess.history.insert(pos, msg);
                        self.messages.splice(pos..pos, 1);
                    }
                }
                Ev::Correct { peer, id, sender, body, occupant } => apply_correction(sess, &peer, &id, &sender, &body, occupant.as_deref()),
                Ev::Mds { peer, sid } => {
                    sess.mds.insert(peer.clone(), sid);
                    if let Some(ts) = read_marker_ts(sess, &peer) {
                        let n = sess.store.incoming_after(&peer, ts);
                        if let Some(c) = sess.chat_mut(&peer)
                            && c.unread != n
                        {
                            c.unread = n;
                            sess.save(&peer);
                        }
                    }
                }
                Ev::Blocklist(list) => sess.blocked = Some(list.into_iter().collect()),
                Ev::Blocked { jid, on } => {
                    let set = sess.blocked.get_or_insert_default();
                    match jid {
                        Some(j) if on => {
                            set.insert(j);
                        }
                        Some(j) => {
                            set.remove(&j);
                        }
                        None => set.clear(),
                    }
                }
                Ev::Reactions { peer, id, sender, emojis } => {
                    if let Some(msg_id) = sess.store.resolve(&peer, &id) {
                        sess.store.set_reactions(&peer, &msg_id, &sender, &emojis);
                        if sess.selected.as_deref() == Some(&peer) {
                            sess.reactions = sess.store.reactions(&peer);
                        }
                    }
                }
                Ev::Bookmarks(list) => {
                    // After the first sync a room missing on the server was left on another device.
                    let synced = sess.store.get("bookmarks_synced").is_some() && list.is_some();
                    let list = list.unwrap_or_default();
                    let remote: HashSet<String> = list.iter().map(|b| b.room.clone()).collect();
                    let missing: Vec<String> = sess.chats.iter().filter(|c| c.is_room && !remote.contains(&c.peer)).map(|c| c.peer.clone()).collect();
                    for room in missing {
                        if synced {
                            forget_room(sess, &mut self.messages, &room);
                        } else {
                            sess.publish_bookmark(&room);
                        }
                    }
                    for b in list {
                        add_bookmark(sess, b);
                    }
                    sess.store.set("bookmarks_synced", "1");
                }
                Ev::BookmarkAdded(b) => add_bookmark(sess, b),
                Ev::BookmarkRemoved { room } => {
                    if sess.chat(&room).is_some_and(|c| c.is_room) {
                        forget_room(sess, &mut self.messages, &room);
                    }
                }
                Ev::Receipt { peer, id } => {
                    if sess.store.set_status(&peer, &id, 1) {
                        update_history(sess, &peer, |m| {
                            if m.msg_id == id && m.status < 1 {
                                m.status = 1;
                            }
                        });
                    }
                }
                Ev::Displayed { peer, id, by_me } => {
                    if by_me {
                        if let Some(c) = sess.chat_mut(&peer) {
                            c.unread = 0;
                        }
                        sess.save(&peer);
                    } else {
                        sess.store.mark_read_until(&peer, &id);
                        let ts = sess.history.iter().find(|m| m.msg_id == id).map(|m| m.ts);
                        if let Some(ts) = ts {
                            update_history(sess, &peer, |m| {
                                if m.outgoing && m.ts <= ts && m.status >= 0 {
                                    m.status = 2;
                                }
                            });
                        }
                    }
                }
                Ev::Typing { peer, who, on } => {
                    if on {
                        sess.typing.insert(peer, (who, Instant::now()));
                    } else {
                        sess.typing.remove(&peer);
                    }
                }
                Ev::RoomJoined { room, occupants } => {
                    sess.ensure_chat(&room, true);
                    sess.occupants.insert(room, occupants);
                }
                Ev::RoomName { room, name } => {
                    sess.ensure_chat(&room, true).name = name;
                    sess.save(&room);
                }
                Ev::RoomError { room, error } => notes.push(t!("note.room_error", room = room, error = error)),
                Ev::Member { room, occupant, gone } => {
                    let list = sess.members.entry(room.clone()).or_default();
                    // Someone already in the room started a call there (not a rejoin, not us).
                    let started = occupant.call
                        && !gone
                        && list.get(&occupant.nick).is_some_and(|o| !o.call)
                        && !list.values().any(|o| o.call)
                        && occupant.jid.as_deref() != Some(sess.me.as_str());
                    if started && notify && sess.group_call.as_ref().is_none_or(|g| g.room != room) {
                        let body = t!("gcall.started", who = occupant.nick);
                        desktop::notify(&room, &sess.display_name(&room), &body, Some(&store::avatar_path(&sess.dir, &room)));
                    }
                    let list = sess.members.entry(room).or_default();
                    if gone {
                        list.remove(&occupant.nick);
                    } else {
                        list.insert(occupant.nick.clone(), occupant);
                    }
                }
                Ev::RoomRemoved { room, reason } => {
                    sess.members.remove(&room);
                    sess.occupants.remove(&room);
                    notes.push(format!("{}: {reason}", sess.display_name(&room)));
                }
                Ev::RoomLost { room } => {
                    if let Some(c) = sess.chat(&room) {
                        let nick = c.nick.clone();
                        sess.send(Cmd::Join { room: room.clone(), nick, since: sess.store.last_ts(&room), after: sess.store.last_sid(&room), create_name: None });
                    }
                }
                Ev::Retract { peer, id, sender, occupant } => {
                    if let Some(msg_id) = sess.store.resolve(&peer, &id) {
                        apply_retract(sess, &peer, &msg_id, sender.as_deref(), occupant.as_deref());
                    }
                }
                Ev::Invite { room, from } => {
                    if sess.chat(&room).is_none() {
                        let nick = sess.localpart();
                        sess.ensure_chat(&room, true);
                        sess.send(Cmd::Join { room: room.clone(), nick, since: None, after: None, create_name: None });
                        sess.publish_bookmark(&room);
                        notes.push(t!("note.invited", from = from, room = room));
                    }
                }
                Ev::Avatar { jid } => sess.load_avatar(&jid),
                Ev::Profile { jid, profile: Some(p) } => {
                    sess.profiles.insert(jid, p);
                }
                Ev::Profile { jid, profile: None } => {
                    // Without the current vCard, saving the editor would wipe what we could not show.
                    if jid == sess.me && matches!(self.modal, Some(Modal::EditProfile { loaded: false })) {
                        self.modal = Some(Modal::Settings);
                        notes.push(t!("err.profile_load").to_string());
                    }
                }
                Ev::Uploaded { peer, id, url } => {
                    sess.store.set_url(&peer, &id, &url);
                    if let Some(src) = sess.uploads.remove(&id) {
                        sess.store.set_file(&url, &src);
                    }
                    update_history(sess, &peer, |m| {
                        if m.msg_id == id {
                            m.url = Some(url.clone());
                            m.body = url.clone();
                        }
                    });
                }
                Ev::SendFailed { peer, id, error } => {
                    if !sess.store.set_failed(&peer, &id) {
                        continue;
                    }
                    update_history(sess, &peer, |m| {
                        if m.msg_id == id {
                            m.status = -1;
                        }
                    });
                    notes.push(t!("note.send_failed", error = error));
                }
                Ev::SentEncrypted { peer, id, enc } => {
                    sess.store.set_enc(&peer, &id, enc);
                    update_history(sess, &peer, |m| {
                        if m.msg_id == id {
                            m.enc = enc;
                        }
                    });
                }
                Ev::E2eDevices { jid, devices } => {
                    sess.e2e_devices.insert(jid, devices);
                }
                Ev::PgpOwn { fingerprint, public } => {
                    sess.pgp_own = fingerprint.zip(public);
                }
                Ev::PgpContact { jid, fingerprint, hint } => {
                    sess.pgp_contacts.insert(jid, (fingerprint, hint));
                }
                Ev::Downloaded { url } => {
                    sess.downloads.remove(&url);
                }
                Ev::DownloadFailed { url, error } => {
                    sess.downloads.remove(&url);
                    sess.failed.insert(url);
                    eprintln!("download failed: {error}");
                }
                Ev::Error(e) => notes.push(e),
                Ev::Call(CallEv::State { peer, state }) => {
                    let ended = matches!(state, CallState::Ended(_));
                    if let CallState::Ended(reason) = &state
                        && !reason.is_empty()
                    {
                        notes.push(t!("note.call_ended", reason = reason));
                    }
                    // Ringing in a minimized or tray-hidden window would go unseen: bring the window up.
                    if state == CallState::Incoming && sess.call.is_none() {
                        let _ = self.desktop_tx.unbounded_send(DesktopEvent::Show);
                    }
                    if ended {
                        call_log.extend(sess.call.take());
                    } else {
                        let call = sess.call.get_or_insert_with(|| CallUi::new(peer.clone(), state.clone()));
                        if state == CallState::Active && call.started.is_none() {
                            call.started = Some(Instant::now());
                        }
                        call.peer = peer;
                        call.state = state;
                    }
                }
                Ev::Call(CallEv::Media { video, sending }) => {
                    if let Some(c) = sess.call.as_mut() {
                        c.video = video;
                        c.sending = sending;
                    }
                }
                Ev::Call(CallEv::Notice(text)) => notes.push(text),
                Ev::Call(CallEv::Peer { muted, held, ringing }) => {
                    if let Some(c) = sess.call.as_mut() {
                        (c.peer_muted, c.peer_held, c.peer_ringing) = (muted, held, ringing);
                    }
                }
                Ev::Group(GroupEv::Joined { room }) => {
                    sess.group_call.get_or_insert_with(|| GroupCallUi::new(room));
                }
                Ev::Group(GroupEv::Ended { room, reason }) => {
                    if sess.group_call.as_ref().is_some_and(|g| g.room == room) {
                        sess.group_call = None;
                    }
                    if !reason.is_empty() {
                        notes.push(t!("note.call_ended", reason = reason));
                    }
                }
                Ev::Group(GroupEv::Peer { nick, jid, key, connected, muted }) => {
                    if let Some(g) = sess.group_call.as_mut() {
                        match g.peers.iter_mut().find(|p| p.nick == nick) {
                            Some(p) => (p.jid, p.key, p.connected, p.muted) = (jid, key, connected, muted),
                            None => g.peers.push(GroupPeerUi { nick, jid, key, connected, muted, speaking: false, loud: None }),
                        }
                    }
                }
                Ev::Group(GroupEv::PeerGone { nick }) => {
                    if let Some(g) = sess.group_call.as_mut() {
                        g.peers.retain(|p| p.nick != nick);
                    }
                }
            }
        }
        sess.store.commit();
        if let Some(e) = failed_login {
            self.sess = None;
            self.connecting = false;
            self.login_error = t!("login.failed", e = e).into();
            cx.notify();
            return;
        }
        sess.sort_chats();
        let connecting = !sess.ever_online;
        for c in call_log {
            (self.call_menu, self.call_focus, self.call_hide_others) = (None, None, false);
            self.log_call(c);
        }
        self.connecting = connecting;
        if let Some(window) = window.as_deref_mut() {
            self.fill_profile_editor(window, cx);
            for n in notes {
                window.push_notification(n, cx);
            }
            self.update_title(Some(window));
        } else {
            self.update_title(None);
        }
        self.mark_read_in(active, cx);
        cx.notify();
    }

    fn update_title(&mut self, window: Option<&mut Window>) {
        let unread: u32 = self.sess.as_ref().map_or(0, |s| s.chats.iter().map(|c| c.unread).sum());
        if let Some(tray) = self.tray.as_mut() {
            tray.set_unread(unread);
        }
        if let Some(window) = window {
            window.set_window_title(&if unread > 0 { format!("Crabber ({unread})") } else { "Crabber".to_string() });
        }
    }

    pub fn select(&mut self, peer: String, window: &mut Window, cx: &mut Context<Self>) {
        self.select_with(peer, 500, window, cx);
    }

    fn select_with(&mut self, peer: String, limit: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.history = sess.store.history(&peer, limit);
        sess.reactions = sess.store.reactions(&peer);
        sess.editing = None;
        sess.replying = None;
        self.messages.set_follow_mode(FollowMode::Tail);
        sess.selected = Some(peer);
        sess.typing_sent = None;
        self.messages.reset(sess.history.len());
        self.restore_draft(window, cx);
        self.compose.update(cx, |s, cx| s.focus(window, cx));
        self.mark_read_in(window.is_window_active(), cx);
        self.update_title(Some(window));
        self.run_search(cx);
        cx.notify();
    }

    fn mark_read(&mut self, cx: &mut Context<Self>) {
        self.mark_read_in(true, cx);
    }

    fn mark_read_in(&mut self, active: bool, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        if active {
            read_chat(sess, &peer);
            cx.notify();
        }
    }

    fn on_compose_change(&mut self, cx: &mut Context<Self>) {
        let text = self.compose.read(cx).value().to_string();
        let empty = text.trim().is_empty();
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        // The text of a message being edited is not a draft.
        if sess.editing.is_none() {
            sess.set_draft(&peer, if empty { String::new() } else { text });
        }
        if sess.chat(&peer).is_some_and(|c| c.is_room) {
            return;
        }
        match (empty, sess.typing_sent) {
            (false, None) => {
                sess.typing_sent = Some(Instant::now());
                sess.send(Cmd::Typing { to: peer, on: true });
            }
            (false, Some(t)) if t.elapsed().as_secs() > 10 => {
                sess.typing_sent = Some(Instant::now());
                sess.send(Cmd::Typing { to: peer, on: true });
            }
            (true, Some(_)) => {
                sess.typing_sent = None;
                sess.send(Cmd::Typing { to: peer, on: false });
            }
            _ => {}
        }
    }

    fn push_outgoing(&mut self, peer: &str, msg: Msg) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.store.insert_msg(peer, &msg);
        let chat = sess.ensure_chat(peer, false);
        chat.last = Some(msg.clone());
        sess.save(peer);
        if sess.selected.as_deref() == Some(peer) {
            sess.history.push(msg);
            let n = sess.history.len();
            self.messages.splice(n - 1..n - 1, 1);
        }
        sess.sort_chats();
    }

    pub fn send_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let body = self.compose.read(cx).value().trim_end().to_string();
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        let editing = sess.editing.take();
        let replying = sess.replying.take();
        for path in std::mem::take(&mut sess.pending) {
            self.send_file(&peer, path);
        }
        let edited = editing.is_some();
        match editing {
            Some(id) => self.send_correction(&peer, id, body),
            None if !body.trim().is_empty() => self.send_body(&peer, body, replying),
            None => {}
        }
        if let Some(sess) = self.sess.as_mut()
            && !edited
        {
            sess.set_draft(&peer, String::new());
        }
        self.restore_draft(window, cx);
        cx.notify();
    }

    fn send_body(&mut self, peer: &str, body: String, replying: Option<Msg>) {
        let Some(sess) = self.sess.as_mut() else { return };
        let peer = peer.to_string();
        let groupchat = sess.chat(&peer).is_some_and(|c| c.is_room);
        let sender = if groupchat { sess.chat(&peer).map(|c| c.nick.clone()).unwrap_or_default() } else { sess.me.clone() };
        let id = xmpp::new_id();
        sess.typing_sent = None;
        let enc = sess.chat(&peer).map(|c| c.enc.clone()).unwrap_or_default();
        let reply = replying.as_ref().map(|r| reply_for(sess, &peer, groupchat, r));
        sess.send(Cmd::Send { to: peer.clone(), id: id.clone(), body: body.clone(), groupchat, enc, reply });
        let reply_to = replying.map(|r| r.msg_id);
        self.push_outgoing(&peer, Msg { msg_id: id, sender, outgoing: true, body, url: None, ts: now_ms(), status: 0, enc: 0, edited: false, reply_to, retracted: false });
    }

    /// "Reply" from the message menu.
    pub fn start_reply(&mut self, m: &Msg, window: &mut Window, cx: &mut Context<Self>) {
        self.msg_menu = None;
        let Some(sess) = self.sess.as_mut() else { return };
        sess.replying = Some(m.clone());
        if sess.editing.take().is_some() {
            self.restore_draft(window, cx);
        }
        self.compose.update(cx, |s, cx| s.focus(window, cx));
        cx.notify();
    }

    pub fn cancel_reply(&mut self, cx: &mut Context<Self>) {
        if let Some(sess) = self.sess.as_mut() {
            sess.replying = None;
        }
        cx.notify();
    }

    /// After the confirmation dialog: delete for everyone (our message, or as a moderator).
    pub fn retract(&mut self, m: &Msg, moderate: bool, cx: &mut Context<Self>) {
        self.modal = None;
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        let groupchat = sess.chat(&peer).is_some_and(|c| c.is_room);
        let sid = sess.store.sid(&peer, &m.msg_id);
        if moderate {
            // The room's broadcast of the deletion updates us like everyone else.
            if let Some(sid) = sid {
                sess.send(Cmd::Moderate { room: peer, sid });
            }
        } else {
            let id = if groupchat { sid.unwrap_or_else(|| m.msg_id.clone()) } else { m.msg_id.clone() };
            sess.send(Cmd::Retract { to: peer.clone(), id, groupchat });
            apply_retract(sess, &peer, &m.msg_id, None, None);
        }
        cx.notify();
    }

    /// XEP-0045 role/affiliation change in the open group.
    pub fn muc_admin(&mut self, nick: Option<String>, jid: Option<String>, role: Option<&str>, affiliation: Option<&str>, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        let Some(Modal::Profile { peer }) = self.modal.as_ref() else { return };
        sess.send(Cmd::MucAdmin { room: peer.clone(), nick, jid, role: role.map(String::from), affiliation: affiliation.map(String::from) });
        cx.notify();
    }

    /// XEP-0191: (un)block a contact; `spam` also reports it (XEP-0377).
    pub fn block(&mut self, jid: String, block: bool, spam: bool, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.requests.retain(|j| *j != jid);
        let set = sess.blocked.get_or_insert_default();
        if block {
            set.insert(jid.clone());
        } else {
            set.remove(&jid);
        }
        sess.send(Cmd::Block { jid, block, spam });
        cx.notify();
    }

    fn send_correction(&mut self, peer: &str, id: String, body: String) {
        let Some(sess) = self.sess.as_mut() else { return };
        let unchanged = sess.history.iter().any(|m| m.msg_id == id && m.body == body);
        if body.trim().is_empty() || unchanged {
            return;
        }
        let groupchat = sess.chat(peer).is_some_and(|c| c.is_room);
        let enc = sess.chat(peer).map(|c| c.enc.clone()).unwrap_or_default();
        let sender = sess.my_sender(peer);
        // A corrected reply answers the same message: the new text needs its quote too.
        let replied = sess.store.msg(peer, &id).and_then(|m| m.reply_to).and_then(|r| sess.store.msg(peer, &r));
        let reply = replied.map(|r| reply_for(sess, peer, groupchat, &r));
        sess.send(Cmd::Correct { to: peer.to_string(), replace: id.clone(), body: body.clone(), groupchat, enc, reply });
        apply_correction(sess, peer, &id, &sender, &body, None);
    }

    /// "Edit" from the message menu: loads our text into the composer.
    pub fn start_edit(&mut self, m: &Msg, window: &mut Window, cx: &mut Context<Self>) {
        self.msg_menu = None;
        let Some(sess) = self.sess.as_mut() else { return };
        sess.editing = Some(m.msg_id.clone());
        sess.replying = None;
        let body = m.body.clone();
        self.compose.update(cx, |s, cx| {
            s.set_value(body, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    pub fn cancel_edit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sess) = self.sess.as_mut() {
            sess.editing = None;
        }
        self.restore_draft(window, cx);
        cx.notify();
    }

    /// The open chat's draft into the composer: on opening it and after editing a message.
    fn restore_draft(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let draft = self.sess.as_ref().and_then(|s| Some(s.draft(s.selected.as_ref()?))).unwrap_or_default();
        self.compose.update(cx, |s, cx| s.set_value(draft, window, cx));
    }

    /// Adds or removes our `emoji` on a message of the open chat (XEP-0444).
    pub fn toggle_reaction(&mut self, msg_id: &str, emoji: &str, cx: &mut Context<Self>) {
        self.msg_menu = None;
        self.emoji_picker = None;
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        let me = sess.my_sender(&peer);
        let mut mine: Vec<String> = sess.reactions.get(msg_id).into_iter().flatten().filter(|(s, _)| *s == me).map(|(_, e)| e.clone()).collect();
        if let Some(ix) = mine.iter().position(|e| e == emoji) {
            mine.remove(ix);
        } else {
            mine.push(emoji.to_string());
        }
        let groupchat = sess.chat(&peer).is_some_and(|c| c.is_room);
        // Groups address messages by the room's stanza-id.
        let id = if groupchat { sess.store.sid(&peer, msg_id).unwrap_or_else(|| msg_id.to_string()) } else { msg_id.to_string() };
        sess.send(Cmd::React { to: peer.clone(), id, emojis: mine.clone(), groupchat });
        sess.store.set_reactions(&peer, msg_id, &me, &mine);
        sess.reactions = sess.store.reactions(&peer);
        cx.notify();
    }

    fn on_desktop(&mut self, ev: DesktopEvent, window: &mut Window, cx: &mut Context<Self>) {
        match ev {
            DesktopEvent::Show => desktop::show_window(window),
            DesktopEvent::Toggle => desktop::toggle_window(window),
            DesktopEvent::Quit => cx.quit(),
            DesktopEvent::Open(peer) => {
                desktop::show_window(window);
                if self.sess.as_ref().is_some_and(|s| s.chat(&peer).is_some()) {
                    self.select(peer, window, cx);
                }
            }
            DesktopEvent::Reply(peer, text) => {
                self.send_body(&peer, text.trim().to_string(), None);
                if let Some(sess) = self.sess.as_mut() {
                    read_chat(sess, &peer);
                }
                self.update_title(Some(window));
                cx.notify();
            }
        }
    }

    /// Adds files to the "about to send" panel.
    pub fn add_pending(&mut self, paths: impl IntoIterator<Item = PathBuf>, cx: &mut Context<Self>) {
        if let Some(sess) = self.sess.as_mut().filter(|s| s.selected.is_some()) {
            for p in paths.into_iter().filter(|p| p.is_file()) {
                if !sess.pending.contains(&p) {
                    sess.pending.push(p);
                }
            }
            cx.notify();
        }
    }

    /// Ctrl+V in the composer: a clipboard image or copied files become attachments.
    /// Returns false when there are none, so the text paste goes on.
    pub fn paste_attachments(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(item) = cx.read_from_clipboard() else { return false };
        let mut paths: Vec<PathBuf> = item.entries().iter().filter_map(|e| if let ClipboardEntry::ExternalPaths(p) = e { Some(p.0.iter().cloned()) } else { None }).flatten().collect();
        // Linux file managers leave only the paths as text (no uri-list support in GPUI).
        if paths.is_empty() {
            paths = item.text().and_then(|t| clipboard_text_paths(&t)).unwrap_or_default();
        }
        // Apps that copy a file may also put its picture on the clipboard: the file alone is enough.
        if paths.is_empty() {
            paths.extend(item.entries().iter().filter_map(|e| if let ClipboardEntry::Image(img) = e { save_pasted(img) } else { None }));
        }
        if paths.is_empty() {
            return false;
        }
        self.add_pending(paths, cx);
        true
    }

    pub fn remove_pending(&mut self, ix: usize, cx: &mut Context<Self>) {
        if let Some(sess) = self.sess.as_mut()
            && ix < sess.pending.len()
        {
            sess.pending.remove(ix);
            cx.notify();
        }
    }

    pub fn attach(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: true, prompt: None });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else { return };
            let _ = this.update(cx, |app, cx| app.add_pending(paths, cx));
        })
        .detach();
    }

    fn send_file(&mut self, peer: &str, path: PathBuf) {
        let Some(sess) = self.sess.as_ref() else { return };
        let peer = peer.to_string();
        let groupchat = sess.chat(&peer).is_some_and(|c| c.is_room);
        let sender = if groupchat { sess.chat(&peer).map(|c| c.nick.clone()).unwrap_or_default() } else { sess.me.clone() };
        let id = xmpp::new_id();
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or(t!("media.file_fallback")).to_string();
        let Some(sess) = self.sess.as_mut() else { return };
        sess.uploads.insert(id.clone(), path.clone());
        let enc = sess.chat(&peer).map(|c| c.enc.clone()).unwrap_or_default();
        sess.send(Cmd::Upload { to: peer.clone(), id: id.clone(), path, groupchat, enc });
        self.push_outgoing(&peer, Msg { msg_id: id, sender, outgoing: true, body: t!("upload.sending", name = name), url: None, ts: now_ms(), status: 0, enc: 0, edited: false, reply_to: None, retracted: false });
    }

    /// Mic button: starts a voice message.
    pub fn start_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.sess.as_ref().is_some_and(|s| s.call.is_some()) {
            return window.push_notification(t!("voice.mic_busy"), cx);
        }
        self.player = None; // don't record our own speaker
        match crabber::voice::Recorder::start() {
            Ok(r) => {
                self.recording = Some((r, Instant::now()));
                self.animate(cx);
            }
            Err(e) => window.push_notification(t!("voice.mic_failed", e = e), cx),
        }
        cx.notify();
    }

    pub fn cancel_recording(&mut self, cx: &mut Context<Self>) {
        self.recording = None;
        cx.notify();
    }

    /// Encodes the recording to Ogg Opus off the UI thread and sends it like a file.
    pub fn finish_recording(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some((rec, _)) = self.recording.take() else { return };
        let Some(sess) = self.sess.as_ref() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        let dir = sess.dir.join("voice");
        let pcm = rec.finish();
        cx.notify();
        if pcm.len() < 8000 {
            return; // under half a second: a misclick
        }
        // Exact zeros: a hardware mute or a dead input, not a quiet room (that still has noise).
        if pcm.iter().all(|s| *s == 0) {
            return window.push_notification(t!("voice.silence"), cx);
        }
        let task = cx.background_executor().spawn(async move {
            let bytes = crabber::voice::encode(&pcm)?;
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let path = dir.join(format!("voice-{}.oga", chrono::Local::now().format("%Y%m%d-%H%M%S")));
            std::fs::write(&path, bytes).map_err(|e| e.to_string())?;
            Ok::<_, String>(path)
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            let _ = this.update_in(cx, |app, window, cx| match res {
                Ok(path) => {
                    app.send_file(&peer, path);
                    cx.notify();
                }
                Err(e) => window.push_notification(t!("voice.save_failed", e = e), cx),
            });
        })
        .detach();
    }

    /// Play/pause button of a voice message.
    pub fn toggle_play(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.player.take().is_some_and(|(u, _)| u == url) {
            cx.notify();
            return;
        }
        let Some(sess) = self.sess.as_ref() else { return };
        let Some(path) = sess.store.file_for(&url).filter(|p| p.is_file()) else {
            if let Some(sess) = self.sess.as_mut() {
                sess.failed.remove(&url);
            }
            self.request_download(&url);
            cx.notify();
            return;
        };
        let task = cx.background_executor().spawn(async move { std::fs::read(&path).map_err(|e| e.to_string()).and_then(|b| crabber::voice::decode(&b)) });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await.and_then(crabber::voice::Player::start);
            let _ = this.update_in(cx, |app, window, cx| match res {
                Ok(player) => {
                    app.player = Some((url, player));
                    app.animate(cx);
                    cx.notify();
                }
                Err(e) => window.push_notification(t!("play.failed", e = e), cx),
            });
        })
        .detach();
    }

    /// Redraws every 100 ms while something moves (playback progress, recording timer).
    fn animate(&mut self, cx: &mut Context<Self>) {
        if std::mem::replace(&mut self.animating, true) {
            return;
        }
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(100)).await;
                let go = this.update(cx, |app, cx| {
                    if app.player.as_ref().is_some_and(|(_, p)| p.finished()) {
                        app.player = None;
                    }
                    cx.notify();
                    let go = app.player.is_some() || app.recording.is_some();
                    app.animating = go;
                    go
                });
                if !matches!(go, Ok(true)) {
                    break;
                }
            }
        })
        .detach();
    }

    /// Smile button in the composer: the picked emoji goes in at the cursor.
    pub fn insert_emoji(&mut self, emoji: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.emoji_picker = None;
        let emoji = emoji.to_string();
        self.compose.update(cx, |s, cx| {
            s.insert(emoji, window, cx);
            s.focus(window, cx);
        });
        cx.notify();
    }

    /// Puts a picture on the clipboard (message menu and viewer menu).
    pub fn copy_image(&mut self, path: &std::path::Path, cx: &mut Context<Self>) {
        self.msg_menu = None;
        self.viewer_menu = None;
        if let Ok(bytes) = std::fs::read(path)
            && let Some(format) = image_format(&bytes)
        {
            cx.write_to_clipboard(ClipboardItem::new_image(&Image::from_bytes(format, bytes)));
        }
        cx.notify();
    }

    /// Picks a picture and opens it for cropping.
    pub fn change_avatar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settings = matches!(self.modal, Some(Modal::Settings));
        let paths = cx.prompt_for_paths(PathPromptOptions { files: true, directories: false, multiple: false, prompt: Some(t!("avatar.prompt").into()) });
        cx.spawn_in(window, async move |this, cx| {
            let path = match paths.await {
                Ok(Ok(Some(mut paths))) => paths.pop(),
                // Linux without xdg-desktop-portal: no dialog at all, so say why.
                Ok(Err(e)) => {
                    let _ = this.update_in(cx, |_, window, cx| window.push_notification(t!("err.avatar_failed", e = e), cx));
                    return;
                }
                _ => None,
            };
            let Some(path) = path else { return };
            let opened = cx.background_spawn(async move { open_picture(&path) }).await;
            let _ = this.update_in(cx, |app, window, cx| match opened {
                Ok((pic, shown)) => {
                    let side = pic.width().min(pic.height()) as f32;
                    let crop = ((pic.width() as f32 - side) / 2., (pic.height() as f32 - side) / 2., side);
                    app.modal = Some(Modal::CropAvatar { pic: Arc::new(pic), shown, crop, drag: None, settings });
                    cx.notify();
                }
                Err(e) => window.push_notification(t!("err.avatar_failed", e = e), cx),
            });
        })
        .detach();
    }

    /// Starts moving the avatar crop.
    pub fn crop_grab(&mut self, pos: Point<Pixels>, cx: &mut Context<Self>) {
        if let Some(Modal::CropAvatar { crop, drag, .. }) = self.modal.as_mut() {
            *drag = Some((pos, crop.0, crop.1));
            cx.notify();
        }
    }

    /// Moves the avatar crop after the mouse; `shown`: the picture's size on screen.
    pub fn crop_drag(&mut self, pos: Point<Pixels>, shown: Size<Pixels>, cx: &mut Context<Self>) {
        let Some(Modal::CropAvatar { pic, crop, drag: Some((from, x0, y0)), .. }) = self.modal.as_mut() else { return };
        let (w, h) = (pic.width() as f32, pic.height() as f32);
        crop.0 = (*x0 + (pos.x - from.x) / shown.width * w).clamp(0., w - crop.2);
        crop.1 = (*y0 + (pos.y - from.y) / shown.height * h).clamp(0., h - crop.2);
        cx.notify();
    }

    pub fn crop_release(&mut self, cx: &mut Context<Self>) {
        if let Some(Modal::CropAvatar { drag: drag @ Some(_), .. }) = self.modal.as_mut() {
            *drag = None;
            cx.notify();
        }
    }

    /// Zooms the avatar crop in (`lines` > 0) or out, around its centre; a wheel notch (3 lines) by about a tenth.
    pub fn crop_zoom(&mut self, lines: f32, cx: &mut Context<Self>) {
        let Some(Modal::CropAvatar { pic, crop, .. }) = self.modal.as_mut() else { return };
        let (w, h) = (pic.width() as f32, pic.height() as f32);
        let max = w.min(h);
        let side = (crop.2 * 0.965f32.powf(lines)).clamp(max.min(64.), max);
        let (mid_x, mid_y) = (crop.0 + crop.2 / 2., crop.1 + crop.2 / 2.);
        *crop = ((mid_x - side / 2.).clamp(0., w - side), (mid_y - side / 2.).clamp(0., h - side), side);
        cx.notify();
    }

    /// Compresses the cropped square and sends it out as our avatar.
    pub fn save_avatar(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Modal::CropAvatar { pic, crop, .. }) = &self.modal else { return };
        let (pic, crop) = (pic.clone(), *crop);
        self.close_modal(cx);
        cx.spawn_in(window, async move |this, cx| {
            let out = cx.background_spawn(async move { avatar_bytes(&pic, crop) }).await;
            let _ = this.update_in(cx, |app, window, cx| match out {
                Ok((data, mime)) => {
                    if let Some(sess) = &app.sess {
                        sess.send(Cmd::SetAvatar { data, mime });
                    }
                }
                Err(e) => window.push_notification(t!("err.avatar_failed", e = e), cx),
            });
        })
        .detach();
    }

    /// Starts a download once; the view re-checks the file on the next render.
    pub fn request_download(&mut self, url: &str) {
        let Some(sess) = self.sess.as_mut() else { return };
        if !sess.failed.contains(url) && sess.downloads.insert(url.to_string()) {
            let path = sess.store.reserve_file(&store::downloads_dir(), url);
            sess.send(Cmd::Download { url: url.to_string(), path });
        }
    }

    pub fn open_attachment(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        if let Some(path) = sess.store.file_for(&url).filter(|p| p.is_file()) {
            // Files from other people are previewed or shown in Explorer, never launched (could be an .exe).
            if is_image(&url) {
                let peer = sess.selected.clone().unwrap_or_default();
                let gallery = sess.store.attachments(&peer).into_iter().filter_map(|m| m.url).filter(|u| is_image(u)).collect();
                self.viewer = Some(Viewer::Image { path, url, gallery });
            } else if is_video(&url) && crabber::video::available() {
                self.open_video(path, window, cx);
                return;
            } else if is_text(&url) {
                let bytes = std::fs::read(&path).unwrap_or_default();
                let text = String::from_utf8_lossy(&bytes[..bytes.len().min(512 * 1024)]).into_owned();
                self.viewer = Some(Viewer::Text { name: file_name(&url), path, text });
            } else {
                cx.reveal_path(&path);
                return;
            }
            self.viewer_focus.focus(window, cx);
            cx.notify();
        } else {
            if let Some(sess) = self.sess.as_mut() {
                sess.failed.remove(&url);
            }
            self.request_download(&url);
        }
    }

    /// Thumbnail for a chat bubble; starts making it on first ask.
    pub fn video_thumb(&mut self, video: &Path, cx: &mut Context<Self>) -> Option<PathBuf> {
        if let Some(t) = self.thumbs.get(video) {
            return t.clone();
        }
        let thumb = thumb_path(video);
        if thumb.is_file() {
            self.thumbs.insert(video.to_path_buf(), Some(thumb.clone()));
            return Some(thumb);
        }
        self.thumbs.insert(video.to_path_buf(), None);
        let src = video.to_path_buf();
        let task = cx.background_executor().spawn({
            let (src, thumb) = (src.clone(), thumb.clone());
            async move { crabber::video::thumbnail(&src, &thumb) }
        });
        cx.spawn(async move |this, cx| {
            if task.await.is_ok() {
                let _ = this.update(cx, |app, cx| {
                    app.thumbs.insert(src, Some(thumb));
                    cx.notify();
                });
            }
        })
        .detach();
        None
    }

    fn open_video(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let thumb = thumb_path(&path);
        let task = cx.background_executor().spawn({
            let (path, thumb) = (path.clone(), thumb.clone());
            async move {
                if !thumb.is_file() {
                    crabber::video::thumbnail(&path, &thumb)?;
                }
                let size = image::image_dimensions(&thumb).map_err(|e| e.to_string())?;
                Ok::<_, String>((crabber::video::probe(&path)?, size))
            }
        });
        cx.spawn_in(window, async move |this, cx| {
            let res = task.await;
            let _ = this.update_in(cx, |app, window, cx| match res {
                Ok((info, size)) => {
                    let alive = Rc::new(());
                    let ticker = Rc::downgrade(&alive);
                    app.viewer = Some(Viewer::Video { path, thumb, size, duration: info.duration, has_audio: info.has_audio, play: None, frame: None, _alive: alive });
                    app.video_seek(0., window, cx);
                    app.viewer_focus.focus(window, cx);
                    app.video_ticker(ticker, window, cx);
                }
                Err(e) => window.push_notification(t!("video.open_failed", e = e), cx),
            });
        })
        .detach();
    }

    /// Restarts playback at `to` seconds, keeping the pause state.
    pub fn video_seek(&mut self, to: f64, window: &mut Window, cx: &mut Context<Self>) {
        let volume = self.effective_volume();
        let Some(Viewer::Video { path, size, duration, has_audio, play, .. }) = self.viewer.as_mut() else { return };
        let paused = play.as_ref().is_some_and(|p| p.paused());
        // Stop the old ffmpeg before starting the new one.
        *play = None;
        match crabber::video::Playback::start(path, *size, to.clamp(0., (*duration - 0.1).max(0.)), *has_audio, volume) {
            Ok(mut p) => {
                if paused {
                    p.toggle_pause();
                }
                *play = Some(p);
            }
            Err(e) => window.push_notification(t!("play.failed", e = e), cx),
        }
        cx.notify();
    }

    fn effective_volume(&self) -> f32 {
        if self.video_muted { 0. } else { self.video_volume }
    }

    pub fn video_set_volume(&mut self, volume: f32, muted: bool, cx: &mut Context<Self>) {
        self.video_volume = volume.clamp(0., 1.);
        self.video_muted = muted;
        let v = self.effective_volume();
        if let Some(Viewer::Video { play: Some(p), .. }) = self.viewer.as_ref() {
            p.set_volume(v);
        }
        cx.notify();
    }

    /// Seeks by `delta` seconds from the current position.
    pub fn video_nudge(&mut self, delta: f64, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Viewer::Video { play, duration, .. }) = self.viewer.as_ref() else { return };
        let pos = play.as_ref().map_or(*duration, |p| p.position());
        self.video_seek(pos + delta, window, cx);
    }

    /// Play/pause; after the end, plays again from the start.
    pub fn video_toggle(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Viewer::Video { play, .. }) = self.viewer.as_mut() else { return };
        match play {
            Some(p) => p.toggle_pause(),
            None => return self.video_seek(0., window, cx),
        }
        cx.notify();
    }

    /// Shows due frames until the viewer goes away, then frees the last one from the GPU atlas.
    fn video_ticker(&mut self, alive: std::rc::Weak<()>, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async move |this, cx| {
            let mut shown: Option<Arc<RenderImage>> = None;
            loop {
                cx.background_executor().timer(std::time::Duration::from_millis(15)).await;
                let go = this.update_in(cx, |app, window, cx| {
                    if alive.upgrade().is_none() {
                        return false;
                    }
                    let Some(Viewer::Video { size: (w, h), play, frame, .. }) = app.viewer.as_mut() else { return false };
                    let Some(p) = play.as_mut() else { return true };
                    let mut changed = !p.paused();
                    if let Some(buf) = p.frame().and_then(|b| image::RgbaImage::from_raw(*w, *h, b)) {
                        let img = Arc::new(RenderImage::new(vec![image::Frame::new(buf)]));
                        *frame = Some(img.clone());
                        if let Some(old) = shown.replace(img) {
                            cx.drop_image(old, Some(window));
                        }
                        changed = true;
                    }
                    if p.ended() {
                        *play = None;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                    true
                });
                if !matches!(go, Ok(true)) {
                    if let Some(old) = shown {
                        let _ = cx.update(|window, cx| cx.drop_image(old, Some(window)));
                    }
                    break;
                }
            }
        })
        .detach();
    }

    /// "Save as": copies the downloaded file, or downloads straight to the chosen path.
    pub fn save_attachment_as(&mut self, url: String, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        let src = sess.store.file_for(&url).filter(|p| p.is_file());
        let dir = dirs::download_dir().unwrap_or_else(store::data_dir);
        let dest = cx.prompt_for_new_path(&dir, Some(&file_name(&url)));
        cx.spawn_in(window, async move |this, cx| {
            let dest = match dest.await {
                Ok(Ok(Some(dest))) => dest,
                // Linux without xdg-desktop-portal: no dialog at all, so say why.
                Ok(Err(e)) => {
                    let _ = this.update_in(cx, |_, window, cx| window.push_notification(t!("save.dialog_failed", e = e), cx));
                    return;
                }
                _ => return,
            };
            let _ = this.update_in(cx, |app, window, cx| match src {
                Some(src) => {
                    if let Err(e) = std::fs::copy(&src, &dest) {
                        window.push_notification(t!("save.failed", e = e), cx);
                    }
                }
                None => {
                    if let Some(sess) = app.sess.as_mut() {
                        sess.failed.remove(&url);
                        sess.send(Cmd::Download { url, path: dest });
                    }
                }
            });
        })
        .detach();
    }

    pub fn cycle_show(&mut self, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.show = match sess.show {
            None => Some(Show::Away),
            Some(Show::Away) => Some(Show::Dnd),
            _ => None,
        };
        sess.send(Cmd::SetShow(sess.show.clone()));
        cx.notify();
    }

    pub fn answer_request(&mut self, jid: String, accept: bool, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.requests.retain(|j| *j != jid);
        if accept {
            sess.send(Cmd::Approve { jid: jid.clone() });
            sess.send(Cmd::AddContact { jid, name: String::new() });
        } else {
            sess.send(Cmd::Deny { jid });
        }
        cx.notify();
    }

    pub fn open_modal(&mut self, modal: Modal, window: &mut Window, cx: &mut Context<Self>) {
        let (p1, p2) = match &modal {
            Modal::AddContact => (t!("modal.contact_addr"), t!("modal.contact_name")),
            Modal::NewGroup => ("", t!("modal.group_name")),
            Modal::JoinGroup => ("", t!("modal.group_addr")),
            _ => ("", ""),
        };
        self.field1.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_placeholder(p1, window, cx);
        });
        self.field2.update(cx, |s, cx| {
            s.set_value("", window, cx);
            s.set_placeholder(p2, window, cx);
        });
        let focus = if matches!(modal, Modal::AddContact) { &self.field1 } else { &self.field2 };
        focus.update(cx, |s, cx| s.focus(window, cx));
        self.modal = Some(modal);
        cx.notify();
    }

    pub fn close_modal(&mut self, cx: &mut Context<Self>) {
        self.modal = match self.modal.take() {
            // Its picture leaves the GPU once no window is being drawn; the settings it came from return.
            Some(Modal::CropAvatar { shown, settings, .. }) => {
                cx.defer(move |cx| cx.drop_image(shown, None));
                settings.then_some(Modal::Settings)
            }
            _ => None,
        };
        cx.notify();
    }

    pub fn submit_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let v1 = self.field1.read(cx).value().trim().to_string();
        let v2 = self.field2.read(cx).value().trim().to_string();
        let Some(sess) = self.sess.as_mut() else { return };
        match self.modal.take() {
            Some(Modal::AddContact) => {
                if BareJid::from_str(&v1).is_err() || !v1.contains('@') {
                    window.push_notification(t!("modal.bad_contact"), cx);
                    self.modal = Some(Modal::AddContact);
                    return;
                }
                sess.send(Cmd::AddContact { jid: v1.clone(), name: v2.clone() });
                let chat = sess.ensure_chat(&v1, false);
                chat.name = v2;
                chat.in_roster = true;
                sess.save(&v1);
                self.select(v1, window, cx);
            }
            Some(Modal::NewGroup) => {
                if v2.is_empty() {
                    self.modal = Some(Modal::NewGroup);
                    return;
                }
                let slug: String = v2.to_lowercase().chars().filter(|c| c.is_ascii_alphanumeric()).take(20).collect();
                let id = xmpp::new_id();
                // shortcut: assumes the MUC service is conference.<domain> (ejabberd default); disco#items would find it on any server.
                let room = format!("{}{}@conference.{}", slug, &id[id.len() - 6..], sess.domain());
                let nick = sess.localpart();
                let chat = sess.ensure_chat(&room, true);
                chat.name = v2.clone();
                sess.save(&room);
                sess.send(Cmd::Join { room: room.clone(), nick, since: None, after: None, create_name: Some(v2) });
                sess.publish_bookmark(&room);
                self.select(room, window, cx);
            }
            Some(Modal::JoinGroup) => {
                if BareJid::from_str(&v2).is_err() || !v2.contains('@') {
                    window.push_notification(t!("modal.bad_group"), cx);
                    self.modal = Some(Modal::JoinGroup);
                    return;
                }
                let nick = sess.localpart();
                sess.ensure_chat(&v2, true);
                sess.save(&v2);
                sess.send(Cmd::Join { room: v2.clone(), nick, since: sess.store.last_ts(&v2), after: sess.store.last_sid(&v2), create_name: None });
                sess.publish_bookmark(&v2);
                self.select(v2, window, cx);
            }
            other => self.modal = other,
        }
        cx.notify();
    }

    pub fn invite(&mut self, room: String, jid: String, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(sess) = &self.sess {
            sess.send(Cmd::Invite { room, jid: jid.clone() });
            window.push_notification(t!("modal.invite_sent", jid = jid), cx);
        }
        self.close_modal(cx);
    }

    /// "Delete for me": gone from this device only.
    pub fn delete_message(&mut self, msg_id: &str, cx: &mut Context<Self>) {
        self.msg_menu = None;
        let Some(sess) = self.sess.as_mut() else { return };
        let Some(peer) = sess.selected.clone() else { return };
        sess.store.delete_msg(&peer, msg_id);
        if let Some(ix) = sess.history.iter().position(|m| m.msg_id == msg_id) {
            sess.history.remove(ix);
            self.messages.splice(ix..ix + 1, 0);
        }
        let last = sess.store.last_msg(&peer);
        if let Some(c) = sess.chat_mut(&peer) {
            c.last = last;
        }
        cx.notify();
    }

    /// Full-window view of a contact's avatar.
    pub fn open_avatar(&mut self, peer: &str, window: &mut Window, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_ref() else { return };
        let path = store::avatar_path(&sess.dir, peer);
        if path.is_file() {
            self.viewer = Some(Viewer::Image { path, url: peer.to_string(), gallery: vec![] });
            self.viewer_focus.focus(window, cx);
            cx.notify();
        }
    }

    pub fn delete_chat(&mut self, peer: String, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        let is_room = sess.chat(&peer).is_some_and(|c| c.is_room);
        if is_room {
            sess.send(Cmd::Leave { room: peer.clone() });
        } else {
            sess.send(Cmd::RemoveContact { jid: peer.clone() });
        }
        sess.store.delete_chat(&peer);
        sess.chats.retain(|c| c.peer != peer);
        if sess.pinned.contains(&peer) {
            sess.pinned.retain(|p| *p != peer);
            sess.save_pinned();
        }
        if sess.selected.as_deref() == Some(&peer) {
            sess.selected = None;
            sess.history.clear();
            self.messages.reset(0);
        }
        self.modal = None;
        cx.notify();
    }

    /// Deletes every message of a chat on this device; the chat stays in the list.
    pub fn clear_chat(&mut self, peer: String, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        sess.store.clear_chat(&peer);
        if let Some(c) = sess.chat_mut(&peer) {
            c.last = None;
            c.unread = 0;
        }
        sess.save(&peer);
        sess.sort_chats();
        if sess.selected.as_deref() == Some(&peer) {
            sess.history.clear();
            sess.reactions.clear();
            self.messages.reset(0);
        }
        self.modal = None;
        cx.notify();
    }

    /// Pins a chat on top of the pinned ones, or unpins it.
    pub fn pin_chat(&mut self, peer: String, pin: bool, cx: &mut Context<Self>) {
        self.chat_menu = None;
        let Some(sess) = self.sess.as_mut() else { return };
        sess.pinned.retain(|p| *p != peer);
        if pin {
            sess.pinned.insert(0, peer);
        }
        sess.save_pinned();
        sess.sort_chats();
        cx.notify();
    }

    /// A pinned chat dragged onto another pinned one takes its place.
    pub fn move_pin(&mut self, peer: &str, onto: &str, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        let pos = |p: &str| sess.pinned.iter().position(|x| x == p);
        let (Some(from), Some(to)) = (pos(peer), pos(onto)) else { return };
        if from == to {
            return;
        }
        let moved = sess.pinned.remove(from);
        sess.pinned.insert(to, moved);
        sess.save_pinned();
        sess.sort_chats();
        cx.notify();
    }

    pub fn call(&mut self, cmd: CallCmd, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        let mut ended = None;
        match &cmd {
            CallCmd::Start { to, video } => {
                if sess.call.is_some() {
                    return;
                }
                let mut c = CallUi::new(to.clone(), CallState::Outgoing);
                c.video = *video;
                sess.call = Some(c);
            }
            CallCmd::Video(src) => {
                if let Some(c) = sess.call.as_mut() {
                    c.sending = *src;
                }
            }
            CallCmd::Mute(m) => {
                if let Some(c) = sess.call.as_mut() {
                    c.muted = *m;
                }
            }
            CallCmd::Hangup => ended = sess.call.take(),
            CallCmd::Accept { .. } => {
                if let Some(c) = sess.call.as_mut() {
                    c.state = CallState::Connecting;
                }
            }
            CallCmd::Deafen(d) => {
                if let Some(c) = sess.call.as_mut() {
                    c.deafened = *d;
                }
            }
            CallCmd::Devices | CallCmd::ScreenQuality | CallCmd::ShareAudio(_) => {}
        }
        sess.send(Cmd::Call(cmd));
        if let Some(c) = ended {
            (self.call_menu, self.call_focus, self.call_hide_others) = (None, None, false);
            self.log_call(c);
        }
        cx.notify();
    }

    /// Group call in a room: join (or start) it, leave it, and our microphone and sound in it.
    pub fn group_call(&mut self, cmd: GroupCmd, cx: &mut Context<Self>) {
        let Some(sess) = self.sess.as_mut() else { return };
        match &cmd {
            GroupCmd::Join { room } => {
                if sess.call.is_some() || sess.group_call.is_some() {
                    return;
                }
                sess.group_call = Some(GroupCallUi::new(room.clone()));
            }
            GroupCmd::Leave => sess.group_call = None,
            GroupCmd::Mute(m) => {
                if let Some(g) = sess.group_call.as_mut() {
                    g.muted = *m;
                }
            }
            GroupCmd::Deafen(d) => {
                if let Some(g) = sess.group_call.as_mut() {
                    g.deafened = *d;
                }
            }
            GroupCmd::Devices => {}
        }
        sess.send(Cmd::Group(cmd));
        cx.notify();
    }

    /// Adds a local call line to the chat history.
    fn log_call(&mut self, c: CallUi) {
        let Some(me) = self.sess.as_ref().map(|s| s.me.clone()) else { return };
        let body = match c.started {
            Some(t) => {
                let s = t.elapsed().as_secs();
                format!("{} · {:02}:{:02}", if c.outgoing { t!("call.outgoing_log") } else { t!("call.incoming_log") }, s / 60, s % 60)
            }
            None if c.outgoing => t!("call.no_answer").to_string(),
            None => t!("call.missed").to_string(),
        };
        let sender = if c.outgoing { me } else { c.peer.clone() };
        let msg = Msg { msg_id: format!("{CALL_ID}{}", xmpp::new_id()), sender, outgoing: c.outgoing, body, url: None, ts: now_ms(), status: 2, enc: 0, edited: false, reply_to: None, retracted: false };
        self.push_outgoing(&c.peer, msg);
    }
}

/// Whether the user can pick what to share: our picker on Windows, the portal on Wayland, the
/// system picker on macOS (X11 shares the whole desktop).
pub fn can_pick_screen() -> bool {
    #[cfg(target_os = "linux")]
    return crabber::screencast::wayland();
    #[cfg(not(target_os = "linux"))]
    return cfg!(any(windows, target_os = "macos"));
}

/// Id prefix of local call lines: they are never sent, ticked or marked read.
const CALL_ID: &str = "call-";

pub fn is_call(m: &Msg) -> bool {
    m.msg_id.starts_with(CALL_ID)
}

/// XEP-0245: what a "/me waves" message does ("waves"), shown after the sender's name.
pub fn me_action(m: &Msg) -> Option<&str> {
    m.body.strip_prefix("/me ").filter(|_| m.url.is_none() && !m.retracted && !is_call(m))
}

/// Clears the unread counter and sends a read marker for the newest incoming message.
fn read_chat(sess: &mut Session, peer: &str) {
    let Some(chat) = sess.chat_mut(peer) else { return };
    let is_room = chat.is_room;
    if chat.unread > 0 {
        chat.unread = 0;
        sess.save(peer);
    }
    // XEP-0490: tell our other devices how far we read.
    if let Some(sid) = sess.store.last_sid(peer)
        && sess.mds.get(peer) != Some(&sid)
    {
        sess.mds.insert(peer.to_string(), sid.clone());
        sess.send(Cmd::MarkDisplayed { peer: peer.to_string(), sid, groupchat: is_room });
    }
    if is_room {
        return;
    }
    // Local lines (calls, Jingle file offers) were never sent: the peer knows no such id.
    let marked = |m: &Msg| !m.outgoing && !is_call(m) && !m.msg_id.starts_with(crabber::filetransfer::MSG_PREFIX);
    let last = if sess.selected.as_deref() == Some(peer) {
        sess.history.iter().rev().find(|m| marked(m)).map(|m| m.msg_id.clone())
    } else {
        sess.store.history(peer, 50).into_iter().rev().find(|m| marked(m)).map(|m| m.msg_id)
    };
    if let Some(id) = last
        && sess.displayed_sent.get(peer) != Some(&id)
    {
        sess.displayed_sent.insert(peer.to_string(), id.clone());
        sess.send(Cmd::Displayed { to: peer.to_string(), id });
    }
}

pub fn file_name(url: &str) -> String {
    url.split(['?', '#']).next().unwrap_or(url).rsplit('/').next().unwrap_or(t!("media.file_fallback")).to_string()
}

pub fn ext(url: &str) -> String {
    file_name(url).rsplit_once('.').map(|(_, e)| e.to_ascii_lowercase()).unwrap_or_default()
}

/// Files shown as text: previewed in the chat and in the viewer.
pub fn is_text(url: &str) -> bool {
    matches!(
        ext(url).as_str(),
        "txt" | "md" | "log" | "csv" | "json" | "toml" | "yaml" | "yml" | "xml" | "ini" | "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "c" | "h" | "cpp" | "hpp" | "cs" | "go" | "java" | "kt" | "rb" | "php" | "sh" | "ps1" | "bat" | "sql" | "html" | "css" | "lua" | "swift"
    )
}

fn apply_contact(sess: &mut Session, c: xmpp::Contact) {
    // A request that arrived before the roster: it's someone we added ourselves, so approve.
    if (c.subscription == "to" || c.subscription == "none") && sess.requests.contains(&c.jid) {
        sess.requests.retain(|j| *j != c.jid);
        sess.send(Cmd::Approve { jid: c.jid.clone() });
    }
    if c.subscription == "remove" {
        if let Some(chat) = sess.chat_mut(&c.jid) {
            chat.in_roster = false;
        }
        sess.save(&c.jid);
        return;
    }
    let chat = sess.ensure_chat(&c.jid, false);
    chat.in_roster = true;
    chat.subscription = c.subscription;
    if !c.name.is_empty() {
        chat.name = c.name;
    }
    sess.save(&c.jid);
}

/// Our role and affiliation in `room`.
pub fn my_occupant<'a>(sess: &'a Session, room: &str) -> Option<&'a Occupant> {
    let nick = &sess.chat(room)?.nick;
    sess.members.get(room)?.get(nick)
}

fn apply_retract(sess: &mut Session, peer: &str, msg_id: &str, sender: Option<&str>, occupant: Option<&str>) {
    if !sess.store.retract(peer, msg_id, sender, occupant) {
        return;
    }
    let blank = |m: &mut Msg| {
        if m.msg_id == msg_id {
            m.body.clear();
            m.url = None;
            m.retracted = true;
        }
    };
    update_history(sess, peer, blank);
    if let Some(last) = sess.chat_mut(peer).and_then(|c| c.last.as_mut()) {
        blank(last);
    }
    if sess.selected.as_deref() == Some(peer) {
        sess.reactions.remove(msg_id);
    }
}

/// Time of the message our XEP-0490 read marker points at, if we have it.
fn read_marker_ts(sess: &Session, peer: &str) -> Option<i64> {
    let sid = sess.mds.get(peer)?;
    let id = sess.store.resolve(peer, sid)?;
    sess.store.msg(peer, &id).map(|m| m.ts)
}

/// XEP-0461 reference to `r` plus the quoted fallback for clients without replies.
fn reply_for(sess: &Session, peer: &str, groupchat: bool, r: &Msg) -> Reply {
    let (id, to) = if groupchat {
        (sess.store.sid(peer, &r.msg_id).unwrap_or_else(|| r.msg_id.clone()), format!("{peer}/{}", r.sender))
    } else {
        (r.msg_id.clone(), if r.outgoing { sess.me.clone() } else { peer.to_string() })
    };
    let name = if groupchat { r.sender.clone() } else if r.outgoing { sess.localpart() } else { sess.display_name(peer) };
    let text: String = r.url.clone().unwrap_or_else(|| r.body.clone()).lines().take(3).collect::<Vec<_>>().join("\n").chars().take(200).collect();
    let quote = format!("> {name}: {}\n", text.replace('\n', "\n> "));
    Reply { id, to, quote }
}

fn apply_correction(sess: &mut Session, peer: &str, id: &str, sender: &str, body: &str, occupant: Option<&str>) {
    if !sess.store.correct(peer, id, sender, body, occupant) {
        return;
    }
    let fix = |m: &mut Msg| {
        if m.msg_id == id {
            m.body = body.to_string();
            m.edited = true;
        }
    };
    update_history(sess, peer, fix);
    if let Some(last) = sess.chat_mut(peer).and_then(|c| c.last.as_mut()) {
        fix(last);
    }
}

/// A bookmarked room (from the server) we are not in yet: add and join it.
fn add_bookmark(sess: &mut Session, b: Bookmark) {
    if sess.chat(&b.room).is_some() {
        return;
    }
    let nick = if b.nick.is_empty() { sess.localpart() } else { b.nick };
    let chat = sess.ensure_chat(&b.room, true);
    chat.name = b.name;
    chat.nick = nick.clone();
    sess.save(&b.room);
    let (since, after) = (sess.store.last_ts(&b.room), sess.store.last_sid(&b.room));
    sess.send(Cmd::Join { room: b.room, nick, since, after, create_name: None });
}

/// Room left on another device: leave here too. History stays in the database for a rejoin.
fn forget_room(sess: &mut Session, messages: &mut ListState, room: &str) {
    sess.send(Cmd::Leave { room: room.to_string() });
    sess.store.forget_chat(room);
    sess.chats.retain(|c| c.peer != room);
    if sess.selected.as_deref() == Some(room) {
        sess.selected = None;
        sess.history.clear();
        messages.reset(0);
    }
}

fn update_history(sess: &mut Session, peer: &str, f: impl FnMut(&mut Msg)) {
    if sess.selected.as_deref() == Some(peer) {
        sess.history.iter_mut().for_each(f);
    }
}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

#[cfg(test)]
mod tests {
    #[test]
    fn encrypted_links_keep_name_and_type() {
        let url = "aesgcm://up.example.org/abc/image-1.png#00ff";
        assert!(super::is_image(url));
        assert_eq!(super::file_name(url), "image-1.png");
        assert_eq!(super::ext("https://h/a/doc.PDF?x=1"), "pdf");
    }

    #[test]
    fn clipboard_text_becomes_paths_only_when_every_line_is_a_file() {
        let dir = std::env::temp_dir();
        let a = dir.join(format!("crabber-paste-{}-a.txt", std::process::id()));
        let b = dir.join(format!("crabber-paste-{}-b.txt", std::process::id()));
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"y").unwrap();
        assert_eq!(super::clipboard_text_paths(&format!("{}\r\n{}", a.display(), b.display())).unwrap(), vec![a.clone(), b.clone()]);
        // Mixed text, missing files and empty input stay a plain paste.
        assert!(super::clipboard_text_paths(&format!("{}\nне файл", a.display())).is_none());
        assert!(super::clipboard_text_paths(&format!("{} 2", a.display())).is_none());
        assert!(super::clipboard_text_paths("привет").is_none());
        assert!(super::clipboard_text_paths("").is_none());
        #[cfg(unix)]
        {
            let spaced = dir.join(format!("crabber paste {}.png", std::process::id()));
            std::fs::write(&spaced, b"z").unwrap();
            let url = format!("file://{}", spaced.display().to_string().replace(' ', "%20"));
            assert_eq!(super::clipboard_text_paths(&url).unwrap(), vec![spaced.clone()]);
            assert!(super::clipboard_text_paths("file://host/share.txt").is_none());
            let _ = std::fs::remove_file(&spaced);
        }
        let _ = std::fs::remove_file(&a);
        let _ = std::fs::remove_file(&b);
    }

    /// A big noisy photo (the worst case for size) comes out a small JPEG; see-through stays PNG.
    #[test]
    fn avatar_is_cropped_and_compressed() {
        let noise = |x: u32, y: u32| (x.wrapping_mul(2654435761) ^ y.wrapping_mul(40503)).wrapping_mul(2246822519).to_le_bytes();
        let photo = ::image::RgbImage::from_fn(3000, 2000, |x, y| ::image::Rgb(noise(x, y)[..3].try_into().unwrap()));
        let path = std::env::temp_dir().join(format!("crabber-avatar-{}.jpg", std::process::id()));
        photo.save(&path).unwrap();
        let (pic, shown) = super::open_picture(&path).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!((pic.width(), pic.height()), (3000, 2000));
        assert_eq!(shown.size(0).width.0, 1024);

        let (data, mime) = super::avatar_bytes(&pic, (500., 0., 2000.)).unwrap();
        assert_eq!(mime, "image/jpeg");
        assert!(data.len() < 64 * 1024, "{} bytes", data.len());
        let out = ::image::load_from_memory(&data).unwrap();
        assert_eq!((out.width(), out.height()), (super::AVATAR_PX, super::AVATAR_PX));

        // Smaller than the limit: kept at its size.
        let clear = ::image::DynamicImage::ImageRgba8(::image::RgbaImage::from_pixel(100, 80, ::image::Rgba([1, 2, 3, 0])));
        let (data, mime) = super::avatar_bytes(&clear, (10., 0., 80.)).unwrap();
        assert_eq!(mime, "image/png");
        assert_eq!(::image::load_from_memory(&data).unwrap().width(), 80);
    }

    #[test]
    fn percent_decode_handles_escapes_and_leaves_rest() {
        assert_eq!(super::percent_decode("/a%20b/%D1%84.txt"), "/a b/ф.txt");
        assert_eq!(super::percent_decode("/100%.txt"), "/100%.txt");
        assert_eq!(super::percent_decode("/trailing%2"), "/trailing%2");
    }
}
