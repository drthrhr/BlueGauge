//! 2.4 GHz LIGHTSPEED / Unifying 接收器的电量整合层。
//!
//! 职责：
//! 1. 枚举所有罗技 HID++ 接收器，按 PID 配对出短/长通道
//! 2. 逐个 slot 探测在线设备并取电量
//! 3. 结果写进 [`BT_INFO_MAP`]，与蓝牙设备统一呈现
//!
//! 关于休眠：无线鼠标空闲后会休眠，此时接收器对该 slot 回
//! `ERR 0x08 (UNKNOWN_DEVICE)`。这不能把设备从列表里删掉，
//! 而要保留最后一次读数并标记为断开。

pub mod cache;
pub mod hid;
pub mod probe_cli;
pub mod protocol;
#[cfg(test)]
mod tests;

use self::{
    cache::{CachedDevice, WirelessCache, now_secs},
    hid::{HidDevice, HidppChannel, enumerate_hidpp_devices},
    protocol::{HidppClient, WirelessDevice, feature},
};
use crate::bluetooth::info::{BT_INFO_MAP, BluetoothInfo, BluetoothType};

use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use anyhow::Result;
use dashmap::DashMap;

/// 本次运行内最后一次成功读到的电量：(名称, 电量, 接收器 PID)
static LAST_KNOWN: LazyLock<DashMap<u64, (String, u8, u16)>> = LazyLock::new(DashMap::new);

/// 落盘缓存（进程内单例）
static CACHE: LazyLock<Mutex<WirelessCache>> =
    LazyLock::new(|| Mutex::new(WirelessCache::load()));

/// 接收器轮询间隔
const POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(20);

fn cache_guard() -> Option<MutexGuard<'static, WirelessCache>> {
    CACHE.lock().ok()
}

/// 一个接收器的探测结果
pub struct ReceiverProbe {
    pub receiver_pid: u16,
    pub devices: Vec<WirelessDevice>,
    /// 曾经在线、本次不在线的子设备（stable_id）
    pub sleeping: Vec<u64>,
}

/// 扫描所有接收器
pub fn probe_all_receivers() -> Vec<ReceiverProbe> {
    let collected = match enumerate_hidpp_devices() {
        Ok(d) => d,
        Err(e) => {
            log::debug!("Failed to enumerate HID++ devices: {e}");
            return Vec::new();
        }
    };

    // 同一接收器的短/长通道共用 PID 与产品名
    type Pair = (Option<HidDevice>, Option<HidDevice>);
    let mut by_pid: HashMap<(u16, String), Pair> = HashMap::new();

    for dev in collected {
        let key = (dev.product_id, dev.product_string.clone());
        let entry = by_pid.entry(key).or_insert((None, None));
        match dev.channel {
            HidppChannel::Short => entry.0 = Some(dev),
            HidppChannel::Long => entry.1 = Some(dev),
        }
    }

    let mut probes = Vec::new();

    for ((pid, _name), (short, long)) in by_pid {
        let (Some(short), Some(long)) = (short, long) else {
            continue;
        };

        let mut client = HidppClient::new(short, long);
        let (devices, sleeping) = scan_receiver(&mut client);

        probes.push(ReceiverProbe {
            receiver_pid: pid,
            devices,
            sleeping,
        });
    }

    probes
}

/// 扫描一个接收器的所有 slot（HID++ 支持 1..=6）
fn scan_receiver(client: &mut HidppClient) -> (Vec<WirelessDevice>, Vec<u64>) {
    let mut found = Vec::new();
    let mut sleeping = Vec::new();
    let receiver_pid = client.product_id();

    for slot in 1u8..=6 {
        let id = WirelessDevice::stable_id_for(receiver_pid, slot);

        if !client.ping(slot) {
            // slot 无响应：若历史上有读数，视为休眠而非消失
            if LAST_KNOWN.contains_key(&id) {
                sleeping.push(id);
            }
            continue;
        }

        match read_device(client, slot) {
            Some(device) => found.push(device),
            None => {
                if LAST_KNOWN.contains_key(&id) {
                    sleeping.push(id);
                }
            }
        }
    }

    (found, sleeping)
}

fn read_device(client: &mut HidppClient, slot: u8) -> Option<WirelessDevice> {
    // 名称：DeviceName 优先；很多罗技鼠标（含 G304 X）它返回空字符串，
    // 这时退回序列号，至少是个稳定可辨识的标识。
    let device_name = client
        .get_feature_index(slot, feature::DEVICE_NAME)
        .and_then(|idx| client.get_device_name(slot, idx));

    let name = match device_name {
        Some(name) => name,
        None => client
            .get_feature_index(slot, feature::DEVICE_FW_VERSION)
            .and_then(|idx| client.get_serial_number(slot, idx))
            .map(|sn| format!("无线设备 {sn}"))
            .unwrap_or_else(|| format!("无线设备 (slot {slot})")),
    };

    // 新固件用 UnifiedBattery，老固件用 BatteryStatus
    let (battery, charging) = client
        .get_feature_index(slot, feature::UNIFIED_BATTERY)
        .and_then(|idx| client.get_unified_battery(slot, idx))
        .or_else(|| {
            client
                .get_feature_index(slot, feature::BATTERY_STATUS)
                .and_then(|idx| client.get_battery_status(slot, idx))
        })?;

    Some(WirelessDevice {
        slot,
        name,
        battery,
        charging,
    })
}

/// 把一批设备的读数写进 [`BT_INFO_MAP`] 与缓存，返回是否有变化
pub fn sync_from_devices(
    receiver_pid: u16,
    devices: &[WirelessDevice],
    sleeping: &[u64],
) -> bool {
    let mut changed = false;

    for device in devices {
        let address = device.stable_id(receiver_pid);

        LAST_KNOWN.insert(address, (device.name.clone(), device.battery, receiver_pid));

        if let Some(mut cache) = cache_guard() {
            cache.update(
                address,
                CachedDevice {
                    name: device.name.clone(),
                    battery: device.battery,
                    receiver_pid,
                    slot: device.slot,
                    updated_at: now_secs(),
                },
            );
        }

        match BT_INFO_MAP.get_mut(&address) {
            Some(mut existing) => {
                if existing.battery != device.battery
                    || !existing.status
                    || existing.charging != device.charging
                {
                    existing.battery = device.battery;
                    existing.status = true;
                    existing.charging = device.charging;
                    changed = true;
                }
            }
            None => {
                BT_INFO_MAP.insert(
                    address,
                    BluetoothInfo {
                        name: device.name.clone(),
                        battery: device.battery,
                        status: true,
                        address,
                        r#type: BluetoothType::Wireless {
                            receiver_pid,
                            slot: device.slot,
                        },
                        charging: device.charging,
                    },
                );
                changed = true;
            }
        }
    }

    // 休眠的设备：保留最后读数，只标记断开
    for &address in sleeping {
        let Some(known) = LAST_KNOWN.get(&address) else {
            continue;
        };
        let (name, battery, pid) = known.clone();

        match BT_INFO_MAP.get_mut(&address) {
            Some(mut existing) => {
                if existing.status {
                    existing.status = false;
                    existing.charging = false;
                    changed = true;
                }
            }
            None => {
                BT_INFO_MAP.insert(
                    address,
                    BluetoothInfo {
                        name,
                        battery,
                        status: false,
                        address,
                        r#type: BluetoothType::Wireless {
                            receiver_pid: pid,
                            slot: (address & 0xFF) as u8,
                        },
                        charging: false,
                    },
                );
                changed = true;
            }
        }
    }

    if changed
        && let Some(cache) = cache_guard()
    {
        cache.save();
    }

    changed
}

/// 同步所有接收器的探测结果
pub fn sync_to_info_map(probes: &[ReceiverProbe]) -> bool {
    let mut changed = false;

    for probe in probes {
        if sync_from_devices(probe.receiver_pid, &probe.devices, &probe.sleeping) {
            changed = true;
        }
    }

    changed
}

/// 用给定缓存内容恢复（测试用，不碰磁盘）
pub fn restore_from_cache_ref(cache: &WirelessCache) {
    for (key, dev) in &cache.devices {
        let Ok(address) = key.parse::<u64>() else {
            continue;
        };

        LAST_KNOWN.insert(address, (dev.name.clone(), dev.battery, dev.receiver_pid));

        BT_INFO_MAP.entry(address).or_insert_with(|| BluetoothInfo {
            name: dev.name.clone(),
            battery: dev.battery,
            // 缓存值不代表此刻在线
            status: false,
            address,
            r#type: BluetoothType::Wireless {
                receiver_pid: dev.receiver_pid,
                slot: dev.slot,
            },
            charging: false,
        });
    }
}

/// 启动时从磁盘缓存恢复，让休眠中的设备也能立刻显示上次电量
///
/// 返回恢复出来的设备名，供调用方登记别名。
pub fn restore_from_cache() -> Vec<String> {
    let Some(cache) = cache_guard() else {
        return Vec::new();
    };

    restore_from_cache_ref(&cache);

    cache
        .devices
        .values()
        .map(|d| d.name.clone())
        .filter(|n| !n.is_empty())
        .collect()
}

/// 轮询循环：定期扫描接收器，把电量变化推给托盘
pub async fn watch_wireless_devices_async(
    exit_flag: &Arc<AtomicBool>,
    restart_flag: &Arc<AtomicUsize>,
) -> Result<()> {
    let mut local_generation = 0usize;

    while !exit_flag.load(Ordering::Relaxed) {
        let current_generation = restart_flag.load(Ordering::Relaxed);
        if local_generation < current_generation {
            log::info!("Watch 2.4G wireless restart by restart flag.");
            local_generation = current_generation;
        }

        // HID 读写是阻塞的，丢到独立线程，别堵住 tokio 工作线程
        let probes = tokio::task::spawn_blocking(probe_all_receivers)
            .await
            .unwrap_or_default();

        if sync_to_info_map(&probes)
            && let Some(proxy) = crate::PROXY.get()
        {
            let _ = proxy.send_event(crate::UserEvent::UpdateTray);
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }

    log::info!("Watch 2.4G wireless was cancelled by exit flag.");
    Ok(())
}
