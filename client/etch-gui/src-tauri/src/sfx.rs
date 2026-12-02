use std::collections::HashMap;
use std::io::Cursor;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{ErrorKind, SampleFormat};
use rubato::{Resampler, FixedAsync, PolynomialDegree};

const BUILTIN_SOUNDS: &[(&str, &[u8])] = &[
    ("mute",              include_bytes!("../../static/sfx/mute.wav")),
    ("unmute",            include_bytes!("../../static/sfx/unmute.wav")),
    ("deafen",            include_bytes!("../../static/sfx/deafen.wav")),
    ("undeafen",          include_bytes!("../../static/sfx/undeafen.wav")),
    ("server_join",       include_bytes!("../../static/sfx/server_join.wav")),
    ("server_disconnect", include_bytes!("../../static/sfx/server_disconnect.wav")),
    ("user_join",         include_bytes!("../../static/sfx/user_join.wav")),
    ("user_leave",        include_bytes!("../../static/sfx/user_leave.wav")),
    ("new_notif",         include_bytes!("../../static/sfx/new_notif.wav")),
];

/// More underruns than this in a second means the device is stuck failing, not glitching under load.
const MAX_XRUNS_PER_SEC: u32 = 20;

// ---------------------------------------------------------------------------
// WAV loading
// ---------------------------------------------------------------------------

struct Sound {
    stereo: Vec<f32>, // interleaved
    rate: u32,
}

fn decode_wav(bytes: &[u8]) -> Result<Sound, hound::Error> {
    let reader = hound::WavReader::new(Cursor::new(bytes))?;
    let spec = reader.spec();
    let src_channels = spec.channels as usize;

    let raw = reader
        .into_samples::<i16>()
        .map(|s| s.map(|s| s as f32 / i16::MAX as f32))
        .collect::<Result<Vec<f32>, _>>()?;

    // Ensure interleaved stereo
    let stereo: Vec<f32> = match src_channels {
        1 => raw.iter().flat_map(|&s| [s, s]).collect(),
        2 => raw,
        _ => raw.chunks(src_channels)
            .flat_map(|frame| [frame[0], frame.get(1).copied().unwrap_or(frame[0])])
            .collect(),
    };
    Ok(Sound { stereo, rate: spec.sample_rate })
}

fn resample(sound: &Sound, target_rate: u32) -> Vec<f32> {
    if sound.rate == target_rate {
        return sound.stereo.clone();
    }

    // Resample each channel independently, then re-interleave
    let left: Vec<f32> = sound.stereo.iter().step_by(2).copied().collect();
    let right: Vec<f32> = sound.stereo.iter().skip(1).step_by(2).copied().collect();

    let ratio = target_rate as f64 / sound.rate as f64;
    let left_r = resample_channel(&left, ratio);
    let right_r = resample_channel(&right, ratio);

    let len = left_r.len().min(right_r.len());
    let mut result = Vec::with_capacity(len * 2);
    for i in 0..len {
        result.push(left_r[i]);
        result.push(right_r[i]);
    }

    log::debug!(
        "Resampled SFX: {} → {} Hz ({} → {} frames)",
        sound.rate, target_rate, sound.stereo.len() / 2, len
    );
    result
}

fn resample_channel(samples: &[f32], ratio: f64) -> Vec<f32> {
    let chunk_size = 1024;
    let mut resampler = rubato::Async::<f32>::new_poly(
        ratio, 1.1, PolynomialDegree::Cubic, chunk_size, 1, FixedAsync::Input,
    ).expect("Failed to create resampler");

    let max_out = resampler.output_frames_max();
    let mut output = Vec::with_capacity((samples.len() as f64 * ratio) as usize + max_out);
    let mut out_buf = vec![0.0f32; max_out];

    for chunk in samples.chunks(chunk_size) {
        let input = if chunk.len() < chunk_size {
            let mut padded = chunk.to_vec();
            padded.resize(chunk_size, 0.0);
            padded
        } else {
            chunk.to_vec()
        };

        use rubato::audioadapter_buffers::direct::InterleavedSlice;
        let in_adapter = InterleavedSlice::new(&input, 1, chunk_size).unwrap();
        let mut out_adapter = InterleavedSlice::new_mut(&mut out_buf, 1, max_out).unwrap();
        let (_, frames_out) = resampler.process_into_buffer(
            &in_adapter, &mut out_adapter, None,
        ).unwrap();
        output.extend_from_slice(&out_buf[..frames_out]);
    }
    output
}

fn load_sounds(data_dir: &Path) -> HashMap<String, Sound> {
    let mut sounds: HashMap<String, Sound> = BUILTIN_SOUNDS
        .iter()
        .map(|(name, bytes)| {
            (name.to_string(), decode_wav(bytes).expect("built-in SFX is a valid WAV"))
        })
        .collect();

    // Apply user SFX overrides from settings
    let settings = etch_core::settings::load(data_dir);
    for (name, path) in &settings.sfx_paths {
        match std::fs::read(path) {
            Ok(bytes) => match decode_wav(&bytes) {
                Ok(sound) => {
                    log::info!("[sfx] Loaded custom SFX '{name}' from {path}");
                    sounds.insert(name.clone(), sound);
                }
                Err(e) => log::warn!("[sfx] Invalid WAV for '{name}' at {path}, using default: {e}"),
            },
            Err(e) => log::warn!("[sfx] Failed to read custom SFX '{name}' from {path}: {e}"),
        }
    }
    sounds
}

// ---------------------------------------------------------------------------
// Types
// ---------------------------------------------------------------------------

enum Msg {
    Play { name: String, volume: f32 },
    StreamFailed,
}

struct PlayCmd {
    samples: Arc<Vec<f32>>, // interleaved stereo
    volume: f32,
}

struct ActiveVoice {
    samples: Arc<Vec<f32>>, // interleaved stereo
    position: usize,        // index into interleaved array (advances by 2 per frame)
    volume: f32,
}

// ---------------------------------------------------------------------------
// SfxPlayer — Send + Sync, stored as Tauri managed state
// ---------------------------------------------------------------------------

/// The output stream lives on its own thread, which drops it when it fails and opens a new
/// one for the next sound, so a broken audio server costs sounds rather than a restart.
pub struct SfxPlayer {
    tx: Sender<Msg>,
}

impl SfxPlayer {
    pub fn new(data_dir: &Path) -> Self {
        let sounds = load_sounds(data_dir);
        let (tx, rx) = mpsc::channel();
        let failed_tx = tx.clone();
        std::thread::Builder::new()
            .name("sfx".into())
            .spawn(move || run(sounds, rx, failed_tx))
            .expect("Failed to spawn SFX thread");
        Self { tx }
    }

    pub fn play(&self, name: &str, volume: f32) {
        let _ = self.tx.send(Msg::Play {
            name: name.to_string(),
            volume: volume.clamp(0.0, 1.0),
        });
    }
}

fn run(sounds: HashMap<String, Sound>, rx: Receiver<Msg>, failed_tx: Sender<Msg>) {
    let open = || {
        Output::open(&sounds, failed_tx.clone())
            .map_err(|e| log::warn!("[sfx] Could not open audio output: {e}"))
            .ok()
    };
    let mut output = open();

    for msg in rx {
        match msg {
            Msg::StreamFailed => output = None,
            Msg::Play { name, volume } => {
                if output.is_none() {
                    output = open();
                }
                if let Some(output) = &output {
                    output.play(&name, volume);
                }
            }
        }
    }
}

struct Output {
    _stream: cpal::Stream,
    voice_tx: Sender<PlayCmd>,
    library: HashMap<String, Arc<Vec<f32>>>, // resampled to the device rate
}

impl Output {
    fn open(sounds: &HashMap<String, Sound>, failed_tx: Sender<Msg>) -> Result<Self, Box<dyn std::error::Error>> {
        let host = cpal::default_host();
        let device = host.default_output_device().ok_or("no default output device")?;
        let supported = device.default_output_config()?;
        let sample_format = supported.sample_format();
        let channels = supported.channels() as usize;
        let device_rate = supported.sample_rate();
        log::info!("[sfx] Output: {} Hz, {} ch, {:?}", device_rate, channels, sample_format);

        // POTENTIAL FIX: buffer underrun/overrun on Arch (PipeWire/PulseAudio).
        // The default buffer size can be very small on some systems, causing
        // constant underruns.  1024 frames ≈ 21ms at 48kHz — imperceptible for
        // SFX but should give the audio thread enough headroom.  Untested on
        // the affected machine.
        let buffer_size = match supported.buffer_size() {
            cpal::SupportedBufferSize::Range { min, max } => {
                cpal::BufferSize::Fixed(1024.clamp(*min, *max))
            }
            cpal::SupportedBufferSize::Unknown => cpal::BufferSize::Default,
        };
        let config = cpal::StreamConfig {
            channels: supported.channels(),
            sample_rate: supported.sample_rate(),
            buffer_size,
        };

        let library = sounds
            .iter()
            .map(|(name, sound)| (name.clone(), Arc::new(resample(sound, device_rate))))
            .collect();

        let (voice_tx, voice_rx) = mpsc::channel();
        let stream = build_output_stream(
            &device, config, sample_format, channels, voice_rx, error_handler(failed_tx),
        )?;
        stream.play()?;

        Ok(Self { _stream: stream, voice_tx, library })
    }

    fn play(&self, name: &str, volume: f32) {
        match self.library.get(name) {
            Some(samples) => {
                let _ = self.voice_tx.send(PlayCmd { samples: Arc::clone(samples), volume });
            }
            None => log::warn!("[sfx] Unknown sound: {name}"),
        }
    }
}

/// cpal keeps calling this for as long as a failed stream exists, so it reports once and
/// leaves dropping the stream to the SFX thread.
fn error_handler(failed_tx: Sender<Msg>) -> impl FnMut(cpal::Error) + Send + 'static {
    let mut failed = false;
    let mut xrun_window = Instant::now();
    let mut xruns = 0;

    move |err| {
        if failed {
            return;
        }
        match err.kind() {
            ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied => return,
            ErrorKind::Xrun => {
                if xrun_window.elapsed() >= Duration::from_secs(1) {
                    xrun_window = Instant::now();
                    xruns = 0;
                }
                xruns += 1;
                if xruns < MAX_XRUNS_PER_SEC {
                    return;
                }
            }
            _ => {}
        }
        failed = true;
        log::error!("[sfx] Audio output failed: {err}");
        let _ = failed_tx.send(Msg::StreamFailed);
    }
}

// ---------------------------------------------------------------------------
// cpal stream — mixing happens directly in the audio callback
// ---------------------------------------------------------------------------

fn build_output_stream(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    sample_format: SampleFormat,
    channels: usize,
    voice_rx: Receiver<PlayCmd>,
    on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, Box<dyn std::error::Error>> {
    // Mixing is done inside the callback: drain new play commands, sum active
    // voices, write stereo to device channels.  This avoids ring-buffer timing
    // issues entirely — the callback fires at exactly the device sample rate.
    macro_rules! build {
        ($t:ty, $from_f32:expr) => {{
            let from_f32: fn(f32) -> $t = $from_f32;
            let mut voices: Vec<ActiveVoice> = Vec::new();

            device.build_output_stream(
                config,
                move |data: &mut [$t], _: &cpal::OutputCallbackInfo| {
                    // Pick up any new play commands
                    while let Ok(cmd) = voice_rx.try_recv() {
                        voices.push(ActiveVoice {
                            samples: cmd.samples,
                            position: 0,
                            volume: cmd.volume,
                        });
                    }

                    if voices.is_empty() {
                        // Fast path: silence
                        for s in data.iter_mut() { *s = from_f32(0.0); }
                        return;
                    }

                    for frame in data.chunks_mut(channels) {
                        let mut left = 0.0f32;
                        let mut right = 0.0f32;

                        for voice in voices.iter_mut() {
                            if voice.position + 1 < voice.samples.len() {
                                left  += voice.samples[voice.position]     * voice.volume;
                                right += voice.samples[voice.position + 1] * voice.volume;
                                voice.position += 2;
                            }
                        }

                        left = left.clamp(-1.0, 1.0);
                        right = right.clamp(-1.0, 1.0);

                        // Map stereo SFX to device channel layout
                        if channels == 1 {
                            frame[0] = from_f32((left + right) * 0.5);
                        } else {
                            frame[0] = from_f32(left);
                            frame[1] = from_f32(right);
                            for ch in frame.iter_mut().skip(2) { *ch = from_f32(0.0); }
                        }
                    }

                    voices.retain(|v| v.position + 1 < v.samples.len());
                },
                on_error,
                None,
            )?
        }};
    }

    Ok(match sample_format {
        SampleFormat::F32 => build!(f32, |s| s),
        SampleFormat::I16 => build!(i16, |s: f32|
            (s * i16::MAX as f32).clamp(i16::MIN as f32, i16::MAX as f32) as i16),
        SampleFormat::I32 => build!(i32, |s: f32|
            (s * i32::MAX as f32).clamp(i32::MIN as f32, i32::MAX as f32) as i32),
        SampleFormat::U16 => build!(u16, |s: f32|
            ((s + 1.0) * i16::MAX as f32).clamp(0.0, u16::MAX as f32) as u16),
        fmt => return Err(format!("unsupported output sample format {fmt:?}").into()),
    })
}
