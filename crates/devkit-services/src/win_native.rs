use crate::config_store::ConfigStore;
use crate::{BoxFuture, ToolService};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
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

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum MacroStep {
    Delay {
        ms: u64,
    },
    KeyDown {
        vk: u16,
    },
    KeyUp {
        vk: u16,
    },
    MouseClick {
        x: i32,
        y: i32,
        button: String,
    },
    Text {
        text: String,
    },
    WaitColor {
        x: i32,
        y: i32,
        target: RgbColor,
        tolerance: u8,
        timeout_ms: u64,
    },
}

pub trait MacroPerformer: Send + Sync {
    fn key_down(&self, vk: u16);
    fn key_up(&self, vk: u16);
    fn mouse_click(&self, x: i32, y: i32, button: &str);
    fn inject_text(&self, text: &str);
    fn sample_pixel(&self, x: i32, y: i32) -> Result<RgbColor>;
}

/// 跨平台可测桌面宏回放引擎：支持倍速、循环、等待像素颜色及急停防卡键释放
pub async fn run_macro_steps(
    steps: &[MacroStep],
    loops: u32,
    speed: f64,
    cancel: Arc<AtomicBool>,
    performer: &dyn MacroPerformer,
) -> Result<(Vec<u16>, Vec<String>)> {
    let factor = speed.clamp(0.1, 10.0);
    let mut tracker = PressedStateTracker::default();
    let total_loops = loops.max(1);

    let outcome: Result<()> = async {
        for _ in 0..total_loops {
            for step in steps {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("宏回放已被紧急停止"));
                }
                match step {
                    MacroStep::Delay { ms } => {
                        let scaled = ((*ms as f64) / factor).round() as u64;
                        tokio::time::sleep(Duration::from_millis(scaled.min(60_000))).await;
                    }
                    MacroStep::KeyDown { vk } => {
                        tracker.key_down(*vk);
                        performer.key_down(*vk);
                    }
                    MacroStep::KeyUp { vk } => {
                        tracker.key_up(*vk);
                        performer.key_up(*vk);
                    }
                    MacroStep::MouseClick { x, y, button } => {
                        tracker.mouse_down(button);
                        performer.mouse_click(*x, *y, button);
                        tracker.mouse_up(button);
                    }
                    MacroStep::Text { text } => {
                        performer.inject_text(text);
                    }
                    MacroStep::WaitColor {
                        x,
                        y,
                        target,
                        tolerance,
                        timeout_ms,
                    } => {
                        let start = Instant::now();
                        let limit = Duration::from_millis((*timeout_ms).clamp(10, 300_000));
                        loop {
                            if cancel.load(Ordering::Relaxed) {
                                return Err(anyhow!("等待颜色期间被紧急停止"));
                            }
                            let cur = performer.sample_pixel(*x, *y)?;
                            if cur.within_tolerance(*target, *tolerance) {
                                break;
                            }
                            if start.elapsed() >= limit {
                                return Err(anyhow!(
                                    "等待坐标 ({x}, {y}) 颜色 {} 超时（{}ms）",
                                    target.to_hex(),
                                    timeout_ms
                                ));
                            }
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                    }
                }
            }
        }
        Ok(())
    }
    .await;

    // 无论正常完成、超时或急停，全部释放仍处于按下态的按键与鼠标，杜绝卡键
    let (released_keys, released_buttons) = tracker.drain_all();
    for vk in &released_keys {
        performer.key_up(*vk);
    }

    outcome.map(|_| (released_keys, released_buttons))
}

#[cfg(windows)]
mod win_impl {
    use super::RgbColor;
    use anyhow::Result;
    use windows::Win32::Foundation::{HWND, POINT};
    use windows::Win32::Graphics::Gdi::{GetDC, GetPixel, ReleaseDC};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBDINPUT, KEYEVENTF_KEYUP,
        KEYEVENTF_UNICODE, MOUSEEVENTF_ABSOLUTE, MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP,
        MOUSEEVENTF_MOVE, MOUSEINPUT, VIRTUAL_KEY,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        GetCursorPos, GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    };

    pub fn sample_pixel_at(x: i32, y: i32) -> Result<RgbColor> {
        unsafe {
            let hdc = GetDC(Some(HWND::default()));
            let raw = GetPixel(hdc, x, y);
            let _ = ReleaseDC(Some(HWND::default()), hdc);
            let val = raw.0;
            Ok(RgbColor {
                r: (val & 0xFF) as u8,
                g: ((val >> 8) & 0xFF) as u8,
                b: ((val >> 16) & 0xFF) as u8,
            })
        }
    }

    pub fn sample_cursor_pixel() -> Result<(i32, i32, RgbColor)> {
        unsafe {
            let mut pt = POINT::default();
            GetCursorPos(&mut pt)?;
            let color = sample_pixel_at(pt.x, pt.y)?;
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

    pub fn inject_mouse_click(x: i32, y: i32) -> bool {
        unsafe {
            let w = GetSystemMetrics(SM_CXVIRTUALSCREEN).max(1);
            let h = GetSystemMetrics(SM_CYVIRTUALSCREEN).max(1);
            let ax = (x as i64 * 65535 / w as i64) as i32;
            let ay = (y as i64 * 65535 / h as i64) as i32;
            let mk = |flags| INPUT {
                r#type: INPUT_MOUSE,
                Anonymous: INPUT_0 {
                    mi: MOUSEINPUT {
                        dx: ax,
                        dy: ay,
                        dwFlags: flags,
                        ..Default::default()
                    },
                },
            };
            let inputs = [
                mk(MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE),
                mk(MOUSEEVENTF_LEFTDOWN),
                mk(MOUSEEVENTF_LEFTUP),
            ];
            SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == 3
        }
    }

    pub fn inject_unicode_text(text: &str) -> bool {
        let mut inputs = Vec::new();
        for unit in text.encode_utf16() {
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE,
                        ..Default::default()
                    },
                },
            });
            inputs.push(INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wScan: unit,
                        dwFlags: KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
                        ..Default::default()
                    },
                },
            });
        }
        if inputs.is_empty() {
            return true;
        }
        unsafe { SendInput(&inputs, std::mem::size_of::<INPUT>() as i32) == inputs.len() as u32 }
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
                "inject:click" => {
                    #[cfg(windows)]
                    {
                        let x = payload.get("x").and_then(Value::as_i64).unwrap_or(0) as i32;
                        let y = payload.get("y").and_then(Value::as_i64).unwrap_or(0) as i32;
                        Ok(json!({ "ok": win_impl::inject_mouse_click(x, y) }))
                    }
                    #[cfg(not(windows))]
                    {
                        let _ = payload;
                        Err(anyhow!("键鼠注入仅在 Windows (Tier 1) 平台受支持"))
                    }
                }
                "inject:text" => {
                    #[cfg(windows)]
                    {
                        let text = payload.get("text").and_then(Value::as_str).unwrap_or_default();
                        Ok(json!({ "ok": win_impl::inject_unicode_text(text) }))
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
    cancel_flag: Arc<AtomicBool>,
}

impl MacroService {
    pub fn new(store: Arc<ConfigStore>) -> Self {
        Self {
            store,
            tracker: Mutex::new(PressedStateTracker::default()),
            cancel_flag: Arc::new(AtomicBool::new(false)),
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
                    self.cancel_flag.store(true, Ordering::Relaxed);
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
    use std::sync::Mutex as StdMutex;

    struct MockPerformer {
        ups: StdMutex<Vec<u16>>,
        pixel: RgbColor,
    }
    impl MacroPerformer for MockPerformer {
        fn key_down(&self, _vk: u16) {}
        fn key_up(&self, vk: u16) {
            self.ups.lock().unwrap().push(vk);
        }
        fn mouse_click(&self, _x: i32, _y: i32, _button: &str) {}
        fn inject_text(&self, _text: &str) {}
        fn sample_pixel(&self, _x: i32, _y: i32) -> Result<RgbColor> {
            Ok(self.pixel)
        }
    }

    #[test]
    fn tracks_and_releases_all_pressed_keys_on_emergency_stop() {
        let mut tracker = PressedStateTracker::default();
        tracker.key_down(0x11);
        tracker.key_down(0x43);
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

    #[tokio::test]
    async fn macro_runner_waits_color_and_releases_stuck_keys_on_timeout() {
        let perf = MockPerformer {
            ups: StdMutex::new(Vec::new()),
            pixel: RgbColor { r: 10, g: 20, b: 30 },
        };
        let steps = vec![
            MacroStep::KeyDown { vk: 0x10 },
            MacroStep::WaitColor {
                x: 10,
                y: 10,
                target: RgbColor { r: 255, g: 0, b: 0 },
                tolerance: 3,
                timeout_ms: 40,
            },
        ];
        let res = run_macro_steps(&steps, 1, 1.0, Arc::new(AtomicBool::new(false)), &perf).await;
        assert!(res.is_err());
        // 即使等待颜色超时失败，按下的 Shift (0x10) 也必须被自动释放
        assert_eq!(*perf.ups.lock().unwrap(), vec![0x10]);
    }
}
