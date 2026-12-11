// SPDX-License-Identifier: Apache-2.0
//! WB10g: the turned path's three steps in NEON, the same sums as the scalar code, so the same bytes. One kernel for
//! the phone (AArch32, `core::arch::arm`) and the Mac (`core::arch::aarch64`, where the tests run): only intrinsics
//! both have. The bands' samples are gathered with `vtbl4` from a 32-byte window of each row.

#[cfg(target_arch = "aarch64")]
use core::arch::aarch64::*;
#[cfg(target_arch = "arm")]
use core::arch::arm::*;

use super::{BAND, Colour, Tap};

/// The start of a 32-byte window of `len`-long rows holding every index, if one does.
fn window(ix: impl Iterator<Item = usize> + Clone, len: usize) -> Option<usize> {
    let (lo, hi) = (ix.clone().min()?, ix.max()?);
    let base = lo.min(len.checked_sub(32)?);
    (hi - base < 32).then_some(base)
}

/// 32 bytes at `p` as a `vtbl4` table.
#[inline(always)]
unsafe fn table(p: &[u8]) -> uint8x8x4_t {
    let p = p[..32].as_ptr();
    // SAFETY: 32 bytes in bounds (the slice above); NEON is on wherever this module builds.
    unsafe {
        let (a, b) = (vld1q_u8(p), vld1q_u8(p.add(16)));
        uint8x8x4_t(
            vget_low_u8(a),
            vget_high_u8(a),
            vget_low_u8(b),
            vget_high_u8(b),
        )
    }
}

/// The scalar band's first step: each of `rows` source rows blended along x at the band's columns into `hb`
/// (`BAND` u16s a row). `false` (nothing written) if the band's columns don't fit one window.
pub(super) fn luma_band(
    y: &[u8],
    ys: usize,
    rows: usize,
    width: usize,
    band: &[Tap],
    hb: &mut [u16],
) -> bool {
    let Some(base) = window(
        band.iter().flat_map(|t| [t.i0 as usize, t.i1 as usize]),
        width,
    ) else {
        return false;
    };
    let (mut i0, mut i1, mut w0, mut w1) = ([0u8; BAND], [0u8; BAND], [0u16; BAND], [0u16; BAND]);
    for (k, t) in band.iter().enumerate() {
        (i0[k], i1[k]) = ((t.i0 as usize - base) as u8, (t.i1 as usize - base) as u8);
        (w0[k], w1[k]) = ((256 - t.w) as u16, t.w as u16);
    }
    let groups = band.len().div_ceil(8);
    for (r, out) in hb[..rows * BAND]
        .as_chunks_mut::<BAND>()
        .0
        .iter_mut()
        .enumerate()
    {
        // SAFETY: every load and store is of a fixed-size array or a slice checked to hold it.
        unsafe {
            let t = table(&y[r * ys + base..]);
            for g in 0..groups {
                let a = vmovl_u8(vtbl4_u8(t, vld1_u8(i0[g * 8..].as_ptr())));
                let b = vmovl_u8(vtbl4_u8(t, vld1_u8(i1[g * 8..].as_ptr())));
                // at most 255 x 256: fits
                let s = vmlaq_u16(
                    vmulq_u16(a, vld1q_u16(w0[g * 8..].as_ptr())),
                    b,
                    vld1q_u16(w1[g * 8..].as_ptr()),
                );
                vst1q_u16(out[g * 8..g * 8 + 8].as_mut_ptr(), s);
            }
        }
    }
    true
}

/// The scalar band's chroma step: column `x(k)` of each chroma row into `ub`/`vb`; `false` as [`luma_band`].
#[allow(clippy::too_many_arguments)]
pub(super) fn chroma_band(
    u: &[u8],
    v: &[u8],
    us: usize,
    rows: usize,
    cw: usize,
    band: &[Tap],
    ub: &mut [u8],
    vb: &mut [u8],
) -> bool {
    let x = |t: &Tap| (t.i0 as usize / 2).min(cw - 1);
    let Some(base) = window(band.iter().map(x), cw) else {
        return false;
    };
    let mut ix = [0u8; BAND];
    for (k, t) in band.iter().enumerate() {
        ix[k] = (x(t) - base) as u8;
    }
    let groups = band.len().div_ceil(8);
    for r in 0..rows {
        // SAFETY: as in `luma_band`.
        unsafe {
            let (tu, tv) = (table(&u[r * us + base..]), table(&v[r * us + base..]));
            for g in 0..groups {
                let i = vld1_u8(ix[g * 8..].as_ptr());
                let o = r * BAND + g * 8;
                vst1_u8(ub[o..o + 8].as_mut_ptr(), vtbl4_u8(tu, i));
                vst1_u8(vb[o..o + 8].as_mut_ptr(), vtbl4_u8(tv, i));
            }
        }
    }
    true
}

/// Eight pixels (band lanes `g * 8..`) of one screen column, tap `ty`: `Colour::px` of the vertical luma blend.
#[inline(always)]
unsafe fn column8(
    hb: &[u16],
    ub: &[u8],
    vb: &[u8],
    ty: &Tap,
    ch: usize,
    g: usize,
    c: &Colour,
) -> (uint32x4_t, uint32x4_t) {
    let o = g * 8;
    let t0 = &hb[ty.i0 as usize * BAND + o..][..8];
    let t1 = &hb[ty.i1 as usize * BAND + o..][..8];
    let cr = (ty.i0 as usize / 2).min(ch - 1) * BAND + o;
    let (u, v) = (&ub[cr..cr + 8], &vb[cr..cr + 8]);
    // SAFETY: the loads read the 8-element slices above.
    unsafe {
        let (a, b) = (vld1q_u16(t0.as_ptr()), vld1q_u16(t1.as_ptr()));
        let (w0, w1) = ((256 - ty.w) as u16, ty.w as u16);
        let lum = |a: uint16x4_t, b: uint16x4_t| {
            // (t0 (256 - wy) + t1 wy) >> 16, then (l - 16) 298 + 128
            let l = vshrq_n_u32::<16>(vmlal_n_u16(vmull_n_u16(a, w0), b, w1));
            vmlaq_n_s32(vdupq_n_s32(-16 * 298 + 128), vreinterpretq_s32_u32(l), 298)
        };
        let (l0, l1) = (
            lum(vget_low_u16(a), vget_low_u16(b)),
            lum(vget_high_u16(a), vget_high_u16(b)),
        );
        let centred = |p: &[u8]| {
            vsubq_s16(
                vreinterpretq_s16_u16(vmovl_u8(vld1_u8(p.as_ptr()))),
                vdupq_n_s16(128),
            )
        };
        let (u, v) = (centred(u), centred(v));
        let (u0, u1) = (vmovl_s16(vget_low_s16(u)), vmovl_s16(vget_high_s16(u)));
        let (v0, v1) = (vmovl_s16(vget_low_s16(v)), vmovl_s16(vget_high_s16(v)));
        // >> 8 and clamp to 0..255: a saturating narrow to u16, then to u8
        let pack = |x0: int32x4_t, x1: int32x4_t| {
            vqmovn_u16(vcombine_u16(vqshrun_n_s32::<8>(x0), vqshrun_n_s32::<8>(x1)))
        };
        let r = pack(vmlaq_n_s32(l0, v0, c.rv), vmlaq_n_s32(l1, v1, c.rv));
        let gr = pack(
            vmlsq_n_s32(vmlsq_n_s32(l0, u0, c.gu), v0, c.gv),
            vmlsq_n_s32(vmlsq_n_s32(l1, u1, c.gu), v1, c.gv),
        );
        let b = pack(vmlaq_n_s32(l0, u0, c.bu), vmlaq_n_s32(l1, u1, c.bu));
        // XRGB8888 little-endian is B, G, R, 0 in memory
        let bg = vzip_u8(b, gr);
        let r0 = vzip_u8(r, vdup_n_u8(0));
        let px = vzipq_u16(
            vreinterpretq_u16_u8(vcombine_u8(bg.0, bg.1)),
            vreinterpretq_u16_u8(vcombine_u8(r0.0, r0.1)),
        );
        (vreinterpretq_u32_u16(px.0), vreinterpretq_u32_u16(px.1))
    }
}

/// Four columns' 4 lanes each (p[column]) as four rows of 4 pixels (row[lane]).
#[inline(always)]
unsafe fn transpose(p: [uint32x4_t; 4]) -> [uint32x4_t; 4] {
    // SAFETY: register-only intrinsics.
    unsafe {
        let (a, b) = (vtrnq_u32(p[0], p[1]), vtrnq_u32(p[2], p[3]));
        [
            vcombine_u32(vget_low_u32(a.0), vget_low_u32(b.0)),
            vcombine_u32(vget_low_u32(a.1), vget_low_u32(b.1)),
            vcombine_u32(vget_high_u32(a.0), vget_high_u32(b.0)),
            vcombine_u32(vget_high_u32(a.1), vget_high_u32(b.1)),
        ]
    }
}

/// The scalar band's last step for XRGB8888: screen rows `0..n` of `dst` (rows `stride` apart), one column per tap in
/// `ys`, from the band's `hb`, `ub` and `vb`. Four columns at a time, so each row gets 16 bytes per store.
#[allow(clippy::too_many_arguments)]
pub(super) fn columns(
    hb: &[u16],
    ub: &[u8],
    vb: &[u8],
    ys: &[Tap],
    ch: usize,
    n: usize,
    c: &Colour,
    dst: &mut [u32],
    stride: usize,
) {
    let w = ys.len();
    let mut dx = 0;
    while dx < w {
        // the last columns: the last tap again, stored only as far as `w`
        let t: [&Tap; 4] = core::array::from_fn(|i| &ys[(dx + i).min(w - 1)]);
        let m = (w - dx).min(4);
        for g in 0..n.div_ceil(8) {
            // SAFETY: register work; the stores go through `row`'s checked slices.
            unsafe {
                let p: [_; 4] = core::array::from_fn(|i| column8(hb, ub, vb, t[i], ch, g, c));
                for (half, rows) in [
                    transpose([p[0].0, p[1].0, p[2].0, p[3].0]),
                    transpose([p[0].1, p[1].1, p[2].1, p[3].1]),
                ]
                .iter()
                .enumerate()
                {
                    for (j, v) in rows.iter().enumerate() {
                        let k = g * 8 + half * 4 + j;
                        if k >= n {
                            break;
                        }
                        let row = &mut dst[k * stride + dx..][..m];
                        if m == 4 {
                            vst1q_u32(row.as_mut_ptr(), *v);
                        } else {
                            let mut tmp = [0u32; 4];
                            vst1q_u32(tmp.as_mut_ptr(), *v);
                            row.copy_from_slice(&tmp[..m]);
                        }
                    }
                }
            }
        }
        dx += 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows() {
        assert_eq!(window([5usize, 20, 36].into_iter(), 100), Some(5));
        assert_eq!(window([5usize, 37].into_iter(), 100), None);
        // near the row's end the window starts earlier, inside the row
        assert_eq!(window([90usize, 99].into_iter(), 100), Some(68));
        assert_eq!(window([0usize, 3].into_iter(), 31), None);
    }

    /// 720p turned into 1920 screen rows (1.5x): every band fits a window, so the phone's frames take NEON gathers.
    #[test]
    fn full_screen_bands_fit() {
        let rows = super::super::taps(1920, 1280, false);
        for band in rows.chunks(BAND) {
            assert!(
                window(
                    band.iter().flat_map(|t| [t.i0 as usize, t.i1 as usize]),
                    1280
                )
                .is_some()
            );
            assert!(window(band.iter().map(|t| (t.i0 as usize / 2).min(639)), 640).is_some());
        }
    }
}
