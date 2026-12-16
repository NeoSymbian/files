// SPDX-License-Identifier: Apache-2.0
//! The sound decoders: AAC-LC and Vorbis (symphonia's no_std branch), Opus (`opus-rs`). Each gives interleaved 16-bit
//! samples, at most two channels (more are mixed down), for NeoAudio.
//!
//! A damaged packet gives no samples, not an error: the sound skips and goes on.

use super::{Codec, Packet, Track};
use crate::{Error, Result};
use alloc::boxed::Box;
use alloc::vec;
use alloc::vec::Vec;
use symphonia_core::codecs::audio::{AudioCodecParameters, AudioDecoder, AudioDecoderOptions};
use symphonia_core::packet::PacketRef;
use symphonia_core::units::{Duration, Timestamp};

pub trait SoundDecode {
    /// Samples per second of what [`SoundDecode::decode`] gives.
    fn rate(&self) -> u32;
    /// 1 or 2.
    fn channels(&self) -> u8;
    /// Decodes one packet, appending its samples to `out`.
    fn decode(&mut self, p: &Packet, out: &mut Vec<i16>) -> Result<()>;
    /// After a seek.
    fn reset(&mut self);
}

/// The decoder for a sound track; `Unsupported` for the codecs FA12 names but doesn't play (AMR, MP3 in MP4).
pub fn decoder(t: &Track) -> Result<Box<dyn SoundDecode>> {
    match t.codec {
        Codec::Aac | Codec::Vorbis => Ok(Box::new(Sym::new(t)?)),
        Codec::Opus => Ok(Box::new(Opus::new(t)?)),
        _ => Err(Error::Unsupported),
    }
}

struct Sym {
    d: Box<dyn AudioDecoder>,
    rate: u32,
    channels: usize,
    buf: Vec<i16>,
}

impl Sym {
    fn new(t: &Track) -> Result<Self> {
        use symphonia_core::codecs::audio::well_known::{CODEC_ID_AAC, CODEC_ID_VORBIS};
        let mut params = AudioCodecParameters::new();
        params.for_codec(if t.codec == Codec::Aac {
            CODEC_ID_AAC
        } else {
            CODEC_ID_VORBIS
        });
        if t.rate > 0 {
            params.with_sample_rate(t.rate);
        }
        if !t.config.is_empty() {
            params.with_extra_data(t.config.clone().into_boxed_slice());
        }
        let opts = AudioDecoderOptions::default();
        let d: Box<dyn AudioDecoder> = if t.codec == Codec::Aac {
            Box::new(
                symphonia_codec_aac::AacDecoder::try_new(&params, &opts)
                    .map_err(|_| Error::Unsupported)?,
            )
        } else {
            Box::new(
                symphonia_codec_vorbis::VorbisDecoder::try_new(&params, &opts)
                    .map_err(|_| Error::Corrupt)?,
            )
        };
        let p = d.codec_params();
        let rate = p.sample_rate.unwrap_or(t.rate);
        let channels = p
            .channels
            .as_ref()
            .map_or(t.channels as usize, |c| c.count())
            .max(1);
        if rate == 0 {
            return Err(Error::Corrupt);
        }
        Ok(Self {
            d,
            rate,
            channels,
            buf: Vec::new(),
        })
    }
}

impl SoundDecode for Sym {
    fn rate(&self) -> u32 {
        self.rate
    }

    fn channels(&self) -> u8 {
        self.channels.min(2) as u8
    }

    fn decode(&mut self, p: &Packet, out: &mut Vec<i16>) -> Result<()> {
        let packet = PacketRef::new(0, Timestamp::new(0), Duration::new(0), &p.data);
        let Ok(decoded) = self.d.decode_ref(&packet) else {
            return Ok(());
        };
        // the channel count can change mid-stream (AAC's implicit signalling); follow it
        let channels = decoded.spec().channels().count().max(1);
        self.channels = channels;
        self.buf.clear();
        decoded.copy_to_vec_interleaved(&mut self.buf);
        mix_down(&self.buf, channels, out);
        Ok(())
    }

    fn reset(&mut self) {
        self.d.reset();
    }
}

/// Opus: 48 kHz, its pre-skip dropped from the start (the encoder's look-ahead). Surround (mapping family 1, up to 7.1:
/// one stream per channel or channel pair, RFC 7845 5.1.1) is decoded stream by stream and mixed down to stereo.
struct Opus {
    /// one per elementary stream, with its channels (the coupled streams first, stereo). 175 KB each without
    /// opus-rs's std-only `heap` feature: made in place on the heap, never on a thread's stack.
    d: Vec<(Box<opus_rs::OpusDecoder>, usize)>,
    /// family 1: each output channel's index among the streams' channels, 255 for silence; empty for family 0
    mapping: Vec<u8>,
    /// the channels before mixing down
    channels: usize,
    pre_skip: usize,
    skip: usize,
    /// one stream's samples, all the streams' channels interleaved, one frame and one rewritten sub-packet
    buf: Vec<f32>,
    all: Vec<f32>,
    frame: Vec<i16>,
    pkt: Vec<u8>,
}

/// The longest Opus packet: 120 ms at 48 kHz.
const OPUS_MAX: usize = 5760;

impl Opus {
    fn new(t: &Track) -> Result<Self> {
        // OpusHead: "OpusHead", version, channels, pre-skip (LE16), rate, gain, family; then for family 1 the
        // streams, the coupled streams and a mapping byte per channel
        let head = &t.config;
        let (channels, pre_skip, family) = if head.len() >= 12 && head.starts_with(b"OpusHead") {
            (
                head[9] as usize,
                u16::from_le_bytes([head[10], head[11]]) as usize,
                head.get(18).copied().unwrap_or(0),
            )
        } else {
            (t.channels.max(1) as usize, 0, 0)
        };
        let (streams, coupled, mapping) = match family {
            0 if (1..=2).contains(&channels) => (1, channels - 1, Vec::new()),
            1 if (1..=8).contains(&channels) && head.len() >= 21 + channels => {
                let (streams, coupled) = (head[19] as usize, head[20] as usize);
                let mapping = head[21..21 + channels].to_vec();
                let decoded = streams + coupled;
                if streams == 0
                    || coupled > streams
                    || mapping.iter().any(|&m| m != 255 && m as usize >= decoded)
                {
                    return Err(Error::Corrupt);
                }
                (streams, coupled, mapping)
            }
            _ => return Err(Error::Unsupported), // shortcut: ambisonics (families 2, 3) and private layouts aren't decoded
        };
        let d = (0..streams)
            .map(|i| {
                let ch = if i < coupled { 2 } else { 1 };
                opus_decoder(ch).map(|d| (d, ch))
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            d,
            mapping,
            channels,
            pre_skip,
            skip: pre_skip,
            buf: vec![0.0; OPUS_MAX * 2],
            all: Vec::new(),
            frame: Vec::new(),
            pkt: Vec::new(),
        })
    }

    /// The packet's streams decoded into `self.all`, interleaved: the frames per channel, `None` for a damaged packet.
    fn decode_streams(&mut self, data: &[u8]) -> Option<usize> {
        let total: usize = self.d.iter().map(|d| d.1).sum();
        let (last, mut rest, mut off, mut frames) = (self.d.len() - 1, data, 0, None);
        for (i, (d, ch)) in self.d.iter_mut().enumerate() {
            // every stream but the last is self-delimited
            let (pkt, used) = if i == last {
                (rest, rest.len())
            } else {
                let used = self_delimited(rest, &mut self.pkt)?;
                (&self.pkt[..], used)
            };
            let n = d
                .decode(pkt, OPUS_MAX, &mut self.buf[..OPUS_MAX * *ch])
                .ok()?;
            if *frames.get_or_insert(n) != n {
                return None;
            }
            self.all.resize(n * total, 0.0);
            for f in 0..n {
                self.all[f * total + off..][..*ch].copy_from_slice(&self.buf[f * *ch..][..*ch]);
            }
            rest = &rest[used..];
            off += *ch;
        }
        frames
    }
}

impl SoundDecode for Opus {
    fn rate(&self) -> u32 {
        48_000
    }

    fn channels(&self) -> u8 {
        self.channels.min(2) as u8
    }

    fn decode(&mut self, p: &Packet, out: &mut Vec<i16>) -> Result<()> {
        let Some(n) = self.decode_streams(&p.data) else {
            return Ok(());
        };
        let total = self.all.len() / n.max(1);
        let drop = self.skip.min(n);
        self.skip -= drop;
        let pcm = |s: f32| (s * 32767.0).clamp(-32768.0, 32767.0) as i16;
        if self.mapping.is_empty() {
            out.extend(self.all[drop * total..n * total].iter().map(|&s| pcm(s)));
            return Ok(());
        }
        // Vorbis order (front left, centre, front right, ...) except for quad; mix_down wants the front pair first
        let swap = self.channels >= 3 && self.channels != 4;
        for f in drop..n {
            self.frame.clear();
            let src = &self.all[f * total..][..total];
            self.frame.extend(
                self.mapping
                    .iter()
                    .map(|&m| if m == 255 { 0 } else { pcm(src[m as usize]) }),
            );
            if swap {
                self.frame.swap(1, 2);
            }
            mix_down(&self.frame, self.channels, out);
        }
        Ok(())
    }

    fn reset(&mut self) {
        for (d, ch) in &mut self.d {
            if let Ok(new) = opus_decoder(*ch) {
                *d = new;
            }
        }
        self.skip = self.pre_skip;
    }
}

/// The self-delimited Opus packet at the start of `data` (RFC 6716 appendix B) rewritten into `out` as a normal one,
/// without the length the framing adds; the bytes it took, `None` when it's cut short.
fn self_delimited(data: &[u8], out: &mut Vec<u8>) -> Option<usize> {
    fn size(d: &[u8], at: &mut usize) -> Option<usize> {
        let a = *d.get(*at)? as usize;
        *at += 1;
        if a < 252 {
            return Some(a);
        }
        let b = *d.get(*at)? as usize;
        *at += 1;
        Some(b * 4 + a)
    }
    let toc = *data.first()?;
    out.clear();
    out.push(toc);
    let mut at = 1;
    let mut sizes = [0usize; 48];
    let (count, pad) = match toc & 3 {
        0 => {
            sizes[0] = size(data, &mut at)?;
            (1, 0)
        }
        1 => {
            let n = size(data, &mut at)?;
            sizes[..2].fill(n);
            (2, 0)
        }
        2 => {
            let s = at;
            sizes[0] = size(data, &mut at)?;
            out.extend_from_slice(&data[s..at]);
            sizes[1] = size(data, &mut at)?;
            (2, 0)
        }
        _ => {
            let fc = *data.get(at)?;
            at += 1;
            out.push(fc);
            let m = (fc & 0x3f) as usize;
            if m == 0 || m > 48 {
                return None;
            }
            let mut pad = 0;
            if fc & 0x40 != 0 {
                loop {
                    let b = *data.get(at)?;
                    at += 1;
                    out.push(b);
                    pad += if b == 255 { 254 } else { b as usize };
                    if b != 255 {
                        break;
                    }
                }
            }
            if fc & 0x80 != 0 {
                // VBR: the lengths a normal packet has, then the last one appendix B adds
                for n in &mut sizes[..m - 1] {
                    let s = at;
                    *n = size(data, &mut at)?;
                    out.extend_from_slice(&data[s..at]);
                }
                sizes[m - 1] = size(data, &mut at)?;
            } else {
                let n = size(data, &mut at)?;
                sizes[..m].fill(n);
            }
            (m, pad)
        }
    };
    for &n in &sizes[..count] {
        out.extend_from_slice(data.get(at..at + n)?);
        at += n;
    }
    out.extend_from_slice(data.get(at..at + pad)?);
    at += pad;
    Some(at)
}

fn opus_decoder(channels: usize) -> Result<Box<opus_rs::OpusDecoder>> {
    let mut d = Box::<opus_rs::OpusDecoder>::new_uninit();
    opus_rs::OpusDecoder::init(&mut d, 48_000, channels).map_err(|_| Error::Corrupt)?;
    // SAFETY: `init` returned Ok, so it wrote the whole decoder.
    Ok(unsafe { d.assume_init() })
}

/// Interleaved `channels`-channel samples to at most stereo: front left and right kept, the rest averaged in.
fn mix_down(s: &[i16], channels: usize, out: &mut Vec<i16>) {
    if channels <= 2 {
        out.extend_from_slice(s);
        return;
    }
    for f in s.chunks_exact(channels) {
        let rest: i32 =
            f[2..].iter().map(|&x| i32::from(x)).sum::<i32>() / (channels as i32 - 2) / 2;
        out.push((i32::from(f[0]) / 2 + rest).clamp(-32768, 32767) as i16);
        out.push((i32::from(f[1]) / 2 + rest).clamp(-32768, 32767) as i16);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_delimited_packets_become_normal_ones() {
        let mut out = Vec::new();
        // code 0: TOC, the added length, the frame; then the next stream's bytes
        assert_eq!(
            self_delimited(&[0x08, 2, 0xaa, 0xbb, 0x99], &mut out),
            Some(4)
        );
        assert_eq!(out, [0x08, 0xaa, 0xbb]);
        // code 2: the first length stays, the second goes
        assert_eq!(
            self_delimited(&[0x0a, 1, 2, 0xa1, 0xb1, 0xb2, 0x99], &mut out),
            Some(6)
        );
        assert_eq!(out, [0x0a, 1, 0xa1, 0xb1, 0xb2]);
        // code 3 VBR with 1 byte of padding: count, padding, the first length stays, the last goes
        let p = [0x0b, 0xc2, 1, 1, 2, 0xa1, 0xb1, 0xb2, 0x00, 0x99];
        assert_eq!(self_delimited(&p, &mut out), Some(9));
        assert_eq!(out, [0x0b, 0xc2, 1, 1, 0xa1, 0xb1, 0xb2, 0x00]);
        // code 3 CBR: one added length for all frames
        assert_eq!(
            self_delimited(&[0x0b, 0x02, 1, 0xa1, 0xb1], &mut out),
            Some(5)
        );
        assert_eq!(out, [0x0b, 0x02, 0xa1, 0xb1]);
        // cut short
        assert_eq!(self_delimited(&[0x08, 5, 0xaa], &mut out), None);
        assert_eq!(self_delimited(&[0x0b, 0x00, 1], &mut out), None);
    }
}
