//! 2.4G 缓存与内存表的端到端单元测试。
//!
//! 不需要真实硬件：直接喂探测结果与缓存文件，检查
//! [`BT_INFO_MAP`] 里的条目是否符合预期。

use crate::bluetooth::{
    hidpp::{
        cache::{CachedDevice, WirelessCache},
        protocol::WirelessDevice,
        restore_from_cache_ref, sync_from_devices,
    },
    info::{BT_INFO_MAP, BluetoothType},
};

use std::sync::Mutex;

const RECEIVER_PID: u16 = 0xC547;

/// 这些测试共享进程级全局表 `BT_INFO_MAP`，必须串行执行。
static TEST_LOCK: Mutex<()> = Mutex::new(());

fn stable_id(slot: u8) -> u64 {
    WirelessDevice::stable_id_for(RECEIVER_PID, slot)
}

fn clear() {
    BT_INFO_MAP.clear();
}

/// 在线设备应写入 BT_INFO_MAP，并带正确的类型与电量
#[test]
fn online_device_is_recorded() {
    let _guard = TEST_LOCK.lock().unwrap();
    clear();

    let devices = vec![WirelessDevice {
        slot: 1,
        name: "G304 X LIGHTSPEED".to_owned(),
        battery: 67,
        charging: false,
    }];

    sync_from_devices(RECEIVER_PID, &devices, &[]);

    let entry = BT_INFO_MAP.get(&stable_id(1)).expect("device should exist");
    assert_eq!(entry.battery, 67);
    assert!(entry.status, "device should be marked connected");

    match &entry.r#type {
        BluetoothType::Wireless {
            receiver_pid,
            slot,
        } => {
            assert_eq!(*receiver_pid, RECEIVER_PID);
            assert_eq!(*slot, 1);
        }
        other => panic!("unexpected type: {other:?}"),
    }
}

/// 休眠设备保留最后读数，但状态标记为断开
#[test]
fn sleeping_device_keeps_last_reading() {
    let _guard = TEST_LOCK.lock().unwrap();
    clear();

    // 先在线读到 67%
    let devices = vec![WirelessDevice {
        slot: 1,
        name: "G304 X LIGHTSPEED".to_owned(),
        battery: 67,
        charging: false,
    }];
    sync_from_devices(RECEIVER_PID, &devices, &[]);

    // 再休眠
    sync_from_devices(RECEIVER_PID, &[], &[stable_id(1)]);

    let entry = BT_INFO_MAP.get(&stable_id(1)).expect("device should remain");
    assert_eq!(entry.battery, 67, "battery reading must be preserved");
    assert!(!entry.status, "device should be marked disconnected");
}

/// 缓存里的读数能在启动时恢复出来（且不谎报为在线）
#[test]
fn cache_restores_without_claiming_online() {
    let _guard = TEST_LOCK.lock().unwrap();
    clear();

    let id = stable_id(2);
    let mut cache = WirelessCache::default();
    cache.update(
        id,
        CachedDevice {
            name: "Cached Mouse".to_owned(),
            battery: 42,
            receiver_pid: RECEIVER_PID,
            slot: 2,
            updated_at: 1_795_000_000,
        },
    );

    restore_from_cache_ref(&cache);

    let entry = BT_INFO_MAP.get(&id).expect("cached device should be restored");
    assert_eq!(entry.battery, 42);
    assert_eq!(entry.name, "Cached Mouse");
    assert!(!entry.status, "cached value is not a live reading");
}
