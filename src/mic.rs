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

/// T-039：按住说话用的流式采集（24 kHz 单声道 16 位；40 ms 一块，3 块轮转，采完的块重新入队）。
/// 只在按住热键期间打开，松手即关（Drop），空闲不占麦克风。
pub const CAPTURE_RATE: u32 = 24_000;
/// 每块采样数（40 ms）。
pub const CAPTURE_CHUNK: usize = 960;
const RING: usize = 3;
/// WAVEHDR.dwFlags 的「这块录满了」位。
const WHDR_DONE_BIT: u32 = 0x0000_0001;

struct Slot {
    data: Vec<u8>,
    hdr: Box<WAVEHDR>,
}

pub struct Capture {
    handle: HWAVEIN,
    slots: Vec<Slot>,
    closed: bool,
}

impl Capture {
    /// 打开默认输入设备并开始录；没有设备 / 被占用时返回原因（由调用方翻成人话）。
    pub fn open() -> Result<Self, String> {
        if device_count() == 0 {
            return Err("no_input_device".to_string());
        }
        let fmt = WAVEFORMATEX {
            wFormatTag: WAVE_FORMAT_PCM as u16,
            nChannels: 1,
            nSamplesPerSec: CAPTURE_RATE,
            nAvgBytesPerSec: CAPTURE_RATE * 2,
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
        let mut cap = Self {
            handle,
            slots: Vec::new(),
            closed: false,
        };
        let hdr_size = size_of::<WAVEHDR>() as u32;
        for _ in 0..RING {
            let data = vec![0u8; CAPTURE_CHUNK * 2];
            let mut hdr = Box::new(WAVEHDR {
                lpData: windows::core::PSTR(data.as_ptr() as *mut u8),
                dwBufferLength: data.len() as u32,
                ..Default::default()
            });
            let rc = unsafe { waveInPrepareHeader(cap.handle, &mut *hdr as *mut WAVEHDR, hdr_size) };
            if rc != 0 {
                drop(cap);
                return Err(format!("prepare rc={}", rc));
            }
            let rc = unsafe { waveInAddBuffer(cap.handle, &mut *hdr as *mut WAVEHDR, hdr_size) };
            if rc != 0 {
                drop(cap);
                return Err(format!("add_buffer rc={}", rc));
            }
            cap.slots.push(Slot { data, hdr });
        }
        let rc = unsafe { waveInStart(cap.handle) };
        if rc != 0 {
            drop(cap);
            return Err(format!("start rc={}", rc));
        }
        Ok(cap)
    }

    /// 非阻塞取走已经录满的块（按 16 位小端转成采样），并把空块重新入队。返回这次取到的采样数。
    pub fn poll(&mut self, out: &mut Vec<i16>) -> usize {
        if self.closed {
            return 0;
        }
        let hdr_size = size_of::<WAVEHDR>() as u32;
        let mut got = 0usize;
        for slot in self.slots.iter_mut() {
            if slot.hdr.dwFlags & WHDR_DONE_BIT == 0 {
                continue;
            }
            let n = (slot.hdr.dwBytesRecorded as usize).min(slot.data.len());
            for pair in slot.data[..n - n % 2].chunks_exact(2) {
                out.push(i16::from_le_bytes([pair[0], pair[1]]));
            }
            got += n / 2;
            slot.hdr.dwFlags = 0;
            slot.hdr.dwBytesRecorded = 0;
            let _ = unsafe {
                waveInAddBuffer(self.handle, &mut *slot.hdr as *mut WAVEHDR, hdr_size)
            };
        }
        got
    }

}

impl Drop for Capture {
    fn drop(&mut self) {
        if self.closed {
            return;
        }
        self.closed = true;
        unsafe {
            let _ = waveInStop(self.handle);
            let _ = waveInReset(self.handle);
        }
        let hdr_size = size_of::<WAVEHDR>() as u32;
        for slot in self.slots.iter_mut() {
            unsafe {
                let _ = waveInUnprepareHeader(self.handle, &mut *slot.hdr as *mut WAVEHDR, hdr_size);
            }
        }
        unsafe {
            let _ = waveInClose(self.handle);
        }
    }
}
