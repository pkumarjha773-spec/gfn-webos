//! The app's screens on the UI thread: what is shown, how remote, keyboard, controller and mouse
//! move through it, and when a frame needs drawing at all (the TV's graphics plane sits over the
//! video, so an idle stream must not repaint it).

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

use gfn_core_client::CoreClient;
use gfn_input::InputCapture;
use gfn_sdl::{InputEvent, Texture, Window};
use gfn_sink::MediaRuntime;
use serde_json::Value;

use crate::account::{self, Game};
use crate::art;
use crate::bluetooth::{self, Command, Status};
use crate::release::Release;
use crate::gfx::{Align, CANVAS_H, CANVAS_W, Icon, Painter, Rect, Rgba};
use crate::session::{self, Profile, Stats, Takeover};
use crate::settings::{self, StreamSettings};
use crate::xbox::{self, Title};
use crate::{TV, Update, Updates};

mod detail;
mod library;
mod update;

use library::{Art, Library};
use update::Notes;

const BACKGROUND: Rgba = [14, 15, 18, 255];
const PANEL: Rgba = [30, 32, 38, 255];
const TILE: Rgba = [38, 40, 48, 255];
const BUTTON: Rgba = [52, 55, 64, 255];
const TEXT: Rgba = [240, 241, 243, 255];
const DIM: Rgba = [150, 155, 166, 255];
const ACCENT: Rgba = [118, 185, 0, 255];
const ON_ACCENT: Rgba = [12, 14, 10, 255];
const WARN: Rgba = [255, 120, 100, 255];
const SCRIM: Rgba = [0, 0, 0, 170];
const CLEAR: Rgba = [0, 0, 0, 0];

const MARGIN: f32 = 96.0;

const HINT_FOR: Duration = Duration::from_secs(6);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    Left,
    Right,
    Select,
    Back,
}

const SCANCODE_RETURN: i32 = 40;
const SCANCODE_ESCAPE: i32 = 41;
const SCANCODE_BACKSPACE: i32 = 42;
const SCANCODE_SPACE: i32 = 44;
const SCANCODE_RIGHT: i32 = 79;
const SCANCODE_LEFT: i32 = 80;
const SCANCODE_DOWN: i32 = 81;
const SCANCODE_UP: i32 = 82;
const SCANCODE_KP_ENTER: i32 = 88;
const SCANCODE_F3: i32 = 60;
const SCANCODE_TAB: i32 = 43;
const SCANCODE_DELETE: i32 = 76;
/// `SDLK_AC_BACK`, and the raw codes LG remotes send for BACK (482 on the Magic Remote, 461 on
/// others), as plx-native observed them.
const KEYCODES_REMOTE_BACK: [i32; 3] = [0x4000_010E, 482, 461];
/// The remote's colour buttons, as plx-native measured them on a webOS 4.5 set
/// (docs/remote-keys.md §9); the standard KEY_RED/KEY_BLUE codes never arrive.
const KEYCODE_RED: i32 = 486;
const KEYCODE_GREEN: i32 = 487;
const KEYCODE_BLUE: i32 = 489;

/// How long the TV gets to raise its keyboard before we say it didn't.
const KEYBOARD_APPEARS_WITHIN: Duration = Duration::from_secs(3);
const NOTICE_FOR: Duration = Duration::from_secs(5);

const STICK_THRESHOLD: i16 = 20_000;

fn is_remote_back(scancode: i32, keycode: i32) -> bool {
    KEYCODES_REMOTE_BACK.contains(&scancode) || KEYCODES_REMOTE_BACK.contains(&keycode)
}

/// Keys the on-screen keyboard sends for editing rather than as text.
fn is_editing_key(scancode: i32) -> bool {
    matches!(scancode, SCANCODE_BACKSPACE | SCANCODE_RETURN | SCANCODE_KP_ENTER | SCANCODE_TAB | SCANCODE_DELETE)
}

/// LG's SDL fork shifts the key event's fields by four bytes against the standard layout
/// (plx-native docs/remote-keys.md §1), so a remote code may land in either field.
fn is_remote_key(scancode: i32, keycode: i32, code: i32) -> bool {
    scancode == code || keycode == code
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    CloseMenu,
    ToggleStats,
    OpenKeyboard,
    EndSession,
    XboxExit,
    SetRegion(String),
    RegionPage(usize),
    Takeover(Takeover),
    Bluetooth(Command),
    SignOut,
    Exit,
}

struct Menu {
    title: String,
    message: String,
    items: Vec<(String, Action)>,
    focus: usize,
    qr: Option<(u32, Vec<u8>)>,
    texture: Option<Texture>,
    /// What Back does.
    back: Action,
}

impl Menu {
    fn new(title: impl Into<String>, message: impl Into<String>, items: Vec<(String, Action)>, back: Action) -> Self {
        Self { title: title.into(), message: message.into(), items, focus: 0, qr: None, texture: None, back }
    }

}

enum Screen {
    Starting(String),
    SignIn { code: String, uri: String, qr: Option<(u32, Vec<u8>)>, texture: Option<Texture> },
    Library,
    Controllers,
    Settings,
    Launching { title: String, status: String, queue: Option<i64> },
    Streaming { first_frame: bool, hint_until: Instant },
    Xbox,
    Ending(String),
    Fatal,
}

pub struct App {
    painter: Painter,
    screen: Screen,
    menu: Option<Menu>,
    library: Library,
    xbox_library: Library,
    core: Option<Arc<CoreClient>>,
    scope: Value,
    user: String,
    sign_out: Option<Sender<()>>,
    runtime: MediaRuntime,
    updates: Updates,
    art: Sender<art::Message>,
    session: Option<session::Handle>,
    bluetooth: bluetooth::Handle,
    xbox: xbox::Handle,
    xbox_ui: XboxUi,
    controllers: bluetooth::Snapshot,
    controllers_focus: usize,
    stream_settings: StreamSettings,
    xbox_stream_settings: settings::XboxStreamSettings,
    passcode_gate: Option<PasscodeGate>,
    settings_path: PathBuf,
    xbox_settings_path: PathBuf,
    settings_focus: usize,
    settings_xbox: bool,
    region_options: Vec<(String, String)>,
    current_region: String,
    current_region_loaded: bool,
    region_page: usize,
    /// The conflict question the session thread is waiting on.
    takeover: Option<Sender<Takeover>>,
    /// The stream statistics panel; kept across sessions.
    stats_visible: bool,
    profile: Option<Profile>,
    stats: Option<Stats>,
    keyboard: Option<Keyboard>,
    /// A short message over the stream, until the instant.
    notice: Option<(String, Instant)>,
    /// Published releases newer than this build, newest first.
    releases: Vec<Release>,
    /// Their notes, open over the library.
    notes: Option<Notes>,
    last_render: Instant,
    dirty: bool,
    quitting: bool,
    exit: bool,
    video_reset: bool,
    mouse: (f32, f32),
    stick: (i8, i8),
    clock: Instant,
    /// Developer aid: save the frame drawn at this time to this file, then exit.
    screenshot: Option<(Instant, PathBuf)>,
}

impl App {
    pub fn new(
        painter: Painter,
        runtime: MediaRuntime,
        updates: Updates,
        art: Sender<art::Message>,
        bluetooth: bluetooth::Handle,
        xbox: xbox::Handle,
        (stream_settings, settings_path): (StreamSettings, PathBuf),
        passcode: crate::passcode::Store,
    ) -> Self {
        let library = Library::new(settings_path.with_file_name("library-view.json"));
        let xbox_library = Library::new(settings_path.with_file_name("xbox-library-view.json"));
        let xbox_settings_path = settings::XboxStreamSettings::path(
            settings_path.parent().unwrap_or_else(|| std::path::Path::new(".")),
        );
        let xbox_stream_settings = settings::XboxStreamSettings::load(&xbox_settings_path);
        Self {
            painter,
            screen: Screen::Starting("Starting".into()),
            menu: None,
            library,
            xbox_library,
            core: None,
            scope: Value::Null,
            user: String::new(),
            sign_out: None,
            runtime,
            updates,
            art,
            session: None,
            bluetooth,
            xbox,
            xbox_ui: XboxUi::default(),
            controllers: bluetooth::Snapshot::default(),
            controllers_focus: 0,
            stream_settings,
            xbox_stream_settings,
            passcode_gate: Some(PasscodeGate::new(passcode)),
            settings_path,
            xbox_settings_path,
            settings_focus: 0,
            settings_xbox: false,
            region_options: Vec::new(),
            current_region: String::new(),
            current_region_loaded: false,
            region_page: 0,
            takeover: None,
            stats_visible: false,
            profile: None,
            stats: None,
            keyboard: None,
            notice: None,
            releases: Vec::new(),
            notes: None,
            last_render: Instant::now(),
            dirty: true,
            quitting: false,
            exit: false,
            video_reset: false,
            mouse: (-1.0, -1.0),
            stick: (0, 0),
            clock: Instant::now(),
            screenshot: None,
        }
    }

    /// Developer aid: shows one screen with sample data, without the core.
    pub fn preview(&mut self, name: &str) -> Result<(), String> {
        self.passcode_gate = None;
        match name {
            "signin" => self.account(account::Progress::SignIn {
                code: "KX7P-Q2MD".into(),
                uri: "https://static-login.nvidia.com/service/gfn/pin".into(),
                uri_complete: "https://static-login.nvidia.com/service/gfn/pin?user_code=KX7P-Q2MD".into(),
            }),
            "queue" => {
                self.screen = Screen::Launching { title: "Against the Storm".into(), status: String::new(), queue: Some(14) };
            }
            "launching" => {
                self.screen =
                    Screen::Launching { title: "Against the Storm".into(), status: "Requesting a cloud seat".into(), queue: None };
            }
            "conflict" => {
                self.screen = Screen::Launching { title: "Teardown".into(), status: "Requesting a cloud seat".into(), queue: None };
                self.menu = Some(conflict_menu("Diablo® IV", "Teardown"));
            }
            "menu" => {
                self.screen = Screen::Streaming { first_frame: true, hint_until: Instant::now() };
                self.menu = Some(self.stream_menu());
            }
            "keyboard" => {
                self.screen = Screen::Streaming { first_frame: true, hint_until: Instant::now() };
                self.keyboard = Some(Keyboard { opened: Instant::now(), seen: true });
            }
            "stats" => {
                self.screen = Screen::Streaming { first_frame: true, hint_until: Instant::now() };
                self.stats_visible = true;
                self.profile = Some(Profile {
                    resolution: "1920x1080".into(),
                    fps: Some(60),
                    codec: "H265".into(),
                    max_bitrate_mbps: Some(20.0),
                    server: "eu-netherlands-north".into(),
                    gpu: "L40G".into(),
                    hdr: true,
                });
                self.stats = Some(Stats {
                    fps: Some(59.8),
                    bitrate_mbps: Some(18.4),
                    ping_ms: Some(14.0),
                    jitter_ms: Some(1.2),
                    loss_percent: Some(0.0),
                    decode_ms: Some(0.4),
                    display_lag_ms: Some(48),
                });
            }
            "error" => self.account(account::Progress::Failed("catalog.library.list: request timed out".into())),
            // The simulator's scripted Bluetooth service fills the list over the first seconds.
            "controllers" => self.open_controllers(),
            "settings" => self.screen = Screen::Settings,
            "library" => self.preview_library(false),
            "signout" => {
                self.preview_library(false);
                self.menu = Some(sign_out_menu(&self.user));
            }
            "genres" => self.preview_library(true),
            "detail" => self.preview_detail(false),
            "viewer" => self.preview_detail(true),
            "update" => self.preview_update(false),
            "notes" => self.preview_update(true),
            other => {
                return Err(format!(
                    "--preview {other}: one of signin, queue, launching, conflict, menu, stats, keyboard, error, controllers, settings, library, genres, detail, viewer, update, notes"
                ));
            }
        }
        Ok(())
    }

    pub fn screenshot_after(&mut self, delay: Duration, path: PathBuf) {
        self.screenshot = Some((Instant::now() + delay, path));
    }

    pub fn should_exit(&self) -> bool {
        self.exit
    }

    pub fn is_streaming(&self) -> bool {
        matches!(self.screen, Screen::Streaming { .. })
            || (matches!(self.screen, Screen::Xbox) && self.xbox_ui.streaming)
    }

    /// Whether game input goes to the stream (no menu over it).
    pub fn stream_has_input(&self) -> bool {
        matches!(self.screen, Screen::Streaming { .. }) && self.menu.is_none()
    }

    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// True once after a session ends: the last picture must not linger into the next stream.
    pub fn take_video_reset(&mut self) -> bool {
        std::mem::take(&mut self.video_reset)
    }

    /// Window close or Ctrl+C: release the seat first if there is one.
    pub fn request_quit(&mut self) {
        if self.quitting {
            return;
        }
        self.quitting = true;
        if self.xbox_ui.streaming || self.xbox_ui.launching {
            self.xbox.stop();
        }
        if let Some(reply) = self.takeover.take() {
            let _ = reply.send(Takeover::Cancel);
        }
        match &self.session {
            Some(handle) => {
                handle.end();
                self.menu = None;
                self.screen = Screen::Ending("Ending your session".into());
                self.dirty = true;
            }
            None => self.exit = true,
        }
    }

    pub fn update(&mut self, update: Update, input: &mut InputCapture) {
        if let Update::Session(session::Progress::Stats(stats)) = update {
            // Once a second: repainting the plane over the video only pays when the panel shows.
            self.stats = Some(stats);
            self.dirty |= self.stats_visible && self.is_streaming();
            return;
        }
        self.dirty = true;
        match update {
            Update::Account(progress) => self.account(progress),
            Update::Art { url, pixels } => {
                let library = if self.xbox_library.art.contains_key(&url)
                    || matches!(self.screen, Screen::Xbox)
                {
                    &mut self.xbox_library
                } else {
                    &mut self.library
                };
                match pixels {
                    Some(pixels) => {
                        library.pending.insert(url, pixels);
                    }
                    None => {
                        if let Some(art @ Art::Requested) = library.art.get_mut(&url) {
                            *art = Art::Missing;
                        }
                    }
                }
            }
            Update::Session(progress) => self.session_progress(progress, input),
            Update::Bluetooth(snapshot) => self.controllers = snapshot,
            Update::Xbox(progress) => self.xbox_progress(progress),
            Update::CurrentRegion(result) => match result {
                Ok(region) if !self.current_region_loaded => {
                    self.current_region = region;
                    self.current_region_loaded = true;
                }
                Ok(_) => {}
                Err(error) => eprintln!("loading saved GeForce NOW server region: {error}"),
            },
            Update::Regions(result) => self.region_options_loaded(result),
            Update::RegionSaved(result) => self.region_saved(result),
            Update::Releases(releases) => {
                self.library.set_update(!releases.is_empty());
                if releases.is_empty() {
                    self.notes = None;
                }
                self.releases = releases;
            }
        }
    }

    fn xbox_progress(&mut self, progress: xbox::Progress) {
        match progress {
            xbox::Progress::DeviceCode { code, uri } => {
                self.xbox_ui.code = code;
                self.xbox_ui.uri = uri;
                self.xbox_ui.status.clear();
            }
            xbox::Progress::Status(status) => self.xbox_ui.status = status,
            xbox::Progress::Library(titles) => {
                self.xbox_ui.signed_in = true;
                self.xbox_ui.titles = titles;
                let games = self.xbox_ui.titles.iter().map(|title| {
                    account::Game {
                        app_id: Value::String(title.id.clone()),
                        title: title.name.clone(),
                        art: title.cover_url.clone(),
                        is_free: title.is_free,
                        genres: title.genres.clone(),
                        search_text: format!("{} {}", title.name, title.genres.join(" ")).to_lowercase(),
                        variants: vec![account::Variant {
                            id: title.id.clone(),
                            store: "XBOX".into(),
                            selected: true,
                            in_library: title.owned || title.claimed,
                            ..Default::default()
                        }],
                        ..Default::default()
                    }
                }).collect();
                self.xbox_library.set_xbox(true);
                self.xbox_library.set_games(games);
                self.xbox_ui.status = if self.xbox_ui.titles.is_empty() {
                    "No Xbox Cloud Gaming titles are available for this account.".into()
                } else {
                    "Free-to-play games launch here; Microsoft Store claims are not supported.".into()
                };
            }
            xbox::Progress::Streaming(title) => {
                if !matches!(self.screen, Screen::Xbox) || !self.xbox_ui.launching {
                    self.xbox.stop();
                    return;
                }
                self.xbox_ui.launching = false;
                self.xbox_ui.streaming = true;
                self.xbox_ui.first_frame = false;
                self.xbox_ui.preparing_title = title;
                self.xbox_ui.status = "Preparing your game".into();
            }
            xbox::Progress::FirstFrame => {
                self.xbox_ui.first_frame = true;
                self.xbox_ui.status.clear();
            }
            xbox::Progress::Stopped => {
                self.xbox_ui.launching = false;
                self.xbox_ui.streaming = false;
                self.xbox_ui.first_frame = false;
                self.xbox_ui.status = "Returned to the Xbox game list.".into();
            }
            xbox::Progress::Failed(error) => {
                self.xbox_ui.launching = false;
                self.xbox_ui.streaming = false;
                self.xbox_ui.first_frame = false;
                self.xbox_ui.status = error;
            }
        }
    }

    pub(super) fn open_xbox(&mut self) {
        self.screen = Screen::Xbox;
        self.xbox_ui.intro_until = Some(Instant::now() + Duration::from_millis(1800));
        if self.xbox_ui.signed_in {
            self.xbox.sign_in();
        } else {
            self.xbox_ui.status = "Contacting Microsoft".into();
            self.xbox.sign_in();
        }
        self.dirty = true;
    }

    pub(super) fn server_region_label(&self) -> String {
        if self.current_region.is_empty() {
            return "Auto".into();
        }
        self.region_options
            .iter()
            .find(|(_, url)| url == &self.current_region)
            .map_or_else(|| "Server".into(), |(name, _)| name.clone())
    }

    fn load_current_region(&self) {
        let Some(core) = self.core.clone() else { return };
        let updates = self.updates.clone();
        let spawned = std::thread::Builder::new().name("gfn-current-region".into()).spawn(move || {
            let result = core
                .request("settings.get", serde_json::json!({}), Duration::from_secs(10))
                .map(|settings| settings["settings"]["region"].as_str().unwrap_or_default().to_owned())
                .map_err(|error| error.to_string());
            let _ = updates.send(Update::CurrentRegion(result));
        });
        if let Err(error) = spawned {
            eprintln!("starting saved GeForce NOW server lookup: {error}");
        }
    }

    pub(super) fn open_regions(&mut self) {
        self.region_page = 0;
        let Some(core) = self.core.clone() else {
            self.menu = Some(Menu::new("Server regions", "Sign in to GeForce NOW first.", vec![("OK".into(), Action::CloseMenu)], Action::CloseMenu));
            return;
        };
        self.menu = Some(Menu::new("Server regions", "Loading available GeForce NOW regions…", vec![("Cancel".into(), Action::CloseMenu)], Action::CloseMenu));
        let updates = self.updates.clone();
        let spawned = std::thread::Builder::new().name("gfn-regions".into()).spawn(move || {
            let result = core
                .request("network.regions.list", serde_json::json!({}), Duration::from_secs(30))
                .and_then(|response| {
                    let regions = response["regions"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter(|region| region["isAvailable"].as_bool().unwrap_or(true))
                        .filter_map(|region| {
                            let name = region["name"].as_str()?.trim();
                            let url = region["url"].as_str()?.trim();
                            (!name.is_empty() && !url.is_empty()).then(|| (name.to_owned(), url.to_owned()))
                        })
                        .collect::<Vec<_>>();
                    if regions.is_empty() {
                        return Err(gfn_core_client::Error::Protocol("no available server regions returned".into()));
                    }
                    let settings = core.request("settings.get", serde_json::json!({}), Duration::from_secs(10))?;
                    let current = settings["settings"]["region"].as_str().unwrap_or_default().to_owned();
                    Ok((regions, current))
                })
                .map_err(|error| error.to_string());
            let _ = updates.send(Update::Regions(result));
        });
        if let Err(error) = spawned {
            self.menu = Some(Menu::new(
                "Server regions",
                format!("Couldn't start region lookup: {error}"),
                vec![("OK".into(), Action::CloseMenu)],
                Action::CloseMenu,
            ));
        }
    }

    fn region_options_loaded(&mut self, result: Result<(Vec<(String, String)>, String), String>) {
        if !self
            .menu
            .as_ref()
            .is_some_and(|menu| menu.title == "Server regions" && menu.message.starts_with("Loading"))
        {
            return;
        }
        match result {
            Ok((regions, current)) => {
                self.region_options = regions;
                self.current_region = current;
                self.current_region_loaded = true;
                self.show_region_menu();
            }
            Err(error) => {
                self.menu = Some(Menu::new(
                    "Server regions unavailable",
                    error,
                    vec![("OK".into(), Action::CloseMenu)],
                    Action::CloseMenu,
                ));
            }
        }
    }

    fn show_region_menu(&mut self) {
        const PAGE_SIZE: usize = 5;
        let start = self.region_page.saturating_mul(PAGE_SIZE);
        let end = (start + PAGE_SIZE).min(self.region_options.len());
        let mut items = Vec::new();
        if self.region_page == 0 {
            items.push(("Automatic (nearest)".into(), Action::SetRegion(String::new())));
        } else {
            items.push(("Previous regions".into(), Action::RegionPage(self.region_page - 1)));
        }
        items.extend(self.region_options[start..end].iter().map(|(name, url)| (name.clone(), Action::SetRegion(url.clone()))));
        if end < self.region_options.len() {
            items.push(("Next regions".into(), Action::RegionPage(self.region_page + 1)));
        }
        items.push(("Cancel".into(), Action::CloseMenu));
        self.menu = Some(Menu::new(
            "Choose GeForce NOW server",
            format!("Current: {}. Applies to your next game.", self.server_region_label()),
            items,
            Action::CloseMenu,
        ));
    }

    fn save_region(&mut self, region: String) {
        let Some(core) = self.core.clone() else {
            self.region_saved(Err("GeForce NOW is not signed in".into()));
            return;
        };
        let Some(provider) = self.scope["providerIdpId"].as_str().map(str::to_owned) else {
            self.region_saved(Err("The current GeForce NOW provider is unavailable".into()));
            return;
        };
        self.menu = Some(Menu::new(
            "Saving server region",
            "This will apply to the next game you start.",
            vec![("Cancel".into(), Action::CloseMenu)],
            Action::CloseMenu,
        ));
        let updates = self.updates.clone();
        let saved_region = region.clone();
        let spawned = std::thread::Builder::new().name("gfn-save-region".into()).spawn(move || {
            let result = core
                .request(
                    "settings.set",
                    serde_json::json!({"key": "region", "value": region, "providerIdpId": provider}),
                    Duration::from_secs(15),
                )
                .map(|_| saved_region)
                .map_err(|error| error.to_string());
            let _ = updates.send(Update::RegionSaved(result));
        });
        if let Err(error) = spawned {
            self.region_saved(Err(format!("Couldn't start region save: {error}")));
        }
    }

    fn region_saved(&mut self, result: Result<String, String>) {
        match result {
            Ok(region) => {
                self.current_region = region;
                self.current_region_loaded = true;
                self.menu = None;
            }
            Err(error) => {
                if self.menu.as_ref().is_some_and(|menu| menu.title == "Saving server region") {
                    self.menu = Some(Menu::new(
                        "Could not save server region",
                        error,
                        vec![("OK".into(), Action::CloseMenu)],
                        Action::CloseMenu,
                    ));
                }
            }
        }
        self.dirty = true;
    }

    fn xbox_nav(&mut self, nav: Nav) {
        if self.xbox_ui.streaming || self.xbox_ui.launching {
            return;
        }
        if nav == Nav::Select {
            if let Some(index) = self.xbox_library.play() {
                if let Some(title) = self.xbox_ui.titles.get(index).cloned() {
                    if title.is_free && !title.owned && !title.claimed {
                        self.start_xbox_title(title);
                    } else if !title.owned && !title.claimed {
                        self.menu = Some(Menu::new(
                            "Game not in your library",
                            "Only free-to-play Xbox Cloud Gaming titles can be started without an entitlement.",
                            vec![("OK".into(), Action::CloseMenu)],
                            Action::CloseMenu,
                        ));
                    } else {
                        self.start_xbox_title(title);
                    }
                }
                self.dirty = true;
                return;
            }
        }
        match self.xbox_library.nav(nav) {
            library::Outcome::Nothing => {}
            library::Outcome::Details(_) => {}
            library::Outcome::Open(header) => self.open_header(header),
            library::Outcome::Type => self.open_keyboard(),
            library::Outcome::Exit => self.screen = Screen::Library,
        }
        self.dirty = true;
    }

    fn start_xbox_title(&mut self, title: Title) {
        self.xbox_ui.preparing_title = title.name.clone();
        self.xbox_ui.status = format!("Preparing {}", title.name);
        self.xbox_ui.first_frame = false;
        self.xbox_ui.launching = true;
        self.xbox.launch(title, self.xbox_stream_settings.clone());
    }

    fn draw_xbox(&mut self, window: &mut Window) {
        let now = Instant::now();
        if self.xbox_ui.intro_until.is_some_and(|until| now < until) {
            let t = self.clock.elapsed().as_secs_f32();
            let pulse = 0.72 + (t * 3.2).sin().abs() * 0.28;
            let panel = Rect::new(CANVAS_W / 2.0 - 390.0, 360.0, 780.0, 320.0);
            self.painter.halo(window, panel, 32.0, 5.0, [ACCENT[0], ACCENT[1], ACCENT[2], (255.0 * pulse) as u8]);
            self.painter.round_rect(window, panel, 32.0, PANEL);
            self.painter.text(window, "XBOX", CANVAS_W / 2.0, 412.0, 68.0, ACCENT, true, Align::Center);
            self.painter.text(window, "CLOUD GAMING", CANVAS_W / 2.0, 500.0, 36.0, TEXT, true, Align::Center);
            spinner(&mut self.painter, window, CANVAS_W / 2.0, 600.0, t);
            return;
        }
        if self.xbox_ui.streaming {
            if !self.xbox_ui.first_frame {
                self.draw_preparing_xbox(window);
                return;
            }
            self.painter.round_rect(window, Rect::new(40.0, 40.0, 420.0, 62.0), 16.0, [20, 22, 26, 210]);
            self.painter.text(window, "Escape + Backspace  Exit Game?", 60.0, 55.0, 26.0, TEXT, false, Align::Left);
            return;
        }
        if self.xbox_ui.launching {
            self.draw_preparing_xbox(window);
            return;
        }
        if !self.xbox_ui.signed_in {
            let p = &mut self.painter;
            p.text(window, "Xbox Cloud Gaming", MARGIN, 72.0, 52.0, TEXT, true, Align::Left);
            p.text(window, "Sign in with your Microsoft account", MARGIN, 290.0, 40.0, TEXT, true, Align::Left);
            p.text(window, "On another device, open:", MARGIN, 390.0, 30.0, DIM, false, Align::Left);
            let uri = p.fit(&self.xbox_ui.uri, 34.0, true, CANVAS_W - 2.0 * MARGIN);
            p.text(window, &uri, MARGIN, 444.0, 34.0, ACCENT, true, Align::Left);
            if !self.xbox_ui.code.is_empty() {
                p.text(window, "Enter this code:", MARGIN, 540.0, 30.0, DIM, false, Align::Left);
                p.round_rect(window, Rect::new(MARGIN, 590.0, 420.0, 110.0), 16.0, PANEL);
                p.text(window, &self.xbox_ui.code, MARGIN + 210.0, 605.0, 56.0, ACCENT, true, Align::Center);
            }
            footer(p, window, if TV { "OK  Sign in     Back  GeForce NOW" } else { "Enter  Sign in     Esc  GeForce NOW" });
            return;
        }
        std::mem::swap(&mut self.library, &mut self.xbox_library);
        self.draw_library(window);
        if !self.xbox_ui.status.is_empty()
            && self.xbox_ui.status != format!("{} games", self.xbox_ui.titles.len())
        {
            let status = self.painter.fit(&self.xbox_ui.status, 20.0, false, 800.0);
            self.painter.text(window, &status, CANVAS_W - MARGIN, 190.0, 20.0, DIM, false, Align::Right);
        }
        std::mem::swap(&mut self.library, &mut self.xbox_library);
    }

    fn draw_preparing_xbox(&mut self, window: &mut Window) {
        let t = self.clock.elapsed().as_secs_f32();
        let panel = Rect::new(CANVAS_W / 2.0 - 470.0, 340.0, 940.0, 380.0);
        self.painter.round_rect(window, panel, 28.0, [14, 15, 18, 220]);
        self.painter.halo(window, panel, 28.0, 3.0, ACCENT);
        self.painter.text(window, "Preparing your game", CANVAS_W / 2.0, 402.0, 48.0, TEXT, true, Align::Center);
        let title = self.painter.fit(&self.xbox_ui.preparing_title, 30.0, false, 800.0);
        self.painter.text(window, &title, CANVAS_W / 2.0, 480.0, 30.0, DIM, false, Align::Center);
        spinner(&mut self.painter, window, CANVAS_W / 2.0, 590.0, t);
        self.painter.text(window, "Connecting to Xbox Cloud Gaming", CANVAS_W / 2.0, 650.0, 24.0, DIM, false, Align::Center);
    }

    fn account(&mut self, progress: account::Progress) {
        match progress {
            account::Progress::Starting(status) => self.screen = Screen::Starting(status),
            account::Progress::SignIn { code, uri, uri_complete } => {
                let qr = crate::qr::pixels(if uri_complete.is_empty() { &uri } else { &uri_complete });
                self.screen = Screen::SignIn { code, uri, qr, texture: None };
            }
            account::Progress::SignedIn { core, user, scope, sign_out } => {
                self.current_region.clear();
                self.current_region_loaded = false;
                self.core = Some(core);
                self.load_current_region();
                self.user = user;
                self.scope = scope;
                self.sign_out = Some(sign_out);
                self.screen = Screen::Starting("Loading your library".into());
            }
            account::Progress::Library(games) => {
                self.library.set_games(games);
                self.screen = Screen::Library;
            }
            account::Progress::Genres(names) => self.library.set_genre_names(names),
            account::Progress::Failed(message) => {
                if !self.quitting {
                    self.screen = Screen::Fatal;
                    self.menu = Some(Menu::new("Something went wrong", message, vec![("Exit".into(), Action::Exit)], Action::Exit));
                } else {
                    self.exit = true;
                }
            }
        }
    }

    fn session_progress(&mut self, progress: session::Progress, input: &mut InputCapture) {
        use session::Progress;
        match progress {
            Progress::Status(text) => {
                if let Screen::Launching { status, queue, .. } = &mut self.screen {
                    *status = text;
                    *queue = None;
                }
            }
            Progress::Queue(position) => {
                if let Screen::Launching { queue, .. } = &mut self.screen {
                    *queue = Some(position);
                }
            }
            Progress::Conflict { app_id, reply } => {
                if self.quitting {
                    let _ = reply.send(Takeover::Cancel);
                    return;
                }
                let running = self
                    .library
                    .games
                    .iter()
                    .find(|g| g.has_id(&app_id))
                    .map_or_else(|| "Another game".to_owned(), |g| g.title.clone());
                let wanted = match &self.screen {
                    Screen::Launching { title, .. } => title.clone(),
                    _ => "this game".into(),
                };
                self.takeover = Some(reply);
                self.menu = Some(conflict_menu(&running, &wanted));
            }
            Progress::Profile(profile) => {
                if let Some((width, height)) = profile.resolution.split_once('x') {
                    if let (Ok(width), Ok(height)) = (width.parse(), height.parse()) {
                        input.set_stream_size(width, height);
                    }
                }
                self.profile = Some(profile);
            }
            // update() takes stats first, so they do not repaint the screen.
            Progress::Stats(_) => {}
            Progress::Started => {
                self.bluetooth.send(Command::Streaming(true));
                self.screen = Screen::Streaming { first_frame: false, hint_until: Instant::now() + HINT_FOR };
            }
            Progress::FirstFrame => {
                if let Screen::Streaming { first_frame, hint_until } = &mut self.screen {
                    *first_frame = true;
                    *hint_until = Instant::now() + HINT_FOR;
                }
            }
            Progress::MenuRequested => {
                if self.stream_has_input() {
                    self.open_stream_menu(input);
                }
            }
            Progress::Ended(error) => {
                self.bluetooth.send(Command::Streaming(false));
                self.session = None;
                self.takeover = None;
                self.profile = None;
                self.stats = None;
                self.close_keyboard();
                self.video_reset = true;
                input.release();
                if self.quitting {
                    self.exit = true;
                    return;
                }
                self.screen = Screen::Library;
                self.menu = error.map(|message| {
                    Menu::new("The session ended", message, vec![("OK".into(), Action::CloseMenu)], Action::CloseMenu)
                });
            }
        }
    }

    fn open_stream_menu(&mut self, input: &mut InputCapture) {
        self.close_keyboard();
        input.release();
        self.menu = Some(self.stream_menu());
        self.dirty = true;
    }

    fn stream_menu(&self) -> Menu {
        let stats = if self.stats_visible { "Hide statistics" } else { "Show statistics" };
        Menu::new(
            "",
            "",
            vec![
                ("Back to the game".into(), Action::CloseMenu),
                ("Keyboard".into(), Action::OpenKeyboard),
                (stats.into(), Action::ToggleStats),
                ("End session".into(), Action::EndSession),
            ],
            Action::CloseMenu,
        )
    }

    /// Everything but controller hot-plug and quit, which the main loop owns.
    pub fn event(&mut self, event: InputEvent, input: &mut InputCapture, window: &Window) {
        if self.passcode_gate.is_some() {
            self.passcode_event(event, window);
            return;
        }
        if matches!(self.screen, Screen::Xbox) && self.xbox_ui.streaming {
            if self.menu.is_some() {
                match event {
                    InputEvent::ControllerButton { button: 0, pressed: true, .. } => {
                        self.nav(Nav::Select);
                        return;
                    }
                    InputEvent::ControllerButton { button: 1, pressed: true, .. } => {
                        self.nav(Nav::Back);
                        return;
                    }
                    InputEvent::ControllerButton { .. } | InputEvent::ControllerAxis { .. } => return,
                    InputEvent::FocusLost | InputEvent::Background => {
                        self.xbox_ui.exit_chord.reset();
                        self.xbox.reset_input();
                        return;
                    }
                    _ => {}
                }
            }
            match event {
                InputEvent::ControllerButton { button, pressed, .. } => {
                    self.xbox.button(button, pressed);
                    return;
                }
                InputEvent::ControllerAxis { axis, value, .. } => {
                    self.xbox.axis(axis, value);
                    return;
                }
                InputEvent::FocusLost | InputEvent::Background => {
                    self.xbox_ui.exit_chord.reset();
                    self.xbox.reset_input();
                    return;
                }
                InputEvent::Key { scancode, keycode, pressed, repeat, .. } => {
                    if is_remote_back(scancode, keycode) {
                        return;
                    }
                    if matches!(scancode, SCANCODE_ESCAPE | SCANCODE_BACKSPACE) {
                        if !repeat && self.xbox_ui.exit_chord.update(scancode, pressed) {
                            self.menu = Some(Menu::new(
                                "Exit Game?",
                                "Return to the Xbox Cloud Gaming library?",
                                vec![
                                    ("Exit to Xbox library".into(), Action::XboxExit),
                                    ("Keep playing".into(), Action::CloseMenu),
                                ],
                                Action::CloseMenu,
                            ));
                        }
                        return;
                    }
                    if repeat {
                        return;
                    }
                    match scancode {
                        SCANCODE_UP => self.xbox.button(11, pressed),
                        SCANCODE_DOWN => self.xbox.button(12, pressed),
                        SCANCODE_LEFT => self.xbox.button(13, pressed),
                        SCANCODE_RIGHT => self.xbox.button(14, pressed),
                        SCANCODE_RETURN | SCANCODE_KP_ENTER | SCANCODE_SPACE => self.xbox.button(0, pressed),
                        _ => {}
                    }
                    return;
                }
                _ => {}
            }
        }
        if self.stream_has_input() && self.keyboard.is_some() {
            match event {
                InputEvent::Text(text) => input.type_text(text.as_str()),
                InputEvent::Key { scancode, keycode, pressed: true, repeat, .. } => {
                    if is_remote_back(scancode, keycode) || scancode == SCANCODE_ESCAPE {
                        self.close_keyboard();
                    } else if is_editing_key(scancode) {
                        input.type_key(scancode);
                    } else if is_remote_key(scancode, keycode, KEYCODE_GREEN) && !repeat {
                        self.close_keyboard();
                    }
                }
                // Typed characters arrive as text; their key presses would type them twice.
                InputEvent::Key { .. } => {}
                _ => input.handle(event, window.size()),
            }
            return;
        }
        if self.stream_has_input() {
            if let InputEvent::Key { scancode, keycode, pressed, repeat, .. } = event {
                if is_remote_key(scancode, keycode, KEYCODE_GREEN) {
                    if pressed && !repeat {
                        self.act(Action::OpenKeyboard);
                    }
                    return;
                }
                if is_remote_key(scancode, keycode, KEYCODE_BLUE) {
                    if !repeat {
                        input.handle(InputEvent::MouseButton { button: 3, pressed }, window.size());
                    }
                    return;
                }
                if is_remote_key(scancode, keycode, KEYCODE_RED) || scancode == SCANCODE_F3 {
                    if pressed && !repeat {
                        self.act(Action::ToggleStats);
                    }
                    return;
                }
            }
            let wants_menu = match event {
                InputEvent::Key { scancode, keycode, pressed: true, .. } if is_remote_back(scancode, keycode) => true,
                InputEvent::Key { scancode: SCANCODE_ESCAPE, pressed: true, .. } => !TV && !input.is_captured(),
                _ => false,
            };
            if wants_menu {
                self.open_stream_menu(input);
            } else {
                let captured = input.is_captured();
                input.handle(event, window.size());
                if input.is_captured() != captured {
                    self.dirty = true;
                }
            }
            return;
        }
        if matches!(self.screen, Screen::Library) && self.menu.is_none() && self.notes.is_none() {
            if self.keyboard.is_some() {
                self.library_typing(event);
                return;
            }
        }
        if matches!(self.screen, Screen::Xbox) && self.menu.is_none() && self.keyboard.is_some() {
            std::mem::swap(&mut self.library, &mut self.xbox_library);
            self.library_typing(event);
            std::mem::swap(&mut self.library, &mut self.xbox_library);
            return;
        }
        if matches!(self.screen, Screen::Library | Screen::Xbox) && self.menu.is_none() && self.notes.is_none() && self.keyboard.is_none() {
            let play = match event {
                InputEvent::Key { scancode, keycode, pressed: true, repeat: false, .. } => is_remote_key(scancode, keycode, KEYCODE_GREEN),
                InputEvent::ControllerButton { button: 2, pressed: true, .. } => true,
                _ => false,
            };
            if play {
                self.library_play();
                return;
            }
        }
        match event {
            InputEvent::MouseMotion { x, y, .. } => {
                self.mouse = self.painter.to_canvas(window, x, y);
                self.hover();
            }
            InputEvent::MouseButton { button: 1, pressed: true } => self.click(),
            InputEvent::MouseWheel { y, flipped, .. } if y != 0 => {
                let y = if flipped { -y } else { y };
                self.nav(if y > 0 { Nav::Up } else { Nav::Down });
            }
            InputEvent::FocusLost | InputEvent::FocusGained => self.dirty = true,
            _ => {
                if let Some(nav) = self.nav_of(event) {
                    self.nav(nav);
                }
            }
        }
    }

    fn nav_of(&mut self, event: InputEvent) -> Option<Nav> {
        match event {
            InputEvent::Key { scancode, keycode, pressed: true, repeat, .. } => match scancode {
                SCANCODE_UP => Some(Nav::Up),
                SCANCODE_DOWN => Some(Nav::Down),
                SCANCODE_LEFT => Some(Nav::Left),
                SCANCODE_RIGHT => Some(Nav::Right),
                SCANCODE_RETURN | SCANCODE_KP_ENTER | SCANCODE_SPACE if !repeat => Some(Nav::Select),
                SCANCODE_ESCAPE | SCANCODE_BACKSPACE if !repeat => Some(Nav::Back),
                _ if is_remote_back(scancode, keycode) && !repeat => Some(Nav::Back),
                _ => None,
            },
            InputEvent::ControllerButton { button, pressed: true, .. } => match button {
                0 => Some(Nav::Select),
                1 => Some(Nav::Back),
                11 => Some(Nav::Up),
                12 => Some(Nav::Down),
                13 => Some(Nav::Left),
                14 => Some(Nav::Right),
                _ => None,
            },
            InputEvent::ControllerAxis { axis: axis @ (0 | 1), value, .. } => {
                let direction = if value > STICK_THRESHOLD {
                    1
                } else if value < -STICK_THRESHOLD {
                    -1
                } else {
                    0
                };
                let held = if axis == 0 { &mut self.stick.0 } else { &mut self.stick.1 };
                if *held == direction {
                    return None;
                }
                *held = direction;
                match (axis, direction) {
                    (0, 1) => Some(Nav::Right),
                    (0, -1) => Some(Nav::Left),
                    (1, 1) => Some(Nav::Down),
                    (1, -1) => Some(Nav::Up),
                    _ => None,
                }
            }
            _ => None,
        }
    }

    fn nav(&mut self, nav: Nav) {
        self.dirty = true;
        if self.passcode_gate.is_some() {
            self.passcode_nav(nav);
            return;
        }
        if let Some(menu) = &mut self.menu {
            match nav {
                Nav::Up => menu.focus = menu.focus.saturating_sub(1),
                Nav::Down => menu.focus = (menu.focus + 1).min(menu.items.len().saturating_sub(1)),
                Nav::Select => {
                    let action = menu.items.get(menu.focus).map(|(_, a)| a.clone());
                    if let Some(action) = action {
                        self.act(action);
                    }
                }
                Nav::Back => {
                    let back = menu.back.clone();
                    self.act(back);
                }
                Nav::Left | Nav::Right => {}
            }
            return;
        }
        if self.notes.is_some() {
            self.notes_nav(nav);
            return;
        }
        match &self.screen {
            Screen::Library => self.library_nav(nav),
            Screen::Xbox => self.xbox_nav(nav),
            Screen::Controllers => self.controllers_nav(nav),
            Screen::Settings => self.settings_nav(nav),
            Screen::Launching { .. } if nav == Nav::Back => self.act(Action::EndSession),
            Screen::SignIn { .. } | Screen::Starting(_) if nav == Nav::Back => self.menu = Some(exit_menu()),
            _ => {}
        }
    }

    fn act(&mut self, action: Action) {
        self.dirty = true;
        self.menu = None;
        match action {
            Action::CloseMenu => {}
            Action::ToggleStats => self.stats_visible = !self.stats_visible,
            Action::OpenKeyboard => self.open_keyboard(),
            Action::EndSession => {
                if let Some(handle) = &self.session {
                    handle.end();
                    self.screen = Screen::Ending("Ending your session".into());
                }
                if let Some(reply) = self.takeover.take() {
                    let _ = reply.send(Takeover::Cancel);
                }
            }
            Action::XboxExit => {
                self.xbox.stop();
                self.xbox_ui.launching = false;
                self.xbox_ui.streaming = false;
                self.xbox_ui.first_frame = false;
                self.xbox_ui.status = "Returned to the Xbox game list.".into();
            }
            Action::SetRegion(region) => self.save_region(region),
            Action::RegionPage(page) => {
                self.region_page = page;
                self.show_region_menu();
            }
            Action::Takeover(choice) => {
                if let Some(reply) = self.takeover.take() {
                    let _ = reply.send(choice);
                }
                if choice == Takeover::Cancel {
                    self.screen = Screen::Ending("Cancelling".into());
                }
            }
            Action::Bluetooth(command) => self.bluetooth.send(command),
            Action::SignOut => {
                if let Some(sign_out) = self.sign_out.take()
                    && sign_out.send(()).is_ok()
                {
                    (self.core, self.scope) = (None, Value::Null);
                    self.user.clear();
                    self.library.clear();
                    self.screen = Screen::Starting("Signing out".into());
                }
            }
            Action::Exit => self.request_quit(),
        }
    }

    fn launch(&mut self, game: &Game) {
        let (Some(core), Some(variant)) = (self.core.clone(), game.launch_variant()) else {
            self.menu = Some(Menu::new(
                "Can't start this game",
                "GeForce NOW lists no playable store version of it.",
                vec![("OK".into(), Action::CloseMenu)],
                Action::CloseMenu,
            ));
            return;
        };
        let launch = session::Launch {
            variant: variant.id.clone(),
            catalog_app_id: game.app_id.clone(),
            title: game.title.clone(),
            scope: self.scope.clone(),
            settings: self.stream_settings.clone(),
        };
        println!("launching {} ({} variant {})", game.title, variant.store, variant.id);
        self.session = Some(session::start(core, self.runtime.clone(), launch, self.updates.clone()));
        self.screen = Screen::Launching { title: game.title.clone(), status: "Starting".into(), queue: None };
    }

    fn menu_buttons(&self) -> Vec<Rect> {
        let Some(menu) = &self.menu else { return Vec::new() };
        let layout = self.menu_layout(menu);
        (0..menu.items.len()).map(|i| Rect::new(layout.x + 48.0, layout.buttons_y + i as f32 * 84.0, layout.w - 96.0, 68.0)).collect()
    }

    fn hover(&mut self) {
        let (x, y) = self.mouse;
        if self.menu.is_some() {
            if let Some(index) = self.menu_buttons().iter().position(|r| r.contains(x, y)) {
                let menu = self.menu.as_mut().expect("checked");
                if menu.focus != index {
                    menu.focus = index;
                    self.dirty = true;
                }
            }
            return;
        }
        if self.notes.is_some() {
            return;
        }
        if matches!(self.screen, Screen::Library) {
            self.library_hover();
        }
        if matches!(self.screen, Screen::Settings) {
            let hit = (0..self.setting_rows().len()).find(|&i| settings_row_rect(i).contains(x, y));
            if let Some(index) = hit.filter(|&i| i != self.settings_focus) {
                self.settings_focus = index;
                self.dirty = true;
            }
        }
        if matches!(self.screen, Screen::Controllers) {
            let hit = self.controller_rows().into_iter().position(|row| row.rect.contains(x, y));
            if let Some(index) = hit.filter(|&i| i != self.controllers_focus) {
                self.controllers_focus = index;
                self.dirty = true;
            }
        }
    }

    fn click(&mut self) {
        self.dirty = true;
        let (x, y) = self.mouse;
        if let Some(menu) = &self.menu {
            if let Some(index) = self.menu_buttons().iter().position(|r| r.contains(x, y)) {
                let action = menu.items[index].1.clone();
                self.act(action);
            }
            return;
        }
        if self.notes.is_some() {
            self.notes_click();
            return;
        }
        if matches!(self.screen, Screen::Library) {
            self.library_click();
            return;
        }
        if matches!(self.screen, Screen::Settings) {
            if let Some(index) = (0..self.setting_rows().len()).find(|&i| settings_row_rect(i).contains(x, y)) {
                self.settings_focus = index;
                let (left, right) = settings_arrow_rects(index);
                self.settings_nav(if left.contains(x, y) {
                    Nav::Left
                } else if right.contains(x, y) {
                    Nav::Right
                } else {
                    Nav::Select
                });
            }
            return;
        }
        if matches!(self.screen, Screen::Controllers) {
            if let Some(index) = self.controller_rows().into_iter().position(|row| row.rect.contains(x, y)) {
                self.controllers_focus = index;
                self.controllers_nav(Nav::Select);
            }
            return;
        }
    }

    /// Advances animations; true while something on screen is moving.
    fn animate(&mut self) -> bool {
        let mut moving = matches!(self.screen, Screen::Starting(_) | Screen::Launching { .. } | Screen::Ending(_));
        moving |= matches!(self.screen, Screen::Controllers) && self.controllers_busy();
        if matches!(self.screen, Screen::Xbox) {
            if let Some(until) = self.xbox_ui.intro_until {
                if Instant::now() < until {
                    moving = true;
                } else {
                    self.xbox_ui.intro_until = None;
                    self.dirty = true;
                }
            }
            moving |= self.xbox_ui.launching || self.xbox_ui.streaming && !self.xbox_ui.first_frame;
            if !self.xbox_ui.streaming && !self.xbox_ui.launching {
                moving |= self.xbox_library.follow_selection();
            }
        }
        if let Screen::Streaming { hint_until, .. } = self.screen {
            // The hint and notice are static: one repaint to show them (via dirty) and one when
            // they expire, rather than recompositing the plane over the video every frame.
            let now = Instant::now();
            let expired_unseen = |until: Instant| now >= until && self.last_render < until;
            moving |= expired_unseen(hint_until);
            moving |= self.notice.as_ref().is_some_and(|(_, until)| expired_unseen(*until));
        }
        if matches!(self.screen, Screen::Library) {
            moving |= self.library_moving();
        }
        moving
    }

    /// Draws a frame when anything changed. `video` is whether the simulator has a picture to
    /// show under the UI; `captured` whether the stream currently owns keyboard and mouse.
    pub fn render(&mut self, window: &mut Window, video: bool, captured: bool) -> bool {
        let moving = self.animate();
        let shoot = self.screenshot.as_ref().is_some_and(|(at, _)| Instant::now() >= *at);
        if !self.dirty && !moving && !shoot {
            return false;
        }
        self.dirty = false;
        self.last_render = Instant::now();
        self.painter.begin(window);
        match self.screen {
            Screen::Streaming { .. } if video => window.draw_video(),
            Screen::Streaming { .. } => window.clear(CLEAR),
            // Xbox video is rendered by NDL beneath this SDL window on webOS. Never draw the
            // simulator video texture or an opaque clear over that hardware plane.
            Screen::Xbox if self.xbox_ui.streaming => window.clear(CLEAR),
            _ => window.clear(BACKGROUND),
        }
        self.draw_screen(window, captured);
        if self.stats_visible && self.is_streaming() {
            self.draw_stats(window);
        }
        self.draw_notes(window);
        self.draw_menu(window);
        if shoot {
            self.save_screenshot(window);
        }
        window.present();
        true
    }

    fn save_screenshot(&mut self, window: &mut Window) {
        let Some((_, path)) = self.screenshot.take() else { return };
        match window.read_pixels() {
            Ok((w, h, pixels)) => match image::save_buffer(&path, &pixels, w, h, image::ColorType::Rgba8) {
                Ok(()) => println!("screenshot: {}", path.display()),
                Err(error) => eprintln!("screenshot {}: {error}", path.display()),
            },
            Err(error) => eprintln!("screenshot: {error}"),
        }
        self.request_quit();
    }

    fn draw_screen(&mut self, window: &mut Window, captured: bool) {
        if self.passcode_gate.is_some() {
            self.draw_passcode(window);
            return;
        }
        let p = &mut self.painter;
        let t = self.clock.elapsed().as_secs_f32();
        match &mut self.screen {
            Screen::Starting(status) | Screen::Ending(status) => {
                let status = status.clone();
                brand(p, window);
                spinner(p, window, CANVAS_W / 2.0, 500.0, t);
                p.text(window, &status, CANVAS_W / 2.0, 580.0, 34.0, DIM, false, Align::Center);
            }

            Screen::Fatal => brand(p, window),
            Screen::SignIn { code, uri, qr, texture } => {
                if texture.is_none() {
                    if let Some((side, pixels)) = qr.as_ref() {
                        *texture = window.texture(*side, *side, pixels).ok();
                    }
                }
                let (code, uri) = (code.clone(), uri.clone());
                brand(p, window);
                p.text(window, "Sign in to GeForce NOW", 240.0, 260.0, 56.0, TEXT, true, Align::Left);
                p.text(window, "1. On your phone or computer, go to", 240.0, 380.0, 32.0, DIM, false, Align::Left);
                p.text(window, &uri, 240.0, 430.0, 40.0, TEXT, true, Align::Left);
                p.text(window, "2. Enter this code", 240.0, 530.0, 32.0, DIM, false, Align::Left);
                let box_w = p.text_width(&code, 72.0, true) + 96.0;
                p.round_rect(window, Rect::new(240.0, 590.0, box_w, 130.0), 16.0, PANEL);
                p.text(window, &code, 240.0 + box_w / 2.0, 610.0, 72.0, ACCENT, true, Align::Center);
                p.text(window, "Or scan the code with your phone.", 240.0, 790.0, 28.0, DIM, false, Align::Left);
                let qr_rect = Rect::new(1220.0, 260.0, 460.0, 460.0);
                p.round_rect(window, qr_rect.inset(-16.0), 20.0, [255, 255, 255, 255]);
                if let Some(texture) = texture.as_ref() {
                    p.image(window, texture, qr_rect, 255);
                }
                spinner(p, window, 1450.0, 830.0, t);
                p.text(window, "Waiting for you to sign in", 1450.0, 880.0, 26.0, DIM, false, Align::Center);
            }
            Screen::Library => self.draw_library(window),
            Screen::Xbox => self.draw_xbox(window),
            Screen::Controllers => self.draw_controllers(window),
            Screen::Settings => self.draw_settings(window),
            Screen::Launching { title, status, queue } => {
                let (title, status, queue) = (title.clone(), status.clone(), *queue);
                brand(p, window);
                p.text(window, &p.fit(&title, 60.0, true, 1500.0), CANVAS_W / 2.0, 330.0, 60.0, TEXT, true, Align::Center);
                spinner(p, window, CANVAS_W / 2.0, 520.0, t);
                match queue {
                    Some(position) => {
                        p.text(window, &format!("You're number {position} in the queue"), CANVAS_W / 2.0, 610.0, 40.0, ACCENT, true, Align::Center);
                        p.text(window, "Your game starts automatically when a seat is free.", CANVAS_W / 2.0, 670.0, 28.0, DIM, false, Align::Center);
                    }
                    None => p.text(window, &status, CANVAS_W / 2.0, 610.0, 34.0, DIM, false, Align::Center),
                }
                footer(p, window, "Back  Cancel");
            }
            Screen::Streaming { first_frame, hint_until } => {
                let (first_frame, hint) = (*first_frame, Instant::now() < *hint_until);
                if !first_frame {
                    p.text(window, "Starting the stream", CANVAS_W / 2.0, 600.0, 34.0, DIM, false, Align::Center);
                }
                let notice = self.notice.as_ref().filter(|(_, until)| Instant::now() < *until).map(|(text, _)| text.as_str());
                let keyboard = self.keyboard.is_some().then_some(if TV {
                    "Typing goes to the game  ·  Back closes the keyboard"
                } else {
                    "Typing goes to the game  ·  Esc to stop"
                });
                let hint = if let Some(text) = notice.or(keyboard) {
                    Some(text)
                } else if !TV && !captured && self.menu.is_none() {
                    Some("Click the picture to play  ·  Esc for the menu")
                } else if hint && self.menu.is_none() {
                    Some(if TV {
                        "Back: menu  ·  Red: statistics  ·  Green: keyboard  ·  Blue: right click"
                    } else {
                        "Ctrl+Alt gives you the mouse back  ·  F3 for statistics"
                    })
                } else {
                    None
                };
                if let Some(hint) = hint {
                    let w = p.text_width(hint, 28.0, false) + 64.0;
                    p.round_rect(window, Rect::new((CANVAS_W - w) / 2.0, 40.0, w, 64.0), 32.0, [20, 22, 26, 210]);
                    p.text(window, hint, CANVAS_W / 2.0, 54.0, 28.0, TEXT, false, Align::Center);
                }
            }
        }
    }

    fn passcode_event(&mut self, event: InputEvent, window: &Window) {
        match event {
            InputEvent::Text(text) => {
                if let Some(gate) = &mut self.passcode_gate
                    && gate.keyboard_open
                {
                    for character in text.as_str().chars().filter(char::is_ascii_digit) {
                        if gate.input.len() < 12 {
                            gate.input.push(character);
                        }
                    }
                    self.dirty = true;
                }
            }
            InputEvent::Key { scancode, keycode, pressed: true, repeat, .. } if !repeat => {
                if is_remote_back(scancode, keycode) || scancode == SCANCODE_ESCAPE {
                    if self.passcode_gate.as_ref().is_some_and(|gate| gate.keyboard_open) {
                        self.close_passcode_keyboard();
                    } else {
                        self.cancel_passcode_change();
                    }
                } else if scancode == SCANCODE_BACKSPACE {
                    if let Some(gate) = &mut self.passcode_gate {
                        gate.input.pop();
                    }
                } else if matches!(scancode, SCANCODE_RETURN | SCANCODE_KP_ENTER) {
                    if self.passcode_gate.as_ref().is_some_and(|gate| gate.keyboard_open) {
                        self.close_passcode_keyboard();
                    } else {
                        self.submit_passcode();
                    }
                } else if (b'0' as i32..=b'9' as i32).contains(&keycode) {
                    if let Some(gate) = &mut self.passcode_gate
                        && !gate.keyboard_open
                        && gate.input.len() < 12
                    {
                        gate.input.push(char::from(keycode as u8));
                    }
                } else {
                    let nav = match scancode {
                        SCANCODE_UP => Some(Nav::Up),
                        SCANCODE_DOWN => Some(Nav::Down),
                        SCANCODE_LEFT => Some(Nav::Left),
                        SCANCODE_RIGHT => Some(Nav::Right),
                        _ => None,
                    };
                    if let Some(nav) = nav {
                        self.passcode_nav(nav);
                    }
                }
                self.dirty = true;
            }
            InputEvent::Key { scancode: SCANCODE_UP, pressed: true, repeat: false, .. }
            | InputEvent::ControllerButton { button: 11, pressed: true, .. } => self.passcode_nav(Nav::Up),
            InputEvent::Key { scancode: SCANCODE_DOWN, pressed: true, repeat: false, .. }
            | InputEvent::ControllerButton { button: 12, pressed: true, .. } => self.passcode_nav(Nav::Down),
            InputEvent::Key { scancode: SCANCODE_LEFT, pressed: true, repeat: false, .. }
            | InputEvent::ControllerButton { button: 13, pressed: true, .. } => self.passcode_nav(Nav::Left),
            InputEvent::Key { scancode: SCANCODE_RIGHT, pressed: true, repeat: false, .. }
            | InputEvent::ControllerButton { button: 14, pressed: true, .. } => self.passcode_nav(Nav::Right),
            InputEvent::Key { scancode: SCANCODE_RETURN | SCANCODE_KP_ENTER, pressed: true, repeat: false, .. }
            | InputEvent::ControllerButton { button: 0, pressed: true, .. } => self.passcode_nav(Nav::Select),
            InputEvent::MouseMotion { x, y, .. } => {
                self.mouse = self.painter.to_canvas(window, x, y);
                self.dirty = true;
            }
            InputEvent::MouseButton { button: 1, pressed: true } => {
                let (x, y) = self.mouse;
                if passcode_entry_rect().contains(x, y) {
                    self.passcode_focus(0);
                    self.open_passcode_keyboard();
                } else if passcode_primary_rect().contains(x, y) {
                    self.passcode_focus(1);
                    self.submit_passcode();
                } else if passcode_secondary_rect().contains(x, y) {
                    self.passcode_focus(2);
                    self.secondary_passcode_action();
                }
                self.dirty = true;
            }
            InputEvent::ControllerAxis { .. } => {
                if let Some(nav) = self.nav_of(event) {
                    self.passcode_nav(nav);
                }
            }
            _ => {}
        }
    }

    fn passcode_nav(&mut self, nav: Nav) {
        match nav {
            Nav::Left | Nav::Up => {
                let focus = self.passcode_gate.as_ref().map_or(0, |gate| (gate.focus + 2) % 3);
                self.passcode_focus(focus);
            }
            Nav::Right | Nav::Down => {
                let focus = self.passcode_gate.as_ref().map_or(0, |gate| (gate.focus + 1) % 3);
                self.passcode_focus(focus);
            }
            Nav::Select => match self.passcode_gate.as_ref().map(|gate| gate.focus) {
                Some(0) => self.open_passcode_keyboard(),
                Some(1) => self.submit_passcode(),
                Some(2) => self.secondary_passcode_action(),
                _ => {}
            },
            Nav::Back => {
                if self.passcode_gate.as_ref().is_some_and(|gate| gate.keyboard_open) {
                    self.close_passcode_keyboard();
                } else {
                    self.cancel_passcode_change();
                }
            }
        }
        self.dirty = true;
    }

    fn passcode_focus(&mut self, focus: usize) {
        if let Some(gate) = &mut self.passcode_gate {
            gate.focus = focus.min(2);
        }
    }

    fn open_passcode_keyboard(&mut self) {
        let Some(gate) = &mut self.passcode_gate else { return };
        if !gate.keyboard_open {
            gfn_sdl::start_text_input();
            gate.keyboard_open = true;
        }
    }

    fn close_passcode_keyboard(&mut self) {
        if let Some(gate) = &mut self.passcode_gate
            && gate.keyboard_open
        {
            gate.keyboard_open = false;
            gfn_sdl::stop_text_input();
        }
    }

    fn cancel_passcode_change(&mut self) {
        let Some(gate) = &mut self.passcode_gate else { return };
        if gate.stage != PasscodeStage::Unlock {
            if gate.keyboard_open {
                gfn_sdl::stop_text_input();
            }
            gate.stage = PasscodeStage::Unlock;
            gate.input.clear();
            gate.new_passcode.clear();
            gate.focus = 0;
            gate.keyboard_open = false;
            gate.message.clear();
            self.dirty = true;
        }
    }

    fn secondary_passcode_action(&mut self) {
        let Some(gate) = &mut self.passcode_gate else { return };
        if gate.stage == PasscodeStage::Unlock {
            gate.stage = PasscodeStage::Current;
            gate.input.clear();
            gate.focus = 0;
            gate.message = "Enter your current password to continue.".into();
        } else {
            self.cancel_passcode_change();
        }
    }

    fn submit_passcode(&mut self) {
        let Some(gate) = &mut self.passcode_gate else { return };
        let input = std::mem::take(&mut gate.input);
        gate.message.clear();
        match gate.stage {
            PasscodeStage::Unlock => {
                if gate.store.verify(&input) {
                    if gate.keyboard_open {
                        gfn_sdl::stop_text_input();
                    }
                    self.passcode_gate = None;
                } else {
                    gate.message = "Incorrect password. Try again.".into();
                }
            }
            PasscodeStage::Current => {
                if gate.store.verify(&input) {
                    gate.stage = PasscodeStage::New;
                    gate.message = "Choose a new password with 4 to 12 digits.".into();
                } else {
                    gate.message = "Current password is incorrect.".into();
                }
            }
            PasscodeStage::New => {
                if crate::passcode::valid_passcode(&input) {
                    gate.new_passcode = input;
                    gate.stage = PasscodeStage::Confirm;
                    gate.message = "Enter the new password again to confirm.".into();
                } else {
                    gate.message = "Password must contain 4 to 12 digits.".into();
                }
            }
            PasscodeStage::Confirm => {
                if input == gate.new_passcode {
                    match gate.store.change(&input) {
                        Ok(()) => {
                            if gate.keyboard_open {
                                gfn_sdl::stop_text_input();
                            }
                            self.passcode_gate = None;
                        }
                        Err(error) => gate.message = error,
                    }
                } else {
                    gate.stage = PasscodeStage::New;
                    gate.new_passcode.clear();
                    gate.message = "Passwords did not match. Choose the new password again.".into();
                }
            }
        }
        self.dirty = true;
    }

    fn draw_passcode(&mut self, window: &mut Window) {
        let gate = self.passcode_gate.as_ref().expect("passcode gate is active");
        let prompt = match gate.stage {
            PasscodeStage::Unlock => "Enter your password",
            PasscodeStage::Current => "Enter your current password",
            PasscodeStage::New => "Choose a new password",
            PasscodeStage::Confirm => "Confirm your new password",
        };
        let primary = match gate.stage {
            PasscodeStage::Unlock => "Unlock",
            PasscodeStage::Current => "Continue",
            PasscodeStage::New => "Continue",
            PasscodeStage::Confirm => "Save password",
        };
        let secondary = if gate.stage == PasscodeStage::Unlock { "Change password" } else { "Cancel" };
        let masked = "*".repeat(gate.input.len());
        let message = gate.message.clone();
        let focus = gate.focus;
        let p = &mut self.painter;
        brand(p, window);
        p.text(window, prompt, CANVAS_W / 2.0, 330.0, 52.0, TEXT, true, Align::Center);
        let entry = passcode_entry_rect();
        p.round_rect(window, entry, 18.0, if focus == 0 { BUTTON } else { PANEL });
        if focus == 0 {
            p.halo(window, entry, 18.0, 4.0, ACCENT);
        }
        p.text(window, if masked.is_empty() { "Enter password" } else { &masked }, CANVAS_W / 2.0, entry.y + 26.0, 42.0, if masked.is_empty() { DIM } else { TEXT }, true, Align::Center);
        for (index, (rect, label)) in [
            (passcode_primary_rect(), primary),
            (passcode_secondary_rect(), secondary),
        ]
        .into_iter()
        .enumerate()
        {
            let focused = focus == index + 1;
            p.round_rect(window, rect, 14.0, if focused { ACCENT } else { BUTTON });
            if focused {
                p.halo(window, rect, 14.0, 4.0, ACCENT);
            }
            p.text(window, label, rect.x + rect.w / 2.0, rect.y + 18.0, 30.0, if focused { ON_ACCENT } else { TEXT }, true, Align::Center);
        }
        if !message.is_empty() {
            p.text(window, &message, CANVAS_W / 2.0, 800.0, 28.0, WARN, false, Align::Center);
        }
        p.text(window, "Use OK to type with the TV keyboard; enter digits only.", CANVAS_W / 2.0, 880.0, 26.0, DIM, false, Align::Center);
        footer(p, window, "Left/Right  Choose     OK  Select     Back  Cancel");
    }

    fn draw_stats(&mut self, window: &mut Window) {
        let rows = stats_rows(self.profile.as_ref(), self.stats.as_ref());
        // Below the start hint, which is centred along the top.
        let (x, y, w) = (40.0, 130.0, 620.0);
        let (line, size) = (40.0, 26.0);
        let p = &mut self.painter;
        p.round_rect(window, Rect::new(x, y, w, 32.0 + rows.len() as f32 * line), 16.0, [20, 22, 26, 210]);
        for (i, (label, value, warn)) in rows.iter().enumerate() {
            let row_y = y + 16.0 + i as f32 * line;
            p.text(window, label, x + 24.0, row_y, size, DIM, false, Align::Left);
            let value = p.fit(value, size, true, w - 220.0);
            p.text(window, &value, x + w - 24.0, row_y, size, if *warn { WARN } else { TEXT }, true, Align::Right);
        }
    }

    fn menu_layout(&self, menu: &Menu) -> MenuLayout {
        let w = if menu.qr.is_some() { 1160.0 } else { 820.0 };
        let mut h = 48.0;
        if !menu.title.is_empty() {
            h += 70.0;
        }
        if !menu.message.is_empty() {
            let message_w = if menu.qr.is_some() { w - 96.0 - 340.0 } else { w - 96.0 };
            let message_h = self.painter.paragraph_height(&menu.message, 30.0, message_w);
            h += if menu.qr.is_some() { message_h.max(340.0) + 24.0 } else { message_h + 24.0 };
        }
        let buttons_rel = h;
        h += menu.items.len() as f32 * 84.0 + 32.0;
        let (x, y) = ((CANVAS_W - w) / 2.0, (CANVAS_H - h) / 2.0);
        let qr = menu.qr.as_ref().map(|_| Rect::new(x + w - 48.0 - 300.0, y + 118.0, 300.0, 300.0));
        MenuLayout { x, y, w, h, buttons_y: y + buttons_rel, qr }
    }

    fn draw_menu(&mut self, window: &mut Window) {
        if let Some(menu) = &mut self.menu
            && menu.texture.is_none()
            && let Some((side, pixels)) = &menu.qr
        {
            menu.texture = window.texture(*side, *side, pixels).ok();
        }
        let Some(menu) = &self.menu else { return };
        let layout = self.menu_layout(menu);
        let buttons = self.menu_buttons();
        let p = &mut self.painter;
        p.fill(window, Rect::new(-CANVAS_W, -CANVAS_H, CANVAS_W * 3.0, CANVAS_H * 3.0), SCRIM);
        p.round_rect(window, Rect::new(layout.x, layout.y, layout.w, layout.h), 24.0, PANEL);
        let mut y = layout.y + 48.0;
        if !menu.title.is_empty() {
            p.text(window, &menu.title, layout.x + 48.0, y, 40.0, TEXT, true, Align::Left);
            y += 70.0;
        }
        if !menu.message.is_empty() {
            let message_w = if layout.qr.is_some() { layout.w - 96.0 - 340.0 } else { layout.w - 96.0 };
            p.paragraph(window, &menu.message, Rect::new(layout.x + 48.0, y, message_w, 400.0), 30.0, DIM, Align::Left);
        }
        if let Some(qr) = layout.qr {
            p.round_rect(window, qr.inset(-12.0), 16.0, [255, 255, 255, 255]);
            if let Some(texture) = menu.texture.as_ref() {
                p.image(window, texture, qr, 255);
            }
            p.text(window, "Scan with your phone", qr.x + qr.w / 2.0, qr.y + qr.h + 24.0, 22.0, DIM, false, Align::Center);
        }
        for (i, ((label, _), rect)) in menu.items.iter().zip(buttons).enumerate() {
            let focused = i == menu.focus;
            p.round_rect(window, rect, 14.0, if focused { ACCENT } else { BUTTON });
            let label = p.fit(label, 30.0, true, rect.w - 48.0);
            p.text(window, &label, rect.x + rect.w / 2.0, rect.y + 15.0, 30.0, if focused { ON_ACCENT } else { TEXT }, true, Align::Center);
        }
    }
}

/// The TV's on-screen keyboard, while we have it up.
struct Keyboard {
    opened: Instant,
    /// The TV has reported the panel on screen at least once.
    seen: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasscodeStage {
    Unlock,
    Current,
    New,
    Confirm,
}

struct PasscodeGate {
    store: crate::passcode::Store,
    stage: PasscodeStage,
    input: String,
    new_passcode: String,
    focus: usize,
    keyboard_open: bool,
    message: String,
}

impl PasscodeGate {
    fn new(store: crate::passcode::Store) -> Self {
        Self {
            store,
            stage: PasscodeStage::Unlock,
            input: String::new(),
            new_passcode: String::new(),
            focus: 0,
            keyboard_open: false,
            message: String::new(),
        }
    }
}

fn passcode_entry_rect() -> Rect {
    Rect::new(CANVAS_W / 2.0 - 300.0, 440.0, 600.0, 92.0)
}

fn passcode_primary_rect() -> Rect {
    Rect::new(CANVAS_W / 2.0 - 300.0, 600.0, 280.0, 76.0)
}

fn passcode_secondary_rect() -> Rect {
    Rect::new(CANVAS_W / 2.0 + 20.0, 600.0, 280.0, 76.0)
}

#[derive(Default)]
struct XboxUi {
    code: String,
    uri: String,
    status: String,
    titles: Vec<Title>,
    preparing_title: String,
    intro_until: Option<Instant>,
    signed_in: bool,
    launching: bool,
    streaming: bool,
    first_frame: bool,
    exit_chord: ExitChord,
}

#[derive(Default)]
struct ExitChord {
    escape: bool,
    backspace: bool,
}

impl ExitChord {
    fn update(&mut self, scancode: i32, pressed: bool) -> bool {
        match scancode {
            SCANCODE_ESCAPE => self.escape = pressed,
            SCANCODE_BACKSPACE => self.backspace = pressed,
            _ => return false,
        }
        pressed && self.escape && self.backspace
    }

    fn reset(&mut self) {
        *self = Self::default();
    }
}

impl App {
    /// For the game during a stream, or for the library's search field.
    fn open_keyboard(&mut self) {
        if self.keyboard.is_some() || !(self.is_streaming() || matches!(self.screen, Screen::Library | Screen::Xbox) && !self.xbox_ui.streaming) {
            return;
        }
        println!("keyboard: open (screen keyboard support={})", gfn_sdl::has_screen_keyboard());
        gfn_sdl::start_text_input();
        self.keyboard = Some(Keyboard { opened: Instant::now(), seen: false });
        self.dirty = true;
    }

    fn close_keyboard(&mut self) {
        if self.keyboard.take().is_some() {
            gfn_sdl::stop_text_input();
            self.dirty = true;
        }
    }

    /// Notices when the TV takes its keyboard down by itself, or never puts it up. Once per
    /// main-loop iteration.
    pub fn poll_keyboard(&mut self, window: &Window) {
        if !TV {
            return;
        }
        let Some(keyboard) = &mut self.keyboard else { return };
        let shown = window.screen_keyboard_shown();
        if shown && !keyboard.seen {
            keyboard.seen = true;
            println!("keyboard: shown");
        } else if !shown && keyboard.seen {
            println!("keyboard: closed by the TV");
            self.close_keyboard();
        } else if !shown && keyboard.opened.elapsed() > KEYBOARD_APPEARS_WITHIN {
            println!("keyboard: did not appear (window focus={})", window.has_input_focus());
            self.close_keyboard();
            self.notice = Some(("The TV's keyboard didn't open".into(), Instant::now() + NOTICE_FOR));
        }
    }
}

const LIST_X: f32 = 800.0;
const LIST_W: f32 = CANVAS_W - MARGIN - LIST_X;
const LIST_TOP: f32 = 180.0;
const LIST_BOTTOM: f32 = 990.0;
const ROW_STEP: f32 = 100.0;
const ROW_INNER: f32 = 84.0;

#[derive(Debug, Clone)]
enum Item {
    Device(bluetooth::Device),
    Search,
}

struct Row {
    rect: Rect,
    item: Item,
}

/// Section headings and placeholders between the rows.
struct Label {
    text: &'static str,
    y: f32,
    heading: bool,
}

impl App {
    fn open_controllers(&mut self) {
        self.bluetooth.send(Command::Open);
        self.controllers_focus = 0;
        self.screen = Screen::Controllers;
        self.dirty = true;
    }

    fn controllers_nav(&mut self, nav: Nav) {
        let rows = self.controller_rows();
        let last = rows.len().saturating_sub(1);
        match nav {
            Nav::Up => self.controllers_focus = self.controllers_focus.saturating_sub(1),
            Nav::Down => self.controllers_focus = (self.controllers_focus + 1).min(last),
            Nav::Back => {
                self.bluetooth.send(Command::Close);
                self.screen = Screen::Library;
            }
            Nav::Select => match rows.into_iter().nth(self.controllers_focus).map(|row| row.item) {
                Some(Item::Search) => self.bluetooth.send(Command::Search),
                Some(Item::Device(device)) => self.select_device(device),
                None => {}
            },
            Nav::Left | Nav::Right => {}
        }
    }

    fn select_device(&mut self, device: bluetooth::Device) {
        let address = device.address.clone();
        let paired = self.controllers.paired.iter().any(|d| d.address == address);
        if !paired {
            if matches!(device.status, Status::Nearby | Status::Failed(_)) {
                self.bluetooth.send(Command::Pair(address));
            }
            return;
        }
        let first = match device.status {
            Status::Connected => ("Disconnect".to_owned(), Action::Bluetooth(Command::Disconnect(address.clone()))),
            Status::Paired | Status::Failed(_) => ("Connect".to_owned(), Action::Bluetooth(Command::Connect(address.clone()))),
            _ => return,
        };
        self.menu = Some(Menu::new(
            device.name,
            "",
            vec![first, ("Forget".into(), Action::Bluetooth(Command::Forget(address))), ("Cancel".into(), Action::CloseMenu)],
            Action::CloseMenu,
        ));
    }

    fn controller_layout(&self) -> (Vec<Row>, Vec<Label>) {
        let snapshot = &self.controllers;
        let mut rows = Vec::new();
        let mut labels = Vec::new();
        let mut y = LIST_TOP;
        let section = |rows: &mut Vec<Row>, labels: &mut Vec<Label>, y: &mut f32, title, devices: &[bluetooth::Device], empty| {
            labels.push(Label { text: title, y: *y, heading: true });
            *y += 56.0;
            if devices.is_empty() {
                labels.push(Label { text: empty, y: *y, heading: false });
                *y += 64.0;
            }
            for device in devices {
                rows.push(Row { rect: Rect::new(LIST_X, *y, LIST_W, ROW_INNER), item: Item::Device(device.clone()) });
                *y += ROW_STEP;
            }
            *y += 24.0;
        };
        section(&mut rows, &mut labels, &mut y, "Your controllers", &snapshot.paired, "None paired yet");
        let empty = if snapshot.searching { "Looking for devices in pairing mode…" } else { "Nothing found" };
        section(&mut rows, &mut labels, &mut y, "Nearby", &snapshot.nearby, empty);
        if !snapshot.searching && snapshot.unavailable.is_none() {
            rows.push(Row { rect: Rect::new(LIST_X, y, 360.0, 68.0), item: Item::Search });
        }
        // Keep the focused row on screen.
        let focus = self.controllers_focus.min(rows.len().saturating_sub(1));
        let scroll = rows.get(focus).map_or(0.0, |row| (row.rect.y + row.rect.h - LIST_BOTTOM).max(0.0));
        for row in &mut rows {
            row.rect.y -= scroll;
        }
        for label in &mut labels {
            label.y -= scroll;
        }
        (rows, labels)
    }

    fn controller_rows(&self) -> Vec<Row> {
        self.controller_layout().0
    }

    fn draw_controllers(&mut self, window: &mut Window) {
        let t = self.clock.elapsed().as_secs_f32();
        let (rows, labels) = self.controller_layout();
        let focus = self.controllers_focus.min(rows.len().saturating_sub(1));
        let snapshot = self.controllers.clone();
        let p = &mut self.painter;
        p.text(window, "Controllers", MARGIN, 64.0, 48.0, TEXT, true, Align::Left);
        footer(p, window, "OK  Select     Back  Done");

        let mut y = LIST_TOP;
        p.text(window, "Pair a controller", MARGIN, y, 36.0, TEXT, true, Align::Left);
        y += 70.0;
        for step in [
            "1. Put the controller in pairing mode.",
            "Xbox: hold the pair button on top until the logo flashes fast.",
            "PlayStation: hold Share (Create) and PS until the light flashes.",
            "8BitDo, Switch Pro: hold the pair button.",
            "2. Pick it under Nearby when it shows up.",
        ] {
            let indent = if step.as_bytes().get(1) == Some(&b'.') { 0.0 } else { 32.0 };
            let color = if indent == 0.0 { TEXT } else { DIM };
            y += p.paragraph(window, step, Rect::new(MARGIN + indent, y, 600.0 - indent, 200.0), 28.0, color, Align::Left) + 14.0;
        }
        if let Some(reason) = &snapshot.unavailable {
            y += 30.0;
            p.paragraph(window, &format!("Bluetooth isn't available: {reason}"), Rect::new(MARGIN, y, 600.0, 300.0), 28.0, WARN, Align::Left);
        } else if snapshot.searching {
            y += 40.0;
            spinner(p, window, MARGIN + 30.0, y + 16.0, t);
            p.text(window, "Searching", MARGIN + 80.0, y, 30.0, DIM, false, Align::Left);
        }

        let clip = p.area(Rect::new(LIST_X - 16.0, LIST_TOP - 16.0, LIST_W + 32.0, LIST_BOTTOM - LIST_TOP + 32.0));
        window.clip(Some(clip));
        for label in &labels {
            let (size, color) = if label.heading { (30.0, TEXT) } else { (28.0, DIM) };
            p.text(window, label.text, LIST_X, label.y, size, color, label.heading, Align::Left);
        }
        for (index, row) in rows.iter().enumerate() {
            let focused = index == focus;
            if focused {
                p.halo(window, row.rect, 14.0, 4.0, ACCENT);
            }
            match &row.item {
                Item::Search => {
                    p.round_rect(window, row.rect, 14.0, if focused { ACCENT } else { BUTTON });
                    let color = if focused { ON_ACCENT } else { TEXT };
                    p.text(window, "Search again", row.rect.x + row.rect.w / 2.0, row.rect.y + 15.0, 30.0, color, true, Align::Center);
                }
                Item::Device(device) => {
                    p.round_rect(window, row.rect, 14.0, if focused { BUTTON } else { PANEL });
                    let name = p.fit(&device.name, 30.0, true, row.rect.w - 64.0);
                    let name_color = if device.controller { TEXT } else { DIM };
                    p.text(window, &name, row.rect.x + 32.0, row.rect.y + 10.0, 30.0, name_color, true, Align::Left);
                    let (status, color) = match &device.status {
                        Status::Connected => ("Connected".to_owned(), ACCENT),
                        Status::Paired => ("Not connected. Turn it on, or select to connect.".to_owned(), DIM),
                        Status::Nearby => ("Select to pair".to_owned(), DIM),
                        Status::Pairing => ("Pairing…".to_owned(), TEXT),
                        Status::Connecting => ("Connecting…".to_owned(), TEXT),
                        Status::Disconnecting => ("Disconnecting…".to_owned(), TEXT),
                        Status::Failed(message) => (message.clone(), WARN),
                    };
                    let status = p.fit(&status, 24.0, false, row.rect.w - 64.0);
                    p.text(window, &status, row.rect.x + 32.0, row.rect.y + 50.0, 24.0, color, false, Align::Left);
                }
            }
        }
        window.clip(None);
    }

    /// The controllers screen animates while it searches or something is in progress.
    fn controllers_busy(&self) -> bool {
        self.controllers.searching
            || self.controllers.paired.iter().chain(&self.controllers.nearby).any(|d| {
                matches!(d.status, Status::Pairing | Status::Connecting | Status::Disconnecting)
            })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SettingRow {
    Resolution,
    FrameRate,
    Bitrate,
    Codec,
    Hdr,
    Player,
    XboxResolution,
    XboxFrameRate,
}

impl SettingRow {
    const GFN: [Self; 6] = [Self::Resolution, Self::FrameRate, Self::Bitrate, Self::Codec, Self::Hdr, Self::Player];
    const XBOX: [Self; 2] = [Self::XboxResolution, Self::XboxFrameRate];

    fn label(self) -> &'static str {
        match self {
            Self::Resolution => "Resolution",
            Self::FrameRate => "Frame rate",
            Self::Bitrate => "Maximum bitrate",
            Self::Codec => "Video codec",
            Self::Hdr => "HDR",
            Self::Player => "Video player",
            Self::XboxResolution => "Resolution",
            Self::XboxFrameRate => "Frame rate",
        }
    }

    fn help(self) -> &'static str {
        match self {
            Self::Resolution => "The picture size the server streams. 1440p and 4K need a membership that includes them; otherwise the server picks the closest size it allows.",
            Self::FrameRate => "Frames per second. 120 fps depends on your membership and the game; the server falls back to what it allows.",
            Self::Bitrate => "The most data the stream may use. Higher is sharper but needs a steadier network; on Wi-Fi, 20 Mbps or less avoids stutter.",
            Self::Codec => "H.265 gives a sharper picture at the same bitrate; AV1 sharper still, on TVs from 2020 on. H.264 may respond a few milliseconds faster. This version does not check which codecs your TV decodes: if a stream does not start, choose another.",
            Self::Hdr => "Streams HDR10 when the game and your membership support it, and needs H.265 (turning it on selects it). Experimental on this TV.",
            Self::Player => "Starfish is the TV's media player. NDL feeds the decoder directly and may respond faster, but plays only H.264 without HDR (choosing it selects H.264). Experimental.",
            Self::XboxResolution => "Xbox Cloud Gaming supports 720p and 1080p in this app. The requested resolution and TV decoder output are changed together.",
            Self::XboxFrameRate => "Xbox Cloud Gaming supports up to 60 fps here. Changes apply when the next Xbox game starts.",
        }
    }
}

const SETTINGS_TOP: f32 = 200.0;
const SETTINGS_W: f32 = 1100.0;

fn settings_row_rect(index: usize) -> Rect {
    Rect::new(MARGIN, SETTINGS_TOP + index as f32 * 100.0, SETTINGS_W, 84.0)
}

fn settings_value_x(row: Rect) -> f32 {
    row.x + row.w - 200.0
}

/// Click targets for the ‹ and › drawn either side of the value, wider than the glyphs.
fn settings_arrow_rects(index: usize) -> (Rect, Rect) {
    let row = settings_row_rect(index);
    let value_x = settings_value_x(row);
    let target = |centre: f32| Rect::new(centre - 50.0, row.y, 100.0, row.h);
    (target(value_x - 150.0), target(value_x + 150.0))
}

impl App {
    fn setting_rows(&self) -> &'static [SettingRow] {
        if self.settings_xbox { &SettingRow::XBOX } else { &SettingRow::GFN }
    }

    fn setting_value(&self, row: SettingRow) -> String {
        if self.settings_xbox {
            return match row {
                SettingRow::XboxResolution => settings::XBOX_RESOLUTIONS
                    .iter()
                    .find(|(value, _)| *value == self.xbox_stream_settings.resolution)
                    .map_or_else(|| self.xbox_stream_settings.resolution.clone(), |(_, label)| (*label).to_owned()),
                SettingRow::XboxFrameRate => format!("{} fps", self.xbox_stream_settings.fps),
                _ => String::new(),
            };
        }
        let s = &self.stream_settings;
        match row {
            SettingRow::Resolution => settings::RESOLUTIONS
                .iter()
                .find(|(value, _)| *value == s.resolution)
                .map_or_else(|| s.resolution.clone(), |(_, label)| (*label).to_owned()),
            SettingRow::FrameRate => format!("{} fps", s.fps),
            SettingRow::Bitrate => format!("{} Mbps", s.max_bitrate_mbps),
            SettingRow::Codec => settings::CODECS
                .iter()
                .find(|(value, _)| *value == s.codec)
                .map_or_else(|| s.codec.clone(), |(_, label)| (*label).to_owned()),
            SettingRow::Hdr => (if s.hdr { "On" } else { "Off" }).to_owned(),
            SettingRow::Player => settings::PLAYERS
                .iter()
                .find(|(value, _)| *value == s.player)
                .map_or_else(|| s.player.clone(), |(_, label)| (*label).to_owned()),
            SettingRow::XboxResolution | SettingRow::XboxFrameRate => String::new(),
        }
    }

    /// Steps the row's value; `wrap` lets OK and clicks cycle past the last choice.
    fn change_setting(&mut self, row: SettingRow, forward: bool, wrap: bool) {
        fn next<T: PartialEq + Copy>(choices: &[T], current: T, forward: bool, wrap: bool) -> T {
            let stepped = settings::step(choices, current, forward);
            if wrap && stepped == current { choices[0] } else { stepped }
        }
        if self.settings_xbox {
            match row {
                SettingRow::XboxResolution => {
                    let values: Vec<&str> = settings::XBOX_RESOLUTIONS.iter().map(|(value, _)| *value).collect();
                    self.xbox_stream_settings.resolution =
                        next(&values, self.xbox_stream_settings.resolution.as_str(), forward, wrap).to_owned();
                }
                SettingRow::XboxFrameRate => {
                    self.xbox_stream_settings.fps =
                        next(&settings::XBOX_FRAME_RATES, self.xbox_stream_settings.fps, forward, wrap);
                }
                _ => return,
            }
            if let Err(error) = self.xbox_stream_settings.save(&self.xbox_settings_path) {
                eprintln!("saving Xbox Cloud Gaming settings: {error}");
            }
            return;
        }
        let s = &mut self.stream_settings;
        match row {
            SettingRow::Resolution => {
                let values: Vec<&str> = settings::RESOLUTIONS.iter().map(|(v, _)| *v).collect();
                s.resolution = next(&values, s.resolution.as_str(), forward, wrap).to_owned();
            }
            SettingRow::FrameRate => s.fps = next(&settings::FRAME_RATES, s.fps, forward, wrap),
            SettingRow::Bitrate => s.max_bitrate_mbps = next(&settings::BITRATES, s.max_bitrate_mbps, forward, wrap),
            SettingRow::Codec => {
                let values: Vec<&str> = settings::CODECS.iter().map(|(v, _)| *v).collect();
                s.codec = next(&values, s.codec.as_str(), forward, wrap).to_owned();
                s.hdr &= s.codec == "h265";
                if s.codec != "h264" {
                    s.player = "starfish".into();
                }
            }
            SettingRow::Hdr => {
                s.hdr = next(&[false, true], s.hdr, forward, wrap);
                if s.hdr {
                    s.codec = "h265".into();
                    s.player = "starfish".into();
                }
            }
            SettingRow::Player => {
                let values: Vec<&str> = settings::PLAYERS.iter().map(|(v, _)| *v).collect();
                s.player = next(&values, s.player.as_str(), forward, wrap).to_owned();
                if s.player == "ndl" {
                    s.codec = "h264".into();
                    s.hdr = false;
                }
            }
            SettingRow::XboxResolution | SettingRow::XboxFrameRate => return,
        }
        if let Err(error) = self.stream_settings.save(&self.settings_path) {
            eprintln!("saving settings: {error}");
        }
    }

    fn settings_nav(&mut self, nav: Nav) {
        let rows = self.setting_rows();
        let row = rows[self.settings_focus.min(rows.len() - 1)];
        match nav {
            Nav::Up => self.settings_focus = self.settings_focus.saturating_sub(1),
            Nav::Down => self.settings_focus = (self.settings_focus + 1).min(rows.len() - 1),
            Nav::Left => self.change_setting(row, false, false),
            Nav::Right => self.change_setting(row, true, false),
            Nav::Select => self.change_setting(row, true, true),
            Nav::Back => self.screen = if self.settings_xbox { Screen::Xbox } else { Screen::Library },
        }
    }

    fn draw_settings(&mut self, window: &mut Window) {
        let rows = self.setting_rows();
        let focus = self.settings_focus.min(rows.len() - 1);
        let values: Vec<String> = rows.iter().map(|&row| self.setting_value(row)).collect();
        let p = &mut self.painter;
        p.text(window, if self.settings_xbox { "Xbox Cloud Gaming settings" } else { "GeForce NOW settings" }, MARGIN, 64.0, 48.0, TEXT, true, Align::Left);
        footer(p, window, "Left/Right  Change     Back  Done");
        for (index, (row, value)) in rows.iter().zip(&values).enumerate() {
            let rect = settings_row_rect(index);
            let focused = index == focus;
            if focused {
                p.halo(window, rect, 14.0, 4.0, ACCENT);
            }
            p.round_rect(window, rect, 14.0, if focused { BUTTON } else { PANEL });
            p.text(window, row.label(), rect.x + 32.0, rect.y + 24.0, 30.0, TEXT, true, Align::Left);
            let value_x = settings_value_x(rect);
            if focused {
                p.text(window, "‹", value_x - 150.0, rect.y + 20.0, 34.0, ACCENT, true, Align::Center);
                p.text(window, "›", value_x + 150.0, rect.y + 20.0, 34.0, ACCENT, true, Align::Center);
            }
            p.text(window, value, value_x, rect.y + 24.0, 30.0, if focused { TEXT } else { DIM }, true, Align::Center);
        }
        let help_y = settings_row_rect(rows.len()).y + 20.0;
        let used = p.paragraph(window, rows[focus].help(), Rect::new(MARGIN, help_y, SETTINGS_W, 200.0), 28.0, DIM, Align::Left);
        let apply_text = if self.settings_xbox {
            "Xbox uses H.264 and the NDL player; HDR and other GFN-only controls are not available."
        } else {
            "Changes apply to the next GeForce NOW game you start."
        };
        p.text(window, apply_text, MARGIN, help_y + used + 30.0, 28.0, TEXT, false, Align::Left);
        let version = update::version_text();
        p.text(window, &version, MARGIN, 1020.0, 26.0, DIM, false, Align::Left);
        if let Some(newest) = self.releases.first() {
            let x = MARGIN + p.text_width(&version, 26.0, false);
            p.text(window, &format!("  ·  {} is available", newest.version), x, 1020.0, 26.0, ACCENT, false, Align::Left);
        }
    }
}

struct MenuLayout {
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    buttons_y: f32,
    qr: Option<Rect>,
}

fn conflict_menu(running: &str, wanted: &str) -> Menu {
    Menu::new(
        "A session is already running",
        format!("{running} is still running on your account. Pick up where you left off, or end it and play {wanted}."),
        vec![
            (format!("Resume {running}"), Action::Takeover(Takeover::Resume)),
            (format!("End it and play {wanted}"), Action::Takeover(Takeover::Replace)),
            ("Cancel".into(), Action::Takeover(Takeover::Cancel)),
        ],
        Action::Takeover(Takeover::Cancel),
    )
}

fn sign_out_menu(user: &str) -> Menu {
    let who = if user.is_empty() { String::new() } else { format!("You're signed in as {user}. ") };
    Menu::new(
        "Sign out?",
        format!("{who}To play again, you'll sign in with a code on your phone, with this or another account."),
        vec![("Sign out".into(), Action::SignOut), ("Cancel".into(), Action::CloseMenu)],
        Action::CloseMenu,
    )
}

fn exit_menu() -> Menu {
    Menu::new(
        "Exit GeForce NOW?",
        "",
        vec![("Exit".into(), Action::Exit), ("Cancel".into(), Action::CloseMenu)],
        Action::CloseMenu,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xbox_exit_chord_requires_both_keys_and_resets_on_release() {
        let mut chord = ExitChord::default();
        assert!(!chord.update(SCANCODE_ESCAPE, true));
        assert!(chord.update(SCANCODE_BACKSPACE, true));
        assert!(!chord.update(SCANCODE_BACKSPACE, false));
        assert!(!chord.update(SCANCODE_ESCAPE, true));
    }

    #[test]
    fn xbox_exit_chord_resets_after_focus_loss() {
        let mut chord = ExitChord::default();
        assert!(!chord.update(SCANCODE_ESCAPE, true));
        chord.reset();
        assert!(!chord.update(SCANCODE_BACKSPACE, true));
    }
}

/// The statistics panel's rows: label, value, and whether the value is worth a warning colour.
fn stats_rows(profile: Option<&Profile>, stats: Option<&Stats>) -> Vec<(&'static str, String, bool)> {
    fn number(value: Option<f64>, decimals: usize, unit: &str) -> String {
        value.map_or_else(|| "–".to_owned(), |v| format!("{v:.decimals$} {unit}"))
    }
    let stats = stats.copied().unwrap_or_default();
    let mut rows = Vec::new();
    if let Some(profile) = profile {
        let mut stream = profile.resolution.replace('x', "×");
        if let Some(fps) = profile.fps {
            stream.push_str(&format!(" · {fps} fps"));
        }
        if !profile.codec.is_empty() {
            stream.push_str(&format!(" · {}", profile.codec));
        }
        if profile.hdr {
            stream.push_str(" · HDR");
        }
        rows.push(("Stream", stream, false));
        let server = [profile.server.as_str(), profile.gpu.as_str()].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>();
        if !server.is_empty() {
            rows.push(("Server", server.join(" · "), false));
        }
    }
    rows.push(("Frame rate", number(stats.fps, 1, "fps"), false));
    let mut bitrate = number(stats.bitrate_mbps, 1, "Mbps");
    if let (Some(_), Some(max)) = (stats.bitrate_mbps, profile.and_then(|p| p.max_bitrate_mbps)) {
        bitrate = format!("{} / {max:.0} Mbps", number(stats.bitrate_mbps, 1, "").trim_end());
    }
    rows.push(("Bitrate", bitrate, false));
    rows.push(("Ping", number(stats.ping_ms, 0, "ms"), stats.ping_ms.is_some_and(|ms| ms > 50.0)));
    rows.push(("Jitter", number(stats.jitter_ms, 1, "ms"), stats.jitter_ms.is_some_and(|ms| ms > 10.0)));
    rows.push(("Packet loss", number(stats.loss_percent, 1, "%"), stats.loss_percent.is_some_and(|p| p >= 1.0)));
    rows.push(("Decode", number(stats.decode_ms, 1, "ms"), false));
    if TV || stats.display_lag_ms.is_some() {
        let lag = stats.display_lag_ms.map(|ms| ms as f64);
        rows.push(("Display lag", number(lag, 0, "ms"), lag.is_some_and(|ms| ms > 100.0)));
    }
    rows
}

fn brand(p: &mut Painter, window: &mut Window) {
    p.text(window, "GeForce NOW", MARGIN, 64.0, 48.0, TEXT, true, Align::Left);
}

fn footer(p: &mut Painter, window: &mut Window, text: &str) {
    p.text(window, text, CANVAS_W - MARGIN, 1020.0, 26.0, DIM, false, Align::Right);
}

/// Eight dots chasing round a circle.
fn spinner(p: &mut Painter, window: &mut Window, cx: f32, cy: f32, t: f32) {
    let head = (t * 10.0) as usize;
    for i in 0..8usize {
        let angle = i as f32 / 8.0 * std::f32::consts::TAU;
        let age = (head + 8 - i % 8) % 8;
        let alpha = (255 - age * 28) as u8;
        let (x, y) = (cx + 30.0 * angle.cos(), cy + 30.0 * angle.sin());
        p.round_rect(window, Rect::new(x - 6.0, y - 6.0, 12.0, 12.0), 6.0, [ACCENT[0], ACCENT[1], ACCENT[2], alpha]);
    }
}
