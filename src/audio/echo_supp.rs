//! Reference-driven residual echo suppressor used after the linear (Speex) AEC.
//!
//! The MT8516 enclosure has a strong, slightly time-varying and non-linear
//! loudspeaker→microphone path (measured linear cancellation is only ~7 dB even
//! with an oracle FIR). This stage performs a short-time spectral subtraction
//! keyed by the playback reference: when the reference is active, bins whose
//! microphone magnitude is dominated by the echo estimate are attenuated; when
//! the reference is silent the gain is 1 and the microphone signal passes
//! unchanged. It is not an upload gate — audio keeps streaming to the cloud.

const N: usize = 512;
const HOP: usize = 256;
const BINS: usize = N / 2 + 1;

pub struct SpectralEchoSuppressor {
    win: Vec<f32>,
    mic_buf: Vec<f32>,
    ref_buf: Vec<f32>,
    ola: Vec<f32>,
    hist: Vec<f32>,
    bitrev: Vec<usize>,
    cos_tab: Vec<f32>,
    sin_tab: Vec<f32>,
    mic_re: Vec<f32>,
    mic_im: Vec<f32>,
    ref_re: Vec<f32>,
    ref_im: Vec<f32>,
    gains: Vec<f32>,
}

impl SpectralEchoSuppressor {
    pub fn new() -> Self {
        let mut win = vec![0.0f32; N];
        for n in 0..N {
            let phase = 2.0 * std::f32::consts::PI * n as f32 / N as f32;
            win[n] = (0.5 - 0.5 * phase.cos()).max(0.0).sqrt();
        }
        let mut bitrev = vec![0usize; N];
        let bits = N.trailing_zeros();
        for i in 0..N {
            let mut x = i;
            let mut r = 0usize;
            for _ in 0..bits {
                r = (r << 1) | (x & 1);
                x >>= 1;
            }
            bitrev[i] = r;
        }
        let mut cos_tab = vec![0.0f32; N / 2];
        let mut sin_tab = vec![0.0f32; N / 2];
        for k in 0..N / 2 {
            let a = 2.0 * std::f32::consts::PI * k as f32 / N as f32;
            cos_tab[k] = a.cos();
            sin_tab[k] = a.sin();
        }
        Self {
            win,
            mic_buf: vec![0.0; N],
            ref_buf: vec![0.0; N],
            ola: vec![0.0; N],
            hist: vec![0.0; BINS],
            bitrev,
            cos_tab,
            sin_tab,
            mic_re: vec![0.0; N],
            mic_im: vec![0.0; N],
            ref_re: vec![0.0; N],
            ref_im: vec![0.0; N],
            gains: vec![0.0; BINS],
        }
    }

    fn fft(re: &mut [f32], im: &mut [f32], inverse: bool, bitrev: &[usize], cos_tab: &[f32], sin_tab: &[f32]) {
        for i in 0..N {
            let j = bitrev[i];
            if i < j {
                re.swap(i, j);
                im.swap(i, j);
            }
        }
        let mut len = 2usize;
        while len <= N {
            let half = len / 2;
            let step = N / len;
            for start in (0..N).step_by(len) {
                for k in 0..half {
                    let idx = k * step;
                    let wr = cos_tab[idx];
                    let wi = if inverse { sin_tab[idx] } else { -sin_tab[idx] };
                    let a = start + k;
                    let b = a + half;
                    let tr = re[b] * wr - im[b] * wi;
                    let ti = re[b] * wi + im[b] * wr;
                    let ur = re[a];
                    let ui = im[a];
                    re[a] = ur + tr;
                    im[a] = ui + ti;
                    re[b] = ur - tr;
                    im[b] = ui - ti;
                }
            }
            len <<= 1;
        }
        if inverse {
            let scale = 1.0 / N as f32;
            for i in 0..N {
                re[i] *= scale;
                im[i] *= scale;
            }
        }
    }

    fn process_hop(&mut self, mic_hop: &[i16], ref_hop: &[i16], out: &mut [i16]) {
        // Slide rolling input buffers left by HOP and append the new hop.
        self.mic_buf.copy_within(HOP..N, 0);
        self.ref_buf.copy_within(HOP..N, 0);
        for i in 0..HOP {
            self.mic_buf[N - HOP + i] = mic_hop.get(i).copied().unwrap_or(0) as f32;
            self.ref_buf[N - HOP + i] = ref_hop.get(i).copied().unwrap_or(0) as f32;
        }
        for i in 0..N {
            self.mic_re[i] = self.mic_buf[i] * self.win[i];
            self.mic_im[i] = 0.0;
            self.ref_re[i] = self.ref_buf[i] * self.win[i];
            self.ref_im[i] = 0.0;
        }
        Self::fft(&mut self.mic_re, &mut self.mic_im, false, &self.bitrev, &self.cos_tab, &self.sin_tab);
        Self::fft(&mut self.ref_re, &mut self.ref_im, false, &self.bitrev, &self.cos_tab, &self.sin_tab);

        // 实测设备上 10 倍余量仍会漏出约 200 RMS 的提示音片段，云端能识别成“我现/我在”。
        // 播放参考激活期间提高到 30 倍余量、-60dB 下限，把残余压到环境底噪附近；
        // 参考静默时增益仍为 1，用户紧接着说的话不受影响。
        const ECHO_MARGIN: f32 = 30.0;
        const HIST_DECAY: f32 = 0.9;
        const GAIN_FLOOR: f32 = 0.001;
        for k in 0..BINS {
            let rr = self.ref_re[k];
            let ri = self.ref_im[k];
            let rm = (rr * rr + ri * ri).sqrt();
            self.hist[k] = (self.hist[k] * HIST_DECAY).max(rm);
            let mr = self.mic_re[k];
            let mi = self.mic_im[k];
            let mag = (mr * mr + mi * mi).sqrt();
            let g = ((mag - ECHO_MARGIN * self.hist[k]) / (mag + 1.0)).clamp(GAIN_FLOOR, 1.0);
            self.gains[k] = g;
            self.mic_re[k] = mr * g;
            self.mic_im[k] = mi * g;
            if k > 0 && k < N / 2 {
                let c = N - k;
                let g2 = g;
                self.mic_re[c] *= g2;
                self.mic_im[c] *= g2;
            }
        }
        Self::fft(&mut self.mic_re, &mut self.mic_im, true, &self.bitrev, &self.cos_tab, &self.sin_tab);
        for i in 0..N {
            self.ola[i] += self.mic_re[i] * self.win[i];
        }
        let n_out = out.len().min(HOP);
        for i in 0..n_out {
            out[i] = self.ola[i].clamp(-32768.0, 32767.0) as i16;
        }
        self.ola.copy_within(HOP..N, 0);
        self.ola[N - HOP..].fill(0.0);
    }

    /// Process one capture frame (length = OUT_FRAMES, multiple of HOP).
    pub fn process(&mut self, mic: &[i16], reference: &[i16], out: &mut [i16]) {
        debug_assert_eq!(mic.len(), out.len());
        let mut off = 0usize;
        while off < mic.len() {
            let end = (off + HOP).min(mic.len());
            let mh = &mic[off..end];
            let rh = &reference[off..end];
            self.process_hop(mh, rh, &mut out[off..end]);
            off += HOP;
        }
    }
}
