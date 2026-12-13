//! The TV's NDL DirectMedia video path (webOS 4 API v1): access units go straight to the
//! hardware decoder with no media pipeline in between, which is why moonlight-tv prefers it over
//! Starfish on webOS 3.5–4.x (ss4s `ndl-webos4`, weight 50 vs SMP's 10). The v1 API knows only
//! H.264 and has no HDR.
//!
//! The library is dlopen'd so a TV without it only loses this option.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use opennow_streamer_platform_webos::{EncodedFrame, MediaStreamConfig, MediaVideoCodec};

use crate::{Decoded, VideoDecoder};

const LIBRARIES: [&CStr; 2] = [c"libNDL_directmedia.so.1", c"libndl.so"];

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(file: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

const RTLD_NOW: c_int = 2;
const VIDEO_SOURCE_H264: c_int = 1;
const AUDIO_SOURCE_PCM: c_int = 1;
const AUDIO_CHANNEL_MAIN: c_int = 0;
const AUDIO_NO_DELAY_CUSTOM: c_int = 1;
static NDL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// `NDL_DIRECTVIDEO_DATA_INFO_T`. The existing GFN decoder keeps source as NONE for compatibility;
/// the Xbox raw decoder sets the explicit H.264 source type.
#[repr(C)]
struct VideoInfo {
    width: c_int,
    height: c_int,
    source: c_int,
}

#[repr(C)]
struct AudioInfo {
    number_of_channel: u32,
    bit_per_sample: u32,
    no_delay_mode: c_int,
    no_delay_upper_time: c_int,
    no_delay_lower_time: c_int,
    channel: c_int,
    source: c_int,
    frequency: c_int,
}

type PlayCallback = extern "C" fn(u64);

struct Api {
    get_error: extern "C" fn() -> *const c_char,
    video_open: extern "C" fn(*mut VideoInfo) -> c_int,
    video_close: extern "C" fn() -> c_int,
    video_set_area: extern "C" fn(c_int, c_int, c_int, c_int) -> c_int,
    video_set_callback: extern "C" fn(PlayCallback) -> c_int,
    video_play: extern "C" fn(*mut c_void, u32) -> c_int,
    video_play_with_callback: extern "C" fn(*const c_void, u32, u64) -> c_int,
    audio_open: extern "C" fn(*mut AudioInfo) -> c_int,
    audio_close: extern "C" fn() -> c_int,
    audio_play: extern "C" fn(*mut c_void, u32) -> c_int,
}

impl Api {
    fn error(&self) -> String {
        let message = (self.get_error)();
        if message.is_null() { "unknown error".into() } else { unsafe { CStr::from_ptr(message) }.to_string_lossy().into_owned() }
    }
}

/// Loaded and initialised once per process: ss4s also initialises at startup and only quits on
/// exit, and a second `NDL_DirectMediaInit` after `Quit` has never been exercised.
static API: OnceLock<Result<Api, String>> = OnceLock::new();

fn api(app_id: &str) -> Result<&'static Api, String> {
    API.get_or_init(|| load(app_id)).as_ref().map_err(Clone::clone)
}

fn load(app_id: &str) -> Result<Api, String> {
    unsafe {
        let lib = LIBRARIES
            .iter()
            .find_map(|name| {
                let handle = dlopen(name.as_ptr(), RTLD_NOW);
                (!handle.is_null()).then_some((name, handle))
            })
            .map(|(_, handle)| handle);
        let Some(lib) = lib else {
            let reason = dlerror();
            let reason = if reason.is_null() {
                "not found".into()
            } else {
                CStr::from_ptr(reason).to_string_lossy().into_owned()
            };
            return Err(format!("libNDL_directmedia.so.1/libndl.so: {reason}"));
        };
        let symbol = |name: &CStr| {
            let address = dlsym(lib, name.as_ptr());
            if address.is_null() {
                Err(format!(
                    "NDL DirectMedia library lacks {}",
                    name.to_string_lossy()
                ))
            } else {
                Ok(address)
            }
        };
        let init: extern "C" fn(*const c_char, *const c_void) -> c_int =
            std::mem::transmute(symbol(c"NDL_DirectMediaInit")?);
        let api = Api {
            get_error: std::mem::transmute(symbol(c"NDL_DirectMediaGetError")?),
            video_open: std::mem::transmute(symbol(c"NDL_DirectVideoOpen")?),
            video_close: std::mem::transmute(symbol(c"NDL_DirectVideoClose")?),
            video_set_area: std::mem::transmute(symbol(c"NDL_DirectVideoSetArea")?),
            video_set_callback: std::mem::transmute(symbol(c"NDL_DirectVideoSetCallback")?),
            video_play: std::mem::transmute(symbol(c"NDL_DirectVideoPlay")?),
            video_play_with_callback: std::mem::transmute(symbol(c"NDL_DirectVideoPlayWithCallback")?),
            audio_open: std::mem::transmute(symbol(c"NDL_DirectAudioOpen")?),
            audio_close: std::mem::transmute(symbol(c"NDL_DirectAudioClose")?),
            audio_play: std::mem::transmute(symbol(c"NDL_DirectAudioPlay")?),
        };
        let app_id = CString::new(app_id).map_err(|e| e.to_string())?;
        if init(app_id.as_ptr(), std::ptr::null()) != 0 {
            return Err(format!("NDL_DirectMediaInit: {}", api.error()));
        }
        Ok(api)
    }
}

/// Feed-to-callback times, written by NDL's callback thread. The callback's userdata is the feed
/// time in microseconds since `EPOCH`.
static EPOCH: OnceLock<Instant> = OnceLock::new();
static DONE: AtomicU64 = AtomicU64::new(0);
static LAG_SUM_US: AtomicI64 = AtomicI64::new(0);
static LAG_COUNT: AtomicI64 = AtomicI64::new(0);
static LAG_MIN_US: AtomicI64 = AtomicI64::new(i64::MAX);
static LAG_MAX_US: AtomicI64 = AtomicI64::new(0);

fn micros_now() -> u64 {
    u64::try_from(EPOCH.get_or_init(Instant::now).elapsed().as_micros()).unwrap_or(u64::MAX)
}

extern "C" fn on_frame_done(fed_at_us: u64) {
    let lag = i64::try_from(micros_now().saturating_sub(fed_at_us)).unwrap_or(i64::MAX);
    DONE.fetch_add(1, Ordering::Relaxed);
    LAG_SUM_US.fetch_add(lag, Ordering::Relaxed);
    LAG_COUNT.fetch_add(1, Ordering::Relaxed);
    LAG_MIN_US.fetch_min(lag, Ordering::Relaxed);
    LAG_MAX_US.fetch_max(lag, Ordering::Relaxed);
}

/// Only one NDL video can be open per process; the video thread opens at most one at a time.
pub struct NdlDecoder {
    api: &'static Api,
    fed: u64,
    rejected: u64,
    done_at_open: u64,
    since: Instant,
    lag_window: (Instant, i64, i64),
}

impl NdlDecoder {
    pub fn open(app_id: &str, config: &MediaStreamConfig) -> Result<Self, String> {
        if config.codec != MediaVideoCodec::H264 {
            return Err(format!("NDL plays H.264 only, not {}", config.codec.label()));
        }
        let api = api(app_id)?;
        let width = c_int::try_from(config.width).map_err(|e| e.to_string())?;
        let height = c_int::try_from(config.height).map_err(|e| e.to_string())?;
        let mut info = VideoInfo {
            width,
            height,
            source: 0,
        };
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if (api.video_open)(&raw mut info) != 0 {
            return Err(format!("NDL_DirectVideoOpen {width}x{height}: {}", api.error()));
        }
        (api.video_set_callback)(on_frame_done);
        let (x, y, w, h) = fit_full_hd(width, height);
        (api.video_set_area)(x, y, w, h);
        eprintln!("ndl: open {width}x{height}@{} area {x},{y} {w}x{h}", config.fps);
        Ok(Self {
            api,
            fed: 0,
            rejected: 0,
            done_at_open: DONE.load(Ordering::Relaxed),
            since: Instant::now(),
            lag_window: (Instant::now(), 0, 0),
        })
    }

    fn report(&mut self) {
        let window = &mut self.lag_window;
        if window.0.elapsed() >= Duration::from_secs(1) {
            let (sum, count) = (LAG_SUM_US.swap(0, Ordering::Relaxed), LAG_COUNT.swap(0, Ordering::Relaxed));
            window.1 += sum;
            window.2 += count;
            if count > 0 {
                crate::set_display_lag_ms(Some(sum / count / 1000));
            }
            window.0 = Instant::now();
        }
        if self.since.elapsed() >= Duration::from_secs(5) {
            let (sum, count) = (self.lag_window.1, self.lag_window.2);
            eprintln!(
                "ndl: fed={} done={} rejected={} callback-lag avg={}ms min={}ms max={}ms",
                self.fed,
                self.presented_frames(),
                self.rejected,
                sum / count.max(1) / 1000,
                if count > 0 { LAG_MIN_US.swap(i64::MAX, Ordering::Relaxed) / 1000 } else { 0 },
                LAG_MAX_US.swap(0, Ordering::Relaxed) / 1000,
            );
            (self.lag_window.1, self.lag_window.2) = (0, 0);
            self.since = Instant::now();
        }
    }
}

/// NDL places the plane in 1920x1080 UI coordinates whatever the stream size; letterbox to fit.
fn fit_full_hd(width: c_int, height: c_int) -> (c_int, c_int, c_int, c_int) {
    let scaled_height = 1920 * height / width;
    if scaled_height <= 1080 {
        (0, (1080 - scaled_height) / 2, 1920, scaled_height)
    } else {
        let scaled_width = 1920 * 1080 / scaled_height;
        ((1920 - scaled_width) / 2, 0, scaled_width, 1080)
    }
}

impl VideoDecoder for NdlDecoder {
    fn decode(&mut self, frame: &EncodedFrame) -> Result<Decoded, String> {
        let size = u32::try_from(frame.data.len()).map_err(|e| e.to_string())?;
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let rc = (self.api.video_play_with_callback)(
            frame.data.as_ptr().cast(),
            size,
            micros_now(),
        );
        self.fed += 1;
        self.report();
        if rc == 0 {
            Ok(Decoded::Accepted)
        } else {
            // A refused access unit has never been seen to mean a dead decoder; the pipeline
            // requests a keyframe for the broken chain.
            self.rejected += 1;
            Ok(Decoded::Skipped)
        }
    }

    fn presented_frames(&self) -> u64 {
        DONE.load(Ordering::Relaxed) - self.done_at_open
    }
}

impl Drop for NdlDecoder {
    fn drop(&mut self) {
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        (self.api.video_close)();
        crate::set_display_lag_ms(None);
        eprintln!("ndl: closed");
    }
}

/// A raw H.264 path for streams that already provide complete Annex-B access units.
/// Unlike `NdlDecoder`, it uses the v1 API's timestamp-free `NDL_DirectVideoPlay`.
pub struct NdlDirectVideo {
    api: &'static Api,
    opened: bool,
}

impl NdlDirectVideo {
    pub fn open(app_id: &str, width: u32, height: u32) -> Result<Self, String> {
        let api = api(app_id)?;
        let width = c_int::try_from(width).map_err(|e| e.to_string())?;
        let height = c_int::try_from(height).map_err(|e| e.to_string())?;
        let mut info = VideoInfo {
            width,
            height,
            source: VIDEO_SOURCE_H264,
        };
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if (api.video_open)(&raw mut info) != 0 {
            return Err(format!(
                "NDL_DirectVideoOpen {width}x{height}: {}",
                api.error()
            ));
        }
        let (x, y, w, h) = fit_full_hd(width, height);
        if (api.video_set_area)(x, y, w, h) != 0 {
            (api.video_close)();
            return Err(format!("NDL_DirectVideoSetArea: {}", api.error()));
        }
        eprintln!("ndl: direct video open {width}x{height} area {x},{y} {w}x{h}");
        Ok(Self { api, opened: true })
    }

    pub fn play(&mut self, data: &[u8]) -> Result<(), String> {
        if !self.opened {
            return Err("NDL direct video is closed".into());
        }
        let size = u32::try_from(data.len()).map_err(|e| e.to_string())?;
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if (self.api.video_play)(data.as_ptr().cast_mut().cast(), size) != 0 {
            return Err(format!("NDL_DirectVideoPlay: {}", self.api.error()));
        }
        Ok(())
    }
}

impl Drop for NdlDirectVideo {
    fn drop(&mut self) {
        if self.opened {
            let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            (self.api.video_close)();
            self.opened = false;
        }
    }
}

/// NDL DirectMedia v1 PCM output. The format is retained because the API may keep the
/// configuration pointer after `NDL_DirectAudioOpen` returns.
pub struct NdlAudioOutput {
    api: &'static Api,
    info: AudioInfo,
    opened: bool,
}

impl NdlAudioOutput {
    pub fn open(app_id: &str, sample_rate: u32, channels: u32) -> Result<Self, String> {
        let frequency = match sample_rate {
            4_000 => 1,
            8_000 => 2,
            11_025 => 3,
            12_000 => 4,
            16_000 => 5,
            22_050 => 6,
            24_000 => 7,
            32_000 => 8,
            44_100 => 9,
            48_000 => 10,
            64_000 => 11,
            _ => return Err(format!("NDL PCM audio does not support {sample_rate} Hz")),
        };
        if !(1..=2).contains(&channels) {
            return Err(format!(
                "NDL PCM audio supports mono or stereo, not {channels} channels"
            ));
        }
        let api = api(app_id)?;
        let mut output = Self {
            api,
            info: AudioInfo {
                number_of_channel: channels,
                bit_per_sample: 16,
                no_delay_mode: AUDIO_NO_DELAY_CUSTOM,
                no_delay_upper_time: 48,
                no_delay_lower_time: 16,
                channel: AUDIO_CHANNEL_MAIN,
                source: AUDIO_SOURCE_PCM,
                frequency,
            },
            opened: false,
        };
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if (api.audio_open)(&raw mut output.info) != 0 {
            return Err(format!("NDL_DirectAudioOpen: {}", api.error()));
        }
        output.opened = true;
        eprintln!("ndl: direct PCM audio open {sample_rate} Hz, {channels} channel(s)");
        Ok(output)
    }

    pub fn play(&self, samples: &[i16]) -> Result<(), String> {
        if !self.opened {
            return Err("NDL direct audio is closed".into());
        }
        let size = u32::try_from(std::mem::size_of_val(samples)).map_err(|e| e.to_string())?;
        let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        if (self.api.audio_play)(samples.as_ptr().cast_mut().cast(), size) != 0 {
            return Err(format!("NDL_DirectAudioPlay: {}", self.api.error()));
        }
        Ok(())
    }
}

impl Drop for NdlAudioOutput {
    fn drop(&mut self) {
        if self.opened {
            let _guard = NDL_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            (self.api.audio_close)();
            self.opened = false;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::fit_full_hd;

    #[test]
    fn letterboxes_into_full_hd() {
        assert_eq!(fit_full_hd(2560, 1440), (0, 0, 1920, 1080));
        assert_eq!(fit_full_hd(1920, 800), (0, 140, 1920, 800));
        assert_eq!(fit_full_hd(1440, 1080), (240, 0, 1440, 1080));
    }
}
