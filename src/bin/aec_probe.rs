//! Offline probe for the original AISpeech AEC engine (`libaiengine.so`).
//!
//! This binary is only a diagnostic harness: it calls the exported low-level
//! `aec_api_*` entry points directly with the factory AEC resource
//! (`AEC_ch4-ch2_1ref_ali_20180723_v0.9.3.bin`), feeds an existing 7-channel
//! `aec_diag.raw` capture, and writes the AEC output so it can be compared
//! against the self-written NLMS path before touching the production audio
//! pipeline.

use std::env;
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{Read, Write};
use std::process::ExitCode;

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlerror() -> *mut c_char;
}

const RTLD_NOW: c_int = 2;
const DEFAULT_LIB: &str =
    "/usr/lib/libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so";
const DEFAULT_AEC_BIN: &str =
    "/data/smartbox/speech/AEC_ch4-ch2_1ref_ali_20180723_v0.9.3.bin";

type AecApiNew = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type AecApiIntGetter = unsafe extern "C" fn(*mut c_void) -> i16;
type AecApiFeedPcm = unsafe extern "C" fn(*mut c_void, *const i16, c_int) -> c_int;
type AecApiRun = unsafe extern "C" fn(*mut c_void) -> c_int;
type AecApiPopIfft = unsafe extern "C" fn(*mut c_void, c_int, c_int) -> *const i16;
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

unsafe fn sym<T: Copy>(handle: *mut c_void, name: &str) -> Result<T, String> {
    let cname = CString::new(name).map_err(|e| e.to_string())?;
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
        return Err(format!("dlsym({name}) failed: {err}"));
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&p) })
}

impl Lib {
    fn load(path: &str) -> Result<Self, String> {
        let cpath = CString::new(path).map_err(|e| e.to_string())?;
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
            return Err(format!("dlopen({path}) failed: {err}"));
        }
        unsafe {
            Ok(Self {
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
        }
    }
}

fn rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&x| (x as f64) * (x as f64)).sum();
    (sum / samples.len() as f64).sqrt()
}

fn print_usage() {
    eprintln!(
        "用法: aec_probe [--lib <libaiengine.so>] [--aec-bin <AEC_bin>] [--layout 4|2|8] <diag_raw> <out_raw>"
    );
}

fn main() -> ExitCode {
    let mut lib_path = DEFAULT_LIB.to_string();
    let mut aec_bin = DEFAULT_AEC_BIN.to_string();
    let mut layout = 4usize;
    let mut positional = Vec::new();

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--lib" => match args.next() {
                Some(v) => lib_path = v,
                None => {
                    print_usage();
                    return ExitCode::from(2);
                }
            },
            "--aec-bin" => match args.next() {
                Some(v) => aec_bin = v,
                None => {
                    print_usage();
                    return ExitCode::from(2);
                }
            },
            "--layout" => match args.next().and_then(|v| v.parse::<usize>().ok()) {
                Some(v @ (2 | 4 | 8)) => layout = v,
                _ => {
                    eprintln!("--layout 只能是 2/4/8");
                    return ExitCode::from(2);
                }
            },
            "--help" | "-h" => {
                print_usage();
                return ExitCode::SUCCESS;
            }
            other => positional.push(other.to_string()),
        }
    }
    if positional.len() != 2 {
        print_usage();
        return ExitCode::from(2);
    }
    let input_path = &positional[0];
    let output_path = &positional[1];

    let lib = match Lib::load(&lib_path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[aec_probe] 加载原厂库失败: {e}");
            return ExitCode::from(1);
        }
    };

    let mut raw = Vec::new();
    if let Err(e) = File::open(input_path).and_then(|mut f| f.read_to_end(&mut raw)) {
        eprintln!("[aec_probe] 读取 {input_path} 失败: {e}");
        return ExitCode::from(1);
    }
    const DIAG_CHANNELS: usize = 7;
    let frame_bytes = DIAG_CHANNELS * 2;
    if raw.len() < frame_bytes || raw.len() % frame_bytes != 0 {
        eprintln!(
            "[aec_probe] 输入必须是 7ch S16LE（mic_l,mic_r,ch1,ch3,ref,aec_raw_l,aec_raw_r），实际 {} 字节",
            raw.len()
        );
        return ExitCode::from(1);
    }
    let diag_frames = raw.len() / frame_bytes;
    let diag: Vec<[i16; DIAG_CHANNELS]> = raw
        .chunks_exact(frame_bytes)
        .map(|c| {
            let mut f = [0i16; DIAG_CHANNELS];
            for (i, slot) in f.iter_mut().enumerate() {
                *slot = i16::from_le_bytes([c[i * 2], c[i * 2 + 1]]);
            }
            f
        })
        .collect();
    eprintln!(
        "[aec_probe] 输入 {diag_frames} 帧 ({:.2}s)，lib={}，aec_bin={}",
        diag_frames as f64 / 16_000.0,
        lib_path,
        aec_bin
    );

    let cbin = match CString::new(aec_bin.as_str()) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("[aec_probe] aec_bin 路径无效: {e}");
            return ExitCode::from(1);
        }
    };

    unsafe {
        let state = (lib.new)(cbin.as_ptr());
        if state.is_null() {
            eprintln!("[aec_probe] aec_api_new 返回 NULL（原厂库拒绝加载该 AEC bin 或依赖缺失）");
            return ExitCode::from(1);
        }
        let framesize = (lib.framesize)(state);
        let wav_chan = (lib.wav_chan)(state);
        let mic_num = (lib.mic_num)(state);
        // 原厂引擎按 wavChan 指定的交错通道数读取 PCM；不匹配会越界读。
        if !matches!(wav_chan, 2 | 4 | 8) {
            eprintln!("[aec_probe] wavChan={wav_chan} 不在探针支持的 2/4/8 范围内，停止");
            (lib.delete)(state);
            return ExitCode::from(1);
        }
        if layout != wav_chan as usize {
            layout = wav_chan as usize;
        }
        eprintln!(
            "[aec_probe] aec_api_new OK: framesize={} wavChan={} micNum={} layout={}",
            framesize, wav_chan, mic_num, layout
        );
        if framesize <= 0 || framesize > 8192 || mic_num <= 0 || mic_num > 8 {
            eprintln!("[aec_probe] 原厂 AEC 返回了异常参数，停止");
            (lib.delete)(state);
            return ExitCode::from(1);
        }
        let fsz = framesize as usize;
        let mnum = mic_num as usize;
        if layout < mnum {
            eprintln!("[aec_probe] layout 通道数小于 micNum，停止");
            (lib.delete)(state);
            return ExitCode::from(1);
        }

        let mut inp = vec![0i16; fsz * layout];
        let mut out = Vec::with_capacity(diag_frames * mnum);
        let mut mic_energy = 0.0f64;
        let mut clean_energy = 0.0f64;
        let mut mic_count = 0usize;
        let mut chunk_no = 0usize;
        let mut feed_errors = 0usize;
        let mut run_errors = 0usize;
        let mut chunk_mic = Vec::with_capacity(fsz);
        let mut chunk_clean = Vec::with_capacity(fsz);

        let mut pos = 0usize;
        while pos < diag_frames {
            let n = (diag_frames - pos).min(fsz);
            inp.fill(0);
            chunk_mic.clear();
            chunk_clean.clear();
            for i in 0..n {
                let src = diag[pos + i];
                let mic_l = src[0];
                let mic_r = src[1];
                let ref_sig = src[4];
                let base = i * layout;
                match layout {
                    2 => {
                        inp[base] = mic_l;
                        inp[base + 1] = mic_r;
                    }
                    4 => {
                        inp[base] = mic_l;
                        inp[base + 1] = mic_r;
                        inp[base + 2] = ref_sig;
                        inp[base + 3] = ref_sig;
                    }
                    8 => {
                        inp[base] = mic_l;
                        inp[base + 1] = mic_r;
                        inp[base + 2] = ref_sig;
                        inp[base + 3] = ref_sig;
                    }
                    _ => unreachable!(),
                }
                chunk_mic.push(mic_l);
            }
            let feed_rc = (lib.feed_pcm)(state, inp.as_ptr(), fsz as c_int);
            if feed_rc != 0 {
                feed_errors += 1;
                if feed_errors <= 5 {
                    eprintln!("[aec_probe] feed_pcm 返回 {feed_rc} (chunk {chunk_no})");
                }
            }
            let run_rc = (lib.run)(state);
            if run_rc != 0 {
                run_errors += 1;
                if run_errors <= 5 {
                    eprintln!("[aec_probe] run 返回 {run_rc} (chunk {chunk_no})");
                }
            }
            for ch in 0..mnum {
                let ptr = (lib.pop_ifft)(state, 0, ch as c_int);
                if ptr.is_null() {
                    if chunk_no < 5 {
                        eprintln!("[aec_probe] pop_ifft(ch={ch}) 返回 NULL");
                    }
                    out.extend(std::iter::repeat_n(0i16, n));
                    if ch == 0 {
                        chunk_clean.extend(std::iter::repeat_n(0i16, n));
                    }
                    continue;
                }
                let slice = std::slice::from_raw_parts(ptr, fsz);
                out.extend_from_slice(&slice[..n]);
                if ch == 0 {
                    chunk_clean.extend_from_slice(&slice[..n]);
                }
            }
            let m_rms = rms(&chunk_mic);
            let c_rms = rms(&chunk_clean);
            mic_energy += m_rms * m_rms * n as f64;
            clean_energy += c_rms * c_rms * n as f64;
            mic_count += n;
            if chunk_no % 25 == 0 {
                let erle = if c_rms > 1e-6 {
                    20.0 * (m_rms / c_rms).log10()
                } else {
                    99.0
                };
                eprintln!(
                    "[aec_probe] chunk={chunk_no:4} t={:.2}s mic={:.0} clean={:.0} erle={:.1}dB",
                    pos as f64 / 16_000.0,
                    m_rms,
                    c_rms,
                    erle
                );
            }
            chunk_no += 1;
            pos += fsz;
        }

        let mut outf = match File::create(output_path) {
            Ok(f) => f,
            Err(e) => {
                eprintln!("[aec_probe] 创建 {output_path} 失败: {e}");
                (lib.delete)(state);
                return ExitCode::from(1);
            }
        };
        let mut out_bytes = Vec::with_capacity(out.len() * 2);
        for s in &out {
            out_bytes.extend_from_slice(&s.to_le_bytes());
        }
        if let Err(e) = outf.write_all(&out_bytes) {
            eprintln!("[aec_probe] 写入输出失败: {e}");
            (lib.delete)(state);
            return ExitCode::from(1);
        }
        let mic_rms = (mic_energy / mic_count.max(1) as f64).sqrt();
        let clean_rms = (clean_energy / mic_count.max(1) as f64).sqrt();
        let erle = if clean_rms > 1e-6 {
            20.0 * (mic_rms / clean_rms).log10()
        } else {
            99.0
        };
        eprintln!(
            "[aec_probe] 完成: mic_rms={:.0} clean_rms={:.0} erle={:.1}dB feed_errors={} run_errors={} 输出={}",
            mic_rms, clean_rms, erle, feed_errors, run_errors, output_path
        );
        (lib.delete)(state);
        if feed_errors > 0 || run_errors > 0 {
            ExitCode::from(3)
        } else {
            ExitCode::SUCCESS
        }
    }
}
