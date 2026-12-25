//! Pure-Rust background subtraction matting (no AI, no GPU, no external runtime).
//!
//! Pipeline per 640x480 frame:
//! 1. Reference model: per-pixel mean colour plus per-pixel noise (sigma) from a
//!    16-frame burst, so noisy/textured background pixels get a wider threshold.
//! 2. Global illumination compensation: robust gain between live and reference
//!    luma over background-like pixels, so webcam auto-exposure shifts do not
//!    turn the whole room into foreground.
//! 3. Per-pixel YCbCr distance against a per-pixel effective threshold.
//! 4. Morphological open + close, interior hole filling (flood fill from the
//!    border) and small-island removal (connected components).
//! 5. Guided filter using the live luma as guide, producing an edge-aware,
//!    anti-aliased alpha matte.
//! 6. Temporal exponential moving average against the previous matte.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::settings::settings_dir;

pub const TOLERANCE_MIN: u32 = 5;
pub const TOLERANCE_MAX: u32 = 100;
pub const SMOOTHING_MIN: u32 = 0;
pub const SMOOTHING_MAX: u32 = 100;
pub const CAPTURE_BURST_FRAMES: usize = 16;
pub const CAPTURE_DELAY_MAX: u32 = 15;
pub const CAPTURE_DELAY_DEFAULT: u32 = 5;

const LUMA_WEIGHT: f32 = 0.6;
const SIGMA_K: f32 = 3.0;
const GAIN_MIN: f32 = 0.6;
const GAIN_MAX: f32 = 1.6;
const GUIDE_RADIUS: usize = 5;
const MIN_ISLAND_FRACTION: f32 = 0.012;
const LEGACY_MAGIC: &[u8; 4] = b"VKBG";
const MODEL_MAGIC: &[u8; 4] = b"VKN2";

/// Captured background: per-pixel mean BGR and per-pixel noise level.
#[derive(Clone, Debug)]
pub struct BackgroundModel {
    pub width: u32,
    pub height: u32,
    pub mean: Vec<u8>,
    /// Per-pixel standard deviation of luma across the capture burst.
    pub sigma: Vec<f32>,
}

impl BackgroundModel {
    pub fn from_mean(width: u32, height: u32, mean: Vec<u8>) -> Self {
        let n = (width as usize) * (height as usize);
        Self { width, height, mean, sigma: vec![0.0; n] }
    }

    pub fn pixel_count(&self) -> usize {
        (self.width as usize) * (self.height as usize)
    }
}

#[inline]
pub fn luma_of(b: u8, g: u8, r: u8) -> f32 {
    0.299 * r as f32 + 0.587 * g as f32 + 0.114 * b as f32
}

#[inline]
fn bgr_to_ycbcr(b: f32, g: f32, r: f32) -> (f32, f32, f32) {
    let y = 0.299 * r + 0.587 * g + 0.114 * b;
    let cb = 128.0 - 0.168736 * r - 0.331264 * g + 0.5 * b;
    let cr = 128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b;
    (y, cb, cr)
}

/// Perceptual distance between two BGR pixels (luma down-weighted).
#[inline]
#[allow(dead_code)]
pub fn color_distance(p: &[u8], q: &[u8]) -> f32 {
    let (y1, cb1, cr1) = bgr_to_ycbcr(p[0] as f32, p[1] as f32, p[2] as f32);
    let (y2, cb2, cr2) = bgr_to_ycbcr(q[0] as f32, q[1] as f32, q[2] as f32);
    let dy = (y1 - y2) * LUMA_WEIGHT;
    let dcb = cb1 - cb2;
    let dcr = cr1 - cr2;
    (dy * dy + dcb * dcb + dcr * dcr).sqrt()
}

/// Build a background model (mean + per-pixel sigma) from a burst of BGR frames.
pub fn model_from_frames(frames: &[Vec<u8>], width: u32, height: u32) -> Option<BackgroundModel> {
    let n = (width as usize) * (height as usize);
    let first = frames.first()?;
    if first.len() != n * 3 || frames.iter().any(|f| f.len() != n * 3) {
        return None;
    }
    let count = frames.len() as f32;
    let mut sum = vec![0f32; n * 3];
    let mut luma_sum = vec![0f32; n];
    let mut luma_sq = vec![0f32; n];
    for f in frames {
        for i in 0..n {
            let (b, g, r) = (f[i * 3], f[i * 3 + 1], f[i * 3 + 2]);
            sum[i * 3] += b as f32;
            sum[i * 3 + 1] += g as f32;
            sum[i * 3 + 2] += r as f32;
            let l = luma_of(b, g, r);
            luma_sum[i] += l;
            luma_sq[i] += l * l;
        }
    }
    let mean = sum.iter().map(|s| (s / count).round().clamp(0.0, 255.0) as u8).collect();
    let sigma = (0..n)
        .map(|i| {
            let m = luma_sum[i] / count;
            (luma_sq[i] / count - m * m).max(0.0).sqrt()
        })
        .collect();
    Some(BackgroundModel { width, height, mean, sigma })
}

/// Robust global brightness gain (live / reference) estimated from background-like pixels.
///
/// Pixels are sampled on a grid. Candidates whose chroma is close to the reference are
/// preferred; if too few qualify, all samples are used and the median stays robust
/// against the foreground fraction.
pub fn estimate_global_gain(frame: &[u8], model: &BackgroundModel) -> f32 {
    let n = model.pixel_count();
    if frame.len() < n * 3 || model.mean.len() < n * 3 {
        return 1.0;
    }
    let mut close: Vec<f32> = Vec::with_capacity(n / 16 + 1);
    let mut all: Vec<f32> = Vec::with_capacity(n / 16 + 1);
    let w = model.width as usize;
    let h = model.height as usize;
    let mut y = 0;
    while y < h {
        let mut x = 0;
        while x < w {
            let i = y * w + x;
            let f = &frame[i * 3..i * 3 + 3];
            let m = &model.mean[i * 3..i * 3 + 3];
            let (yl, cbl, crl) = bgr_to_ycbcr(f[0] as f32, f[1] as f32, f[2] as f32);
            let (yr, cbr, crr) = bgr_to_ycbcr(m[0] as f32, m[1] as f32, m[2] as f32);
            if yr > 12.0 {
                let ratio = (yl + 4.0) / (yr + 4.0);
                all.push(ratio);
                let dc = ((cbl - cbr).powi(2) + (crl - crr).powi(2)).sqrt();
                if dc < 10.0 {
                    close.push(ratio);
                }
            }
            x += 4;
        }
        y += 4;
    }
    let pick = if close.len() >= 64 || close.len() * 4 >= all.len() { &mut close } else { &mut all };
    if pick.is_empty() {
        return 1.0;
    }
    pick.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let lo = pick.len() / 10;
    let hi = pick.len() - lo;
    let mid = &pick[lo..hi.max(lo + 1)];
    mid[mid.len() / 2].clamp(GAIN_MIN, GAIN_MAX)
}

/// Per-pixel squared colour distance after compensating the reference for global illumination.
#[allow(dead_code)]
pub fn distance_map(frame: &[u8], model: &BackgroundModel, gain: f32, out: &mut Vec<f32>) {
    let n = model.pixel_count().min(frame.len() / 3);
    out.clear();
    out.reserve(n);
    for i in 0..n {
        let f = &frame[i * 3..i * 3 + 3];
        let m = &model.mean[i * 3..i * 3 + 3];
        let (yl, cbl, crl) = bgr_to_ycbcr(f[0] as f32, f[1] as f32, f[2] as f32);
        let (yr, cbr, crr) = bgr_to_ycbcr(
            m[0] as f32 * gain,
            m[1] as f32 * gain,
            m[2] as f32 * gain,
        );
        let dy = (yl - yr) * LUMA_WEIGHT;
        let dcb = cbl - cbr;
        let dcr = crl - crr;
        out.push(dy * dy + dcb * dcb + dcr * dcr); // squared distance
    }
}

/// Squared distance using cached YCbCr planes of the live frame and the reference.
fn distance_map_cached(
    live: &[Vec<f32>; 3],
    reference: &[Vec<f32>; 3],
    gain: f32,
    n: usize,
    out: &mut Vec<f32>,
) {
    out.clear();
    out.resize(n, 0.0);
    for i in 0..n {
        let yr = reference[0][i] * gain;
        let cbr = 128.0 + (reference[1][i] - 128.0) * gain;
        let crr = 128.0 + (reference[2][i] - 128.0) * gain;
        let dy = (live[0][i] - yr) * LUMA_WEIGHT;
        let dcb = live[1][i] - cbr;
        let dcr = live[2][i] - crr;
        out[i] = dy * dy + dcb * dcb + dcr * dcr;
    }
}

fn planes_from_bgr(bgr: &[u8], n: usize, out: &mut [Vec<f32>; 3]) {
    let [oy, ocb, ocr] = out;
    oy.resize(n, 0.0);
    ocb.resize(n, 0.0);
    ocr.resize(n, 0.0);
    let src = &bgr[..n * 3];
    for i in 0..n {
        let b = src[i * 3] as f32;
        let g = src[i * 3 + 1] as f32;
        let r = src[i * 3 + 2] as f32;
        oy[i] = 0.299 * r + 0.587 * g + 0.114 * b;
        ocb[i] = 128.0 - 0.168736 * r - 0.331264 * g + 0.5 * b;
        ocr[i] = 128.0 + 0.5 * r - 0.418688 * g - 0.081312 * b;
    }
}

/// effective_threshold(x, y) = base tolerance + k * sigma(x, y).
#[inline]
pub fn effective_threshold(tolerance: u32, sigma: f32) -> f32 {
    tolerance.clamp(TOLERANCE_MIN, TOLERANCE_MAX) as f32 + SIGMA_K * sigma
}

/// Binary core mask: 1 where distance exceeds the per-pixel effective threshold.
pub fn core_mask(dist: &[f32], model: &BackgroundModel, tolerance: u32, out: &mut Vec<u8>) {
    let n = dist.len();
    out.resize(n, 0);
    for i in 0..n {
        let sigma = model.sigma.get(i).copied().unwrap_or(0.0);
        let t = effective_threshold(tolerance, sigma);
        out[i] = u8::from(dist[i] > t * t);
    }
}

/// Separable 3x3 morphology. erode=true keeps a pixel only if all neighbours are set.
/// Pixels outside the image are ignored, matching a plain 3x3 neighbourhood scan.
/// Separable 3x3 morphology on a binary mask. erode=true keeps a pixel only if all
/// neighbours are set. Pixels outside the image are ignored.
fn morph_3x3(src: &[u8], w: usize, h: usize, erode: bool, scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
    if w == 0 || h == 0 {
        out.clear();
        return;
    }
    scratch.clear();
    scratch.resize(w * h, 0);
    if w == 1 {
        scratch.copy_from_slice(src);
    } else if erode {
        for y in 0..h {
            let r = &src[y * w..y * w + w];
            let o = &mut scratch[y * w..y * w + w];
            o[0] = r[0] & r[1];
            for x in 1..w - 1 {
                o[x] = r[x - 1] & r[x] & r[x + 1];
            }
            o[w - 1] = r[w - 2] & r[w - 1];
        }
    } else {
        for y in 0..h {
            let r = &src[y * w..y * w + w];
            let o = &mut scratch[y * w..y * w + w];
            o[0] = r[0] | r[1];
            for x in 1..w - 1 {
                o[x] = r[x - 1] | r[x] | r[x + 1];
            }
            o[w - 1] = r[w - 2] | r[w - 1];
        }
    }
    out.clear();
    out.resize(w * h, 0);
    if h == 1 {
        out.copy_from_slice(scratch);
        return;
    }
    let vert = |dst: &mut [u8], a: &[u8], b: &[u8], c: &[u8]| {
        if erode {
            for x in 0..w {
                dst[x] = a[x] & b[x] & c[x];
            }
        } else {
            for x in 0..w {
                dst[x] = a[x] | b[x] | c[x];
            }
        }
    };
    vert(&mut out[0..w], &scratch[0..w], &scratch[0..w], &scratch[w..2 * w]);
    for y in 1..h - 1 {
        let (top, rest) = scratch.split_at(y * w);
        let (mid, bot) = rest.split_at(w);
        vert(&mut out[y * w..y * w + w], &top[(y - 1) * w..], &mid[..w], &bot[..w]);
    }
    let last = (h - 1) * w;
    vert(
        &mut out[last..last + w],
        &scratch[last - w..last],
        &scratch[last..last + w],
        &scratch[last..last + w],
    );
}

fn erode_3x3(src: &[u8], w: usize, h: usize, scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
    morph_3x3(src, w, h, true, scratch, out);
}

fn dilate_3x3(src: &[u8], w: usize, h: usize, scratch: &mut Vec<u8>, out: &mut Vec<u8>) {
    morph_3x3(src, w, h, false, scratch, out);
}

/// Morphological opening followed by closing (3x3).
pub fn open_close(mask: &mut Vec<u8>, w: usize, h: usize, scratch: &mut Vec<u8>) {
    thread_local! {
        static BUFS: std::cell::RefCell<(Vec<u8>, Vec<u8>)> = const { std::cell::RefCell::new((Vec::new(), Vec::new())) };
    }
    BUFS.with(|b| {
    let (horiz, tmp) = &mut *b.borrow_mut();
    erode_3x3(mask, w, h, horiz, scratch);
    dilate_3x3(scratch, w, h, horiz, tmp);
    dilate_3x3(tmp, w, h, horiz, scratch);
    erode_3x3(scratch, w, h, horiz, mask);
    });
}

/// Fill background regions that cannot be reached from the image border (interior holes).
pub fn fill_interior_holes(
    mask: &mut [u8],
    w: usize,
    h: usize,
    visited: &mut Vec<u8>,
    queue: &mut Vec<usize>,
) {
    visited.clear();
    visited.resize(w * h, 0);
    queue.clear();
    let seed = |i: usize, visited: &mut Vec<u8>, queue: &mut Vec<usize>| {
        if mask[i] == 0 && visited[i] == 0 {
            visited[i] = 1;
            queue.push(i);
        }
    };
    for x in 0..w {
        seed(x, visited, queue);
        seed((h - 1) * w + x, visited, queue);
    }
    for y in 0..h {
        seed(y * w, visited, queue);
        seed(y * w + w - 1, visited, queue);
    }
    let mut head = 0;
    while head < queue.len() {
        let i = queue[head];
        head += 1;
        let x = i % w;
        let y = i / w;
        let mut try_push = |j: usize| {
            if mask[j] == 0 && visited[j] == 0 {
                visited[j] = 1;
                queue.push(j);
            }
        };
        if x > 0 { try_push(i - 1); }
        if x + 1 < w { try_push(i + 1); }
        if y > 0 { try_push(i - w); }
        if y + 1 < h { try_push(i + w); }
    }
    for i in 0..w * h {
        if mask[i] == 0 && visited[i] == 0 {
            mask[i] = 1;
        }
    }
}

/// Remove foreground components smaller than min_area, unless every component is small
/// (then keep the largest so a small subject is never erased entirely).
pub fn remove_small_islands(
    mask: &mut [u8],
    w: usize,
    h: usize,
    min_area: usize,
    labels: &mut Vec<u32>,
    stack: &mut Vec<usize>,
) {
    labels.clear();
    labels.resize(w * h, 0);
    let mut areas: Vec<usize> = vec![0];
    for start in 0..w * h {
        if mask[start] == 0 || labels[start] != 0 {
            continue;
        }
        let label = areas.len() as u32;
        let mut area = 0;
        labels[start] = label;
        stack.clear();
        stack.push(start);
        while let Some(i) = stack.pop() {
            area += 1;
            let x = i % w;
            let y = i / w;
            let mut visit = |j: usize| {
                if mask[j] != 0 && labels[j] == 0 {
                    labels[j] = label;
                    stack.push(j);
                }
            };
            if x > 0 { visit(i - 1); }
            if x + 1 < w { visit(i + 1); }
            if y > 0 { visit(i - w); }
            if y + 1 < h { visit(i + w); }
        }
        areas.push(area);
    }
    if areas.len() <= 1 {
        return;
    }
    let largest = areas.iter().copied().max().unwrap_or(0);
    for i in 0..w * h {
        let l = labels[i] as usize;
        if l != 0 && areas[l] < min_area && areas[l] != largest {
            mask[i] = 0;
        }
    }
}

/// Separable box mean with radius r (O(N) running sums). Edges use the valid window.
pub fn box_mean(src: &[f32], w: usize, h: usize, r: usize, scratch: &mut Vec<f32>, out: &mut Vec<f32>) {
    thread_local! {
        static SUMS: std::cell::RefCell<Vec<f32>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    SUMS.with(|s| box_mean_with(src, w, h, r, scratch, &mut s.borrow_mut(), out));
}

fn box_mean_with(
    src: &[f32],
    w: usize,
    h: usize,
    r: usize,
    scratch: &mut Vec<f32>,
    sums: &mut Vec<f32>,
    out: &mut Vec<f32>,
) {
    scratch.clear();
    scratch.resize(w * h, 0.0);
    for y in 0..h {
        let row = y * w;
        let mut sum = 0.0f32;
        let init_end = r.min(w - 1);
        for xx in 0..=init_end {
            sum += src[row + xx];
        }
        let mut cnt = init_end + 1;
        for x in 0..w {
            scratch[row + x] = sum / cnt as f32;
            let add = x + r + 1;
            if add < w {
                sum += src[row + add];
                cnt += 1;
            }
            if x >= r {
                sum -= src[row + x - r];
                cnt -= 1;
            }
        }
    }
    out.clear();
    out.resize(w * h, 0.0);
    sums.clear();
    sums.resize(w, 0.0);
    let sums = &mut sums[..];
    let init_end = r.min(h - 1);
    for yy in 0..=init_end {
        for x in 0..w {
            sums[x] += scratch[yy * w + x];
        }
    }
    let mut cnt = init_end + 1;
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = sums[x] / cnt as f32;
        }
        let add = y + r + 1;
        if add < h {
            for x in 0..w {
                sums[x] += scratch[add * w + x];
            }
            cnt += 1;
        }
        if y >= r {
            for x in 0..w {
                sums[x] -= scratch[(y - r) * w + x];
            }
            cnt -= 1;
        }
    }
}

/// Guided filter (He et al.) of p guided by a scalar guide, both in 0..1.
#[allow(clippy::too_many_arguments)]
#[allow(dead_code)]
pub fn guided_filter(
    guide: &[f32],
    p: &[f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
    work: &mut GuidedWorkspace,
    out: &mut Vec<f32>,
) {
    let n = w * h;
    box_mean(guide, w, h, r, &mut work.scratch, &mut work.mean_i);
    box_mean(p, w, h, r, &mut work.scratch, &mut work.mean_p);
    work.ii.resize(n, 0.0);
    for i in 0..n {
        work.ii[i] = guide[i] * guide[i];
    }
    box_mean(&work.ii, w, h, r, &mut work.scratch, &mut work.corr_i);
    work.ip.resize(n, 0.0);
    for i in 0..n {
        work.ip[i] = guide[i] * p[i];
    }
    box_mean(&work.ip, w, h, r, &mut work.scratch, &mut work.corr_ip);
    work.a.resize(n, 0.0);
    work.b.resize(n, 0.0);
    for i in 0..n {
        let var_i = work.corr_i[i] - work.mean_i[i] * work.mean_i[i];
        let cov_ip = work.corr_ip[i] - work.mean_i[i] * work.mean_p[i];
        let a = cov_ip / (var_i.max(0.0) + eps);
        work.a[i] = a;
        work.b[i] = work.mean_p[i] - a * work.mean_i[i];
    }
    box_mean(&work.a, w, h, r, &mut work.scratch, &mut work.mean_a);
    box_mean(&work.b, w, h, r, &mut work.scratch, &mut work.mean_b);
    out.resize(n, 0.0);
    for i in 0..n {
        out[i] = (work.mean_a[i] * guide[i] + work.mean_b[i]).clamp(0.0, 1.0);
    }
}

/// Colour guided filter (He et al.) of p guided by a 3-channel guide (Y, Cb, Cr, each 0..1).
/// The 3x3 local covariance lets the matte follow edges that differ in colour even when
/// foreground and background have nearly the same brightness (e.g. blue shirt on grey floor).
#[allow(clippy::too_many_arguments)]
pub fn guided_filter_color(
    g0: &[f32],
    g1: &[f32],
    g2: &[f32],
    p: &[f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
    work: &mut GuidedWorkspace,
    out: &mut Vec<f32>,
) {
    guided_filter_color_coeffs(g0, g1, g2, p, w, h, r, eps, work);
    let n = w * h;
    out.resize(n, 0.0);
    for i in 0..n {
        out[i] = (work.mean_ac[0][i] * g0[i]
            + work.mean_ac[1][i] * g1[i]
            + work.mean_ac[2][i] * g2[i]
            + work.mean_b[i])
            .clamp(0.0, 1.0);
    }
}

/// Compute the smoothed colour guided filter coefficients into work.mean_ac and work.mean_b.
#[allow(clippy::too_many_arguments)]
fn guided_filter_color_coeffs(
    g0: &[f32],
    g1: &[f32],
    g2: &[f32],
    p: &[f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
    work: &mut GuidedWorkspace,
) {
    let n = w * h;
    let g = [g0, g1, g2];
    for c in 0..3 {
        box_mean(g[c], w, h, r, &mut work.scratch, &mut work.mean_g[c]);
    }
    box_mean(p, w, h, r, &mut work.scratch, &mut work.mean_p);
    // var[k] holds the local mean of channel c*d products, k = pair index.
    let pairs = [(0usize, 0usize), (0, 1), (0, 2), (1, 1), (1, 2), (2, 2)];
    for (k, &(c, d)) in pairs.iter().enumerate() {
        work.ii.resize(n, 0.0);
        for i in 0..n {
            work.ii[i] = g[c][i] * g[d][i];
        }
        box_mean(&work.ii, w, h, r, &mut work.scratch, &mut work.var[k]);
    }
    for c in 0..3 {
        work.ip.resize(n, 0.0);
        for i in 0..n {
            work.ip[i] = g[c][i] * p[i];
        }
        box_mean(&work.ip, w, h, r, &mut work.scratch, &mut work.cov[c]);
    }
    for c in 0..3 {
        work.ac[c].resize(n, 0.0);
    }
    work.b.resize(n, 0.0);
    for i in 0..n {
        let m = [work.mean_g[0][i], work.mean_g[1][i], work.mean_g[2][i]];
        let mut s = [[0.0f32; 3]; 3];
        for (k, &(c, d)) in pairs.iter().enumerate() {
            let v = work.var[k][i] - m[c] * m[d];
            s[c][d] = v;
            s[d][c] = v;
        }
        s[0][0] += eps;
        s[1][1] += eps;
        s[2][2] += eps;
        let covp = [
            work.cov[0][i] - m[0] * work.mean_p[i],
            work.cov[1][i] - m[1] * work.mean_p[i],
            work.cov[2][i] - m[2] * work.mean_p[i],
        ];
        let a = solve3(s, covp);
        let mut b = work.mean_p[i];
        for c in 0..3 {
            work.ac[c][i] = a[c];
            b -= a[c] * m[c];
        }
        work.b[i] = b;
    }
    for c in 0..3 {
        box_mean(&work.ac[c], w, h, r, &mut work.scratch, &mut work.mean_ac[c]);
    }
    box_mean(&work.b, w, h, r, &mut work.scratch, &mut work.mean_b);
}

/// Subsampling factor used by the fast guided filter.
const GUIDE_SUBSAMPLE: usize = 4;

/// SxS box downsample (edge blocks average whatever pixels exist).
fn downsample_s(src: &[f32], w: usize, h: usize, s: usize, out: &mut Vec<f32>) {
    let dw = w.div_ceil(s);
    let dh = h.div_ceil(s);
    out.clear();
    out.resize(dw * dh, 0.0);
    for dy in 0..dh {
        for dx in 0..dw {
            let mut sum = 0.0;
            let mut cnt = 0.0;
            for y in (dy * s)..((dy * s + s).min(h)) {
                for x in (dx * s)..((dx * s + s).min(w)) {
                    sum += src[y * w + x];
                    cnt += 1.0;
                }
            }
            out[dy * dw + dx] = sum / cnt;
        }
    }
}

/// Bilinear upsample from a subsampled map back to w x h.
fn upsample_s(src: &[f32], dw: usize, dh: usize, w: usize, h: usize, s: usize, out: &mut Vec<f32>) {
    out.clear();
    out.resize(w * h, 0.0);
    let sf = s as f32;
    thread_local! {
        static XS: std::cell::RefCell<Vec<(usize, usize, f32)>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let mut xs_buf = XS.with(|c| std::mem::take(&mut *c.borrow_mut()));
    xs_buf.clear();
    xs_buf.extend((0..w).map(|x| {
        let fx = ((x as f32 + 0.5) / sf - 0.5).clamp(0.0, (dw - 1) as f32);
        let x0 = fx.floor() as usize;
        (x0, (x0 + 1).min(dw - 1), fx - x0 as f32)
    }));
    let xs = &xs_buf[..];
    for y in 0..h {
        let fy = ((y as f32 + 0.5) / sf - 0.5).clamp(0.0, (dh - 1) as f32);
        let y0 = fy.floor() as usize;
        let y1 = (y0 + 1).min(dh - 1);
        let ty = fy - y0 as f32;
        for (x, &(x0, x1, tx)) in xs.iter().enumerate() {
            let a = src[y0 * dw + x0] * (1.0 - tx) + src[y0 * dw + x1] * tx;
            let b = src[y1 * dw + x0] * (1.0 - tx) + src[y1 * dw + x1] * tx;
            out[y * w + x] = a * (1.0 - ty) + b * ty;
        }
    }
    XS.with(|c| *c.borrow_mut() = xs_buf);
}

/// Fast colour guided filter: the linear coefficients a, b are estimated on a
/// subsampled image (radius scaled down) and applied to the full-resolution guide,
/// which keeps full-resolution edges while cutting the coefficient cost sharply.
#[allow(clippy::too_many_arguments)]
pub fn fast_guided_filter_color(
    g0: &[f32],
    g1: &[f32],
    g2: &[f32],
    p: &[f32],
    w: usize,
    h: usize,
    r: usize,
    eps: f32,
    work: &mut GuidedWorkspace,
    out: &mut Vec<f32>,
) {
    let n = w * h;
    let s = GUIDE_SUBSAMPLE;
    if w < 4 * s || h < 4 * s {
        guided_filter_color(g0, g1, g2, p, w, h, r, eps, work, out);
        return;
    }
    let dw = w.div_ceil(s);
    let dh = h.div_ceil(s);
    for c in 0..3 {
        let g = [g0, g1, g2][c];
        downsample_s(g, w, h, s, &mut work.lo_g[c]);
    }
    downsample_s(p, w, h, s, &mut work.lo_p);
    let [lg0, lg1, lg2] = std::mem::take(&mut work.lo_g);
    let lp = std::mem::take(&mut work.lo_p);
    guided_filter_color_coeffs(&lg0, &lg1, &lg2, &lp, dw, dh, (r / s).max(1), eps, work);
    work.lo_g = [lg0, lg1, lg2];
    work.lo_p = lp;
    for c in 0..3 {
        let lo = std::mem::take(&mut work.mean_ac[c]);
        upsample_s(&lo, dw, dh, w, h, s, &mut work.up_ac[c]);
        work.mean_ac[c] = lo;
    }
    let lo_b = std::mem::take(&mut work.mean_b);
    upsample_s(&lo_b, dw, dh, w, h, s, &mut work.up_b);
    work.mean_b = lo_b;
    out.resize(n, 0.0);
    for i in 0..n {
        out[i] = (work.up_ac[0][i] * g0[i]
            + work.up_ac[1][i] * g1[i]
            + work.up_ac[2][i] * g2[i]
            + work.up_b[i])
            .clamp(0.0, 1.0);
    }
}

/// Solve a 3x3 linear system by Cramer's rule (falls back to zero if singular).
fn solve3(s: [[f32; 3]; 3], v: [f32; 3]) -> [f32; 3] {
    let det = |m: &[[f32; 3]; 3]| {
        m[0][0] * (m[1][1] * m[2][2] - m[1][2] * m[2][1]) - m[0][1] * (m[1][0] * m[2][2] - m[1][2] * m[2][0])
            + m[0][2] * (m[1][0] * m[2][1] - m[1][1] * m[2][0])
    };
    let d = det(&s);
    if d.abs() < 1e-12 {
        return [0.0; 3];
    }
    let mut out = [0.0f32; 3];
    for c in 0..3 {
        let mut m = s;
        for row in 0..3 {
            m[row][c] = v[row];
        }
        out[c] = det(&m) / d;
    }
    out
}

#[derive(Default)]
#[allow(dead_code)]
pub struct GuidedWorkspace {
    scratch: Vec<f32>,
    mean_i: Vec<f32>,
    mean_p: Vec<f32>,
    ii: Vec<f32>,
    corr_i: Vec<f32>,
    ip: Vec<f32>,
    corr_ip: Vec<f32>,
    a: Vec<f32>,
    b: Vec<f32>,
    mean_a: Vec<f32>,
    mean_b: Vec<f32>,
    mean_g: [Vec<f32>; 3],
    var: [Vec<f32>; 6],
    cov: [Vec<f32>; 3],
    ac: [Vec<f32>; 3],
    mean_ac: [Vec<f32>; 3],
    lo_g: [Vec<f32>; 3],
    lo_p: Vec<f32>,
    up_ac: [Vec<f32>; 3],
    up_b: Vec<f32>,
}

/// Previous-frame weight of the temporal average: smoothing 0..100 maps to 0.0..0.85.
#[inline]
fn temporal_weight(smoothing: u32) -> f32 {
    smoothing.clamp(SMOOTHING_MIN, SMOOTHING_MAX) as f32 / 100.0 * 0.85
}

#[inline]
fn blend_pixel(c: u8, p: u8, k: f32) -> u8 {
    let v = (c as f32 * (1.0 - k) + p as f32 * k).round() as u8;
    if v == p && c != p {
        if c > p { p + 1 } else { p - 1 }
    } else {
        v
    }
}

/// Temporal exponential moving average: out = cur*(1-k) + prev*k.
/// smoothing 0..100 maps to previous-frame weight k of 0.0..0.85.
#[allow(dead_code)]
pub fn temporal_blend(current: &[u8], previous: &[u8], smoothing: u32, out: &mut Vec<u8>) {
    let k = temporal_weight(smoothing);
    out.clear();
    if previous.len() != current.len() {
        out.extend_from_slice(current);
        return;
    }
    out.extend(current.iter().zip(previous.iter()).map(|(&c, &p)| blend_pixel(c, p, k)));
}

/// Frame-luma change (0..255) at or above which a pixel counts as moving.
const MOTION_LUMA_DELTA: f32 = 14.0;
/// How many pixels the motion region grows by, so the silhouette edge around a
/// moving limb follows the new frame instead of trailing behind it.
const MOTION_DILATE_RADIUS: usize = 3;

/// Marks pixels whose luma changed noticeably since the previous frame and grows
/// that region by MOTION_DILATE_RADIUS (separable max filter, O(N) sliding counts).
fn motion_region(
    luma: &[f32],
    prev_luma: &[f32],
    sigma: &[f32],
    w: usize,
    h: usize,
    raw: &mut Vec<u8>,
    horiz: &mut Vec<u8>,
    cols: &mut Vec<u16>,
    out: &mut Vec<u8>,
) {
    let n = w * h;
    let sigma_ok = sigma.len() >= n;
    raw.clear();
    raw.resize(n, 0);
    for i in 0..n {
        // Noisy background pixels (high burst sigma) need a larger change to count as motion.
        let limit = if sigma_ok { MOTION_LUMA_DELTA.max(3.0 * sigma[i]) } else { MOTION_LUMA_DELTA };
        raw[i] = u8::from((luma[i] - prev_luma[i]).abs() >= limit);
    }
    let r = MOTION_DILATE_RADIUS;
    horiz.clear();
    horiz.resize(n, 0);
    for y in 0..h {
        let row = y * w;
        let mut cnt = raw[row..row + r.min(w - 1) + 1].iter().filter(|&&v| v != 0).count();
        for x in 0..w {
            horiz[row + x] = u8::from(cnt > 0);
            let add = x + r + 1;
            if add < w && raw[row + add] != 0 {
                cnt += 1;
            }
            if x >= r && raw[row + x - r] != 0 {
                cnt -= 1;
            }
        }
    }
    out.clear();
    out.resize(n, 0);
    cols.clear();
    cols.resize(w, 0);
    for yy in 0..=r.min(h - 1) {
        for x in 0..w {
            cols[x] += horiz[yy * w + x] as u16;
        }
    }
    for y in 0..h {
        for x in 0..w {
            out[y * w + x] = u8::from(cols[x] > 0);
        }
        let add = y + r + 1;
        if add < h {
            for x in 0..w {
                cols[x] += horiz[add * w + x] as u16;
            }
        }
        if y >= r {
            for x in 0..w {
                cols[x] -= horiz[(y - r) * w + x] as u16;
            }
        }
    }
}

/// Motion-adaptive temporal average. Pixels inside the motion region take the
/// current matte directly, so moving parts respond on the same frame; still
/// pixels keep the smoothing-controlled average that suppresses edge flicker.
fn temporal_blend_adaptive(
    current: &[u8],
    previous: &[u8],
    motion: &[u8],
    smoothing: u32,
    out: &mut Vec<u8>,
) {
    let k = temporal_weight(smoothing);
    out.clear();
    out.resize(current.len(), 0);
    if previous.len() != current.len() || motion.len() != current.len() || k <= 0.0 {
        out.copy_from_slice(current);
        return;
    }
    for i in 0..current.len() {
        let (c, p) = (current[i], previous[i]);
        out[i] = if motion[i] != 0 { c } else { blend_pixel(c, p, k) };
    }
}

/// Stateful matting keyer.
pub struct BackgroundKeyer {
    dist: Vec<f32>,
    core: Vec<u8>,
    scratch: Vec<u8>,
    visited: Vec<u8>,
    queue: Vec<usize>,
    labels: Vec<u32>,
    stack: Vec<usize>,
    guide: [Vec<f32>; 3],
    p: Vec<f32>,
    matte: Vec<f32>,
    guided: GuidedWorkspace,
    live_ycc: [Vec<f32>; 3],
    ref_ycc: [Vec<f32>; 3],
    ref_mean_cache: Vec<u8>,
    blend_buf: Vec<u8>,
    current: Vec<u8>,
    previous: Vec<u8>,
    prev_luma: Vec<f32>,
    motion_raw: Vec<u8>,
    motion_horiz: Vec<u8>,
    motion_cols: Vec<u16>,
    motion: Vec<u8>,
    pub last_gain: f32,
}

impl Default for BackgroundKeyer {
    fn default() -> Self {
        Self {
            dist: Vec::new(),
            core: Vec::new(),
            scratch: Vec::new(),
            visited: Vec::new(),
            queue: Vec::new(),
            labels: Vec::new(),
            stack: Vec::new(),
            guide: [Vec::new(), Vec::new(), Vec::new()],
            p: Vec::new(),
            matte: Vec::new(),
            guided: GuidedWorkspace::default(),
            live_ycc: [Vec::new(), Vec::new(), Vec::new()],
            ref_ycc: [Vec::new(), Vec::new(), Vec::new()],
            ref_mean_cache: Vec::new(),
            blend_buf: Vec::new(),
            current: Vec::new(),
            previous: Vec::new(),
            prev_luma: Vec::new(),
            motion_raw: Vec::new(),
            motion_horiz: Vec::new(),
            motion_cols: Vec::new(),
            motion: Vec::new(),
            last_gain: 1.0,
        }
    }
}

impl BackgroundKeyer {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn reset(&mut self) {
        self.previous.clear();
        self.prev_luma.clear();
    }

    /// Compute the refined foreground alpha matte for frame_bgr.
    pub fn process(
        &mut self,
        frame_bgr: &[u8],
        model: &BackgroundModel,
        w: usize,
        h: usize,
        tolerance: u32,
        smoothing: u32,
    ) -> &[u8] {
        let n = w * h;
        if model.width as usize != w
            || model.height as usize != h
            || frame_bgr.len() < n * 3
            || model.mean.len() < n * 3
        {
            self.matte.clear();
            self.matte.resize(n, 1.0);
            self.current.clear();
            self.current.resize(n, 255);
            return &self.current;
        }
        let gain = estimate_global_gain(frame_bgr, model);
        self.last_gain = gain;
        planes_from_bgr(frame_bgr, n, &mut self.live_ycc);
        if self.ref_mean_cache != model.mean || self.ref_ycc[0].len() != n {
            planes_from_bgr(&model.mean, n, &mut self.ref_ycc);
            self.ref_mean_cache.clear();
            self.ref_mean_cache.extend_from_slice(&model.mean);
        }
        distance_map_cached(&self.live_ycc, &self.ref_ycc, gain, n, &mut self.dist);
        core_mask(&self.dist, model, tolerance, &mut self.core);
        open_close(&mut self.core, w, h, &mut self.scratch);
        fill_interior_holes(&mut self.core, w, h, &mut self.visited, &mut self.queue);
        let min_area = ((n as f32) * MIN_ISLAND_FRACTION) as usize;
        remove_small_islands(&mut self.core, w, h, min_area, &mut self.labels, &mut self.stack);

        for c in 0..3 {
            let src = &self.live_ycc[c];
            self.guide[c].resize(n, 0.0);
            for i in 0..n {
                self.guide[c][i] = src[i] * (1.0 / 255.0);
            }
        }
        self.p.resize(n, 0.0);
        for i in 0..n {
            self.p[i] = self.core[i] as f32;
        }
        let s = smoothing.clamp(SMOOTHING_MIN, SMOOTHING_MAX) as f32 / 100.0;
        let eps = 1.0e-4 + s * s * 4.0e-3;
        fast_guided_filter_color(&self.guide[0], &self.guide[1], &self.guide[2], &self.p, w, h, GUIDE_RADIUS, eps, &mut self.guided, &mut self.matte);

        self.current.resize(n, 0);
        for i in 0..n {
            let m = self.matte[i];
            let v = if m < 0.04 { 0.0 } else if m > 0.96 { 1.0 } else { m };
            self.current[i] = (v * 255.0).round() as u8;
        }
        let mut blended = std::mem::take(&mut self.blend_buf);
        if self.prev_luma.len() == n {
            motion_region(
                &self.live_ycc[0],
                &self.prev_luma,
                &model.sigma,
                w,
                h,
                &mut self.motion_raw,
                &mut self.motion_horiz,
                &mut self.motion_cols,
                &mut self.motion,
            );
            temporal_blend_adaptive(&self.current, &self.previous, &self.motion, smoothing, &mut blended);
        } else {
            blended.clear();
            blended.extend_from_slice(&self.current);
        }
        std::mem::swap(&mut self.previous, &mut blended);
        self.blend_buf = blended;
        self.prev_luma.clear();
        self.prev_luma.extend_from_slice(&self.live_ycc[0][..n]);
        &self.previous
    }
}

/// Straight BGRA -> premultiplied BGRA required by UpdateLayeredWindow (AC_SRC_ALPHA).
#[inline]
pub fn premultiply_bgra(px: &mut [u8]) {
    let a = px[3] as u32;
    px[0] = ((px[0] as u32 * a + 127) / 255) as u8;
    px[1] = ((px[1] as u32 * a + 127) / 255) as u8;
    px[2] = ((px[2] as u32 * a + 127) / 255) as u8;
}

pub fn reference_path() -> PathBuf {
    settings_dir().join("camera_background.ref")
}

/// Save the model with a versioned header (VKN2). Legacy VKBG files remain readable.
pub fn save_model_to(path: &Path, model: &BackgroundModel) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut out = Vec::with_capacity(12 + model.mean.len() + model.sigma.len() * 4);
    out.extend_from_slice(MODEL_MAGIC);
    out.extend_from_slice(&model.width.to_le_bytes());
    out.extend_from_slice(&model.height.to_le_bytes());
    out.extend_from_slice(&model.mean);
    for s in &model.sigma {
        out.extend_from_slice(&s.to_le_bytes());
    }
    fs::write(path, out)
}

pub fn load_model_from(path: &Path) -> Option<BackgroundModel> {
    let data = fs::read(path).ok()?;
    if data.len() < 12 {
        return None;
    }
    let w = u32::from_le_bytes(data[4..8].try_into().ok()?);
    let h = u32::from_le_bytes(data[8..12].try_into().ok()?);
    let n = (w as usize).checked_mul(h as usize)?;
    if n == 0 || n > 16_000_000 {
        return None;
    }
    let body = &data[12..];
    if &data[..4] == LEGACY_MAGIC {
        if body.len() != n * 3 {
            return None;
        }
        return Some(BackgroundModel::from_mean(w, h, body.to_vec()));
    }
    if &data[..4] == MODEL_MAGIC {
        if body.len() != n * 3 + n * 4 {
            return None;
        }
        let mean = body[..n * 3].to_vec();
        let sigma = body[n * 3..]
            .chunks_exact(4)
            .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
            .map(|s| if s.is_finite() && s >= 0.0 { s } else { 0.0 })
            .collect();
        return Some(BackgroundModel { width: w, height: h, mean, sigma });
    }
    None
}

/// Compatibility helper used by the UI to learn whether a background exists and its size.
pub fn load_reference_from(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    load_model_from(path).map(|m| (m.width, m.height, m.mean))
}

pub fn clear_reference_at(path: &Path) {
    let _ = fs::remove_file(path);
}

pub fn status_text(reference: Option<(u32, u32)>) -> String {
    match reference {
        Some((w, h)) => format!("Background captured ({}x{})", w, h),
        None => "No background captured — click Capture Background".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Capture countdown state machine
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CapturePhase {
    Idle,
    /// Counting down; remaining_secs is the whole seconds left (>= 1).
    Countdown { remaining_secs: u32 },
    /// Sampling the multi-frame burst.
    Sampling,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    None,
    /// Countdown finished (or delay was 0): begin collecting burst frames.
    BeginSampling,
}

/// Pure state machine for the delayed background capture.
#[derive(Clone, Debug)]
pub struct CaptureCountdown {
    delay_secs: u32,
    start_ms: u64,
    phase: CapturePhase,
}

impl Default for CaptureCountdown {
    fn default() -> Self {
        Self { delay_secs: 0, start_ms: 0, phase: CapturePhase::Idle }
    }
}

impl CaptureCountdown {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn phase(&self) -> CapturePhase {
        self.phase
    }

    /// Begin a capture. Returns BeginSampling immediately when delay is 0.
    pub fn start(&mut self, delay_secs: u32, now_ms: u64) -> CaptureEvent {
        let delay = delay_secs.min(CAPTURE_DELAY_MAX);
        self.delay_secs = delay;
        self.start_ms = now_ms;
        if delay == 0 {
            self.phase = CapturePhase::Sampling;
            CaptureEvent::BeginSampling
        } else {
            self.phase = CapturePhase::Countdown { remaining_secs: delay };
            CaptureEvent::None
        }
    }

    pub fn cancel(&mut self) {
        self.phase = CapturePhase::Idle;
    }

    pub fn finish_sampling(&mut self) {
        self.phase = CapturePhase::Idle;
    }

    /// Advance time. Returns BeginSampling exactly once when the countdown reaches zero.
    pub fn tick(&mut self, now_ms: u64) -> CaptureEvent {
        if let CapturePhase::Countdown { .. } = self.phase {
            let elapsed = now_ms.saturating_sub(self.start_ms);
            let total = self.delay_secs as u64 * 1000;
            if elapsed >= total {
                self.phase = CapturePhase::Sampling;
                return CaptureEvent::BeginSampling;
            }
            let remaining = (total - elapsed).div_ceil(1000) as u32;
            self.phase = CapturePhase::Countdown { remaining_secs: remaining.max(1) };
        }
        CaptureEvent::None
    }
}

pub fn countdown_text(remaining_secs: u32) -> String {
    format!("Step out of view — capturing in {}s...", remaining_secs)
}

/// Shared reference type alias used by the camera preview.
pub type SharedModel = Arc<BackgroundModel>;

#[cfg(test)]
mod tests {
    use super::*;

    const W: usize = 160;
    const H: usize = 120;

    fn solid(b: u8, g: u8, r: u8) -> Vec<u8> {
        let mut v = Vec::with_capacity(W * H * 3);
        for _ in 0..W * H {
            v.extend_from_slice(&[b, g, r]);
        }
        v
    }

    fn put(frame: &mut [u8], x: usize, y: usize, c: [u8; 3]) {
        let i = (y * W + x) * 3;
        frame[i..i + 3].copy_from_slice(&c);
    }

    fn fill_rect(frame: &mut [u8], x0: usize, y0: usize, x1: usize, y1: usize, c: [u8; 3]) {
        for y in y0..y1 {
            for x in x0..x1 {
                put(frame, x, y, c);
            }
        }
    }

    fn settle(k: &mut BackgroundKeyer, f: &[u8], m: &BackgroundModel, tol: u32, sm: u32) -> Vec<u8> {
        let mut out = Vec::new();
        for _ in 0..40 {
            out = k.process(f, m, W, H, tol, sm).to_vec();
        }
        out
    }

    fn model_of(bg: &[u8]) -> BackgroundModel {
        BackgroundModel::from_mean(W as u32, H as u32, bg.to_vec())
    }

    #[test]
    fn identical_frame_is_fully_transparent() {
        let mut bg = solid(90, 120, 140);
        fill_rect(&mut bg, 10, 10, 40, 30, [20, 200, 40]);
        let m = model_of(&bg);
        let mut k = BackgroundKeyer::new();
        let out = settle(&mut k, &bg, &m, 30, 50);
        assert!(out.iter().all(|&a| a == 0));
    }

    #[test]
    fn distinct_foreground_is_opaque() {
        let bg = solid(200, 200, 200);
        let mut frame = bg.clone();
        fill_rect(&mut frame, 50, 30, 110, 110, [30, 40, 180]);
        let m = model_of(&bg);
        let mut k = BackgroundKeyer::new();
        let out = settle(&mut k, &frame, &m, 30, 50);
        assert_eq!(out[70 * W + 80], 255);
        assert_eq!(out[5 * W + 5], 0);
    }

    #[test]
    fn multi_frame_model_captures_mean_and_sigma() {
        let mut frames = Vec::new();
        for v in [100u8, 104, 96, 108, 92] {
            let mut f = solid(v, v, v);
            for y in 0..H {
                for x in W / 2..W {
                    put(&mut f, x, y, [150, 150, 150]);
                }
            }
            frames.push(f);
        }
        let m = model_from_frames(&frames, W as u32, H as u32).expect("model");
        let noisy = m.sigma[10 * W + 10];
        let stable = m.sigma[10 * W + 150];
        assert!(noisy > 4.0, "noisy sigma {noisy}");
        assert!(stable < 0.01, "stable sigma {stable}");
        assert_eq!(m.mean[(10 * W + 10) * 3], 100);
        assert_eq!(m.mean[(10 * W + 150) * 3], 150);
        assert!(effective_threshold(30, noisy) > effective_threshold(30, stable));
    }

    #[test]
    fn per_pixel_sigma_suppresses_noisy_background_sparkle() {
        let bg = solid(120, 120, 120);
        let mut noisy_model = model_of(&bg);
        let flat_model = model_of(&bg);
        let mut frame = bg.clone();
        for y in 0..H {
            for x in 0..W {
                if (x + y) % 2 == 0 {
                    put(&mut frame, x, y, [134, 134, 134]);
                }
            }
        }
        for s in noisy_model.sigma.iter_mut() {
            *s = 6.0;
        }
        let mut d = Vec::new();
        distance_map(&frame, &noisy_model, 1.0, &mut d);
        let mut a = Vec::new();
        let mut b = Vec::new();
        core_mask(&d, &noisy_model, 8, &mut a);
        core_mask(&d, &flat_model, 8, &mut b);
        let count_a = a.iter().filter(|&&v| v != 0).count();
        let count_b = b.iter().filter(|&&v| v != 0).count();
        assert!(count_b > W * H / 3, "flat threshold flags flicker as foreground: {count_b}");
        assert_eq!(count_a, 0, "sigma-aware threshold ignores flicker");
    }

    #[test]
    fn global_brightness_shift_is_compensated() {
        let mut bg = solid(110, 120, 130);
        fill_rect(&mut bg, 0, 90, 160, 120, [60, 70, 80]);
        let m = model_of(&bg);
        let mut frame: Vec<u8> = bg.iter().map(|&v| ((v as f32) * 1.2).round().min(255.0) as u8).collect();
        fill_rect(&mut frame, 60, 20, 100, 110, [40, 50, 190]);
        let gain = estimate_global_gain(&frame, &m);
        assert!((gain - 1.2).abs() < 0.05, "gain {gain}");
        let mut k = BackgroundKeyer::new();
        let out = settle(&mut k, &frame, &m, 12, 40);
        let bg_leaks = (0..H)
            .flat_map(|y| (0..W).map(move |x| (x, y)))
            .filter(|&(x, y)| !(60..100).contains(&x) || !(20..110).contains(&y))
            .filter(|&(x, y)| out[y * W + x] > 40)
            .count();
        assert!(bg_leaks < 40, "background leaked {bg_leaks} pixels");
        assert_eq!(out[60 * W + 80], 255, "person stays opaque");
    }

    #[test]
    fn interior_hole_is_filled() {
        let w = W;
        let h = H;
        let mut mask = vec![0u8; w * h];
        for y in 30..100 {
            for x in 40..120 {
                mask[y * w + x] = 1;
            }
        }
        for y in 50..70 {
            for x in 60..90 {
                mask[y * w + x] = 0;
            }
        }
        let mut visited = Vec::new();
        let mut q = Vec::new();
        fill_interior_holes(&mut mask, w, h, &mut visited, &mut q);
        assert_eq!(mask[60 * w + 75], 1, "hole filled");
        assert_eq!(mask[5 * w + 5], 0, "outside stays background");
        assert_eq!(mask[110 * w + 150], 0);
    }

    #[test]
    fn pipeline_fills_unkeyed_hole_inside_person() {
        let bg = solid(180, 180, 180);
        let mut frame = bg.clone();
        fill_rect(&mut frame, 50, 20, 110, 115, [30, 40, 170]);
        fill_rect(&mut frame, 65, 50, 95, 80, [180, 180, 180]);
        let m = model_of(&bg);
        let mut k = BackgroundKeyer::new();
        let out = settle(&mut k, &frame, &m, 30, 30);
        assert!(out[65 * W + 80] > 230, "shirt hole filled, got {}", out[65 * W + 80]);
        assert_eq!(out[5 * W + 150], 0);
    }

    #[test]
    fn small_islands_removed_main_silhouette_kept() {
        let w = W;
        let h = H;
        let mut mask = vec![0u8; w * h];
        for y in 20..110 {
            for x in 50..110 {
                mask[y * w + x] = 1;
            }
        }
        for y in 5..9 {
            for x in 5..9 {
                mask[y * w + x] = 1;
            }
        }
        mask[115 * w + 150] = 1;
        let mut labels = Vec::new();
        let mut stack = Vec::new();
        remove_small_islands(&mut mask, w, h, (w * h) * 12 / 1000, &mut labels, &mut stack);
        assert_eq!(mask[7 * w + 7], 0);
        assert_eq!(mask[115 * w + 150], 0);
        assert_eq!(mask[60 * w + 80], 1);
    }

    #[test]
    fn pipeline_drops_scattered_background_speckles() {
        let bg = solid(200, 200, 200);
        let mut frame = bg.clone();
        fill_rect(&mut frame, 60, 20, 110, 115, [30, 40, 170]);
        for &(x, y) in &[(10usize, 10usize), (140, 20), (20, 100), (150, 110), (30, 60)] {
            fill_rect(&mut frame, x, y, x + 4, y + 4, [20, 20, 20]);
        }
        let m = model_of(&bg);
        let mut k = BackgroundKeyer::new();
        let out = settle(&mut k, &frame, &m, 30, 20);
        for &(x, y) in &[(11usize, 11usize), (141, 21), (21, 101), (151, 111), (31, 61)] {
            assert_eq!(out[y * W + x], 0, "speckle at {x},{y} should be removed");
        }
        assert_eq!(out[60 * W + 85], 255);
    }

    #[test]
    fn guided_filter_snaps_alpha_to_guide_edge() {
        let w = 64;
        let h = 32;
        let guide: Vec<f32> = (0..w * h).map(|i| if i % w < 32 { 0.15 } else { 0.85 }).collect();
        // Mask edge sits one pixel left of the true guide edge, as a coarse threshold mask would.
        let p: Vec<f32> = (0..w * h).map(|i| if i % w < 31 { 0.0 } else { 1.0 }).collect();
        let mut ws = GuidedWorkspace::default();
        let mut out = Vec::new();
        guided_filter(&guide, &p, w, h, 5, 1e-4, &mut ws, &mut out);
        let row = 16 * w;
        let transition = (0..w).find(|&x| out[row + x] >= 0.5).unwrap();
        assert!((31..=33).contains(&transition), "transition at {transition}");
        assert!(out[row + 29] < 0.3, "left of guide edge {}", out[row + 29]);
        assert!(out[row + 35] > 0.8);
    }

    #[test]
    fn color_guided_filter_follows_chroma_edge_at_equal_luma() {
        // Two regions with the same luma but different chroma; the mask edge is 1 px off.
        let w = 64;
        let h = 32;
        let y: Vec<f32> = vec![0.5; w * h];
        let cb: Vec<f32> = (0..w * h).map(|i| if i % w < 32 { 0.4 } else { 0.7 }).collect();
        let cr: Vec<f32> = (0..w * h).map(|i| if i % w < 32 { 0.6 } else { 0.3 }).collect();
        let p: Vec<f32> = (0..w * h).map(|i| if i % w < 31 { 0.0 } else { 1.0 }).collect();
        let mut ws = GuidedWorkspace::default();
        let mut out = Vec::new();
        guided_filter_color(&y, &cb, &cr, &p, w, h, 5, 1e-4, &mut ws, &mut out);
        let row = 16 * w;
        let transition = (0..w).find(|&x| out[row + x] >= 0.5).unwrap();
        assert!((31..=33).contains(&transition), "transition at {transition}");
        assert!(out[row + 31] < 0.5, "left of chroma edge {}", out[row + 31]);
        assert!(out[row + 33] > 0.7, "right of chroma edge {}", out[row + 33]);
        assert!(out[row + 5] < 0.05 && out[row + 60] > 0.95);
    }

    #[test]
    fn temporal_blend_weight_matches_smoothing() {
        let mut out = Vec::new();
        temporal_blend(&[0, 0], &[200, 100], 0, &mut out);
        assert_eq!(out, vec![0, 0]);
        temporal_blend(&[0], &[100], 100, &mut out);
        assert_eq!(out, vec![85]);
    }

    #[test]
    fn premultiplied_bgra_scales_channels_by_alpha() {
        let mut z = [200u8, 100, 50, 0];
        premultiply_bgra(&mut z);
        assert_eq!(z, [0, 0, 0, 0]);
        let mut h = [200u8, 100, 50, 128];
        premultiply_bgra(&mut h);
        assert_eq!(h, [100, 50, 25, 128]);
    }

    #[test]
    fn model_file_round_trip_and_legacy_compat() {
        let dir = std::env::temp_dir().join(format!("voko-bgkey-v5-{}", std::process::id()));
        let path = dir.join("camera_background.ref");
        let mut m = model_of(&solid(10, 20, 30));
        m.sigma[5] = 2.5;
        save_model_to(&path, &m).unwrap();
        let loaded = load_model_from(&path).expect("load v2");
        assert_eq!(loaded.mean, m.mean);
        assert_eq!(loaded.sigma[5], 2.5);

        let mut legacy = Vec::new();
        legacy.extend_from_slice(b"VKBG");
        legacy.extend_from_slice(&(W as u32).to_le_bytes());
        legacy.extend_from_slice(&(H as u32).to_le_bytes());
        legacy.extend_from_slice(&solid(1, 2, 3));
        fs::write(&path, legacy).unwrap();
        let l = load_model_from(&path).expect("load legacy");
        assert_eq!(l.mean[0], 1);
        assert!(l.sigma.iter().all(|&s| s == 0.0));
        assert_eq!(load_reference_from(&path).map(|(w, h, _)| (w, h)), Some((W as u32, H as u32)));
        clear_reference_at(&path);
        assert!(load_model_from(&path).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn countdown_state_machine_counts_down_and_samples() {
        let mut c = CaptureCountdown::new();
        assert_eq!(c.start(5, 1_000), CaptureEvent::None);
        assert_eq!(c.phase(), CapturePhase::Countdown { remaining_secs: 5 });
        c.tick(2_500);
        assert_eq!(c.phase(), CapturePhase::Countdown { remaining_secs: 4 });
        c.tick(5_000);
        assert_eq!(c.phase(), CapturePhase::Countdown { remaining_secs: 1 });
        assert_eq!(c.tick(5_999), CaptureEvent::None);
        assert_eq!(c.tick(6_000), CaptureEvent::BeginSampling);
        assert_eq!(c.phase(), CapturePhase::Sampling);
        assert_eq!(c.tick(6_100), CaptureEvent::None);
        c.finish_sampling();
        assert_eq!(c.phase(), CapturePhase::Idle);
    }

    #[test]
    fn countdown_zero_delay_samples_immediately_and_cancel_aborts() {
        let mut c = CaptureCountdown::new();
        assert_eq!(c.start(0, 0), CaptureEvent::BeginSampling);
        assert_eq!(c.phase(), CapturePhase::Sampling);
        c.finish_sampling();
        c.start(5, 0);
        c.tick(1_000);
        c.cancel();
        assert_eq!(c.phase(), CapturePhase::Idle);
        assert_eq!(c.tick(10_000), CaptureEvent::None);
        assert_eq!(countdown_text(3), "Step out of view — capturing in 3s...");
    }

    #[test]
    fn keying_640x480_is_fast_enough_for_30fps() {
        let (w, h) = (640usize, 480usize);
        let mut bg = vec![0u8; w * h * 3];
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 3;
                bg[i] = (x % 251) as u8;
                bg[i + 1] = (y % 241) as u8;
                bg[i + 2] = ((x + y) % 233) as u8;
            }
        }
        let mut frame = bg.clone();
        for y in 80..470 {
            for x in 220..430 {
                let i = (y * w + x) * 3;
                frame[i..i + 3].copy_from_slice(&[40, 60, 190]);
            }
        }
        let model = BackgroundModel::from_mean(w as u32, h as u32, bg);
        let mut k = BackgroundKeyer::new();
        for _ in 0..3 {
            k.process(&frame, &model, w, h, 30, 50);
        }
        let iters = 20;
        let t0 = std::time::Instant::now();
        for _ in 0..iters {
            k.process(&frame, &model, w, h, 30, 50);
        }
        let ms = t0.elapsed().as_secs_f64() * 1000.0 / iters as f64;
        println!("keying 640x480: {ms:.2} ms/frame");
        // 30 fps is 33.3 ms/frame. RecKit's test/dev profile builds this crate at
        // opt-level=2 so `cargo test` measures the same class of code as release.
        // Unoptimized opt-level=0 builds keep a coarse sanity cap only.
        let limit = if cfg!(reckit_optimized) { 33.3 } else { 400.0 };
        assert!(ms < limit, "keying too slow: {ms:.2} ms/frame");
    }

    #[test]
    fn bg_key_resolution_mismatch_does_not_panic_and_stays_fast() {
        let model = BackgroundModel::from_mean(640, 480, vec![10u8; 640 * 480 * 3]);
        let frame = vec![20u8; 320 * 240 * 3];
        let mut k = BackgroundKeyer::new();
        let t0 = std::time::Instant::now();
        let alpha = k.process(&frame, &model, 320, 240, 30, 50);
        let ms = t0.elapsed().as_secs_f64() * 1000.0;
        assert_eq!(alpha.len(), 320 * 240);
        assert!(alpha.iter().all(|&a| a == 255));
        assert!(ms < 50.0, "mismatch path too slow: {ms:.2} ms");

        // Matching 320x240 keying remains real-time.
        let bg = vec![8u8; 320 * 240 * 3];
        let mut live = bg.clone();
        for px in live.chunks_exact_mut(3).take(2000) {
            px.copy_from_slice(&[40, 60, 190]);
        }
        let model_ok = BackgroundModel::from_mean(320, 240, bg);
        k.reset();
        for _ in 0..3 {
            k.process(&live, &model_ok, 320, 240, 30, 50);
        }
        let t1 = std::time::Instant::now();
        k.process(&live, &model_ok, 320, 240, 30, 50);
        let ms_ok = t1.elapsed().as_secs_f64() * 1000.0;
        let limit = if cfg!(reckit_optimized) { 33.3 } else { 400.0 };
        assert!(ms_ok < limit, "320x240 keying too slow: {ms_ok:.2} ms/frame");
    }
}

