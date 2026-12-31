//! Adaptive acoustic echo canceller for the MT8516 dual-microphone path.
//!
//! The previous Speex AEC was not able to cancel the wake acknowledgement /
//! TTS playback: its short utterance adaptation never converged and the old
//! playback reference timeline drifted with network jitter and ALSA queue
//! changes. This module implements a real linear echo canceller:
//!
//!   * a short FIR (12 ms) adapted with regularised NLMS per microphone,
//!   * bulk delay estimated from the first strong far-end frame and kept
//!     aligned by the playback reference timeline,
//!   * a correlation gate that freezes adaptation while the user is talking
//!     on top of the prompt (double-talk), so near-end speech is preserved,
//!   * a compact learned model persisted to /data/xiaozhi so the filter is
//!     already converged on the next wake-up / boot.
//!
//! The output is the linear residual `mic - echo_est`; the small residual
//! echo suppressor behind it only cleans up what is left in that residual.

use std::fs;
use std::io::Write;

pub const FILTER_LEN: usize = 192;
const REF_RING: usize = 4096;
const MAX_LAG: usize = 1200; // 75 ms @ 16 kHz
const DEFAULT_LAG: usize = 305; // 19 ms: measured speaker+acoustic path

const INIT_L: &[u8] = include_bytes!("aec_init_l.bin");
const INIT_R: &[u8] = include_bytes!("aec_init_r.bin");
const MODEL_MAGIC: &[u8; 4] = b"XAEC";
const MODEL_VERSION: u32 = 1;

pub struct AdaptiveEchoCanceller {
    weights: Vec<f32>,
    x_hist: Vec<f32>,
    ref_ring: Vec<f32>,
    ring_pos: usize,
    frame_start: u64,
    total_samples: u64,
    lag: usize,
    lag_locked: bool,
    pending_lag: Option<usize>,
    model_path: Option<String>,
    frame_count: u64,
    dirty: bool,
    w_norm: f32,
    last_corr: f32,
    last_erle_db: f32,
}

impl AdaptiveEchoCanceller {
    pub fn new(init: &[u8], model_path: Option<String>) -> Self {
        let mut weights = vec![0.0f32; FILTER_LEN];
        let n = (init.len() / 4).min(FILTER_LEN);
        for i in 0..n {
            weights[i] = f32::from_le_bytes([
                init[i * 4],
                init[i * 4 + 1],
                init[i * 4 + 2],
                init[i * 4 + 3],
            ]);
        }
        let mut lag = DEFAULT_LAG;
        if let Some(ref p) = model_path {
            if let Ok(bytes) = fs::read(p) {
                if bytes.len() >= 16 + FILTER_LEN * 4
                    && &bytes[0..4] == &MODEL_MAGIC[..]
                    && u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]])
                        == MODEL_VERSION
                    && u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize
                        == FILTER_LEN
                {
                    let saved_lag =
                        u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
                    if saved_lag <= MAX_LAG {
                        lag = saved_lag;
                        for i in 0..FILTER_LEN {
                            let o = 16 + i * 4;
                            weights[i] = f32::from_le_bytes([
                                bytes[o],
                                bytes[o + 1],
                                bytes[o + 2],
                                bytes[o + 3],
                            ]);
                        }
                        log::info!("[aec] 已加载自适应回声模型 {} lag={}ms", p, lag * 1000 / 16_000);
                    }
                }
            }
        }
        let mut this = Self {
            weights,
            x_hist: vec![0.0f32; FILTER_LEN],
            ref_ring: vec![0.0f32; REF_RING],
            ring_pos: 0,
            frame_start: 0,
            total_samples: 0,
            lag,
            lag_locked: false,
            pending_lag: None,
            model_path,
            frame_count: 0,
            dirty: false,
            w_norm: 0.0,
            last_corr: 0.0,
            last_erle_db: 0.0,
        };
        this.recompute_norm();
        this
    }

    pub fn new_left(model_path: Option<String>) -> Self {
        Self::new(INIT_L, model_path)
    }

    pub fn new_right(model_path: Option<String>) -> Self {
        Self::new(INIT_R, model_path)
    }

    pub fn lag_ms(&self) -> f32 {
        self.lag as f32 * 1000.0 / 16_000.0
    }

    pub fn lag_locked(&self) -> bool {
        self.lag_locked
    }

    pub fn weight_norm(&self) -> f32 {
        self.w_norm
    }

    pub fn last_corr(&self) -> f32 {
        self.last_corr
    }

    pub fn last_erle_db(&self) -> f32 {
        self.last_erle_db
    }

    fn recompute_norm(&mut self) {
        let mut s = 0.0f32;
        for &v in &self.weights {
            s += v * v;
        }
        self.w_norm = s.sqrt();
    }

    fn push_reference(&mut self, reference: &[i16]) {
        for &v in reference {
            self.ref_ring[self.ring_pos] = v as f32;
            self.ring_pos = (self.ring_pos + 1) % REF_RING;
        }
    }

    /// Copy reference samples on the absolute capture timeline into a
    /// contiguous history array: `out[j]` = ref[frame_start + j - history].
    fn history_snapshot(&self, history: usize, len: usize, out: &mut [f32]) {
        out.fill(0.0);
        let end = self.frame_start + len as u64;
        for j in 0..out.len() {
            let idx = self.frame_start as i64 - history as i64 + j as i64;
            if idx < 0 {
                continue;
            }
            let u = idx as u64;
            if u < end && (end - u) as usize <= REF_RING {
                let pos = (self.ring_pos + REF_RING - ((end - u) as usize % REF_RING)) % REF_RING;
                out[j] = self.ref_ring[pos];
            }
        }
    }

    fn estimate_lag(&self, mic: &[i16], snap: &[f32], history: usize) -> Option<(usize, f32)> {
        let n = mic.len();
        if n < 128 {
            return None;
        }
        let mut mm = 0.0f64;
        for &v in mic {
            let x = v as f64;
            mm += x * x;
        }
        if mm < 1e6 {
            return None;
        }
        let mut best_d = 0usize;
        let mut best_c = -2.0f64;
        // 2:1 抽取粗搜，再在全率上细化，降低 MT8516 上的一次性开销。
        let step = 2usize;
        let mut mm2 = 0.0f64;
        let mut i = 0usize;
        while i < n {
            let x = mic[i] as f64;
            mm2 += x * x;
            i += step;
        }
        for d in 0..=MAX_LAG {
            let mut dot = 0.0f64;
            let mut rr = 0.0f64;
            let mut i = 0usize;
            while i < n {
                let r = snap[history + i - d];
                let x = mic[i] as f64;
                dot += x * r as f64;
                rr += (r as f64) * (r as f64);
                i += step;
            }
            if rr < 1e3 || mm2 < 1e3 {
                continue;
            }
            let c = dot / (mm2 * rr).sqrt();
            if c > best_c {
                best_c = c;
                best_d = d;
            }
        }
        if best_c < 0.22 {
            return None;
        }
        // 全率细化 ±4 样本。
        let mut fine_best = best_d;
        let mut fine_c = -2.0f64;
        for d in best_d.saturating_sub(4)..=(best_d + 4).min(MAX_LAG) {
            let mut dot = 0.0f64;
            let mut rr = 0.0f64;
            for i in 0..n {
                let ri = history + i;
                let r = if ri >= d { snap[ri - d] } else { 0.0 };
                let x = mic[i] as f64;
                dot += x * r as f64;
                rr += (r as f64) * (r as f64);
            }
            if rr < 1e3 {
                continue;
            }
            let c = dot / (mm * rr).sqrt();
            if c > fine_c {
                fine_c = c;
                fine_best = d;
            }
        }
        if fine_c > 0.22 {
            Some((fine_best, fine_c as f32))
        } else {
            None
        }
    }

    /// Process one capture frame. `clean` receives linear AEC output and
    /// `echo_est` receives the predicted echo (both same length as `mic`).
    pub fn process(
        &mut self,
        mic: &[i16],
        reference: &[i16],
        clean: &mut [i16],
        echo_est: &mut [i16],
    ) {
        let n = mic.len().min(reference.len()).min(clean.len()).min(echo_est.len());
        if n == 0 {
            return;
        }
        self.frame_start = self.total_samples;
        // 当前帧参考样本写入 ring。
        self.push_reference(&reference[..n]);

        // 维护 1 秒/滑动历史快照（MAX_LAG + n）。
        let history = MAX_LAG.min(REF_RING - n - 1);
        let mut snap = vec![0.0f32; history + n];
        self.history_snapshot(history, n, &mut snap);

        // 计算参考能量
        let mut rr = 0.0f64;
        for &v in &reference[..n] {
            let x = v as f64;
            rr += x * x;
        }
        let ref_rms = (rr / n as f64).sqrt();
        let mut mm = 0.0f64;
        for &v in &mic[..n] {
            let x = v as f64;
            mm += x * x;
        }
        let mic_rms = (mm / n as f64).sqrt();

        if !self.lag_locked && ref_rms > 70.0 && mic_rms > 70.0 {
            if let Some((lag, corr)) = self.estimate_lag(&mic[..n], &snap, history) {
                self.lag = lag;
                match self.pending_lag {
                    Some(prev) if prev.abs_diff(lag) <= 16 => {
                        self.lag_locked = true;
                        self.pending_lag = None;
                        self.x_hist.fill(0.0);
                        log::info!(
                            "[aec] 锁定回声延迟 lag={}样本({:.1}ms) corr={:.3}",
                            lag,
                            lag as f32 * 1000.0 / 16_000.0,
                            corr
                        );
                    }
                    _ => {
                        self.pending_lag = Some(lag);
                        log::info!(
                            "[aec] 候选回声延迟 lag={}样本({:.1}ms) corr={:.3}，等待下一帧确认",
                            lag,
                            lag as f32 * 1000.0 / 16_000.0,
                            corr
                        );
                    }
                }
            }
        }

        // 对齐到当前 bulk lag 的参考帧。
        let mut aligned = vec![0.0f32; n];
        let lag_i = self.lag as i64;
        for i in 0..n {
            let idx = self.frame_start as i64 + i as i64 - lag_i;
            aligned[i] = if idx >= 0 {
                // ring 位置
                let u = idx as u64;
                let end = self.frame_start + n as u64;
                if u < end && (end - u) as usize <= REF_RING {
                    let pos = (self.ring_pos + REF_RING - ((end - u) as usize % REF_RING)) % REF_RING;
                    self.ref_ring[pos]
                } else {
                    0.0
                }
            } else {
                0.0
            };
        }

        // 帧级互相关：只在回声占优时更新，用户插话（双讲）时冻结滤波器。
        let mut dot_a = 0.0f64;
        let mut aa = 0.0f64;
        for i in 0..n {
            let a = aligned[i] as f64;
            dot_a += mic[i] as f64 * a;
            aa += a * a;
        }
        let corr = if mm > 1e5 && aa > 1e5 {
            dot_a / (mm * aa).sqrt()
        } else {
            0.0
        };
        self.last_corr = corr as f32;
        let adapt = ref_rms > 45.0 && mic_rms > 30.0 && (self.w_norm < 0.4 || corr > 0.10);
        let mu = if self.w_norm < 0.5 {
            0.30f64
        } else if corr > 0.35 {
            0.16f64
        } else {
            0.05f64
        };

        let mut echo_power = 0.0f64;
        let mut err_power = 0.0f64;
        for i in 0..n {
            // x_hist[0] 是最新样本。
            self.x_hist.copy_within(0..FILTER_LEN - 1, 1);
            self.x_hist[0] = aligned[i];
            let mut y = 0.0f64;
            let mut xx = 0.0f64;
            for k in 0..FILTER_LEN {
                let xv = self.x_hist[k] as f64;
                y += self.weights[k] as f64 * xv;
                xx += xv * xv;
            }
            let d = mic[i] as f64;
            let err = d - y;
            if adapt && xx > 1.0e6 {
                let step = mu * err / (xx + 1.0e7);
                for k in 0..FILTER_LEN {
                    let w = self.weights[k] as f64 * 0.99995 + step * self.x_hist[k] as f64;
                    self.weights[k] = w as f32;
                }
                self.dirty = true;
            }
            clean[i] = err.round().clamp(-32768.0, 32767.0) as i16;
            echo_est[i] = y.round().clamp(-32768.0, 32767.0) as i16;
            echo_power += y * y;
            err_power += err * err;
        }
        self.total_samples += n as u64;
        self.recompute_norm();
        if self.w_norm > 12.0 {
            let scale = 10.0 / self.w_norm;
            for w in self.weights.iter_mut() {
                *w *= scale;
            }
            self.recompute_norm();
        }
        self.last_erle_db = if err_power > 1.0 {
            (10.0 * (mic_rms * mic_rms * n as f64 / err_power).log10()) as f32
        } else {
            0.0
        };
        let _ = echo_power;
        self.frame_count += 1;
        if self.dirty && self.frame_count % 100 == 0 {
            self.save_model();
        }
    }

    pub fn save_if_dirty(&mut self) {
        if self.dirty {
            self.save_model();
        }
    }

    fn save_model(&mut self) {
        let Some(path) = self.model_path.clone() else {
            self.dirty = false;
            return;
        };
        let mut buf = Vec::with_capacity(16 + FILTER_LEN * 4);
        buf.extend_from_slice(MODEL_MAGIC);
        buf.extend_from_slice(&MODEL_VERSION.to_le_bytes());
        buf.extend_from_slice(&(FILTER_LEN as u32).to_le_bytes());
        buf.extend_from_slice(&(self.lag as u32).to_le_bytes());
        for &w in &self.weights {
            buf.extend_from_slice(&w.to_le_bytes());
        }
        // 先写临时文件再 rename，避免掉电留下半个模型。
        let tmp = format!("{}.tmp", path);
        if let Ok(mut f) = fs::File::create(&tmp) {
            if f.write_all(&buf).is_ok() {
                let _ = fs::rename(&tmp, path);
                self.dirty = false;
            }
        }
    }
}
