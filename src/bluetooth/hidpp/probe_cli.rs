//! HID++ 2.4G 诊断子命令：`BlueGauge.exe --probe [--watch]`。
//!
//! 一次扫描整个链路（枚举 → 解析 feature → 读电量 → 读设备名），
//! 用来回答「这台无线设备到底能不能读到电量」——完全不依赖托盘 UI。
//!
//! `--watch` 会持续轮询，一旦设备从休眠中上线就立刻打印读数，
//! 这是验证「休眠时读不到、唤醒后能读到」最直接的方法。

use super::{
    hid::{HidDevice, HidppChannel, enumerate_hidpp_devices},
    protocol::{HidppClient, feature},
};

use std::collections::HashMap;
use std::time::{Duration, Instant};

/// 会逐个探测的功能，顺序即优先级
const FEATURE_PROBES: &[(u16, &str)] = &[
    (feature::UNIFIED_BATTERY, "UNIFIED_BATTERY(0x1004)"),
    (feature::BATTERY_STATUS, "BATTERY_STATUS(0x1000)"),
    (feature::ADC_MEASUREMENT, "ADC_MEASUREMENT(0x1E00)"),
    (feature::DEVICE_NAME, "DEVICE_NAME(0x0005)"),
    (
        feature::WIRELESS_DEVICE_STATUS,
        "WIRELESS_DEVICE_STATUS(0x1D4B)",
    ),
];

/// 一次完整扫描的结果
struct Snapshot {
    /// (接收器 PID, slot, 电量, 是否充电, 名称)
    online: Vec<(u16, u8, u8, bool, Option<String>)>,
    /// 已发现但没有设备在线的接收器 PID
    idle_receivers: Vec<u16>,
}

fn scan() -> Snapshot {
    let mut online = Vec::new();
    let mut idle_receivers = Vec::new();

    let interfaces = match enumerate_hidpp_devices() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("枚举 HID++ 接口失败: {e}");
            return Snapshot {
                online,
                idle_receivers,
            };
        }
    };

    type Pair = (Option<HidDevice>, Option<HidDevice>);
    let mut receivers: HashMap<u16, Pair> = HashMap::new();
    for d in interfaces {
        let entry = receivers.entry(d.product_id).or_insert((None, None));
        match d.channel {
            HidppChannel::Short => entry.0 = Some(d),
            HidppChannel::Long => entry.1 = Some(d),
        }
    }

    for (pid, (short, long)) in receivers {
        let (Some(short), Some(long)) = (short, long) else {
            continue;
        };

        let mut client = HidppClient::new(short, long);
        let mut found_any = false;

        for slot in 1u8..=6 {
            if !client.ping(slot) {
                continue;
            }
            found_any = true;

            // 优先统一电量，退回经典电量
            let battery = client
                .get_feature_index(slot, feature::UNIFIED_BATTERY)
                .and_then(|idx| client.get_unified_battery(slot, idx))
                .or_else(|| {
                    client
                        .get_feature_index(slot, feature::BATTERY_STATUS)
                        .and_then(|idx| client.get_battery_status(slot, idx))
                });

            let name = client
                .get_feature_index(slot, feature::DEVICE_NAME)
                .and_then(|idx| client.get_device_name(slot, idx));

            if let Some((level, charging)) = battery {
                online.push((pid, slot, level, charging, name));
            } else {
                // 在线但读不到电量：仍然报告，便于定位
                online.push((pid, slot, u8::MAX, false, name));
            }
        }

        if !found_any {
            idle_receivers.push(pid);
        }
    }

    Snapshot {
        online,
        idle_receivers,
    }
}

fn describe(fid: u16, client: &mut HidppClient, slot: u8) -> String {
    let Some(idx) = client.get_feature_index(slot, fid) else {
        return "不支持".to_owned();
    };

    match fid {
        feature::UNIFIED_BATTERY => client
            .get_unified_battery(slot, idx)
            .map(|(lvl, chg)| format!("{lvl}%{}", if chg { " (充电中)" } else { "" }))
            .unwrap_or_else(|| "<读取失败>".to_owned()),
        feature::BATTERY_STATUS => client
            .get_battery_status(slot, idx)
            .map(|(lvl, chg)| format!("{lvl}%{}", if chg { " (充电中)" } else { "" }))
            .unwrap_or_else(|| "<读取失败>".to_owned()),
        feature::ADC_MEASUREMENT => client
            .get_battery_voltage(slot, idx)
            .map(|mv| format!("{mv} mV"))
            .unwrap_or_else(|| "<读取失败>".to_owned()),
        feature::DEVICE_NAME => client
            .get_device_name(slot, idx)
            .unwrap_or_else(|| "<读取失败>".to_owned()),
        _ => "-".to_owned(),
    }
}

/// 详细模式：逐功能打印
fn detailed() -> i32 {
    println!("BlueGauge HID++ 2.4G 诊断");
    println!("=========================");

    let interfaces = match enumerate_hidpp_devices() {
        Ok(v) => v,
        Err(e) => {
            eprintln!("枚举 HID++ 接口失败: {e}");
            return 2;
        }
    };

    if interfaces.is_empty() {
        println!("未发现任何罗技 HID++ 接口（usage page 0xFF00）。");
        println!("请确认接收器已插好（设备管理器里应能看到 vendor-defined HID）。");
        return 1;
    }

    println!("发现 {} 个 HID++ 接口：", interfaces.len());
    for d in &interfaces {
        let ch = match d.channel {
            HidppChannel::Short => "short(7B)",
            HidppChannel::Long => "long(20B)",
        };
        println!("  PID {:04X}  {ch:<9}  {}", d.product_id, d.product_string);
    }

    type Pair = (Option<HidDevice>, Option<HidDevice>);
    let mut receivers: HashMap<u16, Pair> = HashMap::new();
    for d in interfaces {
        let entry = receivers.entry(d.product_id).or_insert((None, None));
        match d.channel {
            HidppChannel::Short => entry.0 = Some(d),
            HidppChannel::Long => entry.1 = Some(d),
        }
    }

    let mut found_device = false;
    let mut rc = 1;

    for (pid, (short, long)) in receivers {
        let (Some(short), Some(long)) = (short, long) else {
            println!("\n接收器 {pid:04X}: 只有单个通道，跳过");
            continue;
        };

        let name = short.product_string.clone();
        println!("\n── 接收器 {pid:04X} ({name}) ──");

        let mut client = HidppClient::new(short, long);

        // 先确认 HID++ 链路本身是通的，把「接收器坏了」和「鼠标睡着了」区分开
        match client.receiver_link_check() {
            Ok(()) => println!("  链路自检: OK（接收器有应答，HID 通道正常）"),
            Err(()) => {
                println!("  链路自检: 失败 —— 接收器无任何回帧");
                println!("  可能原因: HID 通道被独占，或接收器异常");
                rc = 2;
            }
        }

        for slot in 1u8..=6 {
            if !client.ping(slot) {
                continue;
            }

            found_device = true;
            println!("  slot {slot}: 在线");

            for (fid, label) in FEATURE_PROBES {
                let idx = client.get_feature_index(slot, *fid);
                let detail = describe(*fid, &mut client, slot);
                match idx {
                    Some(i) => println!("    {label:<32} idx={i}  {detail}"),
                    None => println!("    {label:<32} 不支持"),
                }
            }

            if client
                .get_feature_index(slot, feature::UNIFIED_BATTERY)
                .and_then(|idx| client.get_unified_battery(slot, idx))
                .or_else(|| {
                    client
                        .get_feature_index(slot, feature::BATTERY_STATUS)
                        .and_then(|idx| client.get_battery_status(slot, idx))
                })
                .is_some()
            {
                rc = 0;
            }
        }
    }

    if !found_device {
        println!("\n所有接收器 slot 均返回 ERR 0x08 (UNKNOWN_DEVICE)。");
        println!("这表示接收器上此刻没有设备在响应——鼠标休眠、关机或未配对。");
        println!("把鼠标动一下/点一下键，然后立刻重跑本命令即可读到电量。");
        println!();
        println!("注意：G HUB 界面上看到的电量是它缓存在 settings.db 里的旧值，");
        println!("不是实时读数，所以休眠时它也能显示出数字。");
        return 1;
    }

    rc
}

/// 监听模式：持续轮询，捕获设备上下线
fn watch() -> i32 {
    println!("持续监听 2.4G 设备电量（Ctrl+C 退出）");
    println!("现在移动/点击一下鼠标，它会从休眠中上线并被立刻读到。\n");

    let mut last: Option<Vec<(u16, u8, u8)>> = None;
    let start = Instant::now();

    loop {
        let snap = scan();
        let current: Vec<(u16, u8, u8)> = snap
            .online
            .iter()
            .map(|(pid, slot, lvl, _, _)| (*pid, *slot, *lvl))
            .collect();

        if last.as_ref() != Some(&current) {
            let stamp = start.elapsed().as_secs();
            if current.is_empty() {
                let receivers = snap
                    .idle_receivers
                    .iter()
                    .map(|p| format!("{p:04X}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                if receivers.is_empty() {
                    println!("[{stamp:>4}s] 没有可用接收器");
                } else {
                    println!("[{stamp:>4}s] 接收器 {receivers}: 全部 slot 休眠 (ERR 0x08)");
                }
            } else {
                for (pid, slot, level, charging, name) in &snap.online {
                    let name = name.as_deref().unwrap_or("(无名称)");
                    if *level == u8::MAX {
                        println!("[{stamp:>4}s] {pid:04X}/slot{slot} {name}: 在线但电量不可读");
                    } else {
                        let chg = if *charging { " [充电中]" } else { "" };
                        println!("[{stamp:>4}s] {pid:04X}/slot{slot} {name}: {level}%{chg}");
                    }
                }
            }
            last = Some(current);
        }

        std::thread::sleep(Duration::from_millis(700));
    }
}

/// 入口；返回进程退出码
pub fn run() -> i32 {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|a| a == "--watch") {
        watch()
    } else {
        detailed()
    }
}
