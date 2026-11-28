//! Animated GIF, WebP and PNG (APNG): every frame composited onto the canvas with exact disposal,
//! transparency and embedded ICC-to-sRGB conversion, optionally downsampled to a display size,
//! each given a linear-light mip chain, with the time each one ends. A paint picks the frame for
//! its clock (`Motion::at`) and wakes for the next only while the image is drawn.
//!
//! How many frames stay in memory is the caller's choice ([`Frames`]): `Eager` keeps every frame
//! up to [`EAGER_BUDGET`] and shows a larger animation's first frame still (what
//! [`crate::ImageCache::load`] has always done); `Streaming` keeps an animation eagerly up to
//! `CACHED_BUDGET` and decodes a larger one frame by frame through [`stream`] (native targets;
//! the web keeps the eager rule). Streaming is never implied: only the `*_animated` loads ask for it.

use std::io::Cursor;
#[cfg(not(target_arch = "wasm32"))]
use std::sync::Arc;

use image::{AnimationDecoder, ImageDecoder};

use super::{Decoded, ImageError, Mip, icc, maybe_downsample_rgba, mip_chain, scaled_dimensions};

#[cfg(not(target_arch = "wasm32"))]
mod stream;

/// Decoded pixels the frames of one eager animation may take, mips included; a larger one shows
/// its first frame still.
const EAGER_BUDGET: usize = 256 << 20;

/// Decoded pixels the frames of one streaming-policy animation may take before it streams
/// instead (4 MiB).
#[cfg(not(target_arch = "wasm32"))]
const CACHED_BUDGET: usize = 4 << 20;

/// How many frames of an animation stay decoded in memory.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Frames {
    /// Every frame, up to [`EAGER_BUDGET`]; past it, the first frame still.
    Eager,
    /// Every frame up to `CACHED_BUDGET`; past it, frames decode on demand on native targets
    /// (the web keeps the eager rule).
    Streaming,
}

/// Borrowed or shared mip slice for one animation frame.
pub(crate) enum FrameMips<'a> {
    Borrowed(&'a [Mip]),
    #[cfg(not(target_arch = "wasm32"))]
    Owned(std::sync::Arc<Vec<Mip>>),
}

impl std::ops::Deref for FrameMips<'_> {
    type Target = [Mip];

    fn deref(&self) -> &[Mip] {
        match self {
            FrameMips::Borrowed(mips) => mips,
            #[cfg(not(target_arch = "wasm32"))]
            FrameMips::Owned(mips) => mips,
        }
    }
}

/// The frames after the first (which is [`Decoded::mips`]) and when each frame ends.
pub(crate) struct Motion {
    /// Frames 1.. as mip chains when kept in memory (empty when streaming).
    pub frames: Vec<Vec<Mip>>,
    /// Frames decoded on demand, for a streaming-policy animation past `CACHED_BUDGET`.
    #[cfg(not(target_arch = "wasm32"))]
    pub(crate) stream: Option<Arc<stream::StreamSlot>>,
    /// Seconds from the start of a play to the end of each frame, frame 0's first; the last is
    /// the length of a play.
    pub ends: Vec<f64>,
    /// How many times it plays; `None` loops forever.
    pub plays: Option<u32>,
}

impl Motion {
    /// The frame `t` seconds after the animation started, and when (on the same clock) the
    /// next one shows; `None` once its last play has ended and it rests on its last frame.
    ///
    /// A streamed animation whose frame `k` turned out not to decode plays frames `..k` only,
    /// as an eager decode of the same file would.
    pub(crate) fn at(&self, t: f64) -> (usize, Option<f64>) {
        let last = self.playable_frames() - 1;
        let period = self.ends[last];
        if last == 0 || period <= 0.0 {
            return (0, None);
        }
        let play = (t.max(0.0) / period).floor();
        if self.plays.is_some_and(|n| play >= f64::from(n)) {
            return (last, None);
        }
        let within = t.max(0.0) - play * period;
        let i = self.ends[..=last].partition_point(|&end| end <= within).min(last);
        (i, Some(play * period + self.ends[i]))
    }

    /// How many frames play: all of them, or a streamed animation's frames before the first
    /// that failed to decode.
    fn playable_frames(&self) -> usize {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(stream) = &self.stream {
            return stream.playable_frames().clamp(1, self.ends.len());
        }
        self.ends.len()
    }

    /// Frame `i`'s mips, given frame 0's, and the frame they are: a streamed animation shows
    /// the frame it has while the one asked for decodes, and `source` is woken when it lands.
    pub(crate) fn frame_for<'a>(
        &'a self,
        first: &'a [Mip],
        i: usize,
        source: &std::sync::Arc<rune_core::live::Source>,
    ) -> (usize, FrameMips<'a>) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(stream) = &self.stream {
            return stream.frame_for(first, i, source);
        }
        #[cfg(target_arch = "wasm32")]
        let _ = source;
        if i == 0 {
            (0, FrameMips::Borrowed(first))
        } else {
            (i, FrameMips::Borrowed(&self.frames[i - 1]))
        }
    }

    /// Bytes this motion keeps: the kept frames' pixels, or a streamed animation's
    /// [`stream::StreamSlot::retained_bytes`].
    pub(crate) fn decoded_bytes(&self) -> usize {
        let kept = self.frames.iter().fold(0usize, |acc, chain| acc.saturating_add(mips_bytes(chain)));
        #[cfg(not(target_arch = "wasm32"))]
        let streamed = self.stream.as_ref().map_or(0, |slot| slot.retained_bytes());
        #[cfg(target_arch = "wasm32")]
        let streamed = 0;
        kept.saturating_add(streamed)
    }

    /// No longer drawn: a streamed animation drops its decoded frames and closes its decoder.
    pub(crate) fn trim_idle(&self) {
        #[cfg(not(target_arch = "wasm32"))]
        if let Some(stream) = &self.stream {
            stream.trim_idle();
        }
    }
}

/// Which animated format `bytes` sniff as. A web build hands GIF and WebP to the browser,
/// which decodes their first frame.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum Kind {
    #[cfg(not(target_arch = "wasm32"))]
    Gif,
    #[cfg(not(target_arch = "wasm32"))]
    WebP,
    Png,
}

fn sniff(bytes: &[u8]) -> Option<Kind> {
    #[cfg(not(target_arch = "wasm32"))]
    if bytes.starts_with(b"GIF8") {
        return Some(Kind::Gif);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if bytes.len() > 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return Some(Kind::WebP);
    }
    bytes.starts_with(b"\x89PNG\r\n\x1a\n").then_some(Kind::Png)
}

fn decoder_limits() -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(super::MAX_SIDE);
    limits.max_image_height = Some(super::MAX_SIDE);
    limits.max_alloc = Some(super::MAX_ALLOC);
    limits
}

/// The frames `reader` holds as `kind`, composited on transparency; `None` when the decoder
/// refuses them or the file isn't animated.
fn open_frames<'a, R: std::io::BufRead + std::io::Seek + 'a>(cursor: R, kind: Kind) -> Option<image::Frames<'a>> {
    match kind {
        #[cfg(not(target_arch = "wasm32"))]
        Kind::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(cursor).ok()?;
            decoder.set_limits(decoder_limits()).ok()?;
            Some(decoder.into_frames())
        }
        #[cfg(not(target_arch = "wasm32"))]
        Kind::WebP => {
            let mut decoder = image::codecs::webp::WebPDecoder::new(cursor).ok()?;
            decoder.set_limits(decoder_limits()).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            // Browsers composite on transparency, whatever background the file names.
            decoder.set_background_color(image::Rgba([0, 0, 0, 0])).ok()?;
            Some(decoder.into_frames())
        }
        Kind::Png => {
            let decoder = image::codecs::png::PngDecoder::with_limits(cursor, decoder_limits()).ok()?;
            if !decoder.is_apng().ok()? {
                return None;
            }
            Some(decoder.apng().ok()?.into_frames())
        }
    }
}

fn delay_secs(frame: &image::Frame) -> f64 {
    let (numer, denom) = frame.delay().numer_denom_ms();
    let ms = f64::from(numer) / f64::from(denom.max(1));
    // Browsers show a frame of 10 ms or less for 100 ms: such files mean "as fast as you
    // can", which would otherwise spin.
    if ms <= 10.0 { 0.1 } else { ms / 1000.0 }
}

/// One composited frame as a mip chain: sRGB, then fitted inside `max_px` square when given.
fn process_frame(frame: image::Frame, transform: Option<&icc::Transform>, max_px: Option<u32>) -> Result<Vec<Mip>, ImageError> {
    let mut buffer = frame.into_buffer();
    let (w, h) = (buffer.width(), buffer.height());
    if let Some(transform) = transform {
        transform.apply_rgba(&mut buffer);
    }
    let (nw, nh, raw) = maybe_downsample_rgba(w, h, buffer.into_raw(), max_px)?;
    Ok(mip_chain(nw, nh, &raw)?.mips)
}

/// An animation of more than one frame, or `None` for a still (or a format that isn't
/// animated), which decodes as any image does.
///
/// `max_px` fits each composited frame inside that many device pixels square (in
/// linear-premultiplied light, keeping the aspect ratio, never upscaling) before its mips.
/// `frames` says how many frames stay in memory. `alive` is asked between frames so an
/// abandoned decode stops early.
pub(super) fn decode(
    bytes: std::sync::Arc<[u8]>,
    max_px: Option<u32>,
    frames: Frames,
    alive: &dyn Fn() -> bool,
) -> Option<Result<Decoded, ImageError>> {
    let kind = sniff(&bytes)?;
    let error = |e: image::ImageError| ImageError(e.to_string());
    let cursor = Cursor::new(bytes.as_ref());
    let limits = decoder_limits();
    // Each format's own loop count: a GIF's says how often it repeats after its first play, a
    // WebP's and an APNG's how often it plays (as browsers count them).
    let (size, icc_profile, plays) = match kind {
        #[cfg(not(target_arch = "wasm32"))]
        Kind::Gif => {
            let mut decoder = image::codecs::gif::GifDecoder::new(cursor).ok()?;
            decoder.set_limits(limits).ok()?;
            let icc_profile = decoder.icc_profile().ok().flatten();
            (decoder.dimensions(), icc_profile, finite(decoder.loop_count()).map(|n| n.saturating_add(1)))
        }
        #[cfg(not(target_arch = "wasm32"))]
        Kind::WebP => {
            let mut decoder = image::codecs::webp::WebPDecoder::new(cursor).ok()?;
            decoder.set_limits(limits).ok()?;
            if !decoder.has_animation() {
                return None;
            }
            let icc_profile = decoder.icc_profile().ok().flatten();
            (decoder.dimensions(), icc_profile, finite(decoder.loop_count()))
        }
        Kind::Png => {
            let mut decoder = image::codecs::png::PngDecoder::with_limits(cursor, limits).ok()?;
            if !decoder.is_apng().ok()? {
                return None;
            }
            let size = decoder.dimensions();
            let icc_profile = decoder.icc_profile().ok().flatten();
            let plays = finite(decoder.apng().ok()?.loop_count());
            (size, icc_profile, plays)
        }
    };
    let (w, h) = size;
    if w == 0 || h == 0 || w > super::MAX_SIDE || h > super::MAX_SIDE {
        return Some(Err(ImageError("animation is too large".into())));
    }
    let (nw, nh) = match max_px {
        Some(limit) => scaled_dimensions(w, h, limit),
        None => (w, h),
    };
    let per_frame = (nw as usize).saturating_mul(nh as usize).saturating_mul(16) / 3;
    #[cfg(not(target_arch = "wasm32"))]
    let streams = frames == Frames::Streaming;
    #[cfg(target_arch = "wasm32")]
    let streams = {
        let _ = frames;
        false
    };
    #[cfg(not(target_arch = "wasm32"))]
    let budget = if streams { CACHED_BUDGET } else { EAGER_BUDGET };
    #[cfg(target_arch = "wasm32")]
    let budget = EAGER_BUDGET;
    let transform = icc_profile.as_deref().and_then(icc::Transform::to_srgb);
    let mut all = open_frames(Cursor::new(bytes.as_ref()), kind)?;

    // A GIF that will stream: its frame times come from its block structure, so frames 1..
    // are never decoded up front.
    #[cfg(not(target_arch = "wasm32"))]
    if streams
        && kind == Kind::Gif
        && let Some(ends) = scan_gif_ends(&bytes)
        && ends.len() >= 2
        && ends.len().saturating_mul(per_frame) > budget
    {
        if !alive() {
            return Some(Err(ImageError("image decode cancelled".into())));
        }
        let first = match all.next()? {
            Ok(frame) => process_frame(frame, transform.as_ref(), max_px),
            Err(e) => Err(error(e)),
        };
        drop(all);
        return Some(first.map(|first| streamed(bytes, kind, max_px, icc_profile, (w, h), first, ends, plays)));
    }

    let mut chains = Vec::new();
    let mut ends = Vec::new();
    let mut elapsed = 0.0;
    while let Some(frame) = all.next() {
        if !alive() {
            return Some(Err(ImageError("image decode cancelled".into())));
        }
        let frame = match frame {
            Ok(frame) => frame,
            // A truncated file plays the frames it has, as browsers do.
            Err(_) if !chains.is_empty() => break,
            Err(e) => return Some(Err(error(e))),
        };
        if !chains.is_empty() && (chains.len() + 1).saturating_mul(per_frame) > budget {
            if !streams {
                return Some(still(chains));
            }
            // Past the cached budget: keep frame 0 only, read the remaining frame times (the
            // decoder composites each frame to find them, keeping none), and stream.
            #[cfg(not(target_arch = "wasm32"))]
            {
                chains.truncate(1);
                elapsed += delay_secs(&frame);
                ends.push(elapsed);
                drop(frame);
                for rest in &mut all {
                    if !alive() {
                        return Some(Err(ImageError("image decode cancelled".into())));
                    }
                    let Ok(rest) = rest else { break };
                    elapsed += delay_secs(&rest);
                    ends.push(elapsed);
                }
                drop(all);
                let first = chains.into_iter().next()?;
                return Some(Ok(streamed(bytes, kind, max_px, icc_profile, (w, h), first, ends, plays)));
            }
        }
        elapsed += delay_secs(&frame);
        match process_frame(frame, transform.as_ref(), max_px) {
            Ok(mips) => chains.push(mips),
            Err(e) => return Some(Err(e)),
        }
        ends.push(elapsed);
    }
    drop(all);

    if chains.len() < 2 {
        return (!chains.is_empty()).then(|| still(chains));
    }
    let mut chains = chains.into_iter();
    let first = chains.next()?;
    Some(Ok(Decoded {
        mips: first,
        motion: Some(Box::new(Motion {
            frames: chains.collect(),
            #[cfg(not(target_arch = "wasm32"))]
            stream: None,
            ends,
            plays,
        })),
        intrinsic: None,
    }))
}

/// A streamed animation: `first` kept, frames 1.. decoded on demand.
#[cfg(not(target_arch = "wasm32"))]
#[expect(clippy::too_many_arguments, reason = "the parts of one decoded header, passed once")]
fn streamed(
    bytes: Arc<[u8]>,
    kind: Kind,
    max_px: Option<u32>,
    icc_profile: Option<Vec<u8>>,
    size: (u32, u32),
    first: Vec<Mip>,
    ends: Vec<f64>,
    plays: Option<u32>,
) -> Decoded {
    let slot = stream::StreamSlot::new(bytes, kind, max_px, icc_profile, size, ends.len());
    Decoded {
        mips: first,
        motion: Some(Box::new(Motion { frames: Vec::new(), stream: Some(slot), ends, plays })),
        intrinsic: None,
    }
}

/// The first frame alone, for an animation too large to hold.
fn still(chains: Vec<Vec<Mip>>) -> Result<Decoded, ImageError> {
    let first = chains.into_iter().next().ok_or_else(|| ImageError("animation has no frames".into()))?;
    Ok(Decoded { mips: first, motion: None, intrinsic: None })
}

fn finite(count: image::metadata::LoopCount) -> Option<u32> {
    match count {
        image::metadata::LoopCount::Infinite => None,
        image::metadata::LoopCount::Finite(n) => Some(n.get()),
    }
}

fn mips_bytes(mips: &[Mip]) -> usize {
    mips.iter().fold(0usize, |acc, m| acc.saturating_add(m.pixels.len()))
}

/// A GIF's frame end times from its block structure, without decompressing LZW payloads (the
/// same delays [`delay_secs`] reads). `None` on a malformed or truncated stream, so the caller
/// falls back to the decoder.
#[cfg(not(target_arch = "wasm32"))]
fn scan_gif_ends(bytes: &[u8]) -> Option<Vec<f64>> {
    if bytes.len() < 13 || !(bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) {
        return None;
    }
    let packed = bytes[10];
    let gct = if packed & 0x80 != 0 { 3usize << ((packed & 0x07) + 1) } else { 0 };
    let mut at = 13 + gct;
    if at > bytes.len() {
        return None;
    }
    let mut ends = Vec::new();
    let mut elapsed = 0.0;
    let mut pending_delay_cs: u16 = 0;
    while at < bytes.len() {
        match bytes[at] {
            // Extension block.
            0x21 => {
                let label = *bytes.get(at + 1)?;
                at += 2;
                if label == 0xF9 {
                    // Graphic Control Extension: size 4, [packed, delay_lo, delay_hi, transparent], 0.
                    let size = *bytes.get(at)? as usize;
                    if size >= 4 && at + 1 + size <= bytes.len() {
                        pending_delay_cs = u16::from_le_bytes([bytes[at + 2], bytes[at + 3]]);
                    }
                }
                at = skip_gif_sub_blocks(bytes, at)?;
            }
            // Image descriptor.
            0x2C => {
                let lct_packed = *bytes.get(at + 9)?;
                let lct = if lct_packed & 0x80 != 0 { 3usize << ((lct_packed & 0x07) + 1) } else { 0 };
                // Descriptor (10), local colour table, LZW minimum code size (1).
                at = at.checked_add(11 + lct)?;
                if at > bytes.len() {
                    return None;
                }
                at = skip_gif_sub_blocks(bytes, at)?;
                let ms = f64::from(pending_delay_cs) * 10.0;
                elapsed += if ms <= 10.0 { 0.1 } else { ms / 1000.0 };
                ends.push(elapsed);
                pending_delay_cs = 0;
            }
            // Trailer.
            0x3B => break,
            _ => return None,
        }
    }
    (!ends.is_empty()).then_some(ends)
}

#[cfg(not(target_arch = "wasm32"))]
fn skip_gif_sub_blocks(bytes: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let len = usize::from(*bytes.get(at)?);
        at += 1;
        if len == 0 {
            return Some(at);
        }
        at = at.checked_add(len)?;
        if at > bytes.len() {
            return None;
        }
    }
}
