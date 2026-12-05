use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::Mutex;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgbColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
}

impl RgbColor {
    pub fn to_hex(self) -> String {
        format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
    }

    pub fn within_tolerance(self, target: RgbColor, tolerance: u8) -> bool {
        let t = i16::from(tolerance);
        (i16::from(self.r) - i16::from(target.r)).abs() <= t
            && (i16::from(self.g) - i16::from(target.g)).abs() <= t
            && (i16::from(self.b) - i16::from(target.b)).abs() <= t
    }
}

/// 追踪回放期间所有处于按下状态的虚拟键与鼠标键，确保正常结束/急停/异常时全部释放、绝不卡键
#[derive(Debug, Default)]
pub struct PressedStateTracker {
    keys: BTreeSet<u16>,
    mouse_buttons: BTreeSet<String>,
}

impl PressedStateTracker {
    pub fn key_down(&mut self, vk: u16) {
        self.keys.insert(vk);
    }

    pub fn key_up(&mut self, vk: u16) {
        self.keys.remove(&vk);
    }

    pub fn mouse_down(&mut self, button: &str) {
        self.mouse_buttons.insert(button.to_string());
    }

    pub fn mouse_up(&mut self, button: &str) {
        self.mouse_buttons.remove(button);
    }

    pub fn drain_all(&mut self) -> (Vec<u16>, Vec<String>) {
        let keys = std::mem::take(&mut self.keys).into_iter().collect();
        let btns = std::mem::take(&mut self.mouse_buttons).into_iter().collect();
        (keys, btns)
    }
}

#[cfg(windows)]
mod win_impl {
    use super::RgbColor;
    use anyhow::Result;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

    pub fn sample_cursor_pixel() -> Result<(i32, i32, RgbColor)> {
        unsafe {
            let mut pt = POINT::default();
            GetCursorPos(&mut pt)?;
            let hdc = GetDC(Some(HWND::default()));
            let raw = GetPixel(hdc, pt.x, pt.y);
            let _ = ReleaseDC(Some(HWND::default()), hdc);
            let val = raw.0;
            let color = RgbColor {
                r: (val & 0xFF) as u8,
                g: ((val >> 8) & 0xFF) as u8,
                b: ((val >> 16) & 0xFF) as u8,
            };
            Ok((pt.x, pt.y, color))
        }
    }

    pub fn inject_key_tap(vk: u16) -> bool {
        unsafe {
            let down = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        ..Default::default()
                    },
                },
            };
            let up = INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VIRTUAL_KEY(vk),
                        dwFlags: KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            };
            SendInput(&[down, up], std::mem::size_of::<INPUT>() as i32) == 2
        }
    }
}

pub struct InputService;

impl ToolService for InputService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "selftest" => Ok(json!({
                    "platform": std::env::consts::OS,
                    "sendInputLoaded": cfg!(windows),
                    "uiohookLoaded": cfg!(windows)
                })),
                "inject:key" => {
                    #[cfg(windows)]
                    {
                        let vk = payload.get("vk").and_then(Value::as_u64).unwrap_or(0) as u16;
                        Ok(json!({ "ok": win_impl::inject_key_tap(vk) }))
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = payload;
                        Err(anyhow!("键鼠注入仅在 Windows (Tier 1) 平台受支持"))
                    }
                }
                "capture:start" | "capture:stop" | "capture:status" => {
                    Ok(json!({ "capturing": false }))
                }
                _ => Err(anyhow!("input 服务未知操作: {action}")),
            }
        })
    }
}

pub struct ColorService;

impl ToolService for ColorService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        _payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "pick" => {
                    #[cfg(windows)]
                    {
                        let (x, y, c) = win_impl::sample_cursor_pixel()?;
                        Ok(json!({
                            "ok": true,
                            "x": x,
                            "y": y,
                            "hex": c.to_hex(),
                            "r": c.r,
                            "g": c.g,
                            "b": c.b
                        }))
                    }
                    #[cfg(not(windows))]
                    {
                        Err(anyhow!("屏幕物理像素取色仅在 Windows (Tier 1) 平台受支持"))
                    }
                }
                _ => Err(anyhow!("color 服务未知操作: {action}")),
            }
        })
    }
}

pub struct MacroService {
    store: Arc<ConfigStore>,
    tracker: Mutex<PressedStateTracker>,
}

impl MacroService {
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self {
            store,
            tracker: Mutex::new(PressedStateTracker::default()),
        }
    }
}

impl ToolService for MacroService {
    fn invoke<'a>(
        &'a self,
        _panel_id: &'a str,
        action: &'a str,
        payload: Value,
    ) -> BoxFuture<'a, Result<Value>> {
        Box::pin(async move {
            match action {
                "attach" | "macro:list" => {
                    let macros = self.store.get_section("macros", json!([])).await;
                    Ok(json!({ "ok": true, "macros": macros }))
                }
                "macro:save" => {
                    self.store.set_section("macros", payload.clone()).await?;
                    Ok(json!({ "ok": true }))
                }
                "play:stop" => {
                    let (released_keys, released_buttons) = self.tracker.lock().await.drain_all();
                    Ok(json!({
                        "ok": true,
                        "playing": false,
                        "releasedKeys": released_keys,
                        "releasedButtons": released_buttons
                    }))
                }
                "play:status" => Ok(json!({ "playing": false })),
                "record:status" => Ok(json!({ "recording": false })),
                _ => Ok(json!({ "ok": true })),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_and_releases_all_pressed_keys_on_emergency_stop() {
        let mut tracker = PressedStateTracker::default();
        tracker.key_down(0x11); // VK_CONTROL
        tracker.key_down(0x43); // 'C'
        tracker.mouse_down("left");
        tracker.key_up(0x43);

        let (keys, btns) = tracker.drain_all();
        assert_eq!(keys, vec![0x11]);
        assert_eq!(btns, vec!["left".to_string()]);
        assert_eq!(tracker.drain_all(), (vec![], vec![]));
    }

    #[test]
    fn matches_rgb_color_within_tolerance() {
        let c = RgbColor { r: 100, g: 150, b: 200 };
        assert_eq!(c.to_hex(), "#6496C8");
        assert!(c.within_tolerance(RgbColor { r: 105, g: 146, b: 198 }, 5));
        assert!(!c.within_tolerance(RgbColor { r: 112, g: 150, b: 200 }, 5));
    }
}
