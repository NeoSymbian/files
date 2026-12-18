// SPDX-License-Identifier: GPL-3.0-only
//! Video pictures without the CPU's colour conversion (docs hardware/display.md DP5, hardware/gpu.md GX9).
//!
//! - **DP5, the plane:** a portrait picture goes as NV12 into one of the shell's video buffers (`VIDEO_PLANE`); the
//!   display processor converts and scales it on its video plane. The CPU only copies the planes ([`fill_nv12`]).
//! - **GX9, the GPU:** a landscape picture goes as NV12 into a GPU buffer of ours; the GPU converts it to XRGB and
//!   turns it a quarter clockwise into the shell's (XRGB) video buffer, which the display scales onto the screen.
//!
//! (VN5) A Venus picture is shown or converted where Venus wrote it: the shell imports its chunk for the plane
//! (`VIDEO_SHARE`, video.rs), the GPU reads it ([`crate::venus::gpu_source`]). [`fill_nv12`] is the copy for the rest
//! (the software decoders, a VENUSD before 1.1, a picture the display or the GPU can't take as it is).

use crate::venus::SlotChunk;
use alloc::sync::Arc;
use e32::gpu::Gpu;
use neo_format_media::av::video::Frame;
use neogpu::e32gpu::{Bo, E32Gpu};
use neogpu::{BoRef, Chip, CmdBuf, Compute, Format, Matrix, Nv12, Rotation, Submit, Surface};
use neoui_proto::ipc as proto;

/// The picture's size on a video buffer: NV12 wants even sizes (an odd last row or column is dropped).
pub(crate) fn even(f: &Frame) -> (u32, u32) {
    (f.width & !1, f.height & !1)
}

/// BT.709 for HD, BT.601 below: as `yuv.rs` guesses without colour metadata.
pub(crate) fn hd(f: &Frame) -> bool {
    f.height >= 720 || f.width >= 1280
}

/// The copy: `f`'s `w` × `h` (even) top left into `dst` as NV12, `stride` bytes per line, Y then interleaved Cb Cr.
/// `dst` is write-combined: written once, in order, never read, and only in whole-row copies (memcpy's wide stores):
/// the Cb Cr pairs stored two bytes at a time took 14 ms for a 720p picture (Pixel, 2026-12-18), so each row is
/// interleaved in cached memory first.
pub(crate) fn fill_nv12(f: &Frame, dst: &mut [u8], stride: usize, w: usize, h: usize) {
    let (y, uv) = dst.split_at_mut(stride * h);
    for (row, out) in y.chunks_exact_mut(stride).take(h).enumerate() {
        let src = &f.y[row * f.y_stride..row * f.y_stride + w];
        out[..w].copy_from_slice(src);
    }
    let cw = w / 2;
    let mut line = alloc::vec![0u8; cw * 2];
    for (row, out) in uv.chunks_exact_mut(stride).take(h / 2).enumerate() {
        let at = row * f.uv_stride;
        interleave(&f.u[at..at + cw], &f.v[at..at + cw], &mut line);
        out[..cw * 2].copy_from_slice(&line);
    }
}

/// Cb and Cr into pairs.
fn interleave(u: &[u8], v: &[u8], out: &mut [u8]) {
    for ((pair, &cb), &cr) in out.as_chunks_mut::<2>().0.iter_mut().zip(u).zip(v) {
        *pair = [cb, cr];
    }
}

/// GX9's GPU side, kept by the converter thread: the shader code, our NV12 picture and the XRGB one before its turn,
/// and the shell's video buffers imported (by chunk handle) for the set they belong to.
pub(crate) struct Rig {
    gpu: &'static Gpu,
    sub: E32Gpu<'static>,
    shaders: Bo,
    scratch: Bo,
    /// our NV12 picture and the upright XRGB one, for this size
    size: (u32, u32),
    nv12: Option<Bo>,
    upright: Option<Bo>,
    set: u32,
    dst: alloc::vec::Vec<(i32, u32, u64)>,
    /// (VN5) Venus's picture chunks imported (GEM handle, GPU address), each until only this holds it (its session
    /// closed): an import and unmap per picture are the likely 3 ms of CPU a landscape 720p picture took (run 4, Pixel,
    /// 2026-12-18).
    src: alloc::vec::Vec<(Arc<SlotChunk>, u32, u64)>,
}

/// What one picture cost: the CPU's copy into the NV12 buffer (or the import of Venus's), the GPU's conversion and
/// turn (µs); whether it was Venus's own picture (no copy).
pub(crate) struct GpuTimes {
    pub fill_us: u32,
    pub gpu_us: u32,
    pub zero: bool,
}

impl Rig {
    /// The GPU, if it is up (GPUINIT ran) and its buffers fit.
    pub(crate) fn new() -> Result<Self, i32> {
        // shortcut: one GPU channel for the process's life (the rig outlives every clip); closed with the process
        let gpu: &'static Gpu = alloc::boxed::Box::leak(alloc::boxed::Box::new(Gpu::open()?));
        let code = Compute::shader_code();
        let mut shaders = Bo::new(gpu, code.len() * 4).map_err(|e| e.0)?;
        shaders.words()[..code.len()].copy_from_slice(&code);
        Ok(Self {
            gpu,
            sub: E32Gpu::new(gpu, 16 * 1024).map_err(|e| e.0)?,
            shaders,
            scratch: Bo::new(gpu, 4096).map_err(|e| e.0)?,
            size: (0, 0),
            nv12: None,
            upright: None,
            set: 0,
            dst: alloc::vec::Vec::new(),
            src: alloc::vec::Vec::new(),
        })
    }

    /// `f` converted and turned a quarter clockwise into the shell's XRGB video buffer `chunk` (of video set `set`:
    /// `h` × `w`, [`proto::video_stride`] bytes per line), waiting for the GPU. A Venus picture is read where it is
    /// (its chunk imported once, see `src`); `f` has its pixels otherwise.
    pub(crate) fn run(&mut self, f: &Frame, chunk: i32, set: u32) -> Result<GpuTimes, i32> {
        let (w, h) = even(f);
        let t0 = e32::time::fast_counter();
        let pitch = (w as usize).next_multiple_of(64);
        let upright_pitch = (w as usize * 4).next_multiple_of(64);
        self.prepare(w, h, set)?;
        let (dst_handle, dst_iova) = self.dst(chunk)?;
        // the source: Venus's picture where it is, else ours, filled by the CPU
        self.forget();
        let (src, src_handle, imported) = match crate::venus::gpu_source(f) {
            Some((chunk, yo, uvo, row)) => {
                let (handle, iova) = match self.src.iter().find(|s| Arc::ptr_eq(&s.0, &chunk)) {
                    Some(s) => (s.1, s.2),
                    None => {
                        let handle = self.gpu.import(chunk.handle())?;
                        let iova = self.gpu.iova(handle).inspect_err(|_| {
                            let _ = self.gpu.gem_close(handle);
                        })?;
                        self.src.push((chunk, handle, iova));
                        (handle, iova)
                    }
                };
                let src = Nv12 {
                    y: iova + u64::from(yo),
                    uv: iova + u64::from(uvo),
                    y_pitch: row,
                    uv_pitch: row,
                    w,
                    h,
                };
                (src, handle, true)
            }
            None => {
                if self.nv12.is_none() {
                    self.nv12 =
                        Some(Bo::new(self.gpu, pitch * h as usize * 3 / 2).map_err(|e| e.0)?);
                }
                let Some(nv12) = self.nv12.as_mut() else {
                    return Err(e32::sys::err::KERR_GENERAL);
                };
                fill_nv12(f, nv12.bytes(), pitch, w as usize, h as usize);
                let src = Nv12 {
                    y: nv12.iova,
                    uv: nv12.iova + (pitch * h as usize) as u64,
                    y_pitch: pitch as u32,
                    uv_pitch: pitch as u32,
                    w,
                    h,
                };
                (src, nv12.handle, false)
            }
        };
        let fill_us = elapsed_us(t0);
        let gpu_us = self.convert(f, &src, src_handle, (dst_handle, dst_iova), upright_pitch)?;
        Ok(GpuTimes {
            fill_us,
            gpu_us,
            zero: imported,
        })
    }

    /// (GX9) Ready for `w` × `h` pictures into the shell's XRGB set `set` (its buffers `chunks`) before the first: the
    /// GPU opened, the upright buffer made and the set imported (~0.5 s at 1080p that dropped pictures, run 5).
    pub(crate) fn warm(&mut self, chunks: &[i32], set: u32, w: u32, h: u32) -> Result<(), i32> {
        self.prepare(w, h, set)?;
        chunks.iter().try_for_each(|&c| self.dst(c).map(drop))
    }

    /// The upright buffer for `w` × `h` and the imports of set `set` (another set's go).
    fn prepare(&mut self, w: u32, h: u32, set: u32) -> Result<(), i32> {
        if self.size != (w, h) {
            // shortcut: the old buffers aren't closed (Bo has no Drop at neogpu 9e264eb); a clip of another size leaks
            // them until Files ends
            let upright_pitch = (w as usize * 4).next_multiple_of(64);
            self.nv12 = None;
            self.upright = Some(Bo::new(self.gpu, upright_pitch * h as usize).map_err(|e| e.0)?);
            self.size = (w, h);
        }
        if self.set != set {
            for (_, handle, _) in self.dst.drain(..) {
                let _ = self.gpu.gem_close(handle);
            }
            self.set = set;
        }
        Ok(())
    }

    /// The shell's video buffer `chunk` imported (GEM handle, GPU address).
    fn dst(&mut self, chunk: i32) -> Result<(u32, u64), i32> {
        if let Some(&(_, handle, iova)) = self.dst.iter().find(|d| d.0 == chunk) {
            return Ok((handle, iova));
        }
        let handle = self.gpu.import(chunk)?;
        let iova = self.gpu.iova(handle).inspect_err(|_| {
            let _ = self.gpu.gem_close(handle);
        })?;
        self.dst.push((chunk, handle, iova));
        Ok((handle, iova))
    }

    /// The Venus chunks only the GPU still holds (their session closed) go.
    pub(crate) fn forget(&mut self) {
        self.src.retain(|(chunk, handle, _)| {
            let held = Arc::strong_count(chunk) > 1;
            if !held {
                let _ = self.gpu.gem_close(*handle);
            }
            held
        });
    }

    /// The GPU's part of [`Self::run`]: `src` (GEM handle `src_handle`) to XRGB, turned into `dst`; its time (µs).
    fn convert(
        &mut self,
        f: &Frame,
        src: &Nv12,
        src_handle: u32,
        (dst_handle, dst_iova): (u32, u64),
        upright_pitch: usize,
    ) -> Result<u32, i32> {
        let (w, h) = (src.w, src.h);
        let Some(upright) = self.upright.as_ref() else {
            return Err(e32::sys::err::KERR_GENERAL);
        };
        let mid = Surface {
            iova: upright.iova,
            pitch: upright_pitch as u32,
            w,
            h,
            format: Format::Xrgb8888,
        };
        let out = Surface {
            iova: dst_iova,
            pitch: proto::video_stride(proto::VIDEO_XRGB8888, h as usize) as u32,
            w: h,
            h: w,
            format: Format::Xrgb8888,
        };
        let c = Compute::new(Chip::A615, self.shaders.iova, self.scratch.iova);
        let mut cb = CmdBuf::new();
        let matrix = if hd(f) { Matrix::Bt709 } else { Matrix::Bt601 };
        c.nv12_to_xrgb(&mut cb, src, &mid, matrix)
            .and_then(|()| c.rotate(&mut cb, &mid, &out, Rotation::Deg90))
            .map_err(|_| e32::sys::err::KERR_ARGUMENT)?;
        let bos = [
            BoRef {
                handle: self.shaders.handle,
                write: false,
            },
            BoRef {
                handle: self.scratch.handle,
                write: true,
            },
            BoRef {
                handle: src_handle,
                write: false,
            },
            BoRef {
                handle: upright.handle,
                write: true,
            },
            BoRef {
                handle: dst_handle,
                write: true,
            },
        ];
        let t1 = e32::time::fast_counter();
        let fence = self.sub.submit(cb.as_slice(), &bos).map_err(|e| e.0)?;
        self.sub.wait(fence).map_err(|e| e.0)?;
        Ok(elapsed_us(t1))
    }
}

fn elapsed_us(from: u32) -> u32 {
    e32::time::counter_us(
        from,
        e32::time::fast_counter(),
        e32::time::fast_counter_hz(),
    )
}
