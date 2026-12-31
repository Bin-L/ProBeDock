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
}

impl AppConfig {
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
