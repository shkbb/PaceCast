use std::collections::VecDeque;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

use anyhow::{bail, Context, Result};
use crossbeam_channel::Receiver;
use opusic_sys::*;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

use crate::diagnostics;

const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: usize = 2;
const FRAME_SAMPLES: usize = 480;
const CHUNK: usize = FRAME_SAMPLES * CHANNELS;
const MAX_DECODE: usize = 5760;
pub type AudioPacket = ([u8; 512], usize);

struct Com;
impl Com {
    fn enter() -> Result<Self> {
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        Ok(Self)
    }
}

impl Drop for Com {
    fn drop(&mut self) {
        unsafe { CoUninitialize() }
    }
}

struct Event(HANDLE);
impl Event {
    fn new() -> Result<Self> {
        let raw = unsafe { CreateEventW(ptr::null(), 0, 0, ptr::null()) };
        if raw.is_null() {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Self(HANDLE(raw)))
    }

    fn ready(&self) -> bool {
        unsafe { WaitForSingleObject(self.0 .0, 35) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0 .0) };
    }
}

fn client(event: &Event, direction: u32) -> Result<IAudioClient> {
    let format = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: CHANNELS as u16,
        nSamplesPerSec: SAMPLE_RATE,
        nAvgBytesPerSec: SAMPLE_RATE * CHANNELS as u32 * 2,
        nBlockAlign: CHANNELS as u16 * 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
                .context("WASAPI enumerate devices")?;
        let device = enumerator
            .GetDefaultAudioEndpoint(eRender, eMultimedia)
            .context("WASAPI default playback endpoint")?;
        let client: IAudioClient = device
            .Activate(CLSCTX_ALL, None)
            .context("WASAPI activate endpoint")?;
        client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                    | direction,
                200_000,
                0,
                &format,
                None,
            )
            .context("WASAPI initialize stream")?;
        client
            .SetEventHandle(event.0)
            .context("WASAPI set audio event")?;
        Ok(client)
    }
}

struct Encoder(*mut OpusEncoder);
impl Drop for Encoder {
    fn drop(&mut self) {
        unsafe { opus_encoder_destroy(self.0) }
    }
}

struct Decoder(*mut OpusDecoder);
impl Drop for Decoder {
    fn drop(&mut self) {
        unsafe { opus_decoder_destroy(self.0) }
    }
}

pub fn capture(
    session: usize,
    running: &AtomicBool,
    enabled: &AtomicBool,
    mut send: impl FnMut(&[u8]),
) -> Result<()> {
    let _com = Com::enter()?;
    let event = Event::new()?;
    let client = client(&event, AUDCLNT_STREAMFLAGS_LOOPBACK)?;
    let capture: IAudioCaptureClient =
        unsafe { client.GetService() }.context("WASAPI capture service")?;
    let mut error = 0;
    let raw = unsafe {
        opus_encoder_create(
            SAMPLE_RATE as i32,
            CHANNELS as i32,
            OPUS_APPLICATION_RESTRICTED_LOWDELAY,
            &mut error,
        )
    };
    if raw.is_null() {
        bail!("Opus create encoder: {error}");
    }
    let encoder = Encoder(raw);
    unsafe {
        opus_encoder_ctl(encoder.0, OPUS_SET_BITRATE_REQUEST, 96_000);
        opus_encoder_ctl(encoder.0, OPUS_SET_COMPLEXITY_REQUEST, 4);
        client.Start().context("WASAPI start loopback capture")?;
    }
    diagnostics::info!(
        "audio.capture",
        "session={session} wasapi_loopback_ready rate={SAMPLE_RATE} channels={CHANNELS}"
    );
    let mut samples = [0i16; CHUNK];
    let mut filled = 0;
    let mut compressed = [0u8; 512];
    let mut encode_errors = 0u64;
    while running.load(Relaxed) {
        if !event.ready() {
            continue;
        }
        let enabled = enabled.load(Relaxed);
        if !enabled {
            filled = 0;
        }
        while unsafe { capture.GetNextPacketSize()? } > 0 {
            let (mut data, mut frames, mut flags) = (ptr::null_mut(), 0, 0);
            unsafe { capture.GetBuffer(&mut data, &mut frames, &mut flags, None, None)? };
            if enabled {
                let count = frames as usize * CHANNELS;
                let silent = flags & AUDCLNT_BUFFERFLAGS_SILENT.0 as u32 != 0 || data.is_null();
                let mut offset = 0;
                while offset < count {
                    let take = (CHUNK - filled).min(count - offset);
                    let target = &mut samples[filled..filled + take];
                    if silent {
                        target.fill(0);
                    } else {
                        let source =
                            unsafe { slice::from_raw_parts(data.cast::<i16>().add(offset), take) };
                        target.copy_from_slice(source);
                    }
                    filled += take;
                    offset += take;
                    if filled == CHUNK {
                        let len = unsafe {
                            opus_encode(
                                encoder.0,
                                samples.as_ptr(),
                                FRAME_SAMPLES as i32,
                                compressed.as_mut_ptr(),
                                compressed.len() as i32,
                            )
                        };
                        if len > 0 {
                            send(&compressed[..len as usize]);
                        } else if len < 0 {
                            encode_errors += 1;
                            if encode_errors == 1 {
                                diagnostics::warn!(
                                    "audio.capture",
                                    "session={session} opus_encode_error={len}"
                                );
                            }
                        }
                        filled = 0;
                    }
                }
            }
            unsafe { capture.ReleaseBuffer(frames)? };
        }
    }
    unsafe { client.Stop()? };
    diagnostics::info!(
        "audio.capture",
        "session={session} stopped opus_errors={encode_errors}"
    );
    Ok(())
}

pub fn playback(
    session: usize,
    running: &AtomicBool,
    volume: &AtomicU8,
    incoming: Receiver<AudioPacket>,
) -> Result<()> {
    let _com = Com::enter()?;
    let event = Event::new()?;
    let client = client(&event, 0)?;
    let render: IAudioRenderClient =
        unsafe { client.GetService() }.context("WASAPI playback service")?;
    let capacity = unsafe { client.GetBufferSize()? };
    let mut error = 0;
    let raw = unsafe { opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut error) };
    if raw.is_null() {
        bail!("Opus create decoder: {error}");
    }
    let decoder = Decoder(raw);
    let mut decoded = [0i16; MAX_DECODE * CHANNELS];
    let mut queue = VecDeque::with_capacity(CHUNK * 4);
    unsafe {
        render.GetBuffer(capacity)?;
        render.ReleaseBuffer(capacity, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        client.Start().context("WASAPI start playback")?;
    }
    diagnostics::info!("audio.playback", "session={session} wasapi_ready rate={SAMPLE_RATE} channels={CHANNELS} buffer_frames={capacity}");
    let mut decoded_packets = 0u64;
    let mut decode_errors = 0u64;
    let mut queue_dropped = 0u64;
    while running.load(Relaxed) {
        if !event.ready() {
            continue;
        }
        for (data, len) in incoming.try_iter() {
            let frames = unsafe {
                opus_decode(
                    decoder.0,
                    data.as_ptr(),
                    len as i32,
                    decoded.as_mut_ptr(),
                    MAX_DECODE as i32,
                    0,
                )
            };
            if frames == FRAME_SAMPLES as i32 {
                decoded_packets += 1;
                if decoded_packets == 1 {
                    diagnostics::info!(
                        "audio.playback",
                        "session={session} first_opus_packet_decoded"
                    );
                }
                if queue.len() + CHUNK > CHUNK * 3 {
                    queue.drain(..CHUNK.min(queue.len()));
                    queue_dropped += 1;
                }
                queue.extend(&decoded[..CHUNK]);
            } else {
                decode_errors += 1;
                if decode_errors == 1 {
                    diagnostics::warn!(
                        "audio.playback",
                        "session={session} opus_decode_unexpected_frame_count={frames}"
                    );
                }
            }
        }
        let padding = unsafe { client.GetCurrentPadding()? };
        let frames = capacity
            .min((FRAME_SAMPLES as u32 * 2).max(capacity / 2))
            .saturating_sub(padding);
        if frames == 0 {
            continue;
        }
        let gain = i32::from(volume.load(Relaxed));
        unsafe {
            let output = render.GetBuffer(frames)?;
            if gain == 0 || queue.is_empty() {
                let consumed = (frames as usize * CHANNELS).min(queue.len());
                queue.drain(..consumed);
                render.ReleaseBuffer(frames, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
            } else {
                let output =
                    slice::from_raw_parts_mut(output.cast::<i16>(), frames as usize * CHANNELS);
                for sample in output {
                    *sample = (i32::from(queue.pop_front().unwrap_or(0)) * gain / 100) as i16;
                }
                render.ReleaseBuffer(frames, 0)?;
            }
        }
    }
    unsafe { client.Stop()? };
    diagnostics::info!("audio.playback", "session={session} stopped decoded_packets={decoded_packets} opus_errors={decode_errors} render_queue_dropped={queue_dropped}");
    Ok(())
}
