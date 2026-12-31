//! Residual echo suppressor after the linear adaptive AEC.
//!
//! Input is the linear residual `mic - echo_est` and the predicted linear echo
//! `echo_est` itself.  It only subtracts a small fraction of the *predicted
//! echo spectrum* from the residual, so a real near-end voice (which adds
//! energy on top of the echo) passes through while the small linear residual
//! is removed.  It is not a gate: audio always keeps streaming to the cloud.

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
    /// 残余/预测回声的能量比对应的谱减系数；仅在回声占优（无近端人声）时缓慢更新。
    echo_margin: f32,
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
            echo_margin: 0.25,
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

        // 谱减系数随线性 AEC 的实际残余比自适应；双讲时冻结，避免压掉用户人声。
        const HIST_DECAY: f32 = 0.75;
        const GAIN_FLOOR: f32 = 0.02;
        let echo_margin = self.echo_margin;
        for k in 0..BINS {
            let rr = self.ref_re[k];
            let ri = self.ref_im[k];
            let rm = (rr * rr + ri * ri).sqrt();
            self.hist[k] = (self.hist[k] * HIST_DECAY).max(rm);
            let mr = self.mic_re[k];
            let mi = self.mic_im[k];
            let mag = (mr * mr + mi * mi).sqrt();
            let g = ((mag - echo_margin * self.hist[k]) / (mag + 1.0)).clamp(GAIN_FLOOR, 1.0);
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
    /// `mic` 是线性 AEC 输出（残余+近端人声），`reference` 是线性 AEC 预测的回声。
    pub fn process(&mut self, mic: &[i16], reference: &[i16], out: &mut [i16]) {
        debug_assert_eq!(mic.len(), out.len());
        // 根据当前帧残余/回声能量比缓慢校准谱减系数；若残余已经超过回声的 45%，
        // 说明有近端人声或双讲，保持原有系数，不增强对用户的压制。
        let mut e_clean = 0.0f64;
        let mut e_echo = 0.0f64;
        for i in 0..mic.len().min(reference.len()) {
            let c = mic[i] as f64;
            let e = reference[i] as f64;
            e_clean += c * c;
            e_echo += e * e;
        }
        if e_echo > 1.0e6 {
            let echo_rms = (e_echo / mic.len() as f64).sqrt();
            let clean_rms = (e_clean / mic.len() as f64).sqrt();
            if echo_rms > 100.0 && clean_rms < echo_rms * 0.45 {
                let ratio = clean_rms / echo_rms;
                let target = (ratio * 1.3).clamp(0.08, 0.42);
                self.echo_margin += (target as f32 - self.echo_margin) * 0.08;
                self.echo_margin = self.echo_margin.clamp(0.08, 0.42);
            }
        }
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
