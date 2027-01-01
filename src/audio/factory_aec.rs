//! Runtime bridge to the factory AISpeech AEC engine (`libaiengine.so`).
//!
//! The factory engine expects 16 kHz interleaved 4-channel PCM:
//!   `[mic_l, mic_r, unused, playback_ref]`
//! with `framesize = 256`, `micNum = 2`, `refNum = 1`.
//! After feeding and running one chunk, the two noise/echo-suppressed mic
//! channels are pulled with `aec_api_pop_ifft(state, out_ptr, ch)`.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::io::Write;

use anyhow::{bail, Result};

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *mut c_char;
}

const RTLD_NOW: c_int = 2;

const LIB_PATHS: &[&str] = &[
    "/data/xiaozhi/lib/libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so",
    "/usr/lib/libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so",
    "libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so",
];

/// 与设备上验证通过的 `/tmp/aec_v3.bin` 完全一致（MD5 8331de0e...）：
/// `param = { frameSize = 256; TAPS = 4; };`
/// `input = { wavChan = 4; micNum = 2; refNum = 1; fs = 16000; };`
const AEC_CONFIG_BIN: &[u8] = include_bytes!("aec_factory_cfg.bin");
/// 开机预热样本：本机真实播放回声（mic_l, mic_r, ref，16 kHz S16LE，0.4 秒）。
/// 原厂 AEC 冷启动需要约 150ms 才能收敛，首次唤醒提示音开头会漏出回声；
/// 启动时先喂入这段实测回声对，让自适应滤波器在第一次播放前就收敛。
const AEC_WARMUP_PCM: &[u8] = include_bytes!("aec_warmup.pcm");
const CFG_TMP_PATH: &str = "/tmp/xiaozhi_aec_factory.bin";
const CFG_DATA_PATH: &str = "/data/xiaozhi/aec_factory_cfg.bin";

type AecApiNew = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type AecApiIntGetter = unsafe extern "C" fn(*mut c_void) -> i16;
type AecApiFeedPcm = unsafe extern "C" fn(*mut c_void, *const i16, c_int) -> c_int;
type AecApiRun = unsafe extern "C" fn(*mut c_void) -> c_int;
type AecApiPopIfft = unsafe extern "C" fn(*mut c_void, *mut i16, c_int);
type AecApiDelete = unsafe extern "C" fn(*mut c_void);

struct Lib {
    _handle: *mut c_void,
    new: AecApiNew,
    framesize: AecApiIntGetter,
    wav_chan: AecApiIntGetter,
    mic_num: AecApiIntGetter,
    feed_pcm: AecApiFeedPcm,
    run: AecApiRun,
    pop_ifft: AecApiPopIfft,
    delete: AecApiDelete,
}

unsafe fn sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T> {
    let cname = CString::new(name)?;
    let p = unsafe { dlsym(handle, cname.as_ptr()) };
    if p.is_null() {
        let err = unsafe {
            let e = dlerror();
            if e.is_null() {
                "symbol not found".to_string()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        };
        bail!("dlsym({name}) 失败: {err}");
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

impl Lib {
    fn load() -> Result<(Self, String)> {
        let mut errors = Vec::new();
        for path in LIB_PATHS {
            let cpath = CString::new(*path)?;
            let handle = unsafe { dlopen(cpath.as_ptr(), RTLD_NOW) };
            if handle.is_null() {
                let err = unsafe {
                    let e = dlerror();
                    if e.is_null() {
                        "dlopen failed".to_string()
                    } else {
                        CStr::from_ptr(e).to_string_lossy().into_owned()
                    }
                };
                errors.push(format!("{path}: {err}"));
                continue;
            }
            let lib = unsafe {
                Ok::<Self, anyhow::Error>(Self {
                    _handle: handle,
                    new: sym(handle, "aec_api_new")?,
                    framesize: sym(handle, "aec_api_framesize")?,
                    wav_chan: sym(handle, "aec_api_wavChan")?,
                    mic_num: sym(handle, "aec_api_mic_num")?,
                    feed_pcm: sym(handle, "aec_api_feed_pcm")?,
                    run: sym(handle, "aec_api_run")?,
                    pop_ifft: sym(handle, "aec_api_pop_ifft")?,
                    delete: sym(handle, "aec_api_delete")?,
                })
            };
            match lib {
                Ok(lib) => return Ok((lib, (*path).to_string())),
                Err(e) => errors.push(format!("{path}: {e}")),
            }
        }
        bail!("加载原厂 libaiengine 失败: {}", errors.join(" | "));
    }
}

fn write_config() -> Result<&'static str> {
    for path in [CFG_TMP_PATH, CFG_DATA_PATH] {
        match std::fs::File::create(path).and_then(|mut f| f.write_all(AEC_CONFIG_BIN)) {
            Ok(()) => return Ok(path),
            Err(e) => log::warn!("[aec-factory] 写配置 {} 失败: {}", path, e),
        }
    }
    bail!("无法写入原厂 AEC 配置文件");
}

pub struct FactoryAec {
    lib: Lib,
    state: *mut c_void,
    framesize: usize,
    wav_chan: usize,
    mic_num: usize,
    inp: Vec<i16>,
    pop_l: Vec<i16>,
    pop_r: Vec<i16>,
    feed_errors: u64,
    run_errors: u64,
}

impl FactoryAec {
    pub fn new() -> Result<Self> {
        let (lib, lib_path) = Lib::load()?;
        let cfg_path = write_config()?;
        let ccfg = CString::new(cfg_path)?;
        let state = unsafe { (lib.new)(ccfg.as_ptr()) };
        if state.is_null() {
            bail!("aec_api_new 返回 NULL（配置 {}）", cfg_path);
        }
        let framesize = unsafe { (lib.framesize)(state) };
        let wav_chan = unsafe { (lib.wav_chan)(state) };
        let mic_num = unsafe { (lib.mic_num)(state) };
        if framesize <= 0 || framesize > 4096 || wav_chan != 4 || mic_num < 2 {
            unsafe { (lib.delete)(state) };
            bail!(
                "原厂 AEC 返回参数不符合生产布局: framesize={} wavChan={} micNum={}",
                framesize,
                wav_chan,
                mic_num
            );
        }
        let fsz = framesize as usize;
        log::info!(
            "[aec-factory] 已启用: lib={} cfg={} framesize={} wavChan={} micNum={}",
            lib_path,
            cfg_path,
            framesize,
            wav_chan,
            mic_num
        );
        let mut aec = Self {
            lib,
            state,
            framesize: fsz,
            wav_chan: wav_chan as usize,
            mic_num: mic_num as usize,
            inp: vec![0i16; fsz * wav_chan as usize],
            pop_l: vec![0i16; fsz],
            pop_r: vec![0i16; fsz],
            feed_errors: 0,
            run_errors: 0,
        };
        aec.warm_up();
        Ok(aec)
    }

    /// 用嵌入的本机实测回声对预热自适应滤波器，避免首次播放冷启动漏回声。
    fn warm_up(&mut self) {
        const CH: usize = 3;
        let total_frames = AEC_WARMUP_PCM.len() / (CH * 2);
        if total_frames == 0 {
            return;
        }
        let block = 512usize.min(total_frames);
        let mut ml = vec![0i16; block];
        let mut mr = vec![0i16; block];
        let mut rf = vec![0i16; block];
        let mut cl = vec![0i16; block];
        let mut cr = vec![0i16; block];
        let mut pos = 0usize;
        while pos < total_frames {
            let n = (total_frames - pos).min(block);
            for i in 0..n {
                let o = (pos + i) * CH * 2;
                ml[i] = i16::from_le_bytes([AEC_WARMUP_PCM[o], AEC_WARMUP_PCM[o + 1]]);
                mr[i] = i16::from_le_bytes([AEC_WARMUP_PCM[o + 2], AEC_WARMUP_PCM[o + 3]]);
                rf[i] = i16::from_le_bytes([AEC_WARMUP_PCM[o + 4], AEC_WARMUP_PCM[o + 5]]);
            }
            self.process(&ml[..n], &mr[..n], &rf[..n], &mut cl[..n], &mut cr[..n]);
            pos += n;
        }
        log::info!(
            "[aec-factory] warm-up 完成: {} 帧 ({} ms) 实测回声对已预热滤波器",
            total_frames,
            total_frames * 1000 / 16_000
        );
    }

    /// Feed one capture block (usually 512 frames = 32 ms). The factory engine
    /// is configured for 256-frame sub-frames, so longer blocks are split.
    pub fn process(
        &mut self,
        mic_l: &[i16],
        mic_r: &[i16],
        reference: &[i16],
        clean_l: &mut [i16],
        clean_r: &mut [i16],
    ) {
        let n = mic_l
            .len()
            .min(mic_r.len())
            .min(reference.len())
            .min(clean_l.len())
            .min(clean_r.len());
        let mut off = 0usize;
        while off < n {
            let take = (n - off).min(self.framesize);
            self.inp.fill(0);
            for i in 0..take {
                let base = i * self.wav_chan;
                self.inp[base] = mic_l[off + i];
                self.inp[base + 1] = mic_r[off + i];
                // 原厂 4 路布局：ref 位于最后一路（第 4 路，索引 3）。
                self.inp[base + 3] = reference[off + i];
            }
            let feed_rc = unsafe {
                (self.lib.feed_pcm)(self.state, self.inp.as_ptr(), self.framesize as c_int)
            };
            if feed_rc != 0 {
                self.feed_errors += 1;
                if self.feed_errors <= 5 || self.feed_errors % 200 == 0 {
                    log::warn!(
                        "[aec-factory] feed_pcm 返回 {} (累计 {})",
                        feed_rc,
                        self.feed_errors
                    );
                }
            }
            let run_rc = unsafe { (self.lib.run)(self.state) };
            if run_rc != 0 {
                self.run_errors += 1;
                if self.run_errors <= 5 || self.run_errors % 200 == 0 {
                    log::warn!(
                        "[aec-factory] run 返回 {} (累计 {})",
                        run_rc,
                        self.run_errors
                    );
                }
            }
            self.pop_l.fill(0);
            self.pop_r.fill(0);
            unsafe {
                (self.lib.pop_ifft)(self.state, self.pop_l.as_mut_ptr(), 0);
                if self.mic_num >= 2 {
                    (self.lib.pop_ifft)(self.state, self.pop_r.as_mut_ptr(), 1);
                }
            }
            clean_l[off..off + take].copy_from_slice(&self.pop_l[..take]);
            if self.mic_num >= 2 {
                clean_r[off..off + take].copy_from_slice(&self.pop_r[..take]);
            } else {
                clean_r[off..off + take].copy_from_slice(&self.pop_l[..take]);
            }
            off += take;
        }
    }
}

impl Drop for FactoryAec {
    fn drop(&mut self) {
        if !self.state.is_null() {
            unsafe { (self.lib.delete)(self.state) };
            self.state = std::ptr::null_mut();
        }
    }
}
