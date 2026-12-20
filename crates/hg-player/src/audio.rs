//! WinMM waveOut 音频输出：48 kHz 立体声 S16 PCM，4 个 100 ms 缓冲轮转播放。

use std::sync::Arc;

const WAVE_MAPPER: u32 = 0xFFFF_FFFF;
const CALLBACK_NULL: u32 = 0;
const TIME_BYTES: u32 = 4;
const WHDR_DONE: u32 = 0x0000_0001;
const SLOT_FRAMES: usize = 4800; // 100 ms @ 48 kHz
const SLOT_COUNT: usize = 4;
const CHANNELS: usize = 2;
const BYTES_PER_FRAME: usize = CHANNELS * 2;
const BYTES_PER_SEC: f64 = 48_000.0 * BYTES_PER_FRAME as f64;

#[repr(C)]
#[derive(Clone, Copy)]
struct WaveFormatEx {
    w_format_tag: u16,
    n_channels: u16,
    n_samples_per_sec: u32,
    n_avg_bytes_per_sec: u32,
    n_block_align: u16,
    w_bits_per_sample: u16,
    cb_size: u16,
}

#[repr(C)]
struct WaveHdr {
    lp_data: *mut u8,
    dw_buffer_length: u32,
    dw_bytes_recorded: u32,
    dw_user: usize,
    dw_flags: u32,
    dw_loops: u32,
    lp_next: *mut WaveHdr,
    reserved: usize,
}

#[repr(C)]
struct MmTime {
    w_type: u32,
    u: [u32; 2],
}

#[link(name = "winmm")]
unsafe extern "system" {
    fn waveOutOpen(phwo: *mut usize, u_device_id: u32, pwfx: *const WaveFormatEx, dw_callback: usize, dw_instance: usize, fdw_open: u32) -> u32;
    fn waveOutPrepareHeader(hwo: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutUnprepareHeader(hwo: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutWrite(hwo: usize, pwh: *mut WaveHdr, cbwh: u32) -> u32;
    fn waveOutReset(hwo: usize) -> u32;
    fn waveOutClose(hwo: usize) -> u32;
    fn waveOutPause(hwo: usize) -> u32;
    fn waveOutRestart(hwo: usize) -> u32;
    fn waveOutGetPosition(hwo: usize, pmmt: *mut MmTime, cbmmt: u32) -> u32;
    fn waveOutSetVolume(hwo: usize, dwvolume: u32) -> u32;
}

struct Slot {
    data: Vec<i16>,
    hdr: WaveHdr,
    queued: bool,
}

pub struct AudioOut {
    handle: usize,
    slots: Vec<Box<Slot>>,
    samples: Arc<Vec<i16>>,
    next_frame: f64,
    total_frames: usize,
    start_frame: usize,
    speed: f64,
    written_frames: u64,
    paused: bool,
    failed: bool,
}

/// 将源 PCM（48 kHz 立体声 S16）按 `speed` 线性重采样写入一个输出槽。
/// 返回实际写入的输出帧数与新的源位置（帧，含小数）。
fn fill_slot(
    samples: &[i16],
    total_frames: usize,
    pos: f64,
    speed: f64,
    out: &mut [i16],
    max_frames: usize,
) -> (usize, f64) {
    if max_frames == 0 || total_frames == 0 || pos >= total_frames as f64 - 1e-9 {
        return (0, pos);
    }
    let speed = speed.clamp(0.25, 4.0);
    let remain_src = (total_frames as f64 - pos).max(0.0);
    let frames = ((remain_src / speed).ceil() as usize).min(max_frames);
    if frames == 0 {
        return (0, pos);
    }
    if (speed - 1.0).abs() < 1e-6 {
        let i0 = pos.floor() as usize;
        let frames = frames.min(total_frames.saturating_sub(i0));
        let src_start = i0 * CHANNELS;
        out[..frames * CHANNELS].copy_from_slice(&samples[src_start..src_start + frames * CHANNELS]);
        return (frames, pos + frames as f64);
    }
    for i in 0..frames {
        let src_pos = pos + i as f64 * speed;
        let i0 = (src_pos.floor() as usize).min(total_frames - 1);
        let frac = (src_pos - i0 as f64) as f32;
        let i1 = (i0 + 1).min(total_frames - 1);
        for ch in 0..CHANNELS {
            let a = samples[i0 * CHANNELS + ch] as f32;
            let b = samples[i1 * CHANNELS + ch] as f32;
            let v = a + (b - a) * frac;
            out[i * CHANNELS + ch] = v.round().clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        }
    }
    (frames, pos + frames as f64 * speed)
}

impl AudioOut {
    /// `samples` 为 48 kHz 立体声 S16 交错 PCM；从 `start_frame` 开始播放。
    pub fn open(samples: Arc<Vec<i16>>, start_frame: usize) -> Result<AudioOut, String> {
        Self::open_at_speed(samples, start_frame, 1.0, 1.0)
    }

    /// 以指定播放倍速（0.25..=4.0）与音量（0.0..=1.0）打开音频输出。
    pub fn open_at_speed(
        samples: Arc<Vec<i16>>,
        start_frame: usize,
        speed: f64,
        volume: f32,
    ) -> Result<AudioOut, String> {
        let wfx = WaveFormatEx {
            w_format_tag: 1, // WAVE_FORMAT_PCM
            n_channels: CHANNELS as u16,
            n_samples_per_sec: 48_000,
            n_avg_bytes_per_sec: 48_000 * BYTES_PER_FRAME as u32,
            n_block_align: BYTES_PER_FRAME as u16,
            w_bits_per_sample: 16,
            cb_size: 0,
        };
        let mut handle: usize = 0;
        let r = unsafe { waveOutOpen(&mut handle, WAVE_MAPPER, &wfx, 0, 0, CALLBACK_NULL) };
        if r != 0 || handle == 0 {
            return Err(format!("waveOutOpen 失败（code={r}）"));
        }
        let mut slots: Vec<Box<Slot>> = Vec::with_capacity(SLOT_COUNT);
        for _ in 0..SLOT_COUNT {
            let hdr: WaveHdr = unsafe { std::mem::zeroed() };
            slots.push(Box::new(Slot {
                data: vec![0i16; SLOT_FRAMES * CHANNELS],
                hdr,
                queued: false,
            }));
        }
        let total_frames = samples.len() / CHANNELS;
        let start = start_frame.min(total_frames);
        let mut out = AudioOut {
            handle,
            slots,
            samples,
            next_frame: start as f64,
            total_frames,
            start_frame: start,
            speed: speed.clamp(0.25, 4.0),
            written_frames: 0,
            paused: false,
            failed: false,
        };
        // 先暂停，等首帧就绪后再 resume，避免音频先于画面起播
        unsafe {
            waveOutPause(handle);
        }
        out.paused = true;
        out.set_volume(volume);
        out.feed();
        Ok(out)
    }

    fn slot_size() -> u32 {
        std::mem::size_of::<WaveHdr>() as u32
    }

    /// 尽可能填满空闲缓冲槽（最多 4×100 ms）。
    pub fn feed(&mut self) {
        if self.failed {
            return;
        }
        let handle = self.handle;
        let total = self.total_frames;
        for slot in self.slots.iter_mut() {
            if slot.queued && (slot.hdr.dw_flags & WHDR_DONE) == 0 {
                continue;
            }
            if slot.queued {
                unsafe {
                    waveOutUnprepareHeader(handle, &mut slot.hdr, Self::slot_size());
                }
                slot.queued = false;
            }
            if self.next_frame >= total as f64 - 1e-9 {
                continue;
            }
            let (frames, new_pos) = fill_slot(
                &self.samples,
                total,
                self.next_frame,
                self.speed,
                &mut slot.data,
                SLOT_FRAMES,
            );
            if frames == 0 {
                continue;
            }
            slot.hdr.lp_data = slot.data.as_mut_ptr() as *mut u8;
            slot.hdr.dw_buffer_length = (frames * BYTES_PER_FRAME) as u32;
            slot.hdr.dw_flags = 0;
            slot.hdr.dw_loops = 0;
            let prep = unsafe { waveOutPrepareHeader(handle, &mut slot.hdr, Self::slot_size()) };
            if prep != 0 {
                continue;
            }
            let wrote = unsafe { waveOutWrite(handle, &mut slot.hdr, Self::slot_size()) };
            if wrote != 0 {
                unsafe {
                    waveOutUnprepareHeader(handle, &mut slot.hdr, Self::slot_size());
                }
                self.failed = true;
                return;
            }
            slot.queued = true;
            self.next_frame = new_pos;
            self.written_frames += frames as u64;
        }
    }

    /// 输出已播放的秒数（waveOutGetPosition TIME_BYTES，按输出时钟计）。
    fn output_position_secs(&self) -> f64 {
        let mut mmt = MmTime { w_type: TIME_BYTES, u: [0; 2] };
        let r = unsafe { waveOutGetPosition(self.handle, &mut mmt, std::mem::size_of::<MmTime>() as u32) };
        if r != 0 {
            return 0.0;
        }
        mmt.u[0] as f64 / BYTES_PER_SEC
    }

    /// 已播放的源时间秒数（本次打开起点算起，已按倍速换算）。
    pub fn position_secs(&self) -> f64 {
        let src_total = self.total_frames.saturating_sub(self.start_frame) as f64 / 48_000.0;
        (self.output_position_secs() * self.speed).clamp(0.0, src_total)
    }

    /// 从本次打开起点（`start_frame`）算起可播放的源时长秒数。
    pub fn total_secs(&self) -> f64 {
        self.total_frames.saturating_sub(self.start_frame) as f64 / 48_000.0
    }

    /// 是否所有样本都已写入并播完（源耗尽且输出缓冲已播放完）。
    pub fn is_drained(&self) -> bool {
        if self.next_frame < self.total_frames as f64 - 1e-9 {
            return false;
        }
        let written_secs = self.written_frames as f64 / 48_000.0;
        self.output_position_secs() >= written_secs - 0.02
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn pause(&mut self) {
        if self.paused {
            return;
        }
        self.paused = true;
        unsafe {
            waveOutPause(self.handle);
        }
    }

    pub fn resume(&mut self) {
        if !self.paused {
            return;
        }
        self.paused = false;
        unsafe {
            waveOutRestart(self.handle);
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        let v = (volume.clamp(0.0, 1.0) * 65535.0) as u32;
        unsafe {
            waveOutSetVolume(self.handle, v | (v << 16));
        }
    }
}

impl Drop for AudioOut {
    fn drop(&mut self) {
        if self.handle != 0 {
            unsafe {
                waveOutReset(self.handle);
                for slot in self.slots.iter_mut() {
                    if slot.queued {
                        waveOutUnprepareHeader(self.handle, &mut slot.hdr, Self::slot_size());
                        slot.queued = false;
                    }
                }
                waveOutClose(self.handle);
            }
            self.handle = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{fill_slot, CHANNELS};

    fn stereo_frames(pairs: &[(i16, i16)]) -> Vec<i16> {
        let mut v = Vec::with_capacity(pairs.len() * CHANNELS);
        for &(l, r) in pairs {
            v.push(l);
            v.push(r);
        }
        v
    }

    #[test]
    fn fill_slot_speed_one_copies_exact_frames() {
        let src = stereo_frames(&[(100, -100), (200, -200), (300, -300)]);
        let mut out = vec![0i16; 8];
        let (frames, pos) = fill_slot(&src, 3, 0.0, 1.0, &mut out, 4);
        assert_eq!(frames, 3);
        assert_eq!(pos, 3.0);
        assert_eq!(&out[..6], &src[..6]);
    }

    #[test]
    fn fill_slot_double_speed_takes_every_other_frame() {
        let src = stereo_frames(&[(0, 0), (1000, -1000), (2000, -2000), (3000, -3000)]);
        let mut out = vec![0i16; 8];
        let (frames, pos) = fill_slot(&src, 4, 0.0, 2.0, &mut out, 8);
        assert_eq!(frames, 2);
        assert!((pos - 4.0).abs() < 1e-9);
        assert_eq!(out[0], 0);
        assert_eq!(out[1], 0);
        assert_eq!(out[2], 2000);
        assert_eq!(out[3], -2000);
    }

    #[test]
    fn fill_slot_half_speed_interpolates() {
        let src = stereo_frames(&[(0, 0), (1000, -1000)]);
        let mut out = vec![0i16; 8];
        let (frames, pos) = fill_slot(&src, 2, 0.0, 0.5, &mut out, 8);
        assert_eq!(frames, 4);
        assert!((pos - 2.0).abs() < 1e-9);
        // 输出帧采样源位置 0.0 / 0.5 / 1.0 / 1.5（末尾保持末样本）
        assert_eq!((out[0], out[1]), (0, 0));
        assert_eq!((out[2], out[3]), (500, -500));
        assert_eq!((out[4], out[5]), (1000, -1000));
        assert_eq!((out[6], out[7]), (1000, -1000));
    }

    #[test]
    fn fill_slot_clamps_at_end_and_handles_offset() {
        let src = stereo_frames(&[(10, 20), (30, 40), (50, 60), (70, 80)]);
        let mut out = vec![0i16; 8];
        let (frames, pos) = fill_slot(&src, 4, 2.0, 1.0, &mut out, 8);
        assert_eq!(frames, 2);
        assert_eq!(pos, 4.0);
        assert_eq!(&out[..4], &[50, 60, 70, 80]);
        let (frames, pos) = fill_slot(&src, 4, 4.0, 1.0, &mut out, 8);
        assert_eq!(frames, 0);
        assert_eq!(pos, 4.0);
    }
}
