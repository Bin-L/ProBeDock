use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SAVE_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// v2 起编译产物单独记在 `last_build`；旧版会把它写进 rtt_address / custom_firmware_path。
pub const CONFIG_VERSION: u32 = 2;

/// 最近一次编译的归属与产物。烧录、RTT 定位、符号解析都据此取当前工程自己的文件。
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct LastBuild {
    pub project_path: String,
    pub target_name: String,
    pub success: bool,
    pub firmware_path: Option<String>,
    pub elf_path: Option<String>,
    pub map_path: Option<String>,
    /// 编译结束时间 (Unix ms)。编译失败后，早于它的产物都属于旧代码。
    pub finished_ms: u64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub config_version: u32,
    pub jlink_dir: Option<String>,
    pub uv4_path: Option<String>,
    pub project_path: Option<String>,
    pub target_name: Option<String>,
    pub device: Option<String>,
    pub interface: String,
    pub speed_khz: u32,
    pub probe_serial: Option<String>,
    pub rtt_mode: String,
    pub rtt_telnet_port: u16,
    pub rtt_address: Option<String>,
    pub uart_port: Option<String>,
    pub uart_baud: u32,
    pub uart_data_bits: u8,
    pub uart_parity: String,
    pub uart_stop_bits: u8,
    pub uart_dtr: bool,
    pub uart_rts: bool,
    pub uart_flow_control: String,
    pub out_dir: Option<String>,
    pub svd_path: Option<String>,
    pub power_cycle_cmd: Option<String>,
    pub custom_build_cmd: Option<String>,
    pub custom_firmware_path: Option<String>,
    pub probe_backend: String,
    pub rtt_framing: String,
    pub uart_framing: String,
    /// 设备启动横幅的正则，用于识别芯片自行重启；留空则使用内置规则。
    pub boot_banner_regex: Option<String>,
    /// 实时目标保护：断言超时、snapshot 不再自动暂停 CPU（电机/电源类设备建议开启）。
    pub no_auto_halt: bool,
    /// 烧录前自动解除 STM32 / GD32 读保护（会全片擦除）。
    pub auto_unlock_protection: bool,
    /// 烧录并校验后自动加读保护 Level 1。
    pub auto_lock_protection: bool,
    /// 录制目录总大小上限 (MB)，超出时删除最旧的录制；0 表示不自动删除。
    pub recordings_max_mb: u64,
    pub last_build: Option<LastBuild>,
    /// 构建工具链；留空为自动识别。
    pub toolchain: Option<String>,
    /// ESP32 串口烧录波特率。
    pub flash_baud: u32,
    /// 手动指定的 ESP-IDF 目录；留空为自动查找。
    pub idf_path: Option<String>,
    /// 同一产品里的多个设备（如主控 ESP32-S3 + STM32）。为空表示单设备。
    /// 当前设备的设置以上面的字段为准，它在这里的副本只在切换时更新。
    pub devices: Vec<DeviceProfile>,
    pub active_device: Option<String>,
}

macro_rules! device_profile {
    ($($field:ident: $ty:ty),* $(,)?) => {
        /// 一个设备自己的工程、芯片与连接设置。其余设置（工具路径、录制等）所有设备共用。
        #[derive(Clone, Debug, Default, Serialize, Deserialize)]
        #[serde(default)]
        pub struct DeviceProfile {
            pub name: String,
            $(pub $field: $ty,)*
        }

        impl DeviceProfile {
            pub fn capture(name: &str, cfg: &AppConfig) -> Self {
                Self { name: name.to_owned(), $($field: cfg.$field.clone(),)* }
            }

            fn apply(&self, cfg: &mut AppConfig) {
                $(cfg.$field = self.$field.clone();)*
                cfg.active_device = Some(self.name.clone());
            }
        }
    };
}

device_profile! {
    toolchain: Option<String>,
    project_path: Option<String>,
    target_name: Option<String>,
    device: Option<String>,
    interface: String,
    speed_khz: u32,
    probe_serial: Option<String>,
    probe_backend: String,
    rtt_mode: String,
    rtt_telnet_port: u16,
    rtt_address: Option<String>,
    rtt_framing: String,
    uart_port: Option<String>,
    uart_baud: u32,
    uart_data_bits: u8,
    uart_parity: String,
    uart_stop_bits: u8,
    uart_dtr: bool,
    uart_rts: bool,
    uart_flow_control: String,
    uart_framing: String,
    flash_baud: u32,
    svd_path: Option<String>,
    power_cycle_cmd: Option<String>,
    custom_build_cmd: Option<String>,
    custom_firmware_path: Option<String>,
    no_auto_halt: bool,
    auto_unlock_protection: bool,
    auto_lock_protection: bool,
    last_build: Option<LastBuild>,
}

pub fn same_name(a: &str, b: &str) -> bool {
    a.trim().to_lowercase() == b.trim().to_lowercase()
}

impl AppConfig {
    pub fn is_active(&self, name: &str) -> bool {
        self.active_device.as_deref().is_some_and(|a| same_name(a, name))
    }

    /// 以某个设备的视角看配置。`None`、当前设备或找不到时返回当前设置。
    pub fn view(&self, name: Option<&str>) -> Self {
        let mut out = self.clone();
        if let Some(n) = name.filter(|n| !self.is_active(n)) {
            if let Some(p) = self.devices.iter().find(|d| same_name(&d.name, n)) {
                p.apply(&mut out);
            }
        }
        out.normalized()
    }

    /// 把当前设置写回当前设备的档案。
    fn stash_active(&mut self) {
        if let Some(name) = self.active_device.clone() {
            let fresh = DeviceProfile::capture(&name, self);
            if let Some(slot) = self.devices.iter_mut().find(|d| same_name(&d.name, &name)) {
                *slot = fresh;
            }
        }
    }

    /// 更新某个设备的设置；它可能已经不是当前设备。
    pub fn store_for(&mut self, name: Option<&str>, settings: &AppConfig) {
        match name.filter(|n| !self.is_active(n)) {
            Some(n) => {
                if let Some(slot) = self.devices.iter_mut().find(|d| same_name(&d.name, n)) {
                    *slot = DeviceProfile::capture(&slot.name, settings);
                }
            }
            None if name.is_some() || self.active_device.is_none() => {
                let (devices, active) = (std::mem::take(&mut self.devices), self.active_device.take());
                *self = settings.clone();
                (self.devices, self.active_device) = (devices, active);
            }
            None => {}
        }
    }

    pub fn switch_device(&mut self, name: &str) -> Result<(), String> {
        let found = self.devices.iter().find(|d| same_name(&d.name, name)).map(|d| d.name.clone());
        let Some(found) = found else {
            let names: Vec<&str> = self.devices.iter().map(|d| d.name.as_str()).collect();
            return Err(if names.is_empty() {
                format!("没有名为「{}」的设备，当前还没有添加设备", name.trim())
            } else {
                format!("没有名为「{}」的设备，现有设备：{}", name.trim(), names.join(" / "))
            });
        };
        if !self.is_active(&found) {
            self.stash_active();
            *self = self.view(Some(&found));
        }
        Ok(())
    }

    fn checked_name(&self, raw: &str, except: Option<&str>) -> Result<String, String> {
        let name = raw.trim();
        if name.is_empty() || name.chars().count() > 20 || name.chars().any(char::is_control) {
            return Err("设备名称应为 1–20 个字符".into());
        }
        let taken = self
            .devices
            .iter()
            .any(|d| same_name(&d.name, name) && !except.is_some_and(|e| same_name(e, &d.name)));
        if taken {
            return Err(format!("已有名为「{name}」的设备"));
        }
        Ok(name.to_owned())
    }

    /// 添加设备并切换过去。第一次添加时，现有设置归入 `current_name`，不会丢失。
    pub fn add_device(&mut self, name: &str, current_name: Option<&str>) -> Result<(), String> {
        let name = self.checked_name(name, None)?;
        let first = self.devices.is_empty();
        if first {
            let fallback = self.device.clone().filter(|d| !d.trim().is_empty());
            let raw = current_name
                .map(str::to_owned)
                .filter(|s| !s.trim().is_empty())
                .or_else(|| fallback.map(|d| d.chars().take(20).collect()))
                .unwrap_or_else(|| "设备 1".into());
            let current = self.checked_name(&raw, None)?;
            if same_name(&current, &name) {
                return Err("两个设备不能同名".into());
            }
            self.devices.push(DeviceProfile::capture(&current, self));
            self.active_device = Some(current);
        }
        let blank = AppConfig::default().normalized();
        self.devices.push(DeviceProfile::capture(&name, &blank));
        self.switch_device(&name)
    }

    pub fn rename_device(&mut self, old: &str, new: &str) -> Result<String, String> {
        let new = self.checked_name(new, Some(old))?;
        let active = self.is_active(old);
        let slot = self
            .devices
            .iter_mut()
            .find(|d| same_name(&d.name, old))
            .ok_or_else(|| format!("没有名为「{}」的设备", old.trim()))?;
        slot.name = new.clone();
        if active {
            self.active_device = Some(new.clone());
        }
        Ok(new)
    }

    pub fn remove_device(&mut self, name: &str) -> Result<(), String> {
        let i = self
            .devices
            .iter()
            .position(|d| same_name(&d.name, name))
            .ok_or_else(|| format!("没有名为「{}」的设备", name.trim()))?;
        if self.devices.len() == 1 {
            return Err("至少要保留一个设备".into());
        }
        let was_active = self.is_active(name);
        self.devices.remove(i);
        if was_active {
            self.active_device = None;
            let next = self.devices[0].name.clone();
            self.switch_device(&next)?;
        }
        Ok(())
    }

    /// 旧版配置里的 RTT 地址和固件路径可能来自上一个工程的自动回填，无法与手填值区分。
    /// 有工程路径时两者都能重新推导，因此清掉；自定义命令模式依赖手填固件路径，予以保留。
    fn migrated(mut self) -> Self {
        let has = |v: &Option<String>| v.as_deref().is_some_and(|s| !s.trim().is_empty());
        if self.config_version < 2 && has(&self.project_path) {
            self.rtt_address = None;
            if !has(&self.custom_build_cmd) {
                self.custom_firmware_path = None;
            }
        }
        self
    }

    pub fn normalized(mut self) -> Self {
        self.config_version = CONFIG_VERSION;
        let active_ok = self
            .active_device
            .as_deref()
            .is_some_and(|a| self.devices.iter().any(|d| same_name(&d.name, a)));
        if !active_ok {
            self.active_device = None;
            if let Some(first) = self.devices.first().cloned() {
                first.apply(&mut self);
            }
        }
        let blank = |v: Option<String>| v.map(|s| s.trim().to_owned()).filter(|s| !s.is_empty());
        self.toolchain = blank(self.toolchain).filter(|t| !t.eq_ignore_ascii_case("auto"));
        self.idf_path = blank(self.idf_path);
        if !(9600..=4_000_000).contains(&self.flash_baud) {
            self.flash_baud = 460_800;
        }
        self.boot_banner_regex = self
            .boot_banner_regex
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        if self.interface.trim().is_empty() {
            self.interface = "SWD".into();
        } else {
            self.interface = self.interface.trim().to_ascii_uppercase();
        }
        if self.speed_khz == 0 {
            self.speed_khz = 4000;
        }
        if self.rtt_mode.trim().is_empty() {
            self.rtt_mode = "direct".into();
        }
        if self.rtt_telnet_port == 0 {
            self.rtt_telnet_port = 19021;
        }
        if self.uart_baud == 0 {
            self.uart_baud = 115200;
        }
        if self.uart_data_bits != 7 && self.uart_data_bits != 8 {
            self.uart_data_bits = 8;
        }
        let parity = self.uart_parity.trim().to_ascii_uppercase();
        self.uart_parity = match parity.as_str() {
            "E" | "EVEN" => "E".into(),
            "O" | "ODD" => "O".into(),
            _ => "N".into(),
        };
        if self.uart_stop_bits != 2 {
            self.uart_stop_bits = 1;
        }
        let fc = self.uart_flow_control.trim().to_ascii_lowercase();
        self.uart_flow_control = match fc.as_str() {
            "rtscts" | "rts/cts" | "hardware" => "rtscts".into(),
            _ => "none".into(),
        };
        let pb = self.probe_backend.trim().to_ascii_lowercase();
        self.probe_backend = match pb.as_str() {
            "jlink" | "jlink_dll" | "dll" => "jlink_dll".into(),
            "probe_rs" | "probe-rs" | "probers" => "probe_rs".into(),
            _ => "auto".into(),
        };
        let rf = self.rtt_framing.trim().to_ascii_lowercase();
        self.rtt_framing = match rf.as_str() {
            "raw" | "hex" | "raw_hex" => "raw".into(),
            _ => "line".into(),
        };
        let uf = self.uart_framing.trim().to_ascii_lowercase();
        self.uart_framing = match uf.as_str() {
            "raw" | "hex" | "raw_hex" => "raw".into(),
            _ => "line".into(),
        };
        self
    }
}

pub fn default_config_path() -> PathBuf {
    if let Ok(p) = std::env::var("TRACEBENCH_CONFIG") {
        if !p.trim().is_empty() {
            return PathBuf::from(p);
        }
    }
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("Tracebench").join("config.json");
    }
    if let Ok(home) = std::env::var("HOME") {
        return PathBuf::from(home).join(".tracebench").join("config.json");
    }
    PathBuf::from("tracebench.config.json")
}

pub fn default_recordings_dir() -> PathBuf {
    if let Ok(local) = std::env::var("LOCALAPPDATA") {
        return PathBuf::from(local).join("Tracebench").join("recordings");
    }
    PathBuf::from("recordings")
}

pub fn load_config(path: Option<&Path>) -> AppConfig {
    let target = path.map(PathBuf::from).unwrap_or_else(default_config_path);
    match fs::read_to_string(&target) {
        Ok(text) => serde_json::from_str::<AppConfig>(&text)
            .map(|cfg| cfg.migrated().normalized())
            .unwrap_or_else(|_| AppConfig::default().normalized()),
        Err(_) => AppConfig::default().normalized(),
    }
}

pub fn save_config(cfg: &AppConfig, path: Option<&Path>) -> std::io::Result<PathBuf> {
    let target = path.map(PathBuf::from).unwrap_or_else(default_config_path);
    if let Some(parent) = target.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }
    let clean = cfg.clone().normalized();
    let json = serde_json::to_string_pretty(&clean)?;
    let (temp, mut file) = loop {
        let temp = target.with_file_name(format!(
            ".probedock-config-{}-{}.tmp",
            std::process::id(),
            SAVE_SEQUENCE.fetch_add(1, Ordering::Relaxed)
        ));
        match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => break (temp, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    };
    let written = file.write_all(json.as_bytes()).and_then(|_| file.sync_all());
    drop(file);
    if let Err(e) = written.and_then(|_| fs::rename(&temp, &target)) {
        let _ = fs::remove_file(&temp);
        return Err(e);
    }
    Ok(target)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_and_normalization() {
        let cfg = AppConfig::default().normalized();
        assert_eq!(cfg.interface, "SWD");
        assert_eq!(cfg.speed_khz, 4000);
        assert_eq!(cfg.rtt_mode, "direct");
        assert_eq!(cfg.rtt_telnet_port, 19021);
        assert_eq!(cfg.uart_baud, 115200);
        assert_eq!(cfg.uart_data_bits, 8);
        assert_eq!(cfg.uart_parity, "N");
        assert_eq!(cfg.uart_stop_bits, 1);
    }

    #[test]
    fn devices_keep_their_own_settings() {
        let mut cfg = AppConfig {
            device: Some("STM32F407ZG".into()),
            project_path: Some("C:/fw/stm32.uvprojx".into()),
            jlink_dir: Some("C:/SEGGER".into()),
            ..Default::default()
        }
        .normalized();
        cfg.add_device("主控 S3", Some("STM32")).unwrap();
        assert_eq!(cfg.active_device.as_deref(), Some("主控 S3"));
        assert_eq!((cfg.device.as_deref(), cfg.project_path.as_deref()), (None, None), "新设备不能继承旧工程");
        assert_eq!(cfg.jlink_dir.as_deref(), Some("C:/SEGGER"), "工具路径所有设备共用");

        cfg.uart_port = Some("COM7".into());
        // 非当前设备的视角不影响当前设置。
        let stm = cfg.view(Some("stm32"));
        assert_eq!((stm.device.as_deref(), stm.uart_port), (Some("STM32F407ZG"), None));
        assert_eq!(cfg.uart_port.as_deref(), Some("COM7"));

        // 存盘再读，切换来回，双方设置都在。
        let text = serde_json::to_string(&cfg).unwrap();
        let mut cfg = serde_json::from_str::<AppConfig>(&text).unwrap().normalized();
        cfg.switch_device("STM32").unwrap();
        assert_eq!((cfg.device.as_deref(), cfg.uart_port.clone()), (Some("STM32F407ZG"), None));
        cfg.switch_device("主控 s3").unwrap();
        assert_eq!(cfg.uart_port.as_deref(), Some("COM7"));

        // 连接期间用户切走了：结果写回原设备，不覆盖当前设备。
        let mut late = cfg.view(Some("STM32"));
        late.speed_khz = 1000;
        cfg.store_for(Some("STM32"), &late);
        assert_eq!((cfg.speed_khz, cfg.view(Some("STM32")).speed_khz), (4000, 1000));

        assert!(cfg.add_device("stm32", None).is_err(), "不分大小写判重");
        assert!(cfg.switch_device("没有").is_err());
        cfg.rename_device("主控 S3", "S3").unwrap();
        assert_eq!(cfg.active_device.as_deref(), Some("S3"));
        cfg.remove_device("S3").unwrap();
        assert_eq!((cfg.active_device.as_deref(), cfg.speed_khz), (Some("STM32"), 1000));
        assert!(cfg.remove_device("STM32").is_err());
    }

    #[test]
    fn migrates_v1_auto_filled_paths_once() {
        let dir = std::env::temp_dir().join(format!("pd_cfg_migrate_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let p = dir.join("config.json");
        fs::write(
            &p,
            r#"{"project_path":"C:/b/CMakeLists.txt","rtt_address":"0x20000400","custom_firmware_path":"C:/a/A.hex"}"#,
        )
        .unwrap();
        let cfg = load_config(Some(&p));
        assert_eq!((cfg.rtt_address, cfg.custom_firmware_path), (None, None));

        // v2 中同样的字段是用户手填的，必须原样保留。
        let manual = AppConfig {
            project_path: Some("C:/b/CMakeLists.txt".into()),
            rtt_address: Some("0x20000400".into()),
            ..Default::default()
        };
        save_config(&manual, Some(&p)).unwrap();
        assert_eq!(load_config(Some(&p)).rtt_address.as_deref(), Some("0x20000400"));
        let _ = fs::remove_dir_all(&dir);
    }
}
