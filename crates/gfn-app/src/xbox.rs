//! Xbox Cloud Gaming services and the TV's native media output.

use std::collections::HashMap;
#[cfg(all(target_os = "linux", target_arch = "arm"))]
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, TrySendError, bounded, unbounded};
use xcloud_api::auth::MicrosoftAuthService;
use xcloud_api::catalog::{CatalogQuery, GamePassCatalogClient};
use xcloud_api::client::XCloudApiClient;
use xcloud_api::token_store::MemoryTokenStore;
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
    pub fn start(updates: Updates, app_id: String) -> Result<Self, String> {
        let (commands, rx) = unbounded();
        thread::Builder::new()
            .name("xcloud-webos".into())
            .spawn(move || run(rx, updates, app_id))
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

fn run(rx: Receiver<Command>, updates: Updates, app_id: String) {
    let first = match rx.recv() {
        Ok(command) => command,
        Err(_) => return,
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
    let services = match services(&runtime) {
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

    process_command(
        first,
        &runtime,
        &services,
        &updates,
        &events_tx,
        &mut signed_in,
        &mut cached_titles,
        &mut login_task,
        &mut video,
        &app_id,
    );

    loop {
        match rx.recv_timeout(Duration::from_millis(8)) {
            Ok(command) => process_command(
                command,
                &runtime,
                &services,
                &updates,
                &events_tx,
                &mut signed_in,
                &mut cached_titles,
                &mut login_task,
                &mut video,
                &app_id,
            ),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                services.controller.stop_streaming();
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

        services.controller.poll_events();
        let lifecycle = services.controller.lifecycle();
        if lifecycle != last_lifecycle {
            last_lifecycle = lifecycle.to_owned();
            if lifecycle == "connected" {
                publish(
                    &updates,
                    Progress::Streaming(services.controller.title_name()),
                );
            } else if lifecycle == "failed" {
                let error = services.controller.error();
                services.controller.stop_streaming();
                stop_video(&mut video, &services.video_tx, &services.ndl_audio);
                reset_input(&services.input_state);
                publish(&updates, Progress::Failed(error));
            } else if lifecycle == "disconnected" && services.controller.take_stream_ended() {
                stop_video(&mut video, &services.video_tx, &services.ndl_audio);
                reset_input(&services.input_state);
                publish(&updates, Progress::Stopped);
            }
        }

        if services.controller.input_active() && last_input.elapsed() >= Duration::from_millis(8) {
            let raw = *services
                .input_state
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let frame = gamepad_handler.read_frame(&raw, &ControllerSettings::default());
            services
                .controller
                .input_queue()
                .lock()
                .enqueue_gamepad_frame(frame);
            last_input = Instant::now();
        }
    }
}

struct Services {
    auth: Arc<MicrosoftAuthService>,
    api: Arc<XCloudApiClient>,
    catalog: Arc<GamePassCatalogClient>,
    controller: Arc<StreamController>,
    video_tx: Arc<Mutex<Option<Sender<VideoCommand>>>>,
    ndl_audio: Arc<Mutex<Option<gfn_sink::ndl::NdlAudioOutput>>>,
    input_state: Arc<Mutex<RawGamepadState>>,
}

fn services(runtime: &tokio::runtime::Runtime) -> Result<Services, String> {
    let _entered = runtime.enter();
    let http: Arc<dyn HttpTransport> = Arc::new(
        ReqwestTransport::new().map_err(|error| format!("Creating Xbox HTTP client: {error}"))?,
    );
    let auth = Arc::new(MicrosoftAuthService::new(
        Arc::clone(&http),
        Arc::new(MemoryTokenStore::new()),
    ));
    let api = Arc::new(XCloudApiClient::new(Arc::clone(&http)));
    let catalog = Arc::new(GamePassCatalogClient::new(Arc::clone(&http)));
    let transport = Arc::new(
        WebRtcTransport::try_new().map_err(|error| format!("Starting Xbox WebRTC: {error}"))?,
    );
    let video_tx = Arc::new(Mutex::new(None));
    let ndl_audio = Arc::new(Mutex::new(None::<gfn_sink::ndl::NdlAudioOutput>));
    let audio_output = Arc::clone(&ndl_audio);
    let video_sink = VideoAuSink {
        sender: Arc::clone(&video_tx),
    };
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
    let controller = Arc::new(
        StreamController::new(
            Some(Arc::clone(&auth)),
            Some(Arc::clone(&api)),
            transport,
            settings,
        )
        .map_err(|error| format!("Creating Xbox stream controller: {error}"))?,
    );
    drop(_entered);
    Ok(Services {
        auth,
        api,
        catalog,
        controller,
        video_tx,
        ndl_audio,
        input_state: Arc::new(Mutex::new(RawGamepadState::default())),
    })
}

fn process_command(
    command: Command,
    runtime: &tokio::runtime::Runtime,
    services: &Services,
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
                    let uri = code.sign_in_url();
                    let _ = updates.send(Update::Xbox(Progress::DeviceCode {
                        code: code.user_code.clone(),
                        uri,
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
                    let _ = updates.send(Update::Xbox(Progress::Status(
                        "Loading Xbox catalog titles".into(),
                    )));
                    let products = catalog
                        .hydrate_products(&product_ids, &CatalogQuery::default(), |_| {})
                        .await;
                    let products = match products {
                        Ok(products) => products,
                        Err(error) => {
                            eprintln!("Xbox catalog lookup failed: {error}");
                            Vec::new()
                        }
                    };
                    Ok(catalog_titles(titles.results, products))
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
            services
                .controller
                .start_cloud_stream(&title.id, &title.name, "");
        }
        Command::Stop => {
            services.controller.stop_streaming();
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

fn catalog_titles(dtos: Vec<XCloudTitleDTO>, products: Vec<CatalogProduct>) -> Vec<Title> {
    let mut names_by_product = HashMap::new();
    let mut names_by_xcloud_title = HashMap::new();
    for product in products {
        if product.product_title.is_empty() {
            continue;
        }
        if !product.product_id.is_empty() {
            names_by_product
                .entry(product.product_id)
                .or_insert_with(|| product.product_title.clone());
        }
        if !product.xcloud_title_id.is_empty() {
            names_by_xcloud_title
                .entry(product.xcloud_title_id)
                .or_insert(product.product_title);
        }
    }

    let mut missing_names = 0;
    let titles = dtos
        .into_iter()
        .filter(|dto| !dto.title_id.is_empty())
        .map(|dto| {
            let catalog_name = names_by_product
                .get(&dto.product_id)
                .or_else(|| names_by_xcloud_title.get(&dto.title_id));
            let name = catalog_name.cloned().or_else(|| {
                (!dto.name.is_empty() && dto.name != dto.product_id).then(|| dto.name.clone())
            });
            let name = name.unwrap_or_else(|| {
                missing_names += 1;
                "Xbox game".to_owned()
            });
            Title {
                id: dto.title_id,
                name,
            }
        })
        .collect();
    if missing_names > 0 {
        eprintln!("Xbox catalog had no display name for {missing_names} cloud title(s)");
    }
    titles
}

struct VideoAuSink {
    sender: Arc<Mutex<Option<Sender<VideoCommand>>>>,
}

impl AuSink for VideoAuSink {
    fn submit(&mut self, au: &[u8], _now_ms: u64) -> SubmitOutcome {
        let sender = self
            .sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let Some(sender) = sender else {
            return SubmitOutcome::Unavailable;
        };
        match sender.try_send(VideoCommand::Frame(au.to_vec())) {
            Ok(()) => SubmitOutcome::Accepted,
            Err(TrySendError::Full(_)) => SubmitOutcome::DroppedFull,
            Err(TrySendError::Disconnected(_)) => SubmitOutcome::Unavailable,
        }
    }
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
            ..Default::default()
        }];

        let resolved = catalog_titles(titles, Vec::new());
        assert_eq!(resolved[0].name, "Xbox game");
    }
}
