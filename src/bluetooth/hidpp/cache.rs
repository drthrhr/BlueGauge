//! 2.4 GHz 子设备电量的落盘缓存。
//!
//! 无线鼠标休眠时接收器会回 `ERR 0x08`，此时没有实时数据。
//! G HUB 的做法是把最后一次读数写进 settings.db；这里做同样的事，
//! 存成本地 JSON，程序重启后也能立刻显示上次的电量。

use crate::config::{EXE_NAME, EXE_PATH};

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::LazyLock;

use serde::{Deserialize, Serialize};

/// 缓存文件路径：`<exe 目录>/<exe 名>.wireless.json`
pub static CACHE_PATH: LazyLock<PathBuf> = LazyLock::new(|| {
    EXE_PATH.with_file_name(format!("{}.wireless.json", *EXE_NAME))
});

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedDevice {
    pub name: String,
    pub battery: u8,
    pub receiver_pid: u16,
    pub slot: u8,
    /// Unix 时间戳（秒）
    pub updated_at: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct WirelessCache {
    #[serde(default)]
    pub devices: HashMap</* stable_id */ String, CachedDevice>,
}

impl WirelessCache {
    pub fn load() -> Self {
        let Ok(text) = std::fs::read_to_string(&*CACHE_PATH) else {
            return Self::default();
        };
        toml::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) {
        match toml::to_string_pretty(self) {
            Ok(text) => {
                if let Err(e) = std::fs::write(&*CACHE_PATH, text) {
                    log::warn!("Failed to write wireless cache: {e}");
                }
            }
            Err(e) => log::warn!("Failed to serialize wireless cache: {e}"),
        }
    }

    pub fn update(&mut self, id: u64, device: CachedDevice) {
        self.devices.insert(id.to_string(), device);
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
