//! 本地语音定时器：解析“定时X分钟 / X小时后提醒我 / 定时到X点半”等短句。
//!
//! 定时完全在本机维护，不依赖云端大模型；到点后由控制器播放本地提示音。

use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone)]
pub enum TimerCommand {
    Set { duration: Duration, label: String },
    CancelAll,
}

fn is_cn_number_char(c: char) -> bool {
    matches!(c, '零' | '〇' | '一' | '二' | '两' | '三' | '四' | '五' | '六' | '七' | '八' | '九' | '十' | '百')
}

fn is_number_char(c: char) -> bool {
    c.is_ascii_digit() || is_cn_number_char(c)
}

fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| {
            !c.is_whitespace()
                && !"，。,.！!？?、：:；;\"'“”‘’~～".contains(*c)
        })
        .collect()
}

fn parse_number_str(s: &str) -> Option<u32> {
    if s.is_empty() {
        return None;
    }
    if s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse::<u32>().ok();
    }
    let mut total = 0u32;
    let mut cur = 0u32;
    let mut any = false;
    for c in s.chars() {
        match c {
            '0'..='9' => {
                cur = cur * 10 + (c as u32 - '0' as u32);
                any = true;
            }
            '零' | '〇' => {
                any = true;
            }
            '一' => { cur = 1; any = true; }
            '二' | '两' => { cur = 2; any = true; }
            '三' => { cur = 3; any = true; }
            '四' => { cur = 4; any = true; }
            '五' => { cur = 5; any = true; }
            '六' => { cur = 6; any = true; }
            '七' => { cur = 7; any = true; }
            '八' => { cur = 8; any = true; }
            '九' => { cur = 9; any = true; }
            '十' => {
                if cur == 0 { cur = 1; }
                total += cur * 10;
                cur = 0;
                any = true;
            }
            '百' => {
                if cur == 0 { cur = 1; }
                total += cur * 100;
                cur = 0;
                any = true;
            }
            _ => {}
        }
    }
    if !any {
        return None;
    }
    Some(total + cur)
}

fn parse_duration_secs(norm: &str) -> Option<u64> {
    let chars: Vec<char> = norm.chars().collect();
    let mut i = 0usize;
    let mut pending: Option<u64> = None;
    let mut total = 0u64;
    let mut any = false;

    while i < chars.len() {
        let c = chars[i];
        if is_number_char(c) {
            let start = i;
            while i < chars.len() && is_number_char(chars[i]) {
                i += 1;
            }
            let s: String = chars[start..i].iter().copied().collect();
            if let Some(v) = parse_number_str(&s) {
                pending = Some(v as u64);
            }
            continue;
        }
        if c == '个' {
            i += 1;
            continue;
        }
        let rest2: String = chars[i..chars.len().min(i + 2)].iter().copied().collect();
        if c == '半' {
            if rest2.starts_with("小时") || rest2.starts_with("钟头") {
                let n = pending.take().unwrap_or(0);
                total += n * 3600 + 1800;
                any = true;
                i += 2;
                continue;
            }
            if rest2.starts_with("分钟") {
                let n = pending.take().unwrap_or(0);
                total += n * 60 + 30;
                any = true;
                i += 2;
                continue;
            }
        }
        if rest2.starts_with("小时") || rest2.starts_with("钟头") {
            if let Some(n) = pending.take() {
                total += n * 3600;
                any = true;
            }
            i += 2;
            if i < chars.len() && chars[i] == '半' {
                total += 1800;
                i += 1;
            }
            continue;
        }
        if rest2.starts_with("分钟") {
            if let Some(n) = pending.take() {
                total += n * 60;
                any = true;
            }
            i += 2;
            continue;
        }
        if rest2.starts_with("秒钟") {
            if let Some(n) = pending.take() {
                total += n;
                any = true;
            }
            i += 2;
            continue;
        }
        if rest2.starts_with("刻钟") {
            if let Some(n) = pending.take() {
                total += n * 900;
                any = true;
            }
            i += 2;
            continue;
        }
        if c == '秒' {
            if let Some(n) = pending.take() {
                total += n;
                any = true;
            }
            i += 1;
            continue;
        }
        i += 1;
    }
    if any && total > 0 { Some(total) } else { None }
}

fn parse_clock_secs(chars: &[char], now_tod: u32) -> Option<u64> {
    let dian = chars.iter().position(|&c| c == '点')?;

    let mut start = dian;
    while start > 0 && (is_number_char(chars[start - 1]) || chars[start - 1] == '个') {
        start -= 1;
    }
    let num_s: String = chars[start..dian]
        .iter()
        .filter(|&&c| c != '个')
        .copied()
        .collect();
    let hour_raw = parse_number_str(&num_s)?;
    if hour_raw > 24 {
        return None;
    }
    let mut j = dian + 1;
    let mut minute = 0u32;
    let rest4: String = chars[j..chars.len().min(j + 4)].iter().copied().collect();
    if rest4.starts_with("半") {
        minute = 30;
    } else if rest4.starts_with("一刻") {
        minute = 15;
    } else if rest4.starts_with("三刻") {
        minute = 45;
    } else {
        if j < chars.len() && (chars[j] == '过' || chars[j] == '零') {
            j += 1;
        }
        if j < chars.len() && chars[j] == '整' {
            minute = 0;
        } else {
            let ms = j;
            while j < chars.len() && is_number_char(chars[j]) {
                j += 1;
            }
            if j > ms {
                let s: String = chars[ms..j].iter().copied().collect();
                if let Some(m) = parse_number_str(&s) {
                    minute = m;
                }
                // “三点十五秒”里数字后面是秒，不是分钟。
                if j < chars.len() && chars[j] == '秒' {
                    minute = 0;
                }
            }
        }
    }
    if minute >= 60 {
        return None;
    }

    let prefix: String = chars[..start].iter().copied().collect();
    let has_evening = prefix.contains("下午")
        || prefix.contains("傍晚")
        || prefix.contains("晚上")
        || prefix.contains("夜里")
        || prefix.contains("夜晚")
        || prefix.contains("今晚")
        || prefix.contains("明晚");
    let has_noon = prefix.contains("中午");
    let has_morning = prefix.contains("早上")
        || prefix.contains("早晨")
        || prefix.contains("上午")
        || prefix.contains("凌晨")
        || prefix.contains("明早");
    let has_period = has_evening || has_noon || has_morning;

    let mut hour = hour_raw;
    let mut extra_day = 0i64;
    if has_evening {
        if hour == 12 {
            if !prefix.contains("下午") {
                hour = 0;
                extra_day = 1;
            }
        } else if hour < 12 {
            hour += 12;
        }
    } else if has_noon {
        if hour < 11 {
            hour += 12;
        }
    } else if prefix.contains("凌晨") && hour == 12 {
        hour = 0;
    }
    if hour > 23 {
        return None;
    }

    let day_add = if prefix.contains("后天") {
        2i64
    } else if prefix.contains("明天")
        || prefix.contains("明早")
        || prefix.contains("明晚")
        || prefix.contains("明儿")
    {
        1i64
    } else {
        0i64
    };
    let has_explicit_day = day_add > 0
        || prefix.contains("今天")
        || prefix.contains("今晚")
        || prefix.contains("明早")
        || prefix.contains("明晚");

    let target_tod = (hour * 3600 + minute * 60) as i64;
    let now = (now_tod % 86400) as i64;
    let mut delta: i64;
    if !has_period && !has_explicit_day && hour_raw >= 1 && hour_raw <= 11 {
        let c1 = {
            let mut d = target_tod - now;
            if d <= 0 { d += 86400; }
            d
        };
        let target_pm = target_tod + 12 * 3600;
        let c2 = if target_pm < 86400 {
            let mut d = target_pm - now;
            if d <= 0 { d += 86400; }
            d
        } else {
            i64::MAX
        };
        delta = c1.min(c2);
    } else {
        delta = target_tod - now + (day_add + extra_day) * 86400;
        if delta <= 0 && !(day_add > 0 || extra_day > 0) {
            delta += 86400;
        }
    }
    if delta <= 0 {
        return None;
    }
    Some(delta as u64)
}

/// 读取设备本地时间的“当日秒数”。BusyBox date 一定存在，避免引入额外依赖。
pub fn local_time_secs() -> Option<u32> {
    let out = Command::new("date").arg("+%H %M %S").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8_lossy(&out.stdout);
    let mut it = s.split_whitespace();
    let h: u32 = it.next()?.parse().ok()?;
    let m: u32 = it.next()?.parse().ok()?;
    let sec: u32 = it.next()?.parse().ok()?;
    if h > 23 || m > 59 || sec > 60 {
        return None;
    }
    Some(h * 3600 + m * 60 + sec)
}

/// 解析可能包含定时指令的云端 STT 文本；不是定时指令时返回 None。
pub fn parse_timer_command(text: &str, now_tod: Option<u32>) -> Option<TimerCommand> {
    let norm = normalize(text);
    if norm.is_empty() || norm.chars().count() > 32 {
        return None;
    }
    let cancel_words = ["取消", "关掉", "关闭", "删除", "不要"];
    let timer_words = ["定时", "闹钟", "提醒"];
    if cancel_words.iter().any(|w| norm.contains(w))
        && timer_words.iter().any(|w| norm.contains(w))
    {
        return Some(TimerCommand::CancelAll);
    }
    let has_cue = norm.contains("定时")
        || norm.contains("闹钟")
        || norm.contains("提醒我")
        || norm.contains("提醒一下")
        || norm.contains("叫我");
    if !has_cue {
        return None;
    }
    const QUESTION_WORDS: &[&str] = &[
        "怎么", "为什么", "什么", "如何", "能不能", "可不可以", "可以吗",
        "是不是", "有用", "功能", "几点钟了", "现在几点", "什么意思",
    ];
    if QUESTION_WORDS.iter().any(|w| norm.contains(w)) || norm.contains('吗') {
        return None;
    }
    if norm.contains("取消") || norm.contains("删掉") || norm.contains("关掉") {
        if timer_words.iter().any(|w| norm.contains(w)) {
            return Some(TimerCommand::CancelAll);
        }
    }

    let chars: Vec<char> = norm.chars().collect();
    let vague = ["快一点", "慢一点", "早一点", "晚一点", "多一点", "少一点", "好一点", "差一点"];
    // 优先解析“到几点/几点半”这类绝对时刻；跳过“快一点”等程度副词。
    if chars.contains(&'点') && !vague.iter().any(|w| norm.contains(w)) {
        if let Some(now) = now_tod {
            if let Some(secs) = parse_clock_secs(&chars, now) {
                if secs > 0 && secs <= 7 * 24 * 3600 {
                    return Some(TimerCommand::Set {
                        duration: Duration::from_secs(secs),
                        label: text.trim().to_string(),
                    });
                }
            }
        }
    }

    if let Some(secs) = parse_duration_secs(&norm) {
        if secs > 0 && secs <= 7 * 24 * 3600 {
            return Some(TimerCommand::Set {
                duration: Duration::from_secs(secs),
                label: text.trim().to_string(),
            });
        }
    }
    None
}
