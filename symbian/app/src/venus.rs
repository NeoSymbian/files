// SPDX-License-Identifier: GPL-3.0-only
//! Hardware video decoding (docs hardware/venus.md VN6): H.264 and VP9 through NeoVideo (VENUSD.EXE on Venus), with
//! `neo-format-media`'s software decoders as the fallback: when VENUSD isn't running or busy, the track's codec isn't
//! one Venus takes, or the session fails part-way (then the software decoder takes over from the next key frame).
//!
//! (VN5, DP5, GX9) With NeoVideo 1.1 the pictures stay where Venus wrote them (`SHARED`): a [`Frame`] with no pixels
//! of its own, its `hw` a [`VenusPic`]. The display shows it as it is ([`share`]), the GPU reads it ([`gpu_source`]);
//! a CPU path copies it out ([`pixels`]). Its slot goes back to Venus (`RELEASE`) once the last clone of the frame is
//! dropped. A 1.0 VENUSD copies them (`PICTURE`), as before.

use alloc::boxed::Box;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, Ordering};
use e32::chunk::Chunk;
use e32::ipc::{Session, TIpcArgs, TVersion};
use e32::sync::{Mutex, Semaphore};
use e32::sys::{TPtr8, TPtrC8};
use e32::{dprintln, time};
use neo_format_media::av::video::{self, Frame, VideoDecode};
use neo_format_media::av::{Codec, Packet, Track};
use neoui_proto::ipc::VideoShare;
use neovideo::{END, Picture, Shared, op, shared};

const KERR_OVERFLOW: i32 = -9;
const KERR_CORRUPT: i32 = -20;
/// The most SHARED pictures out at once (queued, at the converter, shown, on screen): Venus decodes only into those
/// we don't hold, and VENUSD has about 7 at 720p and 9 at 1080p H.264 (the firmware's minimum or the stream's count;
/// VP9 at least 11). One left free means a DECODE never waits for ever on a RELEASE (only the decoder thread sends
/// them, and it would be the one waiting).
const HOLD_MAX: u32 = 6;
/// The longest the decoder waits for the UI to let pictures go before it decodes anyway.
const HOLD_WAIT_MS: u64 = 500;

/// The track's decoder: Venus if VENUSD takes it, else software.
pub(crate) fn decoder(t: &Track) -> neo_format_media::Result<Box<dyn VideoDecode>> {
    match Venus::open(t) {
        Ok(v) => {
            dprintln!("[files] video: {} on Venus", t.codec.name());
            Ok(Box::new(v))
        }
        Err(e) => {
            if e != -1 {
                dprintln!("[files] video: Venus said {}: software", e);
            }
            video::decoder(t)
        }
    }
}

struct Venus {
    s: Session,
    track: Track,
    /// the planes' sizes the last picture needed
    planes: (usize, usize),
    /// after a failed session: software from here on
    soft: Option<Box<dyn VideoDecode>>,
    /// the planes VENUSD writes into, kept between calls (Y is handed over with each picture)
    y: Vec<u8>,
    uv: Vec<u8>,
    /// (VN5) pictures by chunk handle; false once a VENUSD before 1.1 refused SHARED (PICTURE copies them then)
    shared: bool,
    lent: u32,
    /// each slot's chunk, opened once (a process handle: the UI thread hands it to the shell, the converter to the GPU)
    chunks: Vec<Option<Arc<SlotChunk>>>,
    back: Arc<Returns>,
}

/// A Venus picture buffer's chunk, mapped here; closed when the last picture of it goes.
pub(crate) struct SlotChunk(Chunk);

impl SlotChunk {
    pub(crate) fn handle(&self) -> i32 {
        self.0.handle()
    }
}

// SAFETY: a process handle and a mapping every thread of Files sees; Files only reads the chunk.
unsafe impl Send for SlotChunk {}
unsafe impl Sync for SlotChunk {}

/// The slots the UI let go, for the decoder thread to RELEASE (the session is that thread's), how many pictures are
/// out, and a signal at each one let go.
struct Returns {
    slots: Mutex<Vec<u32>>,
    out: AtomicU32,
    freed: Semaphore,
}

/// (VN5) A SHARED picture, a [`Frame`]'s `hw`: Venus's own NV12 buffer, given back when the last clone of the frame
/// goes. Never written.
pub(crate) struct VenusPic {
    chunk: Arc<SlotChunk>,
    sh: Shared,
    back: Arc<Returns>,
}

impl Drop for VenusPic {
    fn drop(&mut self) {
        self.back.slots.lock().push(self.sh.slot);
        self.back.out.fetch_sub(1, Ordering::Release);
        self.back.freed.signal();
    }
}

fn pic(f: &Frame) -> Option<&VenusPic> {
    f.hw.as_deref()?.downcast_ref()
}

/// (DP5) `f` as the display shows it with no copy: its chunk handle (this process's) and layout. None: not a Venus
/// picture, or one the display can't take (its CbCr not on a row of its own, an odd crop).
pub(crate) fn share(f: &Frame) -> Option<(i32, VideoShare)> {
    let p = pic(f)?;
    let (sh, (w, h)) = (&p.sh, crate::plane::even(f));
    let s = sh.picture.stride;
    let g = VideoShare {
        stride: s,
        lines: sh.uv_offset.checked_div(s)?,
        x: sh.x,
        y: sh.y,
        w,
        h,
    };
    (sh.uv_offset.is_multiple_of(s) && VideoShare::from_bytes(&g.to_bytes()) == Some(g))
        .then(|| (p.chunk.0.handle(), g))
}

/// (GX9) `f`'s planes for the GPU with no copy: its chunk (the GPU keeps it imported while this is held), Y's and
/// CbCr's offsets in it and the bytes per row, all 64-byte aligned as neogpu wants. None: not a Venus picture, or not
/// aligned so.
pub(crate) fn gpu_source(f: &Frame) -> Option<(Arc<SlotChunk>, u32, u32, u32)> {
    let p = pic(f)?;
    let ((yo, uvo), s) = (p.sh.offsets(), p.sh.picture.stride);
    ((yo | uvo).is_multiple_of(64) && s.is_multiple_of(64))
        .then(|| (p.chunk.clone(), yo as u32, uvo as u32, s))
}

/// A Venus picture's pixels as the CPU paths draw them (planar), copied out of its buffer (SHARED's CPU flag made the
/// caches current). None: `f` has its pixels already.
pub(crate) fn pixels(f: &Frame) -> Option<Frame> {
    let p = pic(f)?;
    let ((yo, uvo), (ny, nuv)) = (p.sh.offsets(), p.sh.picture.planes());
    // SAFETY: the chunk is mapped for `size` bytes while `p` holds it, Shared::from_bytes checked both planes lie
    // inside it, and Venus writes it again only after its RELEASE (once `p` is gone).
    let all = unsafe { core::slice::from_raw_parts(p.chunk.0.base(), p.sh.size as usize) };
    let mut out = frame(
        &p.sh.picture,
        all[yo..yo + ny].to_vec(),
        &all[uvo..uvo + nuv],
    );
    out.pts_us = f.pts_us;
    Some(out)
}

/// NeoVideo, starting VENUSD when it isn't running (it loads and boots Venus's firmware in about 1 s); Err(-1) when
/// it doesn't come up.
fn connect() -> Result<Session, i32> {
    let (major, minor, build) = neovideo::VERSION;
    let v = TVersion {
        major: major as u8,
        minor: minor as u8,
        build: build as u16,
    };
    if let Ok(s) = Session::connect(neovideo::NAME, v) {
        return Ok(s);
    }
    let p = e32::process::Process::spawn("VENUSD.EXE", "").map_err(|_| -1)?;
    p.resume();
    for _ in 0..40 {
        e32::time::sleep(100_000);
        if let Ok(s) = Session::connect(neovideo::NAME, v) {
            return Ok(s);
        }
        if p.exit_info().is_some() {
            break;
        }
    }
    Err(-1)
}

impl Venus {
    fn open(t: &Track) -> Result<Self, i32> {
        let c = match t.codec {
            Codec::H264 => neovideo::codec::H264,
            Codec::Vp9 => neovideo::codec::VP9,
            _ => return Err(-1),
        };
        let s = connect()?; // no VENUSD: quietly software
        let config = TPtrC8::new(&t.config);
        let mut a = TIpcArgs::new();
        a.int(0, c)
            .int(1, (t.width.min(0xffff) | t.height.min(0xffff) << 16) as i32)
            .desc8(2, &config);
        s.send_receive(op::OPEN, &a)?;
        let stride = (t.width as usize).div_ceil(128) * 128;
        Ok(Venus {
            s,
            track: t.clone(),
            planes: (
                stride * t.height as usize,
                stride * (t.height as usize).div_ceil(2),
            ),
            soft: None,
            y: Vec::new(),
            uv: Vec::new(),
            shared: true,
            lent: 0,
            chunks: Vec::new(),
            back: Arc::new(Returns {
                slots: Mutex::new(Vec::new())?,
                out: AtomicU32::new(0),
                freed: Semaphore::new(0)?,
            }),
        })
    }

    /// The slots the UI let go back to Venus.
    fn give_back(&mut self) {
        let slots = core::mem::take(&mut *self.back.slots.lock());
        for slot in slots {
            let mut a = TIpcArgs::new();
            a.int(0, slot as i32);
            if let Err(e) = self.s.send_receive(op::RELEASE, &a) {
                dprintln!("[files] video: RELEASE {} -> {}", slot, e);
            }
        }
    }

    /// Before a DECODE: our pictures given back, and fewer than [`HOLD_MAX`] out (waiting for the UI to drop some).
    fn room(&mut self) {
        let t0 = time::millis();
        loop {
            let out = self.back.out.load(Ordering::Acquire);
            self.give_back(); // those counted out of `out` were queued before it dropped
            if out < HOLD_MAX || time::millis() - t0 > HOLD_WAIT_MS {
                return;
            }
            self.back.freed.wait_timeout(20_000);
        }
    }

    /// One SHARED: `Ok(true)` with a picture added to `out`, `Ok(false)` without one, `Err(END)` at the end.
    fn shared_picture(&mut self, wait: bool, out: &mut Vec<Frame>) -> Result<bool, i32> {
        let mut h = [0u8; Shared::SIZE];
        let mut hd = TPtr8::new(&mut h);
        let mut a = TIpcArgs::new();
        // always CPU: any picture may end on a CPU path (the controls up, no plane); VENUSD's cache maintenance is
        // ~0.1 ms at 720p
        let flags = if wait { shared::WAIT } else { 0 } | shared::CPU;
        a.des8(0, &mut hd).int(3, flags);
        let r = self.s.send_receive(op::SHARED, &a)?;
        if r == 0 {
            return Ok(false);
        }
        if r == END {
            return Err(END);
        }
        let Some(sh) = Shared::from_bytes(&h) else {
            e32::sys::handle_close(r);
            return Err(KERR_CORRUPT);
        };
        let slot = sh.slot as usize;
        if self.chunks.len() <= slot {
            self.chunks.resize(slot + 1, None);
        }
        let chunk = match &self.chunks[slot] {
            Some(c) => {
                e32::sys::handle_close(r); // the slot's chunk is open already
                c.clone()
            }
            None => {
                let c = Arc::new(SlotChunk(Chunk::from_handle(neoapp::process_owned(r)?)));
                self.chunks[slot] = Some(c.clone());
                c
            }
        };
        self.back.out.fetch_add(1, Ordering::Relaxed);
        self.lent += 1;
        out.push(Frame {
            width: sh.picture.width,
            height: sh.picture.height,
            pts_us: sh.picture.pts_us,
            hw: Some(Arc::new(VenusPic {
                chunk,
                sh,
                back: self.back.clone(),
            })),
            ..Frame::default()
        });
        Ok(true)
    }

    /// Venus failed part-way: the software decoder carries on (from the next key frame).
    fn fall_back(&mut self, why: i32) {
        dprintln!("[files] video: Venus failed ({}): software from here", why);
        self.soft = video::decoder(&self.track).ok();
    }

    /// One picture (SHARED, else PICTURE): `Ok(true)` with a picture added to `out`, `Ok(false)` without one,
    /// `Err(END)` at the end.
    fn picture(&mut self, wait: bool, out: &mut Vec<Frame>) -> Result<bool, i32> {
        if self.shared {
            match self.shared_picture(wait, out) {
                Err(e) if e != END && self.lent == 0 => {
                    dprintln!("[files] video: no SHARED ({}): Venus's pictures copied", e);
                    self.shared = false;
                }
                r => return r,
            }
        }
        loop {
            let mut h = [0u8; Picture::SIZE];
            self.y.resize(self.planes.0, 0);
            self.uv.resize(self.planes.1, 0);
            let (mut hd, mut yd, mut uvd) = (
                TPtr8::new(&mut h),
                TPtr8::new(&mut self.y),
                TPtr8::new(&mut self.uv),
            );
            let mut a = TIpcArgs::new();
            a.des8(0, &mut hd)
                .des8(1, &mut yd)
                .des8(2, &mut uvd)
                .int(3, wait as i32);
            let r = self.s.send_receive(op::PICTURE, &a);
            let (ny, nuv) = (yd.len(), uvd.len());
            let p = Picture::from_bytes(&h);
            match (r, p) {
                (Err(KERR_OVERFLOW), Some(p)) => self.planes = p.planes(), // grow and ask again
                (Ok(1), Some(p)) => {
                    let mut y = core::mem::take(&mut self.y);
                    y.truncate(ny);
                    out.push(frame(&p, y, &self.uv[..nuv]));
                    return Ok(true);
                }
                (Ok(END), _) => return Err(END),
                (Ok(_), _) => return Ok(false),
                (Err(e), _) => return Err(e),
            }
        }
    }
}

/// NV12 to the planar picture `neo-format-media` draws: Y as it came, CbCr split.
fn frame(p: &Picture, y: Vec<u8>, uv: &[u8]) -> Frame {
    let (cw, ch, stride) = (
        p.width.div_ceil(2) as usize,
        p.height.div_ceil(2) as usize,
        p.stride as usize,
    );
    let (mut u, mut v) = (vec![0u8; cw * ch], vec![0u8; cw * ch]);
    for r in 0..ch {
        let row = &uv[r * stride..r * stride + cw * 2];
        for (c, pair) in row.as_chunks::<2>().0.iter().enumerate() {
            u[r * cw + c] = pair[0];
            v[r * cw + c] = pair[1];
        }
    }
    Frame {
        width: p.width,
        height: p.height,
        y,
        u,
        v,
        y_stride: stride,
        uv_stride: cw,
        pts_us: p.pts_us,
        hw: None,
    }
}

impl VideoDecode for Venus {
    fn decode(&mut self, p: &Packet, out: &mut Vec<Frame>) -> neo_format_media::Result<()> {
        if let Some(s) = &mut self.soft {
            return s.decode(p, out);
        }
        self.room();
        let data = TPtrC8::new(&p.data);
        let (lo, hi) = neovideo::split_pts(p.pts_us);
        let mut a = TIpcArgs::new();
        a.desc8(0, &data).int(1, lo).int(2, hi);
        if let Err(e) = self.s.send_receive(op::DECODE, &a) {
            self.fall_back(e);
            return Ok(());
        }
        loop {
            match self.picture(false, out) {
                Ok(true) => {}
                Ok(false) | Err(END) => return Ok(()),
                Err(e) => {
                    self.fall_back(e);
                    return Ok(());
                }
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<Frame>) {
        if let Some(s) = &mut self.soft {
            return s.flush(out);
        }
        self.give_back();
        if self.s.send_receive(op::DRAIN, &TIpcArgs::new()).is_err() {
            return;
        }
        while let Ok(true) = self.picture(true, out) {
            // the UI gets these only once the drain is over: past HOLD_MAX they are copied out and given back, so
            // Venus always has a picture to decode into and the waiting SHARED returns
            if self.back.out.load(Ordering::Acquire) >= HOLD_MAX
                && let Some(f) = out.last_mut()
                && let Some(copy) = pixels(f)
            {
                *f = copy;
            }
            self.give_back();
        }
    }

    fn reset(&mut self) {
        if let Some(s) = &mut self.soft {
            return s.reset();
        }
        self.give_back();
        if let Err(e) = self.s.send_receive(op::FLUSH, &TIpcArgs::new()) {
            self.fall_back(e);
        }
    }
}
