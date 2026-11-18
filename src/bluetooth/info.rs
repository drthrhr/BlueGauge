use crate::{
    bluetooth::{
        ble::{find_ble_devices, get_ble_devices_info},
        btc::{find_btc_devices, get_btc_devices_info},
    },
    config::CONFIG,
    notify::notify,
};

use std::sync::LazyLock;

use anyhow::{Result, anyhow};
use dashmap::DashMap;
use strum::EnumIs;
use windows::Devices::Bluetooth::{BluetoothDevice, BluetoothLEDevice};

pub static BT_INFO_MAP: LazyLock<DashMap<u64, BluetoothInfo>> = LazyLock::new(DashMap::new);

pub async fn init_bluetooth_info() -> Result<()> {
    // 先恢复 2.4G 设备的上次读数，让休眠设备也能显示
    let cached_names = crate::bluetooth::hidpp::restore_from_cache();

    // 蓝牙部分失败不应阻止 2.4G 探测：
    // 纯 2.4G 用户（没有蓝牙硬件/没有配对蓝牙设备）也要能看到电量
    let bt_devices_info = match find_bluetooth_devices().await {
        Ok((btc_devices, ble_devices)) => {
            get_bluetooth_devices_info((&btc_devices, &ble_devices))
                .await
                .unwrap_or_default()
        }
        Err(e) => {
            log::warn!("Failed to enumerate Bluetooth devices: {e}");
            dashmap::DashMap::new()
        }
    };

    // 2.4 GHz LIGHTSPEED / Unifying 接收器子设备（实时）
    let wireless_info = tokio::task::spawn_blocking(crate::bluetooth::hidpp::probe_all_receivers)
        .await
        .unwrap_or_default();

    let mut config = CONFIG.write().unwrap();

    // Bluetooth 设备覆盖写入；2.4G 设备已在 restore_from_cache 里就位
    for (addr, i) in bt_devices_info {
        let name = i.name.clone();
        BT_INFO_MAP.insert(addr, i);
        config.device_aliases.entry(name.clone()).or_insert(name);
    }

    // 缓存里恢复出来的 2.4G 设备也要登记别名，休眠时菜单里才显示友善名称
    for name in cached_names {
        config.device_aliases.entry(name.clone()).or_insert(name);
    }

    if !wireless_info.is_empty() {
        drop(config);
        crate::bluetooth::hidpp::sync_to_info_map(&wireless_info);
        config = CONFIG.write().unwrap();

        // 把 2.4G 设备名也纳入别名表
        for probe in &wireless_info {
            for device in &probe.devices {
                let name = device.name.clone();
                config.device_aliases.entry(name.clone()).or_insert(name);
            }
        }
    }

    config.save_toml();

    Ok(())
}

#[derive(Default, Clone, PartialEq, Eq, Hash, Debug, EnumIs)]
pub enum BluetoothType {
    /// Instance ID
    Classic(String),
    /// 2.4 GHz LIGHTSPEED / Unifying 接收器子设备
    Wireless {
        /// 接收器自身的 USB PID（如 G304 X 的 C547）
        receiver_pid: u16,
        /// 接收器上的设备索引（1..=6）
        slot: u8,
    },
    #[default]
    LowEnergy,
}

#[derive(Default, Clone, PartialEq, Eq, Hash, Debug)]
pub struct BluetoothInfo {
    pub name: String,
    pub battery: u8,
    pub status: bool,
    pub address: u64,
    pub r#type: BluetoothType,
    /// 是否正在充电（仅 2.4G 接收器设备可能为 true）
    pub charging: bool,
}

impl BluetoothInfo {
    pub fn get_btc_instance_id(&self) -> Option<String> {
        if let BluetoothType::Classic(id) = &self.r#type {
            Some(id.clone())
        } else {
            None
        }
    }

    pub fn is_btc(&self) -> bool {
        self.r#type.is_classic()
    }

    pub fn is_ble(&self) -> bool {
        self.r#type.is_low_energy()
    }

    /// 是否为 2.4 GHz 无线接收器的子设备
    #[allow(dead_code)]
    pub fn is_wireless(&self) -> bool {
        self.r#type.is_wireless()
    }
}

async fn find_bluetooth_devices() -> Result<(Vec<BluetoothDevice>, Vec<BluetoothLEDevice>)> {
    let bt_devices_futrue = find_btc_devices();
    let ble_devices_futrue = find_ble_devices();

    let (bt_devices, ble_devices) = tokio::join!(bt_devices_futrue, ble_devices_futrue);
    Ok((bt_devices?, ble_devices?))
}

async fn get_bluetooth_devices_info(
    bt_devices: (&[BluetoothDevice], &[BluetoothLEDevice]),
) -> Result<DashMap<u64, BluetoothInfo>> {
    let btc_devices = bt_devices.0;
    let ble_devices = bt_devices.1;
    match (btc_devices.len(), ble_devices.len()) {
        (0, 0) => Err(anyhow!("No BTC and BLE devices found")),
        (0, _) => {
            let ble_devices_result = get_ble_devices_info(ble_devices).await;
            log::info!("{ble_devices_result:#?}");

            ble_devices_result.or_else(|e| {
                notify(format!("Warning: Failed to get BLE devices info: {e}"));
                Ok(DashMap::new())
            })
        }
        (_, 0) => {
            let btc_devices_result = get_btc_devices_info(btc_devices).await;
            log::info!("{btc_devices_result:#?}");

            btc_devices_result.or_else(|e| {
                notify(format!("Warning: Failed to get BTC devices info: {e}"));
                Ok(DashMap::new())
            })
        }
        (_, _) => {
            let btc_future = get_btc_devices_info(btc_devices);
            let ble_future = get_ble_devices_info(ble_devices);

            let (btc_result, ble_result) = tokio::join!(btc_future, ble_future);

            log::info!("{btc_result:#?}");
            log::info!("{ble_result:#?}");

            match (btc_result, ble_result) {
                (Ok(btc_info), Ok(ble_info)) => {
                    let combined_info = btc_info.into_iter().chain(ble_info).collect();
                    Ok(combined_info)
                }
                (Ok(btc_info), Err(e)) => {
                    log::warn!("Failed to get BLE devices info: {e}");
                    Ok(btc_info)
                }
                (Err(e), Ok(ble_info)) => {
                    log::warn!("Failed to get BTC devices info: {e}");
                    Ok(ble_info)
                }
                (Err(btc_err), Err(ble_err)) => Err(anyhow!(
                    "Failed to get both BTC and BLE info: {btc_err} | {ble_err}"
                )),
            }
        }
    }
}
