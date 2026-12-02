use std::collections::VecDeque;
use std::ptr;
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering::Relaxed};

use anyhow::{bail, Result};
use crossbeam_channel::Receiver;
use opusic_sys::*;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::*;
use windows_sys::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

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
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)?;
        let device = enumerator.GetDefaultAudioEndpoint(eRender, eMultimedia)?;
        let client: IAudioClient = device.Activate(CLSCTX_ALL, None)?;
        client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_EVENTCALLBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
                | direction,
            200_000,
            0,
            &format,
            None,
        )?;
        client.SetEventHandle(event.0)?;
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
    running: &AtomicBool,
    enabled: &AtomicBool,
    mut send: impl FnMut(&[u8]),
) -> Result<()> {
    let _com = Com::enter()?;
    let event = Event::new()?;
    let client = client(&event, AUDCLNT_STREAMFLAGS_LOOPBACK)?;
    let capture: IAudioCaptureClient = unsafe { client.GetService()? };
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
        bail!("Opus {error}");
    }
    let encoder = Encoder(raw);
    unsafe {
        opus_encoder_ctl(encoder.0, OPUS_SET_BITRATE_REQUEST, 96_000);
        opus_encoder_ctl(encoder.0, OPUS_SET_COMPLEXITY_REQUEST, 4);
        client.Start()?;
    }
    let mut samples = [0i16; CHUNK];
    let mut filled = 0;
    let mut compressed = [0u8; 512];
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
                        }
                        filled = 0;
                    }
                }
            }
            unsafe { capture.ReleaseBuffer(frames)? };
        }
    }
    unsafe { client.Stop()? };
    Ok(())
}

pub fn playback(
    running: &AtomicBool,
    volume: &AtomicU8,
    incoming: Receiver<AudioPacket>,
) -> Result<()> {
    let _com = Com::enter()?;
    let event = Event::new()?;
    let client = client(&event, 0)?;
    let render: IAudioRenderClient = unsafe { client.GetService()? };
    let capacity = unsafe { client.GetBufferSize()? };
    let mut error = 0;
    let raw = unsafe { opus_decoder_create(SAMPLE_RATE as i32, CHANNELS as i32, &mut error) };
    if raw.is_null() {
        bail!("Opus {error}");
    }
    let decoder = Decoder(raw);
    let mut decoded = [0i16; MAX_DECODE * CHANNELS];
    let mut queue = VecDeque::with_capacity(CHUNK * 4);
    unsafe {
        render.GetBuffer(capacity)?;
        render.ReleaseBuffer(capacity, AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)?;
        client.Start()?;
    }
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
                if queue.len() + CHUNK > CHUNK * 3 {
                    queue.drain(..CHUNK.min(queue.len()));
                }
                queue.extend(&decoded[..CHUNK]);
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
    Ok(())
}
