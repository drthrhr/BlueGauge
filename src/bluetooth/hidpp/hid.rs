//! Windows 原生 HID 读写封装。
//!
//! 不走第三方 hidapi：项目已依赖 `windows` crate，直接使用
//! `CreateFileW` + 重叠 I/O（`ReadFile`/`WriteFile` + `OVERLAPPED`），
//! 既能设置每次调用的超时，也不引入额外 C 依赖。

use anyhow::{Result, anyhow};
use windows::Win32::{
    Devices::{
        DeviceAndDriverInstallation::{
            DIGCF_DEVICEINTERFACE, DIGCF_PRESENT, SetupDiDestroyDeviceInfoList,
            SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW, SetupDiGetDeviceInterfaceDetailW,
            SP_DEVICE_INTERFACE_DATA, SP_DEVICE_INTERFACE_DETAIL_DATA_W,
        },
        HumanInterfaceDevice::{
            HIDD_ATTRIBUTES, HIDP_CAPS, HidD_FreePreparsedData, HidD_GetAttributes,
            HidD_GetHidGuid, HidD_GetPreparsedData, HidD_GetProductString, HidP_GetCaps,
            PHIDP_PREPARSED_DATA,
        },
    },
    Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_IO_PENDING, GetLastError, HANDLE,
        WAIT_OBJECT_0,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_OVERLAPPED, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_EXISTING, ReadFile, WriteFile,
    },
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Threading::{CreateEventW, WaitForSingleObject},
    },
};
use windows::core::PCWSTR;

/// HID++ 供应商自定义用途页
const HIDPP_USAGE_PAGE: u16 = 0xFF00;

/// `HIDP_STATUS_SUCCESS` = `HIDP_ERROR_CODES(0x1, 0)` = `0x0011_0000`
/// 注意它不是 0：`HidP_GetCaps` 成功时返回这个值。
const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;

const GENERIC_READ: u32 = 0x8000_0000;
const GENERIC_WRITE: u32 = 0x4000_0000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HidppChannel {
    /// 短报文通道（Usage = 1，7 字节报文）
    Short,
    /// 长报文通道（Usage = 2，20 字节报文）
    Long,
}

/// 已打开的 HID 接口
pub struct HidDevice {
    handle: HANDLE,
    pub product_id: u16,
    pub vendor_id: u16,
    pub product_string: String,
    pub channel: HidppChannel,
    input_len: usize,
    output_len: usize,
}

// HANDLE 仅在持有线程内使用；本类型的调用方以单线程顺序访问
unsafe impl Send for HidDevice {}

impl Drop for HidDevice {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.handle);
        }
    }
}

impl HidDevice {
    /// 打开 HID 接口路径；只接受 0xFF00 用途页的集合
    fn open(path: &str) -> Option<Self> {
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();

        let handle = unsafe {
            CreateFileW(
                PCWSTR(wide.as_ptr()),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                None,
                OPEN_EXISTING,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OVERLAPPED,
                None,
            )
        };

        let handle = match handle {
            Ok(h) => h,
            Err(_) => return None,
        };

        let dev = unsafe { Self::from_handle(handle, path) };
        if dev.is_none() {
            unsafe {
                let _ = CloseHandle(handle);
            }
        }
        dev
    }

    unsafe fn from_handle(handle: HANDLE, _path: &str) -> Option<Self> {
        let mut attrs = HIDD_ATTRIBUTES {
            Size: std::mem::size_of::<HIDD_ATTRIBUTES>() as u32,
            ..Default::default()
        };

        if !unsafe { HidD_GetAttributes(handle, &mut attrs) } {
            return None;
        }

        let mut preparsed = PHIDP_PREPARSED_DATA::default();
        if !unsafe { HidD_GetPreparsedData(handle, &mut preparsed) } {
            return None;
        }

        let mut caps = HIDP_CAPS::default();
        let status = unsafe { HidP_GetCaps(preparsed, &mut caps) };
        unsafe {
            let _ = HidD_FreePreparsedData(preparsed);
        }

        // HIDP_STATUS_SUCCESS = 0x00110000（注意不是 0）
        // 见 hidpi.h: HIDP_STATUS_SUCCESS = HIDP_ERROR_CODES(0x1, 0)
        if status.0 != HIDP_STATUS_SUCCESS || caps.UsagePage != HIDPP_USAGE_PAGE {
            return None;
        }

        let channel = match caps.Usage {
            1 => HidppChannel::Short,
            2 => HidppChannel::Long,
            _ => return None,
        };

        let mut product_buf = [0u16; 128];
        let product_string = if unsafe {
            HidD_GetProductString(
                handle,
                product_buf.as_mut_ptr() as *mut std::ffi::c_void,
                256,
            )
        } {
            let end = product_buf.iter().position(|&c| c == 0).unwrap_or(0);
            String::from_utf16_lossy(&product_buf[..end])
        } else {
            String::new()
        };

        Some(Self {
            handle,
            product_id: attrs.ProductID,
            vendor_id: attrs.VendorID,
            product_string,
            channel,
            input_len: caps.InputReportByteLength.max(1) as usize,
            output_len: caps.OutputReportByteLength.max(1) as usize,
        })
    }

    /// 写出一条报文（首字节为 Report ID）
    pub fn write_report(&self, report: &[u8]) -> Result<()> {
        let mut buf = vec![0u8; self.output_len.max(report.len())];
        buf[..report.len()].copy_from_slice(report);

        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }
            .map_err(|e| anyhow!("CreateEventW failed: {e}"))?;

        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };

        let result = (|| -> Result<()> {
            let mut written = 0u32;
            let ok = unsafe { WriteFile(self.handle, Some(&buf), Some(&mut written), Some(&mut ov)) };

            if ok.is_err() {
                let err = unsafe { GetLastError() };
                if err != ERROR_IO_PENDING {
                    return Err(anyhow!("WriteFile failed: {}", err.0));
                }
                if unsafe { WaitForSingleObject(event, 1000) } != WAIT_OBJECT_0 {
                    unsafe {
                        let _ = CancelIoEx(self.handle, Some(&ov));
                    }
                    return Err(anyhow!("WriteFile timed out"));
                }
                let mut done = 0u32;
                unsafe { GetOverlappedResult(self.handle, &ov, &mut done, false) }
                    .map_err(|e| anyhow!("GetOverlappedResult failed: {e}"))?;
            }

            Ok(())
        })();

        unsafe {
            let _ = CloseHandle(event);
        }
        result
    }

    /// 读一条报文，超时返回 `None`
    pub fn read_report(&self, timeout_ms: u32) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; self.input_len];

        let event = unsafe { CreateEventW(None, true, false, PCWSTR::null()) }.ok()?;

        let mut ov = OVERLAPPED {
            hEvent: event,
            ..Default::default()
        };

        let mut received = 0u32;
        let ok = unsafe { ReadFile(self.handle, Some(&mut buf), Some(&mut received), Some(&mut ov)) };

        if ok.is_err() {
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                unsafe {
                    let _ = CloseHandle(event);
                }
                return None;
            }
            if unsafe { WaitForSingleObject(event, timeout_ms) } != WAIT_OBJECT_0 {
                unsafe {
                    let _ = CancelIoEx(self.handle, Some(&ov));
                    let _ = CloseHandle(event);
                }
                return None;
            }
            let mut done = 0u32;
            if unsafe { GetOverlappedResult(self.handle, &ov, &mut done, false) }.is_err() {
                unsafe {
                    let _ = CloseHandle(event);
                }
                return None;
            }
            received = done;
        }

        unsafe {
            let _ = CloseHandle(event);
        }

        if received == 0 {
            return None;
        }
        buf.truncate(received as usize);
        Some(buf)
    }

    /// 丢弃已排队的输入报文
    pub fn drain(&self) {
        for _ in 0..32 {
            if self.read_report(0).is_none() {
                break;
            }
        }
    }
}

/// 枚举系统内所有罗技 HID++（0xFF00 用途页）集合
pub fn enumerate_hidpp_devices() -> Result<Vec<HidDevice>> {
    let hid_guid = unsafe { HidD_GetHidGuid() };

    let hdev = unsafe {
        SetupDiGetClassDevsW(
            Some(&hid_guid),
            PCWSTR::null(),
            None,
            DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
        )
    }
    .map_err(|e| anyhow!("SetupDiGetClassDevsW failed: {e}"))?;

    let guard = scopeguard::guard(hdev, |h| unsafe {
        let _ = SetupDiDestroyDeviceInfoList(h);
    });

    let mut devices = Vec::new();

    for index in 0..512u32 {
        let mut iface = SP_DEVICE_INTERFACE_DATA {
            cbSize: std::mem::size_of::<SP_DEVICE_INTERFACE_DATA>() as u32,
            ..Default::default()
        };

        if unsafe { SetupDiEnumDeviceInterfaces(*guard, None, &hid_guid, index, &mut iface) }.is_err()
        {
            break;
        }

        let mut required = 0u32;
        let _ = unsafe {
            SetupDiGetDeviceInterfaceDetailW(*guard, &iface, None, 0, Some(&mut required), None)
        };

        if unsafe { GetLastError() } != ERROR_INSUFFICIENT_BUFFER || required == 0 {
            continue;
        }

        let mut buffer = vec![0u8; required as usize];
        let detail = buffer.as_mut_ptr() as *mut SP_DEVICE_INTERFACE_DETAIL_DATA_W;

        unsafe {
            (*detail).cbSize = std::mem::size_of::<SP_DEVICE_INTERFACE_DETAIL_DATA_W>() as u32;
        }

        if unsafe {
            SetupDiGetDeviceInterfaceDetailW(*guard, &iface, Some(detail), required, None, None)
        }
        .is_err()
        {
            continue;
        }

        let path = unsafe {
            let raw = (*detail).DevicePath.as_ptr();
            let mut len = 0usize;
            while *raw.add(len) != 0 {
                len += 1;
            }
            String::from_utf16_lossy(std::slice::from_raw_parts(raw, len))
        };

        if let Some(dev) = HidDevice::open(&path)
            && dev.vendor_id == 0x046D
        {
            devices.push(dev);
        }
    }

    Ok(devices)
}
