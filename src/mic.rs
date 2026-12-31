//! mic.rs — microphone level probe for the `mic` CLI command (T-009).
//! Opens the default waveIn device for a short window on a 16 kHz mono PCM stream and
//! reports the peak level 0-100. No audio is kept or written anywhere.

use std::mem::size_of;
use std::time::Duration;
use windows::Win32::Media::Audio::{
    waveInAddBuffer, waveInClose, waveInGetNumDevs, waveInOpen, waveInPrepareHeader, waveInReset,
    waveInStart, waveInStop, waveInUnprepareHeader, CALLBACK_NULL, HWAVEIN, WAVEHDR, WAVEFORMATEX,
    WAVE_FORMAT_PCM, WAVE_MAPPER,
};

pub fn device_count() -> u32 {
    unsafe { waveInGetNumDevs() }
}

/// Capture `ms` milliseconds and return peak level 0-100.
pub fn probe(ms: u64) -> Result<u8, String> {
    if device_count() == 0 {
        return Err("no_input_device".to_string());
    }
    let rate = 16_000u32;
    let fmt = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_PCM as u16,
        nChannels: 1,
        nSamplesPerSec: rate,
        nAvgBytesPerSec: rate * 2,
        nBlockAlign: 2,
        wBitsPerSample: 16,
        cbSize: 0,
    };
    let mut handle = HWAVEIN::default();
    let rc = unsafe {
        waveInOpen(
            Some(&mut handle as *mut HWAVEIN),
            WAVE_MAPPER,
            &fmt as *const WAVEFORMATEX,
            None,
            None,
            CALLBACK_NULL,
        )
    };
    if rc != 0 {
        return Err(format!("waveInOpen rc={}", rc));
    }
    let bytes = (rate as usize * ms as usize / 1000) * 2;
    let mut buf = vec![0u8; bytes.max(2)];
    let mut hdr = WAVEHDR {
        lpData: windows::core::PSTR(buf.as_mut_ptr()),
        dwBufferLength: buf.len() as u32,
        ..Default::default()
    };
    let hdr_size = size_of::<WAVEHDR>() as u32;
    unsafe {
        let rc = waveInPrepareHeader(handle, &mut hdr, hdr_size);
        if rc != 0 {
            waveInClose(handle);
            return Err(format!("prepare rc={}", rc));
        }
        let rc = waveInAddBuffer(handle, &mut hdr, hdr_size);
        if rc != 0 {
            let _ = waveInUnprepareHeader(handle, &mut hdr, hdr_size);
            waveInClose(handle);
            return Err(format!("add_buffer rc={}", rc));
        }
        let rc = waveInStart(handle);
        if rc != 0 {
            let _ = waveInUnprepareHeader(handle, &mut hdr, hdr_size);
            waveInClose(handle);
            return Err(format!("start rc={}", rc));
        }
    }
    std::thread::sleep(Duration::from_millis(ms + 60));
    unsafe {
        let _ = waveInStop(handle);
        let _ = waveInReset(handle);
    }
    let recorded = (hdr.dwBytesRecorded as usize).min(buf.len());
    let mut peak = 0i32;
    for pair in buf[..recorded - recorded % 2].chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]) as i32;
        if s.abs() > peak {
            peak = s.abs();
        }
    }
    unsafe {
        let _ = waveInUnprepareHeader(handle, &mut hdr, hdr_size);
        let _ = waveInClose(handle);
    }
    let level = ((peak as f32 / 32768.0) * 100.0).round().clamp(0.0, 100.0) as u8;
    Ok(level)
}
