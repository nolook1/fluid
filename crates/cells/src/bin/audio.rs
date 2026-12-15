// SPDX-License-Identifier: MPL-2.0
//! Sound cell (Phase 10): a virtio-sound driver (virtio 1.2 §5.14),
//! serving `Audio` with 16-bit stereo output at 48 kHz.
//!
//! It starts on demand (`start=demand`), when the shell first plays
//! something, so an idle desktop does not pay for it. Behind the IOMMU,
//! the device reaches only this cell's queues, its control page, its
//! four sample pages and a frame a client attaches. Completion is polled
//! (yielding), like the block driver's: the device takes a buffer when
//! it has played the one before it, so the cell is busy only while sound
//! plays.
//!
//! Flow per request: set the stream's parameters, prepare it, queue
//! sample buffers (up to four in flight), start, wait for the last one,
//! stop and release. The spec allows keeping a stream prepared; releasing
//! it each time keeps the device idle between sounds.

#![no_std]
#![no_main]

use cells::virtio::{self, DESC_WRITE, Desc, Device, Queue};
use core::ptr::{read_volatile, write_volatile};
use interfaces::{Audio, audio, serve_audio};
use rt::cell::{self, heap};
use rt::idl::err;
use rt::outbox::Repeat;
use rt::sys;

// Pages 0-2: control queue. 3-5: transmit queue. 6: control requests and
// responses, and the transfer headers. 7-10: sample buffers.
rt::manifest!(b"name=audio\nprovides=audio\npci=1af4:1059\nheap=11\nstart=demand\noutbox=yes\n");
rt::cell_main!(main);

const CONTROLQ: u16 = 0;
const TXQ: u16 = 2;
const CONTROL_PAGE: u64 = 6;
const FIRST_SAMPLES: u64 = 7;
const BUFFERS: usize = 4;
/// Where in the control page the request, its response and each buffer's
/// transfer header and status go.
const REQ: u64 = 0;
const RESP: u64 = 1024;
const XFER: u64 = 3072;

const R_PCM_INFO: u32 = 0x0100;
const R_PCM_SET_PARAMS: u32 = 0x0101;
const R_PCM_PREPARE: u32 = 0x0102;
const R_PCM_RELEASE: u32 = 0x0103;
const R_PCM_START: u32 = 0x0104;
const R_PCM_STOP: u32 = 0x0105;
const S_OK: u32 = 0x8000;
const D_OUTPUT: u8 = 0;
const FMT_S16: u8 = 5;
const RATE_48000: u8 = 7;
const PCM_INFO_SIZE: u64 = 32;
/// Bytes of one sample buffer (a period): 1024 stereo frames, 21 ms.
const PERIOD: u32 = 4096;
const FRAME_BYTES: u64 = 4;

struct Driver {
    dev: Device,
    control: Queue,
    tx: Queue,
    page: u64,
    page_dma: u64,
    samples_dma: [u64; BUFFERS],
    stream: u32,
    /// DMA address of a client's attached frame.
    shared: Option<u64>,
    /// Frames attached so far (each at its own I/O address).
    attached: u64,
    /// Test: crash halfway through the sound being played.
    crash_during: bool,
}

fn wr32(at: u64, v: u32) {
    // SAFETY: `at` is inside the control page, mapped read-write; the
    // device reads it only while a request waits on it.
    unsafe { write_volatile(at as *mut u32, v) }
}

fn rd32(at: u64) -> u32 {
    // SAFETY: as above.
    unsafe { read_volatile(at as *const u32) }
}

impl Driver {
    /// One control request (`words`, little-endian) with `resp` bytes of
    /// response; the response's status code.
    fn control(&mut self, words: &[u32], resp: u32) -> Result<u32, u64> {
        for (i, w) in words.iter().enumerate() {
            wr32(self.page + REQ + 4 * i as u64, *w);
        }
        wr32(self.page + RESP, 0);
        let chain = [
            Desc { addr: self.page_dma + REQ, len: 4 * words.len() as u32, flags: 0, next: 0 },
            Desc { addr: self.page_dma + RESP, len: resp, flags: DESC_WRITE, next: 0 },
        ];
        self.control.run(&chain, &self.dev).map_err(|e| {
            rt::println!("audio: {e}");
            err::IO
        })?;
        Ok(rd32(self.page + RESP))
    }

    fn stream_call(&mut self, code: u32) -> Result<(), u64> {
        match self.control(&[code, self.stream], 4)? {
            S_OK => Ok(()),
            s => {
                rt::println!("audio: request {code:#x} failed with status {s:#x}");
                Err(err::IO)
            }
        }
    }

    /// Plays `frames` frames, each buffer filled by `fill(buffer, first
    /// frame, frames)`; returns when the device has taken the last one.
    fn play_frames(&mut self, frames: u64, mut fill: impl FnMut(u64, u64, u64) -> u64) -> Result<u64, u64> {
        // Set the format, then prepare: buffers may be queued from then on.
        // channels, format, rate and padding, one byte each.
        let shape = 2 | u32::from(FMT_S16) << 8 | u32::from(RATE_48000) << 16;
        let params = [R_PCM_SET_PARAMS, self.stream, PERIOD * BUFFERS as u32, PERIOD, 0, shape];
        if self.control(&params, 4)? != S_OK {
            return Err(err::IO);
        }
        self.stream_call(R_PCM_PREPARE)?;
        let per = u64::from(PERIOD) / FRAME_BYTES;
        let (mut next, mut busy, mut started, mut failed) = (0u64, [false; BUFFERS], false, false);
        while next < frames || busy.iter().any(|b| *b) {
            let free = busy.iter().position(|b| !b);
            match free {
                Some(k) if next < frames => {
                    let n = per.min(frames - next);
                    let bytes = fill(k as u64, next, n);
                    next += n;
                    let xfer = XFER + 16 * k as u64;
                    wr32(self.page + xfer, self.stream);
                    wr32(self.page + xfer + 8, u32::MAX);
                    let data = if bytes == 0 { self.samples_dma[k] } else { bytes };
                    let len = (n * FRAME_BYTES) as u32;
                    self.tx.submit(
                        3 * k as u16,
                        &[
                            Desc { addr: self.page_dma + xfer, len: 4, flags: 0, next: 0 },
                            Desc { addr: data, len, flags: 0, next: 0 },
                            Desc { addr: self.page_dma + xfer + 8, len: 8, flags: DESC_WRITE, next: 0 },
                        ],
                    );
                    busy[k] = true;
                    // Start once the device has something to play, so it
                    // does not begin with an underrun.
                    if !started && (busy.iter().all(|b| *b) || next == frames) {
                        self.stream_call(R_PCM_START)?;
                        started = true;
                    }
                    if self.crash_during && started && next * 2 >= frames {
                        panic!("audio: test crash halfway through a sound");
                    }
                }
                _ => match self.tx.take_used() {
                    Some((id, _)) => {
                        let k = usize::from(id / 3) % BUFFERS;
                        busy[k] = false;
                        failed |= rd32(self.page + XFER + 16 * k as u64 + 8) != S_OK;
                    }
                    None if self.dev.failed() => return Err(err::IO),
                    None => sys::yield_now(),
                },
            }
        }
        let _ = self.stream_call(R_PCM_STOP);
        let _ = self.stream_call(R_PCM_RELEASE);
        if failed { Err(err::IO) } else { Ok(frames) }
    }
}

impl Audio for Driver {
    fn info(&mut self) -> Result<u64, u64> {
        Ok(audio::RATE | audio::CHANNELS << 32)
    }

    fn tone(&mut self, hz: u64, ms: u64, level: u64) -> Result<u64, u64> {
        if hz == 0 || hz > audio::RATE / 2 || ms > 10_000 {
            return Err(err::INVALID);
        }
        // Test crashes, never on a replay.
        let fresh = !rt::outbox::replaying();
        self.crash_during = fresh && level & audio::CRASH_DURING != 0;
        let crash_after = fresh && level & audio::CRASH_AFTER != 0;
        let level = (level & 0x7fff) as i16;
        let period = audio::RATE / hz;
        let frames = audio::RATE * ms / 1000;
        let at = |k: u64| heap(FIRST_SAMPLES + k);
        // The sound happens at most once per request: a replay after a
        // crash finds it in the outbox. If the crash came while it was
        // playing, nobody knows how much was heard, and playing it again
        // would be a second sound: the replay answers `UNCERTAIN`.
        let r = rt::outbox::device(Repeat::Never, || {
            self.play_frames(frames, |k, first, n| {
                for i in 0..n {
                    let phase = (first + i) % period;
                    let v = if phase * 2 < period { level } else { -level };
                    let s = u32::from(v as u16);
                    // SAFETY: sample page k is mapped read-write and not in
                    // the device's hands (it is free).
                    unsafe { write_volatile((at(k) + i * FRAME_BYTES) as *mut u32, s | s << 16) };
                }
                0
            })
        });
        if crash_after {
            panic!("audio: test crash after the sound, before the reply");
        }
        r
    }

    fn play(&mut self, len: u64) -> Result<u64, u64> {
        let shared = self.shared.ok_or(err::NOT_ATTACHED)?;
        if len > 4096 || !len.is_multiple_of(FRAME_BYTES) {
            return Err(err::INVALID);
        }
        // One buffer, straight from the client's frame.
        rt::outbox::device(Repeat::Never, || self.play_frames(len / FRAME_BYTES, |_, _, _| shared))
    }

    fn attach(&mut self, slot: u64) -> Result<u64, u64> {
        // The device reads the frame; this cell never maps it. Each
        // attachment gets its own I/O address, as in the block driver, so
        // a client can replace its frame.
        let iova = virtio::IOVA_ATTACHED + self.attached * 4096;
        self.shared = Some(cell::dma_address(slot, iova).map_err(|e| e as u64)?);
        self.attached += 1;
        Ok(0)
    }
}

fn start() -> Result<Driver, &'static str> {
    let dev = Device::probe(0)?;
    let control = dev.queue(CONTROLQ, 0, 16)?;
    let tx = dev.queue(TXQ, 3, 16)?;
    let page_dma = virtio::dma_heap(CONTROL_PAGE)?;
    let mut samples_dma = [0; BUFFERS];
    for (k, d) in samples_dma.iter_mut().enumerate() {
        *d = virtio::dma_heap(FIRST_SAMPLES + k as u64)?;
    }
    dev.ready();
    let mut drv = Driver {
        dev,
        control,
        tx,
        page: heap(CONTROL_PAGE),
        page_dma,
        samples_dma,
        stream: 0,
        shared: None,
        attached: 0,
        crash_during: false,
    };
    // The first output stream that takes 16-bit stereo at 48 kHz.
    let streams = virtio::read_config::<u32>(&drv.dev, 4).min(16);
    let size = 4 + PCM_INFO_SIZE as u32 * streams;
    if drv.control(&[R_PCM_INFO, 0, streams, PCM_INFO_SIZE as u32], size).map_err(|_| "PCM_INFO")? != S_OK {
        return Err("the device did not describe its streams");
    }
    let info = |s: u64, off: u64| drv.page + RESP + 4 + s * PCM_INFO_SIZE + off;
    let found = (0..u64::from(streams)).find(|&s| {
        // SAFETY: inside the control page, written by the device.
        let (formats, rates, dir, cmin, cmax) = unsafe {
            (
                // Each bitmap as two 32-bit halves: the response starts
                // after a 4-byte header, so the u64 fields are not
                // 8-byte aligned.
                u64::from(read_volatile(info(s, 8) as *const u32))
                    | u64::from(read_volatile(info(s, 12) as *const u32)) << 32,
                u64::from(read_volatile(info(s, 16) as *const u32))
                    | u64::from(read_volatile(info(s, 20) as *const u32)) << 32,
                read_volatile(info(s, 24) as *const u8),
                read_volatile(info(s, 25) as *const u8),
                read_volatile(info(s, 26) as *const u8),
            )
        };
        dir == D_OUTPUT && formats & 1 << FMT_S16 != 0 && rates & 1 << RATE_48000 != 0 && (cmin..=cmax).contains(&2)
    });
    drv.stream = found.ok_or("no output stream for 16-bit stereo at 48 kHz")? as u32;
    Ok(drv)
}

fn main() -> ! {
    let mut drv = start().unwrap_or_else(|e| panic!("audio: {e}"));
    rt::println!("audio: virtio-sound stream {}: 16-bit stereo at 48 kHz", drv.stream);
    serve_audio(&mut drv, cell::SERVE, cell::FIRST_FREE)
}
