//! 联动热键: 按住鼠标语音键时, 合成一次键盘按键 (SendInput 扫描码), 与目标软件天然同步。
//!
//! 两种注入后端:
//! - `sendinput` (默认): 用 Windows `SendInput` 合成扫描码。系统会把它翻译成对应 VK
//!   (如右 Alt=VK_RMENU)。绝大多数软件 (豆包等) 在 LL hook 层就能收到。
//! - `interception`: 内核驱动方式, 能穿透 Raw Input 监听 (需要安装 Interception 驱动 +
//!   把 interception.dll 放到 exe 同目录)。部分用 Raw Input 监听热键的软件 (输入法/Discord)
//!   识别不到模拟按键时换它。
//!
//! 移植自 Python 的 HotKey / HotKeyInterception 与 HOTKEYS 表。

/// 可选热键名列表 (供 GUI 下拉选择)。
pub const HOTKEY_NAMES: &[&str] = &[
    "L_alt",
    "R_alt",
    "R_ctrl",
    "R_shift",
    "f9",
    "f10",
    "space",
    "grave",
    "capslock",
    "R_alt+space",
    "R_alt+R_shift",
    "R_alt+R_ctrl",
];

/// 单键名 -> (Set-1 扫描码, 是否扩展键)。与 Python HOTKEYS 表一一对应。
/// 同时兼容旧名 (left_alt/right_alt 等) 和新缩写 (L_alt/R_alt 等)。
fn single_scan(name: &str) -> Option<(u8, bool)> {
    let v = match name {
        "L_alt" | "left_alt" => (0x38, false),
        "R_alt" | "right_alt" => (0x38, true),
        "R_ctrl" | "right_ctrl" => (0x1D, true),
        "R_shift" | "right_shift" => (0x36, false),
        "f9" => (0x43, false),
        "f10" => (0x44, false),
        "space" => (0x39, false),
        "grave" => (0x29, false),
        "capslock" => (0x3A, false),
        _ => return None,
    };
    Some(v)
}

/// 名称 -> 扫描码列表 (支持 "+" 分隔的组合键)。
pub fn hotkey_scans(name: &str) -> Option<Vec<(u8, bool)>> {
    let parts: Vec<&str> = name.split('+').collect();
    let mut result = Vec::with_capacity(parts.len());
    for p in &parts {
        result.push(single_scan(p.trim())?);
    }
    if result.is_empty() {
        None
    } else {
        Some(result)
    }
}

/// 兼容旧接口: 单键查询。
pub fn hotkey_scan(name: &str) -> Option<(u8, bool)> {
    single_scan(name)
}

enum Backend {
    SendInput,
    #[cfg(windows)]
    Interception(InterceptionCtx),
    #[cfg(test)]
    Mock(Box<dyn FnMut(u8, bool, bool) -> bool + Send>),
}

impl Backend {
    fn inject(&mut self, scan: u8, extended: bool, keyup: bool) -> bool {
        match self {
            Self::SendInput => send_scan(scan, extended, keyup),
            #[cfg(windows)]
            Self::Interception(ctx) => ctx.inject(scan, extended, keyup),
            #[cfg(test)]
            Self::Mock(send) => send(scan, extended, keyup),
        }
    }
}

/// 只跟踪成功按下且尚未成功释放的键，离开作用域时再次尝试释放。
pub struct HotKey {
    scans: Vec<(u8, bool)>,
    held: Vec<(u8, bool)>,
    // 即使所有键都释放失败，也不能把它当作一次正常的按住。
    release_pending: bool,
    backend: Backend,
}

impl HotKey {
    /// 按名称与驱动创建。driver: "sendinput" | "interception"。
    /// 支持组合键名如 "right_alt+space"。
    pub fn new(name: &str, driver: &str) -> anyhow::Result<Self> {
        let scans = hotkey_scans(name)
            .ok_or_else(|| anyhow::anyhow!("未知热键名: {} (可选: {:?})", name, HOTKEY_NAMES))?;
        let backend = match driver {
            #[cfg(windows)]
            "interception" => Backend::Interception(InterceptionCtx::new()?),
            #[cfg(not(windows))]
            "interception" => anyhow::bail!("Interception 仅支持 Windows"),
            _ => Backend::SendInput,
        };
        Ok(Self::with_backend(scans, backend))
    }

    fn with_backend(scans: Vec<(u8, bool)>, backend: Backend) -> Self {
        Self {
            held: Vec::with_capacity(scans.len()),
            scans,
            release_pending: false,
            backend,
        }
    }

    /// 完整按住时返回 true。上次释放失败时须先调用 try_release 清理。
    pub fn try_press(&mut self) -> bool {
        if self.is_down() {
            return !self.release_pending;
        }
        for &(scan, extended) in &self.scans {
            if !self.backend.inject(scan, extended, false) {
                self.try_release();
                return false;
            }
            self.held.push((scan, extended));
        }
        true
    }

    pub fn press(&mut self) {
        self.try_press();
    }

    /// 逆序释放，单个键失败也继续清理其余键。返回 false 时可安全重试。
    pub fn try_release(&mut self) -> bool {
        for i in (0..self.held.len()).rev() {
            let (scan, extended) = self.held[i];
            if self.backend.inject(scan, extended, true) {
                self.held.remove(i);
            }
        }
        self.release_pending = !self.held.is_empty();
        !self.release_pending
    }

    pub fn release(&mut self) {
        self.try_release();
    }

    /// 包括组合键中仅部分按键仍待释放的情况。
    pub fn is_down(&self) -> bool {
        !self.held.is_empty()
    }

    /// 仅从空闲状态短按，按下和释放均成功才返回 true。
    pub fn try_tap(&mut self) -> bool {
        if self.is_down() || !self.try_press() {
            return false;
        }
        std::thread::sleep(std::time::Duration::from_millis(30));
        self.try_release()
    }

    pub fn tap(&mut self) {
        self.try_tap();
    }

    /// 退出前尝试抬起，失败的键由 Drop 再次尝试。
    pub fn close(&mut self) {
        self.release();
    }
}

impl Drop for HotKey {
    fn drop(&mut self) {
        self.release();
    }
}

// ----------------------------------------------------------------------------
// SendInput 后端 (Windows)
// ----------------------------------------------------------------------------

#[cfg(windows)]
fn send_scan(scancode: u8, extended: bool, keyup: bool) -> bool {
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS, VIRTUAL_KEY,
    };

    const F_SCANCODE: u32 = 0x0008;
    const F_EXTENDED: u32 = 0x0001;
    const F_KEYUP: u32 = 0x0002;

    let mut flags = F_SCANCODE;
    if extended {
        flags |= F_EXTENDED;
    }
    if keyup {
        flags |= F_KEYUP;
    }

    let input = INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: VIRTUAL_KEY(0),
                wScan: scancode as u16,
                dwFlags: KEYBD_EVENT_FLAGS(flags),
                time: 0,
                dwExtraInfo: 0,
            },
        },
    };
    let sent = unsafe {
        SendInput(
            std::slice::from_ref(&input),
            std::mem::size_of::<INPUT>() as i32,
        )
    };
    if sent != 1 {
        let error = std::io::Error::last_os_error();
        log::warn!("SendInput 失败: scan={scancode:#04x} extended={extended} keyup={keyup} sent={sent} error={error}");
    }
    sent == 1
}

#[cfg(not(windows))]
fn send_scan(_scancode: u8, _extended: bool, _keyup: bool) -> bool {
    false
}

// 自动回车保持原来的即时释放，失败时只补抬键，绝不重发按下事件。
fn send_enter(ctrl: bool, backend: Backend) {
    let scans = if ctrl {
        vec![(0x1D, false), (0x1C, false)]
    } else {
        vec![(0x1C, false)]
    };
    let mut key = HotKey::with_backend(scans, backend);
    if key.try_press() {
        key.release();
    }
}

/// 注入一个 Enter 键 (按下+释放)。
pub fn inject_enter() {
    send_enter(false, Backend::SendInput);
}

/// 注入 Ctrl+Enter (按下 Ctrl → 按下 Enter → 释放 Enter → 释放 Ctrl)。
pub fn inject_ctrl_enter() {
    send_enter(true, Backend::SendInput);
}

// ----------------------------------------------------------------------------
// Interception 内核驱动后端 (Windows, 可选)
// ----------------------------------------------------------------------------

#[cfg(windows)]
type SendStroke = unsafe extern "C" fn(*mut std::os::raw::c_void, i32, *mut u8, u32) -> i32;
#[cfg(windows)]
type DestroyCtx = unsafe extern "C" fn(*mut std::os::raw::c_void);

#[cfg(windows)]
struct InterceptionCtx {
    lib: libloading::Library,
    ctx: *mut std::os::raw::c_void,
    device: i32,
    send: SendStroke,
    destroy: DestroyCtx,
}

#[cfg(windows)]
unsafe impl Send for InterceptionCtx {}

#[cfg(windows)]
impl InterceptionCtx {
    fn new() -> anyhow::Result<Self> {
        let lib = load_interception_dll().map_err(|e| {
            anyhow::anyhow!(
                "找不到 interception.dll: {} (需安装 Interception 驱动并放到 exe 同目录)",
                e
            )
        })?;

        type CreateCtx = unsafe extern "C" fn() -> *mut std::os::raw::c_void;

        // 先确认销毁和发送符号可用，避免创建无法清理或无法发送的上下文。
        let destroy = unsafe { *lib.get::<DestroyCtx>(b"interception_destroy_context")? };
        let send = unsafe { *lib.get::<SendStroke>(b"interception_send")? };
        let create: libloading::Symbol<CreateCtx> = unsafe {
            lib.get(b"interception_create_context")
                .map_err(|e| anyhow::anyhow!("interception 符号缺失: {}", e))?
        };
        let ctx = unsafe { create() };
        if ctx.is_null() {
            return Err(anyhow::anyhow!(
                "Interception 上下文创建失败 (驱动未安装或未重启?)"
            ));
        }

        // 立即交给 Drop，后续符号解析或设备选择失败时也会先销毁上下文再卸载 DLL。
        Self {
            lib,
            ctx,
            device: 0,
            send,
            destroy,
        }
        .bind_keyboard()
    }

    fn bind_keyboard(mut self) -> anyhow::Result<Self> {
        type IsKb = unsafe extern "C" fn(i32) -> i32;
        type IsInvalid = unsafe extern "C" fn(i32) -> i32;
        type GetHwid = unsafe extern "C" fn(*mut std::os::raw::c_void, i32, *mut u16, u32) -> u32;

        let lib = &self.lib;
        // 选键盘设备: 优先 AJAZZ 鼠标自带的键盘接口, 否则第一个非虚拟实体键盘。
        let is_kb: libloading::Symbol<IsKb> = unsafe { lib.get(b"interception_is_keyboard")? };
        let is_invalid: libloading::Symbol<IsInvalid> =
            unsafe { lib.get(b"interception_is_invalid")? };
        let get_hwid: libloading::Symbol<GetHwid> =
            unsafe { lib.get(b"interception_get_hardware_id")? };

        let mut best = 0i32;
        let mut fallback = 0i32;
        for dev in 1..11 {
            if unsafe { is_invalid(dev) } != 0 || unsafe { is_kb(dev) } == 0 {
                continue;
            }
            let mut buf = [0u16; 512];
            let n = unsafe { get_hwid(self.ctx, dev, buf.as_mut_ptr(), 512) };
            if n == 0 {
                continue;
            }
            let hwid: String = buf[..(n as usize).min(buf.len())]
                .iter()
                .map(|&c| char::from_u32(c as u32).unwrap_or('\0'))
                .collect();
            if hwid.contains("VID_363C") {
                best = dev;
                break;
            }
            if fallback == 0 && !hwid.contains("GVInput") {
                fallback = dev;
            }
        }
        let device = if best != 0 { best } else { fallback };
        if device == 0 {
            return Err(anyhow::anyhow!("Interception 找不到可用键盘设备"));
        }
        self.device = device;
        Ok(self)
    }

    fn inject(&self, scancode: u8, extended: bool, keyup: bool) -> bool {
        // InterceptionKeyStroke: code(u16) state(u16) information(u32); 缓冲 20 字节 (与鼠标 stroke 同尺寸)。
        // 注意 scancode 是 u8, 但 Interception 的 code 字段是 u16 (小端), 必须 cast 成 u16 再 to_le_bytes
        // (否则 1 字节拷给 2 字节切片 → panic)。
        let state = (if keyup { 0x01 } else { 0x00 }) | (if extended { 0x02 } else { 0x00 });
        let mut buf = [0u8; 20];
        buf[0..2].copy_from_slice(&(scancode as u16).to_le_bytes());
        buf[2..4].copy_from_slice(&(state as u16).to_le_bytes());
        let sent = unsafe { (self.send)(self.ctx, self.device, buf.as_mut_ptr(), 1) };
        if sent != 1 {
            log::warn!("Interception 发送失败: device={} scan={scancode:#04x} extended={extended} keyup={keyup} sent={sent}", self.device);
        }
        sent == 1
    }
}

#[cfg(windows)]
impl Drop for InterceptionCtx {
    fn drop(&mut self) {
        unsafe { (self.destroy)(self.ctx) };
    }
}

#[cfg(windows)]
fn load_interception_dll() -> std::io::Result<libloading::Library> {
    // 与 GUI 启动前的检查使用同一位置，加载失败时不搜索工作目录。
    let path = std::env::current_exe()?.with_file_name("interception.dll");
    unsafe { libloading::Library::new(path) }.map_err(std::io::Error::other)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    // (扫描码, 扩展键, 抬起)。保留事件记录到 HotKey 销毁之后。
    type Event = (u8, bool, bool);
    type Events = Arc<Mutex<Vec<Event>>>;
    const ALT_DOWN: Event = (0x38, true, false);
    const ALT_UP: Event = (0x38, true, true);
    const SPACE_DOWN: Event = (0x39, false, false);
    const SPACE_UP: Event = (0x39, false, true);
    const CTRL_DOWN: Event = (0x1D, false, false);
    const CTRL_UP: Event = (0x1D, false, true);
    const ENTER_DOWN: Event = (0x1C, false, false);
    const ENTER_UP: Event = (0x1C, false, true);

    fn mock_backend(results: &'static [bool]) -> (Backend, Events) {
        let events = Events::default();
        let log = events.clone();
        let mut results = results.iter().copied();
        let backend = Backend::Mock(Box::new(move |scan, extended, keyup| {
            log.lock().unwrap().push((scan, extended, keyup));
            results.next().unwrap_or(false)
        }));
        (backend, events)
    }

    fn mock_key(name: &str, results: &'static [bool]) -> (HotKey, Events) {
        let (backend, events) = mock_backend(results);
        (
            HotKey::with_backend(hotkey_scans(name).unwrap(), backend),
            events,
        )
    }

    #[test]
    fn repeated_press_and_release_are_idempotent() {
        let (mut key, events) = mock_key("R_alt+space", &[true; 4]);
        key.press();
        assert!(key.try_press());
        assert!(!key.try_tap());
        assert!(key.is_down());
        key.release();
        assert!(key.try_release());
        assert!(!key.is_down());
        assert_eq!(
            *events.lock().unwrap(),
            [ALT_DOWN, SPACE_DOWN, SPACE_UP, ALT_UP]
        );
    }

    #[test]
    fn failed_press_stops_and_rolls_back_only_successful_keys_in_reverse() {
        let (mut key, events) =
            mock_key("R_alt+R_shift+space+f9", &[true, true, false, true, true]);
        assert!(!key.try_press());
        assert!(!key.is_down());
        assert!(key.try_release());
        assert_eq!(
            *events.lock().unwrap(),
            [
                ALT_DOWN,
                (0x36, false, false),
                SPACE_DOWN,
                (0x36, false, true),
                ALT_UP
            ]
        );
    }

    #[test]
    fn failed_rollback_blocks_new_input_until_cleanup() {
        let (mut key, events) = mock_key("R_alt+space", &[true, false, false, true]);
        assert!(!key.try_tap());
        assert!(key.is_down());
        assert!(!key.try_press());
        assert!(!key.try_tap());
        key.close();
        assert!(!key.is_down());
        assert_eq!(
            *events.lock().unwrap(),
            [ALT_DOWN, SPACE_DOWN, ALT_UP, ALT_UP]
        );
    }

    #[test]
    fn failed_release_continues_cleanup_and_retries_only_failed_keys() {
        let (mut key, events) = mock_key("R_alt+space", &[true, true, false, true, true]);
        assert!(key.try_press());
        assert!(!key.try_release());
        assert!(key.is_down());
        assert!(key.try_release());
        assert!(!key.is_down());
        assert_eq!(
            *events.lock().unwrap(),
            [ALT_DOWN, SPACE_DOWN, SPACE_UP, ALT_UP, SPACE_UP]
        );
    }

    #[test]
    fn failed_tap_release_is_not_a_successful_hold_and_drop_retries_it() {
        let (mut key, events) = mock_key("space", &[true, false, true]);
        assert!(!key.try_tap());
        assert!(key.is_down());
        assert!(!key.try_press());
        key.tap();
        drop(key);
        assert_eq!(*events.lock().unwrap(), [SPACE_DOWN, SPACE_UP, SPACE_UP]);
    }

    #[test]
    fn failed_first_key_does_not_send_a_release_or_prevent_a_later_tap() {
        let (mut key, events) = mock_key("space", &[false, true, true]);
        assert!(!key.try_tap());
        assert!(!key.is_down());
        assert!(key.try_tap());
        assert!(!key.is_down());
        assert_eq!(*events.lock().unwrap(), [SPACE_DOWN, SPACE_DOWN, SPACE_UP]);
    }

    #[test]
    fn ctrl_enter_never_falls_back_to_plain_enter_or_repeats_a_press() {
        let (backend, events) = mock_backend(&[false]);
        send_enter(true, backend);
        assert_eq!(*events.lock().unwrap(), [CTRL_DOWN]);

        let (backend, events) = mock_backend(&[true, false, true]);
        send_enter(true, backend);
        assert_eq!(*events.lock().unwrap(), [CTRL_DOWN, ENTER_DOWN, CTRL_UP]);

        let (backend, events) = mock_backend(&[true, true, false, true, true]);
        send_enter(true, backend);
        assert_eq!(
            *events.lock().unwrap(),
            [CTRL_DOWN, ENTER_DOWN, ENTER_UP, CTRL_UP, ENTER_UP]
        );
    }

    #[cfg(windows)]
    #[test]
    fn interception_checks_send_count_and_destroys_context_on_missing_symbols() {
        use std::os::raw::c_void;
        use std::sync::atomic::{AtomicUsize, Ordering};

        static DESTROYS: AtomicUsize = AtomicUsize::new(0);
        unsafe extern "C" fn destroy(_: *mut c_void) {
            DESTROYS.fetch_add(1, Ordering::SeqCst);
        }
        unsafe extern "C" fn send(_: *mut c_void, device: i32, _: *mut u8, _: u32) -> i32 {
            device // 用模拟设备号指定返回值。
        }

        // 测试程序本身不导出 Interception 符号，无需加载驱动 DLL 或访问设备。
        let mut ctx = InterceptionCtx {
            lib: libloading::os::windows::Library::this().unwrap().into(),
            ctx: std::ptr::null_mut(),
            device: 0,
            send,
            destroy,
        };
        for sent in [-1, 0, 1, 2] {
            ctx.device = sent;
            assert_eq!(ctx.inject(0x38, true, false), sent == 1);
        }
        assert!(ctx.bind_keyboard().is_err());
        assert_eq!(DESTROYS.load(Ordering::SeqCst), 1);
    }
}
