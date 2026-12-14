//! Xbox Cloud Gaming services and the TV's native media output.

use std::collections::HashMap;
use std::path::PathBuf;
#[cfg(all(target_os = "linux", target_arch = "arm"))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use xcloud_api::auth::MicrosoftAuthService;
use xcloud_api::catalog::{CatalogQuery, GamePassCatalogClient};
use xcloud_api::client::XCloudApiClient;
use xcloud_api::token_store::TokenStore;
use xcloud_api::transport::{HttpTransport, ReqwestTransport};
use xcloud_proto::input::gamepad::{GamepadHandler, RawGamepadState};
use xcloud_proto::input::models::{ControllerSettings, GamepadButtons};
use xcloud_proto::models::{CatalogProduct, XCloudTitleDTO};
use xcloud_stream::decode_thread::SubmitOutcome;
use xcloud_stream::orchestrator::{StreamController, StreamSettings};
use xcloud_stream::pipeline::{AuSink, NativeMediaPipeline};
use xcloud_webrtc::native::WebRtcTransport;
use xcloud_webrtc::{ConfigurableMediaSink, MediaSink, Transport};

use crate::{Update, Updates};
use crate::xbox_store::{PersistentTokenStore, session_path};

const DEVICE_LOGIN_URL: &str = "https://login.live.com/oauth20_remoteconnect.srf";

#[derive(Debug, Clone)]
pub struct Title {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Clone)]
pub enum Progress {
    DeviceCode { code: String, uri: String },
    Status(String),
    Library(Vec<Title>),
    Streaming(String),
    FirstFrame,
    Stopped,
    Failed(String),
}

enum Command {
    SignIn,
    Launch(Title),
    Stop,
    ResetInput,
    Button { button: u8, pressed: bool },
    Axis { axis: u8, value: i16 },
}

enum WorkerEvent {
    SignedIn(Result<Vec<Title>, String>),
}

/// Thread-safe commands for the Xbox service worker.
pub struct Handle {
    commands: Sender<Command>,
}

impl Handle {
    pub fn start(updates: Updates, app_id: String, data_dir: PathBuf) -> Result<Self, String> {
        let (commands, rx) = unbounded();
        thread::Builder::new()
            .name("xcloud-webos".into())
            .spawn(move || run(rx, updates, app_id, data_dir))
            .map_err(|error| format!("starting Xbox Cloud Gaming worker: {error}"))?;
        Ok(Self { commands })
    }

    pub fn sign_in(&self) {
        let _ = self.commands.send(Command::SignIn);
    }

    pub fn launch(&self, title: Title) {
        let _ = self.commands.send(Command::Launch(title));
    }

    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    pub fn button(&self, button: u8, pressed: bool) {
        let _ = self.commands.send(Command::Button { button, pressed });
    }

    pub fn axis(&self, axis: u8, value: i16) {
        let _ = self.commands.send(Command::Axis { axis, value });
    }

    pub fn reset_input(&self) {
        let _ = self.commands.send(Command::ResetInput);
    }
}

fn publish(updates: &Updates, progress: Progress) {
    let _ = updates.send(Update::Xbox(progress));
}

fn run(rx: Receiver<Command>, updates: Updates, app_id: String, data_dir: PathBuf) {
    let store = match PersistentTokenStore::open(session_path(&data_dir)) {
        Ok(store) => store,
        Err(error) => {
            publish(&updates, Progress::Failed(format!("Opening persistent Xbox session: {error}")));
            return;
        }
    };
    let has_session = match store.has_session() {
        Ok(has_session) => has_session,
        Err(error) => {
            publish(&updates, Progress::Failed(format!("Reading Xbox session: {error}")));
            return;
        }
    };
    drop(store);
    let first = if has_session {
        None
    } else {
        match rx.recv() {
            Ok(command) => Some(command),
            Err(_) => return,
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            publish(
                &updates,
                Progress::Failed(format!("Starting Xbox runtime: {error}")),
            );
            return;
        }
    };
    let mut services = match services(&runtime, &data_dir) {
        Ok(services) => services,
        Err(error) => {
            publish(&updates, Progress::Failed(error));
            return;
        }
    };
    let mut signed_in = false;
    let mut cached_titles = Vec::new();
    let mut login_task = None;
    let mut video = None;
    let mut gamepad_handler = GamepadHandler::new(0);
    let mut last_input = Instant::now();
    let mut last_lifecycle = String::new();
    let (events_tx, events_rx) = unbounded();

    if has_session {
        let auth = Arc::clone(&services.auth);
        let api = Arc::clone(&services.api);
        let catalog = Arc::clone(&services.catalog);
        let events = events_tx.clone();
        login_task = Some(runtime.spawn(async move {
            let result = async {
                let tokens = auth
                    .refresh_stream_tokens()
                    .await
                    .map_err(|error| error.to_string())?;
                let (host, token) = api_credentials(&tokens);
                if host.is_empty() || token.is_empty() {
                    return Err("Microsoft session refresh returned no xCloud API credentials".into());
                }
                api.update_credentials(&host, &token);
                load_titles(&api, &catalog).await
            }
            .await;
            let _ = events.send(WorkerEvent::SignedIn(result));
        }));
    }
    if let Some(first) = first {
        process_command(
            first,
            &runtime,
            &mut services,
            &updates,
            &events_tx,
            &mut signed_in,
            &mut cached_titles,
            &mut login_task,
            &mut video,
            &app_id,
        );
    }

    loop {
        match rx.recv_timeout(Duration::from_millis(8)) {
            Ok(command) => process_command(
                command,
                &runtime,
                &mut services,
                &updates,
                &events_tx,
                &mut signed_in,
                &mut cached_titles,
                &mut login_task,
                &mut video,
                &app_id,
            ),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                if let Some(controller) = &services.controller {
                    controller.stop_streaming();
                }
                stop_video(&mut video, &services.video_tx, &services.ndl_audio);
                break;
            }
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
        }

        while let Ok(event) = events_rx.try_recv() {
            match event {
                WorkerEvent::SignedIn(Ok(titles)) => {
                    signed_in = true;
                    cached_titles.clone_from(&titles);
                    publish(&updates, Progress::Library(titles));
                }
                WorkerEvent::SignedIn(Err(error)) => {
                    login_task = None;
                    publish(&updates, Progress::Failed(error));
                }
            }
        }

        if let Some(controller) = &services.controller {
            controller.poll_events();
            let lifecycle = controller.lifecycle();
            if lifecycle != last_lifecycle {
                last_lifecycle = lifecycle.to_owned();
                if lifecycle == "connected" {
                    publish(&updates, Progress::Streaming(controller.title_name()));
                } else if lifecycle == "failed" {
                    let error = controller.error();
                    controller.stop_streaming();
                    stop_video(&mut video, &services.video_tx, &services.ndl_audio);
                    reset_input(&services.input_state);
                    publish(&updates, Progress::Failed(error));
                } else if lifecycle == "disconnected" && controller.take_stream_ended() {
                    stop_video(&mut video, &services.video_tx, &services.ndl_audio);
                    reset_input(&services.input_state);
                    publish(&updates, Progress::Stopped);
                }
            }
        }

        if services
            .controller
            .as_ref()
            .is_some_and(|controller| controller.input_active())
            && last_input.elapsed() >= Duration::from_millis(8)
        {
            let raw = *services
                .input_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let frame = gamepad_handler.read_frame(&raw, &ControllerSettings::default());
            if let Some(controller) = &services.controller {
                controller.input_queue().lock().enqueue_gamepad_frame(frame);
            }
            last_input = Instant::now();
        }
    }
}

struct Services {
    auth: Arc<MicrosoftAuthService>,
    api: Arc<XCloudApiClient>,
    catalog: Arc<GamePassCatalogClient>,
    controller: Option<Arc<StreamController>>,
    video_tx: Arc<Mutex<Option<Sender<VideoCommand>>>>,
    ndl_audio: Arc<Mutex<Option<gfn_sink::ndl::NdlAudioOutput>>>,
    input_state: Arc<Mutex<RawGamepadState>>,
}

fn services(runtime: &tokio::runtime::Runtime, data_dir: &std::path::Path) -> Result<Services, String> {
    let _entered = runtime.enter();
    let http: Arc<dyn HttpTransport> = Arc::new(
        ReqwestTransport::new().map_err(|error| format!("Creating Xbox HTTP client: {error}"))?,
    );
    let store = PersistentTokenStore::open(session_path(data_dir))
        .map_err(|error| format!("Opening persistent Xbox session: {error}"))?;
    let auth = Arc::new(MicrosoftAuthService::new(Arc::clone(&http), Arc::new(store)));
    let api = Arc::new(XCloudApiClient::new(Arc::clone(&http)));
    let catalog = Arc::new(GamePassCatalogClient::new(Arc::clone(&http)));
    let video_tx = Arc::new(Mutex::new(None));
    let ndl_audio = Arc::new(Mutex::new(None::<gfn_sink::ndl::NdlAudioOutput>));
    drop(_entered);
    Ok(Services {
        auth,
        api,
        catalog,
        controller: None,
        video_tx,
        ndl_audio,
        input_state: Arc::new(Mutex::new(RawGamepadState::default())),
    })
}

fn create_controller(
    runtime: &tokio::runtime::Runtime,
    services: &Services,
) -> Result<Arc<StreamController>, String> {
    let _runtime_guard = runtime.enter();
    let transport = Arc::new(
        WebRtcTransport::try_new().map_err(|error| format!("Starting Xbox WebRTC: {error}"))?,
    );
    let audio_output = Arc::clone(&services.ndl_audio);
    let audio_sink: Box<dyn FnMut(&[i16], u32, u32) + Send> = Box::new(
        move |samples, sample_rate, channels| {
            let output = audio_output.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(audio) = output.as_ref() {
                if sample_rate != 48_000 || channels != 2 {
                    eprintln!(
                        "Xbox NDL audio received unsupported format: {sample_rate} Hz, {channels} channels"
                    );
                } else if let Err(error) = audio.play(samples) {
                    eprintln!("Xbox audio output: {error}");
                }
            }
        },
    );
    let video_sink = VideoAuSink {
        sender: Arc::clone(&services.video_tx),
        parameter_sets: [None, None],
        sent_parameter_sets: false,
    };
    let (pipeline_events, _pipeline_rx) = bounded(64);
    let pipeline = NativeMediaPipeline::new(
        transport.rtcp_sender(),
        video_sink,
        audio_sink,
        pipeline_events,
    );
    transport.set_configurable_media_sink(Box::new(PipelineAdapter(pipeline)));

    let mut settings = StreamSettings::default();
    settings.resolution_profile = "p720".to_owned();
    settings.preferred_frame_rate = 60;
    StreamController::new(
        Some(Arc::clone(&services.auth)),
        Some(Arc::clone(&services.api)),
        transport,
        settings,
    )
    .map(Arc::new)
    .map_err(|error| format!("Creating Xbox stream controller: {error}"))
}

fn process_command(
    command: Command,
    runtime: &tokio::runtime::Runtime,
    services: &mut Services,
    updates: &Updates,
    events: &Sender<WorkerEvent>,
    signed_in: &mut bool,
    cached_titles: &mut Vec<Title>,
    login_task: &mut Option<tokio::task::JoinHandle<()>>,
    video: &mut Option<VideoThread>,
    app_id: &str,
) {
    match command {
        Command::SignIn if *signed_in => {
            publish(updates, Progress::Library(cached_titles.clone()));
        }
        Command::SignIn if login_task.is_none() => {
            publish(
                updates,
                Progress::Status("Requesting Microsoft sign-in code".into()),
            );
            let auth = Arc::clone(&services.auth);
            let api = Arc::clone(&services.api);
            let catalog = Arc::clone(&services.catalog);
            let updates = updates.clone();
            let events = events.clone();
            *login_task = Some(runtime.spawn(async move {
                let result = async {
                    let code = auth
                        .request_device_code()
                        .await
                        .map_err(|error| error.to_string())?;
                    let _ = updates.send(Update::Xbox(Progress::DeviceCode {
                        code: code.user_code.clone(),
                        uri: DEVICE_LOGIN_URL.to_owned(),
                    }));
                    let _ = updates.send(Update::Xbox(Progress::Status(
                        "Enter the code on your phone or computer".into(),
                    )));
                    let msa = auth
                        .poll_for_msa_token(
                            &code.device_code,
                            u64::try_from(code.interval).unwrap_or(1),
                            u64::try_from(code.expires_in).unwrap_or(900),
                        )
                        .await
                        .map_err(|error| error.to_string())?;
                    let tokens = auth
                        .exchange_for_stream_tokens(&msa)
                        .await
                        .map_err(|error| error.to_string())?;
                    let (host, token) = api_credentials(&tokens);
                    if host.is_empty() || token.is_empty() {
                        return Err("Microsoft login returned no xCloud API credentials".into());
                    }
                    api.update_credentials(&host, &token);
                    let _ = updates.send(Update::Xbox(Progress::Status(
                        "Loading Xbox catalog titles".into(),
                    )));
                    load_titles(&api, &catalog).await
                }
                .await;
                let _ = events.send(WorkerEvent::SignedIn(result));
            }));
        }
        Command::SignIn => {}
        Command::Launch(title) => {
            if !*signed_in {
                publish(
                    updates,
                    Progress::Failed("Sign in before launching a game".into()),
                );
                return;
            }
            if services.controller.is_none() {
                match create_controller(runtime, services) {
                    Ok(controller) => services.controller = Some(controller),
                    Err(error) => {
                        publish(updates, Progress::Failed(error));
                        return;
                    }
                }
            }
            publish(
                updates,
                Progress::Status(format!("Starting {}", title.name)),
            );
            if let Err(error) = start_video(
                app_id,
                updates,
                video,
                &services.video_tx,
                &services.ndl_audio,
            ) {
                publish(updates, Progress::Failed(error));
                return;
            }
            if let Some(controller) = &services.controller {
                controller.start_cloud_stream(&title.id, &title.name, "");
            }
        }
        Command::Stop => {
            if let Some(controller) = &services.controller {
                controller.stop_streaming();
            }
            stop_video(video, &services.video_tx, &services.ndl_audio);
            reset_input(&services.input_state);
            publish(updates, Progress::Stopped);
        }
        Command::Button { button, pressed } => {
            if let Some(flag) = sdl_button(button) {
                services
                    .input_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .buttons
                    .set(flag, pressed);
            }
        }
        Command::Axis { axis, value } => {
            update_axis(
                &mut services
                    .input_state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()),
                axis,
                value,
            );
        }
        Command::ResetInput => {
            reset_input(&services.input_state);
        }
    }
}

fn reset_input(input_state: &Mutex<RawGamepadState>) {
    *input_state.lock().unwrap_or_else(|e| e.into_inner()) = RawGamepadState::default();
}

fn api_credentials(tokens: &xcloud_proto::auth_types::StreamTokens) -> (String, String) {
    for (host, token) in [
        (&tokens.xcloud_host, &tokens.xcloud_token),
        (&tokens.xcloud_f2p_host, &tokens.xcloud_f2p_token),
        (&tokens.xhome_host, &tokens.xhome_token),
    ] {
        if !host.is_empty() && !token.is_empty() {
            return (host.clone(), token.clone());
        }
    }
    (String::new(), String::new())
}

async fn load_titles(
    api: &XCloudApiClient,
    catalog: &GamePassCatalogClient,
) -> Result<Vec<Title>, String> {
    let titles = api
        .get_cloud_titles()
        .await
        .map_err(|error| error.to_string())?;
    let product_ids = titles
        .results
        .iter()
        .map(|title| title.product_id.as_str())
        .filter(|id| !id.is_empty())
        .collect::<Vec<_>>();
    let products = match catalog
        .hydrate_products(&product_ids, &CatalogQuery::default(), |_| {})
        .await
    {
        Ok(products) => products,
        Err(error) => {
            eprintln!("Xbox catalog lookup failed: {error}");
            Vec::new()
        }
    };
    Ok(catalog_titles(titles.results, products))
}

fn catalog_titles(dtos: Vec<XCloudTitleDTO>, products: Vec<CatalogProduct>) -> Vec<Title> {
    let by_product: HashMap<&str, &CatalogProduct> = products
        .iter()
        .filter(|product| !product.product_id.is_empty())
        .map(|product| (product.product_id.as_str(), product))
        .collect();
    let by_title: HashMap<&str, &CatalogProduct> = products
        .iter()
        .filter(|product| !product.xcloud_title_id.is_empty())
        .map(|product| (product.xcloud_title_id.as_str(), product))
        .collect();
    let mut missing_names = 0;
    let titles = dtos
        .into_iter()
        .filter(|dto| !dto.title_id.is_empty())
        .filter_map(|dto| {
            let product = by_product
                .get(dto.product_id.as_str())
                .or_else(|| by_title.get(dto.title_id.as_str()))
                .copied();
            let name = product
                .map(|product| product.product_title.trim())
                .filter(|name| !name.is_empty())
                .or_else(|| {
                    (!dto.name.is_empty() && dto.name != dto.product_id)
                        .then_some(dto.name.as_str())
                });
            let is_free = product.is_some_and(is_free_to_play)
                || dto.name.eq_ignore_ascii_case("fortnite");
            if !dto.has_entitlement && !is_free {
                return None;
            }
            let name = name.map(str::to_owned).unwrap_or_else(|| {
                missing_names += 1;
                "Xbox game".to_owned()
            });
            Some(Title {
                id: dto.title_id,
                name,
            })
        })
        .collect();
    if missing_names > 0 {
        eprintln!("Xbox catalog had no display name for {missing_names} cloud title(s)");
    }
    titles
}

fn is_free_to_play(product: &CatalogProduct) -> bool {
    if product.product_title.eq_ignore_ascii_case("fortnite") {
        return true;
    }
    let mut text = vec![
        product.product_title.as_str(),
        product.product_description_short.as_str(),
        product.product_description.as_str(),
    ];
    text.extend(product.categories.iter().map(String::as_str));
    for attribute in &product.attributes {
        text.push(&attribute.name);
        text.push(&attribute.localized_name);
    }
    let normalized = text
        .join(" ")
        .to_ascii_lowercase()
        .replace('-', " ")
        .replace('_', " ");
    [
        "free to play",
        "play for free",
        "free with ads",
        "ad supported",
        "ads supported",
        "supported by ads",
        "play with ads",
        "includes ads",
    ]
    .iter()
    .any(|phrase| normalized.contains(phrase))
}

struct VideoAuSink {
    sender: Arc<Mutex<Option<Sender<VideoCommand>>>>,
    parameter_sets: [Option<Vec<u8>>; 2],
    sent_parameter_sets: bool,
}

impl AuSink for VideoAuSink {
    fn submit(&mut self, au: &[u8], _now_ms: u64) -> SubmitOutcome {
        let nals = annex_b_nals(au);
        for (start, end, header) in &nals {
            match header & 0x1f {
                7 => self.parameter_sets[0] = Some(canonical_annex_b_nal(&au[*start..*end])),
                8 => self.parameter_sets[1] = Some(canonical_annex_b_nal(&au[*start..*end])),
                _ => {}
            }
        }
        let idr = nals.iter().any(|(_, _, header)| header & 0x1f == 5);
        let prefix_parameters = idr
            && !self.sent_parameter_sets
            && self.parameter_sets.iter().all(Option::is_some);
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sender) = sender else {
            return SubmitOutcome::Unavailable;
        };
        let frame = if prefix_parameters {
            let mut frame = Vec::with_capacity(
                self.parameter_sets.iter().flatten().map(Vec::len).sum::<usize>() + au.len(),
            );
            for parameter_set in self.parameter_sets.iter().flatten() {
                frame.extend_from_slice(parameter_set);
            }
            frame.extend_from_slice(au);
            frame
        } else {
            au.to_vec()
        };
        match sender.try_send(VideoCommand::Frame(frame)) {
            Ok(()) => {
                if prefix_parameters {
                    self.sent_parameter_sets = true;
                }
                SubmitOutcome::Accepted
            }
            Err(TrySendError::Full(_)) => SubmitOutcome::DroppedFull,
            Err(TrySendError::Disconnected(_)) => SubmitOutcome::Unavailable,
        }
    }

    fn reset(&mut self) {
        self.parameter_sets = [None, None];
        self.sent_parameter_sets = false;
    }
}

fn annex_b_nals(data: &[u8]) -> Vec<(usize, usize, u8)> {
    let mut starts = Vec::new();
    let mut index = 0;
    while index + 3 <= data.len() {
        let length = if data[index..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[index..].starts_with(&[0, 0, 1]) {
            3
        } else {
            index += 1;
            continue;
        };
        let payload = index + length;
        if payload < data.len() {
            starts.push((index, payload));
        }
        index = payload;
    }
    starts
        .iter()
        .enumerate()
        .filter_map(|(i, (start, payload))| {
            let end = starts.get(i + 1).map_or(data.len(), |(next, _)| *next);
            data.get(*payload).map(|header| (*start, end, *header))
        })
        .collect()
}

fn canonical_annex_b_nal(nal: &[u8]) -> Vec<u8> {
    let payload = if nal.starts_with(&[0, 0, 0, 1]) {
        &nal[4..]
    } else if nal.starts_with(&[0, 0, 1]) {
        &nal[3..]
    } else {
        nal
    };
    let mut result = Vec::with_capacity(nal.len() + 4);
    result.extend_from_slice(&[0, 0, 0, 1]);
    result.extend_from_slice(payload);
    result
}

struct PipelineAdapter(NativeMediaPipeline);

impl MediaSink for PipelineAdapter {
    fn on_video_rtp(&mut self, packet: &[u8], now_ms: u64) {
        self.0.on_video_rtp(packet, now_ms);
    }

    fn on_audio_rtp(&mut self, packet: &[u8], now_ms: u64) {
        self.0.on_audio_rtp(packet, now_ms);
    }

    fn tick(&mut self, now_ms: u64) {
        self.0.tick(now_ms);
    }

    fn reset(&mut self) {
        self.0.reset();
    }

    fn stats(&self) -> xcloud_proto::streaming_types::StreamingStatsSnapshot {
        self.0.stats()
    }
}

impl ConfigurableMediaSink for PipelineAdapter {
    fn configure(&mut self, config: &xcloud_proto::streaming_config::StreamingConfig) {
        self.0.configure(config);
    }
}

#[allow(dead_code)]
enum VideoCommand {
    Frame(Vec<u8>),
    Stop,
}

struct VideoThread {
    sender: Sender<VideoCommand>,
    join: Option<thread::JoinHandle<()>>,
}

fn start_video(
    app_id: &str,
    updates: &Updates,
    video: &mut Option<VideoThread>,
    video_tx: &Arc<Mutex<Option<Sender<VideoCommand>>>>,
    ndl_audio: &Arc<Mutex<Option<gfn_sink::ndl::NdlAudioOutput>>>,
) -> Result<(), String> {
    if video.is_some() {
        return Ok(());
    }
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    {
        let (sender, rx) = bounded(3);
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let app_id = app_id.to_owned();
        let updates = updates.clone();
        let ndl_audio = Arc::clone(ndl_audio);
        let join = thread::Builder::new()
            .name("xcloud-ndl-media".into())
            .spawn(move || {
                let mut video = match gfn_sink::ndl::NdlDirectVideo::open(&app_id, 1280, 720) {
                    Ok(video) => video,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                let audio = match gfn_sink::ndl::NdlAudioOutput::open(&app_id, 48_000, 2) {
                    Ok(audio) => audio,
                    Err(error) => {
                        let _ = ready_tx.send(Err(error));
                        return;
                    }
                };
                *ndl_audio.lock().unwrap_or_else(|e| e.into_inner()) = Some(audio);
                let _ = ready_tx.send(Ok(()));
                let mut first_frame = false;
                while let Ok(command) = rx.recv() {
                    match command {
                        VideoCommand::Frame(frame) => match video.play(&frame) {
                            Ok(()) if !first_frame => {
                                first_frame = true;
                                let _ = updates.send(Update::Xbox(Progress::FirstFrame));
                            }
                            Ok(()) => {}
                            Err(error) => eprintln!("Xbox NDL video feed failed: {error}"),
                        },
                        VideoCommand::Stop => break,
                    }
                }
                ndl_audio.lock().unwrap_or_else(|e| e.into_inner()).take();
            })
            .map_err(|error| format!("Starting Xbox NDL video thread: {error}"))?;
        match ready_rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Ok(())) => {
                *video_tx.lock().unwrap_or_else(|e| e.into_inner()) = Some(sender.clone());
                *video = Some(VideoThread {
                    sender,
                    join: Some(join),
                });
                Ok(())
            }
            Ok(Err(error)) => {
                let _ = join.join();
                Err(format!("Opening Xbox NDL DirectMedia: {error}"))
            }
            Err(error) => {
                let _ = sender.send(VideoCommand::Stop);
                let _ = join.join();
                Err(format!("Waiting for Xbox NDL video: {error}"))
            }
        }
    }
    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    {
        let _ = (app_id, updates, video, video_tx, ndl_audio);
        Err("Xbox Cloud Gaming video output is only available on the webOS TV target".into())
    }
}

fn stop_video(
    video: &mut Option<VideoThread>,
    video_tx: &Arc<Mutex<Option<Sender<VideoCommand>>>>,
    ndl_audio: &Arc<Mutex<Option<gfn_sink::ndl::NdlAudioOutput>>>,
) {
    *video_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    ndl_audio.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(mut thread) = video.take() {
        let _ = thread.sender.send(VideoCommand::Stop);
        if let Some(join) = thread.join.take() {
            if join.join().is_err() {
                eprintln!("Xbox NDL video thread panicked");
            }
        }
    }
}

fn sdl_button(button: u8) -> Option<GamepadButtons> {
    Some(match button {
        0 => GamepadButtons::A,
        1 => GamepadButtons::B,
        2 => GamepadButtons::X,
        3 => GamepadButtons::Y,
        4 => GamepadButtons::VIEW,
        5 => GamepadButtons::NEXUS,
        6 => GamepadButtons::MENU,
        7 => GamepadButtons::LEFT_THUMB,
        8 => GamepadButtons::RIGHT_THUMB,
        9 => GamepadButtons::LEFT_SHOULDER,
        10 => GamepadButtons::RIGHT_SHOULDER,
        11 => GamepadButtons::DPAD_UP,
        12 => GamepadButtons::DPAD_DOWN,
        13 => GamepadButtons::DPAD_LEFT,
        14 => GamepadButtons::DPAD_RIGHT,
        _ => return None,
    })
}

fn update_axis(state: &mut RawGamepadState, axis: u8, value: i16) {
    let value = (f32::from(value) / f32::from(i16::MAX)).clamp(-1.0, 1.0);
    match axis {
        0 => state.left_thumb.x = value,
        1 => state.left_thumb.y = -value,
        2 => state.right_thumb.x = value,
        3 => state.right_thumb.y = -value,
        4 => {
            state.left_trigger = value.max(0.0);
            state.left_trigger_pressed = state.left_trigger > 0.1;
        }
        5 => {
            state.right_trigger = value.max(0.0);
            state.right_trigger_pressed = state.right_trigger > 0.1;
        }
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_metadata_resolves_product_ids_to_game_names() {
        let titles = vec![XCloudTitleDTO {
            title_id: "title-123".into(),
            product_id: "9PABCDE123".into(),
            name: "9PABCDE123".into(),
            has_entitlement: true,
            ..Default::default()
        }];
        let products = vec![CatalogProduct {
            product_id: "9PABCDE123".into(),
            xcloud_title_id: "title-123".into(),
            product_title: "Sample Racing Game".into(),
            ..Default::default()
        }];

        let resolved = catalog_titles(titles, products);
        assert_eq!(resolved.len(), 1);
        assert_eq!(resolved[0].id, "title-123");
        assert_eq!(resolved[0].name, "Sample Racing Game");
    }

    #[test]
    fn missing_catalog_names_do_not_show_product_ids() {
        let titles = vec![XCloudTitleDTO {
            title_id: "title-123".into(),
            product_id: "9PABCDE123".into(),
            name: "9PABCDE123".into(),
            has_entitlement: true,
            ..Default::default()
        }];

        let resolved = catalog_titles(titles, Vec::new());
        assert_eq!(resolved[0].name, "Xbox game");
    }

    #[test]
    fn game_list_keeps_free_catalog_titles_and_entitlements_only() {
        let titles = vec![
            XCloudTitleDTO {
                title_id: "fortnite-id".into(),
                product_id: "FORTNITE".into(),
                name: "FORTNITE".into(),
                ..Default::default()
            },
            XCloudTitleDTO {
                title_id: "free-id".into(),
                product_id: "FREE".into(),
                name: "Free Game".into(),
                ..Default::default()
            },
            XCloudTitleDTO {
                title_id: "paid-id".into(),
                product_id: "PAID".into(),
                name: "Paid Game".into(),
                ..Default::default()
            },
            XCloudTitleDTO {
                title_id: "owned-id".into(),
                product_id: "OWNED".into(),
                name: "Owned Game".into(),
                has_entitlement: true,
                ..Default::default()
            },
        ];
        let products = vec![
            CatalogProduct {
                product_id: "FORTNITE".into(),
                xcloud_title_id: "fortnite-id".into(),
                product_title: "Fortnite".into(),
                ..Default::default()
            },
            CatalogProduct {
                product_id: "FREE".into(),
                xcloud_title_id: "free-id".into(),
                product_title: "Free Game".into(),
                categories: vec!["Free-to-Play".into()],
                ..Default::default()
            },
            CatalogProduct {
                product_id: "PAID".into(),
                xcloud_title_id: "paid-id".into(),
                product_title: "Paid Game".into(),
                categories: vec!["Action".into()],
                ..Default::default()
            },
            CatalogProduct {
                product_id: "OWNED".into(),
                xcloud_title_id: "owned-id".into(),
                product_title: "Owned Game".into(),
                ..Default::default()
            },
        ];

        let listed = catalog_titles(titles, products);
        assert_eq!(
            listed.iter().map(|title| title.id.as_str()).collect::<Vec<_>>(),
            ["fortnite-id", "free-id", "owned-id"]
        );
        assert_eq!(listed[0].name, "Fortnite");
        assert_eq!(listed[1].name, "Free Game");
    }

    #[test]
    fn first_ndl_idr_is_prefixed_with_cached_sps_and_pps() {
        let (sender, receiver) = bounded(4);
        let mut sink = VideoAuSink {
            sender: Arc::new(Mutex::new(Some(sender))),
            parameter_sets: [None, None],
            sent_parameter_sets: false,
        };
        let sps = [0, 0, 0, 1, 0x67, 0xaa];
        let pps = [0, 0, 0, 1, 0x68, 0xbb];
        let idr = [0, 0, 0, 1, 0x65, 0xcc];

        assert!(matches!(
            sink.submit(&[sps.as_slice(), pps.as_slice()].concat(), 0),
            SubmitOutcome::Accepted
        ));
        let _ = receiver.try_recv();
        assert!(matches!(sink.submit(&idr, 1), SubmitOutcome::Accepted));
        let VideoCommand::Frame(first_idr) = receiver.try_recv().unwrap() else {
            panic!("expected an IDR frame");
        };
        assert_eq!(first_idr, [sps.as_slice(), pps.as_slice(), idr.as_slice()].concat());

        assert!(matches!(sink.submit(&idr, 2), SubmitOutcome::Accepted));
        let VideoCommand::Frame(next_idr) = receiver.try_recv().unwrap() else {
            panic!("expected a subsequent IDR frame");
        };
        assert_eq!(next_idr, idr);
    }
}
