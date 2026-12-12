//! 配置: 与 Python 版 mousemic_gui.json 兼容的 JSON schema, 加注册表自启。

use serde::{Deserialize, Deserializer, Serialize};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

// 复用注入端对旧名和组合键的解析，只转换下拉列表中有对应项的热键。
fn deserialize_hotkey<'de, D: Deserializer<'de>>(d: D) -> Result<Option<String>, D::Error> {
    use crate::hotkey::{hotkey_scans, HOTKEY_NAMES};

    let name = Option::<String>::deserialize(d)?;
    if let Some(scans) = name.as_deref().and_then(hotkey_scans) {
        for &canonical in HOTKEY_NAMES {
            if hotkey_scans(canonical).as_ref() == Some(&scans) {
                return Ok(Some(canonical.to_owned()));
            }
        }
    }
    Ok(name)
}

fn default_mode() -> String {
    "play".to_string()
}
fn default_cable() -> String {
    "CABLE Input".to_string()
}
fn default_driver() -> String {
    "sendinput".to_string()
}
fn default_auto_enter_mode() -> String {
    "enter".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    /// 输出模式: "play" = 扬声器试听; "cable" = 转发到虚拟麦克风 (VB-CABLE)。
    pub mode: String,
    /// 虚拟声卡输入设备名, 如 "CABLE Input"。
    pub cable_device: String,
    /// 前进键联动热键名; None或"无" = 不联动。绑定热键时该键 AI(语音)自动启用。
    #[serde(deserialize_with = "deserialize_hotkey")]
    pub hotkey_forward: Option<String>,
    /// 后退键联动热键名; None或"无" = 不联动。绑定热键时该键 AI(语音)自动启用。
    #[serde(deserialize_with = "deserialize_hotkey")]
    pub hotkey_backward: Option<String>,
    /// 前进键 AI 语音开关(独立于热键): true 时即使未绑定联动热键, 长按也触发语音
    /// (纯麦克风, 不注入按键)。绑定热键时隐式启用, 无需置 true。
    #[serde(default)]
    pub ai_fwd: bool,
    /// 后退键 AI 语音开关(独立于热键), 语义同 ai_fwd。
    #[serde(default)]
    pub ai_bwd: bool,
    /// 前进键配合滚轮调系统音量; 与该键的 AI 语音/热键互斥。
    #[serde(default)]
    pub volume_wheel_fwd: bool,
    /// 后退键配合滚轮调系统音量; 与该键的 AI 语音/热键互斥。
    #[serde(default)]
    pub volume_wheel_bwd: bool,
    /// 热键注入方式: "sendinput" | "interception"。
    pub driver: String,
    /// 启动时最小化到托盘 (配合 --autostart / 开机自启使用; 运行中关闭窗口始终收进托盘)。
    pub minimize_to_tray: bool,
    /// 启动 GUI 时自动启动桥接服务。
    pub auto_start_service: bool,
    /// 手动指定"有线" PID 集合 (兜底分类用, 字符串可写 0xED03 或十进制)。
    #[serde(default)]
    pub wired_pids: Vec<String>,
    /// 手动指定"无线" PID 集合。
    #[serde(default)]
    pub wireless_pids: Vec<String>,
    /// 注册表自启状态 (不持久化到 JSON, 单独走注册表)。
    #[serde(skip)]
    pub autostart: bool,
    /// 语音结束后自动按回车: 是否启用。
    #[serde(default)]
    pub auto_enter: bool,
    /// 回车模式: "enter" 或 "ctrl_enter"。
    #[serde(default = "default_auto_enter_mode")]
    pub auto_enter_mode: String,
    /// 语音结束后的延迟 (秒)，缺失时沿用 Config::default 的 0.5。
    pub auto_enter_delay: f64,
    /// Typeless 模式 (前进键): 按住语音键=短按热键, 松开语音键=音频结束后再短按热键。
    #[serde(default)]
    pub typeless_fwd: bool,
    /// Typeless 模式 (后退键)。
    #[serde(default)]
    pub typeless_bwd: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            mode: default_mode(),
            cable_device: default_cable(),
            hotkey_forward: Some("R_alt".to_string()),
            hotkey_backward: None,
            // 默认关闭: 旧配置无此字段 → 保持旧行为(仅绑了热键的键启用语音)。
            // 在 GUI 选择"仅语音(无热键)"时置 true。
            ai_fwd: false,
            ai_bwd: false,
            volume_wheel_fwd: false,
            volume_wheel_bwd: false,
            driver: default_driver(),
            minimize_to_tray: false,
            auto_start_service: false,
            wired_pids: vec![],
            wireless_pids: vec![],
            autostart: false,
            auto_enter: false,
            auto_enter_mode: default_auto_enter_mode(),
            auto_enter_delay: 0.5,
            typeless_fwd: false,
            typeless_bwd: false,
        }
    }
}

impl Config {
    /// 程序所在目录 (打包后为 exe 目录, 否则为源码/工作目录)。
    pub fn app_dir() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn config_path() -> PathBuf {
        Self::app_dir().join("mousemic_gui.json")
    }

    /// 把字符串 PID ("0xED03" / "57003") 解析为 u16 集合。
    pub fn coerce_pids(list: &[String]) -> std::collections::HashSet<u16> {
        list.iter()
            .filter_map(|v| {
                let t = v.trim();
                if let Some(hex) = t.strip_prefix("0x").or_else(|| t.strip_prefix("0X")) {
                    // 显式 0x 前缀 → 十六进制
                    u16::from_str_radix(hex, 16).ok()
                } else {
                    // 无前缀 → 先按十进制; 失败再兜底试十六进制 (兼容旧写法 "ED03")
                    t.parse::<u16>()
                        .ok()
                        .or_else(|| u16::from_str_radix(t, 16).ok())
                }
            })
            .collect()
    }

    pub fn wired_pids(&self) -> std::collections::HashSet<u16> {
        Self::coerce_pids(&self.wired_pids)
    }
    pub fn wireless_pids(&self) -> std::collections::HashSet<u16> {
        Self::coerce_pids(&self.wireless_pids)
    }

    /// 热键名是否"真实绑定"(None 或字面量 "无" 都视为未绑定)。
    fn hotkey_bound(name: &Option<String>) -> bool {
        matches!(name.as_deref(), Some(n) if n != "无")
    }

    /// 前进键 AI(语音)是否启用: 绑定了联动热键, 或独立开关 ai_fwd 开启(仅语音模式)。
    pub fn ai_forward_enabled(&self) -> bool {
        !self.volume_wheel_fwd && (Self::hotkey_bound(&self.hotkey_forward) || self.ai_fwd)
    }

    /// 后退键 AI(语音)是否启用: 绑定了联动热键, 或独立开关 ai_bwd 开启(仅语音模式)。
    pub fn ai_backward_enabled(&self) -> bool {
        !self.volume_wheel_bwd && (Self::hotkey_bound(&self.hotkey_backward) || self.ai_bwd)
    }

    pub fn load() -> Config {
        Self::load_checked().0
    }

    pub(crate) fn load_checked() -> (Config, bool) {
        let mut source = CONFIG_SOURCE.lock().unwrap();
        let mut cfg = source.load(&Self::config_path());
        let ready = matches!(*source, ConfigSource::Ready);
        drop(source);
        cfg.autostart = is_autostart_on();
        (cfg, ready)
    }

    pub fn save(&self) -> io::Result<()> {
        let path = Self::config_path();
        let result = CONFIG_SOURCE.lock().unwrap().save(&path, self);
        if let Err(e) = &result {
            log::warn!("配置保存失败 ({}): {e}", path.display());
        }
        result
    }
}

// GUI 从控件重新构造 Config，读取失败的保护状态必须独立于 Config 实例。
static CONFIG_SOURCE: Mutex<ConfigSource> = Mutex::new(ConfigSource::Ready);

enum ConfigSource {
    Ready,
    ReadFailed,
    Malformed(String),
}

fn read_config(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

impl ConfigSource {
    fn load(&mut self, path: &Path) -> Config {
        *self = Self::Ready;
        match read_config(path) {
            Ok(None) => Config::default(),
            Ok(Some(text)) => match serde_json::from_str(&text) {
                Ok(cfg) => cfg,
                Err(e) => {
                    *self = Self::Malformed(text);
                    log::warn!(
                        "配置解析失败 ({}): {e}，暂用默认设置，保存前将备份原件",
                        path.display()
                    );
                    Config::default()
                }
            },
            Err(e) => {
                *self = Self::ReadFailed;
                log::warn!(
                    "配置读取失败 ({}): {e}，暂用默认设置，重新加载前禁止覆盖",
                    path.display()
                );
                Config::default()
            }
        }
    }

    fn save(&mut self, path: &Path, cfg: &Config) -> io::Result<()> {
        if matches!(self, Self::ReadFailed) {
            return Err(io::Error::other("配置读取失败，请检查文件后重启程序再保存"));
        }
        let json = serde_json::to_vec_pretty(cfg).map_err(io::Error::other)?;
        // 保存时重新读取，避免覆盖已修复的原件或在加载后变得不可读的文件。
        if let Some(text) = read_config(path)? {
            if let Self::Malformed(original) = self {
                if *original != text {
                    return Err(io::Error::other(
                        "损坏的配置文件已被修改，请重启程序重新加载",
                    ));
                }
            }
            if let Err(e) = serde_json::from_str::<Config>(&text) {
                let backup = write_sibling(path, "bak", text.as_bytes())?;
                log::warn!("配置解析失败 ({e})，原件已备份至 {}", backup.display());
            }
        }
        let temp = write_sibling(path, "tmp", &json)?;
        // 同目录 rename 在 Windows 使用 MoveFileExW(REPLACE_EXISTING)，无需先删除目标。
        if let Err(e) = fs::rename(&temp, path) {
            let _ = fs::remove_file(temp);
            return Err(e);
        }
        *self = Self::Ready;
        Ok(())
    }
}

// 临时文件和备份均独占创建，绝不截断上次运行遗留的文件。
fn write_sibling(path: &Path, suffix: &str, bytes: &[u8]) -> io::Result<PathBuf> {
    for n in 0..1000 {
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}.{n}.{suffix}", std::process::id()));
        let sibling = PathBuf::from(name);
        let mut file = match File::create_new(&sibling) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        if let Err(e) = result {
            let _ = fs::remove_file(&sibling);
            return Err(e);
        }
        return Ok(sibling);
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "配置文件旁的临时或备份文件过多",
    ))
}

#[cfg(any(windows, test))]
fn matches_autostart(command: &str, exe: &Path) -> bool {
    let command = command.trim_matches([' ', '\t']);
    let (program, args) = if let Some(quoted) = command.strip_prefix('"') {
        let Some((program, rest)) = quoted.split_once('"') else {
            return false;
        };
        (program, rest.strip_prefix([' ', '\t']))
    } else {
        let Some((program, rest)) = command.split_once([' ', '\t']) else {
            return false;
        };
        (program, Some(rest))
    };
    exe.to_str()
        .is_some_and(|path| program.eq_ignore_ascii_case(path))
        && args.is_some_and(|args| args.trim_start_matches([' ', '\t']) == "--autostart")
}

#[cfg(windows)]
mod registry {
    use winreg::enums::*;
    use winreg::RegKey;

    const REG_KEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
    const REG_NAME: &str = "MouseMic";

    pub fn set_autostart(enable: bool) -> std::io::Result<()> {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let key = hkcu
            .open_subkey_with_flags(REG_KEY, KEY_SET_VALUE)
            .or_else(|_| {
                hkcu.create_subkey_with_flags(REG_KEY, KEY_SET_VALUE)
                    .map(|(k, _)| k)
            })?;
        if enable {
            // 打包后直接跑 exe 自身; 开发模式用 pythonw 跑脚本由 GUI 决定, 这里统一用 exe 路径。
            let exe = std::env::current_exe().map_err(std::io::Error::other)?;
            let val = format!("\"{}\" --autostart", exe.display());
            key.set_value(REG_NAME, &val)
        } else {
            match key.delete_value(REG_NAME) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            }
        }
    }

    pub fn is_autostart_on() -> bool {
        let hkcu = RegKey::predef(HKEY_CURRENT_USER);
        let command = hkcu
            .open_subkey_with_flags(REG_KEY, KEY_QUERY_VALUE)
            .and_then(|key| key.get_value::<String, _>(REG_NAME));
        match command {
            Ok(command) => match std::env::current_exe() {
                Ok(exe) => super::matches_autostart(&command, &exe),
                Err(e) => {
                    log::warn!("无法获取当前程序路径，不能确认开机自启状态: {e}");
                    false
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                log::warn!("无法读取开机自启状态: {e}");
                false
            }
        }
    }
}

#[cfg(not(windows))]
mod registry {
    pub fn set_autostart(_enable: bool) -> std::io::Result<()> {
        Ok(())
    }
    pub fn is_autostart_on() -> bool {
        false
    }
}

pub use registry::{is_autostart_on, set_autostart};

#[cfg(test)]
mod tests {
    use super::*;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            use std::sync::atomic::{AtomicUsize, Ordering};
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            loop {
                let n = NEXT.fetch_add(1, Ordering::Relaxed);
                let dir = std::env::temp_dir()
                    .join(format!("mousemic-config-{}-{n}", std::process::id()));
                match fs::create_dir(&dir) {
                    Ok(()) => return Self(dir),
                    Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("{e}"),
                }
            }
        }

        fn path(&self) -> PathBuf {
            self.0.join("settings.json")
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn legacy_hotkeys_and_delay_defaults() {
        let empty: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(empty.hotkey_forward.as_deref(), Some("R_alt"));
        assert_eq!(empty.auto_enter_delay, 0.5);
        for (old, expected) in [
            ("left_alt", "L_alt"),
            ("right_alt", "R_alt"),
            ("right_ctrl", "R_ctrl"),
            ("right_shift", "R_shift"),
            ("right_alt + space", "R_alt+space"),
            ("right_alt+right_shift", "R_alt+R_shift"),
            ("R_alt+right_ctrl", "R_alt+R_ctrl"),
            ("无", "无"),
            ("custom", "custom"),
        ] {
            let cfg: Config = serde_json::from_value(serde_json::json!({
                "hotkey_forward": old, "hotkey_backward": old, "auto_enter_delay": 0
            }))
            .unwrap();
            assert_eq!(cfg.hotkey_forward.as_deref(), Some(expected));
            assert_eq!(cfg.hotkey_backward.as_deref(), Some(expected));
            assert_eq!(cfg.auto_enter_delay, 0.0);
        }
    }

    #[test]
    fn saves_replace_settings_without_touching_stale_temp_files() {
        let dir = TestDir::new();
        let path = dir.path();
        let stale = write_sibling(&path, "tmp", b"existing").unwrap();
        let mut source = ConfigSource::Ready;
        let mut cfg = source.load(&path);
        assert!(!path.exists());
        cfg.autostart = true;
        source.save(&path, &cfg).unwrap();
        // 保留旧文件的另一个目录项，原地截断会同时改变它。
        let old = dir.0.join("old.json");
        fs::hard_link(&path, &old).unwrap();
        cfg.mode = "cable".into();
        source.save(&path, &cfg).unwrap();
        assert_eq!(
            serde_json::from_slice::<Config>(&fs::read(old).unwrap())
                .unwrap()
                .mode,
            "play"
        );
        assert_eq!(source.load(&path).mode, "cable");
        assert!(!fs::read_to_string(&path).unwrap().contains("\"autostart\""));
        assert_eq!(fs::read(stale).unwrap(), b"existing");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 3);
    }

    #[test]
    fn malformed_config_is_backed_up_once_without_clobbering_other_backups() {
        let dir = TestDir::new();
        let path = dir.path();
        let previous = write_sibling(&path, "bak", b"previous").unwrap();
        let broken = b"{\r\n  \"mode\": ";
        fs::write(&path, broken).unwrap();
        let mut source = ConfigSource::Ready;
        let cfg = source.load(&path);
        assert_eq!(cfg.mode, "play");
        assert_eq!(fs::read(&path).unwrap(), broken);
        source.save(&path, &cfg).unwrap();
        source.save(&path, &cfg).unwrap();
        assert_eq!(fs::read(&previous).unwrap(), b"previous");
        let backups: Vec<_> = fs::read_dir(&dir.0)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|p| p != &path && p != &previous)
            .collect();
        assert_eq!(backups.len(), 1);
        assert_eq!(fs::read(&backups[0]).unwrap(), broken);
        assert!(serde_json::from_slice::<Config>(&fs::read(&path).unwrap()).is_ok());
    }

    #[test]
    fn read_failure_and_external_repair_block_default_overwrite() {
        let dir = TestDir::new();
        let path = dir.path();
        let repaired = br#"{"mode":"cable"}"#;
        let mut source = ConfigSource::Ready;
        for bad in [&[0xff][..], b"{".as_slice()] {
            fs::write(&path, bad).unwrap();
            source.load(&path);
            fs::write(&path, repaired).unwrap();
            assert!(source.save(&path, &Config::default()).is_err());
            assert_eq!(fs::read(&path).unwrap(), repaired);
            assert_eq!(source.load(&path).mode, "cable");
        }
        fs::write(&path, [0xff]).unwrap();
        assert!(source.save(&path, &Config::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), [0xff]);
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[cfg(windows)]
    #[test]
    fn failed_replace_preserves_original_and_cleans_temp() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let dir = TestDir::new();
        let path = dir.path();
        fs::write(&path, b"{}").unwrap();
        let _locked = File::options()
            .read(true)
            .share_mode(FILE_SHARE_READ.0)
            .open(&path)
            .unwrap();
        let mut source = ConfigSource::Ready;
        assert!(source.save(&path, &Config::default()).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"{}");
        assert_eq!(fs::read_dir(&dir.0).unwrap().count(), 1);
    }

    #[test]
    fn autostart_requires_current_executable_and_exact_argument() {
        let exe = Path::new(r"C:\My Apps\MouseMic.exe");
        assert!(matches_autostart(
            r#"  "c:\My Apps\MOUSEMIC.exe"   --autostart  "#,
            exe
        ));
        assert!(matches_autostart(
            r"C:\MouseMic.exe --autostart",
            Path::new(r"C:\MouseMic.exe")
        ));
        for command in [
            r#""D:\My Apps\MouseMic.exe" --autostart"#,
            r#""C:\My Apps\MouseMic.exe""#,
            r#""C:\My Apps\MouseMic.exe"--autostart"#,
            r#""C:\My Apps\MouseMic.exe" --autostart-extra"#,
            r#""C:\My Apps\MouseMic.exe" --autostart extra"#,
            r"C:\My Apps\MouseMic.exe --autostart",
        ] {
            assert!(!matches_autostart(command, exe), "{command}");
        }
    }

    #[test]
    fn ai_enabled_decisions() {
        let mut c = Config::default();
        // 默认: 前进绑了 R_alt → 隐式启用; 后退没绑 → 禁用
        assert!(c.ai_forward_enabled());
        assert!(!c.ai_backward_enabled());
        // 后退开"仅语音" → 不绑热键也启用
        c.ai_bwd = true;
        assert!(c.ai_backward_enabled());
        // 旧式字面量 "无" 视为未绑定
        c.hotkey_forward = Some("无".to_string());
        c.ai_fwd = false;
        assert!(!c.ai_forward_enabled());
        c.hotkey_backward = Some("无".to_string());
        c.ai_bwd = false; // 复位之前设的仅语音开关
        assert!(!c.ai_backward_enabled());
    }

    #[test]
    fn volume_keys_override_conflicting_voice_settings_independently() {
        let mut c = Config {
            ai_fwd: true,
            ai_bwd: true,
            volume_wheel_fwd: true,
            ..Config::default()
        };
        assert!(!c.ai_forward_enabled());
        assert!(c.ai_backward_enabled());
        c.volume_wheel_bwd = true;
        c.hotkey_backward = Some("R_alt".into());
        assert!(!c.ai_backward_enabled());
        c.volume_wheel_fwd = false;
        assert!(c.ai_forward_enabled());
    }

    #[test]
    fn old_configs_leave_volume_gestures_disabled() {
        let cfg: Config = serde_json::from_str(r#"{"ai_bwd":true}"#).unwrap();
        assert!(!cfg.volume_wheel_fwd);
        assert!(!cfg.volume_wheel_bwd);
        assert!(cfg.ai_backward_enabled());
        let cfg = Config {
            volume_wheel_fwd: true,
            volume_wheel_bwd: true,
            ..cfg
        };
        let restored: Config = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(restored.volume_wheel_fwd && restored.volume_wheel_bwd);
        assert!(!restored.ai_forward_enabled() && !restored.ai_backward_enabled());
    }

    #[test]
    fn coerce_pids_formats() {
        let set = Config::coerce_pids(&[
            "0xED03".to_string(), // 显式十六进制
            "57003".to_string(),  // 十进制
            "1234".to_string(),   // 十进制 1234 (不应被当成 0x1234)
            "ED03".to_string(),   // 无前缀十六进制 (兼容旧写法)
            "垃圾".to_string(),   // 无效输入
        ]);
        assert!(set.contains(&0xED03));
        assert!(set.contains(&57003));
        assert!(set.contains(&1234));
        assert!(!set.contains(&0x1234));
        assert_eq!(set.len(), 3); // 0xED03 与 ED03 是同一个值, 去重后 3 个
    }
}
