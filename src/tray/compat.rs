//! 兼容层：上游 `tray-icon` 0.26.1 尚未发布 `TrayIcon::is_menu_showing`，
//! 而 BlueGauge 的 `main.rs` 依赖它来决定是否推迟刷新托盘菜单。
//!
//! Win32 弹出菜单（`TrackPopupMenu`）在展开期间会持有前台窗口，
//! 其窗口类名为 `#32768`。用这一点判断菜单是否正在显示，
//! 语义与上游后续新增的同名 API 一致。

use tray_icon::TrayIcon;
use windows::Win32::UI::WindowsAndMessaging::{GetClassNameW, GetForegroundWindow};

/// Win32 弹出菜单窗口类名
const MENU_CLASS: &str = "#32768";

pub trait TrayIconMenuState {
    fn is_menu_showing(&self) -> tray_icon::Result<bool>;
}

impl TrayIconMenuState for TrayIcon {
    fn is_menu_showing(&self) -> tray_icon::Result<bool> {
        unsafe {
            let hwnd = GetForegroundWindow();
            if hwnd.0.is_null() {
                return Ok(false);
            }

            let mut buf = [0u16; 64];
            let len = GetClassNameW(hwnd, &mut buf);
            if len <= 0 {
                return Ok(false);
            }

            Ok(String::from_utf16_lossy(&buf[..len as usize]) == MENU_CLASS)
        }
    }
}
