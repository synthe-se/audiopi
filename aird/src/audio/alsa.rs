//! ALSA playback straight on the kernel's PCM device (`/dev/snd/pcmC*D0p`): the ioctls of
//! `<sound/asound.h>`, no libasound. Interleaved `S16_LE`; the kernel picks the period and
//! buffer sizes within the ranges asked for.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::fs::OpenOptionsExt;
use std::ptr;

// <sound/asound.h> hw_params indices: three masks, then intervals from SAMPLE_BITS (8).
const PARAM_ACCESS: usize = 0;
const PARAM_FORMAT: usize = 1;
const PARAM_SUBFORMAT: usize = 2;
const FIRST_INTERVAL: usize = 8;
const PARAM_CHANNELS: usize = 10;
const PARAM_RATE: usize = 11;
const PARAM_PERIOD_SIZE: usize = 13;
const PARAM_BUFFER_SIZE: usize = 17;

const ACCESS_RW_INTERLEAVED: u32 = 3;
const FORMAT_S16_LE: u32 = 2;
const SUBFORMAT_STD: u32 = 0;

/// Period about 12–46 ms, buffer about 93–370 ms at 44.1 kHz.
const PERIOD_FRAMES: (u32, u32) = (512, 2048);
const BUFFER_FRAMES: (u32, u32) = (4096, 16384);

#[repr(C)]
#[derive(Clone, Copy)]
struct Mask {
    bits: [u32; 8],
}

impl Mask {
    const ALL: Self = Self { bits: [u32::MAX; 8] };

    const fn only(bit: u32) -> Self {
        let mut bits = [0; 8];
        bits[(bit / 32) as usize] = 1 << (bit % 32);
        Self { bits }
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Interval {
    min: u32,
    max: u32,
    /// openmin:1, openmax:1, integer:1, empty:1
    flags: u32,
}

impl Interval {
    const ANY: Self = Self { min: 0, max: u32::MAX, flags: 0 };
    const INTEGER: u32 = 1 << 2;

    const fn range(min: u32, max: u32) -> Self {
        Self { min, max, flags: Self::INTEGER }
    }
}

#[repr(C)]
struct HwParams {
    flags: u32,
    masks: [Mask; 3],
    mres: [Mask; 5],
    intervals: [Interval; 12],
    ires: [Interval; 9],
    rmask: u32,
    cmask: u32,
    info: u32,
    msbits: u32,
    rate_num: u32,
    rate_den: u32,
    fifo_size: libc::c_ulong,
    sync: [u8; 16],
    reserved: [u8; 48],
}

#[repr(C)]
struct SwParams {
    tstamp_mode: libc::c_int,
    period_step: u32,
    sleep_min: u32,
    avail_min: libc::c_ulong,
    xfer_align: libc::c_ulong,
    start_threshold: libc::c_ulong,
    stop_threshold: libc::c_ulong,
    silence_threshold: libc::c_ulong,
    silence_size: libc::c_ulong,
    boundary: libc::c_ulong,
    proto: u32,
    tstamp_type: u32,
    reserved: [u8; 56],
}

#[repr(C)]
struct XferI {
    result: libc::c_long,
    buf: *const libc::c_void,
    frames: libc::c_ulong,
}

const IOC_NONE: u32 = 0;
const IOC_WRITE: u32 = 1;
const IOC_READ: u32 = 2;

/// `_IOC(dir, 'A', nr, size)`
#[expect(clippy::cast_possible_truncation, reason = "ioctl structs are a few hundred bytes")]
#[allow(trivial_numeric_casts, reason = "c_ulong is u32 on 32-bit targets, u64 elsewhere")]
const fn ioc(dir: u32, nr: u32, size: usize) -> libc::c_ulong {
    ((dir << 30) | ((size as u32) << 16) | ((b'A' as u32) << 8) | nr) as libc::c_ulong
}
const HW_PARAMS: libc::c_ulong = ioc(IOC_READ | IOC_WRITE, 0x11, size_of::<HwParams>());
const SW_PARAMS: libc::c_ulong = ioc(IOC_READ | IOC_WRITE, 0x13, size_of::<SwParams>());
const DELAY: libc::c_ulong = ioc(IOC_READ, 0x21, size_of::<libc::c_long>());
const PREPARE: libc::c_ulong = ioc(IOC_NONE, 0x40, 0);
const DROP: libc::c_ulong = ioc(IOC_NONE, 0x43, 0);
const WRITEI_FRAMES: libc::c_ulong = ioc(IOC_WRITE, 0x50, size_of::<XferI>());

/// # Safety
/// `arg` must be null for argument-less requests, or point to the struct `req` encodes.
unsafe fn ioctl<T>(fd: RawFd, req: libc::c_ulong, arg: *mut T) -> io::Result<()> {
    // SAFETY: the caller vouches for `arg`; `req`'s size field matches T. The request
    // number's bits go through unchanged whatever the libc's parameter type.
    #[allow(clippy::cast_possible_wrap, trivial_numeric_casts, reason = "c_int on musl, c_ulong on glibc")]
    if unsafe { libc::ioctl(fd, req as _, arg) } < 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

fn command(fd: RawFd, req: libc::c_ulong) -> io::Result<()> {
    // SAFETY: argument-less requests.
    unsafe { ioctl::<()>(fd, req, ptr::null_mut()) }
}

pub struct Pcm {
    file: File,
    channels: usize,
    pub rate: u32,
    pub period_frames: u32,
    pub buffer_frames: u32,
}

impl Pcm {
    /// Opens `/dev/snd/pcmC{card}D0p` for `rate` Hz and `channels`. Playback starts once
    /// `start_frames` are queued (1: at the first write, for timed playback).
    pub fn open(card: u32, rate: u32, channels: u32, start_frames: u32) -> io::Result<Self> {
        let path = format!("/dev/snd/pcmC{card}D0p");
        let file = OpenOptions::new().write(true).custom_flags(libc::O_CLOEXEC).open(&path)?;
        let fd = file.as_raw_fd();

        // SAFETY: plain old data; all-zero is valid for every field.
        let mut hw: HwParams = unsafe { std::mem::zeroed() };
        hw.masks = [Mask::ALL; 3];
        hw.intervals = [Interval::ANY; 12];
        hw.rmask = u32::MAX;
        hw.masks[PARAM_ACCESS] = Mask::only(ACCESS_RW_INTERLEAVED);
        hw.masks[PARAM_FORMAT] = Mask::only(FORMAT_S16_LE);
        hw.masks[PARAM_SUBFORMAT] = Mask::only(SUBFORMAT_STD);
        let interval = |p: usize| p - FIRST_INTERVAL;
        hw.intervals[interval(PARAM_CHANNELS)] = Interval::range(channels, channels);
        hw.intervals[interval(PARAM_RATE)] = Interval::range(rate, rate);
        hw.intervals[interval(PARAM_PERIOD_SIZE)] = Interval::range(PERIOD_FRAMES.0, PERIOD_FRAMES.1);
        hw.intervals[interval(PARAM_BUFFER_SIZE)] = Interval::range(BUFFER_FRAMES.0, BUFFER_FRAMES.1);
        // SAFETY: `hw` is the HwParams the request expects.
        unsafe { ioctl(fd, HW_PARAMS, &raw mut hw) }?;
        let got = |p: usize| hw.intervals[interval(p)].min;
        let (period_frames, buffer_frames) = (got(PARAM_PERIOD_SIZE), got(PARAM_BUFFER_SIZE));

        // SAFETY: plain old data; all-zero is valid for every field.
        let mut sw: SwParams = unsafe { std::mem::zeroed() };
        let frames = |n: u32| libc::c_ulong::from(n);
        sw.period_step = 1;
        sw.avail_min = frames(period_frames);
        sw.start_threshold = frames(start_frames.clamp(1, buffer_frames));
        sw.stop_threshold = frames(buffer_frames);
        // The ring position wraps at the largest buffer multiple that fits a long.
        let limit = libc::c_ulong::try_from(libc::c_long::MAX).unwrap_or(libc::c_ulong::MAX);
        sw.boundary = frames(buffer_frames);
        while sw.boundary <= (limit - frames(buffer_frames)) / 2 {
            sw.boundary *= 2;
        }
        // SAFETY: `sw` is the SwParams the request expects.
        unsafe { ioctl(fd, SW_PARAMS, &raw mut sw) }?;
        command(fd, PREPARE)?;

        Ok(Self { file, channels: channels as usize, rate: got(PARAM_RATE), period_frames, buffer_frames })
    }

    /// Writes interleaved samples, blocking until the kernel has taken them all. An underrun
    /// is recovered (prepare, write on).
    pub fn write(&self, samples: &[i16]) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        let mut rest = samples;
        while !rest.is_empty() {
            let mut x = XferI {
                result: 0,
                buf: rest.as_ptr().cast(),
                frames: libc::c_ulong::try_from(rest.len() / self.channels).unwrap_or(libc::c_ulong::MAX),
            };
            // SAFETY: `x` describes `rest`, which outlives the call; the kernel only reads it.
            match unsafe { ioctl(fd, WRITEI_FRAMES, &raw mut x) } {
                Ok(()) => {
                    let done = usize::try_from(x.result).unwrap_or(0) * self.channels;
                    rest = rest.get(done..).unwrap_or_default();
                }
                Err(e) if e.raw_os_error() == Some(libc::EPIPE) => command(fd, PREPARE)?,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    /// Frames written and not yet heard: a frame written now plays after this many.
    pub fn delay(&self) -> io::Result<u32> {
        let mut d: libc::c_long = 0;
        // SAFETY: DELAY writes one long.
        unsafe { ioctl(self.file.as_raw_fd(), DELAY, &raw mut d) }?;
        Ok(u32::try_from(d).unwrap_or(0))
    }

    /// Stops at once, dropping what is queued, ready for the next write.
    pub fn flush(&self) -> io::Result<()> {
        let fd = self.file.as_raw_fd();
        command(fd, DROP)?;
        command(fd, PREPARE)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn struct_sizes_match_the_kernel() {
        // <sound/asound.h>: 604/104/12 bytes with 32-bit longs, 608/136/24 with 64-bit ones.
        let expected = if size_of::<libc::c_long>() == 4 { (604, 104, 12) } else { (608, 136, 24) };
        assert_eq!((size_of::<HwParams>(), size_of::<SwParams>(), size_of::<XferI>()), expected);
    }

    #[test]
    fn masks() {
        assert_eq!(Mask::only(3).bits[0], 8);
        assert_eq!(Mask::only(33).bits[1], 2);
    }
}
