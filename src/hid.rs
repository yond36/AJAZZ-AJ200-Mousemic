//! HID 通信: 枚举 AJAZZ 鼠标 (VID=363C) 的音频接口、激活握手 (ARM_SEQ)、命令通道自动探测、
//! 有线/无线分类与链路切换。忠实移植自 Python 版 mousemic.py。
//!
//! 注意: hidapi Rust crate 的 `DeviceInfo` 访问方式 (`vendor_id()` 等方法 / `path()` 返回类型)
//! 在不同小版本可能略有差异; 若编译报字段/方法不匹配, 按 hidapi 文档微调即可 (逻辑不变)。

use crate::{devices, AUDIO_USAGE_PAGE, CMD_USAGE_PAGES, VID};
use hidapi::{HidApi, HidDevice};
use std::collections::HashSet;
use std::ffi::CString;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

pub(crate) fn wait_or_stop(stop: &AtomicBool, duration: Duration) -> bool {
    let started = Instant::now();
    loop {
        if stop.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = duration.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return true;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(25)));
    }
}

#[cfg(windows)]
fn container_id(device: &HidDevice) -> Option<[u8; 16]> {
    let id = device.get_container_id().ok()?;
    let mut bytes = [0u8; 16];
    bytes[..4].copy_from_slice(&id.data1.to_le_bytes());
    bytes[4..6].copy_from_slice(&id.data2.to_le_bytes());
    bytes[6..8].copy_from_slice(&id.data3.to_le_bytes());
    bytes[8..].copy_from_slice(&id.data4);
    (bytes != [0; 16]).then_some(bytes)
}

#[cfg(not(windows))]
fn container_id(_device: &HidDevice) -> Option<[u8; 16]> {
    None
}

fn same_container(expected: Option<[u8; 16]>, actual: Option<[u8; 16]>) -> bool {
    matches!((expected, actual), (Some(a), Some(b)) if a != [0; 16] && a == b)
}

fn open_related(api: &HidApi, path: &str, container: [u8; 16]) -> Option<HidDevice> {
    let device = open_by_path(api, path)?;
    same_container(Some(container), container_id(&device)).then_some(device)
}

/// 把存储的 path 字符串转为 CString 并打开 HID 设备。
/// HID 路径通常为 ASCII (如 `\\?\hid#vid_363c...`), 安全; 含 NUL 则返回 None。
fn open_by_path(api: &HidApi, path: &str) -> Option<HidDevice> {
    let c = CString::new(path.as_bytes()).ok()?;
    api.open_path(&c).ok()
}

#[derive(Debug, Clone)]
pub struct AjazzDevice {
    pub path: String,
    pub product_id: u16,
    pub product_string: String,
}

/// AJAZZ 激活序列 (与官方驱动会话逐字节一致)。每条 64 字节, 首字节为 ReportID 0x0B。
fn pkt(c: u8, tail: &[u8]) -> [u8; 64] {
    let mut b = [0u8; 64];
    b[0] = 0x0B;
    b[1] = c;
    let n = tail.len().min(62);
    b[2..2 + n].copy_from_slice(&tail[..n]);
    b
}

/// 构造激活序列 (等价于 Python 的 ARM_SEQ 列表)。
pub fn build_arm_seq() -> Vec<[u8; 64]> {
    vec![
        pkt(0x13, &[]),
        pkt(0x13, &[]),
        pkt(0x14, &[]),
        pkt(0x15, &[]),
        pkt(0x17, &[]),
        pkt(0x19, &[]),
        pkt(0x51, &[]),
        pkt(
            0x55,
            &[
                0x1a, 0x18, 0x01, 0x01, 0x00, 0x00, 0x02, 0x00, 0x00, 0x04, 0x00, 0x00, 0x08, 0x01,
                0x00, 0x10, 0x02, 0x00, 0x20, 0x00, 0x00, 0x40, 0x00, 0x00, 0x80, 0x00,
            ],
        ),
    ]
}

/// 判断某 HID 设备是有线还是无线 (主依据 product_string, 配置 PID 仅兜底)。
pub fn classify_link(
    ps: &str,
    wired_pids: &HashSet<u16>,
    wireless_pids: &HashSet<u16>,
    pid: u16,
) -> &'static str {
    if wired_pids.contains(&pid) {
        return "wired";
    }
    if wireless_pids.contains(&pid) {
        return "wireless";
    }
    let s = ps.to_ascii_lowercase();
    if s.contains("2.4g") {
        "wireless"
    } else if s.contains("mouse") {
        "wired"
    } else {
        "unknown"
    }
}

pub fn classify_label(link: &str) -> &'static str {
    match link {
        "wired" => "有线",
        "wireless" => "无线",
        _ => "未知",
    }
}

/// 枚举所有支持的 AJAZZ 音频接口 (usage_page=0xFFAA, PID 须命中 devices::SUPPORTED_DEVICES)。
pub fn enumerate_audio(api: &HidApi) -> Vec<AjazzDevice> {
    api.device_list()
        .filter(|d| {
            d.vendor_id() == VID
                && d.usage_page() == AUDIO_USAGE_PAGE
                && devices::is_supported(d.product_id())
        })
        .map(|d| AjazzDevice {
            path: d.path().to_string_lossy().into_owned(),
            product_id: d.product_id(),
            product_string: d.product_string().unwrap_or("").to_string(),
        })
        .collect()
}

/// 按 有线 > 无线 > 未知 排序的候选音频链路。
/// 纯本机 USB 枚举, 不向固件写任何数据, 可在主循环高频调用而不卡鼠标。
pub fn priority_order(
    api: &HidApi,
    wired_pids: &HashSet<u16>,
    wireless_pids: &HashSet<u16>,
    exclude_path: Option<&str>,
) -> Vec<AjazzDevice> {
    let mut v = enumerate_audio(api);
    if let Some(ex) = exclude_path {
        v.retain(|d| d.path != ex);
    }
    let rank = |d: &AjazzDevice| -> u8 {
        match classify_link(&d.product_string, wired_pids, wireless_pids, d.product_id) {
            "wired" => 0,
            "wireless" => 1,
            _ => 2,
        }
    };
    v.sort_by_key(rank);
    v
}

/// 候选命令通道路径列表 (按 CMD_USAGE_PAGES 优先级, 再兜底同 PID 非音频接口)。
pub fn find_command_paths(api: &HidApi, audio_pid: Option<u16>) -> Vec<String> {
    let mut paths: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    if let Some(pid) = audio_pid {
        for &up in &CMD_USAGE_PAGES {
            for d in api.device_list() {
                if d.vendor_id() == VID && d.product_id() == pid && d.usage_page() == up {
                    let p = d.path().to_string_lossy().into_owned();
                    if seen.insert(p.clone()) {
                        paths.push(p);
                    }
                }
            }
        }
        // 兜底: 同 PID 下非音频、非通用桌面 (0x0001) 的接口
        let skip: HashSet<u16> = [AUDIO_USAGE_PAGE, 0x0001].into_iter().collect();
        for d in api.device_list() {
            if d.vendor_id() == VID && d.product_id() == pid && !skip.contains(&d.usage_page()) {
                let p = d.path().to_string_lossy().into_owned();
                if seen.insert(p.clone()) {
                    paths.push(p);
                }
            }
        }
    }
    if paths.is_empty() && audio_pid.is_none() {
        for &up in &CMD_USAGE_PAGES {
            for d in api.device_list() {
                if d.vendor_id() == VID
                    && d.usage_page() == up
                    && devices::is_supported(d.product_id())
                {
                    let p = d.path().to_string_lossy().into_owned();
                    if seen.insert(p.clone()) {
                        paths.push(p);
                        break;
                    }
                }
            }
            if !paths.is_empty() {
                break;
            }
        }
    }
    paths
}

/// 在已打开的命令通道设备上发送完整激活序列 (ARM_SEQ)。
/// 返回是否全部发完且无硬错误。超时 (Ok(0)) 视为可接受——见 arm_mouse 注释。
///
/// 单独抽出便于复用已有长生命周期句柄 (如 Bridge::cmd), 避免每次重新 open/close。
pub fn arm_existing(dev: &HidDevice) -> bool {
    arm_existing_until(dev, &AtomicBool::new(false))
}

fn run_arm_sequence(
    stop: &AtomicBool,
    mut send: impl FnMut(&[u8; 64]) -> bool,
    mut rollback: impl FnMut(),
) -> bool {
    let mut activation_sent = false;
    for packet in build_arm_seq() {
        if stop.load(Ordering::SeqCst) {
            if activation_sent {
                rollback();
            }
            return false;
        }
        activation_sent |= packet[1] == 0x55;
        if !send(&packet) {
            if activation_sent {
                rollback();
            }
            return false;
        }
    }
    if stop.load(Ordering::SeqCst) {
        if activation_sent {
            rollback();
        }
        return false;
    }
    true
}

pub(crate) fn arm_existing_until(dev: &HidDevice, stop: &AtomicBool) -> bool {
    run_arm_sequence(
        stop,
        |packet| {
            if dev.write(packet).unwrap_or(0) != 64 {
                return false;
            }
            if !wait_or_stop(stop, Duration::from_millis(20)) {
                return false;
            }
            // 固件并非每包都应答; 超时仍可接受, 只有硬错误使握手失败。
            let mut reply = [0u8; 64];
            dev.read_timeout(&mut reply, 300).is_ok()
        },
        || {
            ai_off(dev);
        },
    )
}

/// 打开命令通道并发送激活序列。握手成功返回保持打开的设备 (需存活整个运行期); 失败返回 None。
pub fn arm_mouse(api: &HidApi, audio_pid: Option<u16>) -> Option<HidDevice> {
    let stop = AtomicBool::new(false);
    for candidate in enumerate_audio(api) {
        if audio_pid.is_some_and(|pid| pid != candidate.product_id) {
            continue;
        }
        let Some(audio) = open_by_path(api, &candidate.path) else {
            continue;
        };
        if let Some(cmd) = arm_for_audio(api, &audio, candidate.product_id, &stop) {
            return Some(cmd);
        }
    }
    None
}

pub(crate) fn arm_for_audio(
    api: &HidApi,
    audio: &HidDevice,
    pid: u16,
    stop: &AtomicBool,
) -> Option<HidDevice> {
    let container = container_id(audio)?;
    for path in find_command_paths(api, Some(pid)) {
        if stop.load(Ordering::SeqCst) {
            return None;
        }
        let Some(device) = open_related(api, &path, container) else {
            continue;
        };
        if arm_existing_until(&device, stop) {
            return Some(device);
        }
    }
    None
}

pub struct Connected {
    pub audio: HidDevice,
    pub cmd: HidDevice,
    pub control: Option<HidDevice>,
    pub consumer: Option<HidDevice>, // Consumer Control, 读 0x0C 按键事件
    pub battery: Option<HidDevice>,  // 电池状态接口 (0xFFA0 usage=0x0002, 被动上报)
    pub path: String,
    pub pid: u16,
    pub product_string: String,
}

/// 发送一条 AI 键配置报告 (内部辅助)。
fn send_ai_report(
    control: &HidDevice,
    mask: u8,
    enable: u8,
    bw_short: u8,
    bw_long: u8,
    fw_short: u8,
    fw_long: u8,
) -> bool {
    let report = build_ai_report(mask, enable, bw_short, bw_long, fw_short, fw_long);
    match control.write(&report) {
        Ok(n) if n == report.len() => true,
        Ok(n) => {
            log::warn!("AI 配置报告写入不完整: {n}/{}", report.len());
            false
        }
        Err(e) => {
            log::warn!("AI 配置报告写入失败: {e}");
            false
        }
    }
}

fn build_ai_report(
    mask: u8,
    enable: u8,
    bw_short: u8,
    bw_long: u8,
    fw_short: u8,
    fw_long: u8,
) -> [u8; 64] {
    // 与已成功握手的命令通道使用相同的 64 字节报告长度。
    let mut report = [0u8; 64];
    report[0] = 0x0b;
    report[1] = 0x55;
    report[2] = 0x1a;
    report[3] = mask;
    report[4] = enable;
    report[5] = 0x01;
    let payload: [u8; 22] = [
        0, 0, 0x02, 0, 0, 0x04, 0, 0, 0x08, bw_short, bw_long, 0x10, fw_short, fw_long, 0x20, 0, 0,
        0x40, 0, 0, 0x80, 0,
    ];
    for (i, b) in payload.iter().enumerate() {
        report[6 + i] = *b;
    }
    report
}

/// 设置 AI 键: fwd=true 启用前进键AI, bwd=true 启用后退键AI。
/// 混合用途时先明确禁用另一键, 清除 ARM 或先前配置留下的 AI 状态。
/// 全禁 (fwd=false, bwd=false) 用于停止时恢复默认前进/后退。
pub fn set_ai_keys(control: &HidDevice, fwd: bool, bwd: bool) -> bool {
    configure_ai_keys(fwd, bwd, |mask, enable, bs, bl, fs, fl| {
        send_ai_report(control, mask, enable, bs, bl, fs, fl)
    })
}

fn configure_ai_keys(
    fwd: bool,
    bwd: bool,
    mut send: impl FnMut(u8, u8, u8, u8, u8, u8) -> bool,
) -> bool {
    match (fwd, bwd) {
        (false, false) => {
            // 停止: 禁用全部 AI 键, 恢复默认 (bwShort=1,bwLong=1, fwShort=2,fwLong=2)
            send(0x18, 0x00, 1, 1, 2, 2)
        }
        (true, true) => {
            // 两键都启用 AI: 短按保持默认 (bw=1, fw=2), 长按=语音 (0)。
            // 与激活序列 (ARM) 的行为字节一致, 保证短按功能任何情况下都不变。
            send(0x18, 0x01, 1, 0, 2, 0)
        }
        (true, false) => {
            // 仅前进=AI (mask=0x10): 前进短按默认(2)/长按语音(0), 后退完全默认 (1,1)
            send(0x08, 0x00, 1, 1, 2, 0) && send(0x10, 0x01, 1, 1, 2, 0)
        }
        (false, true) => {
            // 仅后退=AI (mask=0x08): 后退短按默认(1)/长按语音(0), 前进完全默认 (2,2)
            send(0x10, 0x00, 1, 0, 2, 2) && send(0x08, 0x01, 1, 0, 2, 2)
        }
    }
}

pub fn ai_on(control: &HidDevice) -> bool {
    set_ai_keys(control, true, true)
}
pub fn ai_off(control: &HidDevice) -> bool {
    set_ai_keys(control, false, false)
}

/// 打开鼠标音频接口 + 命令通道。返回连接元组; 全部失败返回 None。
/// log: 可选诊断回调。
pub fn connect_audio(
    api: &HidApi,
    wired_pids: &HashSet<u16>,
    wireless_pids: &HashSet<u16>,
    exclude_path: Option<&str>,
    debug: bool,
    log: &dyn Fn(&str),
) -> Option<Connected> {
    let candidates = priority_order(api, wired_pids, wireless_pids, exclude_path);
    if candidates.is_empty() {
        log("未找到受支持的 AJ200 系列鼠标音频 HID 接口 (usage_page=0xFFAA)。请确认鼠标已连接(无线接收器或数据线), 且型号在支持列表内。");
    }
    let stop = AtomicBool::new(false);
    candidates
        .iter()
        .find_map(|candidate| connect_candidate(api, candidate, &stop, debug, log))
}

fn related_interface(
    api: &HidApi,
    pid: u16,
    container: [u8; 16],
    page: u16,
    usage: Option<u16>,
) -> Option<HidDevice> {
    api.device_list()
        .filter(|device| {
            device.vendor_id() == VID
                && device.product_id() == pid
                && device.usage_page() == page
                && usage.is_none_or(|value| device.usage() == value)
        })
        .find_map(|device| open_related(api, device.path().to_string_lossy().as_ref(), container))
}

pub(crate) fn consumer_for_audio(api: &HidApi, audio: &HidDevice, pid: u16) -> Option<HidDevice> {
    related_interface(api, pid, container_id(audio)?, 0x000C, Some(0x0001))
}

pub(crate) fn connect_candidate(
    api: &HidApi,
    candidate: &AjazzDevice,
    stop: &AtomicBool,
    debug: bool,
    log: &dyn Fn(&str),
) -> Option<Connected> {
    if stop.load(Ordering::SeqCst) {
        return None;
    }
    // 先取得音频与同一物理设备的接口, 再执行会改变 AI 配置的握手。
    let audio = match open_by_path(api, &candidate.path) {
        Some(device) => device,
        None => {
            log(&format!(
                "PID={:04X} 音频接口打开失败",
                candidate.product_id
            ));
            return None;
        }
    };
    let container = match container_id(&audio) {
        Some(id) => id,
        None => {
            log(&format!(
                "PID={:04X} 无法确定物理设备身份, 已跳过以避免控制其他鼠标",
                candidate.product_id
            ));
            return None;
        }
    };
    let related =
        |page, usage| related_interface(api, candidate.product_id, container, page, usage);
    let control = related(0xFFA0, None);
    let consumer = related(0x000C, Some(0x0001));
    let battery = related(0xFFA0, Some(0x0002));
    if debug {
        if control.is_none() {
            log("警告: 同设备 control 接口 (0xFFA0) 不可用, AI 配置将使用命令通道");
        }
        if consumer.is_none() {
            log("警告: 同设备 Consumer Control 接口 (0x0C) 不可用, 可能收不到按键事件");
        }
        if battery.is_none() {
            log("提示: 同设备电池接口 (0xFFA0/0x0002) 不可用, 本链路不显示电量");
        }
    }
    let cmd = match arm_for_audio(api, &audio, candidate.product_id, stop) {
        Some(device) => device,
        None => {
            if !stop.load(Ordering::SeqCst) {
                log(&format!(
                    "PID={:04X} 同设备命令通道握手失败",
                    candidate.product_id
                ));
            }
            return None;
        }
    };
    if debug {
        log(&format!(
            "已选定音频链路: PID={:04X} {} 路径={}",
            candidate.product_id, candidate.product_string, candidate.path
        ));
    }
    Some(Connected {
        audio,
        cmd,
        control,
        consumer,
        battery,
        path: candidate.path.clone(),
        pid: candidate.product_id,
        product_string: candidate.product_string.clone(),
    })
}

/// 返回当前真实在线的音频链路 (基于激活握手确认); 都不在线返回 None。
/// 注意: 会向固件写 8 包 ARM 序列 (每包 20ms + 最长 300ms 应答等待),
/// 最坏阻塞 2.5s 并可能让鼠标固件忙到光标卡死, 禁止在主循环周期探测里调用。
/// 周期探测请用 `best_light_link` (纯枚举, 零写入); 本函数仅保留给排错/兼容。
pub fn live_link(
    api: &HidApi,
    wired_pids: &HashSet<u16>,
    wireless_pids: &HashSet<u16>,
) -> Option<AjazzDevice> {
    priority_order(api, wired_pids, wireless_pids, None)
        .into_iter()
        .find(|d| {
            open_by_path(api, &d.path)
                .and_then(|audio| arm_for_audio(api, &audio, d.product_id, &AtomicBool::new(false)))
                .is_some()
        })
}

/// 轻量最优链路: 纯本机枚举, 不写固件、不阻塞, 供主循环周期探测用。
/// 真正的掉线(固件假死)由音频 read 错误分支覆盖, 那里才会重连并重握手。
pub fn best_light_link(
    api: &HidApi,
    wired_pids: &HashSet<u16>,
    wireless_pids: &HashSet<u16>,
) -> Option<AjazzDevice> {
    priority_order(api, wired_pids, wireless_pids, None)
        .into_iter()
        .next()
}

/// 解析电池状态上报报告 [0x0A, 0x13, ...]:
///   buf[17] = 充电标志 (1=充电中)
///   buf[18] = 电量百分比
///   buf[20] = 无线连接标志 (1=无线)
/// 返回 (电量%, 是否充电中); 非电池报告返回 None。
pub fn parse_battery(buf: &[u8]) -> Option<(u8, bool)> {
    if buf.len() > 20 && buf[0] == 0x0A && buf[1] == 0x13 {
        let pct = buf[18];
        if pct <= 100 {
            Some((pct, buf[17] == 1))
        } else {
            None // 255 = 未知电量, 不误报为 100%
        }
    } else {
        None
    }
}

/// 打印所有 HID 设备, 重点标注 AJAZZ (VID=363C) 与音频 usage_page (0xFFAA)。
/// 移植自 Python 的 list_hid(), 用于插线后确认鼠标的真实 VID/PID/音频接口。
pub fn list_hid(log: &dyn Fn(&str)) {
    let api = match HidApi::new() {
        Ok(a) => a,
        Err(e) => {
            log(&format!("初始化 HID 失败: {}", e));
            return;
        }
    };
    log("HID 设备清单 (VID PID  接口  usage_page  厂商/产品):");
    for d in api.device_list() {
        let vid = d.vendor_id();
        let pid = d.product_id();
        let up = d.usage_page();
        let iface = d.interface_number();
        let manu = d.manufacturer_string().unwrap_or("");
        let prod = d.product_string().unwrap_or("");
        let mut mark = String::new();
        if vid == VID {
            mark.push_str("  <== AJAZZ");
            if let Some(desc) = devices::describe_pid(pid) {
                mark.push_str(&format!("  [{}]", desc));
            } else {
                mark.push_str("  [不支持的PID]");
            }
            let cl = classify_link(prod, &HashSet::new(), &HashSet::new(), pid);
            if cl == "wired" {
                mark.push_str("  [有线]");
            } else if cl == "wireless" {
                mark.push_str("  [无线]");
            }
        }
        if up == AUDIO_USAGE_PAGE {
            mark.push_str("  [音频接口]");
        }
        log(&format!(
            "  {:04X} {:04X}   #{:>3}  0x{:04X}  {} {}{}",
            vid, pid, iface, up, manu, prod, mark
        ));
    }
    log("");
    log("提示: 音频接口需 usage_page=0xFFAA。若插线后看不到 AJAZZ 或没有该接口,");
    log("说明此鼠标有线的 USB 未暴露语音 HID (硬件限制), 只能无线用语音。");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_report_matches_successful_arm_command_format() {
        let report = build_ai_report(0x18, 1, 1, 0, 2, 0);
        assert_eq!(report, *build_arm_seq().last().unwrap());
        let disabled = build_ai_report(0x18, 0, 1, 1, 2, 2);
        assert_eq!(&disabled[..6], &[0x0b, 0x55, 0x1a, 0x18, 0, 1]);
        assert!(disabled[28..].iter().all(|byte| *byte == 0));
    }

    #[test]
    fn ai_configuration_replaces_armed_and_previous_states() {
        for initial in [0, 0x08, 0x10, 0x18] {
            for (fwd, bwd, expected) in [
                (false, false, 0),
                (true, false, 0x10),
                (false, true, 0x08),
                (true, true, 0x18),
            ] {
                let mut enabled = initial;
                let mut reports = Vec::new();
                assert!(configure_ai_keys(
                    fwd,
                    bwd,
                    |mask, enable, bs, bl, fs, fl| {
                        if enable == 0 {
                            enabled &= !mask;
                        } else {
                            enabled |= mask;
                        }
                        reports.push((mask, enable, bs, bl, fs, fl));
                        true
                    }
                ));
                assert_eq!(enabled, expected);
                if fwd != bwd {
                    assert_eq!(reports.len(), 2);
                    assert_eq!(reports[0].1, 0);
                    assert_eq!(reports[1].1, 1);
                }
                let (_, _, bs, bl, fs, fl) = *reports.last().unwrap();
                assert_eq!((bs, fs), (1, 2));
                assert_eq!(bl, if bwd { 0 } else { 1 });
                assert_eq!(fl, if fwd { 0 } else { 2 });
            }
        }
    }

    #[test]
    fn ai_configuration_stops_after_failed_disable() {
        for (fwd, bwd) in [(true, false), (false, true)] {
            let mut calls = 0;
            assert!(!configure_ai_keys(fwd, bwd, |_, _, _, _, _, _| {
                calls += 1;
                false
            }));
            assert_eq!(calls, 1);
            let mut calls = 0;
            assert!(!configure_ai_keys(fwd, bwd, |_, _, _, _, _, _| {
                calls += 1;
                calls == 1
            }));
            assert_eq!(calls, 2);
        }
    }

    #[test]
    fn matches_only_known_physical_containers() {
        assert!(same_container(Some([1; 16]), Some([1; 16])));
        assert!(!same_container(Some([1; 16]), Some([2; 16])));
        assert!(!same_container(None, None));
        assert!(!same_container(Some([1; 16]), None));
        assert!(!same_container(Some([0; 16]), Some([0; 16])));
    }

    #[test]
    fn cancelled_wait_returns_without_waiting() {
        let stop = AtomicBool::new(true);
        assert!(!wait_or_stop(&stop, Duration::from_secs(60)));
        stop.store(false, Ordering::SeqCst);
        assert!(wait_or_stop(&stop, Duration::ZERO));
    }

    #[test]
    fn activation_failure_rolls_back_once() {
        let stop = AtomicBool::new(false);
        let mut packets = 0;
        let mut rollbacks = 0;
        assert!(!run_arm_sequence(
            &stop,
            |packet| {
                packets += 1;
                packet[1] != 0x55
            },
            || rollbacks += 1
        ));
        assert_eq!(packets, 8);
        assert_eq!(rollbacks, 1);
    }

    #[test]
    fn cancellation_after_activation_rolls_back() {
        let stop = AtomicBool::new(false);
        let mut rollbacks = 0;
        assert!(!run_arm_sequence(
            &stop,
            |packet| {
                if packet[1] == 0x55 {
                    stop.store(true, Ordering::SeqCst);
                }
                true
            },
            || rollbacks += 1
        ));
        assert_eq!(rollbacks, 1);
    }

    #[test]
    fn cancelled_handshake_never_writes() {
        let stop = AtomicBool::new(true);
        assert!(!run_arm_sequence(
            &stop,
            |_| panic!("cancelled handshake wrote a packet"),
            || panic!("no activation to roll back")
        ));
    }

    #[test]
    fn successful_handshake_does_not_roll_back() {
        let stop = AtomicBool::new(false);
        let mut packets = 0;
        assert!(run_arm_sequence(
            &stop,
            |_| {
                packets += 1;
                true
            },
            || panic!("successful activation rolled back")
        ));
        assert_eq!(packets, 8);
    }

    #[test]
    fn battery_parse_ok() {
        let mut buf = [0u8; 64];
        buf[0] = 0x0A;
        buf[1] = 0x13;
        buf[17] = 1; // 充电中
        buf[18] = 80;
        buf[20] = 1; // 无线
        assert_eq!(parse_battery(&buf), Some((80, true)));
    }

    #[test]
    fn battery_parse_rejects_unknown_value() {
        let mut buf = [0u8; 64];
        buf[0] = 0x0A;
        buf[1] = 0x13;
        buf[18] = 0xFF; // 255 = 未知电量, 不应误报为 100%
        assert_eq!(parse_battery(&buf), None);
    }

    #[test]
    fn battery_parse_non_report() {
        assert_eq!(parse_battery(&[0u8; 64]), None);
        assert_eq!(parse_battery(&[0x0A, 0x13]), None); // 长度不足
    }
}
