use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, Ordering, fence};
use std::sync::{Arc, mpsc};

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlanner};
use truce_core::Float;
use truce_core::cast::sample_count_usize;

use crate::shmem::SharedMemoryWriter;

// ---------------------------------------------------------------------------
// CQT parameters
// ---------------------------------------------------------------------------

pub const BINS_PER_OCTAVE: usize = 96;
pub const CQT_F_MIN: f32 = 27.5; // A0
pub const CQT_F_MAX: f32 = 20480.0;

pub const DB_FLOOR: f32 = -90.0;
pub const DB_CEIL: f32 = 0.0;
pub const FREQ_MIN: f32 = 20.0; // display range lower bound
pub const FREQ_MAX: f32 = 20_000.0;

const SMOOTH_UP: f32 = 0.9;
const SMOOTH_DOWN: f32 = 0.9;
/// Samples between CQT frames. A power of two, so the hop grid stays
/// consistent when the wrapping analysis clock overflows.
pub const HOP_SIZE: u64 = 2048;
/// Hop tags count hops modulo 2^24 (plus one, so 0 can mean "no
/// boundary"); every tag is then an integer an `f32` holds exactly.
const HOP_TAG_MASK: u64 = 0xFF_FFFF;

/// The hop tag for a sample whose aligned clock position is `pos`, or 0
/// when that sample does not close a hop.
#[allow(
    clippy::cast_possible_truncation,
    reason = "masked to 24 bits before the cast"
)]
pub fn hop_tag(pos: u64) -> u32 {
    if pos.is_multiple_of(HOP_SIZE) {
        ((pos / HOP_SIZE) & HOP_TAG_MASK) as u32 + 1
    } else {
        0
    }
}

/// A hop tag as a tap sample. Tags are at most 2^24, which `f32`
/// represents exactly.
#[allow(
    clippy::cast_precision_loss,
    reason = "hop tags are at most 2^24, exact in f32"
)]
pub fn hop_tag_to_sample(tag: u32) -> f32 {
    tag as f32
}

/// The hop tag a tap sample carries; the inverse of [`hop_tag_to_sample`].
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the sample is a non-negative integer of at most 2^24 written by hop_tag_to_sample"
)]
pub fn hop_tag_from_sample(sample: f32) -> u32 {
    if sample >= 1.0 { sample as u32 } else { 0 }
}
const KERNEL_SPARSITY_THRESHOLD: f32 = 0.001;

// ---------------------------------------------------------------------------
// Channel mode constants (matches ChannelMode enum order in lib.rs)
// ---------------------------------------------------------------------------

pub const MODE_SUM: u8 = 0;
pub const MODE_BOTH: u8 = 1;
pub const MODE_LEFT: u8 = 2;
pub const MODE_RIGHT: u8 = 3;
pub const MODE_DIFF: u8 = 4;

/// Compute center frequencies for all CQT bins.
///
/// `BINS_PER_OCTAVE * num_octaves` is bounded by the audible-range
/// configuration (≲ 1k bins), so the f32 ↔ usize round trip is exact.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_precision_loss,
    clippy::cast_sign_loss,
    reason = "CQT bin count is bounded by audible-range config; f32 / usize round-trip is exact"
)]
pub fn cqt_center_frequencies() -> Vec<f32> {
    let num_octaves = (CQT_F_MAX / CQT_F_MIN).log2();
    let num_bins = (BINS_PER_OCTAVE as f32 * num_octaves).ceil() as usize;
    (0..num_bins)
        .map(|k| CQT_F_MIN * 2.0_f32.powf(k as f32 / BINS_PER_OCTAVE as f32))
        .collect()
}

/// The constant Q factor for the configured bins-per-octave.
#[allow(
    clippy::cast_precision_loss,
    reason = "BINS_PER_OCTAVE is the small const 96; fits in f64 mantissa exactly"
)]
fn q_factor() -> f64 {
    1.0 / (2.0_f64.powf(1.0 / BINS_PER_OCTAVE as f64) - 1.0)
}

// ---------------------------------------------------------------------------
// SpectrumData — lock-free shared state between audio and GUI threads
// ---------------------------------------------------------------------------

pub struct SpectrumData {
    bins_a: Box<[AtomicU32]>,
    bins_b: Box<[AtomicU32]>,
    center_freqs: Box<[f32]>,
    sample_rate: AtomicU32,
    mode: AtomicU8,
    version: AtomicU32,
    has_remotes: AtomicBool,
    /// Hop tag of the frame in `bins_a`, so frames of the same hop can be
    /// paired across instances.
    frame: AtomicU32,
    /// Sequence lock over `bins_a` and `frame`: odd while a frame is being
    /// written, bumped twice per frame. A reader that sees the same even
    /// value before and after knows it read one whole frame. (The tag
    /// alone can't tell: a frame torn between two writes of the same tag,
    /// or of a tag that repeats after the clock re-phases, reads as whole.)
    seq: AtomicU32,
}

fn make_bins(n: usize) -> Box<[AtomicU32]> {
    (0..n)
        .map(|_| AtomicU32::new(DB_FLOOR.to_bits()))
        .collect::<Vec<_>>()
        .into_boxed_slice()
}

impl SpectrumData {
    pub fn new(center_freqs: Vec<f32>) -> Self {
        let n = center_freqs.len();
        Self {
            bins_a: make_bins(n),
            bins_b: make_bins(n),
            center_freqs: center_freqs.into_boxed_slice(),
            sample_rate: AtomicU32::new(44100.0_f32.to_bits()),
            mode: AtomicU8::new(MODE_SUM),
            version: AtomicU32::new(0),
            has_remotes: AtomicBool::new(false),
            frame: AtomicU32::new(0),
            seq: AtomicU32::new(0),
        }
    }

    /// Read `bins_a` together with the hop tag of the frame it holds.
    /// Returns 0 when the frame was written while being read (or nothing
    /// tagged has been written yet), so the bins can't be trusted to
    /// belong to a single hop.
    pub fn read_frame(&self, out: &mut [f32]) -> u32 {
        let before = self.seq.load(Ordering::Acquire);
        let tag = self.frame.load(Ordering::Relaxed);
        self.read_all(out);
        fence(Ordering::Acquire);
        let after = self.seq.load(Ordering::Relaxed);
        if before == after && before.is_multiple_of(2) {
            tag
        } else {
            0
        }
    }

    /// Mark the frame in `bins_a` as being rewritten. Pair with
    /// [`Self::end_frame`] around the bin writes; one writer (the worker).
    fn begin_frame(&self) {
        self.seq.fetch_add(1, Ordering::Relaxed);
        fence(Ordering::Release);
    }

    fn end_frame(&self, tag: u32) {
        self.frame.store(tag, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::Release);
    }

    /// The hop tag of the frame in `bins_a`.
    #[cfg(test)]
    pub fn frame(&self) -> u32 {
        self.frame.load(Ordering::Acquire)
    }

    /// Tag bins written by hand with `write_bin` as hop `tag`.
    #[cfg(test)]
    pub fn set_frame(&self, tag: u32) {
        self.begin_frame();
        self.end_frame(tag);
    }

    /// Write a whole frame of `db` tagged `tag`, as the worker does.
    #[cfg(test)]
    pub fn write_frame(&self, bins: &[f32], tag: u32) {
        self.begin_frame();
        for (q, &db) in bins.iter().enumerate() {
            self.write_bin(q, db);
        }
        self.end_frame(tag);
    }

    /// Start a frame and leave it half written, as a reader racing the
    /// worker would find it.
    #[cfg(test)]
    pub fn begin_frame_for_test(&self) {
        self.begin_frame();
    }

    #[cfg(test)]
    pub fn end_frame_for_test(&self, tag: u32) {
        self.end_frame(tag);
    }

    pub fn num_bins(&self) -> usize {
        self.center_freqs.len()
    }

    #[allow(dead_code)]
    pub fn center_freq(&self, bin: usize) -> f32 {
        self.center_freqs[bin]
    }

    pub fn center_freqs_slice(&self) -> &[f32] {
        &self.center_freqs
    }

    pub fn write_bin(&self, index: usize, db: f32) {
        self.bins_a[index].store(db.to_bits(), Ordering::Relaxed);
    }

    pub fn read_bin(&self, index: usize) -> f32 {
        f32::from_bits(self.bins_a[index].load(Ordering::Relaxed))
    }

    pub fn write_bin_b(&self, index: usize, db: f32) {
        self.bins_b[index].store(db.to_bits(), Ordering::Relaxed);
    }

    pub fn read_bin_b(&self, index: usize) -> f32 {
        f32::from_bits(self.bins_b[index].load(Ordering::Relaxed))
    }

    pub fn set_sample_rate(&self, sr: f32) {
        self.sample_rate.store(sr.to_bits(), Ordering::Relaxed);
    }

    pub fn sample_rate_bits(&self) -> u32 {
        self.sample_rate.load(Ordering::Relaxed)
    }

    pub fn read_bin_bits(&self, index: usize) -> u32 {
        self.bins_a[index].load(Ordering::Relaxed)
    }

    pub fn read_bin_b_bits(&self, index: usize) -> u32 {
        self.bins_b[index].load(Ordering::Relaxed)
    }

    pub fn read_all(&self, out: &mut [f32]) {
        for (i, v) in out.iter_mut().enumerate().take(self.num_bins()) {
            *v = self.read_bin(i);
        }
    }

    pub fn read_all_b(&self, out: &mut [f32]) {
        for (i, v) in out.iter_mut().enumerate().take(self.num_bins()) {
            *v = self.read_bin_b(i);
        }
    }

    pub fn set_mode(&self, mode: u8) {
        self.mode.store(mode, Ordering::Relaxed);
    }

    pub fn mode(&self) -> u8 {
        self.mode.load(Ordering::Relaxed)
    }

    pub fn is_both(&self) -> bool {
        self.mode() == MODE_BOTH
    }

    pub fn set_has_remotes(&self, v: bool) {
        self.has_remotes.store(v, Ordering::Relaxed);
    }

    pub fn has_remotes(&self) -> bool {
        self.has_remotes.load(Ordering::Relaxed)
    }

    pub fn version(&self) -> u32 {
        self.version.load(Ordering::Relaxed)
    }

    pub fn bump_version(&self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }

    /// Find the CQT bin nearest to a given frequency (O(1) for log-spaced bins).
    ///
    /// `k` is non-negative (we early-out when `freq <= CQT_F_MIN`) and
    /// bounded by `num_bins`, so the round/cast pair is lossless.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "k is in [0, num_bins) by the early-return guard"
    )]
    pub fn nearest_bin(&self, freq: f32) -> usize {
        if freq <= CQT_F_MIN {
            return 0;
        }
        let k = BINS_PER_OCTAVE as f32 * (freq / CQT_F_MIN).log2();
        (k.round() as usize).min(self.num_bins().saturating_sub(1))
    }
}

// ---------------------------------------------------------------------------
// Sparse CQT kernel (frequency-domain, conjugated)
// ---------------------------------------------------------------------------

struct SparseKernel {
    entries: Vec<(usize, Complex<f32>)>,
}

/// Pre-compute sparse frequency-domain kernels for all CQT bins.
///
/// Uses the Brown-Puckette method: each time-domain kernel is a Hann-windowed
/// complex exponential at the bin's center frequency, FFT'd and sparsified.
/// At runtime a single signal FFT + sparse dot products yields all CQT bins.
///
/// `n` and `window_len` are both bounded by `fft_size` (≤ 2²⁰), well
/// within `f64`'s 52-bit mantissa, so the int → float casts inside
/// the inner loop are exact.
#[allow(
    clippy::cast_precision_loss,
    reason = "kernel time index n stays within the FFT window length"
)]
/// `None` when `cancel` was set part-way: the core that asked for these
/// kernels is being dropped and only waits for this thread to finish.
fn generate_kernels(
    center_freqs: &[f32],
    sample_rate: f64,
    fft_size: usize,
    fft: &Arc<dyn Fft<f32>>,
    cancel: &AtomicBool,
) -> Option<Vec<SparseKernel>> {
    let q = q_factor();
    let pi2 = 2.0 * std::f64::consts::PI;
    let scratch_len = fft.get_inplace_scratch_len();
    let mut scratch = vec![Complex::new(0.0f32, 0.0); scratch_len];

    center_freqs
        .iter()
        .map(|&freq| {
            if cancel.load(Ordering::Relaxed) {
                return None;
            }
            let window_len = sample_count_usize(q * sample_rate / f64::from(freq)).min(fft_size);
            let inv_n = 1.0 / window_len as f64;

            // Time-domain kernel, right-aligned so it analyses the most recent
            // window_len samples in the signal buffer (newest samples are at the end).
            let mut kernel = vec![Complex::new(0.0f32, 0.0); fft_size];
            let offset = fft_size - window_len;
            for n in 0..window_len {
                let hann = 0.5 * (1.0 - (pi2 * n as f64 * inv_n).cos());
                let phase = -pi2 * f64::from(freq) * n as f64 / sample_rate;
                kernel[offset + n] = Complex::new(
                    f32::from_f64(hann * phase.cos() * inv_n),
                    f32::from_f64(hann * phase.sin() * inv_n),
                );
            }

            fft.process_with_scratch(&mut kernel, &mut scratch);

            let max_mag = kernel.iter().map(|c| c.norm()).fold(0.0f32, f32::max);
            let threshold = max_mag * KERNEL_SPARSITY_THRESHOLD;

            let entries: Vec<(usize, Complex<f32>)> = kernel
                .iter()
                .enumerate()
                .filter(|(_, c)| c.norm() > threshold)
                .map(|(k, c)| (k, c.conj()))
                .collect();

            Some(SparseKernel { entries })
        })
        .collect()
}

/// Apply sparse CQT dot products to an already-FFT'd signal buffer.
#[allow(
    clippy::cast_precision_loss,
    reason = "fft_size is bounded by audible sample-rate / CQT_F_MIN; well within f32 precision"
)]
fn apply_cqt(
    signal: &[Complex<f32>],
    kernels: &[SparseKernel],
    smoothed: &mut [f32],
    fft_size: usize,
) {
    for (q, kernel) in kernels.iter().enumerate() {
        let mut sum = Complex::new(0.0f32, 0.0);
        for &(k, coeff) in &kernel.entries {
            sum += signal[k] * coeff;
        }
        let magnitude = sum.norm() / fft_size as f32;
        let db = (20.0 * magnitude.max(1e-10).log10()).clamp(DB_FLOOR, DB_CEIL);

        let alpha = if db > smoothed[q] {
            SMOOTH_UP
        } else {
            SMOOTH_DOWN
        };
        smoothed[q] += alpha * (db - smoothed[q]);
    }
}

// ---------------------------------------------------------------------------
// AnalyzerCore — CQT processor running on the audio thread
// ---------------------------------------------------------------------------

struct KernelData {
    kernels: Vec<SparseKernel>,
    fft: Arc<dyn Fft<f32>>,
}

pub struct AnalyzerCore {
    spectrum: Arc<SpectrumData>,

    fft_size: usize,
    fft: Option<Arc<dyn Fft<f32>>>,
    kernels: Vec<SparseKernel>,
    kernel_rx: Option<mpsc::Receiver<KernelData>>,
    /// Kernel-generation threads not yet known to have finished. They run
    /// the plug-in's code, so dropping the core joins them: one still
    /// running after the host unloads the plug-in crashes the host.
    kernel_threads: Vec<std::thread::JoinHandle<()>>,
    /// Tells running kernel-generation threads to stop early, so the join
    /// on drop doesn't wait out a whole generation.
    kernel_cancel: Arc<AtomicBool>,
    signal_buf: Vec<Complex<f32>>,
    ring_left: Vec<f32>,
    ring_right: Vec<f32>,
    ring_pos: usize,
    /// Samples pushed since the ring was last cleared, up to `HOP_SIZE`.
    /// Hops are skipped until a whole hop of fresh audio is in, so the
    /// first frame after a reset isn't a window of mostly cleared ring
    /// (which dragged the smoothed display down for a frame).
    since_reset: u64,
    smoothed_a: Vec<f32>,
    smoothed_b: Vec<f32>,
    shmem_writer: Option<SharedMemoryWriter>,
}

impl AnalyzerCore {
    pub fn new(spectrum: Arc<SpectrumData>) -> Self {
        let num_bins = spectrum.num_bins();
        Self {
            spectrum,
            fft_size: 0,
            fft: None,
            kernels: Vec::new(),
            kernel_rx: None,
            kernel_threads: Vec::new(),
            kernel_cancel: Arc::new(AtomicBool::new(false)),
            signal_buf: Vec::new(),
            ring_left: Vec::new(),
            ring_right: Vec::new(),
            ring_pos: 0,
            since_reset: 0,
            smoothed_a: vec![DB_FLOOR; num_bins],
            smoothed_b: vec![DB_FLOOR; num_bins],
            shmem_writer: None,
        }
    }

    pub fn set_shmem_writer(&mut self, writer: SharedMemoryWriter) {
        self.shmem_writer = Some(writer);
    }

    pub fn reset(&mut self, sample_rate: f64) {
        self.spectrum.set_sample_rate(f32::from_f64(sample_rate));

        let q = q_factor();
        let max_window = sample_count_usize(q * sample_rate / f64::from(CQT_F_MIN));
        let new_fft_size = max_window.next_power_of_two();

        if new_fft_size == self.fft_size {
            // Same sample rate — keep existing kernels and smoothed state.
            // Only clear ring buffers (stale audio). Smoothed arrays retain
            // their values so the display doesn't flash on transport resets
            // (AU hosts call reset() on play/stop/seek).
            self.ring_left.fill(0.0);
            self.ring_right.fill(0.0);
        } else {
            // Sample rate changed — reallocate buffers, generate kernels on
            // a background thread so neither init nor audio thread blocks.
            self.fft_size = new_fft_size;
            self.signal_buf = vec![Complex::new(0.0, 0.0); self.fft_size];
            self.ring_left = vec![0.0; self.fft_size];
            self.ring_right = vec![0.0; self.fft_size];
            self.fft = None;
            self.kernels.clear();

            let (tx, rx) = mpsc::channel();
            self.kernel_rx = Some(rx);
            let spectrum = self.spectrum.clone();
            let fft_size = self.fft_size;
            let cancel = Arc::clone(&self.kernel_cancel);
            self.kernel_threads.retain(|t| !t.is_finished());
            self.kernel_threads.push(std::thread::spawn(move || {
                let mut planner = FftPlanner::new();
                let fft = planner.plan_fft_forward(fft_size);
                if let Some(kernels) =
                    generate_kernels(&spectrum.center_freqs, sample_rate, fft_size, &fft, &cancel)
                {
                    let _ = tx.send(KernelData { kernels, fft });
                }
            }));
            self.smoothed_a.fill(DB_FLOOR);
            self.smoothed_b.fill(DB_FLOOR);
        }

        self.ring_pos = 0;
        self.since_reset = 0;
    }

    /// Block until background kernel generation completes (for tests).
    #[allow(dead_code)]
    pub fn wait_for_kernels(&mut self) {
        if let Some(rx) = self.kernel_rx.take()
            && let Ok(data) = rx.recv()
        {
            self.kernels = data.kernels;
            self.fft = Some(data.fft);
        }
    }

    /// Push one stereo frame. `hop` is the hop tag the audio thread
    /// attached to this frame: non-zero when it closes a hop, which runs a
    /// CQT over the window ending here. The audio thread places the
    /// boundaries on its (possibly source-aligned) clock, so instances
    /// analysing the same signal analyse the same windows.
    pub fn process_frame(&mut self, left: f32, right: f32, hop: u32) {
        if self.fft_size == 0 {
            return;
        }

        self.ring_left[self.ring_pos] = left;
        self.ring_right[self.ring_pos] = right;
        self.ring_pos = (self.ring_pos + 1) % self.fft_size;
        self.since_reset = (self.since_reset + 1).min(HOP_SIZE);

        if hop != 0 && self.since_reset >= HOP_SIZE {
            self.run_cqt(hop);
        }
    }

    fn run_cqt(&mut self, hop: u32) {
        // Pick up kernels from background thread if ready
        if let Some(rx) = &self.kernel_rx {
            match rx.try_recv() {
                Ok(data) => {
                    self.kernels = data.kernels;
                    self.fft = Some(data.fft);
                    self.kernel_rx = None;
                }
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.kernel_rx = None;
                    return;
                }
            }
        }

        let fft = match &self.fft {
            Some(f) => f.clone(),
            None => return,
        };
        let mode = self.spectrum.mode();

        // Fill signal_buf with the primary derived signal
        for i in 0..self.fft_size {
            let idx = (self.ring_pos + i) % self.fft_size;
            let sample = match mode {
                MODE_RIGHT => self.ring_right[idx],
                MODE_SUM => f32::midpoint(self.ring_left[idx], self.ring_right[idx]),
                MODE_DIFF => (self.ring_left[idx] - self.ring_right[idx]) * 0.5,
                _ => self.ring_left[idx], // Left, Both (primary = L)
            };
            self.signal_buf[i] = Complex::new(sample, 0.0);
        }
        fft.process(&mut self.signal_buf);
        apply_cqt(
            &self.signal_buf,
            &self.kernels,
            &mut self.smoothed_a,
            self.fft_size,
        );
        self.spectrum.begin_frame();
        for (q, &db) in self.smoothed_a.iter().enumerate() {
            self.spectrum.write_bin(q, db);
        }
        self.spectrum.end_frame(hop);

        // Both mode: also analyse the right channel
        if mode == MODE_BOTH {
            for i in 0..self.fft_size {
                let idx = (self.ring_pos + i) % self.fft_size;
                self.signal_buf[i] = Complex::new(self.ring_right[idx], 0.0);
            }
            fft.process(&mut self.signal_buf);
            apply_cqt(
                &self.signal_buf,
                &self.kernels,
                &mut self.smoothed_b,
                self.fft_size,
            );
            for (q, &db) in self.smoothed_b.iter().enumerate() {
                self.spectrum.write_bin_b(q, db);
            }
        }

        self.spectrum.bump_version();

        if let Some(ref writer) = self.shmem_writer {
            writer.update(&self.spectrum);
        }
    }
}

impl Drop for AnalyzerCore {
    fn drop(&mut self) {
        self.kernel_cancel.store(true, Ordering::Relaxed);
        for t in self.kernel_threads.drain(..) {
            let _ = t.join();
        }
    }
}

// ---------------------------------------------------------------------------
// Coordinate mapping helpers
// ---------------------------------------------------------------------------

pub fn freq_to_x(freq: f32, left: f32, width: f32) -> f32 {
    let log_min = FREQ_MIN.ln();
    let log_max = FREQ_MAX.ln();
    let t = (freq.ln() - log_min) / (log_max - log_min);
    left + t * width
}

pub fn db_to_y(db: f32, top: f32, height: f32) -> f32 {
    let t = (db - DB_FLOOR) / (DB_CEIL - DB_FLOOR);
    top + height * (1.0 - t)
}

pub fn x_to_freq(x: f32, left: f32, width: f32) -> f32 {
    let log_min = FREQ_MIN.ln();
    let log_max = FREQ_MAX.ln();
    let t = (x - left) / width;
    (log_min + t * (log_max - log_min)).exp()
}

pub const FREQ_GRID: &[f32] = &[
    50.0, 100.0, 200.0, 500.0, 1000.0, 2000.0, 5000.0, 10000.0, 20000.0,
];

pub const DB_GRID: &[f32] = &[0.0, -12.0, -24.0, -36.0, -48.0, -60.0, -72.0, -84.0];

/// Display label for a grid frequency. Inputs come from `FREQ_GRID`,
/// which is a fixed positive-finite ladder, so the f32 → u32 truncation
/// is intentional and never lossy.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "FREQ_GRID values are positive integers below u32::MAX"
)]
pub fn format_freq(freq: f32) -> String {
    if freq >= 1000.0 {
        format!("{}k", (freq / 1000.0) as u32)
    } else {
        format!("{}", freq as u32)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicBool;

    use super::*;

    #[test]
    fn a_frame_torn_between_two_writes_of_the_same_hop_is_not_read_as_whole() {
        // The worker rewrites frames all tagged the same hop (a tag can
        // repeat: a looping transport, a re-phased clock); the reader must
        // still never take a mix of two frames for one.
        let spectrum = Arc::new(SpectrumData::new(cqt_center_frequencies()));
        let n = spectrum.num_bins();
        let done = Arc::new(AtomicBool::new(false));
        let writer = {
            let (spectrum, done) = (spectrum.clone(), done.clone());
            std::thread::spawn(move || {
                let (ones, twos) = (vec![1.0; n], vec![2.0; n]);
                for k in 0..20_000u32 {
                    spectrum.write_frame(if k % 2 == 0 { &ones } else { &twos }, 5);
                    // Gaps of varying length, so reads land both inside
                    // a write and between two.
                    for _ in 0..(k.wrapping_mul(2_654_435_761) >> 22) {
                        std::hint::spin_loop();
                    }
                }
                done.store(true, Ordering::Release);
            })
        };
        let mut out = vec![0.0; n];
        let (mut whole, mut torn) = (0u64, 0u64);
        while !done.load(Ordering::Acquire) {
            if spectrum.read_frame(&mut out) == 0 {
                torn += 1;
                continue;
            }
            whole += 1;
            assert!(
                out.iter().all(|v| v.to_bits() == out[0].to_bits()),
                "a torn frame read as whole after {whole} reads"
            );
        }
        writer.join().unwrap();
        assert!(whole > 0, "no whole frame read ({torn} torn)");
    }

    #[test]
    fn kernel_generation_stops_when_cancelled() {
        let freqs = cqt_center_frequencies();
        let fft = FftPlanner::new().plan_fft_forward(1 << 12);
        assert!(
            generate_kernels(&freqs, 48_000.0, 1 << 12, &fft, &AtomicBool::new(true)).is_none()
        );
        let kernels = generate_kernels(&freqs, 48_000.0, 1 << 12, &fft, &AtomicBool::new(false));
        assert_eq!(kernels.map(|k| k.len()), Some(freqs.len()));
    }

    #[test]
    fn dropping_a_core_waits_for_its_kernel_thread() {
        let mut core = AnalyzerCore::new(Arc::new(SpectrumData::new(cqt_center_frequencies())));
        core.reset(48_000.0);
        let cancel = Arc::clone(&core.kernel_cancel);
        assert_eq!(core.kernel_threads.len(), 1);
        drop(core);
        // The drop asked the thread to stop and joined it: nothing of the
        // core's runs after it is gone.
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(
            Arc::strong_count(&cancel),
            1,
            "the kernel thread still holds its cancel flag"
        );
    }

    #[test]
    fn a_frame_being_written_reads_as_torn() {
        let spectrum = SpectrumData::new(cqt_center_frequencies());
        let mut out = vec![0.0; spectrum.num_bins()];
        spectrum.write_frame(&vec![-20.0; spectrum.num_bins()], 9);
        assert_eq!(spectrum.read_frame(&mut out), 9);
        spectrum.begin_frame_for_test();
        assert_eq!(spectrum.read_frame(&mut out), 0);
        spectrum.end_frame_for_test(10);
        assert_eq!(spectrum.read_frame(&mut out), 10);
    }

    #[test]
    fn the_first_hop_after_a_reset_waits_for_a_whole_hop_of_audio() {
        // A hop the clock closes just after a reset would analyse a window
        // of mostly cleared ring and drag the display down for a frame.
        let spectrum = Arc::new(SpectrumData::new(cqt_center_frequencies()));
        let mut core = AnalyzerCore::new(spectrum.clone());
        // A low rate keeps the FFT, and kernel generation, small.
        core.reset(4_000.0);
        core.wait_for_kernels();
        let tone = |i: u64| if i % 64 < 32 { 0.5 } else { -0.5 };
        for i in 0..4 * HOP_SIZE {
            core.process_frame(tone(i), tone(i), hop_tag(i + 1));
        }
        let before = spectrum.version();
        assert!(before > 0, "no frames before the reset");

        core.reset(4_000.0);
        // The clock's grid doesn't move on a reset: its next hop closes
        // a few samples in.
        let mut first = None;
        for i in 0..2 * HOP_SIZE {
            let at = i + 3 * HOP_SIZE + HOP_SIZE - 5;
            core.process_frame(tone(i), tone(i), hop_tag(at + 1));
            if first.is_none() && spectrum.version() != before {
                first = Some(i + 1);
            }
        }
        let first = first.expect("no frame after the reset");
        assert!(first >= HOP_SIZE, "a frame {first} samples after the reset");
    }
}
