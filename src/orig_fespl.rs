//! 原厂方糖 C1 前端库（libaiengine / core_fespl）探测与桥接。
//!
//! 原厂 `/usr/lib/libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so`
//! 导出 `core_fespl_*` C 接口，使用原厂 AEC/波束成形/去混响资源
//! （/data/smartbox/speech/*.bin）处理双麦采集。本模块先实现独立探测：
//! 读取一段原始 S16LE 多声道 PCM，喂给原厂前端，把波束成形后的单声道 PCM
//! 写出来，用来在设备上验证库加载、鉴权、输入声道/采样率和输出格式。
//! 验证通过后再接入主录音/KWS 链路。

use anyhow::{anyhow, bail, Context, Result};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Mutex;

const DEFAULT_LIB_PATH: &str =
    "/usr/lib/libaiengine-2113-MTK8516_32-2.9.4-20180821174438.so";
const DEFAULT_SPEECH_DIR: &str = "/data/smartbox/speech";

const AEC_BIN: &str = "AEC_ch4-ch2_1ref_ali_20180723_v0.9.3.bin";
const BEAM_BIN: &str = "UDA_asr_chan2-2-mic2_30mm_ali_20180504.bin";
const WAKE_BIN: &str = "wakeup_aihome_abluo_20180129.bin";
const PROVISION: &str = "aiengine-2.9.4.provision";

const RTLD_NOW: c_int = 2;

#[link(name = "dl")]
unsafe extern "C" {
    fn dlopen(filename: *const c_char, flag: c_int) -> *mut c_void;
    fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
    fn dlclose(handle: *mut c_void) -> c_int;
    fn dlerror() -> *mut c_char;
}

type CoreFesplNew = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type CoreFesplStart = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type CoreFesplStop = unsafe extern "C" fn(*mut c_void) -> c_int;
type CoreFesplDelete = unsafe extern "C" fn(*mut c_void);
type CoreFesplSetWakeupCb = unsafe extern "C" fn(
    *mut c_void,
    Option<unsafe extern "C" fn(*mut c_void, *mut c_char, c_int) -> c_int>,
    *mut c_void,
) -> c_int;
type CoreFesplSetBeamCb = unsafe extern "C" fn(
    *mut c_void,
    Option<unsafe extern "C" fn(*mut c_void, *mut c_char, c_int, c_int) -> c_int>,
    *mut c_void,
) -> c_int;
type CoreFesplFeed = unsafe extern "C" fn(*mut c_void, *const c_void, c_int) -> c_int;

struct ProbeCtx {
    out: Mutex<File>,
    beam_bytes: Mutex<usize>,
    beam_chunks: Mutex<usize>,
    wake_events: Mutex<usize>,
}

unsafe fn dlsym_checked<T>(
    lib: *mut c_void,
    name: &CStr,
) -> Result<T> {
    let ptr = unsafe { dlsym(lib, name.as_ptr()) };
    if ptr.is_null() {
        let err = unsafe {
            let e = dlerror();
            if e.is_null() {
                "unknown dlerror".to_string()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        };
        bail!("dlsym {} failed: {}", name.to_string_lossy(), err);
    }
    Ok(unsafe { std::mem::transmute_copy::<*mut c_void, T>(&ptr) })
}

unsafe extern "C" fn on_beam(
    ctx: *mut c_void,
    data: *mut c_char,
    len: c_int,
    status: c_int,
) -> c_int {
    if ctx.is_null() || data.is_null() || len <= 0 {
        return 0;
    }
    let ctx = unsafe { &*(ctx as *const ProbeCtx) };
    let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
    if let Ok(mut f) = ctx.out.lock() {
        let _ = f.write_all(bytes);
    }
    if let Ok(mut n) = ctx.beam_bytes.lock() {
        *n += bytes.len();
    }
    if let Ok(mut n) = ctx.beam_chunks.lock() {
        *n += 1;
        if *n <= 3 || *n % 100 == 0 {
            log::info!(
                "core_fespl beam chunk #{}: {} bytes, status={}",
                *n,
                len,
                status
            );
        }
    }
    0
}

unsafe extern "C" fn on_wakeup(
    ctx: *mut c_void,
    data: *mut c_char,
    len: c_int,
) -> c_int {
    if !ctx.is_null() {
        let ctx = unsafe { &*(ctx as *const ProbeCtx) };
        if let Ok(mut n) = ctx.wake_events.lock() {
            *n += 1;
        }
    }
    if !data.is_null() && len > 0 {
        let bytes = unsafe { std::slice::from_raw_parts(data as *const u8, len as usize) };
        let text = String::from_utf8_lossy(bytes);
        log::info!("core_fespl wakeup callback: {}", text.trim());
    }
    0
}

fn env_or_default(key: &str, default: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| default.to_string())
}

/// 运行 `--probe-orig-fespl <in.pcm> <out.pcm> [rate] [channels] [chunk_frames]`。
/// 输入/输出均为 s16le 原始 PCM；输入按 channels 交织，输出为单声道。
pub fn probe_cli(args: &[String]) -> Result<()> {
    let input = args
        .first()
        .ok_or_else(|| anyhow!("用法: --probe-orig-fespl <in.pcm> <out.pcm> [rate] [channels] [chunk_frames]"))?;
    let output = args
        .get(1)
        .ok_or_else(|| anyhow!("缺少输出文件参数"))?;
    let rate: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(48000);
    let channels: usize = args.get(3).and_then(|s| s.parse().ok()).unwrap_or(4);
    let chunk_frames: usize = args
        .get(4)
        .and_then(|s| s.parse().ok())
        .unwrap_or(rate as usize / 100); // 默认 10ms

    let lib_path = env_or_default("ORIG_AIENGINE_LIB", DEFAULT_LIB_PATH);
    let speech_dir = env_or_default("ORIG_SPEECH_DIR", DEFAULT_SPEECH_DIR);

    for p in [
        lib_path.as_str(),
        &format!("{}/{}", speech_dir, AEC_BIN),
        &format!("{}/{}", speech_dir, BEAM_BIN),
        &format!("{}/{}", speech_dir, WAKE_BIN),
    ] {
        if !Path::new(p).exists() {
            bail!("缺少原厂前端文件: {}", p);
        }
    }

    let config = format!(
        concat!(
            "{{",
            "\"aecCfg\":\"{}\",",
            "\"beamformingCfg\":\"{}\",",
            "\"wakeupResBin\":\"{}\",",
            "\"provision\":\"{}\",",
            "\"luaPath\":\"{}/luabin.lub\",",
            "\"serialNumber\":\"/data/smartbox/serialNumber\",",
            "\"appKey\":\"0000000000000000\",",
            "\"secretKey\":\"00000000000000000000000000000000\",",
            "\"prof\":{{\"enable\":0,\"output\":\"/tmp/core_fespl_probe.log\"}}",
            "}}"
        ),
        format!("{}/{}", speech_dir, AEC_BIN),
        format!("{}/{}", speech_dir, BEAM_BIN),
        format!("{}/{}", speech_dir, WAKE_BIN),
        format!("{}/{}", speech_dir, PROVISION),
        speech_dir,
    );

    log::info!(
        "Loading original frontend: lib={}, rate={}, channels={}, chunk_frames={}, config={}",
        lib_path,
        rate,
        channels,
        chunk_frames,
        config
    );

    let lib_c = CString::new(lib_path.clone())?;
    let lib = unsafe { dlopen(lib_c.as_ptr(), RTLD_NOW) };
    if lib.is_null() {
        let err = unsafe {
            let e = dlerror();
            if e.is_null() {
                "unknown dlopen error".to_string()
            } else {
                CStr::from_ptr(e).to_string_lossy().into_owned()
            }
        };
        bail!("dlopen {} 失败: {}", lib_path, err);
    }

    let f_new: CoreFesplNew = unsafe { dlsym_checked(lib, c"core_fespl_new")? };
    let f_start: CoreFesplStart = unsafe { dlsym_checked(lib, c"core_fespl_start")? };
    let f_stop: CoreFesplStop = unsafe { dlsym_checked(lib, c"core_fespl_stop")? };
    let f_delete: CoreFesplDelete = unsafe { dlsym_checked(lib, c"core_fespl_delete")? };
    let f_set_wake: CoreFesplSetWakeupCb =
        unsafe { dlsym_checked(lib, c"core_fespl_setwakeupcb")? };
    let f_set_beam: CoreFesplSetBeamCb =
        unsafe { dlsym_checked(lib, c"core_fespl_setbeamformingcb")? };
    let f_feed: CoreFesplFeed = unsafe { dlsym_checked(lib, c"core_fespl_feed")? };

    let out_file = File::create(output).with_context(|| format!("创建输出文件失败: {}", output))?;
    let mut ctx = Box::new(ProbeCtx {
        out: Mutex::new(out_file),
        beam_bytes: Mutex::new(0),
        beam_chunks: Mutex::new(0),
        wake_events: Mutex::new(0),
    });
    let ctx_ptr = (&mut *ctx) as *mut ProbeCtx as *mut c_void;

    let cfg_c = CString::new(config)?;
    let handle = unsafe { f_new(cfg_c.as_ptr()) };
    if handle.is_null() {
        unsafe { dlclose(lib) };
        bail!("core_fespl_new 返回空指针（可能鉴权失败或配置无效）");
    }
    log::info!("core_fespl_new ok: handle={:?}", handle);

    let r = unsafe { f_set_wake(handle, Some(on_wakeup), ctx_ptr) };
    log::info!("core_fespl_setwakeupcb -> {}", r);
    let r = unsafe { f_set_beam(handle, Some(on_beam), ctx_ptr) };
    log::info!("core_fespl_setbeamformingcb -> {}", r);
    let r = unsafe { f_start(handle, 0) };
    log::info!("core_fespl_start -> {}", r);
    if r != 0 {
        unsafe {
            f_delete(handle);
            dlclose(lib);
        }
        bail!("core_fespl_start 失败: {}", r);
    }

    let mut input_file = File::open(input).with_context(|| format!("打开输入文件失败: {}", input))?;
    let mut data = Vec::new();
    input_file
        .read_to_end(&mut data)
        .with_context(|| "读取输入 PCM 失败")?;
    let frame_bytes = channels * 2;
    let chunk_bytes = (chunk_frames.max(1) * frame_bytes).max(frame_bytes);
    log::info!(
        "Feeding {} bytes ({} frames @ {}Hz {}ch) in chunks of {} bytes",
        data.len(),
        data.len() / frame_bytes.max(1),
        rate,
        channels,
        chunk_bytes
    );

    let mut off = 0usize;
    while off < data.len() {
        let end = (off + chunk_bytes).min(data.len());
        let chunk = &data[off..end];
        let r = unsafe { f_feed(handle, chunk.as_ptr() as *const c_void, chunk.len() as c_int) };
        if r != 0 {
            log::warn!("core_fespl_feed returned {} at offset {}", r, off);
        }
        off = end;
    }
    std::thread::sleep(std::time::Duration::from_millis(300));

    let _ = unsafe { f_stop(handle) };
    let _ = unsafe { f_delete(handle) };
    unsafe { dlclose(lib) };

    let beam_bytes = ctx.beam_bytes.lock().map(|n| *n).unwrap_or(0);
    let beam_chunks = ctx.beam_chunks.lock().map(|n| *n).unwrap_or(0);
    let wake_events = ctx.wake_events.lock().map(|n| *n).unwrap_or(0);
    log::info!(
        "Probe done: beam_chunks={}, beam_bytes={}, wake_events={}, output={}",
        beam_chunks,
        beam_bytes,
        wake_events,
        output
    );
    println!(
        "probe_ok beam_chunks={} beam_bytes={} wake_events={}",
        beam_chunks, beam_bytes, wake_events
    );
    Ok(())
}
