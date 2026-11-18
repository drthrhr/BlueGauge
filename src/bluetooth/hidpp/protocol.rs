//! HID++ 2.0 协议实现（罗技 2.4 GHz LIGHTSPEED / Unifying 接收器）。
//!
//! 只实现取电量所需的最小子集：
//! - `IRoot` (0x0000)：feature 索引解析
//! - `DeviceName` (0x0005)：设备名
//! - `BatteryStatus` (0x1000)：电量 + 充电状态
//! - `UnifiedBattery` (0x1004)：统一电量（新设备）

use std::time::{Duration, Instant};

use super::hid::{HidDevice, HidppChannel};

const REPORT_SHORT: u8 = 0x10;
const REPORT_LONG: u8 = 0x11;

/// HID++ 1.0 错误帧的子 ID
const HIDPP_ERROR_SUBID: u8 = 0x8F;

/// HID++ 2.0 功能 ID
///
/// 只列出本模块实际会解析的项；其余（FeatureSet 等）本工具用不到。
pub mod feature {
    pub const DEVICE_FW_VERSION: u16 = 0x0003;
    pub const DEVICE_NAME: u16 = 0x0005;
    pub const BATTERY_STATUS: u16 = 0x1000;
    pub const UNIFIED_BATTERY: u16 = 0x1004;
    pub const ADC_MEASUREMENT: u16 = 0x1E00;
    pub const WIRELESS_DEVICE_STATUS: u16 = 0x1D4B;
}

/// HID++ 2.0 错误
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidppError {
    InvalidFeatureIndex,
    InvalidFunctionId,
    UnsupportedParameter,
    Unknown(u8),
}

impl HidppError {
    fn from_code(code: u8) -> Self {
        match code {
            0x01 => Self::InvalidFeatureIndex,
            0x02 => Self::InvalidFunctionId,
            0x04 => Self::UnsupportedParameter,
            other => Self::Unknown(other),
        }
    }
}

impl std::fmt::Display for HidppError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidFeatureIndex => write!(f, "InvalidFeatureIndex"),
            Self::InvalidFunctionId => write!(f, "InvalidFunctionId"),
            Self::UnsupportedParameter => write!(f, "UnsupportedParameter"),
            Self::Unknown(c) => write!(f, "HID++ error 0x{c:02X}"),
        }
    }
}

#[derive(Debug, Clone)]
pub enum Reply {
    Data(Vec<u8>),
    #[allow(dead_code)]
    Error(HidppError),
    Timeout,
}

/// 绑定到一个接收器 HID 接口的 HID++ 客户端
pub struct HidppClient {
    short: HidDevice,
    long: HidDevice,
    swid: u8,
}

impl HidppClient {
    pub fn new(short: HidDevice, long: HidDevice) -> Self {
        Self {
            short,
            long,
            // 任意非 0 的 software ID，避免被当成通知帧
            swid: 0x0B,
        }
    }

    pub fn product_id(&self) -> u16 {
        self.short.product_id
    }

    fn channel(&self, channel: HidppChannel) -> &HidDevice {
        match channel {
            HidppChannel::Short => &self.short,
            HidppChannel::Long => &self.long,
        }
    }

    /// 发送 HID++ 2.0 请求并等待应答
    pub fn request(
        &mut self,
        channel: HidppChannel,
        device_index: u8,
        feature_index: u8,
        function: u8,
        params: &[u8],
    ) -> Reply {
        let (report_id, total) = match channel {
            HidppChannel::Short => (REPORT_SHORT, 7usize),
            HidppChannel::Long => (REPORT_LONG, 20usize),
        };

        let mut frame = vec![0u8; total];
        frame[0] = report_id;
        frame[1] = device_index;
        frame[2] = feature_index;
        frame[3] = (function << 4) | (self.swid & 0x0F);
        for (i, b) in params.iter().enumerate() {
            if 4 + i < total {
                frame[4 + i] = *b;
            }
        }

        let dev = self.channel(channel);
        dev.drain();

        if let Err(e) = dev.write_report(&frame) {
            log::debug!("HID++ write failed: {e}");
            return Reply::Timeout;
        }

        let deadline = Instant::now() + Duration::from_millis(400);

        while Instant::now() < deadline {
            let Some(resp) = dev.read_report(80) else {
                continue;
            };

            if resp.len() < 4 {
                continue;
            }
            // 只处理本设备的帧
            if resp[1] != device_index {
                continue;
            }

            // 错误帧：`byte2 == 0x8F`，`byte5` 为错误码
            // 形如 10 01 8F 00 01 08 00 -> ERR 0x08 (UNKNOWN_DEVICE)
            if resp[2] == HIDPP_ERROR_SUBID {
                let code = resp.get(5).copied().unwrap_or(0xFF);
                return Reply::Error(HidppError::from_code(code));
            }

            if resp[2] != feature_index || (resp[3] & 0x0F) != (self.swid & 0x0F) {
                continue;
            }

            // 2.0 风格错误帧：function nibble == 0xF，byte4 == 0xFF
            if (resp[3] >> 4) == 0x0F && resp.get(4) == Some(&0xFF) {
                let code = resp.get(5).copied().unwrap_or(0xFF);
                return Reply::Error(HidppError::from_code(code));
            }

            return Reply::Data(resp[4..].to_vec());
        }

        Reply::Timeout
    }

    /// `IRoot.getFeature`：功能 ID → 运行时索引
    ///
    /// 注意：有些设备（如 G304 X）不接收短报文，只认长报文，
    /// 所以这里先试长通道，失败再退回短通道。
    pub fn get_feature_index(&mut self, device_index: u8, feature_id: u16) -> Option<u8> {
        let params = feature_id.to_be_bytes();

        for channel in [HidppChannel::Long, HidppChannel::Short] {
            match self.request(channel, device_index, 0x00, 0x00, &params) {
                Reply::Data(data) if !data.is_empty() => {
                    let index = data[0];
                    // index 0 表示设备明确不支持该功能
                    return (index != 0).then_some(index);
                }
                _ => continue,
            }
        }

        None
    }

    /// 探测某个 slot 是否有设备在响应
    ///
    /// G304 X 这类设备只响应长报文（20 字节），短报文会直接超时；
    /// 因此必须先试长通道，否则会误判成「设备休眠」。
    pub fn ping(&mut self, device_index: u8) -> bool {
        for channel in [HidppChannel::Long, HidppChannel::Short] {
            if matches!(
                self.request(channel, device_index, 0x00, 0x00, &[]),
                Reply::Data(_)
            ) {
                return true;
            }
        }
        false
    }

    /// 接收器自身链路自检。
    ///
    /// 注意：接收器（索引 `0xFF`）并不总是实现 HID++ 2.0 的 `IRoot`，
    /// 对它发 2.0 请求会收到 `ERR 0x01 (INVALID_SUB_ID_COMMAND)`。
    /// 所以自检改用 HID++ 1.0 的寄存器读（`0x81`），这在 LS1/LS2 接收器上恒有效。
    ///
    /// 返回 `Ok(())` 表示接收器有应答（HID 通道通）；
    /// `Err` 表示完全没有回帧，通常是 HID 通道被独占或接收器异常。
    pub fn receiver_link_check(&mut self) -> Result<(), ()> {
        // 0x10 | 0xFF | 0x81(读寄存器) | reg=0x00 | 0 | 0 | 0
        let frame = [REPORT_SHORT, 0xFF, 0x81, 0x00, 0x00, 0x00, 0x00];

        let dev = &self.short;
        dev.drain();

        if dev.write_report(&frame).is_err() {
            return Err(());
        }

        let deadline = Instant::now() + Duration::from_millis(400);

        while Instant::now() < deadline {
            let Some(resp) = dev.read_report(80) else {
                continue;
            };
            // 只要是 0xFF 发回的帧就说明链路通（成功 0x81 或错误 0x8F 都算）
            if resp.len() >= 4 && resp[1] == 0xFF && (resp[2] == 0x81 || resp[2] == HIDPP_ERROR_SUBID)
            {
                return Ok(());
            }
        }

        Err(())
    }

    /// `BatteryStatus` (0x1000) 功能 0：电量百分比 + 充电状态
    pub fn get_battery_status(&mut self, device_index: u8, feature_index: u8) -> Option<(u8, bool)> {
        match self.request(HidppChannel::Long, device_index, feature_index, 0x00, &[]) {
            Reply::Data(data) if !data.is_empty() => {
                let level = data[0];
                // 第二字节的低 3 位是充电状态位图
                let flags = data.get(1).copied().unwrap_or(0);
                let charging = flags & 0x03 != 0;
                (level <= 100).then_some((level, charging))
            }
            _ => None,
        }
    }

    /// `UnifiedBattery` (0x1004) 读电量。
    ///
    /// 实测（G304 X，HID++ 4.2）：
    /// - **function 1** 才返回电量百分比，载荷首字节即百分比（`0x43` = 67%）
    /// - function 0 返回的是 `0F 07 ...`（能力位图/等级表），不是电量
    ///
    /// 两种 function 都试，取第一个落在 0..=100 的合理值，
    /// 这样对其它固件实现也能兼容。
    pub fn get_unified_battery(
        &mut self,
        device_index: u8,
        feature_index: u8,
    ) -> Option<(u8, bool)> {
        for function in [0x01, 0x00] {
            let Reply::Data(data) =
                self.request(HidppChannel::Long, device_index, feature_index, function, &[])
            else {
                continue;
            };

            let Some(&level) = data.first() else {
                continue;
            };
            if level > 100 {
                continue;
            }

            // 状态字节在不同固件里位置不同，按 function 区分
            let flags = data.get(1).copied().unwrap_or(0);
            let charging = match function {
                // 实测 G304 X：fn1 的 byte1 是 0x04（电池供电标志），不代表充电
                0x01 => flags & 0x01 != 0,
                _ => flags & 0x06 != 0,
            };
            return Some((level, charging));
        }

        None
    }

    /// `AdcMeasurement` (0x1E00) 功能 0：电压（mV），电量兜底换算
    pub fn get_battery_voltage(&mut self, device_index: u8, feature_index: u8) -> Option<u16> {
        match self.request(HidppChannel::Long, device_index, feature_index, 0x00, &[]) {
            Reply::Data(data) if data.len() >= 3 => Some(u16::from_be_bytes([data[1], data[2]])),
            _ => None,
        }
    }

    /// `DeviceName` (0x0005) 读设备名。
    ///
    /// 实测（G304 X，HID++ 4.2）：
    /// - **function 0** 只返回 `[长度, 0]`，内容为空，**取不到名字**
    /// - **function 1** 才是真正的读取入口，原样返回 16 字节名称片段，
    ///   参数是片段起始偏移（0、16、32…）
    ///
    /// 名称超过 16 字节时要按偏移分页拼起来，
    /// 所以 `G304 X LIGHTSPEED`（17 字节）需要读两页。
    pub fn get_device_name(&mut self, device_index: u8, feature_index: u8) -> Option<String> {
        let mut name = String::new();

        for page in 0..8u8 {
            let offset = page * 16;

            let Reply::Data(data) = self.request(
                HidppChannel::Long,
                device_index,
                feature_index,
                0x01,
                &[offset],
            ) else {
                break;
            };

            // 只取可打印 ASCII，遇到 0 视为结束
            let chunk: String = data
                .iter()
                .take_while(|&&b| b != 0)
                .map(|&b| b as char)
                .filter(|c| c.is_ascii_graphic() || *c == ' ')
                .collect();

            if chunk.is_empty() {
                break;
            }

            let short_page = chunk.len() < 16;
            name.push_str(&chunk);

            if short_page {
                break;
            }
        }

        let name = name.trim().to_owned();
        (!name.is_empty()).then_some(name)
    }

    /// `DeviceFwVersion` (0x0003) 功能 2：设备序列号
    ///
    /// 很多罗技设备（含 G304 X）的 `DeviceName` 返回空字符串，
    /// 但序列号是有的，可以用它做稳定且可读的标识。
    pub fn get_serial_number(
        &mut self,
        device_index: u8,
        feature_index: u8,
    ) -> Option<String> {
        let Reply::Data(data) =
            self.request(HidppChannel::Long, device_index, feature_index, 0x02, &[])
        else {
            return None;
        };

        let text: String = data
            .iter()
            .take_while(|&&b| b != 0)
            .map(|&b| b as char)
            .filter(|c| c.is_ascii_graphic())
            .collect();

        let text = text.trim().to_owned();
        (text.len() >= 4).then_some(text)
    }
}

/// 一个无线子设备（鼠标/键盘）
#[derive(Debug, Clone)]
pub struct WirelessDevice {
    /// 接收器上的设备索引（1..=6）
    pub slot: u8,
    pub name: String,
    pub battery: u8,
    /// 是否正在充电（电池供电设备恒为 false）
    #[allow(dead_code)]
    pub charging: bool,
}

impl WirelessDevice {
    /// 稳定的标识：`0x046D` 前缀 + 接收器 PID + slot，避免与蓝牙地址冲突
    pub fn stable_id(&self, receiver_pid: u16) -> u64 {
        Self::stable_id_for(receiver_pid, self.slot)
    }

    /// 只凭 PID 与 slot 计算标识（休眠设备也需要）
    pub fn stable_id_for(receiver_pid: u16, slot: u8) -> u64 {
        0x046D_0000_0000_0000 | ((receiver_pid as u64) << 32) | slot as u64
    }
}
